// SPDX-License-Identifier: Apache-2.0
//! Copy crates/transom-view/examples/transom-view-demo.rs into OUT_DIR with a few
//! changes, so the demo builds for Android without being edited: its inner doc
//! comments are dropped (the copy is include!d); its one `std::env::args()`
//! becomes `crate::android_args()`, because GTK's Android runtime passes no
//! arguments; and its fixed `audio`/`microphone` settings come from
//! `crate::android_audio()`/`crate::android_microphone()` (see src/main.rs).
use std::{env, fs, path::PathBuf};

const AUDIO: &str = "audio: transom_view::core::config::AudioMode::Off,";
const MIC: &str = "microphone: false,";

fn main() {
    let src = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap())
        .join("../../../../crates/transom-view/examples/transom-view-demo.rs");
    println!("cargo:rerun-if-changed={}", src.display());
    let text = fs::read_to_string(&src).unwrap();
    let call = "std::env::args().skip(1)";
    assert_eq!(text.matches(call).count(), 1, "the demo's argument parsing changed");
    assert!(text.contains(AUDIO) && text.contains(MIC), "the demo's audio settings changed");
    let body: String = text
        .lines()
        .filter(|l| !l.starts_with("//!"))
        .map(|l| format!("{l}\n"))
        .collect::<String>()
        .replace(call, "crate::android_args().into_iter()")
        .replace(AUDIO, "audio: crate::android_audio(),")
        .replace(MIC, "microphone: crate::android_microphone(),");
    fs::write(PathBuf::from(env::var("OUT_DIR").unwrap()).join("demo.rs"), body).unwrap();
}
