mod logging;
mod storage;
mod telemetry;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rdp_client::RdpClientRunner;
use rdp_core::{
    ActiveRenderBackend, AppModuleId, CoreError, FrameSurfaceKind, GpuDeviceConfig,
    KeyboardCaptureMode, PresentStats, RawHwnd, RdpCommand, RdpEvent, RdpSessionConfig,
    RenderBackend, ResolutionMode, ScaleMode, SessionMetrics, SessionState, ViewportPresenter,
    ViewportRect,
};
use rdp_render::{SharedD3d11Device, Win32ViewportPresenter};
use rdp_ui::{
    ConnectRequest, ExtensionToolDescriptor, SessionTabDescriptor, WorkbenchUi,
    models::{index_to_resolution_mode, resolution_mode_to_index},
};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use telemetry::ProcessMonitor;

thread_local! {
    static UI_HANDLE: RefCell<Option<Rc<WorkbenchUi>>> = const { RefCell::new(None) };
    static SESSION_MGR: RefCell<Option<Rc<RefCell<SessionManager>>>> = const { RefCell::new(None) };
}

fn with_ui<F>(f: F)
where
    F: FnOnce(&WorkbenchUi),
{
    UI_HANDLE.with(|cell| {
        if let Some(ui) = cell.borrow().as_ref() {
            f(ui);
        }
    });
}

fn with_mgr<F>(f: F)
where
    F: FnOnce(&mut SessionManager),
{
    SESSION_MGR.with(|cell| {
        if let Some(mgr) = cell.borrow().as_ref() {
            f(&mut mgr.borrow_mut());
        }
    });
}

fn app_log(ui: &WorkbenchUi, level: &str, source: &str, msg: impl Into<String>) {
    let text = msg.into();
    match level {
        "ERROR" => error!(target: "workbench", %source, "{text}"),
        "WARN" => warn!(target: "workbench", %source, "{text}"),
        _ => info!(target: "workbench", %source, "{text}"),
    }
    ui.push_log(level, source, text);
}

struct ManagedSession {
    id: String,
    title: String,
    config: RdpSessionConfig,
    runner: Option<RdpClientRunner>,
    cmd_tx: mpsc::UnboundedSender<RdpCommand>,
    presenter: Arc<Mutex<Win32ViewportPresenter>>,
    state: SessionState,
    metrics: SessionMetrics,
    last_present: Option<(PresentStats, FrameSurfaceKind)>,
    scale_mode: ScaleMode,
    resolution_mode: ResolutionMode,
    render_backend: RenderBackend,
    frame_thread: Option<JoinHandle<()>>,
}

impl Drop for ManagedSession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(RdpCommand::Disconnect);
        self.runner.take();
        if let Ok(mut p) = self.presenter.lock() {
            let _ = p.detach();
        }
        // Never join `frame_thread` synchronously on the UI thread: if the session
        // is still connecting or `ui.run()` has exited, blocking here freezes the
        // window. Dropping the `JoinHandle` detaches it so the thread exits
        // asynchronously once `event_tx` closes.
        self.frame_thread.take();
    }
}

struct SessionManager {
    sessions: Vec<ManagedSession>,
    active_id: Option<String>,
    next_seq: u64,
    parent_hwnd: Option<RawHwnd>,
    viewport_rect: ViewportRect,
    viewport_visible: bool,
    default_backend: RenderBackend,
    default_scale_mode: ScaleMode,
    keyboard_capture_mode: KeyboardCaptureMode,
    shared_d3d11: Option<SharedD3d11Device>,
}

impl SessionManager {
    fn new(
        default_backend: RenderBackend,
        default_scale_mode: ScaleMode,
        keyboard_capture_mode: KeyboardCaptureMode,
        shared_d3d11: Option<SharedD3d11Device>,
    ) -> Self {
        Self {
            sessions: Vec::new(),
            active_id: None,
            next_seq: 1,
            parent_hwnd: None,
            viewport_rect: ViewportRect::new(0, 0, 1280, 720),
            viewport_visible: false,
            default_backend,
            default_scale_mode,
            keyboard_capture_mode,
            shared_d3d11,
        }
    }

    fn active_session(&self) -> Option<&ManagedSession> {
        let id = self.active_id.as_deref()?;
        self.sessions.iter().find(|s| s.id == id)
    }

