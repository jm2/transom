// SPDX-License-Identifier: Apache-2.0
//! The UI's side: [`HelperEngine`], an [`RdpEngine`] that runs each session in a
//! helper process (ADR 0009; on Windows, in an AppContainer: ADR 0010, [`windows`]).
//!
//! The helper is untrusted. Everything it sends is bounded by the decoder and checked
//! against the session's state here: desktop sizes, rectangles against the frame,
//! the number of prompts waiting, the video frames' buffers and how many the UI holds.
//! Anything wrong ends the session with an error and kills the helper. Nothing here
//! waits on the helper from the caller's thread except the start-up handshake in
//! `connect`, which has a deadline.

#[cfg(unix)]
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::net::{UnixStream, UnixStream as Stream};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use transom_view_core::config::AudioMode;
use transom_view_core::config::SessionConfig;
use transom_view_core::engine::{
    AuthRequest, CertDecision, CertPrompt, DisconnectReason, EngineCommand, EngineError,
    EngineEvent, EngineHandle, EventSink, Finished, GatewayMessage, RdpEngine, SharedFrame, Waker,
};
use transom_view_core::geometry::remote_desktop_size_ok;
#[cfg(unix)]
use transom_view_core::video::VideoDecode;
use transom_view_core::video::{DmabufFrame, Region, VideoUpdate};
use zeroize::Zeroize;

use crate::io::{FrameReader, ReadError};
#[cfg(windows)]
use crate::pipe::Stream;
use crate::wire::{self, BUILD, Direction, FromHelper, PROTOCOL, Start, ToHelper};
#[cfg(windows)]
use windows::HelperChild as Child;

/// What comes with a message besides its bytes: file descriptors on Unix (only Linux
/// passes any: video frames). On Windows nothing does, and this has no values: the
/// pipes carry bytes alone.
#[cfg(unix)]
type Passed = OwnedFd;
#[cfg(windows)]
type Passed = std::convert::Infallible;

/// The helper's file name, looked for next to the running executable.
pub const HELPER_NAME: &str = "transom-engine";
/// How long `connect` waits for the helper to take the session and say it started.
const STARTUP: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(10)
};
/// How long a helper that should stop (asked to disconnect, or its socket closed) has
/// before it is killed.
const GRACE: Duration = Duration::from_secs(5);
/// The most prompts (credentials, certificates, RD Gateway messages) waiting for the
/// user at once. The engine asks one at a time; more is a misbehaving helper.
pub const MAX_PROMPTS: usize = 4;
/// The most video frames the UI holds from one helper at once (each with a file
/// descriptor per plane, and the GPU memory behind it). The view keeps a frame per
/// video layer, the engine has at most four hardware decoders, and a frame is held a
/// little longer while the GPU still reads it: more is a helper that floods the UI
/// with layers, and ends the session.
#[cfg_attr(windows, expect(dead_code, reason = "no video frames on Windows"))]
pub const MAX_HELD_FRAMES: usize = 32;

/// Environment variables the helper keeps; everything else is cleared, the session
/// bus and the display among them. Not containment (a library can find the session
/// bus without them): the sandbox is. (Windows: [`windows::helper_env`].)
#[cfg(unix)]
const KEEP_ENV: &[&str] = &[
    // Logging.
    "RUST_LOG",
    "RUST_BACKTRACE",
    "WLOG_LEVEL",
    "WLOG_FILTER",
    // Locale and time zone.
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    // Where libraries look for the user's settings, and temporary files.
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    // A CA bundle the user chose, for certificate validation.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // OpenSSL's configuration and providers (the AppImage's AppRun points
    // OPENSSL_MODULES at its legacy provider, which NTLM needs).
    "OPENSSL_CONF",
    "OPENSSL_MODULES",
    // Kerberos' configuration (the ticket cache is added for Kerberos sessions).
    "KRB5_CONFIG",
    // In a Flatpak: which sockets were granted (devices::usable reads it).
    "FLATPAK_ID",
];

/// What sessions with hardware video decoding also keep: the VA-API driver to load,
/// and where (the Flatpak's GL extensions set this), and libva's logging.
#[cfg(unix)]
const VIDEO_ENV: &[&str] = &[
    "LIBVA_DRIVER_NAME",
    "LIBVA_DRIVERS_PATH",
    "LIBVA_MESSAGING_LEVEL",
];

/// An [`RdpEngine`] that runs each session in its own `transom-engine` process.
#[derive(Debug, Clone)]
pub struct HelperEngine {
    #[cfg_attr(
        windows,
        expect(
            dead_code,
            reason = "each helper has its AppContainer's FreeRDP folder"
        )
    )]
    config_dir: PathBuf,
    helper: Option<PathBuf>,
}

