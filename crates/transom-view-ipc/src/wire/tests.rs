// SPDX-License-Identifier: Apache-2.0
use proptest::prelude::*;
use proptest::strategy::LazyJust;
use secrecy::ExposeSecret;

use super::*;

// ---- strategies ----------------------------------------------------------------------

fn size() -> impl Strategy<Value = Size> {
    (any::<u32>(), any::<u32>()).prop_map(|(w, h)| Size::new(w, h))
}

/// Rectangles whose edges fit in a `u32` (as the decoder requires).
fn rect() -> impl Strategy<Value = Rect> {
    (any::<u32>(), any::<u32>(), any::<u32>(), any::<u32>())
        .prop_map(|(x, y, w, h)| Rect::new(x, y, w.min(u32::MAX - x), h.min(u32::MAX - y)))
}

fn video_layer() -> impl Strategy<Value = VideoLayer> {
    let plane =
        (any::<u32>(), any::<u32>()).prop_map(|(offset, stride)| VideoPlane { offset, stride });
    let frame = (
        any::<u64>(),
        any::<u32>(),
        any::<u32>(),
        any::<u32>(),
        any::<u64>(),
        proptest::collection::vec(plane, 1..=MAX_PLANES),
    )
        .prop_map(|(id, width, height, fourcc, modifier, planes)| VideoFrame {
            id,
            width,
            height,
            fourcc,
            modifier,
            planes,
        });
    (
        any::<u16>(),
        any::<u32>(),
        any::<u32>(),
        proptest::option::of(frame),
        proptest::collection::vec(rect(), 0..8),
    )
        .prop_map(|(surface, x, y, frame, region)| VideoLayer {
            surface,
            origin: (x, y),
            frame,
            region,
        })
}

fn scale() -> impl Strategy<Value = ScaleFactors> {
    (any::<u32>(), any::<u32>()).prop_map(|(desktop, device)| ScaleFactors { desktop, device })
}

fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        ".{0,40}",
        Just(String::new()),
        Just("ü€😀\u{202e}".to_string())
    ]
}

fn clip_format() -> impl Strategy<Value = ClipFormat> {
    prop_oneof![
        Just(ClipFormat::Text),
        Just(ClipFormat::Html),
        Just(ClipFormat::Png),
        Just(ClipFormat::Dib),
        Just(ClipFormat::Files),
    ]
}

fn file_range() -> impl Strategy<Value = FileRange> {
    prop_oneof![
        Just(FileRange::Size),
        (any::<u64>(), any::<u32>()).prop_map(|(offset, len)| FileRange::Bytes { offset, len }),
    ]
}

fn data() -> impl Strategy<Value = Option<Vec<u8>>> {
    proptest::option::of(proptest::collection::vec(any::<u8>(), 0..64))
}

fn reason() -> impl Strategy<Value = DisconnectReason> {
    prop_oneof![
        Just(DisconnectReason::Local),
        text().prop_map(DisconnectReason::Remote),
        Just(DisconnectReason::AuthenticationFailed),
        Just(DisconnectReason::CertificateRejected),
        text().prop_map(DisconnectReason::Network),
        text().prop_map(DisconnectReason::Protocol),
    ]
}

fn input() -> impl Strategy<Value = InputEvent> {
    let button = prop_oneof![
        Just(MouseButton::Left),
        Just(MouseButton::Right),
        Just(MouseButton::Middle),
        Just(MouseButton::Back),
        Just(MouseButton::Forward),
    ];
    prop_oneof![
        (any::<u8>(), any::<bool>(), any::<bool>()).prop_map(|(scancode, extended, down)| {
            InputEvent::Key {
                scancode,
                extended,
                down,
            }
        }),
        Just(InputEvent::Pause),
        (any::<u16>(), any::<bool>())
            .prop_map(|(code_unit, down)| InputEvent::Unicode { code_unit, down }),
        (any::<u32>(), any::<u32>()).prop_map(|(x, y)| InputEvent::MouseMove { x, y }),
        (button, any::<bool>(), any::<u32>(), any::<u32>())
            .prop_map(|(button, down, x, y)| InputEvent::MouseButton { button, down, x, y }),
        (any::<i16>(), any::<u32>(), any::<u32>()).prop_map(|(delta, x, y)| InputEvent::Wheel {
            delta,
            x,
            y
        }),
        (any::<i16>(), any::<u32>(), any::<u32>()).prop_map(|(delta, x, y)| InputEvent::HWheel {
            delta,
            x,
            y
        }),
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(caps, num, scroll, kana)| InputEvent::SyncLocks {
                caps,
                num,
                scroll,
                kana
            }
        ),
    ]
}

