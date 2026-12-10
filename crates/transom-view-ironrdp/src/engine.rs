// SPDX-License-Identifier: Apache-2.0
//! The IronRDP engine: one engine thread running a current-thread tokio runtime.
//!
//! Spike scope (issue #20, step 1): connect with TLS or NLA, frames with damage
//! (graphics pipeline without H.264, and legacy bitmaps), the pointer, Display Control
//! layout with scale factors, keyboard and mouse input. Not yet: server redirection,
//! clipboard, audio, devices, RD Gateway, Kerberos.

use std::cell::RefCell;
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
use ironrdp_pdu::rdp::server_redirection::{ServerRedirectionFlags, ServerRedirectionPdu};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{
    ActiveStage, ActiveStageBuilder, ActiveStageOutput, GracefulDisconnectReason,
};
use ironrdp_svc::{SvcMessage, SvcProcessorMessages};
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use secrecy::ExposeSecret as _;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use transom_view_core::clipboard::ClipFormat;
use transom_view_core::config::{CertPolicy, ClipboardMode, SecurityMode, SessionConfig};
use transom_view_core::engine::{
    AuthKind, AuthRequest, CertDecision, CertPrompt, ConnectStage, Credentials as UiCredentials,
    DisconnectReason, EngineCommand, EngineError, EngineEvent, EngineHandle, EventSink, Finished,
    PointerEvent, PointerImage, RdpEngine, Rect, SharedFrame, Waker,
};
use transom_view_core::geometry::{DesktopRequest, Size, remote_desktop_size_ok};
use transom_view_core::monitors::RemoteMonitor;
use transom_view_core::text::for_display;
use transom_view_core::trust::{self, CertInfo};

use crate::cliprdr::Clipboard;
use crate::{input, tls};

/// Connecting (TCP, then TLS) gives up after this long.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// After a disconnect request, how long to wait for the server to close.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// Server redirections followed per connection, so two servers can't bounce the client
/// between them forever (#27).
const MAX_REDIRECTIONS: u32 = 5;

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
                    clip_local: RefCell::default(),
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
    /// What the local clipboard offers, carried over to the next connection after a
    /// redirection.
    clip_local: RefCell<Vec<ClipFormat>>,
}

/// What ended a connection.
enum End {
    Reason(DisconnectReason),
    /// A Server Redirection PDU: connect again, where it says.
    Redirect(Box<ServerRedirectionPdu>),
}

/// Where a connection goes: the server the user chose, or a redirection's target.
#[derive(Debug, Clone, Default)]
struct Hop {
    host: String,
    port: u16,
    /// The routing token for the X.224 Connection Request.
    load_balance_info: Option<String>,
    /// The session to reconnect to (Client Cluster Data).
    session_id: Option<u32>,
    /// Sent in place of the password.
    password_cookie: Option<Vec<u8>>,
    username: Option<String>,
    domain: Option<String>,
}

impl Hop {
    /// The next hop after `pdu` ([MS-RDPBCGR] 3.1.5.2: target name first, then
    /// addresses; `NO_REDIRECT` keeps the server and only adds the routing token).
    fn follow(&self, pdu: &ServerRedirectionPdu) -> Result<Self, DisconnectReason> {
        if pdu
            .flags
            .contains(ServerRedirectionFlags::PASSWORD_IS_PK_ENCRYPTED)
        {
            return Err(DisconnectReason::Protocol(
                "the server hands the session over with RDSTLS (as gnome-remote-desktop's \
                 remote login does), which the released IronRDP doesn't support yet"
                    .into(),
            ));
        }
        let host = if pdu.flags.contains(ServerRedirectionFlags::NO_REDIRECT) {
            None
        } else {
            pdu.target_fqdn
                .clone()
                .or_else(|| pdu.target_net_address.clone())
                .or_else(|| {
                    pdu.target_net_addresses
                        .as_ref()
                        .and_then(|a| a.first().cloned())
                })
                .filter(|h| !h.trim().is_empty())
        };
        let load_balance_info = match &pdu.load_balance_info {
            Some(lb) => {
                let token = lb.strip_suffix(b"\r\n").unwrap_or(lb);
                Some(String::from_utf8(token.to_vec()).map_err(|_| {
                    DisconnectReason::Protocol("the redirection's routing token isn't text".into())
                })?)
            }
            None => None,
        };
        Ok(Self {
            host: host.map_or_else(|| self.host.clone(), |h| h.trim().to_owned()),
            port: self.port,
            load_balance_info,
            session_id: Some(pdu.session_id),
            password_cookie: pdu.password.clone(),
            username: pdu.username.clone().or_else(|| self.username.clone()),
            domain: pdu.domain.clone().or_else(|| self.domain.clone()),
        })
    }
}

impl Session {
    fn emit(&self, ev: EngineEvent) {
        (self.sink)(ev);
    }