    fn active_session_mut(&mut self) -> Option<&mut ManagedSession> {
        let id = self.active_id.as_deref()?.to_string();
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    fn attach_all_to_parent(&mut self, parent: RawHwnd, rect: ViewportRect, visible: bool) {
        self.parent_hwnd = Some(parent);
        self.viewport_rect = rect;
        self.viewport_visible = visible;
        let active_id = self.active_id.clone();

        for sess in &mut self.sessions {
            let is_active = active_id.as_deref() == Some(sess.id.as_str());
            if let Ok(mut p) = sess.presenter.lock() {
                if p.child_hwnd().is_none() {
                    if let Ok(child) = p.attach(parent, rect) {
                        let _ = p.set_visible(visible && is_active);
                        let _ = sess.cmd_tx.send(RdpCommand::AttachD3d11Device(p.device_handle()));
                        info!(session_id = %sess.id, child = child.as_isize(), "Attached session child HWND");
                    }
                }
            }
        }
    }

    fn create_and_connect(&mut self, req: ConnectRequest, ui: &WorkbenchUi) {
        let cfg = req.config;
        let seq = self.next_seq;
        self.next_seq += 1;
        let id = format!("sess-{seq}");
        let title = req
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| cfg.socket_addr_string());
        let scale_mode = req.scale_mode.unwrap_or(self.default_scale_mode);
        let render_backend = req.render_backend.unwrap_or(self.default_backend);
        let resolution_mode = req.resolution_mode.unwrap_or(ResolutionMode::Fixed {
            width: cfg.width.max(200),
            height: cfg.height.max(200),
        });

        let gpu_config = GpuDeviceConfig {
            backend: render_backend,
            ..GpuDeviceConfig::default()
        };
        let mut presenter_inner = Win32ViewportPresenter::new_with_shared_device(
            gpu_config,
            self.shared_d3d11.clone(),
        );
        if self.shared_d3d11.is_none() {
            self.shared_d3d11 = presenter_inner.shared_device();
        }
        presenter_inner.set_scale_mode(scale_mode);
        presenter_inner.set_keyboard_capture_mode(self.keyboard_capture_mode);

        let runner = match RdpClientRunner::spawn() {
            Ok(r) => r,
            Err(err) => {
                app_log(ui, "ERROR", "rdp", format!("启动 RDP 客户端线程失败: {err}"));
                return;
            }
        };
        let cmd_tx = runner.command_sender();
        let event_rx = runner.event_receiver().clone();

        {
            let input_tx = cmd_tx.clone();
            presenter_inner.set_input_callback(Some(Arc::new(move |ev| {
                let _ = input_tx.send(RdpCommand::Input(ev));
            })));
        }

        if let Some(parent) = self.parent_hwnd {
            if let Err(err) = presenter_inner.attach(parent, self.viewport_rect) {
                app_log(ui, "ERROR", "render", format!("创建原生视口失败: {err}"));
            } else {
                let _ = presenter_inner.set_visible(self.viewport_visible);
            }
        }

        let dev_handle = presenter_inner.device_handle();
        let _ = cmd_tx.send(RdpCommand::AttachD3d11Device(dev_handle));
        let _ = cmd_tx.send(RdpCommand::AttachSharedDib(Some(presenter_inner.shared_dib())));

        let presenter = Arc::new(Mutex::new(presenter_inner));
        let stats_cache = Arc::new(Mutex::new(Option::<(PresentStats, FrameSurfaceKind)>::None));

        let sess_id_for_thread = id.clone();
        let presenter_for_thread = Arc::clone(&presenter);
        let cmd_tx_for_thread = cmd_tx.clone();
        let stats_for_thread = Arc::clone(&stats_cache);

        let frame_thread = std::thread::Builder::new()
            .name(format!("rdp-presenter-{id}"))
            .spawn(move || {
                let mut last_present_ui_push = Instant::now() - Duration::from_secs(1);
                let mut last_metrics_ui_push = Instant::now() - Duration::from_secs(1);
                let mut last_present_at = Instant::now() - Duration::from_millis(16);
                let mut pending_event: Option<RdpEvent> = None;

                loop {
                    let event = match pending_event.take() {
                        Some(ev) => ev,
                        None => match event_rx.recv() {
                            Ok(ev) => ev,
                            Err(_) => break,
                        },
                    };
                    match event {
                        RdpEvent::Frame(first) => {
                            let mut frames = vec![first];
                            let deadline = last_present_at + Duration::from_millis(16);

                            // Drain any already-queued frames, and if we're within the 16ms
                            // 60fps frame window, coalesce additional frames until the tick.
                            loop {
                                let next = match event_rx.try_recv() {
                                    Ok(ev) => Some(ev),
                                    Err(crossbeam_channel::TryRecvError::Empty) => {
                                        let now = Instant::now();
                                        if now < deadline && frames.len() < 64 {
                                            event_rx.recv_deadline(deadline).ok()
                                        } else {
                                            None
                                        }
                                    }
                                    Err(crossbeam_channel::TryRecvError::Disconnected) => None,
                                };
                                let Some(ev) = next else { break };
                                match ev {
                                    RdpEvent::Frame(surface) => {
                                        frames.push(surface);
                                        if frames.len() >= 64 {
                                            break;
                                        }
                                    }
                                    RdpEvent::Pointer(update) => {
                                        let mut p = presenter_for_thread
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        p.set_pointer(update);
                                    }
                                    RdpEvent::DesktopResized { width, height } => {
                                        if let Ok(mut p) = presenter_for_thread.lock() {
                                            p.set_remote_resolution(width, height);
                                        }
                                    }
                                    other => {
                                        pending_event = Some(other);
                                        break;
                                    }
                                }
                            }

                            let kind = frames
                                .last()
                                .map(|f| f.kind())
                                .unwrap_or(FrameSurfaceKind::BgraDirty);
                            let present_res = {
                                let mut p = presenter_for_thread
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                p.present_batch(&frames)
                            };
                            last_present_at = Instant::now();

                            match present_res {
                                Ok(stats) => {
                                    if let Ok(mut cache) = stats_for_thread.lock() {
                                        *cache = Some((stats, kind));
                                    }

                                    if stats.fallback_occurred {
                                        warn!(session = %sess_id_for_thread, "D3D11 fell back to CPU GDI");
                                        let _ = cmd_tx_for_thread.send(RdpCommand::AttachD3d11Device(None));
                                        let sid = sess_id_for_thread.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            with_ui(|ui| {
                                                ui.push_log(
                                                    "WARN",
                                                    "render",
                                                    format!("[{sid}] D3D11 异常，已自动降级为纯 CPU (GDI)"),
                                                );
                                            });
                                            with_mgr(|mgr| {
                                                mgr.shared_d3d11 = None;
                                                if mgr.active_id.as_deref() == Some(sid.as_str()) {
                                                    with_ui(|ui| {
                                                        ui.set_gpu_adapter(None, ActiveRenderBackend::Cpu);
                                                    });
                                                }
                                            });
                                        });
                                    }

                                    let now = Instant::now();
                                    if now.duration_since(last_present_ui_push) >= Duration::from_millis(500) {
                                        last_present_ui_push = now;
                                        let sid = sess_id_for_thread.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            with_mgr(|mgr| {
                                                if let Some(s) = mgr.sessions.iter_mut().find(|s| s.id == sid) {
                                                    s.last_present = Some((stats, kind));
                                                }
                                                if mgr.active_id.as_deref() == Some(sid.as_str()) {
                                                    with_ui(|ui| ui.update_present_stats(&stats, kind));
                                                }
                                            });
                                        });
                                    }
                                }
                                Err(err) => {
                                    warn!(session = %sess_id_for_thread, error = %err, "Frame present failed");
                                }
                            }
                        }
                        RdpEvent::StateChanged(state) => {
                            let sid = sess_id_for_thread.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                with_mgr(|mgr| {
                                    let mut send_initial_resize = None;
                                    if let Some(s) = mgr.sessions.iter_mut().find(|s| s.id == sid) {
                                        s.state = state.clone();
                                        if state.is_connected()
                                            && s.resolution_mode == ResolutionMode::Dynamic
                                            && mgr.viewport_rect.width >= 200
                                            && mgr.viewport_rect.height >= 200
                                        {
                                            send_initial_resize = Some((
                                                s.cmd_tx.clone(),
                                                mgr.viewport_rect.width,
                                                mgr.viewport_rect.height,
                                            ));
                                        }
                                    }
                                    if let Some((tx, w, h)) = send_initial_resize {
                                        let _ = tx.send(RdpCommand::Resize { width: w, height: h });
                                    }
                                    with_ui(|ui| {
                                        mgr.sync_ui(ui);
                                        app_log(
                                            ui,
                                            "INFO",
                                            "rdp",
                                            format!("[{sid}] 会话状态变更: {:?}", state),
                                        );
                                    });
                                });
                            });
                        }
                        RdpEvent::Metrics(mut metrics) => {
                            let now = Instant::now();
                            if now.duration_since(last_metrics_ui_push) < Duration::from_millis(450) {
                                continue;
                            }
                            last_metrics_ui_push = now;

                            if let Ok(p) = presenter_for_thread.lock() {
                                metrics.active_backend = p.active_backend();
                                if let Some(adapter) = p.adapter_info() {
                                    metrics.gpu_name = adapter.name;
                                }
                            }
                            if let Ok(cache) = stats_for_thread.lock() {
                                if let Some((stats, _)) = *cache {
                                    metrics.present_time_ms = stats.present_time_us as f32 / 1000.0;
                                    metrics.frames_dropped = stats.dropped_frames;
                                }
                            }

                            let sid = sess_id_for_thread.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                with_mgr(|mgr| {
                                    if let Some(s) = mgr.sessions.iter_mut().find(|s| s.id == sid) {
                                        s.metrics = metrics.clone();
                                    }
                                    if mgr.active_id.as_deref() == Some(sid.as_str()) {
                                        with_ui(|ui| ui.update_metrics(&metrics));
                                    }
                                });
                            });
                        }
                        RdpEvent::DesktopResized { width, height } => {
                            if let Ok(mut p) = presenter_for_thread.lock() {
                                p.set_remote_resolution(width, height);
                            }
                        }
                        RdpEvent::Pointer(update) => {
                            let mut p = presenter_for_thread
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            p.set_pointer(update);
                        }
                        RdpEvent::Error(msg) => {
                            let sid = sess_id_for_thread.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                with_ui(|ui| {
                                    app_log(ui, "ERROR", "rdp", format!("[{sid}] {msg}"));
                                });
                            });
                        }
                    }
                }
            })
            .ok();

        let _ = cmd_tx.send(RdpCommand::Connect(cfg.clone()));

        let managed = ManagedSession {
            id: id.clone(),
            title: title.clone(),
            config: cfg,
            runner: Some(runner),
            cmd_tx,
            presenter,
            state: SessionState::Connecting,
            metrics: SessionMetrics::default(),
            last_present: None,
            scale_mode,
            resolution_mode,
            render_backend,
            frame_thread,
        };

        self.sessions.push(managed);
        self.switch_to(&id, ui);
        ui.set_show_launcher(false);
        app_log(ui, "INFO", "rdp", format!("[{id}] 正在连接到 {title} ..."));
    }

    fn switch_to(&mut self, id: &str, ui: &WorkbenchUi) {
        if !self.sessions.iter().any(|s| s.id == id) {
            return;
        }
        self.active_id = Some(id.to_string());
        for s in &self.sessions {
            let show = s.id == id && self.viewport_visible;
            if let Ok(mut p) = s.presenter.lock() {
                if show {
                    let _ = p.set_bounds(self.viewport_rect);
                }
                let _ = p.set_visible(show);
            }
        }
        self.sync_ui(ui);
    }

    fn close_session(&mut self, id: &str, ui: &WorkbenchUi) {
        if let Some(pos) = self.sessions.iter().position(|s| s.id == id) {
            let removed = self.sessions.remove(pos);
            app_log(ui, "INFO", "rdp", format!("[{}] 已关闭会话标签 {}", removed.id, removed.title));
            drop(removed);
        }

        if self.active_id.as_deref() == Some(id) {
            self.active_id = self.sessions.last().map(|s| s.id.clone());
        }

        if let Some(next_id) = self.active_id.clone() {
            ui.set_show_launcher(false);
            self.switch_to(&next_id, ui);
        } else {
            ui.set_show_launcher(true);
            ui.set_session_state(&SessionState::Disconnected);
            self.sync_ui(ui);
        }
    }

    fn set_viewport_bounds(&mut self, rect: ViewportRect) {
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        self.viewport_rect = rect;
        if let Some(sess) = self.active_session() {
            if let Ok(mut p) = sess.presenter.lock() {
                if let Err(err) = p.set_bounds(rect) {
                    if !matches!(err, CoreError::NotAttached) {
                        warn!(error = %err, ?rect, "set_bounds failed");
                    }
                }
            }
            if sess.state.is_connected()
                && sess.resolution_mode == ResolutionMode::Dynamic
                && rect.width >= 200
                && rect.height >= 200
            {
                let _ = sess.cmd_tx.send(RdpCommand::Resize {
                    width: rect.width,
                    height: rect.height,
                });
            }
        }
    }

    fn set_viewport_visible(&mut self, visible: bool) {
        self.viewport_visible = visible;
        let active_id = self.active_id.clone();
        for sess in &self.sessions {
            let show = visible && active_id.as_deref() == Some(sess.id.as_str());
            if let Ok(mut p) = sess.presenter.lock() {
                if show {
                    let _ = p.set_bounds(self.viewport_rect);
                }
                if let Err(err) = p.set_visible(show) {
                    if !matches!(err, CoreError::NotAttached) {
                        warn!(error = %err, show, "set_visible failed");
                    }
                }
            }
        }
    }

    fn sync_ui(&self, ui: &WorkbenchUi) {
        let tabs: Vec<SessionTabDescriptor> = self
            .sessions
            .iter()
            .map(|s| SessionTabDescriptor {
                id: s.id.clone(),
                title: s.title.clone(),
                host_label: s.config.socket_addr_string(),
                status: s.state.clone(),
                active: self.active_id.as_deref() == Some(s.id.as_str()),
            })
            .collect();
        ui.set_session_tabs(&tabs);

        if let Some(sess) = self.active_session() {
            ui.set_active_session_id(&sess.id);
            ui.set_active_host_label(sess.config.socket_addr_string());
            ui.set_session_state(&sess.state);
            ui.set_scale_mode(sess.scale_mode);
            ui.set_resolution_mode_index(resolution_mode_to_index(sess.resolution_mode));
            ui.set_render_backend(sess.render_backend);
            ui.update_metrics(&sess.metrics);
            if let Some((stats, kind)) = sess.last_present {
                ui.update_present_stats(&stats, kind);
            }
            if let Ok(p) = sess.presenter.lock() {
                ui.set_gpu_adapter(p.adapter_info().as_ref(), p.active_backend());
            }
        } else {
            ui.set_active_session_id("");
            ui.set_session_state(&SessionState::Disconnected);
        }
    }
}