impl HelperEngine {
    /// `config_dir` is FreeRDP's configuration folder, as for `FreeRdpEngine::new`. (On
    /// Windows each helper has its AppContainer's instead.)
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            helper: None,
        }
    }

    /// Run this helper rather than the one next to the executable.
    pub fn with_helper(mut self, path: impl Into<PathBuf>) -> Self {
        self.helper = Some(path.into());
        self
    }

    /// The helper to run: the one given with [`with_helper`](Self::with_helper), else
    /// `transom-engine` (`transom-engine.exe`) next to the running executable. Never one
    /// the environment names: the helper gets the session's passwords, and whatever can
    /// set the app's environment shouldn't pick a program for them.
    pub fn helper_path(&self) -> io::Result<PathBuf> {
        if let Some(p) = &self.helper {
            return Ok(p.clone());
        }
        let exe = std::env::current_exe()?;
        let dir = exe.parent().unwrap_or(Path::new("/"));
        Ok(dir.join(format!("{HELPER_NAME}{}", std::env::consts::EXE_SUFFIX)))
    }

    /// Whether a session can run in the helper ([`in_process_reason`]).
    ///
    /// [`in_process_reason`]: Self::in_process_reason
    pub fn supports(config: &SessionConfig) -> bool {
        Self::in_process_reason(config).is_none()
    }

    /// Why a session can't run in the helper yet, if it can't, as "it …":
    /// - outside Linux, it shares USB devices: the helper hasn't been tried with them
    ///   there (on Linux its sandbox lets FreeRDP open them: ADR 0009, Containment);
    /// - on macOS, it records from the microphone or shares smart cards: those go
    ///   through system services (privacy permissions, CryptoTokenKit) that the
    ///   helper's sandbox refuses (ADR 0011);
    /// - on Windows, it needs a device, a folder, a Kerberos ticket or an address that
    ///   the helper's AppContainer doesn't give and Transom doesn't broker yet
    ///   ([`windows::in_process_reason`], ADR 0010).
    pub fn in_process_reason(config: &SessionConfig) -> Option<&'static str> {
        #[cfg(windows)]
        return windows::in_process_reason(config);
        #[cfg(not(windows))]
        {
            if !cfg!(target_os = "linux") && !config.redirections.usb.is_empty() {
                return Some("it shares USB devices");
            }
            if cfg!(target_os = "macos") {
                if config.microphone {
                    return Some("it records from the microphone, which the macOS helper can't");
                }
                if config.redirections.smartcards {
                    return Some("it shares smart cards, which the macOS helper can't reach");
                }
            }
            None
        }
    }

    #[cfg(unix)]
    fn spawn(&self, config: &SessionConfig) -> Result<(UnixStream, Child), EngineError> {
        let path = self
            .helper_path()
            .map_err(|e| EngineError::Init(format!("finding the engine helper: {e}")))?;
        let (ours, theirs) = UnixStream::pair()
            .map_err(|e| EngineError::Init(format!("creating the engine helper's socket: {e}")))?;
        let mut cmd = Command::new(&path);
        cmd.env_clear()
            .envs(helper_env(config, std::env::vars_os()))
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            // FreeRDP logs to stdout: with the app's own log.
            .stdout(Stdio::from(io::stderr()))
            .stderr(Stdio::inherit());
        // A process group of its own: Seatbelt lets a sandboxed process read the
        // arguments and environment (kern.procargs2) of a process in its own group,
        // whatever its profile says (transom-view-sandbox's OTHER_PROCESSES).
        #[cfg(target_os = "macos")]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd.spawn().map_err(|e| {
            EngineError::Init(format!(
                "starting the engine helper {}: {e}",
                path.display()
            ))
        })?;
        // The Command holds our copy of the helper's end: close it, or its exit would
        // never read as end-of-file.
        drop(cmd);
        tracing::info!(pid = child.id(), "engine helper started");
        Ok((ours, child))
    }
}

impl RdpEngine for HelperEngine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        #[cfg(unix)]
        {
            let (sock, child) = self.spawn(&config)?;
            connect_over(sock, Some(child), &self.config_dir, config, sink)
        }
        #[cfg(windows)]
        {
            let path = self
                .helper_path()
                .map_err(|e| EngineError::Init(format!("finding the engine helper: {e}")))?;
            let (sock, child, config_dir) = windows::spawn(&path)?;
            connect_over(sock, Some(child), &config_dir, config, sink).map_err(windows::explain)
        }
    }
}

