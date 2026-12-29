// SPDX-License-Identifier: Apache-2.0
//! Both sides of the protocol in one process: the UI side (`connect_over`) against
//! the helper side ([`crate::helper::Connection`]) running a fake engine, or against a
//! scripted "helper" that misbehaves.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use transom_view_core::config::{CertPolicy, SecurityMode, SessionConfig};
use transom_view_core::engine::{
    AuthKind, AuthRequest, CertDecision, CertPrompt, Credentials, DisconnectReason, EngineCommand,
    EngineError, EngineEvent, EngineHandle, EventSink, Finished, InputEvent, RdpEngine, Rect,
    SharedFrame, Waker,
};
use transom_view_core::geometry::{DesktopRequest, ScaleFactors, Size};
use transom_view_core::trust::CertInfo;

use super::*;
use crate::helper::Connection;
use crate::wire::{BUILD, FromHelper, PROTOCOL, ToHelper};

const WAIT: Duration = Duration::from_secs(10);

fn config(host: &str) -> SessionConfig {
    SessionConfig {
        host: host.into(),
        port: 3389,
        username: Some("ana".into()),
        domain: None,
        password: Some(SecretString::from("pw".to_string())),
        security: SecurityMode::Negotiate,
        cert_policy: CertPolicy::Verify,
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

/// The colour of pixel (x, y) in the fake engine's picture.
fn pattern(x: u32, y: u32) -> [u8; 4] {
    [x as u8, y as u8, (x ^ y) as u8, 0xff]
}

#[derive(Debug)]
struct NoWaker;

impl Waker for NoWaker {
    fn wake(&self) {}
}

/// An engine that connects to nothing: it draws a pattern into a 64×48 frame, asks for
/// credentials and a certificate decision, then paints a white pixel where each mouse
/// move goes, and records the commands it gets.
#[derive(Debug, Clone, Default)]
struct FakeEngine {
    commands: Arc<Mutex<Vec<String>>>,
}

impl RdpEngine for FakeEngine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        if config.host == "bad host" {
            return Err(EngineError::Config("invalid host name".into()));
        }
        let (tx, rx) = mpsc::channel();
        let finished = Finished::new();
        let guard = finished.guard();
        let commands = self.commands.clone();
        thread::spawn(move || {
            let _g = guard;
            if config.host == "quiet" {
                return; // ends without a word, as a panic would
            }
            let size = Size::new(64, 48);
            let frame = SharedFrame::new(size);
            {
                let mut f = frame.lock();
                for y in 0..size.height {
                    for x in 0..size.width {
                        let at = (y * size.width + x) as usize * 4;
                        f.pixels[at..at + 4].copy_from_slice(&pattern(x, y));
                    }
                }
            }
            let (atx, arx) = mpsc::sync_channel(1);
            sink(EngineEvent::AuthRequired(AuthRequest {
                kind: AuthKind::Server,
                host: config.host.clone(),
                username: config.username.clone(),
                domain: None,
                unprotected: false,
                reply: atx,
            }));
            let ok = arx
                .recv()
                .ok()
                .flatten()
                .is_some_and(|c| c.password.expose_secret() == "pw");
            if !ok {
                sink(EngineEvent::Disconnected(
                    DisconnectReason::AuthenticationFailed,
                ));
                return;
            }
            let (ctx, crx) = mpsc::sync_channel(1);
            sink(EngineEvent::CertificatePrompt(CertPrompt {
                info: CertInfo {
                    host: config.host.clone(),
                    port: config.port,
                    subject: "CN=fake".into(),
                    issuer: "CN=fake".into(),
                    fingerprint_sha256: "AB:CD".into(),
                },
                previous_fingerprint: None,
                reply: ctx,
            }));
            if !matches!(crx.recv(), Ok(CertDecision::AcceptOnce)) {
                sink(EngineEvent::Disconnected(
                    DisconnectReason::CertificateRejected,
                ));
                return;
            }
            sink(EngineEvent::Connected {
                desktop: size,
                scale: ScaleFactors::UNSCALED,
                frame: frame.clone(),
            });
            sink(EngineEvent::FrameUpdate {
                damage: vec![Rect::new(0, 0, 64, 48)],
                video: Vec::new(),
            });
            for cmd in rx {
                commands.lock().unwrap().push(format!("{cmd:?}"));
                match cmd {
                    EngineCommand::Disconnect => break,
                    EngineCommand::Input(InputEvent::MouseMove { x, y }) => {
                        {
                            let mut f = frame.lock();
                            let at = (y * 64 + x) as usize * 4;
                            f.pixels[at..at + 4].copy_from_slice(&[0xff; 4]);
                        }
                        sink(EngineEvent::FrameUpdate {
                            damage: vec![Rect::new(x, y, 1, 1)],
                            video: Vec::new(),
                        });
                    }
                    EngineCommand::CtrlAltDel => {
                        sink(EngineEvent::Disconnected(DisconnectReason::Remote(
                            "logged off".into(),
                        )));
                        return;
                    }
                    _ => {}
                }
            }
            sink(EngineEvent::Disconnected(DisconnectReason::Local));
        });
        Ok(EngineHandle::new(tx, Arc::new(NoWaker), finished))
    }
}

