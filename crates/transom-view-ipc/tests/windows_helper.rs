// SPDX-License-Identifier: Apache-2.0
//! Windows: [`HelperEngine`] against a helper started as Transom starts
//! `transom-engine` (ADR 0010): in an AppContainer slot, in a job, over two inherited
//! pipes. This program is that helper too: started with `--ipc`, it runs a scripted
//! session, chosen by the session's host name (and, for the scripts that break the
//! protocol, by its own file name). Its own `main`, since it starts itself.
//!
//! The copy that runs as the helper, and the DLLs it needs, go to a temporary folder
//! that ALL APPLICATION PACKAGES may read, as Program Files is.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == "--ipc") {
        let raw = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_stem().map(|s| s == "raw-helper"))
            .unwrap_or(false);
        return if raw {
            helper::raw_main(&args[1..])
        } else {
            helper::main(&args[1..])
        };
    }
    ui::main()
}

#[cfg(not(windows))]
fn main() {}

/// A session with only what these tests need.
#[cfg(windows)]
fn config(host: &str) -> transom_view_core::config::SessionConfig {
    use transom_view_core::geometry::{DesktopRequest, ScaleFactors, Size};
    transom_view_core::config::SessionConfig {
        host: host.into(),
        port: 3389,
        username: Some("ana".into()),
        domain: None,
        password: None,
        security: Default::default(),
        cert_policy: Default::default(),
        scale_mode: Default::default(),
        fit_mode: Default::default(),
        clipboard: Default::default(),
        audio: Default::default(),
        microphone: false,
        kerberos: false,
        initial: DesktopRequest {
            size: Size::new(64, 48),
            scale: ScaleFactors::UNSCALED,
        },
        monitors: Vec::new(),
        gateway: None,
        video_decode: Default::default(),
        redirections: Default::default(),
    }
}

/// The helper's side, in the AppContainer.
#[cfg(windows)]
mod helper {
    use std::ffi::OsString;
    use std::io::{Read, Write};
    use std::process::ExitCode;
    use std::sync::{Arc, mpsc};
    use std::thread;

    use transom_view_core::config::SessionConfig;
    use transom_view_core::engine::{
        DisconnectReason, EngineCommand, EngineError, EngineEvent, EngineHandle, EventSink,
        Finished, RdpEngine, Rect, SharedFrame, Waker,
    };
    use transom_view_core::geometry::{ScaleFactors, Size};
    use transom_view_ipc::helper::Connection;
    use transom_view_ipc::io::FrameReader;
    use transom_view_ipc::pipe::Stream;
    use transom_view_ipc::wire::{self, BUILD, Direction, FromHelper, PROTOCOL, ToHelper};
    use transom_view_win32::sandbox;

    #[derive(Debug)]
    struct NoWaker;

    impl Waker for NoWaker {
        fn wake(&self) {}
    }

    /// Says where it runs, draws a 64×48 frame, and disconnects when asked.
    struct TestEngine;

    impl RdpEngine for TestEngine {
        fn connect(&self, _: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
            let (tx, rx) = mpsc::channel();
            let finished = Finished::new();
            let guard = finished.guard();
            thread::spawn(move || {
                let _g = guard;
                let contained = sandbox::is_app_container().unwrap_or(false);
                let home =
                    std::env::var_os("USERPROFILE").is_some_and(|h| std::fs::read_dir(h).is_ok());
                sink(EngineEvent::Notice(format!(
                    "container={contained} home={home}"
                )));
                let size = Size::new(64, 48);
                let frame = SharedFrame::new(size);
                frame.lock().pixels.fill(0x7f);
                sink(EngineEvent::Connected {
                    desktop: size,
                    scale: ScaleFactors::UNSCALED,
                    frame,
                });
                sink(EngineEvent::FrameUpdate {
                    damage: vec![Rect::new(0, 0, 64, 48)],
                    video: Vec::new(),
                });
                for cmd in rx {
                    if matches!(cmd, EngineCommand::Disconnect) {
                        break;
                    }
                }
                sink(EngineEvent::Disconnected(DisconnectReason::Local));
            });
            Ok(EngineHandle::new(tx, Arc::new(NoWaker), finished))
        }
    }

