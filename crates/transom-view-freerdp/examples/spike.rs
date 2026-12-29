// SPDX-License-Identifier: Apache-2.0
//! Phase 0 spike: connect with FreeRDP, wait for the screen to settle, write a PNG.
//!
//! ```text
//! spike HOST[:PORT] USER [--domain D] [--password-file FILE] [--trust SHA256]
//!       [--gateway HOST[:PORT] [--gateway-trust SHA256]]   (RD Gateway, same credentials)
//!       [--accept-gateway-terms]   (accept the gateway's consent message; else declined)
//!       [--size WxH] [--scale S] [--out frame.png] [--settle-ms N]
//!       [--audio] [--mic] [--stay-ms N]   (audio out / microphone in; stay N ms)
//!       [--remote-audio] [--no-clipboard]   (sound stays on the remote; no clipboard)
//!       [--video-decode auto|software|verify]
//!       [--kerberos]   (no password: use the Kerberos ticket in KRB5CCNAME)
//!       [--security negotiate|nla|tls|rdp]   (tls for servers without NLA, e.g. xrdp)
//!       [--helper]   (run the engine in a transom-engine process, ADR 0009: the one
//!                     in TRANSOM_ENGINE_HELPER, else target/<profile>/transom-engine)
//! ```
//!
//! The password is read from `--password-file` or, if absent, the first line of stdin.
//! It is never accepted on argv or from the environment. Without `--trust`, an
//! untrusted certificate is printed and rejected so you can compare the fingerprint
//! (e.g. with `grdctl rdp show` or the Windows cert store) and re-run.

mod common;

use std::io::BufRead;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use transom_view_core::config::{CertPolicy, DEFAULT_PORT, SecurityMode, SessionConfig};
use transom_view_core::engine::{CertDecision, EngineEvent, RdpEngine, SharedFrame};
use transom_view_core::geometry::{FitMode, LogicalSize, ScaleMode, desktop_request};
use transom_view_core::secrecy::SecretString;
use transom_view_core::trust::normalize_fingerprint;
use transom_view_freerdp::FreeRdpEngine;