#[derive(Debug, Clone)]
struct CliOptions {
    auto_connect: bool,
    backend: Option<RenderBackend>,
    host: Option<String>,
    port: Option<u16>,
    username: Option<String>,
    password: Option<String>,
    module: Option<String>,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            auto_connect: false,
            backend: None,
            host: None,
            port: None,
            username: None,
            password: None,
            module: None,
        }
    }
}

fn parse_cli_args<I: IntoIterator<Item = String>>(args: I) -> CliOptions {
    let mut opts = CliOptions::default();
    let mut iter = args.into_iter().skip(1);

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--auto-connect" => opts.auto_connect = true,
            "--backend" => {
                if let Some(val) = iter.next() {
                    opts.backend = Some(parse_backend_flag(&val));
                }
            }
            "--host" => opts.host = iter.next(),
            "--port" => {
                if let Some(val) = iter.next() {
                    if let Ok(port) = val.parse::<u16>() {
                        opts.port = Some(port);
                    }
                }
            }
            "--user" | "--username" => opts.username = iter.next(),
            "--pass" | "--password" => opts.password = iter.next(),
            "--module" => opts.module = iter.next(),
            other if other.starts_with("--backend=") => {
                opts.backend = Some(parse_backend_flag(&other["--backend=".len()..]));
            }
            other if other.starts_with("--module=") => {
                opts.module = Some(other["--module=".len()..].to_string());
            }
            _ => {}
        }
    }

    opts
}