/// A helper running `engine` in a thread, and the UI side connected to it.
fn start(
    engine: FakeEngine,
    host: &str,
) -> (
    Result<EngineHandle, EngineError>,
    Receiver<EngineEvent>,
    thread::JoinHandle<()>,
) {
    let (ui, helper) = UnixStream::pair().unwrap();
    let served = thread::spawn(move || {
        let mut conn = Connection::new(helper).unwrap();
        let start = conn.read_start().unwrap();
        assert_eq!(
            start.config.password.as_ref().unwrap().expose_secret(),
            "pw"
        );
        assert!(conn.run(&engine, start.config).unwrap());
    });
    let (tx, rx) = mpsc::channel();
    let handle = connect_over(
        ui,
        None,
        Path::new("/nonexistent"),
        config(host),
        Box::new(move |ev| drop(tx.send(ev))),
    );
    (handle, rx, served)
}

/// Answer the fake engine's prompts the way `answer` says, until `Connected`.
fn answer_prompts(rx: &Receiver<EngineEvent>, password: &str) -> Option<SharedFrame> {
    loop {
        match rx.recv_timeout(WAIT).expect("an event") {
            EngineEvent::AuthRequired(r) => {
                assert_eq!(r.host, "fake");
                let _ = r.reply.send(Some(Credentials {
                    username: "ana".into(),
                    domain: None,
                    password: SecretString::from(password.to_string()),
                }));
            }
            EngineEvent::CertificatePrompt(p) => {
                assert_eq!(p.info.subject, "CN=fake");
                let _ = p.reply.send(CertDecision::AcceptOnce);
            }
            EngineEvent::Connected { frame, desktop, .. } => {
                assert_eq!(desktop, Size::new(64, 48));
                return Some(frame);
            }
            EngineEvent::Disconnected(_) => return None,
            other => panic!("unexpected {other:?}"),
        }
    }
}

fn next_frame_update(rx: &Receiver<EngineEvent>) -> Vec<Rect> {
    loop {
        match rx.recv_timeout(WAIT).expect("an event") {
            EngineEvent::FrameUpdate { damage, video } => {
                assert!(video.is_empty());
                return damage;
            }
            EngineEvent::Disconnected(r) => panic!("disconnected: {r}"),
            _ => {}
        }
    }
}

fn disconnected(rx: &Receiver<EngineEvent>) -> DisconnectReason {
    loop {
        if let EngineEvent::Disconnected(r) = rx.recv_timeout(WAIT).expect("Disconnected") {
            return r;
        }
    }
}