/// The variables of `vars` the helper keeps for this session.
#[cfg(unix)]
fn helper_env(
    config: &SessionConfig,
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let r = &config.redirections;
    let audio = config.audio == AudioMode::Local || config.microphone;
    let video = config.video_decode != VideoDecode::Software;
    let keep = |name: &OsStr| {
        let Some(name) = name.to_str() else {
            return false;
        };
        KEEP_ENV.contains(&name)
            || (video && VIDEO_ENV.contains(&name))
            || (config.kerberos && name == "KRB5CCNAME")
            // PulseAudio, or PipeWire's PulseAudio server.
            || (audio && matches!(name, "XDG_RUNTIME_DIR" | "PULSE_SERVER" | "PULSE_COOKIE"))
            || (r.smartcards && name == "PCSCLITE_CSOCK_NAME")
            || (r.printers && name == "CUPS_SERVER")
    };
    vars.filter(|(k, _)| keep(k)).collect()
}

/// Start a session with a helper already running at the other end of `sock` (its
/// process `child`, if there is one to wait for and kill).
pub(crate) fn connect_over(
    sock: Stream,
    child: Option<Child>,
    config_dir: &Path,
    config: SessionConfig,
    sink: EventSink,
) -> Result<EngineHandle, EngineError> {
    let shared = Arc::new(Shared {
        out: Mutex::new(
            sock.try_clone()
                .map_err(|e| EngineError::Init(format!("the engine helper's socket: {e}")))?,
        ),
        child: Mutex::new(child),
        prompts: AtomicUsize::new(0),
        finished: Finished::new(),
        stopping: AtomicBool::new(false),
    });
    let mut reader = FrameReader::new(sock, Direction::FromHelper);
    if let Err(e) = handshake(&shared, &mut reader, config_dir, config) {
        shared.kill();
        let status = shared.reap();
        return Err(e.unwrap_or_else(|| {
            let status = status.map(|s| format!(" ({s})")).unwrap_or_default();
            EngineError::Init(format!("the engine helper didn't start: it exited{status}"))
        }));
    }

    let (tx, rx) = mpsc::channel::<EngineCommand>();
    let sending = shared.clone();
    let spawned = thread::Builder::new()
        .name("transom-ipc-send".into())
        .spawn(move || {
            for cmd in rx {
                if let Err(e) = sending.send(&ToHelper::Command(cmd)) {
                    tracing::debug!("writing to the engine helper: {e}");
                    break;
                }
            }
            // The handle is gone: the helper reads end-of-file and exits.
            let _ = sending.lock_out().shutdown(Shutdown::Write);
        });
    if let Err(e) = spawned {
        shared.kill();
        shared.reap();
        return Err(EngineError::Init(format!(
            "starting the engine thread: {e}"
        )));
    }
    let receiving = shared.clone();
    let spawned = thread::Builder::new()
        .name("transom-ipc-recv".into())
        .spawn(move || receive(reader, receiving, sink));
    if let Err(e) = spawned {
        shared.kill();
        shared.reap();
        return Err(EngineError::Init(format!(
            "starting the engine thread: {e}"
        )));
    }
    let finished = shared.finished.clone();
    Ok(EngineHandle::new(
        tx,
        Arc::new(HelperWaker(shared)),
        finished,
    ))
}

/// Send the session to the helper and wait for it to say how starting the engine went,
/// so `connect` returns the engine's own errors: all of it within [`STARTUP`].
/// `Err(None)`: the helper went away.
///
/// One deadline for the whole exchange, not a timeout per read: a helper that doesn't
/// read would hold the write of the session (which can be larger than the socket's
/// buffer), and one that answers a byte at a time would keep each read within any
/// per-read limit. At the deadline the socket is shut down, which ends the write or
/// read in progress; the caller then kills the helper.
fn handshake(
    shared: &Shared,
    reader: &mut FrameReader<Stream>,
    config_dir: &Path,
    config: SessionConfig,
) -> Result<(), Option<EngineError>> {
    let init = |e: io::Error| {
        Some(EngineError::Init(format!(
            "the engine helper's socket: {e}"
        )))
    };
    let sock = reader.get_ref().try_clone().map_err(init)?;
    let expired = Arc::new(AtomicBool::new(false));
    let (done, wait) = mpsc::channel::<()>();
    let watchdog = {
        let expired = expired.clone();
        thread::Builder::new()
            .name("transom-helper-start".into())
            .spawn(move || {
                // Disconnected (`done` dropped): the exchange is over.
                if wait.recv_timeout(STARTUP) == Err(mpsc::RecvTimeoutError::Timeout) {
                    expired.store(true, Ordering::SeqCst);
                    let _ = sock.shutdown(Shutdown::Both);
                }
            })
            .map_err(init)?
    };
    let result = exchange(shared, reader, config_dir, config);
    drop(done);
    let _ = watchdog.join();
    if expired.load(Ordering::SeqCst) {
        // Whatever the exchange made of it, the socket is shut down.
        return Err(Some(EngineError::Init(format!(
            "the engine helper didn't start: it didn't answer within {} s",
            STARTUP.as_secs()
        ))));
    }
    result
}

