// SPDX-License-Identifier: Apache-2.0
//! [`RdpEngine`] implementation on FreeRDP 3.
//!
//! One engine thread per session owns the FreeRDP context. FreeRDP may invoke some
//! callbacks (paint, display-control caps) from its channel threads, so everything
//! callbacks touch is in [`State`], which is `Sync`.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;
use transom_view_core::config::{CertPolicy, GatewayConfig, SecurityMode, SessionConfig};
use transom_view_core::engine::{
    AuthKind, AuthRequest, CertDecision, CertPrompt, ConnectStage, Credentials, DisconnectReason,
    EngineCommand, EngineError, EngineEvent, EngineHandle, EventSink, Finished, GatewayMessage,
    GatewayMessageKind, InputEvent, MouseButton, PointerEvent, PointerImage, RdpEngine, Rect,
    SharedFrame, Waker,
};
use transom_view_core::geometry::{ScaleFactors, Size};
use transom_view_core::monitors::{self, RemoteMonitor};
use transom_view_core::rdpfile::valid_host;
use transom_view_core::trust::{self, CertInfo};

use crate::ffi;

/// `FREERDP_PIXEL_FORMAT(32, BGRA, 0, 8, 8, 8)`: function-like macro, not bound.
/// `WAIT_FAILED`: a cast macro in the Windows SDK, which bindgen can't evaluate there.
const WAIT_FAILED: u32 = 0xFFFF_FFFF;
const PIXEL_FORMAT_BGRX32: u32 = (32 << 24) | (4 << 16) | (8 << 8) | (8 << 4) | 8;
/// `FREERDP_PIXEL_FORMAT(32, BGRA, 8, 8, 8, 8)`.
const PIXEL_FORMAT_BGRA32: u32 = PIXEL_FORMAT_BGRX32 | (8 << 12);
const TRUE: ffi::BOOL = 1;
const FALSE: ffi::BOOL = 0;
/// Windows rejects monitor layouts sent faster than this (xfreerdp uses the same).
const LAYOUT_MIN_INTERVAL: Duration = Duration::from_millis(200);
/// How often blocked prompts re-check for an abort.
const PROMPT_POLL: Duration = Duration::from_millis(100);
/// Server redirections followed per connection, as the IronRDP engine does: two
/// servers can't bounce the client between them forever. FreeRDP follows a
/// redirection that arrives while connecting from inside that connection attempt, so
/// this also bounds how deep that recursion goes.
const MAX_REDIRECTIONS: u32 = 5;

/// FreeRDP 3 backend.
#[derive(Debug, Clone)]
pub struct FreeRdpEngine {
    config_dir: PathBuf,
    usb: UsbSharing,
}

/// Which USB devices FreeRDP opens for a session's selectors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum UsbSharing {
    /// By vendor and product ID: the matching devices attached when the channel
    /// opens, and those plugged in during the session.
    #[default]
    ById,
    /// These devices (bus, address), and no other.
    Addresses(Vec<(u8, u8)>),
}

impl FreeRdpEngine {
    /// `config_dir` is a Transom-private directory handed to FreeRDP as
    /// `FreeRDP_ConfigPath` (licence cache etc.). It must not be FreeRDP's default so
    /// that `xfreerdp`'s `known_hosts2` never bypasses Transom's trust store (ADR 0001).
    pub fn new(config_dir: impl Into<PathBuf>) -> Self {
        Self {
            config_dir: config_dir.into(),
            usb: UsbSharing::default(),
        }
    }

    /// Share these USB devices (bus number, device address) when a session names any,
    /// by address: the engine helper's (ADR 0009), whose sandbox opens only the nodes
    /// of the devices it found attached. By vendor and product ID instead, a matching
    /// device plugged in during the session would be one FreeRDP can't open, and
    /// FreeRDP 3 crashes then (`udev_free` on `udev_init`'s failure path); by address,
    /// it ignores devices plugged in later, and one unplugged and plugged in again
    /// (which gets a new address) stays local until the next connection.
    pub fn with_usb_addresses(mut self, devices: impl IntoIterator<Item = (u8, u8)>) -> Self {
        self.usb = UsbSharing::Addresses(devices.into_iter().collect());
        self
    }

    /// The FreeRDP library version in use at runtime.
    pub fn freerdp_version() -> String {
        // SAFETY: returns a pointer to a static NUL-terminated string.
        unsafe { cstr_lossy(ffi::freerdp_get_version_string()) }
    }

    /// Whether the FreeRDP library in use at runtime is [`MIN_FREERDP`] or later. The
    /// build requires that too, but the library loaded at runtime can be older than
    /// the headers it was built against.
    pub fn freerdp_supported() -> bool {
        let (mut major, mut minor, mut revision) = (0, 0, 0);
        // SAFETY: FreeRDP writes three ints through the pointers, which are valid.
        unsafe { ffi::freerdp_get_version(&mut major, &mut minor, &mut revision) };
        version_supported((major, minor, revision))
    }
}

/// The oldest FreeRDP Transom connects with: older releases have known security
/// problems a server can exploit. Among them, in 3.15 to 3.32 `gdi_ResetGraphics`
/// resizes the desktop without the update lock, racing the engine's paint callbacks
/// reading the primary buffer (a use-after-free); 3.33.0 added the lock. build.rs
/// requires the same release.
pub const MIN_FREERDP: (i32, i32, i32) = (3, 33, 1);

fn version_supported(version: (i32, i32, i32)) -> bool {
    version >= MIN_FREERDP
}

impl RdpEngine for FreeRdpEngine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        if !Self::freerdp_supported() {
            let (major, minor, revision) = MIN_FREERDP;
            return Err(EngineError::Init(format!(
                "FreeRDP {} is too old: Transom needs {major}.{minor}.{revision} or later, \
                 as older releases have security problems a server can exploit",
                Self::freerdp_version()
            )));
        }
        // Host names come from files and links; FreeRDP reads some as Unix socket
        // paths or open file descriptors (`valid_host`).
        // Saved connections from before the rules were stricter end here too: say
        // what's allowed, so the user can correct the address.
        const RULE: &str = "use letters, digits and hyphens (an international name in \
                            its xn-- form), or an IP address written out in full";
        if !valid_host(&config.host) {
            return Err(EngineError::Config(format!("invalid host name: {RULE}")));
        }
        if config
            .gateway
            .as_ref()
            .is_some_and(|g| !valid_host(&g.host))
        {
            return Err(EngineError::Config(format!(
                "invalid RD Gateway host name: {RULE}"
            )));
        }
        std::fs::create_dir_all(&self.config_dir)
            .map_err(|e| EngineError::Init(format!("creating {:?}: {e}", self.config_dir)))?;
        let config_dir = self
            .config_dir
            .to_str()
            .ok_or_else(|| EngineError::Init("config dir is not UTF-8".into()))?
            .to_owned();
        // Machine-wide FreeRDP settings another account could have written (sysconfig).
        crate::sysconfig::check().map_err(EngineError::Init)?;

        // SAFETY: plain WinPR call; null attributes/name are allowed. Manual-reset,
        // initially unsignalled.
        let event = unsafe { ffi::CreateEventA(ptr::null_mut(), TRUE, FALSE, ptr::null()) };
        if event.is_null() {
            return Err(EngineError::Init("CreateEvent failed".into()));
        }
        let waker = Arc::new(FreeRdpWaker {
            event,
            ctx: Mutex::new(CtxPtr(ptr::null_mut())),
            aborted: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::channel();
        let thread_waker = waker.clone();
        let finished = Finished::new();
        let guard = finished.guard();
        let usb = self.usb.clone();
        thread::Builder::new()
            .name("transom-freerdp".into())
            .spawn(move || {
                let _finished = guard; // set last, even on panic
                run(config, sink, rx, thread_waker, config_dir, usb)
            })
            .map_err(|e| EngineError::Init(format!("spawning engine thread: {e}")))?;
        Ok(EngineHandle::new(tx, waker, finished))
    }
}

#[derive(Debug)]
struct CtxPtr(*mut ffi::rdpContext);

/// Wakes the engine thread's `WaitForMultipleObjects` and aborts blocking connects.
#[derive(Debug)]
struct FreeRdpWaker {
    event: ffi::HANDLE,
    /// The live context, or null before creation / after free. Guarded so `abort`
    /// never races with `freerdp_client_context_free`.
    ctx: Mutex<CtxPtr>,
    aborted: AtomicBool,
}

// SAFETY: `event` is a WinPR event handle; SetEvent/ResetEvent/CloseHandle are
// thread-safe. `ctx` is only dereferenced under its mutex, and only to call
// `freerdp_abort_connect_context`, which FreeRDP documents as callable from any thread.
unsafe impl Send for FreeRdpWaker {}
// SAFETY: see above; all shared mutation is through atomics or the mutex.
unsafe impl Sync for FreeRdpWaker {}

impl Waker for FreeRdpWaker {
    fn wake(&self) {
        // SAFETY: `event` stays valid until `Drop`, which needs the last Arc.
        unsafe { ffi::SetEvent(self.event) };
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
        let guard = self.ctx.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.0.is_null() {
            // SAFETY: the context is alive while it's stored here (cleared under the
            // same lock before it's freed).
            unsafe { ffi::freerdp_abort_connect_context(guard.0) };
        }
        self.wake();
    }
}

impl Drop for FreeRdpWaker {
    fn drop(&mut self) {
        // SAFETY: last reference; nobody can signal the handle any more.
        unsafe { ffi::CloseHandle(self.event) };
    }
}

/// State shared between the engine thread and FreeRDP callbacks.
pub(crate) struct State {
    sink: Mutex<EventSink>,
    frame: Mutex<Option<SharedFrame>>,
    disp: AtomicPtr<ffi::DispClientContext>,
    disp_ready: AtomicBool,
    waker: Arc<FreeRdpWaker>,
    pub(crate) config: SessionConfig,
    /// Zero-copy H.264 state (ADR 0006).
    pub(crate) video: crate::gfxvideo::Video,
    /// Why the session was ended over a server request it refused (see `refuse`):
    /// the disconnect reason, as a protocol error.
    refused: Mutex<Option<String>>,
    /// Kerberos: whether the ticket cache was already tried for the server / gateway.
    kerberos_tried: [AtomicBool; 2],
    cert_rejected: AtomicBool,
    auth_cancelled: AtomicBool,
    /// The user declined the RD Gateway's consent message.
    gateway_declined: AtomicBool,
    /// The RD Gateway's notices on screen: each one's reply channel, which the dialog
    /// answers or drops when it closes (see [`notice_slot`]).
    gateway_notices: Mutex<Vec<mpsc::Receiver<bool>>>,
    /// The credentials for the remote computer this session already has (the saved
    /// or supplied password, or what the user entered for a gateway that shares
    /// them). Handed to FreeRDP only when it asks for them, which tells us how they
    /// will be used: see `authenticate_ex`.
    credentials: Mutex<Option<Credentials>>,
    /// What the user entered for an RD Gateway that doesn't share the session's
    /// credentials, for when FreeRDP asks for them again ([`known_gateway_credentials`]).
    gateway_credentials: Mutex<Option<Credentials>>,
    pub(crate) clip: crate::cliprdr::ClipState,
    /// Set when the first Display Control channel connects; another one later
    /// means FreeRDP followed a redirection.
    disp_seen: AtomicBool,
    /// The last [`ConnectStage`] reported (as `u8`; `u8::MAX`: none yet).
    stage: AtomicU8,
    /// Server redirections FreeRDP has followed (`redirect`). Each connection the
    /// UI starts has its own `State`, so the count starts again there, and not on
    /// FreeRDP's own hops.
    redirections: AtomicU32,
    /// The static channels this connection attempt asks the server for (see
    /// `load_channels`), to tell them from dynamic ones in the channel events.
    static_channels: Mutex<Vec<String>>,
    /// Which USB devices the session's selectors share.
    usb: UsbSharing,
}

impl State {
    pub(crate) fn emit(&self, ev: EngineEvent) {
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        sink(ev);
    }

    fn aborted(&self) -> bool {
        self.waker.aborted.load(Ordering::SeqCst)
    }