fn monitor() -> impl Strategy<Value = RemoteMonitor> {
    (any::<i32>(), any::<i32>(), size(), scale(), any::<bool>()).prop_map(
        |(x, y, size, scale, primary)| RemoteMonitor {
            x,
            y,
            size,
            scale,
            primary,
        },
    )
}

fn command() -> impl Strategy<Value = EngineCommand> {
    prop_oneof![
        (size(), scale())
            .prop_map(|(size, scale)| EngineCommand::Layout(DesktopRequest { size, scale })),
        proptest::collection::vec(monitor(), 0..5).prop_map(EngineCommand::LayoutMonitors),
        input().prop_map(EngineCommand::Input),
        Just(EngineCommand::CtrlAltDel),
        proptest::collection::vec(clip_format(), 0..6)
            .prop_map(EngineCommand::ClipboardLocalFormats),
        clip_format().prop_map(EngineCommand::ClipboardRequest),
        (clip_format(), data())
            .prop_map(|(format, data)| EngineCommand::ClipboardReply { format, data }),
        (any::<u32>(), any::<u32>(), file_range()).prop_map(|(stream_id, index, range)| {
            EngineCommand::ClipboardFileRequest {
                stream_id,
                index,
                range,
            }
        }),
        (any::<u64>(), data())
            .prop_map(|(read, data)| EngineCommand::ClipboardFileReply { read, data }),
        Just(EngineCommand::VideoUnsupported),
        Just(EngineCommand::Disconnect),
    ]
}

fn config() -> impl Strategy<Value = SessionConfig> {
    (
        (
            text(),
            any::<u16>(),
            proptest::option::of(text()),
            proptest::option::of(text()),
        ),
        (proptest::option::of(text()), 0..4u8, any::<bool>(), 0..3u8),
        (any::<bool>(), 0..4u8, 0..3u8, any::<bool>(), any::<bool>()),
        (size(), scale(), proptest::collection::vec(monitor(), 0..3)),
        proptest::option::of((
            text(),
            any::<u16>(),
            proptest::option::of(text()),
            any::<bool>(),
        )),
        (
            0..3u8,
            proptest::collection::vec((text(), text()), 0..3),
            any::<bool>(),
        ),
    )
        .prop_map(
            |(
                (host, port, username, domain),
                (password, security, ignore, scale_mode),
                (scroll, clipboard, audio, microphone, kerberos),
                (size, scale, monitors),
                gateway,
                (video, drives, devices),
            )| SessionConfig {
                host,
                port,
                username,
                domain,
                password: password.map(SecretString::from),
                security: [
                    SecurityMode::Negotiate,
                    SecurityMode::Nla,
                    SecurityMode::Tls,
                    SecurityMode::Rdp,
                ][security as usize],
                cert_policy: if ignore {
                    CertPolicy::Ignore
                } else {
                    CertPolicy::Verify
                },
                scale_mode: [
                    ScaleMode::MatchLocal,
                    ScaleMode::Fixed(port.into()),
                    ScaleMode::Legacy100,
                ][scale_mode as usize],
                fit_mode: if scroll {
                    FitMode::Scroll
                } else {
                    FitMode::Fit
                },
                clipboard: [
                    ClipboardMode::Both,
                    ClipboardMode::ToRemote,
                    ClipboardMode::FromRemote,
                    ClipboardMode::Off,
                ][clipboard as usize],
                audio: [AudioMode::Local, AudioMode::Remote, AudioMode::Off][audio as usize],
                microphone,
                kerberos,
                initial: DesktopRequest { size, scale },
                monitors,
                gateway: gateway.map(|(host, port, password, same_credentials)| GatewayConfig {
                    host,
                    port,
                    username: Some("gw".into()),
                    domain: None,
                    password: password.map(SecretString::from),
                    same_credentials,
                }),
                video_decode: [
                    VideoDecode::Auto,
                    VideoDecode::Software,
                    VideoDecode::Verify,
                ][video as usize],
                redirections: Redirections {
                    drives: drives
                        .into_iter()
                        .map(|(name, path)| DriveShare {
                            name,
                            path: path.into(),
                        })
                        .collect(),
                    smartcards: devices,
                    printers: !devices,
                    serial_ports: vec![SerialPort {
                        name: "COM3".into(),
                        path: "/dev/ttyUSB0".into(),
                    }],
                    usb: vec![UsbSelector::VidPid {
                        vid: 0x1234,
                        pid: port,
                    }],
                },
            },
        )
}