/// [`handshake`]'s messages, without its deadline.
fn exchange(
    shared: &Shared,
    reader: &mut FrameReader<Stream>,
    config_dir: &Path,
    config: SessionConfig,
) -> Result<(), Option<EngineError>> {
    let fail = |what: &str| {
        Some(EngineError::Init(format!(
            "the engine helper didn't start: {what}"
        )))
    };
    let io_fail = |e: io::Error| match e.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe => None,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            fail(&format!("it didn't answer within {} s", STARTUP.as_secs()))
        }
        _ => fail(&e.to_string()),
    };
    let start = ToHelper::Start(Box::new(Start {
        protocol: PROTOCOL,
        build: BUILD.into(),
        config_dir: config_dir.to_owned(),
        config,
    }));
    let mut buf = Vec::new();
    let encoded = start.encode(&mut buf);
    drop(start); // the passwords (SecretString wipes them)
    if let Err(e) = encoded {
        return Err(Some(EngineError::Config(e.to_string())));
    }
    let written = shared.lock_out().write_all(&buf);
    buf.zeroize();
    written.map_err(io_fail)?;

    let mut fds = Vec::new();
    let frame = match next_frame(reader, &mut fds) {
        Ok(Some(f)) => f,
        Ok(None) | Err(ReadError::Truncated) => return Err(None),
        Err(ReadError::Io(e)) => return Err(io_fail(e)),
        Err(e) => return Err(fail(&e.to_string())),
    };
    if !fds.is_empty() {
        return Err(fail("it sent file descriptors with its first message"));
    }
    match wire::decode_from_helper(frame) {
        Ok(FromHelper::Started {
            protocol,
            build,
            result,
        }) => {
            if protocol != PROTOCOL || build != BUILD {
                return Err(fail(&format!(
                    "it is version {build} (protocol {protocol}), not {BUILD} (protocol {PROTOCOL})"
                )));
            }
            result.map_err(Some)?;
        }
        Ok(_) => return Err(fail("it sent something else first")),
        Err(e) => return Err(fail(&e.to_string())),
    }
    Ok(())
}

/// The next frame from the helper, with the descriptors that came with it in `fds`.
/// Only Linux passes any (video frames); elsewhere a frame comes without.
fn next_frame<'r>(
    reader: &'r mut FrameReader<Stream>,
    fds: &mut Vec<Passed>,
) -> Result<Option<&'r [u8]>, ReadError> {
    #[cfg(target_os = "linux")]
    return reader.read_frame_with_fds(fds);
    #[cfg(not(target_os = "linux"))]
    {
        fds.clear();
        reader.read_frame()
    }
}

/// What the UI's threads share for one helper.
#[derive(Debug)]
struct Shared {
    /// The socket's write side, for commands and answers.
    out: Mutex<Stream>,
    child: Mutex<Option<Child>>,
    /// Prompts waiting for the user.
    prompts: AtomicUsize,
    finished: Finished,
    /// The helper was asked to stop; the deadline has started.
    stopping: AtomicBool,
}

impl Shared {
    fn lock_out(&self) -> std::sync::MutexGuard<'_, Stream> {
        self.out.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write one message. A broken pipe is an error here, never a signal: Rust
    /// programs ignore SIGPIPE.
    fn send(&self, msg: &ToHelper) -> io::Result<()> {
        let mut buf = Vec::new();
        msg.encode(&mut buf).map_err(io::Error::other)?;
        let r = self.lock_out().write_all(&buf);
        if msg.is_secret() {
            buf.zeroize();
        }
        r
    }

    fn kill(&self) {
        if let Some(c) = self
            .child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            // Fails only if it has been reaped already.
            let _ = c.kill();
        }
    }

    /// Wait for the helper to exit, killing it after [`GRACE`]. Polls: only at the
    /// end of a session, for a process that is exiting.
    fn reap(&self) -> Option<ExitStatus> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let c = child.as_mut()?;
        let deadline = Instant::now() + GRACE;
        loop {
            match c.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() >= deadline => {
                    tracing::warn!(pid = c.id(), "the engine helper didn't exit; killing it");
                    let _ = c.kill();
                    return c.wait().ok();
                }
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(e) => {
                    tracing::warn!("waiting for the engine helper: {e}");
                    return None;
                }
            }
        }
    }

    /// The helper was asked to stop: kill it if it hasn't after [`GRACE`].
    fn start_deadline(self: &Arc<Self>) {
        if self.stopping.swap(true, Ordering::SeqCst) || self.finished.is_set() {
            return;
        }
        let shared = self.clone();
        let spawned = thread::Builder::new()
            .name("transom-ipc-deadline".into())
            .spawn(move || {
                if !shared.finished.wait(GRACE) {
                    tracing::warn!("the engine helper didn't stop; killing it");
                    shared.kill();
                }
            });
        if spawned.is_err() {
            self.kill();
        }
    }
}