fn parse_backend_flag(val: &str) -> RenderBackend {
    match val.trim().to_ascii_lowercase().as_str() {
        "cpu" | "gdi" | "force-cpu" | "forcecpu" => RenderBackend::ForceCpu,
        _ => RenderBackend::AutoD3d11,
    }
}

fn register_seed_non_rdp_modules(ui: &WorkbenchUi) {
    ui.register_extension_tool(ExtensionToolDescriptor {
        id: "script-runner".to_string(),
        title: "脚本终端".to_string(),
        subtitle: "Script Runner · 非 RDP 本地自动化脚本槽位".to_string(),
        category: "效率工具".to_string(),
        icon: "terminal".to_string(),
        version: "0.1.0".to_string(),
        badge: "PINNED".to_string(),
        description: "内置示例非 RDP 模块（已固定到左侧导航栏）：展示如何在不耦合 RDP 视口的情况下挂载本地脚本执行与自动化工作流。切换到本页时自动隐藏 Win32 视口。".to_string(),
        status: "就绪".to_string(),
        enabled: true,
        pinned_to_rail: true,
    });

    ui.register_extension_tool(ExtensionToolDescriptor {
        id: "clipboard-vault".to_string(),
        title: "剪贴板历史".to_string(),
        subtitle: "Clipboard Vault · 本地文本与片段历史管理".to_string(),
        category: "效率工具".to_string(),
        icon: "bookmark".to_string(),
        version: "0.1.0".to_string(),
        badge: "EXT".to_string(),
        description: "内置示例非 RDP 模块：用于集中检索和固定常用命令、账号说明与多段文本，完全运行于 Slint 纯 CPU 工作台内。".to_string(),
        status: "就绪".to_string(),
        enabled: true,
        pinned_to_rail: false,
    });

    ui.register_extension_tool(ExtensionToolDescriptor {
        id: "net-tools".to_string(),
        title: "网络诊断".to_string(),
        subtitle: "Net Tools · 端口探测、路由与延迟诊断".to_string(),
        category: "网络运维".to_string(),
        icon: "globe".to_string(),
        version: "0.1.0".to_string(),
        badge: "EXT".to_string(),
        description: "内置示例非 RDP 模块：独立于 RDP 会话运行的网络工具面板，支持未来扩展 Ping / TCP 探测 / TLS 证书检查等功能。".to_string(),
        status: "就绪".to_string(),
        enabled: true,
        pinned_to_rail: false,
    });
}

