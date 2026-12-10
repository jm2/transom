// SPDX-License-Identifier: Apache-2.0
//! The IronRDP engine: one engine thread running a current-thread tokio runtime.
//!
//! Spike scope (issue #20, step 1): connect with TLS or NLA, frames with damage
//! (graphics pipeline without H.264, and legacy bitmaps), the pointer, Display Control
//! layout with scale factors, keyboard and mouse input. Not yet: server redirection,
//! clipboard, audio, devices, RD Gateway, Kerberos.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use ironrdp_connector::{ClientConnector, ConnectionResult, ConnectorErrorKind, Credentials};
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::{
    DeviceScaleFactor, DisplayControlMonitorLayout, MonitorLayoutEntry,
};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::{GraphicsPipelineClient, GraphicsPipelineHandler};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::geometry::InclusiveRectangle;
use ironrdp_pdu::input::fast_path::FastPathInputEvent;
use ironrdp_pdu::nego::SecurityProtocol;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use secrecy::ExposeSecret as _;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use transom_view_core::config::{CertPolicy, SecurityMode, SessionConfig};
use transom_view_core::engine::{
    AuthKind, AuthRequest, CertDecision, CertPrompt, ConnectStage, Credentials as UiCredentials,
    DisconnectReason, EngineCommand, EngineError, EngineEvent, EngineHandle, EventSink, Finished,
    PointerEvent, PointerImage, RdpEngine, Rect, SharedFrame, Waker,
};
use transom_view_core::geometry::{DesktopRequest, Size, remote_desktop_size_ok};
use transom_view_core::monitors::RemoteMonitor;
use transom_view_core::trust::{self, CertInfo};

use crate::{input, tls};

/// Connecting (TCP, then TLS) gives up after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// After a disconnect request, how long to wait for the server to close.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The IronRDP backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct IronRdpEngine;

impl IronRdpEngine {
    pub fn new() -> Self {
        Self
    }

    /// For the About dialog and logs.
    pub fn version() -> &'static str {
        "IronRDP (ironrdp-session 0.13)"
    }
}

impl RdpEngine for IronRdpEngine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        if config.security == SecurityMode::Rdp {
            return Err(EngineError::Config(
                "the IronRDP engine doesn't support legacy RDP security".into(),
            ));
        }
        if config.gateway.is_some() {
            return Err(EngineError::Config(
                "the IronRDP engine doesn't support RD Gateway yet".into(),
            ));
        }
        if config.kerberos {
            return Err(EngineError::Config(
                "the IronRDP engine doesn't support Kerberos single sign-on yet".into(),
            ));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| EngineError::Init(e.to_string()))?;
        let (tx, rx) = mpsc::channel();
        let signal = Arc::new(Signal::default());
        let finished = Finished::new();
        let thread_finished = finished.clone();
        let thread_signal = signal.clone();
        std::thread::Builder::new()
            .name("transom-ironrdp".into())
            .spawn(move || {
                let _done = thread_finished.guard();
                let session = Session {
                    cfg: config,
                    sink,
                    rx,
                    signal: thread_signal,
                };
                // `run` sends `Disconnected` itself.
                let reason = runtime.block_on(session.run());
                tracing::info!(%reason, "IronRDP session ended");
            })
            .map_err(|e| EngineError::Init(e.to_string()))?;
        Ok(EngineHandle::new(tx, signal, finished))
    }
}

/// Wakes the engine thread for commands, and aborts a connection attempt.
#[derive(Debug, Default)]
struct Signal {
    wake: Notify,
    aborted: AtomicBool,
    abort: Notify,
}

impl Waker for Signal {
    fn wake(&self) {
        self.wake.notify_one();
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        self.abort.notify_one();
    }
}

/// The graphics pipeline's callbacks: the defaults (all codecs IronRDP has, without
/// H.264 since no decoder is given).
#[derive(Debug)]
struct Gfx;

impl GraphicsPipelineHandler for Gfx {}

/// Kerberos would need the KDC; until then, sspi falls back to NTLM.
#[derive(Debug)]
struct NoKdc;

