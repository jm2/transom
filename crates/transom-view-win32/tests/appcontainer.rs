// SPDX-License-Identifier: Apache-2.0
//! The engine helper's sandbox (ADR 0010): a copy of this program, in an AppContainer
//! started as the helper is, tries what the helper must not be able to do. Its own
//! `main`, since it starts itself: `--sandbox-selftest` runs the probes.
//!
//! The copy, and the DLLs it needs, go to a temporary folder that ALL APPLICATION
//! PACKAGES may read, as Program Files is: an AppContainer can't read the build folder
//! or MSYS2's.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::ffi::OsString;
    use std::process::ExitCode;

    use transom_view_win32::selftest;

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--sandbox-selftest") {
        return selftest::probe(&args[1..]);
    }
    let run = || -> std::io::Result<bool> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "transom-appcontainer-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir(&dir)?;
        let result = (|| {
            let exe = selftest::copy_with_libraries(&std::env::current_exe()?, &dir)?;
            selftest::grant_app_packages_read(&dir)?;
            selftest::check(
                &exe,
                &["--sandbox-selftest".as_ref()],
                &format!("io.github.jm2.Transom.Engine.Test.{}", std::process::id()),
            )
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    };
    match run() {
        Ok(true) => {
            println!("the sandbox refused what it must");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!(
                "the sandbox let through what it must refuse, or refused what it must allow (above)"
            );
            ExitCode::FAILURE
        }
        Err(e) => {
            println!("the sandbox check didn't run: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() {}