fn to_helper() -> impl Strategy<Value = ToHelper> {
    prop_oneof![
        (config(), text()).prop_map(|(config, dir)| ToHelper::Start(Box::new(Start {
            protocol: PROTOCOL,
            build: BUILD.into(),
            config_dir: dir.into(),
            config,
        }))),
        command().prop_map(ToHelper::Command),
        (
            any::<u32>(),
            proptest::option::of((text(), proptest::option::of(text()), text()))
        )
            .prop_map(|(id, c)| ToHelper::AuthReply {
                id,
                credentials: c.map(|(username, domain, password)| Credentials {
                    username,
                    domain,
                    password: password.into(),
                }),
            }),
        (any::<u32>(), 0..3u8).prop_map(|(id, d)| ToHelper::CertReply {
            id,
            decision: [
                CertDecision::Reject,
                CertDecision::AcceptOnce,
                CertDecision::AcceptAndRemember
            ][d as usize],
        }),
        (any::<u32>(), any::<bool>())
            .prop_map(|(id, accept)| ToHelper::GatewayReply { id, accept }),
        any::<u64>().prop_map(|id| ToHelper::VideoRelease { id }),
    ]
}

/// A helper message to encode: `Pixels` owns its data until then.
#[derive(Debug, Clone)]
enum Owned {
    Pixels {
        frame: Size,
        rect: Rect,
        data: Vec<u8>,
    },
    Other(Vec<u8>),
}