#[test]
fn a_session_crosses_the_socket() {
    let engine = FakeEngine::default();
    let (handle, rx, served) = start(engine.clone(), "fake");
    let handle = handle.unwrap();
    let frame = answer_prompts(&rx, "pw").expect("connected");
    assert_eq!(next_frame_update(&rx), vec![Rect::new(0, 0, 64, 48)]);
    {
        let f = frame.lock();
        for (y, x) in [(0, 0), (47, 63), (13, 37)] {
            let at = (y * 64 + x) as usize * 4;
            assert_eq!(f.pixels[at..at + 4], pattern(x, y), "pixel ({x}, {y})");
        }
    }
    // Input goes over; the engine's paint comes back.
    assert!(handle.send(EngineCommand::Input(InputEvent::MouseMove { x: 5, y: 6 })));
    assert_eq!(next_frame_update(&rx), vec![Rect::new(5, 6, 1, 1)]);
    let at = (6 * 64 + 5) * 4;
    assert_eq!(frame.lock().pixels[at..at + 4], [0xff; 4]);
    // A local disconnect: the helper's engine ends, and Finished is set.
    assert!(handle.shutdown(WAIT));
    served.join().unwrap();
    let commands = engine.commands.lock().unwrap();
    assert_eq!(commands.last().map(String::as_str), Some("Disconnect"));
}

#[test]
fn a_wrong_password_comes_back_as_the_engine_said() {
    let (handle, rx, served) = start(FakeEngine::default(), "fake");
    let handle = handle.unwrap();
    assert!(answer_prompts(&rx, "wrong").is_none());
    // (answer_prompts consumed the Disconnected event.)
    assert!(handle.shutdown(WAIT));
    served.join().unwrap();
}

#[test]
fn the_server_ending_the_session_ends_it_here() {
    let (handle, rx, served) = start(FakeEngine::default(), "fake");
    let handle = handle.unwrap();
    answer_prompts(&rx, "pw").unwrap();
    handle.send(EngineCommand::CtrlAltDel); // the fake engine's "log off"
    assert_eq!(
        disconnected(&rx),
        DisconnectReason::Remote("logged off".into())
    );
    assert!(handle.finished().wait(WAIT));
    served.join().unwrap();
}

#[test]
fn an_engine_that_ends_without_a_word_ends_the_session() {
    let (handle, rx, served) = start(FakeEngine::default(), "quiet");
    let _handle = handle.unwrap();
    // The helper ends the session, and its process may exit: the UI sees it go.
    let _ = disconnected(&rx);
    served.join().unwrap();
}

#[test]
fn an_error_starting_the_engine_is_an_error_from_connect() {
    let (handle, _rx, served) = start(FakeEngine::default(), "bad host");
    match handle {
        Err(EngineError::Config(m)) => assert_eq!(m, "invalid host name"),
        other => panic!("unexpected {other:?}"),
    }
    served.join().unwrap();
}