    fn pipes(args: &[OsString]) -> Option<Stream> {
        let [r, w] = args else { return None };
        let value = |s: &OsString| usize::from_str_radix(s.to_str()?, 16).ok();
        let r = sandbox::inherited_pipe(value(r)?).ok()?;
        let w = sandbox::inherited_pipe(value(w)?).ok()?;
        Some(Stream::from_pipes(r, w))
    }

    /// Read the session, and answer that it started, without [`Connection`]: for the
    /// scripts that then misbehave.
    fn raw_start(stream: &Stream) -> String {
        let mut r = FrameReader::new(stream.try_clone().unwrap(), Direction::ToHelper);
        let frame = r.read_frame().unwrap().unwrap();
        let Ok(ToHelper::Start(start)) = wire::decode_to_helper(frame) else {
            panic!("not a start");
        };
        let mut out = Vec::new();
        FromHelper::Started {
            protocol: PROTOCOL,
            build: BUILD.into(),
            result: Ok(()),
        }
        .encode(&mut out)
        .unwrap();
        (&*stream).write_all(&out).unwrap();
        start.config.host
    }

    pub(super) fn main(args: &[OsString]) -> ExitCode {
        let Some(stream) = pipes(args) else {
            eprintln!("helper: no pipes in {args:?}");
            return ExitCode::from(2);
        };
        let mut conn = Connection::new(stream).unwrap();
        let start = conn.read_start().unwrap();
        match start.config.host.as_str() {
            "refuse" => {
                conn.refuse(EngineError::Init("refused by the test helper".into()))
                    .unwrap();
                ExitCode::SUCCESS
            }
            "session" => match conn.run(&TestEngine, start.config) {
                Ok(true) => ExitCode::SUCCESS,
                _ => ExitCode::FAILURE,
            },
            other => {
                eprintln!("helper: no script {other:?}");
                ExitCode::from(2)
            }
        }
    }

    /// `garbage` and `vanish`, which break the protocol: as `raw-helper.exe`.
    pub(super) fn raw_main(args: &[OsString]) -> ExitCode {
        let Some(stream) = pipes(args) else {
            return ExitCode::from(2);
        };
        match raw_start(&stream).as_str() {
            "garbage" => {
                (&stream).write_all(b"\x10\x00\x00\x00\xfejunk").unwrap();
                // Until the UI ends it.
                let mut rest = Vec::new();
                let _ = (&stream).read_to_end(&mut rest);
                ExitCode::SUCCESS
            }
            "vanish" => ExitCode::from(3),
            _ => ExitCode::from(2),
        }
    }
}

/// The UI's side.
#[cfg(windows)]
mod ui {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    use transom_view_core::engine::{
        DisconnectReason, EngineCommand, EngineError, EngineEvent, EngineHandle, RdpEngine,
    };
    use transom_view_ipc::HelperEngine;
    use transom_view_win32::selftest;

    use super::config;

    const WAIT: Duration = Duration::from_secs(30);

    fn connect(
        engine: &HelperEngine,
        host: &str,
    ) -> (Result<EngineHandle, EngineError>, Receiver<EngineEvent>) {
        let (tx, rx) = mpsc::channel();
        let r = engine.connect(config(host), Box::new(move |ev| drop(tx.send(ev))));
        (r, rx)
    }

    fn next(rx: &Receiver<EngineEvent>) -> Result<EngineEvent, String> {
        rx.recv_timeout(WAIT)
            .map_err(|_| format!("no event within {} s", WAIT.as_secs()))
    }

    fn disconnected(rx: &Receiver<EngineEvent>) -> Result<DisconnectReason, String> {
        loop {
            if let EngineEvent::Disconnected(r) = next(rx)? {
                return Ok(r);
            }
        }
    }