fn from_helper_frames() -> impl Strategy<Value = Vec<u8>> {
    let pixels =
        (size(), 0..64u32, 0..64u32, 0..8u32, 0..8u32).prop_flat_map(|(frame, x, y, w, h)| {
            proptest::collection::vec(any::<u8>(), (w * h * 4) as usize).prop_map(move |data| {
                Owned::Pixels {
                    frame,
                    rect: Rect::new(x, y, w, h),
                    data,
                }
            })
        });
    let pointer =
        (0..16u32, 0..16u32, any::<u32>(), any::<u32>()).prop_flat_map(|(w, h, hx, hy)| {
            proptest::collection::vec(any::<u8>(), (w * h * 4) as usize).prop_map(move |bgra| {
                let mut out = Vec::new();
                FromHelper::Pointer(PointerEvent::Image(PointerImage {
                    size: Size::new(w, h),
                    hotspot: (hx, hy),
                    bgra: bgra.into(),
                }))
                .encode(&mut out)
                .unwrap();
                Owned::Other(out)
            })
        });
    let simple = prop_oneof![
        (
            any::<u32>(),
            text(),
            proptest::option::of((any::<bool>(), text()))
        )
            .prop_map(|(protocol, build, err)| FromHelper::Started {
                protocol,
                build,
                result: match err {
                    None => Ok(()),
                    Some((true, m)) => Err(EngineError::Config(m)),
                    Some((false, m)) => Err(EngineError::Init(m)),
                },
            }),
        (0..3u8).prop_map(|s| FromHelper::Progress(
            [
                ConnectStage::Contacting,
                ConnectStage::Authenticating,
                ConnectStage::Configuring
            ][s as usize]
        )),
        (size(), scale()).prop_map(|(desktop, scale)| FromHelper::Connected { desktop, scale }),
        (
            proptest::collection::vec(rect(), 0..=MAX_DAMAGE_RECTS),
            proptest::collection::vec(video_layer(), 0..4)
        )
            .prop_map(|(damage, video)| FromHelper::FrameUpdate { damage, video }),
        LazyJust::new(|| FromHelper::VideoReset),
        size().prop_map(FromHelper::DesktopResized),
        LazyJust::new(|| FromHelper::Pointer(PointerEvent::Hidden)),
        LazyJust::new(|| FromHelper::Pointer(PointerEvent::Default)),
        (any::<u32>(), any::<u32>()).prop_map(|(x, y)| FromHelper::PointerPosition { x, y }),
        (
            any::<u32>(),
            any::<bool>(),
            text(),
            proptest::option::of(text()),
            any::<bool>()
        )
            .prop_map(
                |(id, gw, host, username, unprotected)| FromHelper::AuthRequired {
                    id,
                    kind: if gw {
                        AuthKind::Gateway
                    } else {
                        AuthKind::Server
                    },
                    host,
                    username,
                    domain: None,
                    unprotected,
                }
            ),
        (
            any::<u32>(),
            text(),
            any::<u16>(),
            text(),
            proptest::option::of(text())
        )
            .prop_map(|(id, host, port, subject, previous_fingerprint)| {
                FromHelper::CertificatePrompt {
                    id,
                    info: CertInfo {
                        host,
                        port,
                        subject,
                        issuer: "issuer".into(),
                        fingerprint_sha256: "AB:CD".into(),
                    },
                    previous_fingerprint,
                }
            }),
        (
            any::<u32>(),
            any::<bool>(),
            text(),
            text(),
            any::<bool>(),
            any::<bool>()
        )
            .prop_map(
                |(id, consent, gateway, text, display_required, consent_required)| {
                    FromHelper::GatewayMessage {
                        id,
                        kind: if consent {
                            GatewayMessageKind::Consent
                        } else {
                            GatewayMessageKind::Service
                        },
                        gateway,
                        text,
                        display_required,
                        consent_required,
                    }
                }
            ),
        text().prop_map(FromHelper::Notice),
        text().prop_map(|target| FromHelper::Redirecting { target }),
        LazyJust::new(|| FromHelper::ResizeAvailable),
        proptest::collection::vec(clip_format(), 0..=MAX_CLIP_FORMATS)
            .prop_map(FromHelper::ClipboardRemoteFormats),
        (clip_format(), data())
            .prop_map(|(format, data)| FromHelper::ClipboardRemoteData { format, data }),
        clip_format().prop_map(FromHelper::ClipboardDataRequest),
        (any::<u64>(), any::<u32>(), any::<u32>(), file_range()).prop_map(
            |(read, stream_id, index, range)| FromHelper::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            }
        ),
        (any::<u32>(), data())
            .prop_map(|(stream_id, data)| FromHelper::ClipboardFileData { stream_id, data }),
        reason().prop_map(FromHelper::Disconnected),
    ]
    .prop_map(|m| {
        let mut out = Vec::new();
        m.encode(&mut out).unwrap();
        Owned::Other(out)
    });
    prop_oneof![pixels, pointer, simple].prop_map(|o| match o {
        Owned::Pixels { frame, rect, data } => {
            let mut out = Vec::new();
            FromHelper::Pixels {
                frame,
                rect,
                data: &data,
            }
            .encode(&mut out)
            .unwrap();
            out
        }
        Owned::Other(out) => out,
    })
}

fn reencode_from(frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    decode_from_helper(frame).unwrap().encode(&mut out).unwrap();
    out
}