impl ironrdp_tokio::NetworkClient for NoKdc {
    async fn send(
        &mut self,
        _: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        Err(ironrdp_connector::general_err!(
            "the IronRDP engine can't reach a Kerberos KDC yet"
        ))
    }
}

type Framed = TokioFramed<tls::TlsStream<TcpStream>>;

struct Session {
    cfg: SessionConfig,
    sink: EventSink,
    rx: mpsc::Receiver<EngineCommand>,
    signal: Arc<Signal>,
}

/// What ended the active stage.
enum End {
    Reason(DisconnectReason),
}

impl Session {
    fn emit(&self, ev: EngineEvent) {
        (self.sink)(ev);
    }

    async fn run(self) -> DisconnectReason {
        let reason = match self.connect_and_serve().await {
            Ok(End::Reason(r)) | Err(r) => r,
        };
        self.emit(EngineEvent::Disconnected(reason.clone()));
        reason
    }

    /// Run `fut` unless the UI aborts first (`None`).
    async fn abortable<T>(&self, fut: impl Future<Output = T>) -> Option<T> {
        if self.signal.aborted.load(Ordering::SeqCst) {
            return None;
        }
        tokio::select! {
            v = fut => Some(v),
            () = self.signal.abort.notified() => None,
        }
    }

    /// Wait for a reply on a std channel the UI answers, unless aborted.
    async fn reply<T: Send + 'static>(&self, rx: mpsc::Receiver<T>) -> Option<T> {
        let wait = tokio::task::spawn_blocking(move || rx.recv().ok());
        self.abortable(wait).await.and_then(Result::ok).flatten()
    }

    async fn connect_and_serve(&self) -> Result<End, DisconnectReason> {
        let local = || DisconnectReason::Local;
        let host = self.cfg.host.clone();
        let port = self.cfg.port;
        self.emit(EngineEvent::Progress(ConnectStage::Contacting));

        let tcp = self
            .abortable(tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect((host.trim_start_matches('[').trim_end_matches(']'), port)),
            ))
            .await
            .ok_or_else(local)?
            .map_err(|_| DisconnectReason::Network("timed out connecting".into()))?
            .map_err(|e| DisconnectReason::Network(e.to_string()))?;
        let client_addr = tcp
            .local_addr()
            .map_err(|e| DisconnectReason::Network(e.to_string()))?;

        let mut connector = ClientConnector::new(self.connector_config(), client_addr)
            .with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())))
                    .with_dynamic_channel(GraphicsPipelineClient::new(Box::new(Gfx), None)),
            );

        let mut framed = TokioFramed::new(tcp);
        let should_upgrade = self
            .abortable(ironrdp_tokio::connect_begin(&mut framed, &mut connector))
            .await
            .ok_or_else(local)?
            .map_err(connector_error)?;
        let selected = match connector.state {
            ironrdp_connector::ClientConnectorState::EnhancedSecurityUpgrade {
                selected_protocol,
            } => selected_protocol,
            _ => SecurityProtocol::empty(),
        };
        let nla = selected.intersects(SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX);

        let tcp = framed.into_inner_no_leftover();
        let (tls_stream, cert) = self
            .abortable(tokio::time::timeout(
                CONNECT_TIMEOUT,
                tls::upgrade(tcp, &host),
            ))
            .await
            .ok_or_else(local)?
            .map_err(|_| DisconnectReason::Network("timed out securing the connection".into()))?
            .map_err(|e| DisconnectReason::Network(format!("TLS: {e}")))?;
        self.decide_certificate(&host, port, &cert).await?;
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);

        // Credentials only now, after the certificate is settled: with NLA they go
        // into CredSSP, otherwise into the Client Info PDU inside TLS.
        let creds = self.credentials(&host, nla).await?;
        if let Some(c) = &creds {
            connector.config.credentials = Credentials::UsernamePassword {
                username: c.username.clone(),
                password: c.password.expose_secret().to_owned(),
            };
            connector.config.domain = c.domain.clone();
            connector.config.autologon = !nla;
        }

        let mut framed: Framed = TokioFramed::new(tls_stream);
        self.emit(EngineEvent::Progress(if nla {
            ConnectStage::Authenticating
        } else {
            ConnectStage::Configuring
        }));
        let outcome = self
            .abortable(ironrdp_tokio::connect_finalize(
                upgraded,
                connector,
                &mut framed,
                &mut NoKdc,
                host.clone().into(),
                cert.public_key.clone(),
                None,
            ))
            .await
            .ok_or_else(local)?
            .map_err(connector_error)?;
        let result = match outcome {
            ironrdp_connector::ConnectionOutcome::Connected(r) => r,
            ironrdp_connector::ConnectionOutcome::Redirected(_) => {
                return Err(DisconnectReason::Protocol(
                    "the server redirected the connection, which the IronRDP engine doesn't follow yet"
                        .into(),
                ));
            }
        };
        self.serve(framed, result).await
    }

    fn connector_config(&self) -> ironrdp_connector::Config {
        use ironrdp_pdu::gcc;
        use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
        use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};

        let initial = self.cfg.initial;
        let (tls, credssp) = match self.cfg.security {
            SecurityMode::Negotiate => (true, true),
            SecurityMode::Nla => (false, true),
            SecurityMode::Tls => (true, false),
            SecurityMode::Rdp => (false, false), // refused in connect()
        };
        ironrdp_connector::Config {
            desktop_size: ironrdp_connector::DesktopSize {
                width: clamp_u16(initial.size.width),
                height: clamp_u16(initial.size.height),
            },
            monitor_layout: None,
            desktop_scale_factor: initial.scale.desktop,
            desktop_physical_size: Some((
                physical_mm(initial.size.width, initial.scale.desktop),
                physical_mm(initial.size.height, initial.scale.desktop),
            )),
            desktop_orientation: None,
            device_scale_factor: Some(initial.scale.device),
            monitor_extended_layout: None,
            relative_mouse_input: false,
            enable_tls: tls,
            enable_credssp: credssp,
            enable_standard_rdp_security: false,
            // The X.224 cookie (before TLS) carries the user name, as FreeRDP's does.
            credentials: Credentials::UsernamePassword {
                username: self.cfg.username.clone().unwrap_or_default(),
                password: String::new(),
            },
            domain: self.cfg.domain.clone(),
            client_build: 0,
            client_name: "transom".into(),
            keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_functional_keys_count: 12,
            keyboard_layout: 0,
            connection_type: gcc::ConnectionType::Lan,
            ime_file_name: String::new(),
            bitmap: None,
            dig_product_id: String::new(),
            client_dir: String::new(),
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: RailSupportLevel::empty(),
            platform: MajorPlatformType::UNIX,
            hardware_id: None,
            request_data: None,
            autologon: false,
            enable_audio_playback: false,
            enable_audio_capture: false,
            performance_flags: PerformanceFlags::default(),
            license_cache: None,
            timezone_info: TimezoneInfo::default(),
            compression_type: None,
            enable_server_pointer: true,
            pointer_software_rendering: false,
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: true,
        }
    }

    /// Accept a certificate the system CAs vouch for (or any, if the profile says
    /// so); ask the UI about the rest. `Err` ends the connection.
    async fn decide_certificate(
        &self,
        host: &str,
        port: u16,
        cert: &tls::ServerCert,
    ) -> Result<(), DisconnectReason> {
        if self.cfg.cert_policy == CertPolicy::Ignore {
            return Ok(());
        }
        let Some(why) = &cert.ca_error else {
            return Ok(());
        };
        tracing::debug!(%why, "server certificate not CA-validated; asking");
        let (tx, rx) = mpsc::sync_channel(1);
        self.emit(EngineEvent::CertificatePrompt(CertPrompt {
            info: CertInfo {
                host: host.to_owned(),
                port,
                subject: cert.subject.clone(),
                issuer: cert.issuer.clone(),
                fingerprint_sha256: trust::fingerprint_sha256(&cert.der),
            },
            // Transom's trust store (in the UI) knows any earlier certificate.
            previous_fingerprint: None,
            reply: tx,
        }));
        match self.reply(rx).await {
            Some(CertDecision::AcceptOnce | CertDecision::AcceptAndRemember) => Ok(()),
            Some(CertDecision::Reject) | None => Err(DisconnectReason::CertificateRejected),
        }
    }

    /// The credentials to sign in with. With NLA a password is required, so ask if
    /// there's none. Without NLA the password would go to whoever answered TLS, so a
    /// saved one is used only if the profile chose TLS explicitly; otherwise ask, and
    /// if the user declines, connect to the server's own sign-in screen.
    async fn credentials(
        &self,
        host: &str,
        nla: bool,
    ) -> Result<Option<UiCredentials>, DisconnectReason> {
        let saved = self.cfg.password.as_ref().map(|p| UiCredentials {
            username: self.cfg.username.clone().unwrap_or_default(),
            domain: self.cfg.domain.clone(),
            password: p.clone(),
        });
        let explicit_tls = self.cfg.security == SecurityMode::Tls;
        if let Some(c) = saved
            && (nla || explicit_tls)
        {
            return Ok(Some(c));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.emit(EngineEvent::AuthRequired(AuthRequest {
            kind: AuthKind::Server,
            host: host.to_owned(),
            username: self.cfg.username.clone(),
            domain: self.cfg.domain.clone(),
            unprotected: !nla,
            reply: tx,
        }));
        match self.reply(rx).await.flatten() {
            Some(c) => Ok(Some(c)),
            None if nla => Err(DisconnectReason::AuthenticationFailed),
            None => Ok(None),
        }
    }

    async fn serve(
        &self,
        framed: Framed,
        result: ConnectionResult,
    ) -> Result<End, DisconnectReason> {
        let size = Size {
            width: u32::from(result.desktop_size.width),
            height: u32::from(result.desktop_size.height),
        };
        if !remote_desktop_size_ok(size) {
            return Err(DisconnectReason::Protocol(format!(
                "the server chose an unusable desktop size, {}×{}",
                size.width, size.height
            )));
        }
        let frame =
            SharedFrame::try_new(size).map_err(|e| DisconnectReason::Protocol(e.to_string()))?;
        let stage = ActiveStageBuilder {
            static_channels: result.static_channels,
            user_channel_id: result.user_channel_id,
            io_channel_id: result.io_channel_id,
            message_channel_id: result.message_channel_id,
            share_id: result.share_id,
            compression_type: result.compression_type,
            enable_server_pointer: result.enable_server_pointer,
            pointer_software_rendering: result.pointer_software_rendering,
        }
        .build();
        let mut active = Active {
            framed,
            stage,
            image: DecodedImage::new(
                PixelFormat::BgrX32,
                result.desktop_size.width,
                result.desktop_size.height,
            ),
            frame: frame.clone(),
            size,
            activation: result.activation_factory,
            resize_announced: false,
            closing: false,
        };
        self.emit(EngineEvent::Connected {
            desktop: size,
            scale: self.cfg.initial.scale,
            frame,
        });

        loop {
            tokio::select! {
                biased;
                () = self.signal.abort.notified() => {
                    self.drain_commands(&mut active).await?;
                    if !active.closing {
                        return Ok(End::Reason(DisconnectReason::Local));
                    }
                }
                () = self.signal.wake.notified() => self.drain_commands(&mut active).await?,
                pdu = active.framed.read_pdu() => {
                    let (action, payload) = match pdu {
                        Ok(p) => p,
                        Err(_) if active.closing => return Ok(End::Reason(DisconnectReason::Local)),
                        Err(e) => return Err(DisconnectReason::Network(e.to_string())),
                    };
                    let outputs = active
                        .stage
                        .process(&mut active.image, action, &payload, None)
                        .map_err(|e| DisconnectReason::Protocol(e.to_string()))?;
                    if let Some(end) = self.handle_outputs(&mut active, outputs).await? {
                        return Ok(end);
                    }
                }
                () = tokio::time::sleep(SHUTDOWN_GRACE), if active.closing => {
                    return Ok(End::Reason(DisconnectReason::Local));
                }
            }
            if !active.resize_announced && active.stage.display_control_ready() == Some(true) {
                active.resize_announced = true;
                self.emit(EngineEvent::ResizeAvailable);
            }
        }
    }

    async fn handle_outputs(
        &self,
        a: &mut Active,
        outputs: Vec<ActiveStageOutput>,
    ) -> Result<Option<End>, DisconnectReason> {
        let mut damage = a.stage.take_damage_regions();
        let mut graphics = false;
        for out in outputs {
            match out {
                ActiveStageOutput::ResponseFrame(bytes) => a.write(&bytes).await?,
                ActiveStageOutput::GraphicsUpdate(r) => {
                    graphics = true;
                    if damage.is_empty() {
                        damage.push(r);
                    }
                }
                ActiveStageOutput::PointerDefault => {
                    self.emit(EngineEvent::Pointer(PointerEvent::Default))
                }
                ActiveStageOutput::PointerHidden => {
                    self.emit(EngineEvent::Pointer(PointerEvent::Hidden))
                }
                ActiveStageOutput::PointerPosition { x, y } => {
                    self.emit(EngineEvent::PointerPosition {
                        x: u32::from(x),
                        y: u32::from(y),
                    })
                }
                ActiveStageOutput::PointerBitmap(p) => {
                    if let Some(img) = pointer_image(&p) {
                        self.emit(EngineEvent::Pointer(PointerEvent::Image(img)));
                    }
                }
                ActiveStageOutput::DeactivateAll => self.reactivate(a).await?,
                ActiveStageOutput::Terminate(reason) => {
                    return Ok(Some(End::Reason(match reason {
                        GracefulDisconnectReason::UserInitiated => DisconnectReason::Local,
                        r => DisconnectReason::Remote(r.description()),
                    })));
                }
                ActiveStageOutput::ServerRedirection(_) => {
                    return Err(DisconnectReason::Protocol(
                        "the server redirected the session, which the IronRDP engine doesn't follow yet"
                            .into(),
                    ));
                }
                other => tracing::trace!(?other, "ignored"),
            }
        }
        if graphics || !damage.is_empty() {
            self.publish(a, &damage)?;
        }
        Ok(None)
    }

    /// Copy the changed regions from IronRDP's image into the shared frame, following
    /// a size change (a graphics pipeline reset) first.
    fn publish(
        &self,
        a: &mut Active,
        damage: &[InclusiveRectangle],
    ) -> Result<(), DisconnectReason> {
        let size = Size {
            width: u32::from(a.image.width()),
            height: u32::from(a.image.height()),
        };
        let resized = size != a.size;
        if resized {
            if !remote_desktop_size_ok(size) {
                return Err(DisconnectReason::Protocol(format!(
                    "the server chose an unusable desktop size, {}×{}",
                    size.width, size.height
                )));
            }
            a.frame
                .lock()
                .try_resize(size)
                .map_err(|e| DisconnectReason::Protocol(e.to_string()))?;
            a.size = size;
            self.emit(EngineEvent::DesktopResized(size));
        }
        let full = [Rect::new(0, 0, size.width, size.height)];
        let rects: Vec<Rect> = if resized {
            full.to_vec()
        } else {
            damage.iter().filter_map(|r| to_rect(r, size)).collect()
        };
        if rects.is_empty() {
            return Ok(());
        }
        {
            let mut f = a.frame.lock();
            let src = a.image.data();
            let src_stride = a.image.stride();
            let dst_stride = f.stride;
            for r in &rects {
                let (x, w) = (r.x as usize * 4, r.width as usize * 4);
                for y in r.y as usize..(r.y + r.height) as usize {
                    f.pixels[y * dst_stride + x..][..w]
                        .copy_from_slice(&src[y * src_stride + x..][..w]);
                }
            }
        }
        self.emit(EngineEvent::FrameUpdate {
            damage: rects,
            video: Vec::new(),
        });
        Ok(())
    }

    /// The Deactivation-Reactivation Sequence (a server-side resize without the
    /// graphics pipeline, or a reconnection to another session).
    async fn reactivate(&self, a: &mut Active) -> Result<(), DisconnectReason> {
        use ironrdp_connector::connection_activation::ConnectionActivationState;
        let mut seq = a.activation.create();
        let mut buf = WriteBuf::new();
        loop {
            let written =
                ironrdp_tokio::single_sequence_step_read(&mut a.framed, &mut seq, &mut buf)
                    .await
                    .map_err(connector_error)?;
            if written.size().is_some() {
                a.write(buf.filled()).await?;
            }
            match seq.connection_activation_state() {
                ConnectionActivationState::Finalized {
                    desktop_size,
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                    ..
                } => {
                    if !a.stage.reactivate(
                        seq.io_channel_id(),
                        seq.user_channel_id(),
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                        static_channel_chunk_size,
                    ) {
                        return Err(DisconnectReason::Protocol(
                            "invalid static channel chunk size".into(),
                        ));
                    }
                    a.image = DecodedImage::new(
                        PixelFormat::BgrX32,
                        desktop_size.width,
                        desktop_size.height,
                    );
                    return self.publish(a, &[]);
                }
                ConnectionActivationState::Redirected { .. } => {
                    return Err(DisconnectReason::Protocol(
                        "the server redirected the session, which the IronRDP engine doesn't follow yet"
                            .into(),
                    ));
                }
                _ => {}
            }
        }
    }

    async fn drain_commands(&self, a: &mut Active) -> Result<(), DisconnectReason> {
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                EngineCommand::Layout(req) => self.send_layout(a, &[single_monitor(req)]).await?,
                EngineCommand::LayoutMonitors(monitors) => self.send_layout(a, &monitors).await?,
                EngineCommand::Input(ev) => self.send_input(a, &input::to_fastpath(ev)).await?,
                EngineCommand::CtrlAltDel => self.send_input(a, &input::ctrl_alt_del()).await?,
                EngineCommand::Disconnect => {
                    if !a.closing {
                        a.closing = true;
                        // Ask the server to end the session; it closes the connection.
                        if let Ok(outputs) = a.stage.graceful_shutdown() {
                            for out in outputs {
                                if let ActiveStageOutput::ResponseFrame(bytes) = out {
                                    a.write(&bytes).await?;
                                }
                            }
                        }
                    }
                }
                EngineCommand::VideoUnsupported => {} // no hardware video in this engine
                EngineCommand::ClipboardLocalFormats(_)
                | EngineCommand::ClipboardRequest(_)
                | EngineCommand::ClipboardReply { .. }
                | EngineCommand::ClipboardFileRequest { .. }
                | EngineCommand::ClipboardFileReply { .. } => {
                    tracing::debug!("clipboard isn't supported by the IronRDP engine yet");
                }
            }
        }
        Ok(())
    }

    async fn send_input(
        &self,
        a: &mut Active,
        events: &[FastPathInputEvent],
    ) -> Result<(), DisconnectReason> {
        if a.closing || events.is_empty() {
            return Ok(());
        }
        let outputs = a
            .stage
            .process_fastpath_input(&mut a.image, events)
            .map_err(|e| DisconnectReason::Protocol(e.to_string()))?;
        for out in outputs {
            if let ActiveStageOutput::ResponseFrame(bytes) = out {
                a.write(&bytes).await?;
            }
        }
        Ok(())
    }

    async fn send_layout(
        &self,
        a: &mut Active,
        monitors: &[RemoteMonitor],
    ) -> Result<(), DisconnectReason> {
        if a.closing {
            return Ok(());
        }
        let entries: Result<Vec<_>, _> = monitors.iter().map(layout_entry).collect();
        let layout = match entries.and_then(|e| DisplayControlMonitorLayout::new(&e)) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(%e, "monitor layout not sent");
                return Ok(());
            }
        };
        match a.stage.encode_monitor_layout(&layout) {
            Some(Ok(bytes)) => a.write(&bytes).await,
            Some(Err(e)) => {
                tracing::warn!(%e, "monitor layout not encoded");
                Ok(())
            }
            None => Ok(()), // Display Control isn't ready; the UI resends after ResizeAvailable
        }
    }
}