    /// Wait for a prompt reply, giving up if the session is aborted.
    fn wait_reply<T>(&self, rx: &mpsc::Receiver<T>) -> Option<T> {
        loop {
            match rx.recv_timeout(PROMPT_POLL) {
                Ok(v) => return Some(v),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) if self.aborted() => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Our FreeRDP context: the client context followed by a pointer to [`State`].
/// FreeRDP allocates `ContextSize` bytes, zeroed.
#[repr(C)]
struct TransomContext {
    common: ffi::rdpClientContext,
    state: *const State,
}

/// Pointer object with our decoded image appended.
#[repr(C)]
struct TransomPointer {
    base: ffi::rdpPointer,
    image: *mut PointerImage,
}

/// # Safety
/// `ctx` must be a context created from our entry points, or null.
pub(crate) unsafe fn state<'a>(ctx: *mut ffi::rdpContext) -> Option<&'a State> {
    if ctx.is_null() {
        return None;
    }
    // SAFETY: per the contract, `ctx` points at a `TransomContext`; `state` is either
    // null or points at the `State` kept alive by `run` for the context's lifetime.
    unsafe { (*(ctx as *mut TransomContext)).state.as_ref() }
}

/// # Safety
/// `p` must be null or a valid NUL-terminated string.
unsafe fn cstr_lossy(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        // SAFETY: per the contract.
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

/// # Safety
/// `p` must be null or a valid NUL-terminated string.
unsafe fn cstr_opt(p: *const c_char) -> Option<String> {
    // SAFETY: per the contract.
    let s = unsafe { cstr_lossy(p) };
    (!s.is_empty()).then_some(s)
}

/// Replace a malloc'd C string owned by FreeRDP. The old value and the temporary
/// copy are zeroed first: these slots hold user names and passwords.
///
/// # Safety
/// `slot` must point at a pointer that is null or was allocated with `malloc` and
/// points at a NUL-terminated string.
unsafe fn replace_cstring(slot: *mut *mut c_char, value: &str) -> bool {
    let Ok(c) = CString::new(value) else {
        return false;
    };
    // SAFETY: per the contract; FreeRDP frees these with `free`. The old string is
    // NUL-terminated, so `strlen` stays inside its allocation.
    let ok = unsafe {
        let old = *slot;
        if !old.is_null() {
            let len = libc::strlen(old);
            for i in 0..len {
                ptr::write_volatile(old.add(i), 0);
            }
        }
        libc::free(old.cast());
        *slot = libc::strdup(c.as_ptr());
        !(*slot).is_null()
    };
    wipe(c);
    ok
}

/// Zero a CString's bytes before dropping it (for secrets).
fn wipe(c: CString) {
    let mut bytes = c.into_bytes_with_nul();
    for b in bytes.iter_mut() {
        // SAFETY: writing to an owned, valid u8 location; volatile so the wipe isn't
        // optimised away.
        unsafe { ptr::write_volatile(b, 0) };
    }
}

fn run(
    config: SessionConfig,
    sink: EventSink,
    rx: mpsc::Receiver<EngineCommand>,
    waker: Arc<FreeRdpWaker>,
    config_dir: String,
    usb: UsbSharing,
) {
    let credentials = config.password.clone().map(|password| Credentials {
        username: config.username.clone().unwrap_or_default(),
        domain: config.domain.clone(),
        password,
    });
    let state = Arc::new(State {
        sink: Mutex::new(sink),
        frame: Mutex::new(None),
        disp: AtomicPtr::new(ptr::null_mut()),
        disp_ready: AtomicBool::new(false),
        waker: waker.clone(),
        config,
        video: Default::default(),
        refused: Mutex::new(None),
        kerberos_tried: [AtomicBool::new(false), AtomicBool::new(false)],
        cert_rejected: AtomicBool::new(false),
        auth_cancelled: AtomicBool::new(false),
        gateway_declined: AtomicBool::new(false),
        gateway_notices: Mutex::new(Vec::new()),
        credentials: Mutex::new(credentials),
        gateway_credentials: Mutex::new(None),
        clip: Default::default(),
        disp_seen: AtomicBool::new(false),
        stage: AtomicU8::new(u8::MAX),
        redirections: AtomicU32::new(0),
        static_channels: Mutex::new(Vec::new()),
        usb,
    });
    // SAFETY: `session` upholds FreeRDP's lifecycle; `state` outlives the context.
    let reason = unsafe { session(&state, &rx, &waker, &config_dir) };
    tracing::info!(%reason, "session ended");
    state.emit(EngineEvent::Disconnected(reason));
}

/// # Safety
/// Must run on the engine thread; `state` must outlive the call.
unsafe fn session(
    state: &Arc<State>,
    rx: &mpsc::Receiver<EngineCommand>,
    waker: &FreeRdpWaker,
    config_dir: &str,
) -> DisconnectReason {
    if state.aborted() {
        return DisconnectReason::Local;
    }
    let entry = ffi::RDP_CLIENT_ENTRY_POINTS {
        Size: std::mem::size_of::<ffi::RDP_CLIENT_ENTRY_POINTS>() as u32,
        Version: 1, // RDP_CLIENT_INTERFACE_VERSION
        ContextSize: std::mem::size_of::<TransomContext>() as u32,
        ClientNew: Some(client_new),
        ..Default::default()
    };
    // SAFETY: `entry` is fully initialised and outlives the call.
    let ctx = unsafe { ffi::freerdp_client_context_new(&entry) };
    if ctx.is_null() {
        return DisconnectReason::Protocol("could not create FreeRDP context".into());
    }
    // SAFETY: `ctx` was allocated with ContextSize = size_of::<TransomContext>().
    unsafe { (*(ctx as *mut TransomContext)).state = Arc::as_ptr(state) };
    waker.ctx.lock().unwrap_or_else(|e| e.into_inner()).0 = ctx;

    // SAFETY: ctx is valid; settings belong to it.
    let reason = match unsafe { apply_settings(ctx, &state.config, &state.usb, config_dir) } {
        Err(e) => DisconnectReason::Protocol(e),
        // SAFETY: ctx is valid and configured.
        Ok(()) => unsafe { connect_and_loop(ctx, state, rx, waker) },
    };

    waker.ctx.lock().unwrap_or_else(|e| e.into_inner()).0 = ptr::null_mut();
    // SAFETY: ctx is valid and no other thread can reach it any more.
    unsafe { ffi::freerdp_client_context_free(ctx) };
    reason
}

/// # Safety
/// `ctx` must be a valid, configured context owned by this thread.
unsafe fn connect_and_loop(
    ctx: *mut ffi::rdpContext,
    state: &State,
    rx: &mpsc::Receiver<EngineCommand>,
    waker: &FreeRdpWaker,
) -> DisconnectReason {
    // SAFETY: valid context, per the contract.
    unsafe {
        if ffi::freerdp_client_start(ctx) != 0 {
            return DisconnectReason::Protocol("freerdp_client_start failed".into());
        }
        let instance = (*ctx).instance;
        tracing::info!(address = %state.config.address(), "connecting");
        let mut connected = ffi::freerdp_connect(instance) != 0;
        if !connected && rcg_refused(ctx, state) {
            // Servers without Remote Credential Guard (gnome-remote-desktop, Windows
            // hosts whose policy doesn't allow it) drop the connection at negotiation
            // when it is requested. Connect again without it: NLA still uses the
            // ticket, and Windows asks for the password on its logon screen.
            tracing::warn!("server refused Remote Credential Guard; connecting without it");
            // Never silently: without RCG the password is typed on the remote's own
            // logon screen, which is what RCG avoids (an attacker on the path can
            // force this by dropping the first connection).
            state.emit(EngineEvent::Notice(
                "The server didn't accept Remote Credential Guard, so this session runs \
                 without it: Windows may ask for your password on its own sign-in screen."
                    .into(),
            ));
            ffi::freerdp_client_stop(ctx);
            let settings = (*ctx).settings;
            ffi::freerdp_settings_set_bool(settings, ffi::FreeRDP_RemoteCredentialGuard, FALSE);
            state
                .kerberos_tried
                .iter()
                .for_each(|t| t.store(false, Ordering::SeqCst));
            if ffi::freerdp_client_start(ctx) != 0 {
                return DisconnectReason::Protocol("freerdp_client_start failed".into());
            }
            connected = ffi::freerdp_connect(instance) != 0;
        }
        let reason = if !connected {
            classify_error(ctx, state)
        } else {
            let r = event_loop(ctx, state, rx, waker);
            ffi::freerdp_disconnect(instance);
            r
        };
        ffi::freerdp_client_stop(ctx);
        reason
    }
}

/// # Safety
/// `ctx` must be a valid, connected context owned by this thread.
unsafe fn event_loop(
    ctx: *mut ffi::rdpContext,
    state: &State,
    rx: &mpsc::Receiver<EngineCommand>,
    waker: &FreeRdpWaker,
) -> DisconnectReason {
    let mut handles: [ffi::HANDLE; 64] = [ptr::null_mut(); 64];
    let mut pending_layout: Option<Vec<RemoteMonitor>> = None;
    let mut last_layout: Option<Instant> = None;
    // The Display Control instance we last announced; a new one (e.g. after a
    // server redirection) must be announced again so the UI re-sends its layout.
    let mut announced: *mut ffi::DispClientContext = ptr::null_mut();

    loop {
        handles[0] = waker.event;
        // SAFETY: room for 63 handles after slot 0.
        let n = unsafe { ffi::freerdp_get_event_handles(ctx, handles.as_mut_ptr().add(1), 63) };
        if n == 0 {
            return DisconnectReason::Protocol("freerdp_get_event_handles failed".into());
        }
        // SAFETY: `n + 1` handles are initialised.
        let r = unsafe { ffi::WaitForMultipleObjects(n + 1, handles.as_ptr(), FALSE, 100) };
        if r == WAIT_FAILED {
            return DisconnectReason::Protocol("WaitForMultipleObjects failed".into());
        }
        // Reset before draining so a wake during the drain isn't lost.
        // SAFETY: valid event handle.
        unsafe { ffi::ResetEvent(waker.event) };

        loop {
            match rx.try_recv() {
                Ok(EngineCommand::Disconnect) | Err(mpsc::TryRecvError::Disconnected) => {
                    return DisconnectReason::Local;
                }
                Ok(EngineCommand::Layout(req)) => {
                    pending_layout = Some(vec![RemoteMonitor {
                        x: 0,
                        y: 0,
                        size: req.size,
                        scale: req.scale,
                        primary: true,
                    }])
                }
                Ok(EngineCommand::LayoutMonitors(m)) if !m.is_empty() => pending_layout = Some(m),
                Ok(EngineCommand::LayoutMonitors(_)) => {}
                // SAFETY: input belongs to the live context.
                Ok(EngineCommand::Input(ev)) => unsafe { send_input((*ctx).input, ev) },
                Ok(EngineCommand::VideoUnsupported) => state.video.request_disable(),
                // SAFETY: as for Input.
                Ok(EngineCommand::CtrlAltDel) => unsafe { send_ctrl_alt_del((*ctx).input) },
                Ok(EngineCommand::ClipboardLocalFormats(f)) => {
                    if state.config.clipboard.to_remote() {
                        crate::cliprdr::set_local_formats(state, f);
                    }
                }
                Ok(EngineCommand::ClipboardRequest(f)) => crate::cliprdr::request(state, f),
                Ok(EngineCommand::ClipboardReply { format, data }) => {
                    crate::cliprdr::reply(state, format, data)
                }
                Ok(EngineCommand::ClipboardFileRequest {
                    stream_id,
                    index,
                    range,
                }) => crate::cliprdr::file_request(state, stream_id, index, range),
                Ok(EngineCommand::ClipboardFileReply { read, data }) => {
                    crate::cliprdr::file_reply(state, read, data)
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if state.aborted() {
            return DisconnectReason::Local;
        }

        let disp = state.disp.load(Ordering::SeqCst);
        if state.disp_ready.load(Ordering::SeqCst) && !disp.is_null() {
            if announced != disp {
                announced = disp;
                state.emit(EngineEvent::ResizeAvailable);
            }
            let due = last_layout.is_none_or(|t| t.elapsed() >= LAYOUT_MIN_INTERVAL);
            if let (Some(layout), true) = (pending_layout.as_ref(), due) {
                // SAFETY: `disp` is the live channel interface (cleared on disconnect).
                unsafe { send_layout(disp, layout) };
                pending_layout = None;
                last_layout = Some(Instant::now());
            }
        }

        // SAFETY: valid context.
        unsafe {
            if ffi::freerdp_check_event_handles(ctx) == 0 {
                return classify_error(ctx, state);
            }
            if ffi::freerdp_shall_disconnect_context(ctx) != 0 {
                return classify_error(ctx, state);
            }
            // The RD Gateway can make FreeRDP sign in to it again mid-session (RPC
            // over HTTP replaces its OUT channel now and then), asking
            // `authenticate_ex` and keeping the answer. Done with it again by now.
            if state.config.gateway.is_some() && !forget_logged(ctx, &[Password::Gateway]) {
                return DisconnectReason::Protocol(
                    "couldn't clear the RD Gateway password from FreeRDP's settings".into(),
                );
            }
        }
    }
}

/// # Safety
/// `ctx` must be valid.
/// Whether a failed connect was the server refusing Remote Credential Guard: it was
/// requested, and the connection failed at transport/negotiation level after reaching
/// the server (not DNS, not unreachable, not a certificate or credential decision).
///
/// # Safety
/// `ctx` must be a valid context.
unsafe fn rcg_refused(ctx: *mut ffi::rdpContext, state: &State) -> bool {
    // SAFETY: valid context and settings, per the contract; static strings.
    let (rcg, name) = unsafe {
        (
            ffi::freerdp_settings_get_bool((*ctx).settings, ffi::FreeRDP_RemoteCredentialGuard)
                != 0,
            cstr_lossy(ffi::freerdp_get_last_error_name(
                ffi::freerdp_get_last_error(ctx),
            )),
        )
    };
    rcg && !state.aborted()
        && !state.cert_rejected.load(Ordering::SeqCst)
        && !state.auth_cancelled.load(Ordering::SeqCst)
        && !state.gateway_declined.load(Ordering::SeqCst)
        && ["TRANSPORT", "NEGO", "SECURITY"]
            .iter()
            .any(|k| name.contains(k))
        // Exact names: SECURITY_NEGO_CONNECT_FAILED (a refusal) contains CONNECT_FAILED.
        && ![
            "ERRCONNECT_DNS_ERROR",
            "ERRCONNECT_DNS_NAME_NOT_FOUND",
            "ERRCONNECT_CONNECT_FAILED",
        ]
        .contains(&name.as_str())
}

/// Why the connection attempt failed, for the UI.
///
/// # Safety
/// `ctx` must be a valid context, owned by this thread, whose connection attempt
/// has just failed.
unsafe fn classify_error(ctx: *mut ffi::rdpContext, state: &State) -> DisconnectReason {
    if state.aborted() {
        return DisconnectReason::Local;
    }
    if state.cert_rejected.load(Ordering::SeqCst) {
        return DisconnectReason::CertificateRejected;
    }
    if state.auth_cancelled.load(Ordering::SeqCst) || state.gateway_declined.load(Ordering::SeqCst)
    {
        return DisconnectReason::Local;
    }
    if let Some(why) = state
        .refused
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return DisconnectReason::Protocol(why);
    }
    // SAFETY: valid context; the returned strings are static.
    let (code, name, text) = unsafe {
        let code = ffi::freerdp_get_last_error(ctx);
        (
            code,
            cstr_lossy(ffi::freerdp_get_last_error_name(code)),
            cstr_lossy(ffi::freerdp_get_last_error_string(code)),
        )
    };
    tracing::debug!(code, %name, "last error");
    if code == 0 {
        return DisconnectReason::Remote("connection closed".into());
    }
    let msg = if text.is_empty() { name.clone() } else { text };
    if state.config.security == SecurityMode::Nla && name.contains("SECURITY_NEGO_CONNECT_FAILED") {
        return DisconnectReason::Protocol(
            "the remote computer may not support Network Level Authentication (NLA), which \
             this connection requires. Connections from files and links always require it; \
             to connect anyway, add the computer as a connection and choose TLS security"
                .into(),
        );
    }
    if [
        "AUTHENTICATION_FAILED",
        "LOGON_FAILURE",
        "WRONG_PASSWORD",
        "ACCESS_DENIED",
    ]
    .iter()
    .any(|k| name.contains(k))
    {
        DisconnectReason::AuthenticationFailed
    } else if name.contains("ERRINFO") || name.contains("LOGOFF") || name.contains("DISCONNECTED") {
        DisconnectReason::Remote(msg)
    } else if [
        "DNS",
        "CONNECT_FAILED",
        "TRANSPORT",
        "TLS_CONNECT",
        "CONNECT_CANCELLED",
    ]
    .iter()
    .any(|k| name.contains(k))
    {
        DisconnectReason::Network(msg)
    } else {
        DisconnectReason::Protocol(msg)
    }
}

/// # Safety
/// `ctx` must be valid and not yet connected.
unsafe fn apply_settings(
    ctx: *mut ffi::rdpContext,
    cfg: &SessionConfig,
    usb: &UsbSharing,
    config_dir: &str,
) -> Result<(), String> {
    // SAFETY: valid context, per the contract.
    let s = unsafe { (*ctx).settings };
    let set_str = |key: ffi::FreeRDP_Settings_Keys_String, v: &str| -> Result<(), String> {
        let c = CString::new(v).map_err(|_| "setting contains NUL".to_string())?;
        // SAFETY: `s` is valid; FreeRDP copies the string.
        let ok = unsafe { ffi::freerdp_settings_set_string(s, key, c.as_ptr()) } != 0;
        wipe(c);
        ok.then_some(())
            .ok_or_else(|| format!("setting string key {key} failed"))
    };
    let set_u32 = |key: ffi::FreeRDP_Settings_Keys_UInt32, v: u32| -> Result<(), String> {
        // SAFETY: `s` is valid.
        let ok = unsafe { ffi::freerdp_settings_set_uint32(s, key, v) } != 0;
        ok.then_some(())
            .ok_or_else(|| format!("setting u32 key {key} failed"))
    };
    let set_bool = |key: ffi::FreeRDP_Settings_Keys_Bool, v: bool| -> Result<(), String> {
        // SAFETY: `s` is valid.
        let ok = unsafe { ffi::freerdp_settings_set_bool(s, key, v as ffi::BOOL) } != 0;
        ok.then_some(())
            .ok_or_else(|| format!("setting bool key {key} failed"))
    };

    set_str(
        ffi::FreeRDP_ServerHostname,
        cfg.host.trim_matches(['[', ']']),
    )?;
    set_u32(ffi::FreeRDP_ServerPort, cfg.port as u32)?;
    if let Some(u) = &cfg.username {
        set_str(ffi::FreeRDP_Username, u)?;
    }
    if let Some(d) = &cfg.domain {
        set_str(ffi::FreeRDP_Domain, d)?;
    }
    // The password isn't put in the settings: FreeRDP would then send it however
    // the server chooses, including straight to it after TLS (a server, or whoever
    // answers for it, can decline NLA). Without it, FreeRDP asks `authenticate_ex`
    // and says why. FreeRDP keeps what `authenticate_ex` gives it, so it's taken
    // out again before every connection attempt (`on_state_change`).
    set_str(ffi::FreeRDP_ConfigPath, config_dir)?;

    if cfg.monitors.len() > 1 {
        let (origin, size) = monitors::bounds(&cfg.monitors);
        let primary = cfg
            .monitors
            .iter()
            .find(|m| m.primary)
            .unwrap_or(&cfg.monitors[0]);
        set_u32(ffi::FreeRDP_DesktopWidth, size.width)?;
        set_u32(ffi::FreeRDP_DesktopHeight, size.height)?;
        set_u32(ffi::FreeRDP_DesktopScaleFactor, primary.scale.desktop)?;
        set_u32(ffi::FreeRDP_DeviceScaleFactor, primary.scale.device)?;
        set_bool(ffi::FreeRDP_UseMultimon, true)?;
        let n = cfg.monitors.len();
        // SAFETY: `s` is valid; we size the array, then fill the entries FreeRDP owns.
        unsafe {
            if ffi::freerdp_settings_set_pointer_len(
                s,
                ffi::FreeRDP_MonitorDefArray,
                ptr::null(),
                n,
            ) == 0
            {
                return Err("allocating monitor array failed".into());
            }
            for (i, m) in cfg.monitors.iter().enumerate() {
                let def = ffi::freerdp_settings_get_pointer_array_writable(
                    s,
                    ffi::FreeRDP_MonitorDefArray,
                    i,
                ) as *mut ffi::rdpMonitor;
                if def.is_null() {
                    return Err("monitor array entry missing".into());
                }
                *def = ffi::rdpMonitor {
                    x: m.x,
                    y: m.y,
                    width: m.size.width as i32,
                    height: m.size.height as i32,
                    is_primary: m.primary as u32,
                    orig_screen: i as u32,
                    attributes: ffi::MONITOR_ATTRIBUTES {
                        physicalWidth: physical_mm(m.size.width, m.scale.desktop),
                        physicalHeight: physical_mm(m.size.height, m.scale.desktop),
                        orientation: 0,
                        desktopScaleFactor: m.scale.desktop,
                        deviceScaleFactor: m.scale.device,
                    },
                };
            }
        }
        set_u32(ffi::FreeRDP_MonitorCount, n as u32)?;
        tracing::debug!(?origin, ?size, n, "multi-monitor layout at connect");
    } else {
        set_u32(ffi::FreeRDP_DesktopWidth, cfg.initial.size.width)?;
        set_u32(ffi::FreeRDP_DesktopHeight, cfg.initial.size.height)?;
        set_u32(ffi::FreeRDP_DesktopScaleFactor, cfg.initial.scale.desktop)?;
        set_u32(ffi::FreeRDP_DeviceScaleFactor, cfg.initial.scale.device)?;
    }
    // Ticket-only login to Windows: NLA authenticates with Kerberos, but Windows also
    // needs a credential to log the user on interactively. Without a password that is
    // Remote Credential Guard: the client delegates its ticket, and Windows sends later
    // Kerberos operations back over MS-RDPEAR (FreeRDP loads that channel when this is
    // set). FreeRDP builds without the channel (e.g. Fedora's) would get a session
    // stuck at "The remote procedure call failed": there, connect without it and
    // Windows shows its own logon screen instead.
    if cfg.kerberos && cfg.password.is_none() {
        if rdpear_available() {
            set_bool(ffi::FreeRDP_RemoteCredentialGuard, true)?;
        } else {
            tracing::warn!(
                "FreeRDP lacks the MS-RDPEAR channel: no Remote Credential Guard, so \
                 Windows will ask for the password on its logon screen"
            );
        }
    }
    if let Some(gw) = &cfg.gateway {
        // RD Gateway: HTTP transport (with WebSocket upgrade when offered), falling
        // back to RPC over HTTP; the gateway decides.
        set_bool(ffi::FreeRDP_GatewayEnabled, true)?;
        set_str(ffi::FreeRDP_GatewayHostname, &gw.host)?;
        set_u32(ffi::FreeRDP_GatewayPort, gw.port as u32)?;
        set_bool(ffi::FreeRDP_GatewayHttpTransport, true)?;
        set_bool(ffi::FreeRDP_GatewayRpcTransport, true)?;
        set_bool(ffi::FreeRDP_GatewayHttpUseWebsockets, true)?;
        // Never FreeRDP's GatewayUseSameCredentials: it copies the gateway's password
        // into the server's, which FreeRDP then sends without asking even when the
        // server declines NLA. Sharing is done here and in `authenticate_ex`.
        set_bool(ffi::FreeRDP_GatewayUseSameCredentials, false)?;
        // FreeRDP asks (AuthenticateEx, GW_AUTH_*) for whatever is missing here, so
        // fill the gateway credentials in: the session's when shared. The gateway
        // authenticates with NTLM or Kerberos (SPNEGO), never a plain password.
        let (u, d, p) = if gw.same_credentials {
            (&cfg.username, &cfg.domain, &cfg.password)
        } else {
            (&gw.username, &gw.domain, &gw.password)
        };
        if let Some(u) = u {
            set_str(ffi::FreeRDP_GatewayUsername, u)?;
        }
        if let Some(d) = d {
            set_str(ffi::FreeRDP_GatewayDomain, d)?;
        }
        if let Some(p) = p {
            set_str(ffi::FreeRDP_GatewayPassword, p.expose_secret())?;
        }
    }
    set_u32(ffi::FreeRDP_ColorDepth, 32)?;

    set_bool(ffi::FreeRDP_SoftwareGdi, true)?;
    set_bool(ffi::FreeRDP_SupportGraphicsPipeline, true)?;
    // GFX codecs: AVC444 → AVC420 → RemoteFX/progressive → planar (PLAN §4). Only
    // advertise H.264 when a decoder really works (e.g. not a stub OpenH264).
    let h264 = h264_available();
    // Hardware decoding (ADR 0006) takes the AVC420 commands; AVC444 (two streams to
    // recombine) stays with FreeRDP's software decoder. Advertise both: with AVC420
    // alone FreeRDP offers only GFX 8.1, and Windows then picks RemoteFX for the
    // desktop. Which one the server sends is the server's choice: by default Windows
    // uses AVC420 for regions it classifies as video (the ones zero-copy is for), and
    // AVC444 for the whole desktop under the "Prioritize H.264/AVC 444" policy or in
    // thin-client mode (so we don't ask for thin-client mode).
    let hw = cfg.video_decode != transom_view_core::video::VideoDecode::Software
        && crate::gfxvideo::hw_available();
    set_bool(ffi::FreeRDP_GfxH264, h264 || hw)?;
    set_bool(ffi::FreeRDP_GfxAVC444, h264)?;
    set_bool(ffi::FreeRDP_GfxAVC444v2, h264)?;
    set_bool(ffi::FreeRDP_GfxProgressive, true)?;
    set_bool(ffi::FreeRDP_GfxProgressiveV2, true)?;
    set_bool(ffi::FreeRDP_RemoteFxCodec, true)?;
    set_bool(ffi::FreeRDP_SupportDisplayControl, true)?;
    set_bool(ffi::FreeRDP_DynamicResolutionUpdate, true)?;
    // Audio: rdpsnd (playback) and audin (microphone); FreeRDP picks the platform
    // backend (PulseAudio/PipeWire on Linux, CoreAudio on macOS, WinMM on Windows).
    use transom_view_core::config::AudioMode;
    set_bool(ffi::FreeRDP_AudioPlayback, cfg.audio == AudioMode::Local)?;
    set_bool(
        ffi::FreeRDP_RemoteConsoleAudio,
        cfg.audio == AudioMode::Remote,
    )?;
    set_bool(ffi::FreeRDP_AudioCapture, cfg.microphone)?;
    set_bool(
        ffi::FreeRDP_RedirectClipboard,
        cfg.clipboard != transom_view_core::config::ClipboardMode::Off,
    )?;
    // SAFETY: `s` is valid and not yet connected.
    unsafe { add_devices(s, &cfg.redirections, usb)? };
    // Features FreeRDP turns on by default that Transom doesn't use (#27; what each kind
    // of profile loads and opens is in scripts/channels-check.sh):
    // - Heartbeat PDUs. FreeRDP's client reads them and does nothing with them (only its
    //   proxy sets a `ServerHeartbeat` handler), and its TCP keep-alives, on by default,
    //   already keep an idle connection open. So the client doesn't ask for them.
    set_bool(ffi::FreeRDP_SupportHeartbeatPdu, false)?;
    // - The UDP transport (MS-RDPEMT). A FreeRDP built with its experimental
    //   WITH_RDPEUDP takes every server's offer of a UDP tunnel; with this off it
    //   declines the offers, as a FreeRDP built without UDP does (/multitransport:tcp-only).
    //   Transom's packages build without it; a distribution's FreeRDP might not.
    //   Multitransport itself stays advertised: FreeRDP asks for server redirection
    //   version 6 only with it (gcc.c), and Transom follows redirections.
    set_bool(ffi::FreeRDP_SupportMultitransportUdp, false)?;
    // - Network auto-detection stays on, as FreeRDP's default: Windows uses it to
    //   measure bandwidth and round-trip time and to pick the connection type, and so
    //   how much it sends. Turning it off needs measurements against Windows first.
    //   While it's on, FreeRDP loads rdpdr even with no devices (freerdp_client_load_addins:
    //   "these RDP8 features require rdpdr to be registered"), and with rdpdr, rdpsnd:
    //   when sound isn't played here, with its "fake" backend, which drops any sound
    //   (the client also tells the server not to send any). Whether Windows still
    //   auto-detects, and the microphone still works, without them is for the same
    //   measurements.

    let (nla, tls, rdp) = match cfg.security {
        SecurityMode::Negotiate => (true, true, false),
        SecurityMode::Nla => (true, false, false),
        SecurityMode::Tls => (false, true, false),
        SecurityMode::Rdp => (true, true, true),
    };
    set_bool(ffi::FreeRDP_NlaSecurity, nla)?;
    set_bool(ffi::FreeRDP_TlsSecurity, tls)?;
    set_bool(ffi::FreeRDP_RdpSecurity, rdp)?;
    // NLA's extended form (HYBRID_EX, with the Early User Authorization Result PDU)
    // only where NLA is allowed. FreeRDP turns it on by default, and then asks for it
    // with NLA and TLS whatever the three above say (nego_attempt_ext), and takes it
    // when the server picks it: "TLS Only" signed in with NLA on any server that has
    // HYBRID_EX. (A pick that isn't enabled ends the attempt: nego_recv.)
    set_bool(ffi::FreeRDP_ExtSecurity, nla)?;
    // Sign-in methods Transom has no way to ask about: Microsoft Entra ID (RDSAAD),
    // Azure Virtual Desktop's ARM transport, and smartcard sign-in. FreeRDP's own
    // answers for them read from a terminal (client_cli_get_access_token,
    // client_cli_choose_smartcard), and FreeRDP's settings-defaults-client.json can turn
    // them on.
    set_bool(ffi::FreeRDP_AadSecurity, false)?;
    set_bool(ffi::FreeRDP_GatewayArmTransport, false)?;
    set_bool(ffi::FreeRDP_SmartcardLogon, false)?;

    match cfg.cert_policy {
        CertPolicy::Ignore => set_bool(ffi::FreeRDP_IgnoreCertificate, true)?,
        CertPolicy::Verify => {
            set_bool(ffi::FreeRDP_IgnoreCertificate, false)?;
            set_bool(ffi::FreeRDP_AutoAcceptCertificate, false)?;
            set_bool(ffi::FreeRDP_CertificateCallbackPreferPEM, true)?;
        }
    }

    // TLS 1.2 or later, and OpenSSL security level 2 (112-bit keys) or higher, for the
    // server and the RD Gateway alike. FreeRDP's defaults have changed between versions
    // (3.15 allowed TLS 1.0 and level 1) and could again, and an administrator's
    // settings-defaults-client.json can set either. Transom only raises them: a
    // stricter value from that file (TLS 1.3 only, say) stays.
    const TLS1_2_VERSION: u16 = 0x0303; // OpenSSL's TLS1_2_VERSION
    const TLS_SECLEVEL_112BIT: u32 = 2; // FREERDP_TLS_SECLEVEL_112BIT
    const TLS_SECLEVEL_MAX: u32 = 5; // OpenSSL's highest; tls.c casts the value to int
    // SAFETY: `s` is the non-null settings of `ctx`, used only by this thread before
    // the session starts. FreeRDP_TLSMinVersion is a UINT16 key, as the getter needs
    // (bindgen types every key as c_int, so the compiler can't check that).
    let min = unsafe { ffi::freerdp_settings_get_uint16(s, ffi::FreeRDP_TLSMinVersion) };
    let set_u16 = |key: ffi::FreeRDP_Settings_Keys_UInt16, v: u16| -> Result<(), String> {
        // SAFETY: as above; callers pass UINT16 keys only (a wrong one makes the
        // setter return FALSE).
        let ok = unsafe { ffi::freerdp_settings_set_uint16(s, key, v) } != 0;
        ok.then_some(())
            .ok_or_else(|| format!("setting u16 key {key} failed"))
    };
    // 0 means "the lowest the TLS library supports", so max() covers it.
    set_u16(ffi::FreeRDP_TLSMinVersion, min.max(TLS1_2_VERSION))?;
    // SAFETY: as above; FreeRDP_TlsSecLevel is a UINT32 key.
    let level = unsafe { ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_TlsSecLevel) };
    set_u32(
        ffi::FreeRDP_TlsSecLevel,
        level.clamp(TLS_SECLEVEL_112BIT, TLS_SECLEVEL_MAX),
    )?;

    #[cfg(target_os = "windows")]
    let os = ffi::OSMAJORTYPE_WINDOWS;
    #[cfg(target_os = "macos")]
    let os = ffi::OSMAJORTYPE_MACINTOSH;
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let os = ffi::OSMAJORTYPE_UNIX;
    set_u32(ffi::FreeRDP_OsMajorType, os)?;
    Ok(())
}

/// Whether FreeRDP can create an H.264 decoder here (checked once per process).
pub fn h264_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        // SAFETY: creating and immediately freeing a decoder context has no other
        // effects; a null return means no working H.264 backend.
        let ok = unsafe {
            let ctx = ffi::h264_context_new(FALSE);
            if ctx.is_null() {
                false
            } else {
                ffi::h264_context_free(ctx);
                true
            }
        };
        tracing::info!(h264 = ok, "H.264 decoder");
        ok
    })
}

// ---- FreeRDP callbacks -------------------------------------------------------------

unsafe extern "C" fn client_new(
    instance: *mut ffi::freerdp,
    _ctx: *mut ffi::rdpContext,
) -> ffi::BOOL {
    // SAFETY: FreeRDP passes a valid instance.
    unsafe {
        (*instance).PreConnect = Some(pre_connect);
        (*instance).LoadChannels = Some(load_channels);
        (*instance).PostConnect = Some(post_connect);
        (*instance).PostDisconnect = Some(post_disconnect);
        (*instance).AuthenticateEx = Some(authenticate_ex);
        (*instance).VerifyCertificateEx = Some(verify_certificate_ex);
        (*instance).VerifyChangedCertificateEx = Some(verify_changed_certificate_ex);
        // Not FreeRDP's default, which prints the message to stdout and reads the
        // answer from stdin.
        (*instance).PresentGatewayMessage = Some(present_gateway_message);
        (*instance).Redirect = Some(redirect);
        // FreeRDP's command-line answers (set_default_callbacks) for the rest, so that
        // nothing waits on a terminal. GetAccessToken stays FreeRDP's: it serves only
        // Entra ID sign-in and the ARM transport, both off (`apply_settings`), and
        // takes C variadic arguments.
        (*instance).ChooseSmartcard = Some(choose_smartcard);
        (*instance).LogonErrorInfo = Some(logon_error_info);
        (*instance).RetryDialog = Some(retry_dialog);
    }
    TRUE
}

/// FreeRDP's `ChooseSmartcard`, for smartcard sign-in with more than one certificate:
/// declined, as smartcard sign-in is off (`apply_settings`). FreeRDP's own lists them
/// on stdout and reads the choice from stdin.
unsafe extern "C" fn choose_smartcard(
    _instance: *mut ffi::freerdp,
    _cert_list: *mut *mut ffi::SmartcardCertInfo,
    count: ffi::DWORD,
    _choice: *mut ffi::DWORD,
    gateway: ffi::BOOL,
) -> ffi::BOOL {
    tracing::warn!(
        count,
        gateway = gateway != 0,
        "FreeRDP asked which smartcard to sign in with; Transom has no smartcard sign-in"
    );
    FALSE
}

/// FreeRDP's `LogonErrorInfo`: a notice from Windows' sign-in (MS-RDPBCGR's Logon Errors Info,
/// such as another session being in the way, or a failed sign-in on its own screen),
/// for the log, as FreeRDP's own does. The disconnect that may follow says what
/// happened.
unsafe extern "C" fn logon_error_info(
    _instance: *mut ffi::freerdp,
    data: ffi::UINT32,
    kind: ffi::UINT32,
) -> std::ffi::c_int {
    // SAFETY: both return static strings for any value.
    let (data_name, kind_name) = unsafe {
        (
            cstr_lossy(ffi::freerdp_get_logon_error_info_data(data)),
            cstr_lossy(ffi::freerdp_get_logon_error_info_type(kind)),
        )
    };
    tracing::info!(data = %data_name, kind = %kind_name, "logon notice from the server");
    1
}

/// FreeRDP's `RetryDialog`: whether to try again, and after how long, when Azure
/// Virtual Desktop's ARM transport waits for a machine to start, or in FreeRDP's own
/// reconnection loop (client_auto_reconnect). Transom turns the first off and doesn't
/// call the second, so the answer is no.
unsafe extern "C" fn retry_dialog(
    _instance: *mut ffi::freerdp,
    what: *const c_char,
    current: usize,
    _userarg: *mut c_void,
) -> ffi::SSIZE_T {
    // SAFETY: FreeRDP passes a NUL-terminated module name.
    let what = unsafe { cstr_lossy(what) };
    tracing::warn!(%what, current, "FreeRDP asked whether to retry; it doesn't");
    -1
}

/// Count one more server redirection in `count`: `Err` with why it's refused once
/// there have been more than [`MAX_REDIRECTIONS`].
fn count_redirection(count: &AtomicU32) -> Result<(), String> {
    let n = count.fetch_add(1, Ordering::SeqCst).saturating_add(1);
    if n > MAX_REDIRECTIONS {
        return Err(format!(
            "the server redirected the connection more than {MAX_REDIRECTIONS} times"
        ));
    }
    Ok(())
}

/// FreeRDP is following a Server Redirection PDU: it has applied the new target and
/// is about to connect to it (or, for a one-time RDSTLS token, back to the broker).
unsafe extern "C" fn redirect(instance: *mut ffi::freerdp) -> ffi::BOOL {
    // SAFETY: valid instance with a context and settings, per FreeRDP's contract.
    unsafe {
        let ctx = (*instance).context;
        let Some(state) = state(ctx) else {
            return FALSE;
        };
        if let Err(why) = count_redirection(&state.redirections) {
            refuse(ctx, state, why);
            return FALSE;
        }
        // The new connection reads FreeRDP's system configuration again.
        if let Err(why) = crate::sysconfig::check() {
            refuse(ctx, state, why);
            return FALSE;
        }
        let s = (*ctx).settings;
        // A redirection may carry the target's certificate, which FreeRDP would then
        // accept without asking. It comes from the server doing the redirecting, so
        // it says nothing about the target: let the trust store decide, as for any
        // other connection.
        if ffi::freerdp_settings_set_string(s, ffi::FreeRDP_RedirectionAcceptedCert, ptr::null())
            == 0
            || ffi::freerdp_settings_set_uint32(s, ffi::FreeRDP_RedirectionAcceptedCertLength, 0)
                == 0
        {
            return FALSE;
        }
        let target = cstr_lossy(ffi::freerdp_settings_get_string(
            s,
            ffi::FreeRDP_ServerHostname,
        ));
        // The server chose this name. FreeRDP validates it too; `valid_host` holds it
        // to the rules for a host from a file or link: no `/…` or `|N`, which FreeRDP
        // reads as local sockets, and no address disguised as another.
        if !valid_host(&target) {
            tracing::warn!("refusing a redirection to an invalid host name");
            return FALSE;
        }
        tracing::info!(%target, "server redirection");
        // The view drops its video layers on this (the channels are closed by now).
        state
            .video
            .emit_reset(state, EngineEvent::Redirecting { target });
        TRUE
    }
}

type EventHandler = unsafe extern "C" fn(*mut c_void, *const ffi::ChannelConnectedEventArgs);
type DisconnectedHandler =
    unsafe extern "C" fn(*mut c_void, *const ffi::ChannelDisconnectedEventArgs);
type StateHandler = unsafe extern "C" fn(*mut c_void, *const StateChangedArgs);

/// FreeRDP's `StateChangedEventArgs` (3.27 and later, so every version Transom runs
/// with), declared with the names the handler uses; checked against the headers'
/// layout below.
#[repr(C)]
struct StateChangedArgs {
    e: ffi::wEventArgs,
    old_state: ffi::CONNECTION_STATE,
    new_state: ffi::CONNECTION_STATE,
}

const _: () = {
    use std::mem::{offset_of, size_of};
    type Theirs = ffi::StateChangedEventArgs;
    assert!(size_of::<StateChangedArgs>() == size_of::<Theirs>());
    assert!(offset_of!(StateChangedArgs, old_state) == offset_of!(Theirs, oldState));
    assert!(offset_of!(StateChangedArgs, new_state) == offset_of!(Theirs, newState));
};

/// Server Redirection PDU flags (MS-RDPBCGR 2.2.13.1): the redirection names the
/// account to log in with.
const LB_USERNAME: u32 = 0x0000_0004;
const LB_DOMAIN: u32 = 0x0000_0008;

/// [`State::stage`] once connected: later state changes (a reactivation) aren't
/// progress to report.
const STAGE_CONNECTED: u8 = u8::MAX - 1;

unsafe extern "C" fn pre_connect(instance: *mut ffi::freerdp) -> ffi::BOOL {
    // SAFETY: valid instance with a context; PubSub copies the handler pointers.
    unsafe {
        let ctx = (*instance).context;
        // freerdp_connect resets FreeRDP's abort event when it starts, so a cancel
        // that arrived during setup would be lost: check ours here, after the reset
        // and before anything is sent.
        if state(ctx).is_some_and(|s| s.aborted()) {
            tracing::info!("cancelled before connecting");
            return FALSE;
        }
        // Each attempt reads FreeRDP's system configuration again (sysconfig; checked
        // again in `on_state_change`, which FreeRDP older than 3.27 doesn't call).
        if let Err(why) = crate::sysconfig::check() {
            if let Some(state) = state(ctx) {
                refuse(ctx, state, why);
            }
            return FALSE;
        }
        let ps = (*ctx).pubSub;
        let on: EventHandler = on_channel_connected;
        let off: DisconnectedHandler = on_channel_disconnected;
        if ffi::PubSub_Subscribe(ps, c"ChannelConnected".as_ptr(), on) < 0
            || ffi::PubSub_Subscribe(ps, c"ChannelDisconnected".as_ptr(), off) < 0
        {
            return FALSE;
        }
        // FreeRDP announces each step of the connection sequence (since 3.27, older
        // than any Transom runs with). Without it the UI only shows fewer stages, so
        // failing to subscribe doesn't stop the connection.
        let progress: StateHandler = on_state_change;
        if ffi::PubSub_Subscribe(ps, c"StateChanged".as_ptr(), progress) < 0 {
            tracing::debug!("no StateChanged event: fewer progress stages");
        }
        // DNS, TCP and TLS happen before FreeRDP's first state change.
        if let Some(state) = state(ctx) {
            state.stage.store(u8::MAX, Ordering::SeqCst);
            report_stage(state, ConnectStage::Contacting);
        }
    }
    TRUE
}

/// FreeRDP's own `LoadChannels`, which picks the channels from the settings
/// (`apply_settings`, and FreeRDP's rules: see the channel notes there), then a record
/// of what it picked: the static channels the client asks the server for, and the
/// channel add-ins with their arguments (the dynamic ones are the channels a server may
/// open). With the channel events (`on_channel_connected`) this is what
/// `scripts/channels-check.sh` reads. FreeRDP calls it for every connection attempt,
/// after `pre_connect`.
unsafe extern "C" fn load_channels(instance: *mut ffi::freerdp) -> ffi::BOOL {
    // SAFETY: FreeRDP passes a valid instance with our context and its settings, used
    // on this thread only while the channels load. The channels of the attempt before
    // are already freed (utils_reload_channels), so nothing uses the add-in entries
    // removed here; the names are static C strings.
    unsafe {
        let ctx = (*instance).context;
        let s = (*ctx).settings;
        // FreeRDP adds channels to the settings and never takes them out, and its rules
        // read what an attempt before left there. So a second attempt (without Remote
        // Credential Guard after a refusal, a redirection, a reconnection) kept rdpear
        // after RCG was turned off, and found the "fake" rdpsnd and so asked the server
        // for the sound that the fake backend then drops (scripts/channels-check.sh,
        // kerberos). Take out what FreeRDP adds by itself, so that every attempt loads
        // what the first one does.
        if let Some(state) = state(ctx) {
            use transom_view_core::config::AudioMode;
            if state.config.audio != AudioMode::Local {
                ffi::freerdp_static_channel_collection_del(s, c"rdpsnd".as_ptr());
                ffi::freerdp_dynamic_channel_collection_del(s, c"rdpsnd".as_ptr());
            }
        }
        if ffi::freerdp_settings_get_bool(s, ffi::FreeRDP_RemoteCredentialGuard) == 0 {
            ffi::freerdp_dynamic_channel_collection_del(s, c"rdpear".as_ptr());
        }
        if ffi::freerdp_client_load_channels(instance) == 0 {
            return FALSE;
        }
        let (requested, addins, devices) = loaded_channels(s);
        let on = |key| ffi::freerdp_settings_get_bool(s, key) != 0;
        let features: Vec<&str> = [
            (ffi::FreeRDP_AudioPlayback, "playback"),
            (ffi::FreeRDP_AudioCapture, "capture"),
            (ffi::FreeRDP_NetworkAutoDetect, "autodetect"),
            (ffi::FreeRDP_SupportHeartbeatPdu, "heartbeat"),
            (ffi::FreeRDP_SupportMultitransport, "multitransport"),
            (ffi::FreeRDP_SupportMultitransportUdp, "udp"),
        ]
        .into_iter()
        .filter_map(|(key, name)| on(key).then_some(name))
        .collect();
        tracing::info!(
            static_channels = %requested.join(" "),
            addins = %addins.join(" "),
            devices = %devices.join(" "),
            features = %features.join(" "),
            "channels loaded"
        );
        if let Some(state) = state(ctx) {
            *state
                .static_channels
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = requested;
        }
    }
    TRUE
}

/// The static channels the settings ask the server for (their names, as in the
/// client's network data); the static then the dynamic channel add-ins, each with its
/// arguments joined by `:` (`rdpsnd:sys:fake`); and the devices rdpdr announces, by
/// type.
///
/// # Safety
/// `s` must be valid settings that no other thread changes during the call.
unsafe fn loaded_channels(s: *const ffi::rdpSettings) -> (Vec<String>, Vec<String>, Vec<String>) {
    // SAFETY: per the contract. The getters check each offset against the array's
    // size and return null past it; a channel definition's name is a fixed array,
    // read only up to its first NUL; add-in arguments are `argc` C strings.
    unsafe {
        let count = |key| ffi::freerdp_settings_get_uint32(s, key) as usize;
        let mut requested = Vec::new();
        for i in 0..count(ffi::FreeRDP_ChannelCount) {
            let def = ffi::freerdp_settings_get_pointer_array(s, ffi::FreeRDP_ChannelDefArray, i)
                .cast::<ffi::CHANNEL_DEF>();
            let Some(def) = def.as_ref() else { break };
            let name: Vec<u8> = def
                .name
                .iter()
                .take_while(|&&c| c != 0)
                // `c_char` is `i8` on some targets and `u8` on others (aarch64).
                .map(|&c| c.to_ne_bytes()[0])
                .collect();
            requested.push(String::from_utf8_lossy(&name).into_owned());
        }
        let mut addins = Vec::new();
        for (array, n) in [
            (
                ffi::FreeRDP_StaticChannelArray,
                ffi::FreeRDP_StaticChannelCount,
            ),
            (
                ffi::FreeRDP_DynamicChannelArray,
                ffi::FreeRDP_DynamicChannelCount,
            ),
        ] {
            for i in 0..count(n) {
                let a =
                    ffi::freerdp_settings_get_pointer_array(s, array, i).cast::<ffi::ADDIN_ARGV>();
                let Some(a) = a.as_ref() else { continue };
                let args: Vec<String> = (0..usize::try_from(a.argc).unwrap_or(0))
                    .map(|j| cstr_lossy(*a.argv.add(j)))
                    .collect();
                let kind = if array == ffi::FreeRDP_StaticChannelArray {
                    "static"
                } else {
                    "dynamic"
                };
                addins.push(format!("{kind}:{}", args.join(":")));
            }
        }
        let mut devices = Vec::new();
        for i in 0..count(ffi::FreeRDP_DeviceCount) {
            let d = ffi::freerdp_settings_get_pointer_array(s, ffi::FreeRDP_DeviceArray, i)
                .cast::<ffi::RDPDR_DEVICE>();
            let Some(d) = d.as_ref() else { continue };
            // DeviceType (MS-RDPEFS, DEVICE_ANNOUNCE; FreeRDP's RDPDR_DTYP_*). Not the
            // name: a drive's is the share name the user chose.
            devices.push(match d.Type {
                0x01 => "serial".into(),
                0x02 => "parallel".into(),
                0x04 => "printer".into(),
                0x08 => "drive".into(),
                0x20 => "smartcard".into(),
                t => format!("type-{t:#x}"),
            });
        }
        (requested, addins, devices)
    }
}

/// Tell the UI about a new [`ConnectStage`] (once per stage, however many FreeRDP
/// states it spans), and log it: the timestamps show where a slow connection waits.
fn report_stage(state: &State, stage: ConnectStage) {
    let last = state.stage.load(Ordering::SeqCst);
    if last != STAGE_CONNECTED && state.stage.swap(stage as u8, Ordering::SeqCst) != stage as u8 {
        tracing::info!(stage = stage.nick(), "connecting");
        state.emit(EngineEvent::Progress(stage));
    }
}

/// A password FreeRDP keeps in its settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Password {
    /// The remote computer's: for NLA, or the Client Info PDU without it.
    Server,
    /// The RD Gateway's: for its HTTP or RPC sign-in (NTLM or Kerberos).
    Gateway,
}

impl Password {
    fn key(self) -> ffi::FreeRDP_Settings_Keys_String {
        match self {
            Self::Server => ffi::FreeRDP_Password,
            Self::Gateway => ffi::FreeRDP_GatewayPassword,
        }
    }
}

/// The passwords FreeRDP has no more use for once a connection attempt enters
/// `state`. It opens the RD Gateway tunnel during negotiation (NEGO), before anything
/// goes to the server, so past NEGO the tunnel is up. The server's goes once the
/// client has confirmed the server's capabilities (FINALIZATION_SYNC, the first of the
/// states FreeRDP counts as active, where `freerdp_connect` returns and `post_connect`
/// runs): NLA, the Client Info PDU and licensing are done by then, and the rest of
/// the connection sequence (finalization, ending at ACTIVE, which a server can hold
/// back) doesn't use it. Whatever needs a password later asks `authenticate_ex` for
/// it, which hands over the credentials the session has, or asks the user: a server
/// redirection or FreeRDP's own reconnection (each a new attempt, starting at NEGO,
/// with the gateway asked again), and the gateway's sign-in on a replacement RPC OUT
/// channel (see `event_loop`).
fn done_with(state: ffi::CONNECTION_STATE) -> &'static [Password] {
    match state {
        ffi::CONNECTION_STATE_INITIAL | ffi::CONNECTION_STATE_NEGO => &[],
        ffi::CONNECTION_STATE_FINALIZATION_SYNC..=ffi::CONNECTION_STATE_ACTIVE => {
            &[Password::Server, Password::Gateway]
        }
        _ => &[Password::Gateway],
    }
}