fn reencode_to(frame: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    decode_to_helper(frame).unwrap().encode(&mut out).unwrap();
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// Every message decodes to one that encodes to the same bytes.
    #[test]
    fn helper_messages_round_trip(frame in from_helper_frames()) {
        prop_assert_eq!(reencode_from(&frame), frame);
    }

    #[test]
    fn ui_messages_round_trip(msg in to_helper()) {
        let mut frame = Vec::new();
        msg.encode(&mut frame).unwrap();
        prop_assert_eq!(reencode_to(&frame), frame);
    }

    /// Arbitrary bytes never panic the decoders, and never decode to a message that
    /// breaks the limits.
    #[test]
    fn random_bytes_are_rejected_or_bounded(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        if let Ok(m) = decode_from_helper(&bytes) {
            check_bounds(&m);
        }
        let _ = decode_to_helper(&bytes);
    }

    /// Valid frames with a byte changed (any byte, header included), cut short, or
    /// extended: rejected, or decoded within the limits; never a panic.
    #[test]
    fn mutated_frames_are_rejected_or_bounded(
        frame in from_helper_frames(),
        at in any::<prop::sample::Index>(),
        byte in any::<u8>(),
        cut in any::<prop::sample::Index>(),
    ) {
        let mut changed = frame.clone();
        let i = at.index(changed.len());
        changed[i] = byte;
        if let Ok(m) = decode_from_helper(&changed) {
            check_bounds(&m);
        }
        let short = &frame[..cut.index(frame.len())];
        prop_assert!(decode_from_helper(short).is_err());
        let mut long = frame.clone();
        long.push(byte);
        prop_assert!(decode_from_helper(&long).is_err());
    }

    /// A header naming any type and length: the length is checked against the type's
    /// cap before anything else.
    #[test]
    fn headers_are_capped(tag in any::<u8>(), len in any::<u32>()) {
        let mut h = [0u8; HEADER];
        h[..4].copy_from_slice(&len.to_le_bytes());
        h[4] = tag;
        for dir in [Direction::ToHelper, Direction::FromHelper] {
            match parse_header(dir, h) {
                Ok((t, l)) => {
                    prop_assert_eq!(t, tag);
                    prop_assert!(l <= body_cap(dir, tag).unwrap());
                    prop_assert!(l <= 65 << 20);
                }
                Err(DecodeError::UnknownType(t)) => prop_assert_eq!(t, tag),
                Err(DecodeError::TooLarge { len: l, cap, .. }) => prop_assert!(l > cap),
                Err(e) => prop_assert!(false, "unexpected {e}"),
            }
        }
    }
}

fn check_bounds(m: &FromHelper<'_>) {
    assert!(m.fds() <= MAX_FDS);
    match m {
        FromHelper::Pixels { rect, data, .. } => {
            assert_eq!(data.len() as u64, rect.area() * 4);
            assert!(data.len() <= MAX_PIXEL_BYTES);
        }
        FromHelper::FrameUpdate { damage, video } => {
            assert!(damage.len() <= MAX_DAMAGE_RECTS);
            assert!(video.len() <= MAX_VIDEO_LAYERS);
            for l in video {
                assert!(l.region.len() <= MAX_LAYER_RECTS);
                if let Some(f) = &l.frame {
                    assert!((1..=MAX_PLANES).contains(&f.planes.len()));
                }
            }
        }
        FromHelper::Pointer(PointerEvent::Image(p)) => {
            assert!(p.size.width <= MAX_POINTER_SIDE && p.size.height <= MAX_POINTER_SIDE);
            assert_eq!(p.bgra.len(), (p.size.width * p.size.height * 4) as usize);
        }
        FromHelper::ClipboardRemoteFormats(f) => assert!(f.len() <= MAX_CLIP_FORMATS),
        FromHelper::Notice(s) | FromHelper::Redirecting { target: s } => {
            assert!(s.len() <= MAX_STR)
        }
        _ => {}
    }
}

// ---- examples ------------------------------------------------------------------------

fn encode_from(m: FromHelper<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    m.encode(&mut out).unwrap();
    out
}

/// A session with every kind of field, passwords and a shared folder included.
fn example_config() -> SessionConfig {
    SessionConfig {
        host: "rdp.example.com".into(),
        port: 3390,
        username: Some("ana".into()),
        domain: Some("EXAMPLE".into()),
        password: Some("hunter2".to_string().into()),
        security: SecurityMode::Tls,
        cert_policy: CertPolicy::Verify,
        scale_mode: ScaleMode::Fixed(150),
        fit_mode: FitMode::Scroll,
        clipboard: ClipboardMode::ToRemote,
        audio: AudioMode::Remote,
        microphone: true,
        kerberos: false,
        initial: DesktopRequest {
            size: Size::new(2560, 1600),
            scale: ScaleFactors {
                desktop: 200,
                device: 180,
            },
        },
        monitors: Vec::new(),
        gateway: Some(GatewayConfig {
            host: "gw.example.com".into(),
            port: 443,
            username: None,
            domain: None,
            password: Some("gw-secret".to_string().into()),
            same_credentials: false,
        }),
        video_decode: VideoDecode::Software,
        redirections: Redirections {
            drives: vec![DriveShare {
                name: "home".into(),
                path: "/home/ana/shared".into(),
            }],
            ..Default::default()
        },
    }
}