    /// A whole session: what the helper says of its sandbox, the frame, and a
    /// disconnect that it ends with.
    fn session(engine: &HelperEngine) -> Result<(), String> {
        let (r, rx) = connect(engine, "session");
        let handle = r.map_err(|e| format!("connect: {e}"))?;
        match next(&rx)? {
            EngineEvent::Notice(n) if n == "container=true home=false" => {}
            EngineEvent::Notice(n) => {
                return Err(format!("the helper isn't contained as it must be: {n}"));
            }
            other => return Err(format!("first {other:?}")),
        }
        let frame = match next(&rx)? {
            EngineEvent::Connected { frame, .. } => frame,
            other => return Err(format!("then {other:?}")),
        };
        match next(&rx)? {
            EngineEvent::FrameUpdate { .. } => {}
            other => return Err(format!("then {other:?}")),
        }
        if frame.lock().pixels.iter().any(|&b| b != 0x7f) {
            return Err("the frame's pixels didn't cross".into());
        }
        handle.send(EngineCommand::Disconnect);
        match disconnected(&rx)? {
            DisconnectReason::Local => {}
            other => return Err(format!("ended with {other:?}")),
        }
        if !handle.finished().wait(WAIT) {
            return Err("the session didn't finish".into());
        }
        Ok(())
    }

    fn refused(engine: &HelperEngine) -> Result<(), String> {
        match connect(engine, "refuse").0 {
            Err(EngineError::Init(m)) if m.contains("refused by the test helper") => Ok(()),
            Err(e) => Err(format!("another error: {e}")),
            Ok(_) => Err("connected".into()),
        }
    }

    fn protocol_error(engine: &HelperEngine, host: &str, want: &str) -> Result<(), String> {
        let (r, rx) = connect(engine, host);
        let handle = r.map_err(|e| format!("connect: {e}"))?;
        match disconnected(&rx)? {
            DisconnectReason::Protocol(m) if m.contains(want) => {}
            other => return Err(format!("ended with {other:?}")),
        }
        if !handle.finished().wait(WAIT) {
            return Err("the session didn't finish".into());
        }
        Ok(())
    }

    /// Each check, and how it went.
    type Results = Vec<(&'static str, Result<(), String>)>;

    fn run(dir: &Path) -> Result<Results, String> {
        let exe = selftest::copy_with_libraries(
            &std::env::current_exe().map_err(|e| e.to_string())?,
            dir,
        )
        .map_err(|e| format!("copying the helper: {e}"))?;
        // The raw scripts: the same program, told so by its name.
        let raw = dir.join("raw-helper.exe");
        std::fs::copy(&exe, &raw).map_err(|e| e.to_string())?;
        selftest::grant_app_packages_read(dir).map_err(|e| e.to_string())?;
        let engine = HelperEngine::new(dir.join("unused")).with_helper(&exe);
        let raw_engine = HelperEngine::new(dir.join("unused")).with_helper(&raw);
        let mut results = vec![
            ("a session crosses the pipes", session(&engine)),
            ("a helper's refusal is connect's error", refused(&engine)),
            (
                "garbage from the helper ends the session",
                protocol_error(&raw_engine, "garbage", "invalid message"),
            ),
            (
                "a helper that exits ends the session",
                protocol_error(&raw_engine, "vanish", "stopped unexpectedly"),
            ),
        ];
        // Two at once, in two slots.
        let both = std::thread::scope(|s| {
            let a = s.spawn(|| session(&engine));
            let b = s.spawn(|| session(&engine));
            a.join()
                .map_err(|_| "panicked".to_string())
                .and_then(|r| r)
                .and(b.join().map_err(|_| "panicked".to_string()).and_then(|r| r))
        });
        results.push(("two sessions at once", both));
        Ok(results)
    }

    pub(super) fn main() -> ExitCode {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir: PathBuf = std::env::temp_dir().join(format!(
            "transom-ipc-helper-test-{}-{nanos}",
            std::process::id()
        ));
        if let Err(e) = std::fs::create_dir(&dir) {
            println!("FAIL can't create {}: {e}", dir.display());
            return ExitCode::FAILURE;
        }
        let results = run(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let mut ok = true;
        match results {
            Ok(results) => {
                for (what, r) in results {
                    match r {
                        Ok(()) => println!("ok   {what}"),
                        Err(why) => {
                            ok = false;
                            println!("FAIL {what}: {why}");
                        }
                    }
                }
            }
            Err(why) => {
                ok = false;
                println!("FAIL the helper couldn't be set up: {why}");
            }
        }
        if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}