/// Clears the passwords `which` from FreeRDP's settings, and with `backup` from the
/// copy of the settings FreeRDP starts each server redirection from. It makes that
/// copy before connecting, so it has the gateway password `apply_settings` set, and
/// puts each password `authenticate_ex` gives it there too. The copy is cleared with
/// `freerdp_persist_credentials`, which copies the user names, domains and passwords
/// of both from the settings into it (after `authenticate_ex`, FreeRDP copies the
/// user name and domain there itself). Setting a string to null frees it with
/// `winpr_zfree`, which zeroes it first; so does replacing one in the copy.
///
/// An empty password stays: Kerberos single sign-on's "use the ticket cache" has
/// nothing to give away, and without it FreeRDP's own retry would ask for a password
/// the ticket covers. It stays out of the copy, as FreeRDP keeps it out, so a
/// redirection asks `authenticate_ex` as it did. A redirection's own password (the
/// broker's cookie for the target) is a separate setting and stays too.
///
/// `Ok`: the ones there were to clear. `Err`: FreeRDP couldn't.
///
/// # Safety
/// `ctx` is a live FreeRDP context, used on the thread that's connecting it.
unsafe fn forget(
    ctx: *mut ffi::rdpContext,
    which: &[Password],
    backup: bool,
) -> Result<Vec<Password>, ()> {
    // SAFETY: per the contract, `ctx` and its settings are valid, and a string setting
    // is null or NUL-terminated (the settings outlive both calls: nothing here
    // replaces them).
    unsafe {
        let s = (*ctx).settings;
        if s.is_null() {
            return Err(());
        }
        let held = |p: Password| {
            let v = ffi::freerdp_settings_get_string(s, p.key());
            !v.is_null() && *v != 0
        };
        let mut cleared = Vec::new();
        for &p in which {
            if held(p) {
                if ffi::freerdp_settings_set_string(s, p.key(), ptr::null()) == 0 {
                    return Err(());
                }
                cleared.push(p);
            }
        }
        if backup && !cleared.is_empty() {
            let v = ffi::freerdp_settings_get_string(s, ffi::FreeRDP_Password);
            let kerberos = !v.is_null() && *v == 0;
            let set =
                |v: *const c_char| ffi::freerdp_settings_set_string(s, ffi::FreeRDP_Password, v);
            if kerberos && set(ptr::null()) == 0 {
                return Err(());
            }
            let ok = ffi::freerdp_persist_credentials(ctx) != 0;
            if kerberos && set(c"".as_ptr()) == 0 {
                return Err(());
            }
            if !ok {
                return Err(());
            }
        }
        Ok(cleared)
    }
}