fn main() -> Result<()> {
    let log_sink = logging::init_logging();

    let cli = parse_cli_args(std::env::args());
    info!(?cli, log_path = %log_sink.log_path().display(), "Starting rdp-app workbench");

    let ui = Rc::new(WorkbenchUi::new().context("failed to initialize WorkbenchUi")?);
    UI_HANDLE.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&ui));
    });

    ui.set_log_file_path(&log_sink.log_path().display().to_string());
    if log_sink.is_persisted() {
        ui.push_log(
            "INFO",
            "log",
            format!("日志已持久化至: {}", log_sink.log_path().display()),
        );
    } else {
        ui.push_log("WARN", "log", "无法创建磁盘日志文件，仅输出到内存与标准错误");
    }

    // Load persisted settings & profiles.
    let mut saved_settings = storage::load_settings_or_default();
    if let Some(cli_backend) = cli.backend {
        saved_settings.default_backend = cli_backend;
    }
    ui.apply_settings(&saved_settings);

    let saved_profiles = storage::load_profiles_or_default();
    ui.set_profiles(saved_profiles);
    ui.on_profiles_changed(|profiles| {
        storage::save_profiles(&profiles);
    });

    register_seed_non_rdp_modules(&ui);

    // Probe initial GPU adapter for UI display before first session connects.
    let shared_d3d11 = {
        let probe = Win32ViewportPresenter::new(GpuDeviceConfig {
            backend: saved_settings.default_backend,
            ..GpuDeviceConfig::default()
        });
        ui.set_render_backend(saved_settings.default_backend);
        ui.set_gpu_adapter(probe.adapter_info().as_ref(), probe.active_backend());
        probe.shared_device()
    };

    if let Some(ref mod_id) = cli.module {
        ui.set_active_module(&AppModuleId::from_id_str(mod_id));
    }

    let mgr = Rc::new(RefCell::new(SessionManager::new(
        saved_settings.default_backend,
        saved_settings.default_scale_mode,
        saved_settings.keyboard_capture_mode,
        shared_d3d11,
    )));
    SESSION_MGR.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&mgr));
    });

    // Wire multi-session connect / disconnect / tab management.
    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_connect_with_options(move |req| {
            mgr_ref.borrow_mut().create_and_connect(req, &ui_weak);
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_disconnect(move || {
            let active_id = mgr_ref.borrow().active_id.clone();
            if let Some(id) = active_id {
                mgr_ref.borrow_mut().close_session(&id, &ui_weak);
            }
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_session_tab_selected(move |id| {
            ui_weak.set_show_launcher(false);
            mgr_ref.borrow_mut().switch_to(&id, &ui_weak);
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_session_tab_closed(move |id| {
            mgr_ref.borrow_mut().close_session(&id, &ui_weak);
        });
    }

    {
        let ui_weak = Rc::clone(&ui);
        ui.on_new_session_tab_requested(move || {
            ui_weak.set_show_launcher(true);
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        ui.on_send_ctrl_alt_del(move || {
            if let Some(sess) = mgr_ref.borrow().active_session() {
                let _ = sess.cmd_tx.send(RdpCommand::SendCtrlAltDel);
            }
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_scale_mode_changed(move |mode| {
            let mut m = mgr_ref.borrow_mut();
            m.default_scale_mode = mode;
            if let Some(sess) = m.active_session_mut() {
                sess.scale_mode = mode;
                if let Ok(mut p) = sess.presenter.lock() {
                    p.set_scale_mode(mode);
                }
            }
            app_log(&ui_weak, "INFO", "render", format!("缩放模式已切换为 {mode:?}"));
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_resolution_mode_changed(move |idx| {
            let mut m = mgr_ref.borrow_mut();
            let vp_rect = m.viewport_rect;
            if let Some(sess) = m.active_session_mut() {
                let mode = index_to_resolution_mode(idx, &sess.config);
                sess.resolution_mode = mode;
                if sess.state.is_connected() {
                    let (w, h) = match mode {
                        ResolutionMode::Dynamic => (vp_rect.width, vp_rect.height),
                        ResolutionMode::Fixed { width, height } => (width, height),
                    };
                    if w >= 200 && h >= 200 {
                        let _ = sess.cmd_tx.send(RdpCommand::Resize { width: w, height: h });
                    }
                }
                app_log(&ui_weak, "INFO", "rdp", format!("分辨率策略已切换为 {mode:?}"));
            }
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_backend_changed(move |backend| {
            let mut m = mgr_ref.borrow_mut();
            m.default_backend = backend;
            let mut new_shared = None;
            if let Some(sess) = m.active_session_mut() {
                sess.render_backend = backend;
                let result = {
                    let mut p = sess
                        .presenter
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let active = p.set_backend(backend);
                    let adapter = p.adapter_info();
                    let dev_handle = p.device_handle();
                    new_shared = p.shared_device();
                    (active, adapter, dev_handle)
                };
                match result.0 {
                    Ok(active) => {
                        let _ = sess.cmd_tx.send(RdpCommand::AttachD3d11Device(result.2));
                        ui_weak.set_gpu_adapter(result.1.as_ref(), active);
                        app_log(
                            &ui_weak,
                            "INFO",
                            "render",
                            format!("渲染后端已切换为 {}", active.as_str()),
                        );
                    }
                    Err(err) => {
                        app_log(&ui_weak, "ERROR", "render", format!("切换渲染后端失败: {err}"));
                    }
                }
            }
            if m.shared_d3d11.is_none() {
                m.shared_d3d11 = new_shared;
            }
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        ui.on_viewport_geometry_changed(move |rect, _scale| {
            mgr_ref.borrow_mut().set_viewport_bounds(rect);
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        ui.on_viewport_visibility_changed(move |visible| {
            mgr_ref.borrow_mut().set_viewport_visible(visible);
        });
    }

    {
        let ui_weak = Rc::clone(&ui);
        ui.on_fullscreen_toggled(move |fullscreen| {
            ui_weak.window().set_fullscreen(fullscreen);
        });
    }

    {
        let mgr_ref = Rc::clone(&mgr);
        let ui_weak = Rc::clone(&ui);
        ui.on_settings_changed(move |settings| {
            storage::save_settings(&settings);
            {
                let mut m = mgr_ref.borrow_mut();
                m.default_backend = settings.default_backend;
                m.default_scale_mode = settings.default_scale_mode;
                m.keyboard_capture_mode = settings.keyboard_capture_mode;
                for sess in &mut m.sessions {
                    if let Ok(mut p) = sess.presenter.lock() {
                        p.set_keyboard_capture_mode(settings.keyboard_capture_mode);
                    }
                }
            }
            app_log(
                &ui_weak,
                "INFO",
                "settings",
                format!(
                    "设置已更新并保存 · 默认后端 {:?}, 缩放 {:?}, 键盘模式 {:?}, EGFX={}",
                    settings.default_backend,
                    settings.default_scale_mode,
                    settings.keyboard_capture_mode,
                    settings.default_enable_egfx
                ),
            );
        });
    }

    {
        let ui_weak = Rc::clone(&ui);
        ui.on_custom_module_activated(move |module_id| {
            app_log(
                &ui_weak,
                "INFO",
                "module",
                format!("已打开非 RDP 扩展模块: {}", module_id.as_str()),
            );
        });
    }

    {
        let log_dir = log_sink.log_dir().to_path_buf();
        ui.on_open_log_dir(move || {
            logging::open_log_directory(&log_dir);
        });
    }

    // Background 1 Hz process CPU% & memory telemetry thread.
    let (shutdown_tx, shutdown_rx) = crossbeam_channel::bounded::<()>(1);
    let telemetry_thread = std::thread::Builder::new()
        .name("rdp-proc-telemetry".to_string())
        .spawn(move || {
            let mut monitor = ProcessMonitor::new();
            let mut last_cpu_tenths: Option<i32> = None;
            let mut last_mem_mb: Option<i32> = None;
            loop {
                match shutdown_rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                        let sample = monitor.sample();
                        let cpu_tenths = (sample.cpu_percent.max(0.0) * 10.0).round() as i32;
                        let mem_mb = sample.memory_mb.max(0.0).round() as i32;
                        if last_cpu_tenths == Some(cpu_tenths) && last_mem_mb == Some(mem_mb) {
                            continue;
                        }
                        last_cpu_tenths = Some(cpu_tenths);
                        last_mem_mb = Some(mem_mb);
                        let _ = slint::invoke_from_event_loop(move || {
                            with_ui(|ui| {
                                ui.update_process_stats(sample.cpu_percent, sample.memory_mb);
                            });
                        });
                    }
                }
            }
        })
        .context("failed to spawn rdp-proc-telemetry thread")?;

    // Defer parent HWND capture until winit creates the native Win32 HWND inside `ui.run()`.
    let attach_timer = Rc::new(slint::Timer::default());
    {
        let timer_ref = Rc::clone(&attach_timer);
        let ui_ref = Rc::clone(&ui);
        let mgr_ref = Rc::clone(&mgr);
        let cli_attach = cli.clone();
        let attached_flag = RefCell::new(false);

        attach_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
            if *attached_flag.borrow() {
                timer_ref.stop();
                return;
            }

            let Ok(parent_hwnd) = ui_ref.native_hwnd() else {
                return;
            };
            if parent_hwnd.is_null() {
                return;
            }

            *attached_flag.borrow_mut() = true;
            timer_ref.stop();

            let initial_rect = ui_ref.current_viewport_rect();
            let visible = ui_ref.is_viewport_visible();
            mgr_ref
                .borrow_mut()
                .attach_all_to_parent(parent_hwnd, initial_rect, visible);

            if cli_attach.auto_connect {
                let mut cfg = RdpSessionConfig::local_test();
                if let Some(ref h) = cli_attach.host {
                    cfg.host = h.clone();
                }
                if let Some(p) = cli_attach.port {
                    cfg.port = p;
                }
                if let Some(ref u) = cli_attach.username {
                    cfg.username = u.clone();
                }
                if let Some(ref pw) = cli_attach.password {
                    cfg.password = pw.clone();
                }
                mgr_ref.borrow_mut().create_and_connect(
                    ConnectRequest {
                        config: cfg,
                        title: None,
                        scale_mode: None,
                        render_backend: None,
                        resolution_mode: None,
                    },
                    &ui_ref,
                );
            }
        });
    }

    let run_res = ui.run();
    attach_timer.stop();

    let _ = shutdown_tx.send(());
    SESSION_MGR.with(|cell| {
        *cell.borrow_mut() = None;
    });
    UI_HANDLE.with(|cell| {
        *cell.borrow_mut() = None;
    });
    drop(mgr);

    let _ = telemetry_thread.join();

    run_res.context("Slint event loop terminated with error")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_flag_parsing_supports_auto_connect_and_backends() {
        let opts = parse_cli_args([
            "rdp-app".to_string(),
            "--auto-connect".to_string(),
            "--backend".to_string(),
            "cpu".to_string(),
            "--host".to_string(),
            "10.0.0.5".to_string(),
            "--port".to_string(),
            "3390".to_string(),
        ]);
        assert!(opts.auto_connect);
        assert_eq!(opts.backend, Some(RenderBackend::ForceCpu));
        assert_eq!(opts.host.as_deref(), Some("10.0.0.5"));
        assert_eq!(opts.port, Some(3390));

        let opts2 = parse_cli_args(["rdp-app".to_string(), "--backend=d3d11".to_string()]);
        assert!(!opts2.auto_connect);
        assert_eq!(opts2.backend, Some(RenderBackend::AutoD3d11));
    }

    #[test]
    fn resolution_mode_roundtrips_correctly() {
        let cfg = RdpSessionConfig::local_test();
        assert_eq!(index_to_resolution_mode(0, &cfg), ResolutionMode::Dynamic);
        assert_eq!(
            index_to_resolution_mode(1, &cfg),
            ResolutionMode::Fixed { width: 1920, height: 1080 }
        );
        assert_eq!(
            index_to_resolution_mode(2, &cfg),
            ResolutionMode::Fixed { width: 1600, height: 900 }
        );
        assert_eq!(
            index_to_resolution_mode(3, &cfg),
            ResolutionMode::Fixed { width: 1280, height: 720 }
        );
        assert_eq!(resolution_mode_to_index(ResolutionMode::Dynamic), 0);
        assert_eq!(
            resolution_mode_to_index(ResolutionMode::Fixed { width: 1920, height: 1080 }),
            1
        );
    }
}