#[test]
fn the_config_crosses_with_its_passwords() {
    let config = example_config();
    let mut frame = Vec::new();
    ToHelper::Start(Box::new(Start {
        protocol: PROTOCOL,
        build: BUILD.into(),
        config_dir: "/home/ana/.cache/transom/freerdp".into(),
        config,
    }))
    .encode(&mut frame)
    .unwrap();
    let Ok(ToHelper::Start(s)) = decode_to_helper(&frame) else {
        panic!("not a start message");
    };
    let c = &s.config;
    assert_eq!((c.host.as_str(), c.port), ("rdp.example.com", 3390));
    assert_eq!(c.password.as_ref().unwrap().expose_secret(), "hunter2");
    let g = c.gateway.as_ref().unwrap();
    assert_eq!(g.password.as_ref().unwrap().expose_secret(), "gw-secret");
    assert_eq!(c.scale_mode, ScaleMode::Fixed(150));
    assert_eq!(
        c.redirections.drives[0].path,
        PathBuf::from("/home/ana/shared")
    );
    assert_eq!(
        s.config_dir,
        PathBuf::from("/home/ana/.cache/transom/freerdp")
    );
}

#[test]
fn a_start_over_its_cap_is_not_encoded_and_leaves_nothing() {
    // Every field within its limit, but the shared folders alone are over 4 MiB.
    let mut config = example_config();
    config.redirections.drives = (0..MAX_DEVICES)
        .map(|i| DriveShare {
            name: format!("d{i}"),
            path: PathBuf::from(format!("/{}", "p".repeat(MAX_PATH - 1))),
        })
        .collect();
    let mut out = b"before".to_vec();
    let err = ToHelper::Start(Box::new(Start {
        protocol: PROTOCOL,
        build: BUILD.into(),
        config_dir: "/c".into(),
        config,
    }))
    .encode(&mut out)
    .unwrap_err();
    assert_eq!(err.what, "the message");
    assert_eq!(err.max, body_cap(Direction::ToHelper, to::START).unwrap());
    assert!(err.len > err.max);
    assert_eq!(out, b"before");
}

#[test]
fn pixels_are_capped_at_their_own_limit() {
    let frame = Size::new(1 << 21, 1);
    // Exactly the limit: one row of 2²⁰ pixels.
    let data = vec![1u8; MAX_PIXEL_BYTES];
    let rect = Rect::new(0, 0, (MAX_PIXEL_BYTES / 4) as u32, 1);
    let ok = encode_from(FromHelper::Pixels {
        frame,
        rect,
        data: &data,
    });
    assert!(decode_from_helper(&ok).is_ok());
    let mut h = [0u8; HEADER];
    h.copy_from_slice(&ok[..HEADER]);
    assert!(parse_header(Direction::FromHelper, h).is_ok());
    // One pixel more is over it: the header alone is refused.
    let rect = Rect::new(0, 0, (MAX_PIXEL_BYTES / 4) as u32 + 1, 1);
    let header = pixels_header(frame, rect, MAX_PIXEL_BYTES + 4);
    h.copy_from_slice(&header[..HEADER]);
    assert!(matches!(
        parse_header(Direction::FromHelper, h),
        Err(DecodeError::TooLarge { .. })
    ));
}

#[test]
fn pixel_data_must_match_its_rectangle() {
    let data = vec![7u8; 2 * 3 * 4];
    let mut frame = encode_from(FromHelper::Pixels {
        frame: Size::new(100, 100),
        rect: Rect::new(10, 20, 2, 3),
        data: &data,
    });
    assert!(matches!(
        decode_from_helper(&frame),
        Ok(FromHelper::Pixels { rect, data, .. }) if rect == Rect::new(10, 20, 2, 3) && data.len() == 24
    ));
    // One byte short (and the header's length fixed up to match).
    frame.pop();
    let len = (frame.len() - HEADER) as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("pixel data length")
    );
}