struct Args {
    host: String,
    port: u16,
    user: String,
    domain: Option<String>,
    password_file: Option<String>,
    trust: Option<String>,
    gateway: Option<(String, u16)>,
    gateway_trust: Option<String>,
    accept_gateway_terms: bool,
    size: (f64, f64),
    scale: f64,
    out: String,
    settle: Duration,
    audio: bool,
    remote_audio: bool,
    no_clipboard: bool,
    mic: bool,
    kerberos: bool,
    video_decode: transom_view_core::video::VideoDecode,
    redirections: transom_view_core::devices::Redirections,
    stay: Option<Duration>,
    security: SecurityMode,
    helper: bool,
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let target = it.next().ok_or("missing HOST")?;
    let user = it.next().ok_or("missing USER")?;
    let (host, port) = match target.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse().map_err(|_| "bad port")?),
        _ => (target, DEFAULT_PORT),
    };
    let mut a = Args {
        host,
        port,
        user,
        domain: None,
        password_file: None,
        trust: None,
        gateway: None,
        video_decode: Default::default(),
        redirections: Default::default(),
        gateway_trust: None,
        accept_gateway_terms: false,
        size: (1280.0, 800.0),
        scale: 1.0,
        out: "frame.png".into(),
        settle: Duration::from_millis(1500),
        audio: false,
        remote_audio: false,
        no_clipboard: false,
        mic: false,
        kerberos: false,
        stay: None,
        security: SecurityMode::Negotiate,
        helper: false,
    };
    while let Some(flag) = it.next() {
        let mut val = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--domain" => a.domain = Some(val()?),
            "--password-file" => a.password_file = Some(val()?),
            "--gateway" => {
                let v = val()?;
                a.gateway = Some(match v.rsplit_once(':') {
                    Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad gateway port")?),
                    None => (v, 443),
                });
            }
            "--gateway-trust" => {
                a.gateway_trust =
                    Some(normalize_fingerprint(&val()?).ok_or("bad --gateway-trust fingerprint")?)
            }
            "--accept-gateway-terms" => a.accept_gateway_terms = true,
            "--trust" => {
                a.trust = Some(normalize_fingerprint(&val()?).ok_or("bad --trust fingerprint")?)
            }
            "--size" => {
                let v = val()?;
                let (w, h) = v.split_once('x').ok_or("--size WxH")?;
                a.size = (
                    w.parse().map_err(|_| "bad width")?,
                    h.parse().map_err(|_| "bad height")?,
                );
            }
            "--scale" => a.scale = val()?.parse().map_err(|_| "bad scale")?,
            "--out" => a.out = val()?,
            "--settle-ms" => {
                a.settle = Duration::from_millis(val()?.parse().map_err(|_| "bad ms")?)
            }
            "--audio" => a.audio = true,
            "--remote-audio" => a.remote_audio = true,
            "--no-clipboard" => a.no_clipboard = true,
            "--mic" => a.mic = true,
            "--kerberos" => a.kerberos = true,
            "--drive" => {
                // NAME=PATH
                let v = val()?;
                let (n, p) = v.split_once('=').ok_or("--drive NAME=PATH")?;
                a.redirections
                    .drives
                    .push(transom_view_core::devices::DriveShare {
                        name: transom_view_core::devices::drive_name(n),
                        path: p.into(),
                    });
            }
            "--serial" => {
                // COMn=DEVICE
                let v = val()?;
                let (n, p) = v.split_once('=').ok_or("--serial COMn=DEVICE")?;
                a.redirections
                    .serial_ports
                    .push(transom_view_core::devices::SerialPort {
                        name: n.into(),
                        path: p.into(),
                    });
            }
            "--helper" => a.helper = true,
            "--smartcards" => a.redirections.smartcards = true,
            "--printers" => a.redirections.printers = true,
            "--usb" => {
                // VID:PID (hex)
                let v = val()?;
                let (vi, pi) = v.split_once(':').ok_or("--usb VID:PID")?;
                let hex = |s: &str| u16::from_str_radix(s, 16).map_err(|_| "--usb VID:PID (hex)");
                a.redirections
                    .usb
                    .push(transom_view_core::devices::UsbSelector::VidPid {
                        vid: hex(vi)?,
                        pid: hex(pi)?,
                    });
            }
            "--video-decode" => {
                use transom_view_core::video::VideoDecode;
                a.video_decode = match val()?.as_str() {
                    "auto" => VideoDecode::Auto,
                    "software" => VideoDecode::Software,
                    "verify" => VideoDecode::Verify,
                    _ => return Err("--video-decode auto|software|verify".into()),
                }
            }
            // A server without NLA (xrdp) gets the password only with `tls`.
            "--security" => {
                a.security = match val()?.as_str() {
                    "negotiate" => SecurityMode::Negotiate,
                    "nla" => SecurityMode::Nla,
                    "tls" => SecurityMode::Tls,
                    "rdp" => SecurityMode::Rdp,
                    _ => return Err("--security negotiate|nla|tls|rdp".into()),
                }
            }
            "--stay-ms" => {
                a.stay = Some(Duration::from_millis(val()?.parse().map_err(|_| "bad ms")?))
            }
            other => return Err(format!("unknown flag {other}")),
        }
    }
    Ok(a)
}

fn read_password(a: &Args) -> Result<SecretString, String> {
    let line = match &a.password_file {
        Some(p) => std::fs::read_to_string(p).map_err(|e| format!("{p}: {e}"))?,
        None => {
            let mut s = String::new();
            std::io::stdin()
                .lock()
                .read_line(&mut s)
                .map_err(|e| e.to_string())?;
            s
        }
    };
    let pw = line.lines().next().unwrap_or("").to_string();
    Ok(SecretString::from(pw))
}