/// [`forget`] with the copy, logging what it cleared (never the password). `false`:
/// FreeRDP couldn't clear one.
///
/// # Safety
/// As for [`forget`].
unsafe fn forget_logged(ctx: *mut ffi::rdpContext, which: &[Password]) -> bool {
    // SAFETY: forwarded contract.
    match unsafe { forget(ctx, which, true) } {
        Ok(cleared) => {
            if !cleared.is_empty() {
                tracing::debug!(?cleared, "passwords cleared from FreeRDP's settings");
            }
            true
        }
        Err(()) => {
            tracing::error!(?which, "couldn't clear passwords from FreeRDP's settings");
            false
        }
    }
}

unsafe extern "C" fn on_state_change(ctx: *mut c_void, e: *const StateChangedArgs) {
    // SAFETY: FreeRDP passes our context and the event's arguments, whose recorded
    // size is checked before the fields past the header are read. It sends the event
    // before it switches state, so freerdp_get_state would still give the old one.
    unsafe {
        if e.is_null() || ((*e).e.Size as usize) < std::mem::size_of::<StateChangedArgs>() {
            return;
        }
        // Every connection attempt starts here: the first, FreeRDP's own retry after
        // a connection lost while connecting, and each server redirection. The server
        // password of an earlier attempt (a saved one `authenticate_ex` gave it for
        // NLA, or one the user typed) may still be there: when the attempt ended
        // before signing in (`done_with`), or from FreeRDP's copy, which a
        // redirection starts from.
        // With one, FreeRDP skips asking `authenticate_ex` for TLS or legacy RDP
        // security: it would send it straight to whoever answers, which can decline
        // NLA, with no prompt. Cleared, FreeRDP asks again, and `authenticate_ex`
        // decides for this attempt.
        if (*e).new_state == ffi::CONNECTION_STATE_NEGO {
            match forget(ctx.cast(), &[Password::Server], false) {
                Ok(cleared) if !cleared.is_empty() => {
                    tracing::debug!("cleared the server password of an earlier attempt");
                }
                Ok(_) => {}
                Err(()) => {
                    tracing::error!("couldn't clear the password of an earlier attempt; stopping");
                    ffi::freerdp_abort_connect_context(ctx.cast());
                    return;
                }
            }
        }
        if !forget_logged(ctx.cast(), done_with((*e).new_state)) {
            ffi::freerdp_abort_connect_context(ctx.cast());
            return;
        }
        let Some(state) = state(ctx.cast()) else {
            return;
        };
        let stage = match (*e).new_state {
            ffi::CONNECTION_STATE_INITIAL | ffi::CONNECTION_STATE_NEGO => ConnectStage::Contacting,
            ffi::CONNECTION_STATE_NLA | ffi::CONNECTION_STATE_AAD => ConnectStage::Authenticating,
            // Connected (post_connect) follows.
            ffi::CONNECTION_STATE_ACTIVE => return,
            _ => ConnectStage::Configuring,
        };
        // Each attempt enters NEGO just before it contacts the server, FreeRDP's own
        // retry after a failed connect included, which skips PreConnect (sysconfig).
        // The abort can't undo the step: FreeRDP may still connect and send its first
        // request, but stops before TLS.
        if (*e).new_state == ffi::CONNECTION_STATE_NEGO
            && let Err(why) = crate::sysconfig::check()
        {
            refuse(ctx.cast(), state, why);
            return;
        }
        report_stage(state, stage);
    }
}