#[test]
fn dropping_a_prompt_cancels_it() {
    let (handle, rx, served) = start(FakeEngine::default(), "fake");
    let handle = handle.unwrap();
    match rx.recv_timeout(WAIT).unwrap() {
        EngineEvent::AuthRequired(r) => drop(r),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(disconnected(&rx), DisconnectReason::AuthenticationFailed);
    assert!(handle.shutdown(WAIT));
    served.join().unwrap();
}

// ---- a misbehaving helper ------------------------------------------------------------

/// A "helper" that answers the handshake, then sends `then` (raw bytes), then keeps
/// its socket open until the UI closes it.
fn scripted(then: Vec<u8>) -> (Result<EngineHandle, EngineError>, Receiver<EngineEvent>) {
    scripted_with(move |sock| {
        sock.write_all(&then).unwrap();
        let mut rest = Vec::new();
        let _ = sock.read_to_end(&mut rest);
    })
}

fn scripted_with(
    then: impl FnOnce(&mut UnixStream) + Send + 'static,
) -> (Result<EngineHandle, EngineError>, Receiver<EngineEvent>) {
    let (ui, mut helper) = UnixStream::pair().unwrap();
    thread::spawn(move || {
        let mut r = crate::io::FrameReader::new(helper.try_clone().unwrap(), Direction::ToHelper);
        let frame = r.read_frame().unwrap().unwrap();
        assert!(matches!(
            crate::wire::decode_to_helper(frame),
            Ok(ToHelper::Start(_))
        ));
        let mut out = Vec::new();
        FromHelper::Started {
            protocol: PROTOCOL,
            build: BUILD.into(),
            result: Ok(()),
        }
        .encode(&mut out)
        .unwrap();
        helper.write_all(&out).unwrap();
        then(&mut helper);
    });
    let (tx, rx) = mpsc::channel();
    let handle = connect_over(
        ui,
        None,
        Path::new("/nonexistent"),
        config("fake"),
        Box::new(move |ev| drop(tx.send(ev))),
    );
    (handle, rx)
}

fn frames(msgs: &[FromHelper<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for m in msgs {
        m.encode(&mut out).unwrap();
    }
    out
}

fn protocol_error(rx: &Receiver<EngineEvent>) -> String {
    match disconnected(rx) {
        DisconnectReason::Protocol(m) => m,
        other => panic!("not a protocol error: {other:?}"),
    }
}

#[test]
fn garbage_from_the_helper_ends_the_session() {
    let (handle, rx) = scripted(b"\x10\x00\x00\x00\xfejunk".to_vec());
    let handle = handle.unwrap();
    let why = protocol_error(&rx);
    assert!(why.contains("invalid message"), "{why}");
    assert!(handle.finished().wait(WAIT));
}

#[test]
fn a_helper_that_goes_away_ends_the_session() {
    let (handle, rx) = scripted_with(|sock| {
        sock.shutdown(std::net::Shutdown::Both).unwrap();
    });
    let handle = handle.unwrap();
    let why = protocol_error(&rx);
    assert!(why.contains("stopped unexpectedly"), "{why}");
    assert!(handle.finished().wait(WAIT));
}

#[test]
fn a_helper_that_stops_when_asked_ends_the_session_locally() {
    // Reads until the UI closes its side, then goes away without a Disconnected.
    let (handle, rx) = scripted_with(|sock| {
        let mut rest = Vec::new();
        let _ = sock.read_to_end(&mut rest);
    });
    let finished = handle.unwrap().finished();
    // (`handle` was dropped: Disconnect sent, the socket's write side closed.)
    assert_eq!(disconnected(&rx), DisconnectReason::Local);
    assert!(finished.wait(WAIT));
}

#[test]
fn pixels_outside_the_frame_end_the_session() {
    let data = vec![0u8; 4 * 4 * 4];
    let (handle, rx) = scripted(frames(&[
        FromHelper::Connected {
            desktop: Size::new(100, 100),
            scale: ScaleFactors::UNSCALED,
        },
        FromHelper::Pixels {
            frame: Size::new(100, 100),
            rect: Rect::new(98, 0, 4, 4),
            data: &data,
        },
    ]));
    let _handle = handle.unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(EngineEvent::Connected { .. })
    ));
    assert!(protocol_error(&rx).contains("outside the frame"));
}

#[test]
fn pixels_before_connecting_end_the_session() {
    let data = vec![0u8; 4];
    let (handle, rx) = scripted(frames(&[FromHelper::Pixels {
        frame: Size::new(100, 100),
        rect: Rect::new(0, 0, 1, 1),
        data: &data,
    }]));
    let _handle = handle.unwrap();
    assert!(protocol_error(&rx).contains("before the session connected"));
}

#[test]
fn an_oversized_desktop_ends_the_session() {
    let (handle, rx) = scripted(frames(&[FromHelper::Connected {
        desktop: Size::new(32767, 100),
        scale: ScaleFactors::UNSCALED,
    }]));
    let _handle = handle.unwrap();
    assert!(protocol_error(&rx).contains("32767×100"));
}

