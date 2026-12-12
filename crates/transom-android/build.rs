// SPDX-License-Identifier: GPL-3.0-or-later
//! Generate bindings to JNI, from the Android NDK's header.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("jni.rs");
    bindgen::Builder::default()
        .header_contents("jni-wrapper.h", "#include <jni.h>")
        .allowlist_type("JNIEnv|JavaVM|jvalue")
        .allowlist_var("JNI_(OK|EDETACHED|VERSION_1_6)")
        .layout_tests(false)
        .generate()
        .expect("bindgen failed on the NDK's jni.h: build with scripts/build-android.sh")
        .write_to_file(out)
        .expect("writing bindings");
}
