//! Async IronRDP session lifecycle: TCP -> X.224 -> TLS -> CredSSP/NLA -> ActiveStage (EGFX + DisplayControl + FastPath).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_connector::{
    BitmapConfig, ClientConnector, Config, Credentials, DesktopSize, ServerName,
    connection_activation::{ConnectionActivationFactory, ConnectionActivationState},
    sspi::generator::NetworkRequest,
};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::GraphicsPipelineClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::gcc;
use ironrdp_pdu::geometry::Rectangle as _;
use ironrdp_pdu::rdp::capability_sets::{BitmapCodecs, MajorPlatformType};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tls::CertificateValidation;
use ironrdp_tokio::{FramedWrite as _, NetworkClient, TokioFramed, single_sequence_step_read};
use rdp_core::{
    ActiveRenderBackend, BgraPatch, CoreError, CoreResult, D3d11DeviceHandle, DirtyRect,
    FrameBytes, FrameSurface, InputEvent, PointerUpdate, RdpCommand, RdpEvent, RdpSessionConfig,
    SessionMetrics, SessionState, SharedDibBuffer, VideoDecoderHook,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::decoder::D3d11VaDecoderHook;
use crate::egfx::{
    EgfxState, build_egfx_client_with_dib, create_egfx_decoder_and_factory,
    damage_regions_to_dirty_rects,
};
use crate::input::InputTranslator;

struct NoopNetworkClient;

impl NetworkClient for NoopNetworkClient {
    async fn send(
        &mut self,
        _network_request: &NetworkRequest,
    ) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        Err(ironrdp_connector::general_err!(
            "external network client not configured (NTLM/CredSSP does not require KDC proxy)"
        ))
    }
}

/// Validates an [`RdpSessionConfig`] before attempting a TCP connection.
pub fn validate_config(config: &RdpSessionConfig) -> CoreResult<()> {
    if config.host.trim().is_empty() {
        return Err(CoreError::InvalidArgument(
            "host must not be empty".to_string(),
        ));
    }
    if config.port == 0 {
        return Err(CoreError::InvalidArgument(
            "port must be greater than 0".to_string(),
        ));
    }
    if config.width < 200 || config.width > 8192 || config.height < 200 || config.height > 8192 {
        return Err(CoreError::InvalidArgument(format!(
            "desktop resolution {}x{} out of valid RDP range (200..=8192)",
            config.width, config.height
        )));
    }
    if !matches!(config.color_depth, 15 | 16 | 24 | 32) {
        return Err(CoreError::InvalidArgument(format!(
            "unsupported color_depth {} (expected 15, 16, 24, or 32)",
            config.color_depth
        )));
    }
    Ok(())
}

/// Builds an [`ironrdp_connector::Config`] from [`RdpSessionConfig`].
pub fn build_connector_config(config: &RdpSessionConfig) -> Config {
    let (width, height) = MonitorLayoutEntry::adjust_display_size(config.width, config.height);
    let width = u16::try_from(width).unwrap_or(1920);
    let height = u16::try_from(height).unwrap_or(1080);

    Config {
        desktop_size: DesktopSize { width, height },
        monitor_layout: None,
        desktop_scale_factor: 100,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: config.username.clone(),
            password: config.password.clone(),
        },
        domain: config.domain.clone().filter(|d| !d.is_empty()),
        client_build: 0,
        client_name: "rdp-client".to_string(),
        keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0409,
        connection_type: gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: u32::from(config.color_depth),
            codecs: BitmapCodecs(Vec::new()),
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
        platform: MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::default(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: config.enable_egfx,
    }
}

/// Top-level async worker loop that accepts [`RdpCommand`]s and runs RDP sessions cleanly.
pub async fn run_client_loop(
    cmd_rx: mpsc::UnboundedReceiver<RdpCommand>,
    event_tx: crossbeam_channel::Sender<RdpEvent>,
) {
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    run_client_loop_with_cancel(cmd_rx, event_tx, cancel_rx).await;
}