    async fn run(self) -> DisconnectReason {
        let reason = self.connect_and_serve().await.unwrap_or_else(|r| r);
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

    /// Connect, following redirections, and serve the session.
    async fn connect_and_serve(&self) -> Result<DisconnectReason, DisconnectReason> {
        let mut hop = Hop {
            host: self.cfg.host.clone(),
            port: self.cfg.port,
            ..Hop::default()
        };
        // Asked for once, on the first connection that needs them, then reused.
        let mut creds = None;
        for redirections in 0.. {
            match self.connect_once(&hop, &mut creds).await? {
                End::Reason(r) => return Ok(r),
                End::Redirect(_) if redirections == MAX_REDIRECTIONS => {
                    return Err(DisconnectReason::Protocol(format!(
                        "the server redirected the connection more than {MAX_REDIRECTIONS} times"
                    )));
                }
                End::Redirect(pdu) => {
                    hop = hop.follow(&pdu)?;
                    tracing::info!(target = %hop.host, session = ?hop.session_id, "server redirection");
                    self.emit(EngineEvent::Redirecting {
                        target: for_display(&format!("{}:{}", hop.host, hop.port)),
                    });
                }
            }
        }
        unreachable!("the loop returns")
    }

    async fn connect_once(
        &self,
        hop: &Hop,
        creds: &mut Option<Option<UiCredentials>>,
    ) -> Result<End, DisconnectReason> {
        let local = || DisconnectReason::Local;
        let host = hop.host.clone();
        let port = hop.port;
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
            )
            .with_cluster_data(cluster_data(hop.session_id));
        if self.cfg.clipboard != ClipboardMode::Off {
            connector =
                connector.with_static_channel(Clipboard::new(self.clip_local.borrow().clone()));
        }
        if let Some(lb) = &hop.load_balance_info {
            connector = connector.with_load_balance_info(lb.clone());
        }
        if let Some(cookie) = &hop.password_cookie {
            connector = connector.with_redirection_password_cookie(cookie.clone());
        }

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
        if creds.is_none() {
            *creds = Some(self.credentials(&host, nla).await?);
        }
        let mut creds = creds.clone().flatten();
        if let Some(c) = &mut creds {
            // A redirection can name the account on the target.
            if let Some(u) = &hop.username {
                c.username.clone_from(u);
            }
            if hop.domain.is_some() {
                c.domain.clone_from(&hop.domain);
            }
        }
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
            ironrdp_connector::ConnectionOutcome::Redirected(pdu) => return Ok(End::Redirect(pdu)),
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
            SharedFrame::try_new(size).map_err(|e| DisconnectReason::Protocol(describe(&e)))?;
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
                    // When the frame arrived: without it, IronRDP answers the server's
                    // bandwidth probes with no measurement, which the server reads as 0 kbps
                    // (Windows then holds back parts of the session while it re-measures).
                    let received_at = active.framed.last_read_at();
                    let outputs = active
                        .stage
                        .process(&mut active.image, action, &payload, received_at)
                        .map_err(|e| DisconnectReason::Protocol(describe(&e)))?;
                    let end = self.handle_outputs(&mut active, outputs).await?;
                    self.clipboard_events(&mut active);
                    if let Some(end) = end {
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
                ActiveStageOutput::DeactivateAll => {
                    tracing::debug!("deactivate all: reactivating");
                    if let Some(end) = self.reactivate(a).await? {
                        return Ok(Some(end));
                    }
                }
                ActiveStageOutput::Terminate(reason) => {
                    return Ok(Some(End::Reason(match reason {
                        GracefulDisconnectReason::UserInitiated => DisconnectReason::Local,
                        r => DisconnectReason::Remote(r.description()),
                    })));
                }
                ActiveStageOutput::ServerRedirection(pdu) => return Ok(Some(End::Redirect(pdu))),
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
                .map_err(|e| DisconnectReason::Protocol(describe(&e)))?;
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
    async fn reactivate(&self, a: &mut Active) -> Result<Option<End>, DisconnectReason> {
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
                    tracing::debug!(?desktop_size, "reactivated");
                    a.image = DecodedImage::new(
                        PixelFormat::BgrX32,
                        desktop_size.width,
                        desktop_size.height,
                    );
                    return self.publish(a, &[]).map(|()| None);
                }
                ConnectionActivationState::Redirected { redirection } => {
                    return Ok(Some(End::Redirect(redirection.clone())));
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
                EngineCommand::ClipboardLocalFormats(f) => {
                    if self.cfg.clipboard.to_remote() {
                        self.clipboard(a, |c| c.set_local_formats(f)).await?;
                    }
                }
                EngineCommand::ClipboardRequest(format) => {
                    if !self.clipboard(a, |c| c.request(format)).await? {
                        self.emit(EngineEvent::ClipboardRemoteData { format, data: None });
                    }
                }
                EngineCommand::ClipboardReply { format, data } => {
                    self.clipboard(a, |c| c.reply(format, data)).await?;
                }
                EngineCommand::ClipboardFileRequest {
                    stream_id,
                    index,
                    range,
                } => {
                    if !self
                        .clipboard(a, |c| c.file_request(stream_id, index, range))
                        .await?
                    {
                        self.emit(EngineEvent::ClipboardFileData {
                            stream_id,
                            data: None,
                        });
                    }
                }
                EngineCommand::ClipboardFileReply { stream_id, data } => {
                    self.clipboard(a, |c| c.file_reply(stream_id, data)).await?;
                }
            }
        }
        Ok(())
    }