fn write_png(path: &str, frame: &SharedFrame) -> Result<(u32, u32), String> {
    let f = frame.lock();
    let (w, h) = (f.size.width, f.size.height);
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for row in f.pixels.chunks_exact(f.stride).take(h as usize) {
        for px in row[..w as usize * 4].as_chunks::<4>().0 {
            rgb.extend_from_slice(&[px[2], px[1], px[0]]); // BGRX -> RGB
        }
    }
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().map_err(|e| e.to_string())?;
    wr.write_image_data(&rgb).map_err(|e| e.to_string())?;
    Ok((w, h))
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!(
                "error: {e}\nusage: spike HOST[:PORT] USER [--domain D] [--password-file F] [--trust SHA256] [--size WxH] [--scale S] [--out F.png]"
            );
            return ExitCode::from(2);
        }
    };
    let password = if args.kerberos {
        Ok(SecretString::from(String::new()))
    } else {
        read_password(&args)
    };
    let password = match password {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error reading password: {e}");
            return ExitCode::from(2);
        }
    };

    let initial = desktop_request(
        ScaleMode::MatchLocal,
        LogicalSize::new(args.size.0, args.size.1),
        args.scale,
    );
    eprintln!("FreeRDP {}", FreeRdpEngine::freerdp_version());
    eprintln!(
        "requesting {}x{} at {}% (device {}%)",
        initial.size.width, initial.size.height, initial.scale.desktop, initial.scale.device
    );
    let config = SessionConfig {
        host: args.host.clone(),
        port: args.port,
        username: Some(args.user.clone()),
        domain: args.domain.clone(),
        password: (!args.kerberos).then_some(password),
        security: args.security,
        cert_policy: CertPolicy::Verify,
        scale_mode: ScaleMode::MatchLocal,
        fit_mode: FitMode::Fit,
        clipboard: if args.no_clipboard {
            transom_view_core::config::ClipboardMode::Off
        } else {
            transom_view_core::config::ClipboardMode::Both
        },
        audio: if args.audio {
            transom_view_core::config::AudioMode::Local
        } else if args.remote_audio {
            transom_view_core::config::AudioMode::Remote
        } else {
            transom_view_core::config::AudioMode::Off
        },
        microphone: args.mic,
        kerberos: args.kerberos,
        initial,
        monitors: Vec::new(),
        video_decode: args.video_decode,
        redirections: args.redirections.clone(),
        gateway: args.gateway.clone().map(|(host, port)| {
            transom_view_core::config::GatewayConfig {
                host,
                port,
                username: None,
                domain: None,
                password: None,
                same_credentials: true,
            }
        }),
    };

    let Ok(dir) = common::PrivateDir::new("transom-spike-freerdp") else {
        eprintln!(
            "can't create a private directory for FreeRDP in {:?}",
            std::env::temp_dir()
        );
        return ExitCode::FAILURE;
    };
    let (tx, rx) = mpsc::channel();
    let engine: Box<dyn RdpEngine> = if args.helper {
        #[cfg(unix)]
        {
            Box::new(common::helper_engine(dir.path()))
        }
        #[cfg(not(unix))]
        {
            eprintln!("--helper: only on Linux and macOS for now");
            return ExitCode::FAILURE;
        }
    } else {
        Box::new(FreeRdpEngine::new(dir.path()))
    };
    let handle = match engine.connect(config, Box::new(move |ev| drop(tx.send(ev)))) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let deadline = started + Duration::from_secs(60) + args.stay.unwrap_or_default();
    let mut frame: Option<SharedFrame> = None;
    let mut last_update = Instant::now();
    let mut updates = 0u32;
    let mut code = ExitCode::FAILURE;
    loop {
        let timeout = if frame.is_some() {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        match rx.recv_timeout(timeout) {
            Ok(EngineEvent::Connected {
                desktop,
                scale,
                frame: f,
            }) => {
                eprintln!(
                    "connected: desktop {}x{}, scale {}%/{}%",
                    desktop.width, desktop.height, scale.desktop, scale.device
                );
                frame = Some(f);
                last_update = Instant::now();
            }
            Ok(EngineEvent::FrameUpdate { damage, .. }) => {
                updates += 1;
                last_update = Instant::now();
                if updates <= 3 {
                    eprintln!("frame update #{updates}: {} rects", damage.len());
                }
            }
            Ok(EngineEvent::DesktopResized(s)) => {
                eprintln!("desktop resized to {}x{}", s.width, s.height)
            }
            Ok(EngineEvent::ResizeAvailable) => eprintln!("display control available"),
            Ok(EngineEvent::Pointer(_))
            | Ok(EngineEvent::PointerPosition { .. })
            | Ok(EngineEvent::VideoReset)
            | Ok(EngineEvent::ClipboardRemoteFormats(_))
            | Ok(EngineEvent::ClipboardRemoteData { .. }) => {}
            Ok(EngineEvent::ClipboardDataRequest(_))
            | Ok(EngineEvent::ClipboardFileRequest { .. })
            | Ok(EngineEvent::ClipboardFileData { .. }) => {} // never offered anything
            Ok(EngineEvent::Redirecting { target }) => eprintln!("redirecting to {target}"),
            Ok(EngineEvent::Notice(text)) => eprintln!("notice: {text}"),
            Ok(EngineEvent::Progress(stage)) => eprintln!("connecting: {}", stage.nick()),
            Ok(EngineEvent::AuthRequired(req)) if args.kerberos => {
                // Empty credentials: proceed without a password (Kerberos ticket).
                eprintln!("credentials requested; answering empty for Kerberos");
                let _ = req.reply.send(Some(transom_view_core::engine::Credentials {
                    username: req.username.clone().unwrap_or_else(|| args.user.clone()),
                    domain: req.domain.clone().or(args.domain.clone()),
                    password: SecretString::from(String::new()),
                }));
            }
            Ok(EngineEvent::AuthRequired(req)) => {
                eprintln!(
                    "server asked for credentials again ({:?}); giving up",
                    req.kind
                );
                drop(req);
            }
            Ok(EngineEvent::CertificatePrompt(p)) => {
                eprintln!("certificate for {}:{}", p.info.host, p.info.port);
                eprintln!("  subject: {}", p.info.subject);
                eprintln!("  issuer:  {}", p.info.issuer);
                eprintln!("  SHA-256: {}", p.info.fingerprint_sha256);
                if let Some(prev) = &p.previous_fingerprint {
                    eprintln!("  CHANGED from: {prev}");
                }
                let fp = Some(p.info.fingerprint_sha256.as_str());
                let ok = args.trust.as_deref() == fp || args.gateway_trust.as_deref() == fp;
                if ok {
                    eprintln!("  matches --trust; accepting for this session");
                } else {
                    eprintln!("  not trusted; re-run with --trust <SHA-256> after verifying it");
                }
                let _ = p.reply.send(if ok {
                    CertDecision::AcceptOnce
                } else {
                    CertDecision::Reject
                });
            }
            Ok(EngineEvent::GatewayMessage(m)) => {
                eprintln!(
                    "gateway message from {} ({:?}, consent required: {}):",
                    m.gateway, m.kind, m.consent_required
                );
                for line in m.text.lines() {
                    eprintln!("  | {line}");
                }
                if m.consent_required {
                    let ok = args.accept_gateway_terms;
                    eprintln!(
                        "  {}",
                        if ok {
                            "accepting (--accept-gateway-terms)"
                        } else {
                            "declining; re-run with --accept-gateway-terms to accept"
                        }
                    );
                    let _ = m.reply.send(ok);
                }
            }
            Ok(EngineEvent::Disconnected(r)) => {
                eprintln!("disconnected: {r}");
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if let (Some(stay), Some(_)) = (args.stay, &frame) {
            if started.elapsed() >= stay {
                eprintln!("stayed {} ms", stay.as_millis());
                code = ExitCode::SUCCESS;
                break;
            }
            continue;
        }
        if let Some(f) = &frame
            && updates > 0
            && last_update.elapsed() >= args.settle
        {
            match write_png(&args.out, f) {
                Ok((w, h)) => {
                    eprintln!("wrote {} ({w}x{h}) after {updates} updates", args.out);
                    code = ExitCode::SUCCESS;
                }
                Err(e) => eprintln!("error writing PNG: {e}"),
            }
            break;
        }
        if Instant::now() > deadline {
            eprintln!("timed out");
            // Still useful: what was on screen (e.g. an animation that never settles).
            if let Some(f) = &frame
                && let Ok((w, h)) = write_png(&args.out, f)
            {
                eprintln!("wrote {} ({w}x{h}) at the timeout", args.out);
            }
            break;
        }
    }
    // Wait for the engine thread to finish before the process exits: FreeRDP frees
    // its global state (loggers) at exit, under a still-running engine otherwise.
    let t = Instant::now();
    if handle.shutdown(Duration::from_secs(30)) {
        eprintln!("engine stopped after {} ms", t.elapsed().as_millis());
    } else {
        eprintln!("warning: engine still running after 30 s");
    }
    code
}