/// Top-level async worker loop with an explicit cancellation watch receiver so dropping
/// [`crate::RdpClientRunner`] immediately aborts any in-flight connect, handshake, or write.
pub async fn run_client_loop_with_cancel(
    mut cmd_rx: mpsc::UnboundedReceiver<RdpCommand>,
    event_tx: crossbeam_channel::Sender<RdpEvent>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut attached_device: Option<D3d11DeviceHandle> = None;
    let mut attached_dib: Option<Arc<Mutex<SharedDibBuffer>>> = None;

    loop {
        let maybe_cmd = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancel_rx) => {
                info!("RDP client cancelled; exiting worker loop");
                break;
            }
            cmd = cmd_rx.recv() => cmd,
        };
        let Some(cmd) = maybe_cmd else {
            break;
        };

        match cmd {
            RdpCommand::AttachD3d11Device(handle) => {
                attached_device = handle;
            }
            RdpCommand::AttachSharedDib(dib) => {
                attached_dib = dib;
            }
            RdpCommand::Connect(config) => {
                let result = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_rx) => {
                        info!("RDP session cancelled; aborting active/connecting session");
                        break;
                    }
                    res = run_single_session(
                        config,
                        &mut cmd_rx,
                        &event_tx,
                        &mut attached_device,
                        &mut attached_dib,
                    ) => res,
                };

                if let Err(err) = result {
                    error!(%err, "RDP session ended with error");
                    let _ = event_tx.send(RdpEvent::Error(err.to_string()));
                    let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Failed(
                        err.to_string(),
                    )));
                } else {
                    let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Disconnected));
                }
            }
            RdpCommand::Disconnect => {
                let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Disconnected));
            }
            _ => {
                // Ignore Input / Resize / SendCtrlAltDel while disconnected.
            }
        }
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
}

async fn run_with_disconnect_abort<F, T>(
    cmd_rx: &mut mpsc::UnboundedReceiver<RdpCommand>,
    attached_device: &mut Option<D3d11DeviceHandle>,
    attached_dib: &mut Option<Arc<Mutex<SharedDibBuffer>>>,
    fut: F,
) -> CoreResult<Option<T>>
where
    F: std::future::Future<Output = CoreResult<T>>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    None | Some(RdpCommand::Disconnect) => {
                        info!("Disconnect requested during RDP connection setup; aborting");
                        return Ok(None);
                    }
                    Some(RdpCommand::AttachD3d11Device(handle)) => {
                        *attached_device = handle;
                    }
                    Some(RdpCommand::AttachSharedDib(dib)) => {
                        *attached_dib = dib;
                    }
                    Some(_) => {}
                }
            }
            res = &mut fut => return res.map(Some),
        }
    }
}