#[test]
fn a_rectangle_too_large_to_have_pixels_is_rejected() {
    // Found by the fuzz target: 2³¹ × 2³¹ × 4 bytes wraps to 0 in a u64, which an
    // empty body would match.
    let side = 1u32 << 31;
    let frame = pixels_header(Size::new(1, 1), Rect::new(0, 0, side, side), 0);
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("pixel data length")
    );
    // The fuzzer's own input.
    let frame = [
        0x1b, 0, 0, 0, 0x43, 0xff, 0x02, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0, 0, 0x20, 0, 0, 0, 0,
        0, 0, 0xef, 0xff, 0xff, 0x3d, 0x7f, 0x02, 0xff, 0x03,
    ];
    assert!(decode_from_helper(&frame).is_err());
}

#[test]
fn a_rectangle_whose_edge_overflows_is_rejected() {
    let mut frame = encode_from(FromHelper::FrameUpdate {
        damage: vec![Rect::new(1, 1, 1, 1)],
        video: Vec::new(),
    });
    // x = u32::MAX with width 1.
    frame[HEADER + 4..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("rectangle")
    );
}

#[test]
fn counts_are_checked_before_allocating() {
    // A damage list claiming 2^32 - 1 rectangles in a few bytes.
    let mut frame = encode_from(FromHelper::FrameUpdate {
        damage: Vec::new(),
        video: Vec::new(),
    });
    frame[HEADER..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        decode_from_helper(&frame),
        Err(DecodeError::Limit { what: "damage", .. })
    ));
    // Within the limit, but more than the frame holds.
    frame[HEADER..][..4].copy_from_slice(&3u32.to_le_bytes());
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Truncated
    );
}

#[test]
fn strings_must_be_utf8_and_short() {
    let mut frame = encode_from(FromHelper::Notice("ok".into()));
    frame[HEADER + 4] = 0xff;
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("notice")
    );
    let long = "x".repeat(MAX_STR + 1);
    let mut out = Vec::new();
    assert!(FromHelper::Notice(long).encode(&mut out).is_err());
    assert!(out.is_empty(), "a failed encode leaves nothing behind");
}

#[test]
fn an_oversized_pointer_is_rejected() {
    let mut frame = encode_from(FromHelper::Pointer(PointerEvent::Image(PointerImage {
        size: Size::new(1, 1),
        hotspot: (0, 0),
        bgra: vec![0; 4].into(),
    })));
    frame[HEADER..][..4].copy_from_slice(&(MAX_POINTER_SIDE + 1).to_le_bytes());
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("pointer size")
    );
}

#[test]
fn the_pixels_header_matches_the_encoder() {
    let data = vec![1u8; 5 * 2 * 4];
    let (frame, rect) = (Size::new(640, 480), Rect::new(3, 4, 5, 2));
    let whole = encode_from(FromHelper::Pixels {
        frame,
        rect,
        data: &data,
    });
    let header = pixels_header(frame, rect, data.len());
    assert_eq!(&whole[..header.len()], &header);
    assert_eq!(&whole[header.len()..], &data[..]);
}

#[test]
fn every_message_type_has_a_cap_within_the_largest() {
    for tag in 0..=u8::MAX {
        for dir in [Direction::ToHelper, Direction::FromHelper] {
            if let Some(cap) = body_cap(dir, tag) {
                assert!(cap <= MAX_CLIP_BYTES + 64, "type {tag}");
            }
        }
    }
}

fn nv12(id: u64) -> VideoFrame {
    VideoFrame {
        id,
        width: 64,
        height: 48,
        fourcc: u32::from_le_bytes(*b"NV12"),
        modifier: 0,
        planes: vec![
            VideoPlane {
                offset: 0,
                stride: 64,
            },
            VideoPlane {
                offset: 64 * 48,
                stride: 64,
            },
        ],
    }
}

fn layer(surface: u16, frame: Option<VideoFrame>, region: Vec<Rect>) -> VideoLayer {
    VideoLayer {
        surface,
        origin: (8, 16),
        frame,
        region,
    }
}