/// The active stage's state.
struct Active {
    framed: Framed,
    stage: ActiveStage,
    image: DecodedImage,
    frame: SharedFrame,
    size: Size,
    activation: ironrdp_connector::connection_activation::ConnectionActivationFactory,
    resize_announced: bool,
    /// A disconnect was requested; waiting for the server to close.
    closing: bool,
}

impl Active {
    async fn write(&mut self, bytes: &[u8]) -> Result<(), DisconnectReason> {
        self.framed
            .write_all(bytes)
            .await
            .map_err(|e| DisconnectReason::Network(e.to_string()))
    }
}

fn connector_error(e: ironrdp_connector::ConnectorError) -> DisconnectReason {
    match e.kind() {
        ConnectorErrorKind::Credssp(_) | ConnectorErrorKind::AccessDenied => {
            tracing::info!(error = %e, "sign-in failed");
            DisconnectReason::AuthenticationFailed
        }
        _ => DisconnectReason::Protocol(e.to_string()),
    }
}

fn clamp_u16(v: u32) -> u16 {
    u16::try_from(v).unwrap_or(u16::MAX)
}

/// The physical size, in millimetres, of `px` device pixels at `desktop_scale`
/// percent, assuming 96 dpi at 100% (as the FreeRDP engine does).
fn physical_mm(px: u32, desktop_scale: u32) -> u32 {
    let logical = f64::from(px) * 100.0 / f64::from(desktop_scale.max(100));
    ((logical / 96.0 * 25.4).round() as u32).clamp(10, 10_000)
}