async fn run_single_session(
    config: RdpSessionConfig,
    cmd_rx: &mut mpsc::UnboundedReceiver<RdpCommand>,
    event_tx: &crossbeam_channel::Sender<RdpEvent>,
    attached_device: &mut Option<D3d11DeviceHandle>,
    attached_dib: &mut Option<Arc<Mutex<SharedDibBuffer>>>,
) -> CoreResult<()> {
    validate_config(&config)?;

    let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Connecting));

    let addr = config.socket_addr_string();
    let prefer_hw_decode = config.prefer_hw_decode;
    info!(%addr, user = %config.username, egfx = config.enable_egfx, prefer_hw_decode, "Connecting to RDP server");

    let egfx_state = EgfxState::new();
    let egfx_state_for_connect = Arc::clone(&egfx_state);
    let d3d11_for_egfx = if prefer_hw_decode {
        attached_device.clone()
    } else {
        None
    };
    egfx_state.set_gpu_zero_copy(d3d11_for_egfx.is_some());
    let egfx_event_tx = Some(event_tx.clone());
    let dib_for_egfx = attached_dib.clone();

    let Some((mut framed, connection_result)) = run_with_disconnect_abort(cmd_rx, attached_device, attached_dib, async {
        let tcp_stream = TcpStream::connect(&addr)
            .await
            .map_err(|e| CoreError::Session(format!("TCP connect to {addr} failed: {e}")))?;
        let _ = tcp_stream.set_nodelay(true);
        let client_addr = tcp_stream
            .local_addr()
            .map_err(|e| CoreError::Session(format!("failed to get local socket addr: {e}")))?;

        let mut drdynvc = DrdynvcClient::new();
        if config.enable_egfx {
            let avc420_only = std::env::var_os("RDP_AVC420_ONLY").is_some_and(|v| v == "1");
            drdynvc = drdynvc.with_dynamic_channel(build_egfx_client_with_dib(
                egfx_state_for_connect,
                true,
                d3d11_for_egfx,
                egfx_event_tx,
                avc420_only,
                dib_for_egfx,
            ));
        }
        drdynvc = drdynvc.with_dynamic_channel(DisplayControlClient::new(|caps| {
            info!(?caps, "DisplayControl dynamic channel ready");
            Ok(Vec::new())
        }));

        let connector_config = build_connector_config(&config);
        let mut connector = ClientConnector::new(connector_config, client_addr)
            .with_static_channel(drdynvc);

        let mut framed = TokioFramed::new(tcp_stream);

        // Phase 1: X.224 Connection Request / Confirm
        let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector)
            .await
            .map_err(|e| CoreError::Session(format!("X.224 connect_begin failed: {e}")))?;

        let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Authenticating));

        // Phase 2: TLS upgrade (accepting self-signed certs if configured)
        let cert_policy = if config.accept_invalid_certs {
            CertificateValidation::DangerouslyAcceptInvalidCertificate
        } else {
            CertificateValidation::Strict
        };

        let (stream, leftover) = framed.into_inner();
        let (tls_stream, tls_cert) =
            ironrdp_tls::upgrade_with_certificate_validation(stream, &config.host, cert_policy)
                .await
                .map_err(|e| CoreError::Session(format!("TLS handshake failed: {e}")))?;

        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .ok_or_else(|| CoreError::Session("failed to extract TLS server public key".to_string()))?
            .to_vec();

        let mut framed = TokioFramed::new_with_leftover(tls_stream, leftover);

        // Phase 3: CredSSP / NLA + MCS + Capability Exchange
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let mut network_client = NoopNetworkClient;
        let server_name = ServerName::new(config.host.clone());

        let connection_result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut network_client,
            server_name,
            server_public_key,
            None,
        )
        .await
        .and_then(|outcome| outcome.into_connected())
        .map_err(|e| CoreError::Session(format!("RDP authentication/finalization failed: {e}")))?;

        Ok((framed, connection_result))
    })
    .await?
    else {
        return Ok(());
    };

    let mut decoder_hook = D3d11VaDecoderHook::new(prefer_hw_decode);
    if let Some(handle) = attached_device.clone() {
        let _ = decoder_hook.attach_d3d11_device(Some(handle));
    }

    let desktop_w = u32::from(connection_result.desktop_size.width);
    let desktop_h = u32::from(connection_result.desktop_size.height);
    info!(width = desktop_w, height = desktop_h, "RDP session connected");

    let mut image = DecodedImage::new(
        PixelFormat::BgrX32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );
    let activation_factory = connection_result.activation_factory;
    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    let mut input_translator = InputTranslator::new();
    let frame_pool = FrameBufferPool::new(8);

    let _ = event_tx.send(RdpEvent::StateChanged(SessionState::Connected));
    let _ = event_tx.send(RdpEvent::DesktopResized {
        width: desktop_w,
        height: desktop_h,
    });

    let mut current_desktop_size = (desktop_w, desktop_h);
    let mut pending_resize: Option<(u32, u32)> = None;
    let mut pending_cmd: Option<RdpCommand> = None;
    let resize_sleep = tokio::time::sleep(Duration::from_secs(86400));
    tokio::pin!(resize_sleep);
    let mut resize_timer_active = false;

    // Telemetry accumulators
    let mut metrics_tick = tokio::time::interval(Duration::from_millis(500));
    metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_metrics_at = Instant::now();
    let mut frames_in_window: u64 = 0;
    let mut bytes_in_window: u64 = 0;
    let mut total_frames: u64 = 0;

    loop {
        tokio::select! {
            _ = &mut resize_sleep, if resize_timer_active => {
                resize_timer_active = false;
                if let Some((adj_w, adj_h)) = pending_resize.take() {
                    if (adj_w, adj_h) != current_desktop_size {
                        if let Some(res) = active_stage.encode_resize(adj_w, adj_h, None, None) {
                            match res {
                                Ok(frame) => {
                                    info!(width = adj_w, height = adj_h, "Sending debounced DisplayControl resize");
                                    framed
                                        .write_all(&frame)
                                        .await
                                        .map_err(|e| CoreError::Session(format!("resize write failed: {e}")))?;
                                }
                                Err(err) => warn!(%err, "Failed to encode DisplayControl resize"),
                            }
                        } else {
                            debug!("DisplayControl channel not ready yet for resize");
                        }
                    }
                }
            }
            pdu_res = framed.read_pdu() => {
                let (action, payload) = match pdu_res {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        info!("RDP server closed connection cleanly (EOF)");
                        break;
                    }
                    Err(e) => {
                        return Err(CoreError::Session(format!("RDP read error: {e}")));
                    }
                };

                bytes_in_window = bytes_in_window.saturating_add(payload.len() as u64);

                let outputs = active_stage
                    .process(&mut image, action, &payload, None)
                    .map_err(|e| CoreError::Session(format!("ActiveStage process error: {e}")))?;

                let damage = active_stage.take_damage_regions();
                let mut should_terminate = false;
                let mut batch_graphics_region: Option<ironrdp_pdu::geometry::InclusiveRectangle> = None;

                for output in outputs {
                    match output {
                        ActiveStageOutput::ResponseFrame(frame) => {
                            framed
                                .write_all(&frame)
                                .await
                                .map_err(|e| CoreError::Session(format!("RDP write error: {e}")))?;
                        }
                        ActiveStageOutput::GraphicsUpdate(region) => {
                            batch_graphics_region = Some(match batch_graphics_region {
                                Some(acc) => acc.union(&region),
                                None => region,
                            });
                        }
                        ActiveStageOutput::DeactivateAll => {
                            info!("Server requested Deactivation-Reactivation sequence");
                            let Some(reactivated) = run_with_disconnect_abort(
                                cmd_rx,
                                attached_device,
                                attached_dib,
                                run_reactivation(&mut framed, &activation_factory),
                            )
                            .await?
                            else {
                                should_terminate = true;
                                break;
                            };
                            let new_w = u32::from(reactivated.desktop_size.width);
                            let new_h = u32::from(reactivated.desktop_size.height);
                            image = DecodedImage::new(
                                PixelFormat::BgrX32,
                                reactivated.desktop_size.width,
                                reactivated.desktop_size.height,
                            );
                            if !active_stage.reactivate(
                                activation_factory.io_channel_id(),
                                activation_factory.user_channel_id(),
                                reactivated.share_id,
                                reactivated.enable_server_pointer,
                                reactivated.pointer_software_rendering,
                                reactivated.static_channel_chunk_size,
                            ) {
                                return Err(CoreError::Session(
                                    "reactivation failed: invalid static channel chunk size".to_string(),
                                ));
                            }
                            pending_cmd = None;
                            input_translator = InputTranslator::new();
                            egfx_state.reset();
                            batch_graphics_region = None;
                            let _ = event_tx.send(RdpEvent::DesktopResized {
                                width: new_w,
                                height: new_h,
                            });
                            current_desktop_size = (new_w, new_h);
                            break;
                        }
                        ActiveStageOutput::PointerDefault => {
                            let _ = event_tx.send(RdpEvent::Pointer(PointerUpdate::Default));
                        }
                        ActiveStageOutput::PointerHidden => {
                            let _ = event_tx.send(RdpEvent::Pointer(PointerUpdate::Hidden));
                        }
                        ActiveStageOutput::PointerPosition { x, y } => {
                            let _ = event_tx.send(RdpEvent::Pointer(PointerUpdate::Position { x, y }));
                        }
                        ActiveStageOutput::PointerBitmap(ptr) => {
                            let _ = event_tx.send(RdpEvent::Pointer(PointerUpdate::Bitmap {
                                width: ptr.width,
                                height: ptr.height,
                                hotspot_x: ptr.hotspot_x,
                                hotspot_y: ptr.hotspot_y,
                                rgba: Arc::from(ptr.bitmap_data.as_slice()),
                            }));
                        }
                        ActiveStageOutput::Terminate(reason) => {
                            info!(%reason, "RDP session terminated");
                            should_terminate = true;
                        }
                        _ => {}
                    }
                }

                if should_terminate {
                    break;
                }

                if let Some(region) = batch_graphics_region {
                    emit_graphics_update(
                        &image,
                        &damage,
                        &region,
                        &frame_pool,
                        event_tx,
                        &mut frames_in_window,
                        &mut total_frames,
                    );
                }
            }

            maybe_cmd = next_coalesced_command(&mut pending_cmd, cmd_rx) => {
                let Some(cmd) = maybe_cmd else {
                    info!("Command channel closed; disconnecting RDP session");
                    break;
                };

                match cmd {
                    RdpCommand::Disconnect => {
                        info!("Disconnect requested by user");
                        let _ = tokio::time::timeout(Duration::from_millis(150), async {
                            let release_events = input_translator.release_all();
                            if !release_events.is_empty() {
                                if let Ok(outputs) = active_stage.process_fastpath_input(&mut image, &release_events) {
                                    for output in outputs {
                                        if let ActiveStageOutput::ResponseFrame(frame) = output {
                                            let _ = framed.write_all(&frame).await;
                                        }
                                    }
                                }
                            }
                            if let Ok(outputs) = active_stage.graceful_shutdown() {
                                for output in outputs {
                                    if let ActiveStageOutput::ResponseFrame(frame) = output {
                                        let _ = framed.write_all(&frame).await;
                                    }
                                }
                            }
                        })
                        .await;
                        break;
                    }
                    RdpCommand::Input(input_event) => {
                        let fp_events = input_translator.translate(input_event);
                        if !fp_events.is_empty() {
                            let outputs = active_stage
                                .process_fastpath_input(&mut image, &fp_events)
                                .map_err(|e| CoreError::Session(format!("input encode failed: {e}")))?;
                            let damage = active_stage.take_damage_regions();
                            for output in outputs {
                                match output {
                                    ActiveStageOutput::ResponseFrame(frame) => {
                                        framed
                                            .write_all(&frame)
                                            .await
                                            .map_err(|e| CoreError::Session(format!("input write failed: {e}")))?;
                                    }
                                    ActiveStageOutput::GraphicsUpdate(region) => {
                                        emit_graphics_update(
                                            &image,
                                            &damage,
                                            &region,
                                            &frame_pool,
                                            event_tx,
                                            &mut frames_in_window,
                                            &mut total_frames,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    RdpCommand::SendCtrlAltDel => {
                        let fp_events = input_translator.ctrl_alt_del();
                        if let Ok(outputs) = active_stage.process_fastpath_input(&mut image, &fp_events) {
                            for output in outputs {
                                if let ActiveStageOutput::ResponseFrame(frame) = output {
                                    framed
                                        .write_all(&frame)
                                        .await
                                        .map_err(|e| CoreError::Session(format!("ctrl+alt+del write failed: {e}")))?;
                                }
                            }
                        }
                    }
                    RdpCommand::Resize { width, height } => {
                        if !(200..=8192).contains(&width) || !(200..=8192).contains(&height) {
                            warn!(width, height, "Ignoring out-of-range Resize command (expected 200..=8192)");
                        } else {
                            let (adj_w, adj_h) = MonitorLayoutEntry::adjust_display_size(width, height);
                            if (adj_w, adj_h) == current_desktop_size {
                                pending_resize = None;
                                resize_timer_active = false;
                            } else {
                                pending_resize = Some((adj_w, adj_h));
                                resize_sleep
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + Duration::from_millis(450));
                                resize_timer_active = true;
                            }
                        }
                    }
                    RdpCommand::AttachSharedDib(dib) => {
                        *attached_dib = dib;
                    }
                    RdpCommand::AttachD3d11Device(handle) => {
                        *attached_device = handle.clone();
                        let _ = decoder_hook.attach_d3d11_device(handle.clone());
                        let egfx_dev = if prefer_hw_decode { handle } else { None };
                        egfx_state.set_gpu_zero_copy(egfx_dev.is_some());
                        if let Some(mut gfx) =
                            active_stage.get_dvc_mut::<GraphicsPipelineClient>()
                        {
                            let (dec, factory) =
                                create_egfx_decoder_and_factory(&egfx_state, egfx_dev, true);
                            gfx.processor_mut().replace_h264_decoder(dec, factory);
                        }
                    }
                    RdpCommand::Connect(_) => {
                        warn!("Ignoring Connect command while a session is already active");
                    }
                }
            }

            _ = metrics_tick.tick() => {
                let elapsed = last_metrics_at.elapsed().as_secs_f32().max(0.001);
                let fps = (frames_in_window as f32) / elapsed;
                let bandwidth_kbps = ((bytes_in_window as f32) * 8.0 / 1000.0) / elapsed;
                frames_in_window = 0;
                bytes_in_window = 0;
                last_metrics_at = Instant::now();

                let (egfx_w, egfx_h) = egfx_state.output_dimensions();
                let remote_width = if egfx_w > 0 { egfx_w } else { u32::from(image.width()) };
                let remote_height = if egfx_h > 0 { egfx_h } else { u32::from(image.height()) };

                let gpu_name = decoder_hook
                    .attached_device()
                    .map(|d| d.adapter_info().name.clone())
                    .unwrap_or_default();

                let metrics = SessionMetrics {
                    fps,
                    present_time_ms: 0.0,
                    bandwidth_kbps,
                    egfx_active: egfx_state.is_active(),
                    hw_decode_active: decoder_hook.is_hardware_accelerated(),
                    active_backend: if decoder_hook.attached_device().is_some() {
                        ActiveRenderBackend::D3d11
                    } else {
                        ActiveRenderBackend::Cpu
                    },
                    remote_width,
                    remote_height,
                    gpu_name,
                    frames_presented: total_frames,
                    frames_dropped: 0,
                    h264_updates: egfx_state.h264_updates(),
                    bitmap_updates: egfx_state.bitmap_updates(),
                    last_codec: egfx_state.last_codec_name().to_string(),
                    decoder_name: egfx_state.decoder_name().to_string(),
                };
                let _ = event_tx.send(RdpEvent::Metrics(metrics));
            }
        }
    }

    Ok(())
}

/// Receives the next command from `pending_cmd` or `cmd_rx`, coalescing any consecutive
/// queued `InputEvent::MouseMove` commands so only the latest coordinate is encoded and sent.
async fn next_coalesced_command(
    pending_cmd: &mut Option<RdpCommand>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RdpCommand>,
) -> Option<RdpCommand> {
    let cmd = match pending_cmd.take() {
        Some(cmd) => cmd,
        None => cmd_rx.recv().await?,
    };

    match cmd {
        RdpCommand::Input(InputEvent::MouseMove { mut x, mut y }) => {
            while let Ok(next) = cmd_rx.try_recv() {
                match next {
                    RdpCommand::Input(InputEvent::MouseMove { x: nx, y: ny }) => {
                        x = nx;
                        y = ny;
                    }
                    other => {
                        *pending_cmd = Some(other);
                        break;
                    }
                }
            }
            Some(RdpCommand::Input(InputEvent::MouseMove { x, y }))
        }
        other => Some(other),
    }
}

struct FrameBufferPool {
    tx: crossbeam_channel::Sender<Vec<u8>>,
    rx: crossbeam_channel::Receiver<Vec<u8>>,
}

impl FrameBufferPool {
    fn new(capacity: usize) -> Self {
        let (tx, rx) = crossbeam_channel::bounded(capacity);
        Self { tx, rx }
    }

    fn checkout(&self, min_len: usize) -> Vec<u8> {
        let mut buf = self.rx.try_recv().unwrap_or_default();
        buf.clear();
        if buf.capacity() < min_len {
            buf.reserve(min_len - buf.capacity());
        }
        buf
    }

    fn wrap(&self, buf: Vec<u8>) -> FrameBytes {
        let len = buf.len();
        FrameBytes::pooled(buf, len, self.tx.clone())
    }
}

fn union_dirty_rects(rects: &[DirtyRect], max_w: u32, max_h: u32) -> Option<DirtyRect> {
    let first = rects.first()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x.saturating_add(first.width);
    let mut max_y = first.y.saturating_add(first.height);
    for r in &rects[1..] {
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x.saturating_add(r.width));
        max_y = max_y.max(r.y.saturating_add(r.height));
    }
    let union = DirtyRect::new(
        min_x,
        min_y,
        max_x.saturating_sub(min_x),
        max_y.saturating_sub(min_y),
    )
    .clamp(max_w, max_h);
    (!union.is_empty()).then_some(union)
}

/// Emits a `FrameSurface::BgraPatches` event for sparse dirty rects (<60% of frame area;
/// if >32 rects, coalesces into a single bounding union rect first) or `FrameSurface::BgraDirty`
/// when empty or >=60% of frame area.
fn emit_graphics_update(
    image: &DecodedImage,
    damage: &[ironrdp_pdu::geometry::InclusiveRectangle],
    region: &ironrdp_pdu::geometry::InclusiveRectangle,
    pool: &FrameBufferPool,
    event_tx: &crossbeam_channel::Sender<RdpEvent>,
    frames_in_window: &mut u64,
    total_frames: &mut u64,
) {
    let w = u32::from(image.width());
    let h = u32::from(image.height());
    let dirty_rects = damage_regions_to_dirty_rects(damage, Some(region), w, h);
    let effective_rects = if dirty_rects.len() > 32 {
        union_dirty_rects(&dirty_rects, w, h)
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        dirty_rects
    };

    let total_pixels = u64::from(w).saturating_mul(u64::from(h));
    let dirty_pixels: u64 = effective_rects
        .iter()
        .map(|r| u64::from(r.width).saturating_mul(u64::from(r.height)))
        .sum();

    let surface = if effective_rects.is_empty()
        || total_pixels == 0
        || dirty_pixels.saturating_mul(100) >= total_pixels.saturating_mul(60)
    {
        let src = image.data();
        let mut buf = pool.checkout(src.len());
        buf.extend_from_slice(src);
        FrameSurface::BgraDirty {
            width: w,
            height: h,
            stride: w.saturating_mul(4),
            data: pool.wrap(buf),
            dirty_rects: if effective_rects.is_empty() {
                vec![DirtyRect::full(w, h)]
            } else {
                effective_rects
            },
        }
    } else {
        let src = image.data();
        let src_stride = (w as usize).saturating_mul(4);
        let mut patches = Vec::with_capacity(effective_rects.len());
        for rect in effective_rects {
            let row_bytes = (rect.width as usize).saturating_mul(4);
            let mut buf = pool.checkout(row_bytes.saturating_mul(rect.height as usize));
            for row in 0..rect.height as usize {
                let src_offset = (rect.y as usize + row)
                    .saturating_mul(src_stride)
                    .saturating_add((rect.x as usize).saturating_mul(4));
                if let Some(slice) = src.get(src_offset..src_offset + row_bytes) {
                    buf.extend_from_slice(slice);
                }
            }
            patches.push(BgraPatch {
                rect,
                stride: rect.width.saturating_mul(4),
                data: pool.wrap(buf),
            });
        }
        FrameSurface::BgraPatches {
            width: w,
            height: h,
            patches,
        }
    };

    *frames_in_window = frames_in_window.saturating_add(1);
    *total_frames = total_frames.saturating_add(1);
    let _ = event_tx.send(RdpEvent::Frame(surface));
}

struct ReactivationResult {
    desktop_size: DesktopSize,
    share_id: u32,
    enable_server_pointer: bool,
    pointer_software_rendering: bool,
    static_channel_chunk_size: usize,
}

async fn run_reactivation<S>(
    framed: &mut TokioFramed<S>,
    factory: &ConnectionActivationFactory,
) -> CoreResult<ReactivationResult>
where
    S: Send + Sync + Unpin + tokio::io::AsyncRead + tokio::io::AsyncWrite,
{
    let mut reactivation = factory.create();
    let mut buf = ironrdp_core::WriteBuf::new();
    loop {
        buf.clear();
        let written = single_sequence_step_read(framed, &mut reactivation, &mut buf)
            .await
            .map_err(|e| CoreError::Session(format!("reactivation step failed: {e}")))?;
        if written.size().is_some() {
            framed
                .write_all(buf.filled())
                .await
                .map_err(|e| CoreError::Session(format!("reactivation write failed: {e}")))?;
        }
        match reactivation.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
                static_channel_chunk_size,
                ..
            } => {
                return Ok(ReactivationResult {
                    desktop_size,
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                });
            }
            ConnectionActivationState::Redirected { .. } => {
                return Err(CoreError::Session(
                    "server redirection during reactivation is not supported".to_string(),
                ));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_session_config_bounds() {
        let ok = RdpSessionConfig::local_test();
        assert!(validate_config(&ok).is_ok());

        let mut empty_host = ok.clone();
        empty_host.host = "   ".to_string();
        assert!(validate_config(&empty_host).is_err());

        let mut zero_port = ok.clone();
        zero_port.port = 0;
        assert!(validate_config(&zero_port).is_err());

        let mut bad_res = ok.clone();
        bad_res.width = 100;
        assert!(validate_config(&bad_res).is_err());

        let mut bad_depth = ok;
        bad_depth.color_depth = 8;
        assert!(validate_config(&bad_depth).is_err());
    }

    #[test]
    fn connector_config_enables_egfx_and_nla() {
        let cfg = build_connector_config(&RdpSessionConfig::local_test());
        assert!(cfg.enable_tls);
        assert!(cfg.enable_credssp);
        assert!(cfg.support_dyn_vc_gfx_protocol);
        assert!(cfg.enable_server_pointer);
        assert!(!cfg.pointer_software_rendering);
        assert_eq!(cfg.desktop_size.width, 1920);
        assert_eq!(cfg.desktop_size.height, 1080);
    }

    #[tokio::test]
    async fn coalesces_consecutive_mouse_moves_and_preserves_order() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(RdpCommand::Input(InputEvent::MouseMove { x: 10, y: 10 })).unwrap();
        tx.send(RdpCommand::Input(InputEvent::MouseMove { x: 20, y: 20 })).unwrap();
        tx.send(RdpCommand::Input(InputEvent::MouseMove { x: 30, y: 40 })).unwrap();
        tx.send(RdpCommand::Resize { width: 1920, height: 1080 }).unwrap();
        tx.send(RdpCommand::Input(InputEvent::MouseMove { x: 50, y: 60 })).unwrap();
        tx.send(RdpCommand::Input(InputEvent::MouseMove { x: 70, y: 80 })).unwrap();

        let mut pending = None;

        let first = next_coalesced_command(&mut pending, &mut rx).await;
        assert!(matches!(
            first,
            Some(RdpCommand::Input(InputEvent::MouseMove { x: 30, y: 40 }))
        ));

        let second = next_coalesced_command(&mut pending, &mut rx).await;
        assert!(matches!(
            second,
            Some(RdpCommand::Resize { width: 1920, height: 1080 })
        ));

        let third = next_coalesced_command(&mut pending, &mut rx).await;
        assert!(matches!(
            third,
            Some(RdpCommand::Input(InputEvent::MouseMove { x: 70, y: 80 }))
        ));
    }

    #[test]
    fn emit_graphics_update_sends_bgra_patches_for_small_dirty_region() {
        let image = DecodedImage::new(PixelFormat::BgrX32, 128, 128);
        let region = ironrdp_pdu::geometry::InclusiveRectangle {
            left: 10,
            top: 20,
            right: 41,
            bottom: 51,
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let pool = FrameBufferPool::new(4);
        let mut frames_in_window = 0;
        let mut total_frames = 0;

        emit_graphics_update(
            &image,
            std::slice::from_ref(&region),
            &region,
            &pool,
            &tx,
            &mut frames_in_window,
            &mut total_frames,
        );

        assert_eq!(frames_in_window, 1);
        assert_eq!(total_frames, 1);
        let event = rx.recv().unwrap();
        match event {
            RdpEvent::Frame(FrameSurface::BgraPatches {
                width,
                height,
                patches,
            }) => {
                assert_eq!(width, 128);
                assert_eq!(height, 128);
                assert_eq!(patches.len(), 1);
                assert_eq!(patches[0].rect, DirtyRect::new(10, 20, 32, 32));
                assert_eq!(patches[0].stride, 32 * 4);
                assert_eq!(patches[0].data.len(), 32 * 32 * 4);
            }
            other => panic!("expected BgraPatches frame, got {other:?}"),
        }
    }

    #[test]
    fn emit_graphics_update_sends_bgra_dirty_for_large_region() {
        let image = DecodedImage::new(PixelFormat::BgrX32, 100, 100);
        let region = ironrdp_pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: 99,
            bottom: 69,
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let pool = FrameBufferPool::new(4);
        let mut frames_in_window = 0;
        let mut total_frames = 0;

        emit_graphics_update(
            &image,
            std::slice::from_ref(&region),
            &region,
            &pool,
            &tx,
            &mut frames_in_window,
            &mut total_frames,
        );

        let event = rx.recv().unwrap();
        assert!(matches!(
            event,
            RdpEvent::Frame(FrameSurface::BgraDirty { width: 100, height: 100, .. })
        ));
        drop(event);
        assert!(pool.rx.try_recv().is_ok());
    }

    #[test]
    fn emit_graphics_update_coalesces_over_32_small_rects_into_single_bgra_patch() {
        let image = DecodedImage::new(PixelFormat::BgrX32, 256, 256);
        let damage: Vec<_> = (0u16..33)
            .map(|i| ironrdp_pdu::geometry::InclusiveRectangle {
                left: i * 4,
                top: 0,
                right: i * 4 + 1,
                bottom: 1,
            })
            .collect();
        let region = ironrdp_pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: 129,
            bottom: 1,
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let pool = FrameBufferPool::new(4);
        let mut frames_in_window = 0;
        let mut total_frames = 0;

        emit_graphics_update(
            &image,
            &damage,
            &region,
            &pool,
            &tx,
            &mut frames_in_window,
            &mut total_frames,
        );

        let event = rx.recv().unwrap();
        match event {
            RdpEvent::Frame(FrameSurface::BgraPatches {
                width,
                height,
                patches,
            }) => {
                assert_eq!(width, 256);
                assert_eq!(height, 256);
                assert_eq!(patches.len(), 1);
                assert_eq!(patches[0].rect, DirtyRect::new(0, 0, 130, 2));
                assert_eq!(patches[0].stride, 130 * 4);
                assert_eq!(patches[0].data.len(), 130 * 2 * 4);
            }
            other => panic!("expected single-union BgraPatches frame, got {other:?}"),
        }
    }

    #[test]
    fn emit_graphics_update_sends_bgra_dirty_when_over_32_rects_span_screen() {
        let image = DecodedImage::new(PixelFormat::BgrX32, 256, 256);
        let mut damage: Vec<_> = (0u16..32)
            .map(|i| ironrdp_pdu::geometry::InclusiveRectangle {
                left: i * 4,
                top: 0,
                right: i * 4 + 1,
                bottom: 1,
            })
            .collect();
        // 33rd rect at bottom-right makes the bounding union >= 60% of 256x256.
        damage.push(ironrdp_pdu::geometry::InclusiveRectangle {
            left: 250,
            top: 250,
            right: 255,
            bottom: 255,
        });
        let region = ironrdp_pdu::geometry::InclusiveRectangle {
            left: 0,
            top: 0,
            right: 255,
            bottom: 255,
        };
        let (tx, rx) = crossbeam_channel::unbounded();
        let pool = FrameBufferPool::new(4);
        let mut frames_in_window = 0;
        let mut total_frames = 0;

        emit_graphics_update(
            &image,
            &damage,
            &region,
            &pool,
            &tx,
            &mut frames_in_window,
            &mut total_frames,
        );

        let event = rx.recv().unwrap();
        assert!(matches!(
            event,
            RdpEvent::Frame(FrameSurface::BgraDirty { width: 256, height: 256, .. })
        ));
    }
}
