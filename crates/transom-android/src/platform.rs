// SPDX-License-Identifier: GPL-3.0-or-later
//! The methods of `io.github.jm2.transom.Platform`, and the events it sends.

use std::ffi::c_int;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::jni::{self, Env, JNIEnv, jbyteArray, jclass, jint, jvalue, with_env};

/// Something Android asks Transom to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Another app opened this `rdp://` link.
    Link(String),
    /// Another app opened this file. `content` is at most one byte longer than an
    /// `.rdp` file may be.
    File { name: String, content: Vec<u8> },
    /// Disconnect every session (from the notification).
    Disconnect,
}

#[allow(missing_debug_implementations)] // holds a closure
struct Events {
    handler: Option<Box<dyn Fn(Event) + Send>>,
    /// What came before there was a handler: Android starts the app for a link.
    waiting: Vec<Event>,
}
static EVENTS: Mutex<Events> = Mutex::new(Events {
    handler: None,
    waiting: Vec::new(),
});

fn events() -> MutexGuard<'static, Events> {
    EVENTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Call `f` for every [`Event`], on whatever thread it comes.
pub fn on_event(f: impl Fn(Event) + Send + 'static) {
    let mut events = events();
    events.waiting.drain(..).for_each(&f);
    events.handler = Some(Box::new(f));
}

// ---- called from Java ---------------------------------------------------------------

/// `Platform.init()`: called once, before GTK starts `main`.
// SAFETY: only Java's Platform has a name for this symbol.
#[unsafe(no_mangle)]
extern "system" fn Java_io_github_jm2_transom_Platform_init(env: *mut JNIEnv, class: jclass) {
    // SAFETY: Java calls this with its environment and the Platform class.
    unsafe { jni::init(env, class) };
}

/// `Platform.event(int, byte[], byte[])`, on any thread.
// SAFETY: as above.
#[unsafe(no_mangle)]
extern "system" fn Java_io_github_jm2_transom_Platform_event(
    env: *mut JNIEnv,
    _class: jclass,
    kind: jint,
    text: jbyteArray,
    data: jbyteArray,
) {
    // SAFETY: Java calls this with its environment and two references to byte[] (or
    // null), all valid until this returns.
    let (text, content) = unsafe {
        let env = Env::from_native(env);
        (env.bytes(text), env.bytes(data))
    };
    let text = String::from_utf8_lossy(&text).into_owned();
    let event = match kind {
        0 => Event::Link(text),
        1 => Event::File {
            name: text,
            content,
        },
        2 => Event::Disconnect,
        _ => return,
    };
    let mut events = events();
    match &events.handler {
        Some(f) => f(event),
        None => events.waiting.push(event),
    }
}

// ---- calls into Java ----------------------------------------------------------------

/// How many sessions are running. While there are any, Android keeps the process and its
/// network, and shows a notification.
pub fn set_sessions(count: usize) {
    let count = jint::try_from(count).unwrap_or(jint::MAX);
    // SAFETY: the signature names one int, and the method returns nothing.
    with_env(|e| unsafe { e.call(c"setSessions", c"(I)V", &[jvalue { i: count }]) });
}

/// Make the window fill the screen when it's a window on a desktop, or put it back.
/// GTK's own fullscreen only hides the system bars.
pub fn set_fullscreen(on: bool) {
    // SAFETY: the signature names one boolean, and the method returns nothing.
    with_env(|e| unsafe { e.call(c"setFullscreen", c"(Z)V", &[jvalue { z: on.into() }]) });
}

/// Get the keys Android keeps for itself (the launcher key, Alt+Tab) while the window
/// has focus. Needs Android 17; does nothing before.
pub fn capture_keyboard(on: bool) {
    // SAFETY: the signature names one boolean, and the method returns nothing.
    with_env(|e| unsafe { e.call(c"captureKeyboard", c"(Z)V", &[jvalue { z: on.into() }]) });
}

/// Ask the user to let Transom use the microphone, unless they already have.
pub fn ask_for_microphone() {
    // SAFETY: the signature names no arguments, and the method returns nothing.
    with_env(|e| unsafe { e.call(c"askForMicrophone", c"()V", &[]) });
}

/// Put the window behind the others, as Back does on an app's first page.
pub fn move_to_back() {
    // SAFETY: the signature names no arguments, and the method returns nothing.
    with_env(|e| unsafe { e.call(c"moveToBack", c"()V", &[]) });
}

/// The scan code (`KEY_*` in `linux/input-event-codes.h`) of the GDK key event with this
/// key code and time; `None` for keys that aren't on a keyboard (an on-screen one).
pub fn scan_code(keycode: u32, time: u32) -> Option<u32> {
    let args = [keycode, time].map(|v| jvalue { i: v.cast_signed() });
    // SAFETY: the signature names two ints, and the method returns an int.
    with_env(|e| unsafe { e.call_int(c"scanCode", c"(II)I", &args) })?
        .ok()
        .and_then(|code| u32::try_from(code).ok())
        .filter(|&code| code != 0)
}

const FAILED: &str = "Android's Keystore failed (the log says how)";

/// The password saved for `id`. Blocks, like the next two.
pub fn lookup_password(id: &str) -> Result<Option<String>, String> {
    let found = with_env(|e| {
        let id = e.new_bytes(id.as_bytes())?;
        // SAFETY: the signature names one byte[], and the method returns a byte[].
        unsafe { e.call_bytes(c"lookupPassword", c"([B)[B", &[id]) }
    });
    match found {
        Some(Ok(p)) => p
            .map(|p| String::from_utf8(p).map_err(|_| FAILED.into()))
            .transpose(),
        _ => Err(FAILED.into()),
    }
}

/// Save a password, encrypted with a key in Android's Keystore, or forget it (`None`).
pub fn store_password(id: &str, password: Option<&str>) -> Result<(), String> {
    let stored = with_env(|e| {
        let id = e.new_bytes(id.as_bytes())?;
        let password = match password {
            Some(p) => e.new_bytes(p.as_bytes())?,
            None => jvalue {
                l: std::ptr::null_mut(),
            },
        };
        // SAFETY: the signature names two byte[] (one may be null), and the method
        // returns nothing.
        unsafe { e.call(c"storePassword", c"([B[B)V", &[id, password]) }
    });
    match stored {
        Some(Ok(())) => Ok(()),
        _ => Err(FAILED.into()),
    }
}

// SAFETY: matches fontconfig's `FcBool FcInit(void)`, which has no preconditions and may
// be called from any thread.
#[link(name = "fontconfig")]
unsafe extern "C" {
    safe fn FcInit() -> c_int;
}

// SAFETY: matches the C library's `void _exit(int)`, which any thread may call.
unsafe extern "C" {
    safe fn _exit(status: c_int);
}

/// End the process when the app is done. Returning from `main` would do it through
/// `exit()`, which takes down what Android's drawing threads still use: a crash.
pub fn exit() {
    _exit(0)
}

/// Read the system's fonts. The first time takes seconds: before the main loop runs,
/// Android waits for it without complaining that the app doesn't respond.
pub fn init_fonts() {
    if FcInit() == 0 {
        tracing::warn!("fontconfig couldn't start");
    }
}