unsafe extern "C" fn post_connect(instance: *mut ffi::freerdp) -> ffi::BOOL {
    // SAFETY: valid instance; called on the engine thread after the connection is up.
    unsafe {
        let ctx = (*instance).context;
        let Some(state) = state(ctx) else {
            return FALSE;
        };
        // The server chose the size (Demand Active); gdi_init allocates it.
        let s = (*ctx).settings;
        let requested = Size::new(
            ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DesktopWidth),
            ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DesktopHeight),
        );
        if !refuse_oversized(ctx, state, requested) {
            return FALSE;
        }
        if ffi::gdi_init(instance, PIXEL_FORMAT_BGRX32) == 0 {
            return FALSE;
        }
        clear_primary((*ctx).gdi);
        let proto = ffi::rdpPointer {
            size: std::mem::size_of::<TransomPointer>(),
            New: Some(pointer_new),
            Free: Some(pointer_free),
            Set: Some(pointer_set),
            SetNull: Some(pointer_set_null),
            SetDefault: Some(pointer_set_default),
            SetPosition: Some(pointer_set_position),
            ..Default::default()
        };
        ffi::graphics_register_pointer((*ctx).graphics, &proto);
        let update = (*ctx).update;
        (*update).BeginPaint = Some(begin_paint);
        (*update).EndPaint = Some(end_paint);
        (*update).DesktopResize = Some(desktop_resize);

        let gdi = (*ctx).gdi;
        let size = Size::new((*gdi).width as u32, (*gdi).height as u32);
        // Black, like the primary buffer (clear_primary): nothing is drawn yet.
        let frame = match SharedFrame::try_new(size) {
            Ok(f) => f,
            Err(e) => {
                refuse(ctx, state, e.to_string());
                return FALSE;
            }
        };
        *state.frame.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame.clone());

        let scale = ScaleFactors {
            desktop: ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DesktopScaleFactor),
            device: ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DeviceScaleFactor),
        };
        state.stage.store(STAGE_CONNECTED, Ordering::SeqCst);
        tracing::info!(?size, ?scale, "connected");
        state.emit(EngineEvent::Connected {
            desktop: size,
            scale,
            frame,
        });
    }
    TRUE
}

unsafe extern "C" fn post_disconnect(instance: *mut ffi::freerdp) {
    // SAFETY: valid instance; mirrors pre_connect/post_connect.
    unsafe {
        let ctx = (*instance).context;
        let on: EventHandler = on_channel_connected;
        let off: DisconnectedHandler = on_channel_disconnected;
        let progress: StateHandler = on_state_change;
        ffi::PubSub_Unsubscribe((*ctx).pubSub, c"ChannelConnected".as_ptr(), on);
        ffi::PubSub_Unsubscribe((*ctx).pubSub, c"ChannelDisconnected".as_ptr(), off);
        ffi::PubSub_Unsubscribe((*ctx).pubSub, c"StateChanged".as_ptr(), progress);
        ffi::gdi_free(instance);
    }
}

unsafe extern "C" fn on_channel_connected(
    ctx: *mut c_void,
    e: *const ffi::ChannelConnectedEventArgs,
) {
    // SAFETY: FreeRDP passes our context and valid event args.
    unsafe {
        ffi::freerdp_client_OnChannelConnectedEventHandler(ctx, e);
        let ctx = ctx as *mut ffi::rdpContext;
        let Some(state) = state(ctx) else { return };
        let name = CStr::from_ptr((*e).name);
        let channel = name.to_string_lossy();
        // FreeRDP reports every static channel it loaded once the connection is up, and
        // a dynamic channel when the server opens it. A static channel's ID is the
        // server's answer to the client's request: 0 when it didn't allocate it
        // (MS-RDPBCGR, Server Network Data).
        let is_static = state
            .static_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|c| *c == channel);
        if is_static {
            let id = ffi::freerdp_channels_get_id_by_name((*ctx).instance, name.as_ptr());
            tracing::debug!(%channel, kind = "static", id, "channel connected");
        } else {
            tracing::debug!(%channel, kind = "dynamic", "channel connected");
        }
        if name.to_bytes_with_nul() == ffi::DISP_DVC_CHANNEL_NAME {
            if state.disp_seen.swap(true, Ordering::SeqCst) {
                // FreeRDP follows Server Redirection PDUs internally; a second Display
                // Control channel is how we notice (e.g. grd remote login handover).
                let target = cstr_lossy(ffi::freerdp_settings_get_string(
                    (*ctx).settings,
                    ffi::FreeRDP_ServerHostname,
                ));
                tracing::info!(%target, "channels reconnected after redirection");
                // The view drops its video layers on this; current ones are re-sent.
                state
                    .video
                    .emit_reset(state, EngineEvent::Redirecting { target });
            }
            let disp = (*e).pInterface as *mut ffi::DispClientContext;
            (*disp).custom = ctx.cast();
            (*disp).DisplayControlCaps = Some(disp_caps);
            state.disp.store(disp, Ordering::SeqCst);
        } else if name.to_bytes_with_nul() == ffi::CLIPRDR_SVC_CHANNEL_NAME {
            crate::cliprdr::attach(state, (*e).pInterface.cast(), ctx);
        } else if name.to_bytes_with_nul() == ffi::RDPGFX_DVC_CHANNEL_NAME {
            // FreeRDP's handler (above) has just set up its GDI graphics pipeline.
            crate::gfxvideo::attach(state, (*e).pInterface.cast());
        }
    }
}

unsafe extern "C" fn on_channel_disconnected(
    ctx: *mut c_void,
    e: *const ffi::ChannelDisconnectedEventArgs,
) {
    // SAFETY: FreeRDP passes our context and valid event args.
    unsafe {
        let rctx = ctx as *mut ffi::rdpContext;
        if let Some(state) = state(rctx) {
            let channel = CStr::from_ptr((*e).name);
            tracing::debug!(channel = %channel.to_string_lossy(), "channel disconnected");
            let name = channel.to_bytes_with_nul();
            if name == ffi::DISP_DVC_CHANNEL_NAME {
                state.disp_ready.store(false, Ordering::SeqCst);
                state.disp.store(ptr::null_mut(), Ordering::SeqCst);
            } else if name == ffi::CLIPRDR_SVC_CHANNEL_NAME {
                crate::cliprdr::detach(state);
            } else if name == ffi::RDPGFX_DVC_CHANNEL_NAME {
                crate::gfxvideo::detach(state);
            }
        }
        ffi::freerdp_client_OnChannelDisconnectedEventHandler(ctx, e);
    }
}

unsafe extern "C" fn disp_caps(
    disp: *mut ffi::DispClientContext,
    max_monitors: u32,
    factor_a: u32,
    factor_b: u32,
) -> ffi::UINT {
    // SAFETY: `custom` was set to our context in on_channel_connected.
    unsafe {
        tracing::debug!(max_monitors, factor_a, factor_b, "display control caps");
        if let Some(state) = state((*disp).custom.cast()) {
            state.disp_ready.store(true, Ordering::SeqCst);
            state.waker.wake();
        }
    }
    0 // CHANNEL_RC_OK
}

/// Physical size in mm for a monitor of `px` device pixels at `desktop_scale`
/// percent, as if its logical size were at 96 DPI. MS-RDPEDISP accepts
/// 10–10000 mm; Windows derives DPI from the scale factors, not from these.
fn physical_mm(px: u32, desktop_scale: u32) -> u32 {
    let logical = px as f64 * 100.0 / desktop_scale.max(100) as f64;
    ((logical / 96.0 * 25.4).round() as u32).clamp(10, 10000)
}

/// # Safety
/// `disp` must be the live display-control interface.
unsafe fn send_layout(disp: *mut ffi::DispClientContext, layout: &[RemoteMonitor]) {
    let mut defs: Vec<ffi::DISPLAY_CONTROL_MONITOR_LAYOUT> = layout
        .iter()
        .map(|m| ffi::DISPLAY_CONTROL_MONITOR_LAYOUT {
            Flags: if m.primary {
                ffi::DISPLAY_CONTROL_MONITOR_PRIMARY
            } else {
                0
            },
            Left: m.x,
            Top: m.y,
            Width: m.size.width,
            Height: m.size.height,
            PhysicalWidth: physical_mm(m.size.width, m.scale.desktop),
            PhysicalHeight: physical_mm(m.size.height, m.scale.desktop),
            Orientation: 0,
            DesktopScaleFactor: m.scale.desktop,
            DeviceScaleFactor: m.scale.device,
        })
        .collect();
    // SAFETY: per the contract; `defs` outlives the call.
    unsafe {
        if let Some(send) = (*disp).SendMonitorLayout {
            let rc = send(disp, defs.len() as u32, defs.as_mut_ptr());
            tracing::debug!(?layout, rc, "sent monitor layout");
        }
    }
}

/// Add the device channels for `r` (PLAN Phase 4b). Devices that can't be offered
/// (a missing folder, a bad port name) are logged and left out; the server decides
/// about the rest and refusals don't fail the connection.
///
/// # Safety
/// `s` must be the settings of a context that is not yet connected.
unsafe fn add_devices(
    s: *mut ffi::rdpSettings,
    r: &transom_view_core::devices::Redirections,
    usb: &UsbSharing,
) -> Result<(), String> {
    use transom_view_core::devices::usable;
    let (r, problems) = usable(r);
    for p in problems {
        tracing::warn!("not redirecting: {p}");
    }
    let add = |dynamic: bool, args: &[&str]| -> Result<(), String> {
        let c: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|_| "device argument contains NUL".to_string()))
            .collect::<Result<_, _>>()?;
        let ptrs: Vec<*const std::ffi::c_char> = c.iter().map(|a| a.as_ptr()).collect();
        // SAFETY: valid settings; FreeRDP copies the arguments.
        let ok = unsafe {
            if dynamic {
                ffi::freerdp_client_add_dynamic_channel(s, ptrs.len(), ptrs.as_ptr())
            } else {
                ffi::freerdp_client_add_device_channel(s, ptrs.len(), ptrs.as_ptr())
            }
        } != 0;
        ok.then_some(())
            .ok_or_else(|| format!("adding device channel {} failed", args[0]))
    };
    let set = |key: ffi::FreeRDP_Settings_Keys_Bool, v: bool| -> Result<(), String> {
        // SAFETY: valid settings.
        let ok = unsafe { ffi::freerdp_settings_set_bool(s, key, v as ffi::BOOL) } != 0;
        ok.then_some(())
            .ok_or_else(|| format!("setting bool key {key} failed"))
    };
    let mut any = false;
    for d in &r.drives {
        let path = d.path.to_str().ok_or("drive path is not UTF-8")?;
        add(false, &["drive", &d.name, path])?;
        // Never FreeRDP's RedirectDrives as well: when no drive is named "drive" (a
        // share here has the name the user gave it), FreeRDP then adds one of its own,
        // `drive media *`, which shares every mounted volume (under /media, /mnt,
        // /run/media/USER and GVFS's mounts on Linux; every drive letter on Windows),
        // and each one plugged in during the session (freerdp_client_load_addins;
        // scripts/channels-check.sh checks it). Its only other effect is
        // DeviceRedirection, set below.
        any = true;
    }
    if r.smartcards {
        add(false, &["smartcard"])?;
        set(ffi::FreeRDP_RedirectSmartCards, true)?;
        any = true;
    }
    if r.printers {
        add(false, &["printer"])?;
        set(ffi::FreeRDP_RedirectPrinters, true)?;
        any = true;
    }
    for p in &r.serial_ports {
        let path = p.path.to_str().ok_or("serial port path is not UTF-8")?;
        add(false, &["serial", &p.name, path])?;
        set(ffi::FreeRDP_RedirectSerialPorts, true)?;
        any = true;
    }
    if any {
        set(ffi::FreeRDP_DeviceRedirection, true)?;
    }
    if let Some(arg) = urbdrc_devices(&r.usb, usb, &usb_node_exists) {
        add(true, &["urbdrc", &arg])?;
    }
    Ok(())
}

