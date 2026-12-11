// SPDX-License-Identifier: Apache-2.0
//! transom-view's demo for Android: the example's own source (see build.rs), with
//! its arguments read from a file instead of the command line, one per line:
//! `transom-view-demo.args` in GLib's user config directory, which GTK's runtime
//! points at the app's external files (`/sdcard/Android/data/<package>/files/etc`,
//! where `adb push` can put it). A relative path in `--password-file` is taken from
//! $HOME, which android-startup.c sets to the app's private data directory
//! (`run-as <package>` can write there).
include!(concat!(env!("OUT_DIR"), "/demo.rs"));

fn android_args() -> Vec<String> {
    let path = gtk::glib::user_config_dir().join("transom-view-demo.args");
    let home = std::env::var("HOME").unwrap_or_default();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("demo: no arguments: {}: {e}", path.display());
        String::new()
    });
    let mut out = Vec::new();
    let mut next_is_password_file = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if next_is_password_file && !line.starts_with('/') {
            out.push(format!("{home}/{line}"));
        } else {
            out.push(line.to_string());
        }
        next_is_password_file = line == "--password-file";
    }
    eprintln!("demo: {} arguments from {}", out.len(), path.display());
    out
}

/// `DEMO_AUDIO=local|remote` (from startup.env) turns on remote audio; off by default,
/// as in the desktop demo.
fn android_audio() -> transom_view::core::config::AudioMode {
    use transom_view::core::config::AudioMode;
    match std::env::var("DEMO_AUDIO").as_deref() {
        Ok("local") => AudioMode::Local,
        Ok("remote") => AudioMode::Remote,
        _ => AudioMode::Off,
    }
}

/// `DEMO_MICROPHONE=1` redirects the microphone (needs RECORD_AUDIO granted).
fn android_microphone() -> bool {
    std::env::var("DEMO_MICROPHONE").is_ok_and(|v| v == "1")
}