    /// Run `f` on the clipboard channel and send what it produces. `false` if the
    /// session has no clipboard channel.
    async fn clipboard(
        &self,
        a: &mut Active,
        f: impl FnOnce(&mut Clipboard) -> Vec<SvcMessage>,
    ) -> Result<bool, DisconnectReason> {
        let Some(c) = a.stage.get_svc_processor_mut::<Clipboard>() else {
            return Ok(false);
        };
        let messages = f(c);
        self.clipboard_events(a);
        if messages.is_empty() || a.closing {
            return Ok(true);
        }
        let bytes = a
            .stage
            .process_svc_processor_messages(SvcProcessorMessages::<Clipboard>::new(messages))
            .map_err(|e| DisconnectReason::Protocol(describe(&e)))?;
        a.write(&bytes).await?;
        Ok(true)
    }

    /// Pass on what the clipboard channel has for the UI.
    fn clipboard_events(&self, a: &mut Active) {
        let Some(c) = a.stage.get_svc_processor_mut::<Clipboard>() else {
            return;
        };
        let mut local = self.clip_local.borrow_mut();
        local.clear();
        local.extend_from_slice(c.local());
        drop(local);
        for ev in c.take_events() {
            self.emit(ev);
        }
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
            .map_err(|e| DisconnectReason::Protocol(describe(&e)))?;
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
        let ready = a.stage.display_control_ready();
        tracing::debug!(?monitors, ?ready, "monitor layout");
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
        _ => DisconnectReason::Protocol(describe(&e)),
    }
}

/// Client Cluster Data: redirection supported, and the session to reconnect to.
fn cluster_data(session_id: Option<u32>) -> ironrdp_pdu::gcc::ClientClusterData {
    use ironrdp_pdu::gcc::{ClientClusterData, RedirectionFlags, RedirectionVersion};
    let mut flags = RedirectionFlags::REDIRECTION_SUPPORTED;
    if session_id.is_some() {
        flags |= RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID;
    }
    ClientClusterData {
        flags,
        redirection_version: RedirectionVersion::V5,
        redirected_session_id: session_id.unwrap_or(0),
    }
}

/// An error and its causes, for the disconnect message and logs.
fn describe(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let part = s.to_string();
        if !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        source = s.source();
    }
    text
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

    fn redirection(flags: ServerRedirectionFlags) -> ServerRedirectionPdu {
        ServerRedirectionPdu {
            session_id: 7,
            flags,
            target_net_address: Some("192.0.2.10".into()),
            load_balance_info: Some(b"Cookie: msts=1\r\n".to_vec()),
            username: Some("alice".into()),
            domain: None,
            password: None,
            target_fqdn: Some("rds2.example.org".into()),
            target_netbios_name: None,
            tsv_url: None,
            redirection_guid: None,
            target_certificate: None,
            target_net_addresses: None,
        }
    }

    fn first_hop() -> Hop {
        Hop {
            host: "rds.example.org".into(),
            port: 3390,
            ..Hop::default()
        }
    }

    #[test]
    fn redirection_prefers_the_target_name_and_keeps_the_port() {
        let next = first_hop()
            .follow(&redirection(ServerRedirectionFlags::TARGET_FQDN))
            .unwrap();
        assert_eq!((next.host.as_str(), next.port), ("rds2.example.org", 3390));
        assert_eq!(next.load_balance_info.as_deref(), Some("Cookie: msts=1"));
        assert_eq!(next.session_id, Some(7));
        assert_eq!(next.username.as_deref(), Some("alice"));
    }

    #[test]
    fn no_redirect_keeps_the_server() {
        let next = first_hop()
            .follow(&redirection(ServerRedirectionFlags::NO_REDIRECT))
            .unwrap();
        assert_eq!(next.host, "rds.example.org");
        assert!(next.load_balance_info.is_some());
    }

    #[test]
    fn rdstls_redirection_is_refused_with_a_reason() {
        let err = first_hop()
            .follow(&redirection(
                ServerRedirectionFlags::PASSWORD_IS_PK_ENCRYPTED,
            ))
            .unwrap_err();
        assert!(matches!(err, DisconnectReason::Protocol(m) if m.contains("RDSTLS")));
    }

    #[test]
    fn cluster_data_names_the_session_only_when_redirected() {
        use ironrdp_pdu::gcc::RedirectionFlags;
        assert!(
            !cluster_data(None)
                .flags
                .contains(RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID)
        );
        let d = cluster_data(Some(9));
        assert!(
            d.flags
                .contains(RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID)
        );
        assert_eq!(d.redirected_session_id, 9);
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