/// `wake` has nothing to do (commands go straight to the socket); `abort` starts the
/// deadline for the helper to stop.
#[derive(Debug)]
struct HelperWaker(Arc<Shared>);

impl Waker for HelperWaker {
    fn wake(&self) {}

    fn abort(&self) {
        self.0.start_deadline();
    }
}

/// The receiving thread: read, check and pass on the helper's messages until the
/// session ends; then reap the helper and set `Finished`.
fn receive(mut reader: FrameReader<Stream>, shared: Arc<Shared>, sink: EventSink) {
    let _finished = shared.finished.guard(); // set last, even on panic
    let mut session = Session {
        sink,
        frame: None,
        shared: shared.clone(),
        ended: false,
        held: Arc::new(AtomicUsize::new(0)),
        releases: None,
    };
    // A message's descriptors close when it has been handled, unless a video frame
    // took them; those that came with a message that shouldn't bring them close too.
    let mut fds = Vec::new();
    let failure = loop {
        let frame = match next_frame(&mut reader, &mut fds) {
            Ok(Some(f)) => f,
            Ok(None) => break None,
            Err(e) => break Some(e.to_string()),
        };
        match wire::decode_from_helper(frame) {
            Ok(msg) if msg.fds() != fds.len() => {
                break Some(format!(
                    "a message that brings {} file descriptors came with {}",
                    msg.fds(),
                    fds.len()
                ));
            }
            Ok(msg) => match session.handle(msg, std::mem::take(&mut fds)) {
                Ok(true) => {}
                Ok(false) => break None,
                Err(why) => break Some(why),
            },
            Err(e) => break Some(e.to_string()),
        }
    };
    drop(fds);
    if let Some(why) = &failure {
        tracing::error!("the engine helper sent an invalid message ({why}); ending the session");
        shared.kill();
    }
    // Not through `out`: the sending thread may hold it, blocked on a helper that
    // doesn't read.
    let _ = reader.get_ref().shutdown(Shutdown::Both);
    let status = shared.reap();
    if !session.ended {
        let stopping = shared.stopping.load(Ordering::SeqCst);
        let reason = match (failure, status) {
            (Some(why), _) => DisconnectReason::Protocol(format!(
                "the engine process sent an invalid message ({why})"
            )),
            // Asked to disconnect, and gone (or killed at the deadline) without
            // saying so: still the disconnect that was asked for.
            (None, status) if stopping => {
                tracing::warn!(?status, "the engine helper stopped without a reason");
                DisconnectReason::Local
            }
            (None, Some(s)) => {
                DisconnectReason::Protocol(format!("the engine process stopped unexpectedly ({s})"))
            }
            (None, None) => {
                DisconnectReason::Protocol("the engine process stopped unexpectedly".into())
            }
        };
        (session.sink)(EngineEvent::Disconnected(reason));
    } else if let Some(s) = status.filter(|s| !s.success()) {
        tracing::warn!("the engine helper exited with {s}");
    }
}

/// The session as the UI sees it: its own copy of the frame, and the prompts.
struct Session {
    sink: EventSink,
    /// The UI's framebuffer, a copy of the helper's.
    frame: Option<SharedFrame>,
    shared: Arc<Shared>,
    /// `Disconnected` was passed on.
    ended: bool,
    /// The video frames the UI holds ([`MAX_HELD_FRAMES`]).
    #[cfg_attr(windows, expect(dead_code, reason = "no video frames on Windows"))]
    held: Arc<AtomicUsize>,
    /// Where a frame's release goes when the UI drops it, once there has been one
    /// ([`Session::releaser`]).
    #[cfg_attr(windows, expect(dead_code, reason = "no video frames on Windows"))]
    releases: Option<mpsc::Sender<u64>>,
}

impl Session {
    fn emit(&self, ev: EngineEvent) {
        (self.sink)(ev);
    }

