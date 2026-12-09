// SPDX-License-Identifier: GPL-3.0-or-later
//! Transom: a focused, HiDPI-correct RDP client.
// No console window behind the app on Windows (release builds).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod dev;
mod devices_ui;
mod dialogs;
mod secrets;
mod session;
mod window;

fn main() -> gtk::glib::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                "transom=info,transom_view=info,transom_view_freerdp=info".into()
            }),
        )
        .with_writer(std::io::stderr)
        .init();
    #[cfg(unix)]
    disable_core_dumps();
    // Before GTK or FreeRDP load any DLL.
    transom_view_freerdp::restrict_dll_search();
    app::run()
}

/// No core dumps: one would hold the session's password, and whatever else was in
/// memory, in a file (or systemd-coredump's store) that outlives the session.
/// `TRANSOM_CORE_DUMPS=1` keeps them, for debugging a crash. Only the soft limit is
/// lowered, so programs Transom starts can raise it again.
#[cfg(unix)]
fn disable_core_dumps() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    if std::env::var_os("TRANSOM_CORE_DUMPS").is_some_and(|v| v == "1") {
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
