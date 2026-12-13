//! IronRDP + MS-RDPEGFX client engine for `d:\project\rdp`.
//!
//! Provides an async Tokio-based RDP client supporting:
//! - TLS (`ironrdp-tls` with `rustls-ring`) + CredSSP/NLA authentication
//! - MS-RDPEGFX (Graphics Pipeline Extension) with Windows Media Foundation H.264 decoding
//!   and a `D3d11VaDecoderHook` sharing `rdp-render`'s single `ID3D11Device`
//! - Dynamic desktop resizing via MS-RDPEDISP (`ironrdp-displaycontrol`)
//! - Classic FastPath bitmap fallback with exact dirty-rect tracking
//! - Full keyboard, mouse, wheel, Unicode, and `Ctrl+Alt+Del` input translation

pub mod decoder;
pub mod egfx;
pub mod input;
pub mod session;

use std::thread::JoinHandle;

use crossbeam_channel::Receiver;
use rdp_core::{CoreError, CoreResult, RdpCommand, RdpEvent};
use tokio::sync::{mpsc, watch};

pub use decoder::{D3d11VaDecoderHook, create_egfx_h264_decoder, rgba_to_bgra_in_place};
pub use egfx::{ClientEgfxHandler, EgfxState, build_egfx_client, damage_regions_to_dirty_rects, inclusive_rect_to_dirty_rect};
pub use input::InputTranslator;
pub use session::{build_connector_config, run_client_loop, run_client_loop_with_cancel, validate_config};

/// Owns a dedicated background Tokio runtime thread running the IronRDP client loop.
///
/// Designed for easy integration with synchronous UI main loops (like Slint's Winit event loop):
/// send [`RdpCommand`]s via [`RdpClientRunner::send`] and poll [`RdpEvent`]s from the
/// `crossbeam_channel::Receiver<RdpEvent>` without blocking the UI thread.
pub struct RdpClientRunner {
    cmd_tx: mpsc::UnboundedSender<RdpCommand>,
    cancel_tx: watch::Sender<bool>,
    event_rx: Receiver<RdpEvent>,
    worker: Option<JoinHandle<()>>,
}

impl RdpClientRunner {
    /// Spawns a new background Tokio runtime thread for the RDP client.
    pub fn spawn() -> CoreResult<Self> {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();

        let worker = std::thread::Builder::new()
            .name("rdp-client-runtime".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match rt {
                    Ok(rt) => {
                        rt.block_on(session::run_client_loop_with_cancel(
                            cmd_rx,
                            event_tx,
                            cancel_rx,
                        ));
                    }
                    Err(err) => {
                        let _ = event_tx.send(RdpEvent::Error(format!(
                            "failed to start Tokio runtime: {err}"
                        )));
                    }
                }
            })
            .map_err(|e| CoreError::Internal(format!("failed to spawn rdp-client thread: {e}")))?;

        Ok(Self {
            cmd_tx,
            cancel_tx,
            event_rx,
            worker: Some(worker),
        })
    }

    /// Sends a command to the background RDP client task.
    pub fn send(&self, cmd: RdpCommand) -> CoreResult<()> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| CoreError::Session("rdp-client command channel closed".to_string()))
    }

    /// Returns a cloneable command sender for forwarding input events from `ViewportPresenter`.
    pub fn command_sender(&self) -> mpsc::UnboundedSender<RdpCommand> {
        self.cmd_tx.clone()
    }

    /// Returns a reference to the event receiver (non-blocking `try_recv` or blocking `recv`).
    pub fn event_receiver(&self) -> &Receiver<RdpEvent> {
        &self.event_rx
    }

    /// Polls a single pending [`RdpEvent`] without blocking.
    pub fn try_recv_event(&self) -> Option<RdpEvent> {
        self.event_rx.try_recv().ok()
    }
}

impl Drop for RdpClientRunner {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
        let _ = self.cmd_tx.send(RdpCommand::Disconnect);
        // Detach the worker thread rather than blocking UI shutdown; cancellation aborts
        // any in-flight connect/handshake/write and drops `event_tx` immediately.
        let _ = self.worker.take();
    }
}

/// Spawns the IronRDP client loop onto an existing [`tokio::runtime::Handle`], returning
/// `(command_sender, event_receiver)`.
pub fn spawn_rdp_client_on(
    handle: &tokio::runtime::Handle,
) -> (mpsc::UnboundedSender<RdpCommand>, Receiver<RdpEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = crossbeam_channel::unbounded();
    handle.spawn(session::run_client_loop(cmd_rx, event_tx));
    (cmd_tx, event_rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdp_core::{RdpSessionConfig, SessionState};
    use std::time::{Duration, Instant};

    #[test]
    fn runner_spawns_and_handles_disconnect_cleanly() {
        let runner = RdpClientRunner::spawn().expect("spawn runner");
        runner.send(RdpCommand::Disconnect).expect("send disconnect");
        let ev = runner
            .event_receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("receive state event");
        assert!(matches!(ev, RdpEvent::StateChanged(SessionState::Disconnected)));
    }

    #[test]
    fn dropping_runner_while_connecting_aborts_immediately() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind dummy listener");
        let port = listener.local_addr().expect("local_addr").port();

        let runner = RdpClientRunner::spawn().expect("spawn runner");
        let mut cfg = RdpSessionConfig::local_test();
        cfg.host = "127.0.0.1".to_string();
        cfg.port = port;
        runner.send(RdpCommand::Connect(cfg)).expect("send connect");

        // Wait until we see Connecting state (and accept the TCP connection so X.224 stalls).
        let _accepted = listener.accept().expect("accept dummy tcp");
        let ev_rx = runner.event_receiver().clone();

        let started = Instant::now();
        drop(runner);

        // event_tx should be dropped immediately (<200ms) once cancel_tx aborts the session.
        loop {
            match ev_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(_) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    panic!("runner did not abort in-flight connect within 200ms");
                }
            }
        }
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    /// Live integration test against local Windows RDP (`127.0.0.1:3389`, user `bgi`, pass `123456`).
    /// Run explicitly with: `cargo test -p rdp-client -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_localhost_rdp_connect_and_receive_frame() {
        let runner = RdpClientRunner::spawn().expect("spawn runner");
        runner
            .send(RdpCommand::Connect(RdpSessionConfig::local_test()))
            .expect("send connect");

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut connected = false;
        let mut received_frame = false;

        while Instant::now() < deadline {
            match runner
                .event_receiver()
                .recv_timeout(Duration::from_millis(250))
            {
                Ok(RdpEvent::StateChanged(SessionState::Connected)) => {
                    connected = true;
                }
                Ok(RdpEvent::StateChanged(SessionState::Failed(msg))) => {
                    panic!("RDP session failed: {msg}");
                }
                Ok(RdpEvent::Frame(surface)) => {
                    let (w, h) = surface.dimensions();
                    assert!(w > 0 && h > 0);
                    received_frame = true;
                    break;
                }
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    panic!("event channel disconnected unexpectedly");
                }
            }
        }

        runner.send(RdpCommand::Disconnect).expect("send disconnect");
        assert!(connected, "expected RDP session to reach Connected state");
        assert!(received_frame, "expected at least one decoded FrameSurface");
    }
}