/// Whether the usbfs node of the USB device at (bus, address) is there: the device is
/// still attached.
fn usb_node_exists(bus: u8, address: u8) -> bool {
    std::path::Path::new(&format!("/dev/bus/usb/{bus:03}/{address:03}")).exists()
}

/// The URBDRC channel's device argument for `selectors`, shared as `usb` says; `None`
/// for no channel. By address, only the devices `attached` says are still there: FreeRDP
/// 3.33.1, at least, aborts when one it is given is gone (`udev_init`'s cleanup counts a
/// request queue it hasn't made yet), ending the session. One unplugged between this
/// check and FreeRDP opening it still does.
fn urbdrc_devices(
    selectors: &[transom_view_core::devices::UsbSelector],
    usb: &UsbSharing,
    attached: &dyn Fn(u8, u8) -> bool,
) -> Option<String> {
    use transom_view_core::devices::UsbSelector;
    if selectors.is_empty() {
        return None;
    }
    // Hex, '#'-separated, as FreeRDP parses them (strtoul, base 16).
    let list = |items: Vec<String>| items.join("#");
    match usb {
        // Which also picks up matching devices plugged in during the session.
        UsbSharing::ById => Some(format!(
            "id:{}",
            list(
                selectors
                    .iter()
                    .map(|u| match u {
                        UsbSelector::VidPid { vid, pid } => format!("{vid:04x}:{pid:04x}"),
                    })
                    .collect()
            )
        )),
        UsbSharing::Addresses(a) => {
            let there: Vec<String> = a
                .iter()
                .filter(|&&(bus, dev)| {
                    let there = attached(bus, dev);
                    if !there {
                        tracing::info!(
                            bus,
                            dev,
                            "a USB device of the session's is gone: not shared"
                        );
                    }
                    there
                })
                .map(|(bus, dev)| format!("{bus:x}:{dev:x}"))
                .collect();
            if there.is_empty() {
                tracing::info!("none of the session's USB devices is attached: none is shared");
                return None;
            }
            Some(format!("addr:{}", list(there)))
        }
    }
}

/// Whether FreeRDP has the MS-RDPEAR (authentication redirection) client channel,
/// built in or as a plugin. Upstream builds it only with `-DCHANNEL_RDPEAR=ON`.
fn rdpear_available() -> bool {
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        // SAFETY: a lookup in FreeRDP's addin tables (and plugin directory); the name is
        // a valid C string and the optional arguments may be null.
        let entry = unsafe {
            ffi::freerdp_load_channel_addin_entry(
                c"rdpear".as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                ffi::FREERDP_ADDIN_CHANNEL_DYNAMIC,
            )
        };
        entry.is_some()
    })
}

/// The RD Gateway credentials the session has: the session's own when the gateway
/// shares them (`session`: the saved or supplied password, or what the user entered),
/// otherwise what the user `entered` for the gateway, or the gateway's configured
/// ones. `None` without a user name and a password, which FreeRDP needs both of.
fn known_gateway_credentials(
    gw: &GatewayConfig,
    session: Option<Credentials>,
    entered: Option<Credentials>,
) -> Option<Credentials> {
    let configured = || {
        Some(Credentials {
            username: gw.username.clone()?,
            domain: gw.domain.clone(),
            password: gw.password.clone()?,
        })
    };
    let c = if gw.same_credentials {
        session
    } else {
        entered.or_else(configured)
    };
    c.filter(|c| !c.username.is_empty())
}

unsafe extern "C" fn authenticate_ex(
    instance: *mut ffi::freerdp,
    username: *mut *mut c_char,
    password: *mut *mut c_char,
    domain: *mut *mut c_char,
    reason: ffi::rdp_auth_reason,
) -> ffi::BOOL {
    // SAFETY: valid instance and string slots, per FreeRDP's contract.
    unsafe {
        let ctx = (*instance).context;
        let Some(state) = state(ctx) else {
            return FALSE;
        };
        let kind = match reason {
            ffi::GW_AUTH_HTTP | ffi::GW_AUTH_RDG | ffi::GW_AUTH_RPC => AuthKind::Gateway,
            _ => AuthKind::Server,
        };
        let gateway = kind == AuthKind::Gateway;
        // The gateway credentials the session has, which FreeRDP no longer does
        // (`done_with`): a redirection or reconnection opens a new tunnel, and RPC
        // over HTTP signs in again on a replacement OUT channel. The gateway gets
        // NTLM or Kerberos, never the password itself.
        if gateway
            && let Some(gw) = &state.config.gateway
            && let Some(c) = known_gateway_credentials(
                gw,
                state
                    .credentials
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                state
                    .gateway_credentials
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            )
        {
            tracing::debug!(?reason, "giving the RD Gateway the credentials it had");
            let ok = replace_cstring(username, &c.username)
                && replace_cstring(domain, c.domain.as_deref().unwrap_or(""))
                && replace_cstring(password, c.password.expose_secret());
            return if ok { TRUE } else { FALSE };
        }
        // Kerberos single sign-on: answer the first request of each kind (server, and
        // the RD Gateway when there is one) with empty credentials so NLA uses the ticket
        // cache (FreeRDP: "empty credentials = proceed without"). A second request of
        // the same kind means the ticket didn't work: ask the user.
        let slot = usize::from(gateway);
        if state.config.kerberos && !state.kerberos_tried[slot].swap(true, Ordering::SeqCst) {
            let user = cstr_opt(*username)
                .or_else(|| state.config.username.clone())
                .unwrap_or_default();
            let dom = cstr_opt(*domain)
                .or_else(|| state.config.domain.clone())
                .unwrap_or_default();
            tracing::info!(?kind, "using the Kerberos ticket cache");
            let ok = replace_cstring(username, &user)
                && replace_cstring(domain, &dom)
                && replace_cstring(password, "");
            return if ok { TRUE } else { FALSE };
        }
        // How the server password would travel. With NLA it never reaches a server
        // that can't prove it knows it (CredSSP binds it to the certificate's key).
        // Without NLA it goes to the server as is: inside TLS (`AUTH_TLS`, after a
        // certificate check the user may click through), or with legacy RDP security
        // (`AUTH_RDP`, no certificate at all). A server, or whoever answers for it,
        // can decline NLA when the profile allows TLS.
        let unprotected = matches!(reason, ffi::AUTH_TLS | ffi::AUTH_RDP);
        // The credentials the session has go out without asking only over NLA, or
        // without it when the profile chose exactly that.
        let chosen = match reason {
            ffi::AUTH_NLA => true,
            ffi::AUTH_TLS => state.config.security == SecurityMode::Tls,
            ffi::AUTH_RDP => state.config.security == SecurityMode::Rdp,
            _ => false,
        };
        if !gateway && chosen {
            let known = state
                .credentials
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(c) = known {
                // The user name and domain that go with this password, unless a
                // server redirection named the account (as brokers do).
                let flags = ffi::freerdp_settings_get_uint32(
                    (*ctx).settings,
                    ffi::FreeRDP_RedirectionFlags,
                );
                let user = match cstr_opt(*username).filter(|u| !u.is_empty()) {
                    Some(u) if flags & LB_USERNAME != 0 || c.username.is_empty() => u,
                    _ => c.username,
                };
                let dom = match cstr_opt(*domain) {
                    Some(d) if flags & LB_DOMAIN != 0 || c.domain.is_none() => d,
                    _ => c.domain.unwrap_or_default(),
                };
                let ok = replace_cstring(username, &user)
                    && replace_cstring(domain, &dom)
                    && replace_cstring(password, c.password.expose_secret());
                return if ok { TRUE } else { FALSE };
            }
        }
        if unprotected {
            tracing::warn!(
                ?reason,
                "the server doesn't use NLA; asking before sending a password"
            );
        }
        let host = cstr_lossy(ffi::freerdp_settings_get_string(
            (*ctx).settings,
            if gateway {
                ffi::FreeRDP_GatewayHostname
            } else {
                ffi::FreeRDP_ServerHostname
            },
        ));
        let (tx, rx) = mpsc::sync_channel(1);
        state.emit(EngineEvent::AuthRequired(AuthRequest {
            kind,
            host,
            username: cstr_opt(*username),
            domain: cstr_opt(*domain),
            unprotected,
            reply: tx,
        }));
        match state.wait_reply(&rx).flatten() {
            Some(c) => {
                let ok = replace_cstring(username, &c.username)
                    && replace_cstring(domain, c.domain.as_deref().unwrap_or(""))
                    && replace_cstring(password, c.password.expose_secret());
                // What the user entered for the server, or for a gateway that shares
                // them, is what the server gets when it asks (over NLA) later on.
                let shared = state
                    .config
                    .gateway
                    .as_ref()
                    .is_some_and(|g| g.same_credentials);
                if !gateway || shared {
                    *state.credentials.lock().unwrap_or_else(|e| e.into_inner()) = Some(c);
                } else {
                    *state
                        .gateway_credentials
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(c);
                }
                if ok { TRUE } else { FALSE }
            }
            None => {
                state.auth_cancelled.store(true, Ordering::SeqCst);
                FALSE
            }
        }
    }
}

/// `VERIFY_CERT_FLAG_FP_IS_PEM`: the fingerprint arguments of `VerifyChangedCertificateEx`
/// are PEM certificates. A `#define` up to FreeRDP 3.33, a value of the
/// `RDP_VERIFY_CERT_FLAG` enum since 3.34, which bindgen doesn't emit as the same
/// constant; the value is part of the ABI either way.
const VERIFY_CERT_FLAG_FP_IS_PEM: u32 = 0x200;

/// Shared by both certificate callbacks.
///
/// # Safety
/// All string pointers must be null or valid NUL-terminated strings.
#[allow(clippy::too_many_arguments)]
unsafe fn verify_cert(
    instance: *mut ffi::freerdp,
    host: *const c_char,
    port: u16,
    subject: *const c_char,
    issuer: *const c_char,
    fingerprint: *const c_char,
    old_fingerprint: Option<*const c_char>,
    flags: u32,
) -> u32 {
    // SAFETY: per the contract.
    unsafe {
        let Some(state) = state((*instance).context) else {
            return 0;
        };
        let to_fp = |p: *const c_char| {
            let raw = cstr_lossy(p);
            if flags & VERIFY_CERT_FLAG_FP_IS_PEM != 0 {
                trust::pem_to_der(&raw).map(|der| trust::fingerprint_sha256(&der))
            } else {
                trust::normalize_fingerprint(&raw)
            }
        };
        let Some(fp) = to_fp(fingerprint) else {
            tracing::warn!("server certificate could not be decoded; rejecting");
            state.cert_rejected.store(true, Ordering::SeqCst);
            return 0;
        };
        let info = CertInfo {
            host: cstr_lossy(host),
            port,
            subject: cstr_lossy(subject),
            issuer: cstr_lossy(issuer),
            fingerprint_sha256: fp,
        };
        let (tx, rx) = mpsc::sync_channel(1);
        state.emit(EngineEvent::CertificatePrompt(CertPrompt {
            info,
            previous_fingerprint: old_fingerprint.and_then(to_fp),
            reply: tx,
        }));
        match state.wait_reply(&rx) {
            // 2 = accept for this session only: the TOFU store is ours (ADR 0001).
            Some(CertDecision::AcceptOnce | CertDecision::AcceptAndRemember) => 2,
            Some(CertDecision::Reject) | None => {
                state.cert_rejected.store(true, Ordering::SeqCst);
                0
            }
        }
    }
}

unsafe extern "C" fn verify_certificate_ex(
    instance: *mut ffi::freerdp,
    host: *const c_char,
    port: u16,
    _common_name: *const c_char,
    subject: *const c_char,
    issuer: *const c_char,
    fingerprint: *const c_char,
    flags: u32,
) -> u32 {
    // SAFETY: FreeRDP passes valid strings.
    unsafe {
        verify_cert(
            instance,
            host,
            port,
            subject,
            issuer,
            fingerprint,
            None,
            flags,
        )
    }
}

unsafe extern "C" fn verify_changed_certificate_ex(
    instance: *mut ffi::freerdp,
    host: *const c_char,
    port: u16,
    _common_name: *const c_char,
    subject: *const c_char,
    issuer: *const c_char,
    new_fingerprint: *const c_char,
    _old_subject: *const c_char,
    _old_issuer: *const c_char,
    old_fingerprint: *const c_char,
    flags: u32,
) -> u32 {
    // SAFETY: FreeRDP passes valid strings.
    unsafe {
        verify_cert(
            instance,
            host,
            port,
            subject,
            issuer,
            new_fingerprint,
            Some(old_fingerprint),
            flags,
        )
    }
}

/// The most of an RD Gateway message read, in bytes: MS-TSGU's limit
/// (`TSG_MESSAGING_MAX_MESSAGE_LENGTH`), which FreeRDP enforces over RPC; the HTTP
/// transport's 16-bit length can't go past it either. Only a guard, then.
const MAX_GATEWAY_MESSAGE_BYTES: usize = 65536;
/// The most characters of one shown: as many as that many bytes hold, so a message
/// within the limit is shown whole.
const MAX_GATEWAY_MESSAGE_CHARS: usize = MAX_GATEWAY_MESSAGE_BYTES / 2;
/// The most RD Gateway notices on screen at once. A gateway can send one at any time
/// during a session, and each is a dialog: past this, a notice is logged and not shown
/// until one is closed. With the one prompt FreeRDP can be waiting on, this stays
/// within what the helper's UI side allows (`transom_view_ipc::MAX_PROMPTS`).
const MAX_GATEWAY_NOTICES: usize = 3;

/// Whether one more notice can go on screen beside the `shown` ones (their reply
/// channels): those closed since (answered or dropped) are forgotten first.
fn notice_slot(shown: &mut Vec<mpsc::Receiver<bool>>) -> bool {
    shown.retain(|rx| matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    shown.len() < MAX_GATEWAY_NOTICES
}

/// An RD Gateway message, UTF-16LE as the gateway sent it, as text to show: up to the
/// first NUL (if any) and at most [`MAX_GATEWAY_MESSAGE_BYTES`], invalid UTF-16
/// replaced, then without control and invisible characters
/// (`text::message_for_display`).
fn gateway_text(utf16le: &[u8]) -> String {
    let units = utf16le[..utf16le.len().min(MAX_GATEWAY_MESSAGE_BYTES)]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| u16::from_le_bytes(b))
        .take_while(|&u| u != 0);
    let raw: String = char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    transom_view_core::text::message_for_display(&raw, MAX_GATEWAY_MESSAGE_CHARS)
}

/// FreeRDP's `PresentGatewayMessage`: an RD Gateway's consent or service message
/// (MS-TSGU; over HTTP, in the tunnel response or a service message packet). FreeRDP
/// calls it on the thread reading from the gateway: for a consent message while
/// connecting, for a service message at any time. TRUE goes on; FALSE ends the
/// connection.
///
/// A message that needs consent waits for the user's answer, like a certificate prompt
/// (an abort or disconnect ends the wait, and declines). Any other is shown without
/// waiting: the session goes on whatever the user does with it.
unsafe extern "C" fn present_gateway_message(
    instance: *mut ffi::freerdp,
    kind: u32,
    display_mandatory: ffi::BOOL,
    consent_mandatory: ffi::BOOL,
    length: usize,
    message: *const ffi::WCHAR,
) -> ffi::BOOL {
    // SAFETY: FreeRDP passes a valid instance with our context. `message` is null for
    // an empty message, or points at the `length` bytes of the string inside the
    // gateway's packet, which FreeRDP checked are there; at most that many are read,
    // as bytes, since the string needn't be 2-byte aligned in the packet.
    unsafe {
        let ctx = (*instance).context;
        let Some(state) = state(ctx) else {
            return FALSE;
        };
        let bytes: &[u8] = if message.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(message.cast(), length.min(MAX_GATEWAY_MESSAGE_BYTES))
        };
        let gateway = cstr_lossy(ffi::freerdp_settings_get_string(
            (*ctx).settings,
            ffi::FreeRDP_GatewayHostname,
        ));
        let (tx, rx) = mpsc::sync_channel(1);
        let msg = GatewayMessage {
            kind: if kind == ffi::GATEWAY_MESSAGE_CONSENT {
                GatewayMessageKind::Consent
            } else {
                GatewayMessageKind::Service
            },
            gateway,
            text: gateway_text(bytes),
            display_required: display_mandatory != 0,
            consent_required: consent_mandatory != 0,
            reply: tx,
        };
        tracing::info!(
            kind = ?msg.kind,
            consent_required = msg.consent_required,
            display_required = msg.display_required,
            chars = msg.text.chars().count(),
            "message from the RD Gateway"
        );
        if !msg.consent_required {
            // Nothing to wait for; an empty notice isn't worth showing.
            if msg.text.is_empty() {
                return TRUE;
            }
            let mut shown = state
                .gateway_notices
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if notice_slot(&mut shown) {
                shown.push(rx);
                drop(shown);
                state.emit(EngineEvent::GatewayMessage(msg));
            } else {
                tracing::warn!(
                    shown = MAX_GATEWAY_NOTICES,
                    "another notice from the RD Gateway while others are on screen; not shown"
                );
            }
            return TRUE;
        }
        state.emit(EngineEvent::GatewayMessage(msg));
        if state.wait_reply(&rx) == Some(true) {
            tracing::info!("the user accepted the RD Gateway's terms");
            TRUE
        } else {
            tracing::info!("the RD Gateway's terms were declined; not connecting");
            state.gateway_declined.store(true, Ordering::SeqCst);
            FALSE
        }
    }
}