fn single_monitor(req: DesktopRequest) -> RemoteMonitor {
    RemoteMonitor {
        x: 0,
        y: 0,
        size: req.size,
        scale: req.scale,
        primary: true,
    }
}

fn layout_entry(m: &RemoteMonitor) -> Result<MonitorLayoutEntry, ironrdp_core::EncodeError> {
    let (w, h) = (m.size.width, m.size.height);
    let entry = if m.primary {
        MonitorLayoutEntry::new_primary(w, h)?
    } else {
        MonitorLayoutEntry::new_secondary(w, h)?
    };
    let mut entry = entry
        .with_position(m.x, m.y)?
        .with_desktop_scale_factor(m.scale.desktop)?
        .with_physical_dimensions(
            physical_mm(w, m.scale.desktop),
            physical_mm(h, m.scale.desktop),
        )?;
    if let Some(device) = DeviceScaleFactor::from_value(m.scale.device) {
        entry = entry.with_device_scale_factor(device);
    }
    Ok(entry)
}

/// An inclusive rectangle as a `Rect`, clipped to `size`.
fn to_rect(r: &InclusiveRectangle, size: Size) -> Option<Rect> {
    let (l, t) = (u32::from(r.left), u32::from(r.top));
    let right = (u32::from(r.right) + 1).min(size.width);
    let bottom = (u32::from(r.bottom) + 1).min(size.height);
    (l < right && t < bottom).then(|| Rect::new(l, t, right - l, bottom - t))
}