    /// Check one message, and the descriptors that came with it (as many as it
    /// brings), and act on it. `Ok(false)`: the session is over.
    fn handle(&mut self, msg: FromHelper<'_>, fds: Vec<Passed>) -> Result<bool, String> {
        let ev = match msg {
            FromHelper::Started { .. } => return Err("a second start message".into()),
            FromHelper::Progress(s) => EngineEvent::Progress(s),
            FromHelper::Connected { desktop, scale } => {
                check_size(desktop)?;
                let frame = SharedFrame::try_new(desktop).map_err(|e| e.to_string())?;
                self.frame = Some(frame.clone());
                EngineEvent::Connected {
                    desktop,
                    scale,
                    frame,
                }
            }
            FromHelper::Pixels { frame, rect, data } => {
                check_size(frame)?;
                // The decoder checked that the edges don't overflow and that `data`
                // is exactly the rectangle.
                if rect.is_empty()
                    || rect.x + rect.width > frame.width
                    || rect.y + rect.height > frame.height
                {
                    return Err("pixels outside the frame".into());
                }
                let ours = self
                    .frame
                    .as_ref()
                    .ok_or("pixels before the session connected")?;
                let mut f = ours.lock();
                if f.size != frame {
                    // The engine resized its frame, keeping what it had (the event
                    // follows).
                    f.try_resize_keeping(frame).map_err(|e| e.to_string())?;
                }
                let row = rect.width as usize * 4;
                for (i, src) in data.chunks_exact(row).enumerate() {
                    let at = (rect.y as usize + i) * f.stride + rect.x as usize * 4;
                    f.pixels[at..at + row].copy_from_slice(src);
                }
                return Ok(true);
            }
            FromHelper::FrameUpdate { damage, video } => {
                let ours = self
                    .frame
                    .as_ref()
                    .ok_or("a frame update before the session connected")?;
                let size = ours.lock().size;
                EngineEvent::FrameUpdate {
                    damage: damage.into_iter().filter_map(|r| r.clip(size)).collect(),
                    video: self.video(video, fds)?,
                }
            }
            FromHelper::VideoReset => EngineEvent::VideoReset,
            FromHelper::DesktopResized(size) => {
                check_size(size)?;
                if let Some(ours) = &self.frame {
                    let mut f = ours.lock();
                    if f.size != size {
                        f.try_resize_keeping(size).map_err(|e| e.to_string())?;
                    }
                }
                EngineEvent::DesktopResized(size)
            }
            FromHelper::Pointer(p) => EngineEvent::Pointer(p),
            FromHelper::PointerPosition { x, y } => EngineEvent::PointerPosition { x, y },
            FromHelper::AuthRequired {
                id,
                kind,
                host,
                username,
                domain,
                unprotected,
            } => {
                let reply = self.prompt(move |c: Option<Option<_>>| ToHelper::AuthReply {
                    id,
                    credentials: c.flatten(),
                })?;
                EngineEvent::AuthRequired(AuthRequest {
                    kind,
                    host,
                    username,
                    domain,
                    unprotected,
                    reply,
                })
            }
            FromHelper::CertificatePrompt {
                id,
                info,
                previous_fingerprint,
            } => {
                let reply = self.prompt(move |d: Option<CertDecision>| ToHelper::CertReply {
                    id,
                    decision: d.unwrap_or(CertDecision::Reject),
                })?;
                EngineEvent::CertificatePrompt(CertPrompt {
                    info,
                    previous_fingerprint,
                    reply,
                })
            }
            FromHelper::GatewayMessage {
                id,
                kind,
                gateway,
                text,
                display_required,
                consent_required,
            } => {
                let reply = self.prompt(move |a: Option<bool>| ToHelper::GatewayReply {
                    id,
                    accept: a.unwrap_or(false),
                })?;
                EngineEvent::GatewayMessage(GatewayMessage {
                    kind,
                    gateway,
                    text,
                    display_required,
                    consent_required,
                    reply,
                })
            }
            FromHelper::Notice(t) => EngineEvent::Notice(t),
            FromHelper::Redirecting { target } => EngineEvent::Redirecting { target },
            FromHelper::ResizeAvailable => EngineEvent::ResizeAvailable,
            FromHelper::ClipboardRemoteFormats(f) => EngineEvent::ClipboardRemoteFormats(f),
            FromHelper::ClipboardRemoteData { format, data } => {
                EngineEvent::ClipboardRemoteData { format, data }
            }
            FromHelper::ClipboardDataRequest(f) => EngineEvent::ClipboardDataRequest(f),
            FromHelper::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            } => EngineEvent::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            },
            FromHelper::ClipboardFileData { stream_id, data } => {
                EngineEvent::ClipboardFileData { stream_id, data }
            }
            FromHelper::Disconnected(r) => {
                self.ended = true;
                self.emit(EngineEvent::Disconnected(r));
                return Ok(false);
            }
        };
        self.emit(ev);
        Ok(true)
    }

    /// The video layers of a frame update, with the frames' buffers (`fds`, a plane's
    /// each in order) checked. Each frame the UI takes is held until it is dropped,
    /// which tells the helper it may reuse the buffer.
    fn video(
        &mut self,
        layers: Vec<wire::VideoLayer>,
        fds: Vec<Passed>,
    ) -> Result<Vec<VideoUpdate>, String> {
        let mut fds = fds.into_iter();
        let mut out = Vec::with_capacity(layers.len());
        for l in layers {
            let region = Region::from_disjoint(l.region)
                .ok_or("a video region of overlapping rectangles")?;
            let frame = match l.frame {
                Some(f) => {
                    // As many as the frame's planes: the caller matched the counts.
                    let planes = fds.by_ref().take(f.planes.len()).collect();
                    Some(Arc::new(self.import(f, planes)?))
                }
                None => None,
            };
            out.push(VideoUpdate {
                surface: l.surface,
                origin: l.origin,
                frame,
                region,
            });
        }
        Ok(out)
    }

    /// A video frame the helper decoded, held for the UI: checked first, as
    /// [`dmabuf::check`] says.
    #[cfg(unix)]
    fn import(&mut self, f: wire::VideoFrame, fds: Vec<Passed>) -> Result<DmabufFrame, String> {
        let planes = dmabuf::check(&f, fds)?;
        let tx = self.releaser()?;
        if self.held.fetch_add(1, Ordering::SeqCst) >= MAX_HELD_FRAMES {
            self.held.fetch_sub(1, Ordering::SeqCst);
            return Err(format!(
                "more than {MAX_HELD_FRAMES} video frames held at once"
            ));
        }
        let release = Release {
            id: f.id,
            tx,
            held: self.held.clone(),
        };
        Ok(DmabufFrame::new(
            f.width,
            f.height,
            f.fourcc,
            f.modifier,
            planes,
            Box::new(release),
        ))
    }

    /// No video frame comes on Windows: none comes without its buffers' descriptors,
    /// and none cross the pipes (see [`next_frame`]).
    #[cfg(windows)]
    fn import(&mut self, _: wire::VideoFrame, _: Vec<Passed>) -> Result<DmabufFrame, String> {
        Err("a video frame, which this system can't take from the engine process".into())
    }

    /// Where the UI's releases go: a thread that writes each to the helper, started
    /// with the first frame. The view drops frames on the main thread, which mustn't
    /// wait on the socket. The thread ends once the session and every frame it held
    /// are gone, which can be after the helper is.
    #[cfg_attr(windows, expect(dead_code, reason = "no video frames on Windows"))]
    fn releaser(&mut self) -> Result<mpsc::Sender<u64>, String> {
        if let Some(tx) = &self.releases {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<u64>();
        let shared = self.shared.clone();
        thread::Builder::new()
            .name("transom-ipc-release".into())
            .spawn(move || {
                for id in rx {
                    if let Err(e) = shared.send(&ToHelper::VideoRelease { id }) {
                        tracing::trace!("video frame {id} not released: {e}");
                    }
                }
            })
            .map_err(|e| format!("can't take video frames: {e}"))?;
        self.releases = Some(tx.clone());
        Ok(tx)
    }

    /// A reply channel for a prompt, with a thread that sends the user's answer (or,
    /// when the request is dropped, `answer(None)`) to the helper.
    fn prompt<T: Send + 'static>(
        &self,
        answer: impl FnOnce(Option<T>) -> ToHelper + Send + 'static,
    ) -> Result<SyncSender<T>, String> {
        let shared = self.shared.clone();
        if shared.prompts.fetch_add(1, Ordering::SeqCst) >= MAX_PROMPTS {
            shared.prompts.fetch_sub(1, Ordering::SeqCst);
            return Err(format!("more than {MAX_PROMPTS} prompts at once"));
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let waiting = shared.clone();
        let spawned = thread::Builder::new()
            .name("transom-ipc-prompt".into())
            .spawn(move || {
                let msg = answer(rx.recv().ok());
                if let Err(e) = waiting.send(&msg) {
                    tracing::debug!("the engine helper is gone; answer dropped: {e}");
                }
                waiting.prompts.fetch_sub(1, Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            shared.prompts.fetch_sub(1, Ordering::SeqCst);
            return Err(format!("can't wait for the answer: {e}"));
        }
        Ok(tx)
    }
}

/// What keeps a video frame the UI holds: dropped, it counts the frame out and tells
/// the helper.
#[cfg_attr(windows, expect(dead_code, reason = "no video frames on Windows"))]
struct Release {
    id: u64,
    tx: mpsc::Sender<u64>,
    held: Arc<AtomicUsize>,
}

impl Drop for Release {
    fn drop(&mut self) {
        self.held.fetch_sub(1, Ordering::SeqCst);
        // After the session the helper is gone; nothing to tell.
        let _ = self.tx.send(self.id);
    }
}

/// Checking a video frame's buffers before the UI hands them to the GPU.
#[cfg(target_os = "linux")]
mod dmabuf {
    use std::os::fd::OwnedFd;

    use rustix::fs::SeekFrom;
    use transom_view_core::geometry::{Size, remote_desktop_size_ok};
    use transom_view_core::video::{DmabufPlane, FOURCC_NV12};

    use crate::wire::{VideoFrame, VideoPlane};

    /// `DMA_BUF_MAGIC`, the dmabuf filesystem's `f_type`.
    const DMA_BUF_MAGIC: u64 = 0x444d_4142;
    /// What a frame's buffers may be: dmabufs, and in tests memfds (`TMPFS_MAGIC`).
    const BUFFER_FS: &[u64] = if cfg!(test) {
        &[DMA_BUF_MAGIC, 0x0102_1994]
    } else {
        &[DMA_BUF_MAGIC]
    };

    /// The planes of frame `f`, with `fds` its buffers, if they are what the engine
    /// exports: NV12 (two planes: Y, then Cb and Cr interleaved at half the height), of
    /// a size the UI takes for a desktop, each buffer a dmabuf that holds its plane
    /// whole: `offset + stride × rows` within the buffer's size (`lseek` to its end),
    /// the stride at least a row of pixels.
    pub(super) fn check(f: &VideoFrame, fds: Vec<OwnedFd>) -> Result<Vec<DmabufPlane>, String> {
        if f.fourcc != FOURCC_NV12 || f.planes.len() != 2 || fds.len() != 2 {
            return Err(format!(
                "a video frame of format {:#010x} with {} planes",
                f.fourcc,
                f.planes.len()
            ));
        }
        if !remote_desktop_size_ok(Size::new(f.width, f.height)) {
            return Err(format!("a {}×{} video frame", f.width, f.height));
        }
        let (w, h) = (u64::from(f.width), u64::from(f.height));
        // Bytes per row and rows: Y, then CbCr pairs for every two pixels and lines.
        let shapes = [(w, h), (w.div_ceil(2) * 2, h.div_ceil(2))];
        f.planes
            .iter()
            .zip(fds)
            .zip(shapes)
            .map(|((p, fd), (row, rows))| {
                plane(&fd, *p, row, rows)?;
                Ok(DmabufPlane {
                    fd,
                    offset: p.offset,
                    stride: p.stride,
                })
            })
            .collect()
    }

    fn plane(fd: &OwnedFd, p: VideoPlane, row: u64, rows: u64) -> Result<(), String> {
        let fs = rustix::fs::fstatfs(fd).map_err(|e| format!("a video frame's buffer: {e}"))?;
        #[allow(clippy::unnecessary_cast)] // the type of `f_type` depends on the target
        let kind = fs.f_type as u64;
        if !BUFFER_FS.contains(&kind) {
            return Err("a video frame whose buffer isn't a dmabuf".into());
        }
        let len = rustix::fs::seek(fd, SeekFrom::End(0))
            .map_err(|e| format!("a video frame's buffer: {e}"))?;
        // No overflow: each is under 2³², and `rows` under 2¹⁶.
        let end = u64::from(p.offset) + u64::from(p.stride) * rows;
        if u64::from(p.stride) < row || end > len {
            return Err(format!(
                "a video plane at {} with stride {} for {row} × {rows} bytes, in a buffer of {len}",
                p.offset, p.stride
            ));
        }
        Ok(())
    }
}

/// Elsewhere on Unix no descriptors cross, so no frame gets this far (see
/// [`next_frame`]).
#[cfg(all(unix, not(target_os = "linux")))]
mod dmabuf {
    use std::os::fd::OwnedFd;

    use transom_view_core::video::DmabufPlane;

    use crate::wire::VideoFrame;

    pub(super) fn check(_: &VideoFrame, _: Vec<OwnedFd>) -> Result<Vec<DmabufPlane>, String> {
        Err("a video frame, which this system can't take from the engine process".into())
    }
}

/// A desktop size the UI accepts from the helper: the limit the engine puts on a
/// server.
fn check_size(size: transom_view_core::geometry::Size) -> Result<(), String> {
    if remote_desktop_size_ok(size) {
        Ok(())
    } else {
        Err(format!("a {}×{} desktop", size.width, size.height))
    }
}

#[cfg(test)]
mod tests;
#[cfg(any(windows, test))]
mod windows;