#[test]
fn damage_is_clipped_to_the_frame() {
    let (handle, rx) = scripted(frames(&[
        FromHelper::Connected {
            desktop: Size::new(100, 50),
            scale: ScaleFactors::UNSCALED,
        },
        FromHelper::FrameUpdate {
            damage: vec![
                Rect::new(90, 40, 1000, 1000),
                Rect::new(200, 0, 5, 5),
                Rect::new(0, 0, 1, 1),
            ],
        },
    ]));
    let _handle = handle.unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(EngineEvent::Connected { .. })
    ));
    assert_eq!(
        next_frame_update(&rx),
        vec![Rect::new(90, 40, 10, 10), Rect::new(0, 0, 1, 1)]
    );
}

#[test]
fn too_many_prompts_end_the_session() {
    let prompt = |id| FromHelper::GatewayMessage {
        id,
        kind: transom_view_core::engine::GatewayMessageKind::Service,
        gateway: "gw".into(),
        text: "hello".into(),
        display_required: false,
        consent_required: false,
    };
    let msgs: Vec<_> = (0..=MAX_PROMPTS as u32).map(prompt).collect();
    let (handle, rx) = scripted(frames(&msgs));
    let _handle = handle.unwrap();
    let mut held = Vec::new();
    let why = loop {
        match rx.recv_timeout(WAIT).unwrap() {
            EngineEvent::GatewayMessage(m) => held.push(m),
            EngineEvent::Disconnected(DisconnectReason::Protocol(m)) => break m,
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(held.len(), MAX_PROMPTS);
    assert!(why.contains("prompts at once"), "{why}");
}

#[test]
fn a_prompt_answer_goes_back_with_its_id() {
    let (answers_tx, answers) = mpsc::channel();
    let (handle, rx) = scripted_with(move |sock| {
        let mut out = Vec::new();
        FromHelper::GatewayMessage {
            id: 77,
            kind: transom_view_core::engine::GatewayMessageKind::Consent,
            gateway: "gw".into(),
            text: "Authorised use only".into(),
            display_required: true,
            consent_required: true,
        }
        .encode(&mut out)
        .unwrap();
        sock.write_all(&out).unwrap();
        let mut r = crate::io::FrameReader::new(sock.try_clone().unwrap(), Direction::ToHelper);
        while let Ok(Some(frame)) = r.read_frame() {
            if let Ok(ToHelper::GatewayReply { id, accept }) = crate::wire::decode_to_helper(frame)
            {
                answers_tx.send((id, accept)).unwrap();
            }
        }
    });
    let _handle = handle.unwrap();
    match rx.recv_timeout(WAIT).unwrap() {
        EngineEvent::GatewayMessage(m) => {
            assert_eq!(m.text, "Authorised use only");
            m.reply.send(true).unwrap();
        }
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(answers.recv_timeout(WAIT).unwrap(), (77, true));
}

/// What `connect` says, and how long it took, with a helper that does `helper` with
/// its end of the socket.
fn start_against(
    config: SessionConfig,
    helper: impl FnOnce(UnixStream) + Send + 'static,
) -> (Result<EngineHandle, EngineError>, Duration) {
    let (ui, theirs) = UnixStream::pair().unwrap();
    thread::spawn(move || helper(theirs));
    let t = std::time::Instant::now();
    let r = connect_over(ui, None, Path::new("/x"), config, Box::new(|_| {}));
    (r, t.elapsed())
}

fn timed_out(r: Result<EngineHandle, EngineError>, took: Duration) {
    match r {
        Err(EngineError::Init(m)) => assert!(m.contains("didn't answer"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
    assert!(took >= STARTUP && took < STARTUP * 3, "{took:?}");
}

#[test]
fn a_helper_that_never_reads_the_session_times_out() {
    // A session larger than the socket's buffer: the write itself blocks.
    let mut c = config("fake");
    c.redirections.drives = (0..256)
        .map(|i| transom_view_core::devices::DriveShare {
            name: format!("d{i}"),
            path: PathBuf::from(format!("/{}", "x".repeat(4000))),
        })
        .collect();
    let (r, took) = start_against(c, |sock| {
        thread::sleep(STARTUP * 4);
        drop(sock);
    });
    timed_out(r, took);
}

#[test]
fn a_helper_that_answers_a_byte_at_a_time_times_out() {
    let (r, took) = start_against(config("fake"), |mut sock| {
        let mut reader =
            crate::io::FrameReader::new(sock.try_clone().unwrap(), Direction::ToHelper);
        let _ = reader.read_frame();
        let mut out = Vec::new();
        FromHelper::Started {
            protocol: PROTOCOL,
            build: BUILD.into(),
            result: Ok(()),
        }
        .encode(&mut out)
        .unwrap();
        // Each byte well within any per-read timeout, the whole answer far past the
        // deadline.
        for b in out {
            if sock.write_all(&[b]).is_err() {
                return;
            }
            thread::sleep(STARTUP / 4);
        }
    });
    timed_out(r, took);
}

#[test]
fn a_helper_of_another_version_is_refused() {
    let (ui, mut helper) = UnixStream::pair().unwrap();
    thread::spawn(move || {
        let mut r = crate::io::FrameReader::new(helper.try_clone().unwrap(), Direction::ToHelper);
        let _ = r.read_frame();
        let mut out = Vec::new();
        FromHelper::Started {
            protocol: PROTOCOL + 1,
            build: BUILD.into(),
            result: Ok(()),
        }
        .encode(&mut out)
        .unwrap();
        helper.write_all(&out).unwrap();
    });
    let r = connect_over(ui, None, Path::new("/x"), config("fake"), Box::new(|_| {}));
    match r {
        Err(EngineError::Init(m)) => assert!(m.contains("protocol"), "{m}"),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn the_helper_gets_only_the_environment_it_needs() {
    let vars = [
        ("HOME", "/home/ana"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ("DISPLAY", ":0"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("KRB5CCNAME", "FILE:/tmp/krb5cc_1000"),
        ("PCSCLITE_CSOCK_NAME", "/run/pcscd/pcscd.comm"),
        ("RUST_LOG", "debug"),
        ("SSH_AUTH_SOCK", "/run/user/1000/ssh"),
    ];
    let env = |c: &SessionConfig| -> Vec<String> {
        helper_env(
            c,
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        )
        .into_iter()
        .map(|(k, _)| k.into_string().unwrap())
        .collect()
    };
    let mut c = config("fake");
    c.audio = transom_view_core::config::AudioMode::Off;
    assert_eq!(env(&c), ["HOME", "RUST_LOG"]);
    c.audio = transom_view_core::config::AudioMode::Local;
    c.kerberos = true;
    c.redirections.smartcards = true;
    assert_eq!(
        env(&c),
        [
            "HOME",
            "XDG_RUNTIME_DIR",
            "KRB5CCNAME",
            "PCSCLITE_CSOCK_NAME",
            "RUST_LOG"
        ]
    );
}

#[test]
fn usb_sessions_stay_in_process() {
    let mut c = config("fake");
    assert!(HelperEngine::supports(&c));
    c.redirections
        .usb
        .push(transom_view_core::devices::UsbSelector::VidPid { vid: 1, pid: 2 });
    assert!(!HelperEngine::supports(&c));
    assert_eq!(
        HelperEngine::in_process_reason(&c),
        Some("it shares USB devices")
    );
}

#[test]
fn on_macos_the_microphone_and_smart_cards_stay_in_process() {
    for change in [
        (|c: &mut SessionConfig| c.microphone = true) as fn(&mut SessionConfig),
        |c| c.redirections.smartcards = true,
    ] {
        let mut c = config("fake");
        change(&mut c);
        assert_eq!(HelperEngine::supports(&c), !cfg!(target_os = "macos"));
    }
}