// ---- painting ----------------------------------------------------------------------

/// The primary surface's window, which holds its invalid region; null if GDI has no
/// primary surface (a failed `gdi_resize` leaves `primary` NULL).
///
/// # Safety
/// `gdi` must be null or valid.
unsafe fn primary_hwnd(gdi: *mut ffi::rdpGdi) -> *mut ffi::GDI_WND {
    // SAFETY: per the contract; each pointer is checked before it's followed.
    unsafe {
        if gdi.is_null() || (*gdi).primary.is_null() {
            return ptr::null_mut();
        }
        let hdc = (*(*gdi).primary).hdc;
        if hdc.is_null() {
            return ptr::null_mut();
        }
        (*hdc).hwnd
    }
}

/// Paint FreeRDP's primary buffer black. GDI starts it, and every resized one, white
/// (0xFF), and the server paints over it only after a round trip: copied as is, the
/// session would flash white on connecting and on every resize. (GDI has written
/// every page already, so this commits no memory of its own; the engine's copy is
/// allocated zeroed, and not written here.)
///
/// # Safety
/// `gdi` must be valid.
unsafe fn clear_primary(gdi: *mut ffi::rdpGdi) {
    // SAFETY: per the contract; the primary buffer is `stride × height` bytes.
    unsafe {
        let buf = (*gdi).primary_buffer;
        if !buf.is_null() {
            ptr::write_bytes(buf, 0, (*gdi).stride as usize * (*gdi).height as usize);
        }
    }
}

/// # Safety
/// `gdi` must be valid.
unsafe fn copy_rects(gdi: *mut ffi::rdpGdi, frame: &SharedFrame, rects: &[Rect]) {
    // SAFETY: per the contract; the primary buffer is `stride × height` bytes.
    unsafe {
        let size = Size::new((*gdi).width as u32, (*gdi).height as u32);
        let src_stride = (*gdi).stride as usize;
        let src = (*gdi).primary_buffer;
        if src.is_null() {
            return;
        }
        let mut f = frame.lock();
        if f.size != size && f.try_resize(size).is_err() {
            return;
        }
        let dst_stride = f.stride;
        for r in rects.iter().filter_map(|r| r.clip(size)) {
            let row_bytes = r.width as usize * 4;
            for y in r.y..r.y + r.height {
                let so = y as usize * src_stride + r.x as usize * 4;
                let d = y as usize * dst_stride + r.x as usize * 4;
                let src_row = std::slice::from_raw_parts(src.add(so), row_bytes);
                f.pixels[d..d + row_bytes].copy_from_slice(src_row);
            }
        }
    }
}

unsafe extern "C" fn begin_paint(ctx: *mut ffi::rdpContext) -> ffi::BOOL {
    // SAFETY: valid context; `primary_hwnd` returns null rather than follow a missing
    // primary surface, and the window's region is checked before it's written.
    unsafe {
        let hwnd = primary_hwnd((*ctx).gdi);
        if hwnd.is_null() || (*hwnd).invalid.is_null() {
            return FALSE; // nothing to paint into
        }
        (*(*hwnd).invalid).null = TRUE;
        (*hwnd).ninvalid = 0;
    }
    TRUE
}

unsafe extern "C" fn end_paint(ctx: *mut ffi::rdpContext) -> ffi::BOOL {
    // SAFETY: valid context; the primary surface and its window are checked as in
    // begin_paint. `cinvalid` holds `ninvalid` regions (FreeRDP grows the array
    // before it adds one). May run on a channel thread, which FreeRDP serialises
    // against other paints.
    unsafe {
        let Some(state) = state(ctx) else { return TRUE };
        let gdi = (*ctx).gdi;
        let hwnd = primary_hwnd(gdi);
        if hwnd.is_null() || (*hwnd).invalid.is_null() {
            return FALSE;
        }
        let inv = (*hwnd).invalid;
        if (*inv).null != 0 {
            return TRUE;
        }
        // Negative edges are cut off at 0 (copy_rects clips the rest).
        let to_rect = |g: &ffi::GDI_RGN| {
            let (x0, y0) = (i64::from(g.x.max(0)), i64::from(g.y.max(0)));
            let x1 = i64::from(g.x) + i64::from(g.w);
            let y1 = i64::from(g.y) + i64::from(g.h);
            (x1 > x0 && y1 > y0)
                .then(|| Rect::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32))
        };
        // FreeRDP adds a region per drawing operation, overlaps and all, and keeps
        // their bounding rectangle in `invalid`: past MAX_DAMAGE_RECTS (or when they
        // overlap more than that rectangle holds) copy that rectangle instead.
        let n = (*hwnd).ninvalid.max(0) as usize;
        let mut damage: Vec<Rect> = if n > 0
            && n <= transom_view_core::engine::MAX_DAMAGE_RECTS
            && !(*hwnd).cinvalid.is_null()
        {
            transom_view_core::engine::coalesce_damage(
                std::slice::from_raw_parts((*hwnd).cinvalid, n)
                    .iter()
                    .filter_map(to_rect)
                    .collect(),
            )
        } else {
            Vec::new()
        };
        if damage.is_empty() {
            damage.extend(to_rect(&*inv));
        }
        (*hwnd).ninvalid = 0;
        (*inv).null = TRUE;

        let frame = state
            .frame
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let (Some(frame), false) = (frame, damage.is_empty()) {
            copy_rects(gdi, &frame, &damage);
            state.video.emit_frame(state, damage);
        }
    }
    TRUE
}

/// End the session over a server request that is refused rather than carried out;
/// `why` becomes the disconnect reason (a protocol error).
///
/// # Safety
/// `ctx` must be the valid context whose state is `state`.
unsafe fn refuse(ctx: *mut ffi::rdpContext, state: &State, why: String) {
    tracing::error!("{why}");
    state
        .refused
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert(why);
    // SAFETY: valid context, per the contract; FreeRDP allows this from any thread.
    unsafe { ffi::freerdp_abort_connect_context(ctx) };
}

/// Whether the server's desktop size is acceptable; if not, the session is ended
/// (`refuse`) before anything of that size is allocated.
///
/// # Safety
/// As for [`refuse`].
unsafe fn refuse_oversized(ctx: *mut ffi::rdpContext, state: &State, size: Size) -> bool {
    if transom_view_core::geometry::remote_desktop_size_ok(size) {
        return true;
    }
    let why = format!(
        "the server chose a {}×{} desktop, more than Transom supports",
        size.width, size.height
    );
    // SAFETY: forwarded contract.
    unsafe { refuse(ctx, state, why) };
    false
}

unsafe extern "C" fn desktop_resize(ctx: *mut ffi::rdpContext) -> ffi::BOOL {
    // SAFETY: valid context with an initialised GDI. An oversized desktop is refused
    // before gdi_resize, so GDI keeps its old primary surface; if gdi_resize fails
    // anyway it leaves none, and the session is ended (FreeRDP would otherwise go on
    // drawing into it).
    unsafe {
        let Some(state) = state(ctx) else {
            return FALSE;
        };
        let s = (*ctx).settings;
        let w = ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DesktopWidth);
        let h = ffi::freerdp_settings_get_uint32(s, ffi::FreeRDP_DesktopHeight);
        let size = Size::new(w, h);
        if !refuse_oversized(ctx, state, size) {
            return FALSE;
        }
        let gdi = (*ctx).gdi;
        if gdi.is_null() || ffi::gdi_resize(gdi, w, h) == 0 {
            refuse(
                ctx,
                state,
                format!("couldn't resize the desktop to {w}×{h}"),
            );
            return FALSE;
        }
        clear_primary(gdi);
        // Keep showing the old picture (cropped or padded) until the server repaints,
        // rather than a blank one.
        let frame = state
            .frame
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(frame) = frame
            && let Err(e) = frame.lock().try_resize_keeping(size)
        {
            refuse(ctx, state, e.to_string());
            return FALSE;
        }
        tracing::info!(w, h, "desktop resized");
        state.emit(EngineEvent::DesktopResized(size));
    }
    TRUE
}

// ---- pointer -----------------------------------------------------------------------

unsafe extern "C" fn pointer_new(
    ctx: *mut ffi::rdpContext,
    pointer: *mut ffi::rdpPointer,
) -> ffi::BOOL {
    // SAFETY: FreeRDP allocated `pointer` with our registered size.
    unsafe {
        let p = &mut *(pointer as *mut TransomPointer);
        let (w, h) = (p.base.width, p.base.height);
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        if w > 0 && h > 0 {
            let ok = ffi::freerdp_image_copy_from_pointer_data(
                bgra.as_mut_ptr(),
                PIXEL_FORMAT_BGRA32,
                w * 4,
                0,
                0,
                w,
                h,
                p.base.xorMaskData,
                p.base.lengthXorMask,
                p.base.andMaskData,
                p.base.lengthAndMask,
                p.base.xorBpp,
                &(*(*ctx).gdi).palette,
            );
            if ok == 0 {
                return FALSE;
            }
        }
        p.image = Box::into_raw(Box::new(PointerImage {
            size: Size::new(w, h),
            hotspot: (p.base.xPos, p.base.yPos),
            bgra: bgra.into(),
        }));
    }
    TRUE
}

unsafe extern "C" fn pointer_free(_ctx: *mut ffi::rdpContext, pointer: *mut ffi::rdpPointer) {
    // SAFETY: `image` is null or was created by Box::into_raw in pointer_new.
    unsafe {
        let p = &mut *(pointer as *mut TransomPointer);
        if !p.image.is_null() {
            drop(Box::from_raw(p.image));
            p.image = ptr::null_mut();
        }
    }
}

unsafe extern "C" fn pointer_set(
    ctx: *mut ffi::rdpContext,
    pointer: *mut ffi::rdpPointer,
) -> ffi::BOOL {
    // SAFETY: see pointer_new.
    unsafe {
        let p = &*(pointer as *const TransomPointer);
        if let (Some(state), Some(img)) = (state(ctx), p.image.as_ref()) {
            state.emit(EngineEvent::Pointer(PointerEvent::Image(img.clone())));
        }
    }
    TRUE
}

unsafe extern "C" fn pointer_set_null(ctx: *mut ffi::rdpContext) -> ffi::BOOL {
    // SAFETY: valid context.
    if let Some(state) = unsafe { state(ctx) } {
        state.emit(EngineEvent::Pointer(PointerEvent::Hidden));
    }
    TRUE
}

unsafe extern "C" fn pointer_set_default(ctx: *mut ffi::rdpContext) -> ffi::BOOL {
    // SAFETY: valid context.
    if let Some(state) = unsafe { state(ctx) } {
        state.emit(EngineEvent::Pointer(PointerEvent::Default));
    }
    TRUE
}

unsafe extern "C" fn pointer_set_position(ctx: *mut ffi::rdpContext, x: u32, y: u32) -> ffi::BOOL {
    // SAFETY: valid context.
    if let Some(state) = unsafe { state(ctx) } {
        state.emit(EngineEvent::PointerPosition { x, y });
    }
    TRUE
}

// ---- input -------------------------------------------------------------------------

/// # Safety
/// `input` must belong to a live, connected context; call on the engine thread.
unsafe fn send_input(input: *mut ffi::rdpInput, ev: InputEvent) {
    let c16 = |v: u32| v.min(u16::MAX as u32) as u16;
    // SAFETY: per the contract.
    unsafe {
        match ev {
            InputEvent::Key {
                scancode,
                extended,
                down,
            } => {
                let code = scancode as u32 | if extended { 0x100 } else { 0 };
                ffi::freerdp_input_send_keyboard_event_ex(input, down as ffi::BOOL, FALSE, code);
            }
            InputEvent::Pause => {
                ffi::freerdp_input_send_keyboard_pause_event(input);
            }
            InputEvent::Unicode { code_unit, down } => {
                let flags = if down {
                    0
                } else {
                    ffi::KBD_FLAGS_RELEASE as u16
                };
                ffi::freerdp_input_send_unicode_keyboard_event(input, flags, code_unit);
            }
            InputEvent::MouseMove { x, y } => {
                ffi::freerdp_input_send_mouse_event(
                    input,
                    ffi::PTR_FLAGS_MOVE as u16,
                    c16(x),
                    c16(y),
                );
            }
            InputEvent::MouseButton { button, down, x, y } => {
                let down_flag = |f: u32| if down { f } else { 0 };
                match button {
                    MouseButton::Left | MouseButton::Right | MouseButton::Middle => {
                        let b = match button {
                            MouseButton::Left => ffi::PTR_FLAGS_BUTTON1,
                            MouseButton::Right => ffi::PTR_FLAGS_BUTTON2,
                            _ => ffi::PTR_FLAGS_BUTTON3,
                        };
                        let flags = (b | down_flag(ffi::PTR_FLAGS_DOWN)) as u16;
                        ffi::freerdp_input_send_mouse_event(input, flags, c16(x), c16(y));
                    }
                    MouseButton::Back | MouseButton::Forward => {
                        let b = if button == MouseButton::Back {
                            ffi::PTR_XFLAGS_BUTTON1
                        } else {
                            ffi::PTR_XFLAGS_BUTTON2
                        };
                        let flags = (b | down_flag(ffi::PTR_XFLAGS_DOWN)) as u16;
                        ffi::freerdp_input_send_extended_mouse_event(input, flags, c16(x), c16(y));
                    }
                }
            }
            InputEvent::Wheel { delta, x, y } | InputEvent::HWheel { delta, x, y } => {
                if delta == 0 {
                    return;
                }
                let axis = if matches!(ev, InputEvent::Wheel { .. }) {
                    ffi::PTR_FLAGS_WHEEL
                } else {
                    ffi::PTR_FLAGS_HWHEEL
                };
                // 9-bit two's complement rotation; bit 8 is PTR_FLAGS_WHEEL_NEGATIVE.
                let rotation = (delta.clamp(-255, 255) as u16 as u32) & 0x1FF;
                ffi::freerdp_input_send_mouse_event(
                    input,
                    (axis | rotation) as u16,
                    c16(x),
                    c16(y),
                );
            }
            InputEvent::SyncLocks {
                caps,
                num,
                scroll,
                kana,
            } => {
                let flags =
                    (scroll as u32) | (num as u32) << 1 | (caps as u32) << 2 | (kana as u32) << 3;
                ffi::freerdp_input_send_synchronize_event(input, flags);
            }
        }
    }
}