/// IronRDP's pointer (straight-alpha RGBA) as Transom's (straight-alpha BGRA).
fn pointer_image(p: &DecodedPointer) -> Option<PointerImage> {
    let (w, h) = (u32::from(p.width), u32::from(p.height));
    if w == 0 || h == 0 || p.bitmap_data.len() != w as usize * h as usize * 4 {
        return None;
    }
    let mut bgra = p.bitmap_data.clone();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    Some(PointerImage {
        size: Size {
            width: w,
            height: h,
        },
        hotspot: (u32::from(p.hotspot_x), u32::from(p.hotspot_y)),
        bgra: bgra.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inclusive_rects_clip_to_the_desktop() {
        let size = Size {
            width: 100,
            height: 50,
        };
        let r = InclusiveRectangle {
            left: 90,
            top: 40,
            right: 120,
            bottom: 49,
        };
        assert_eq!(to_rect(&r, size), Some(Rect::new(90, 40, 10, 10)));
        let outside = InclusiveRectangle {
            left: 100,
            top: 0,
            right: 110,
            bottom: 5,
        };
        assert_eq!(to_rect(&outside, size), None);
    }

    #[test]
    fn physical_size_matches_the_freerdp_engine() {
        // 1920 px at 200% = 960 logical px = 10 in = 254 mm.
        assert_eq!(physical_mm(1920, 200), 254);
        assert_eq!(physical_mm(1, 100), 10);
    }

    #[test]
    fn pointer_swaps_red_and_blue() {
        let p = DecodedPointer {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap_data: vec![1, 2, 3, 4],
        };
        assert_eq!(&*pointer_image(&p).unwrap().bgra, &[3, 2, 1, 4]);
    }
}