#[test]
fn a_frame_update_names_a_descriptor_per_plane() {
    let msg = FromHelper::FrameUpdate {
        damage: vec![Rect::new(0, 0, 4, 4)],
        video: vec![
            layer(1, Some(nv12(7)), vec![Rect::new(0, 0, 64, 48)]),
            layer(2, None, vec![Rect::new(0, 0, 8, 8)]),
            layer(3, Some(nv12(8)), vec![Rect::new(0, 0, 8, 8)]),
            layer(4, None, Vec::new()),
        ],
    };
    assert_eq!(msg.fds(), 4);
    let frame = encode_from(msg);
    match decode_from_helper(&frame).unwrap() {
        FromHelper::FrameUpdate { video, .. } => {
            assert_eq!(
                video[0],
                layer(1, Some(nv12(7)), vec![Rect::new(0, 0, 64, 48)])
            );
            assert_eq!(video[3], layer(4, None, Vec::new()));
        }
        other => panic!("unexpected {other:?}"),
    }
    // Nothing else brings any.
    assert_eq!(FromHelper::VideoReset.fds(), 0);
    assert_eq!(
        FromHelper::FrameUpdate {
            damage: Vec::new(),
            video: vec![layer(1, None, Vec::new())],
        }
        .fds(),
        0
    );
}

#[test]
fn video_layers_are_bounded() {
    // More layers, planes or region rectangles than allowed: not encoded.
    let mut out = Vec::new();
    let many = FromHelper::FrameUpdate {
        damage: Vec::new(),
        video: vec![layer(1, None, Vec::new()); MAX_VIDEO_LAYERS + 1],
    };
    assert!(many.encode(&mut out).is_err());
    let mut wide = nv12(1);
    wide.planes = vec![
        VideoPlane {
            offset: 0,
            stride: 0
        };
        MAX_PLANES + 1
    ];
    let planes = FromHelper::FrameUpdate {
        damage: Vec::new(),
        video: vec![layer(1, Some(wide), Vec::new())],
    };
    assert!(planes.encode(&mut out).is_err());
    let rects = (0..=MAX_LAYER_RECTS as u32)
        .map(|i| Rect::new(i, 0, 1, 1))
        .collect();
    let region = FromHelper::FrameUpdate {
        damage: Vec::new(),
        video: vec![layer(1, None, rects)],
    };
    assert!(region.encode(&mut out).is_err());
    assert!(out.is_empty());

    // The most of everything fits the type's cap.
    let full = (0..MAX_LAYER_RECTS as u32)
        .map(|i| Rect::new(i, 0, 1, 1))
        .collect::<Vec<_>>();
    let mut most = nv12(1);
    most.planes = vec![
        VideoPlane {
            offset: 0,
            stride: 0
        };
        MAX_PLANES
    ];
    let biggest = FromHelper::FrameUpdate {
        damage: vec![Rect::new(0, 0, 1, 1); MAX_DAMAGE_RECTS],
        video: vec![layer(1, Some(most), full); MAX_VIDEO_LAYERS],
    };
    assert_eq!(biggest.fds(), MAX_FDS);
    let frame = encode_from(biggest);
    assert_eq!(
        frame.len() - HEADER,
        body_cap(Direction::FromHelper, frame[4]).unwrap()
    );
    assert!(decode_from_helper(&frame).is_ok());
}

#[test]
fn a_frame_without_planes_is_rejected() {
    let mut frame = encode_from(FromHelper::FrameUpdate {
        damage: Vec::new(),
        video: vec![layer(1, Some(nv12(1)), Vec::new())],
    });
    // The plane count: after damage (4), layer count (4), surface, origin and the
    // frame flag (11), id, size, fourcc and modifier (28).
    let at = HEADER + 4 + 4 + 11 + 28;
    assert_eq!(frame[at..][..4], 2u32.to_le_bytes());
    frame[at..][..4].copy_from_slice(&0u32.to_le_bytes());
    // (The planes' bytes are now left over, but the count is checked first.)
    assert_eq!(
        decode_from_helper(&frame).unwrap_err(),
        DecodeError::Invalid("video frame without planes")
    );
    frame[at..][..4].copy_from_slice(&(MAX_PLANES as u32 + 1).to_le_bytes());
    assert!(matches!(
        decode_from_helper(&frame),
        Err(DecodeError::Limit {
            what: "video frame planes",
            ..
        })
    ));
}

#[test]
fn a_release_crosses() {
    let mut frame = Vec::new();
    ToHelper::VideoRelease { id: u64::MAX - 1 }
        .encode(&mut frame)
        .unwrap();
    assert!(matches!(
        decode_to_helper(&frame),
        Ok(ToHelper::VideoRelease { id }) if id == u64::MAX - 1
    ));
}