/// # Safety
/// As for [`send_input`].
unsafe fn send_ctrl_alt_del(input: *mut ffi::rdpInput) {
    const CTRL: (u8, bool) = (0x1D, false);
    const ALT: (u8, bool) = (0x38, false);
    const DEL: (u8, bool) = (0x53, true);
    for (down, keys) in [(true, [CTRL, ALT, DEL]), (false, [DEL, ALT, CTRL])] {
        for (scancode, extended) in keys {
            // SAFETY: per the contract.
            unsafe {
                send_input(
                    input,
                    InputEvent::Key {
                        scancode,
                        extended,
                        down,
                    },
                )
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_devices_go_by_id_or_by_address() {
        use transom_view_core::devices::UsbSelector;
        let selectors = [
            UsbSelector::VidPid {
                vid: 0x0bda,
                pid: 0x8153,
            },
            UsbSelector::VidPid { vid: 1, pid: 0xabc },
        ];
        let all = |_, _| true;
        assert_eq!(
            urbdrc_devices(&selectors, &UsbSharing::ById, &all).as_deref(),
            Some("id:0bda:8153#0001:0abc")
        );
        // Addresses in hex, as FreeRDP reads them.
        let attached = FreeRdpEngine::new("/cfg").with_usb_addresses([(1, 10), (3, 127)]);
        assert_eq!(
            urbdrc_devices(&selectors, &attached.usb, &all).as_deref(),
            Some("addr:1:a#3:7f")
        );
        // One unplugged since: left out; all of them: no channel.
        let gone = |bus, _| bus != 1;
        assert_eq!(
            urbdrc_devices(&selectors, &attached.usb, &gone).as_deref(),
            Some("addr:3:7f")
        );
        assert_eq!(
            urbdrc_devices(&selectors, &attached.usb, &|_, _| false),
            None
        );
        // None attached: no channel; no selectors: none either way.
        let none = FreeRdpEngine::new("/cfg").with_usb_addresses([]);
        assert_eq!(urbdrc_devices(&selectors, &none.usb, &all), None);
        assert_eq!(urbdrc_devices(&[], &UsbSharing::ById, &all), None);
        assert_eq!(urbdrc_devices(&[], &attached.usb, &all), None);
    }

    #[test]
    fn redirections_past_the_limit_are_refused() {
        let count = AtomicU32::new(0);
        for _ in 0..MAX_REDIRECTIONS {
            assert_eq!(count_redirection(&count), Ok(()));
        }
        let refused = Err("the server redirected the connection more than 5 times".into());
        assert_eq!(count_redirection(&count), refused);
        // However long the server keeps trying (FreeRDP stops at the first refusal).
        assert_eq!(count_redirection(&count), refused);
        // A new connection has a new count.
        assert_eq!(count_redirection(&AtomicU32::new(0)), Ok(()));
    }

    #[test]
    fn passwords_go_once_freerdp_is_done_with_them() {
        use Password::{Gateway, Server};
        assert_eq!(done_with(ffi::CONNECTION_STATE_INITIAL), []);
        // About to open the gateway tunnel; the earlier attempt's server password is
        // cleared separately.
        assert_eq!(done_with(ffi::CONNECTION_STATE_NEGO), []);
        // Past negotiation: the tunnel is up, the server not signed in to yet (the
        // Client Info PDU carries the password without NLA).
        for state in [
            ffi::CONNECTION_STATE_NLA,
            ffi::CONNECTION_STATE_AAD,
            ffi::CONNECTION_STATE_MCS_CREATE_REQUEST,
            ffi::CONNECTION_STATE_SECURE_SETTINGS_EXCHANGE,
            ffi::CONNECTION_STATE_LICENSING,
            ffi::CONNECTION_STATE_CAPABILITIES_EXCHANGE_DEMAND_ACTIVE,
            ffi::CONNECTION_STATE_CAPABILITIES_EXCHANGE_CONFIRM_ACTIVE,
        ] {
            assert_eq!(done_with(state), [Gateway], "{state}");
        }
        // Capabilities confirmed: signed in, whether or not the server lets the
        // finalization reach ACTIVE.
        for state in [
            ffi::CONNECTION_STATE_FINALIZATION_SYNC,
            ffi::CONNECTION_STATE_FINALIZATION_FONT_LIST,
            ffi::CONNECTION_STATE_FINALIZATION_CLIENT_FONT_MAP,
            ffi::CONNECTION_STATE_ACTIVE,
        ] {
            assert_eq!(done_with(state), [Server, Gateway], "{state}");
        }
    }

    /// A FreeRDP context of our own, never connected, freed on drop.
    struct Context(*mut ffi::freerdp);

    impl Context {
        fn new() -> Self {
            // SAFETY: plain constructors; the instance is checked before its context
            // is made, and owned by the returned value from here on.
            unsafe {
                let instance = ffi::freerdp_new();
                assert!(!instance.is_null());
                let c = Context(instance);
                assert_ne!(ffi::freerdp_context_new(instance), 0);
                c
            }
        }

        fn ctx(&self) -> *mut ffi::rdpContext {
            // SAFETY: `new` made the context.
            unsafe { (*self.0).context }
        }

        /// `None`: null (not empty).
        fn get(&self, key: ffi::FreeRDP_Settings_Keys_String) -> Option<String> {
            // SAFETY: the context's live settings; a string setting is null or
            // NUL-terminated, and copied here before anything changes it.
            unsafe {
                let v = ffi::freerdp_settings_get_string((*self.ctx()).settings, key);
                (!v.is_null()).then(|| CStr::from_ptr(v).to_string_lossy().into_owned())
            }
        }

        fn set(&self, key: ffi::FreeRDP_Settings_Keys_String, v: &CStr) {
            // SAFETY: as for `get`; FreeRDP copies `v`.
            let ok = unsafe {
                ffi::freerdp_settings_set_string((*self.ctx()).settings, key, v.as_ptr())
            };
            assert_ne!(ok, 0);
        }

        /// Copy the settings' credentials into FreeRDP's copy, as it does once
        /// `authenticate_ex` gives them.
        fn persist(&self) {
            // SAFETY: the live context.
            assert_ne!(unsafe { ffi::freerdp_persist_credentials(self.ctx()) }, 0);
        }

        /// Start the settings again from FreeRDP's copy, as a redirection does.
        fn reset(&self) {
            // SAFETY: the live instance; FreeRDP replaces the context's settings.
            assert_ne!(unsafe { ffi::freerdp_context_reset(self.0) }, 0);
        }

        fn forget(&self, which: &[Password], backup: bool) -> Vec<Password> {
            // SAFETY: the live context, on this thread.
            unsafe { forget(self.ctx(), which, backup) }.expect("FreeRDP cleared them")
        }
    }

    impl Drop for Context {
        fn drop(&mut self) {
            // SAFETY: made by `new`, and nothing uses it after this.
            unsafe {
                ffi::freerdp_context_free(self.0);
                ffi::freerdp_free(self.0);
            }
        }
    }

    #[test]
    fn passwords_are_cleared_from_freerdps_settings_and_its_copy() {
        use Password::{Gateway, Server};
        let c = Context::new();
        c.set(ffi::FreeRDP_Username, c"alice");
        c.set(ffi::FreeRDP_Password, c"server secret");
        c.set(ffi::FreeRDP_GatewayUsername, c"alice");
        c.set(ffi::FreeRDP_GatewayPassword, c"gateway secret");
        c.persist();

        // The settings alone: the copy brings the password back.
        assert_eq!(c.forget(&[Server], false), [Server]);
        assert_eq!(c.get(ffi::FreeRDP_Password), None);
        c.reset();
        assert_eq!(
            c.get(ffi::FreeRDP_Password).as_deref(),
            Some("server secret")
        );

        // Both, with the copy: gone after a reset too; the user names stay.
        assert_eq!(c.forget(&[Server, Gateway], true), [Server, Gateway]);
        assert_eq!(c.get(ffi::FreeRDP_Password), None);
        assert_eq!(c.get(ffi::FreeRDP_GatewayPassword), None);
        c.reset();
        assert_eq!(c.get(ffi::FreeRDP_Password), None);
        assert_eq!(c.get(ffi::FreeRDP_GatewayPassword), None);
        assert_eq!(c.get(ffi::FreeRDP_Username).as_deref(), Some("alice"));
        assert_eq!(
            c.get(ffi::FreeRDP_GatewayUsername).as_deref(),
            Some("alice")
        );
        assert_eq!(c.forget(&[Server, Gateway], true), []);
    }

    #[test]
    fn the_kerberos_empty_password_stays() {
        use Password::{Gateway, Server};
        let c = Context::new();
        c.set(ffi::FreeRDP_Username, c"alice");
        c.set(ffi::FreeRDP_Password, c"");
        c.set(ffi::FreeRDP_GatewayUsername, c"alice");
        c.set(ffi::FreeRDP_GatewayPassword, c"gateway secret");
        // Nothing to give away: kept for FreeRDP's own retry.
        assert_eq!(c.forget(&[Server, Gateway], true), [Gateway]);
        assert_eq!(c.get(ffi::FreeRDP_Password).as_deref(), Some(""));
        assert_eq!(c.get(ffi::FreeRDP_GatewayPassword), None);
        // But not put in the copy, which never had it: a redirection asks
        // `authenticate_ex`, as before.
        c.reset();
        assert_eq!(c.get(ffi::FreeRDP_Password), None);
        assert_eq!(c.get(ffi::FreeRDP_GatewayPassword), None);
    }

    #[test]
    fn the_gateway_gets_the_credentials_the_session_has() {
        use transom_view_core::secrecy::SecretString;
        let creds = |u: &str, p: &str| Credentials {
            username: u.into(),
            domain: Some("CORP".into()),
            password: SecretString::from(p.to_string()),
        };
        let user = |c: Option<Credentials>| {
            c.map(|c| (c.username, c.password.expose_secret().to_string()))
        };
        let pair = |u: &str, p: &str| Some((u.to_string(), p.to_string()));
        let mut gw = GatewayConfig {
            host: "gw.example".into(),
            port: GatewayConfig::DEFAULT_PORT,
            username: Some("gwuser".into()),
            domain: None,
            password: Some(SecretString::from("configured".to_string())),
            same_credentials: false,
        };
        let session = || Some(creds("alice", "server"));
        // Its own: what the user entered for it, else the configured ones.
        assert_eq!(
            user(known_gateway_credentials(&gw, session(), None)),
            pair("gwuser", "configured")
        );
        assert_eq!(
            user(known_gateway_credentials(
                &gw,
                session(),
                Some(creds("bob", "typed"))
            )),
            pair("bob", "typed")
        );
        gw.password = None;
        assert_eq!(user(known_gateway_credentials(&gw, session(), None)), None);
        // Shared: the session's, never the gateway's own.
        gw.same_credentials = true;
        gw.password = Some(SecretString::from("configured".to_string()));
        assert_eq!(
            user(known_gateway_credentials(&gw, session(), None)),
            pair("alice", "server")
        );
        assert_eq!(
            user(known_gateway_credentials(
                &gw,
                None,
                Some(creds("bob", "x"))
            )),
            None
        );
        // FreeRDP needs a user name: without one, it asks (Kerberos, or the user).
        assert_eq!(
            user(known_gateway_credentials(
                &gw,
                Some(creds("", "server")),
                None
            )),
            None
        );
    }

    #[test]
    fn freerdp_older_than_3_33_1_is_refused() {
        // 3.15 to 3.32 race a desktop resize against painting (use-after-free).
        for old in [(3, 15, 0), (3, 32, 2), (3, 33, 0), (2, 99, 99)] {
            assert!(!version_supported(old), "{old:?}");
        }
        for ok in [(3, 33, 1), (3, 34, 0), (3, 34, 2), (4, 0, 0)] {
            assert!(version_supported(ok), "{ok:?}");
        }
        // The library this was built and linked against passed build.rs's check.
        assert!(
            FreeRdpEngine::freerdp_supported(),
            "{}",
            FreeRdpEngine::freerdp_version()
        );
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn a_gateway_message_is_decoded_and_cleaned() {
        let mut m = utf16le("Terms of use\r\n\r\nOnly \u{202E}authorised use.\u{200B}\r\n");
        assert_eq!(gateway_text(&m), "Terms of use\n\nOnly authorised use.");
        // Up to a NUL terminator, as FreeRDP's own clients read it; an odd last byte
        // and invalid UTF-16 (a lone surrogate) don't get through as themselves.
        m.extend_from_slice(&[0, 0]);
        m.extend(utf16le("hidden"));
        assert_eq!(gateway_text(&m), "Terms of use\n\nOnly authorised use.");
        let mut odd = utf16le("ok\u{1F600}");
        odd.push(b'x');
        assert_eq!(gateway_text(&odd), "ok\u{1F600}");
        assert_eq!(gateway_text(&[0x41, 0, 0x00, 0xD8, 0x42, 0]), "A\u{FFFD}B");
        assert_eq!(gateway_text(&[]), "");
    }

    #[test]
    fn a_gateway_message_is_bounded() {
        // As much as MS-TSGU allows is shown whole; no more than that is read.
        let full = utf16le(&"a".repeat(MAX_GATEWAY_MESSAGE_CHARS));
        assert_eq!(full.len(), MAX_GATEWAY_MESSAGE_BYTES);
        assert_eq!(gateway_text(&full).len(), MAX_GATEWAY_MESSAGE_CHARS);
        let over = utf16le(&"b".repeat(MAX_GATEWAY_MESSAGE_CHARS * 3));
        assert_eq!(gateway_text(&over).len(), MAX_GATEWAY_MESSAGE_CHARS);
    }

    #[test]
    fn gateway_notices_on_screen_are_bounded() {
        let mut shown = Vec::new();
        let mut dialogs = Vec::new();
        for _ in 0..MAX_GATEWAY_NOTICES {
            assert!(notice_slot(&mut shown));
            let (tx, rx) = mpsc::sync_channel(1);
            shown.push(rx);
            dialogs.push(tx);
        }
        assert!(!notice_slot(&mut shown), "a gateway can't stack dialogs");
        // One closed without an answer, one answered: room for two more.
        drop(dialogs.remove(0));
        dialogs.remove(0).send(true).unwrap();
        assert!(notice_slot(&mut shown));
        assert_eq!(shown.len(), MAX_GATEWAY_NOTICES - 2);
    }

    #[test]
    fn settings_ask_for_what_the_security_mode_allows_and_nothing_transom_cant_ask() {
        use transom_view_core::config::{AudioMode, ClipboardMode};
        use transom_view_core::geometry::{FitMode, LogicalSize, ScaleMode, desktop_request};
        let dir = std::env::temp_dir().join(format!("transom-settings-{}", std::process::id()));
        let config = |security| SessionConfig {
            host: "example.test".into(),
            port: 3389,
            username: None,
            domain: None,
            password: None,
            security,
            cert_policy: CertPolicy::Verify,
            scale_mode: ScaleMode::MatchLocal,
            fit_mode: FitMode::Fit,
            clipboard: ClipboardMode::Off,
            audio: AudioMode::Off,
            microphone: false,
            kerberos: false,
            initial: desktop_request(ScaleMode::MatchLocal, LogicalSize::new(800.0, 600.0), 1.0),
            monitors: Vec::new(),
            gateway: None,
            video_decode: Default::default(),
            redirections: Default::default(),
        };
        // (NLA, TLS, legacy RDP, HYBRID_EX)
        for (mode, want) in [
            (SecurityMode::Negotiate, [true, true, false, true]),
            (SecurityMode::Nla, [true, false, false, true]),
            (SecurityMode::Tls, [false, true, false, false]),
            (SecurityMode::Rdp, [true, true, true, true]),
        ] {
            let c = Context::new();
            let on = |key| {
                // SAFETY: the context's live settings.
                unsafe { ffi::freerdp_settings_get_bool((*c.ctx()).settings, key) != 0 }
            };
            // On, as FreeRDP's settings-defaults-client.json can set them.
            let unasked = [
                ffi::FreeRDP_AadSecurity,
                ffi::FreeRDP_GatewayArmTransport,
                ffi::FreeRDP_SmartcardLogon,
            ];
            for key in unasked {
                // SAFETY: as above.
                let ok = unsafe { ffi::freerdp_settings_set_bool((*c.ctx()).settings, key, TRUE) };
                assert_ne!(ok, 0);
            }
            // SAFETY: a live context of our own.
            unsafe {
                apply_settings(
                    c.ctx(),
                    &config(mode),
                    &UsbSharing::default(),
                    dir.to_str().unwrap(),
                )
            }
            .unwrap();
            let got = [
                ffi::FreeRDP_NlaSecurity,
                ffi::FreeRDP_TlsSecurity,
                ffi::FreeRDP_RdpSecurity,
                ffi::FreeRDP_ExtSecurity,
            ]
            .map(on);
            assert_eq!(got, want, "{mode:?}");
            for key in unasked {
                assert!(!on(key), "{mode:?}: setting {key}");
            }
        }
    }
}
