// SPDX-License-Identifier: GPL-3.0-or-later
//! Transom: a focused, HiDPI-correct RDP client.
// No console window behind the app on Windows (release builds).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod dev;
mod devices_ui;
mod dialogs;
mod engine;
mod secrets;
mod session;
mod window;

fn main() -> gtk::glib::ExitCode {
    let log = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "transom=info,transom_view=info,transom_view_freerdp=info".into()),
    );
    #[cfg(not(target_os = "android"))]
    log.with_writer(std::io::stderr).init();
    #[cfg(target_os = "android")]
    {
        log.with_ansi(false).with_writer(|| SystemLog).init();
        std::panic::set_hook(Box::new(|panic| tracing::error!("{panic}")));
        transom_android::init_fonts();
    }
    #[cfg(any(unix, windows))]
    disable_core_dumps();
    // Before GTK or FreeRDP load any DLL.
    transom_view_freerdp::restrict_dll_search();
    let status = app::run();
    #[cfg(target_os = "android")]
    transom_android::exit();
    status
}

/// An Android app has no stderr, but GTK sends what GLib prints there to the system log.
#[cfg(target_os = "android")]
struct SystemLog;

#[cfg(target_os = "android")]
impl std::io::Write for SystemLog {
    fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
        gtk::glib::g_printerr!("{}", String::from_utf8_lossy(text));
        Ok(text.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `TRANSOM_CORE_DUMPS=1` keeps core dumps (and on Windows, error reports), for
/// debugging a crash.
#[cfg(any(unix, windows))]
fn core_dumps_wanted() -> bool {
    std::env::var_os("TRANSOM_CORE_DUMPS").is_some_and(|v| v == "1")
}

/// No core dumps: one would hold the session's password, and whatever else was in
/// memory, in a file (or systemd-coredump's store) that outlives the session. Only the
/// soft limit is lowered, so programs Transom starts can raise it again.
#[cfg(unix)]
fn disable_core_dumps() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    if core_dumps_wanted() {
        return;
    }
    let limit = Rlimit {
        current: Some(0),
        maximum: getrlimit(Resource::Core).maximum,
    };
    if let Err(e) = setrlimit(Resource::Core, limit) {
        tracing::warn!("couldn't turn off core dumps: {e}");
    }
}

/// No Windows Error Reporting dumps, for the same reason. This sets the process's error
/// mode, which ends with the process and which programs Transom starts inherit (and
/// can change), rather than excluding transom.exe in the registry, which would outlast
/// it: see [`transom_view_win32::disable_error_reporting`].
#[cfg(windows)]
fn disable_core_dumps() {
    if core_dumps_wanted() {
        return;
    }
    if let Err(e) = transom_view_win32::disable_error_reporting() {
        tracing::warn!("couldn't turn off Windows Error Reporting: {e}");
    }
}
