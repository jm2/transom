// SPDX-License-Identifier: Apache-2.0
//! The engine in-process and in the helper, against the same server
//! (`scripts/helper-check.sh`, ADR 0009):
//!   1. the first settled frame of each, compared pixel for pixel;
//!   2. CPU while idle, and while dragging a window around (Alt+drag, openbox);
//!   3. key-to-frame latency typing into the focused terminal (a key, then Backspace).
//!
//! `compare HOST[:PORT] USER --password-file F --trust SHA256 [--security tls]
//!          [--idle-s N] [--move-s N] [--keys N] [--grab X,Y] [--helper PATH]`
//!
//! CPU is user + system time of this process and its helper (from /proc, in 10 ms
//! ticks) over wall time: 100% is one core. Linux only.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("compare: Linux only");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use transom_view_core::config::{AudioMode, CertPolicy, SecurityMode, SessionConfig};
    use transom_view_core::engine::{
        CertDecision, EngineCommand, EngineEvent, EngineHandle, InputEvent, MouseButton, RdpEngine,
        SharedFrame,
    };
    use transom_view_core::geometry::{DesktopRequest, ScaleFactors, Size};
    use transom_view_core::secrecy::SecretString;
    use transom_view_core::trust::normalize_fingerprint;
    use transom_view_freerdp::FreeRdpEngine;
    use transom_view_ipc::HelperEngine;

    struct Args {
        host: String,
        port: u16,
        user: String,
        password: String,
        trust: String,
        security: SecurityMode,
        idle: Duration,
        moving: Duration,
        keys: usize,
        grab: (u32, u32),
        helper: PathBuf,
        dump: Option<PathBuf>,
    }

    fn parse() -> Result<Args, String> {
        let mut it = std::env::args().skip(1);
        let target = it.next().ok_or("missing HOST")?;
        let user = it.next().ok_or("missing USER")?;
        let (host, port) = match target.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad port")?),
            None => (target, 3389),
        };
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut a = Args {
            host,
            port,
            user,
            password: String::new(),
            trust: String::new(),
            security: SecurityMode::Negotiate,
            idle: Duration::from_secs(10),
            moving: Duration::from_secs(10),
            keys: 40,
            grab: (200, 150),
            // target/<profile>/examples/compare → target/<profile>/transom-engine
            helper: exe
                .parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new("."))
                .join(transom_view_ipc::HELPER_NAME),
            dump: None,
        };
        while let Some(flag) = it.next() {
            let mut val = || it.next().ok_or(format!("{flag} needs a value"));
            let secs = |v: String| {
                v.parse()
                    .map(Duration::from_secs)
                    .map_err(|_| "bad seconds")
            };
            match flag.as_str() {
                "--password-file" => {
                    let p = val()?;
                    let s = std::fs::read_to_string(&p).map_err(|e| format!("{p}: {e}"))?;
                    a.password = s.lines().next().unwrap_or("").to_string();
                }
                "--trust" => a.trust = normalize_fingerprint(&val()?).ok_or("bad --trust")?,
                "--security" => {
                    a.security = match val()?.as_str() {
                        "negotiate" => SecurityMode::Negotiate,
                        "nla" => SecurityMode::Nla,
                        "tls" => SecurityMode::Tls,
                        "rdp" => SecurityMode::Rdp,
                        _ => return Err("--security negotiate|nla|tls|rdp".into()),
                    }
                }
                "--idle-s" => a.idle = secs(val()?)?,
                "--move-s" => a.moving = secs(val()?)?,
                "--keys" => {
                    a.keys = val()?.parse().map_err(|_| "bad --keys")?;
                    if a.keys == 0 {
                        return Err("--keys must be at least 1".into());
                    }
                }
                "--grab" => {
                    let v = val()?;
                    let (x, y) = v.split_once(',').ok_or("--grab X,Y")?;
                    a.grab = (
                        x.parse().map_err(|_| "--grab X,Y")?,
                        y.parse().map_err(|_| "--grab X,Y")?,
                    );
                }
                "--helper" => a.helper = val()?.into(),
                "--dump" => a.dump = Some(val()?.into()),
                other => return Err(format!("unknown flag {other}")),
            }
        }
        Ok(a)
    }

    fn config(a: &Args) -> SessionConfig {
        SessionConfig {
            host: a.host.clone(),
            port: a.port,
            username: Some(a.user.clone()),
            domain: None,
            password: Some(SecretString::from(a.password.clone())),
            security: a.security,
            cert_policy: CertPolicy::Verify,
            scale_mode: Default::default(),
            fit_mode: Default::default(),
            clipboard: Default::default(),
            audio: AudioMode::Off,
            microphone: false,
            kerberos: false,
            initial: DesktopRequest {
                size: Size::new(1280, 800),
                scale: ScaleFactors::UNSCALED,
            },
            monitors: Vec::new(),
            gateway: None,
            // The same decoding both ways, into the framebuffer this compares (frames
            // decoded on the GPU go to the view as dmabufs instead).
            video_decode: transom_view_core::video::VideoDecode::Software,
            redirections: Default::default(),
        }
    }

    /// A connected session: its events and frame.
    struct Session {
        handle: EngineHandle,
        rx: Receiver<EngineEvent>,
        frame: SharedFrame,
        trust: String,
    }

    impl Session {
        fn open(engine: &dyn RdpEngine, a: &Args) -> Result<Self, String> {
            let (tx, rx) = mpsc::channel();
            let handle = engine
                .connect(config(a), Box::new(move |ev| drop(tx.send(ev))))
                .map_err(|e| e.to_string())?;
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left).map_err(|_| "no connection in 30 s")? {
                    EngineEvent::CertificatePrompt(p) => {
                        let ok = p.info.fingerprint_sha256 == a.trust;
                        let _ = p.reply.send(if ok {
                            CertDecision::AcceptOnce
                        } else {
                            CertDecision::Reject
                        });
                    }
                    EngineEvent::AuthRequired(r) => drop(r),
                    EngineEvent::Connected { frame, .. } => {
                        return Ok(Self {
                            handle,
                            rx,
                            frame,
                            trust: a.trust.clone(),
                        });
                    }
                    EngineEvent::Disconnected(r) => return Err(r.to_string()),
                    _ => {}
                }
            }
        }

        /// Handle events for `d`; the number of frame updates.
        fn pump(&self, d: Duration) -> Result<usize, String> {
            let end = Instant::now() + d;
            let mut updates = 0;
            while let Some(left) = end.checked_duration_since(Instant::now()) {
                match self.rx.recv_timeout(left) {
                    Ok(ev) => updates += self.event(ev)?,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return Err("engine gone".into()),
                }
            }
            Ok(updates)
        }

        fn event(&self, ev: EngineEvent) -> Result<usize, String> {
            match ev {
                EngineEvent::FrameUpdate { .. } => return Ok(1),
                EngineEvent::Disconnected(r) => return Err(r.to_string()),
                EngineEvent::CertificatePrompt(p) => {
                    let ok = p.info.fingerprint_sha256 == self.trust;
                    let _ = p.reply.send(if ok {
                        CertDecision::AcceptOnce
                    } else {
                        CertDecision::Reject
                    });
                }
                _ => {}
            }
            Ok(0)
        }

        /// Wait until no frame update has come for `quiet` (at most 20 s), after at
        /// least one if `first`.
        fn settle(&self, quiet: Duration, first: bool) -> Result<(), String> {
            let end = Instant::now() + Duration::from_secs(20);
            let mut last = Instant::now();
            let mut any = !first;
            while Instant::now() < end {
                if any && last.elapsed() >= quiet {
                    return Ok(());
                }
                match self.rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(ev) => {
                        if self.event(ev)? > 0 {
                            any = true;
                            last = Instant::now();
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Err("engine gone".into()),
                }
            }
            Err("the desktop didn't settle in 20 s".into())
        }

        fn snapshot(&self) -> (Size, Vec<u8>) {
            let f = self.frame.lock();
            let row = f.size.width as usize * 4;
            let mut px = Vec::with_capacity(row * f.size.height as usize);
            for r in f.pixels.chunks(f.stride).take(f.size.height as usize) {
                px.extend_from_slice(&r[..row]);
            }
            (f.size, px)
        }

        fn input(&self, ev: InputEvent) {
            self.handle.send(EngineCommand::Input(ev));
        }

        fn key(&self, scancode: u8) {
            for down in [true, false] {
                self.input(InputEvent::Key {
                    scancode,
                    extended: false,
                    down,
                });
            }
        }

        /// Time from a key press to the next frame update.
        fn key_latency(&self, scancode: u8) -> Result<Duration, String> {
            self.pump(Duration::from_millis(5))?; // drain
            let t0 = Instant::now();
            self.key(scancode);
            // One deadline: other events (the pointer's position) don't extend it.
            let deadline = t0 + Duration::from_secs(2);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.rx.recv_timeout(left) {
                    Ok(ev) => {
                        if self.event(ev)? > 0 {
                            return Ok(t0.elapsed());
                        }
                    }
                    Err(_) => return Err("no frame update within 2 s of a key press".into()),
                }
            }
        }

        fn close(self) {
            if !self.handle.shutdown(Duration::from_secs(10)) {
                eprintln!("the engine didn't stop in 10 s");
            }
        }
    }

    /// User + system CPU time of a process, from /proc (USER_HZ is 100 on Linux).
    fn cpu(pid: &str) -> Duration {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return Duration::ZERO;
        };
        let after = &stat[stat.rfind(')').map_or(0, |i| i + 1)..];
        let f: Vec<&str> = after.split_whitespace().collect();
        // Fields 14 and 15 of stat (utime, stime); `after` starts at field 3.
        let ticks: u64 = f[11].parse::<u64>().unwrap_or(0) + f[12].parse::<u64>().unwrap_or(0);
        Duration::from_millis(ticks * 10)
    }

    /// This process's `transom-engine` children.
    fn helpers() -> Vec<String> {
        let me = std::process::id().to_string();
        let mut out = Vec::new();
        for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                continue;
            };
            let (Some(o), Some(c)) = (stat.find('('), stat.rfind(')')) else {
                continue;
            };
            if &stat[o + 1..c] == "transom-engine"
                && stat[c + 1..].split_whitespace().nth(1) == Some(me.as_str())
            {
                out.push(stat[..o].trim().to_string());
            }
        }
        out
    }

    /// CPU of this process and its helpers.
    fn cpu_now() -> (Duration, Duration) {
        let helper = helpers().iter().map(|p| cpu(p)).sum();
        (cpu("self"), helper)
    }

    struct Load {
        ui: f64,
        helper: f64,
        updates: usize,
        secs: f64,
    }

    impl std::fmt::Display for Load {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{:5.1}% CPU (UI {:.1}% + helper {:.1}%), {:.0} updates/s",
                self.ui + self.helper,
                self.ui,
                self.helper,
                self.updates as f64 / self.secs
            )
        }
    }

    fn measure(run: impl FnOnce() -> Result<usize, String>) -> Result<Load, String> {
        let (ui0, h0) = cpu_now();
        let t0 = Instant::now();
        let updates = run()?;
        let secs = t0.elapsed().as_secs_f64();
        let (ui1, h1) = cpu_now();
        let pct = |a: Duration, b: Duration| (b.saturating_sub(a)).as_secs_f64() * 100.0 / secs;
        Ok(Load {
            ui: pct(ui0, ui1),
            helper: pct(h0, h1),
            updates,
            secs,
        })
    }

    /// Drag the window under `grab` around a circle with Alt held, for `d`, at 60
    /// moves a second; the window ends where it started.
    fn drag(s: &Session, grab: (u32, u32), d: Duration) -> Result<usize, String> {
        const ALT: u8 = 0x38;
        let (x0, y0) = grab;
        s.input(InputEvent::MouseMove { x: x0, y: y0 });
        s.input(InputEvent::Key {
            scancode: ALT,
            extended: false,
            down: true,
        });
        s.input(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: x0,
            y: y0,
        });
        let start = Instant::now();
        let mut updates = 0;
        let mut i = 0u32;
        while start.elapsed() < d {
            i += 1;
            let t = f64::from(i) / 60.0 * std::f64::consts::TAU / 2.0; // a turn each 2 s
            let (x, y) = (
                (f64::from(x0) + 150.0 * t.sin()) as u32,
                (f64::from(y0) + 100.0 * (1.0 - t.cos())) as u32,
            );
            s.input(InputEvent::MouseMove { x, y });
            updates += s.pump(Duration::from_micros(16_667))?;
        }
        s.input(InputEvent::MouseMove { x: x0, y: y0 });
        updates += s.pump(Duration::from_millis(100))?;
        s.input(InputEvent::MouseButton {
            button: MouseButton::Left,
            down: false,
            x: x0,
            y: y0,
        });
        s.input(InputEvent::Key {
            scancode: ALT,
            extended: false,
            down: false,
        });
        updates += s.pump(Duration::from_millis(200))?;
        Ok(updates)
    }

    /// Write BGRX pixels as a PPM image.
    fn dump(path: &Path, size: Size, px: &[u8]) -> Result<(), String> {
        let mut out = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        for p in px.chunks(4) {
            out.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        std::fs::write(path, out).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("wrote {}", path.display());
        Ok(())
    }

    fn stats(mut v: Vec<Duration>) -> String {
        v.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        format!(
            "median {:.1} ms, p95 {:.1} ms, max {:.1} ms ({} samples)",
            ms(at(0.5)),
            ms(at(0.95)),
            ms(at(1.0)),
            v.len()
        )
    }

    pub fn main() -> ExitCode {
        let a = match parse() {
            Ok(a) => a,
            Err(e) => {
                eprintln!("compare: {e}");
                return ExitCode::from(2);
            }
        };
        match run(&a) {
            Ok(true) => {
                println!("HELPER OK");
                ExitCode::SUCCESS
            }
            Ok(false) => {
                println!("HELPER FAILED");
                ExitCode::FAILURE
            }
            Err(e) => {
                eprintln!("compare: {e}");
                println!("HELPER FAILED");
                ExitCode::FAILURE
            }
        }
    }

    fn run(a: &Args) -> Result<bool, String> {
        let dir = std::env::temp_dir().join(format!("transom-compare-{}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let in_process = FreeRdpEngine::new(&dir);
        let helper = HelperEngine::new(&dir).with_helper(&a.helper);
        let engines: [(&str, &dyn RdpEngine); 2] =
            [("in-process", &in_process), ("helper", &helper)];
        let quiet = Duration::from_millis(1500);

        // 1. The first settled frame: in-process, helper, in-process again. A pixel
        //    the two in-process frames disagree on changed on the server and isn't
        //    compared; the check fails if the helper's differs anywhere else.
        //    A first session starts the server's desktop (xrdp logs in and starts X),
        //    whose first pictures are progressive and differ from run to run: it
        //    is only a warm-up.
        let warm = Session::open(engines[0].1, a)?;
        warm.settle(quiet, true)?;
        warm.close();
        let mut frames = Vec::new();
        for (name, engine) in [engines[0], engines[1], engines[0]] {
            let s = Session::open(engine, a)?;
            s.settle(quiet, true)?;
            let (size, px) = s.snapshot();
            println!("{name}: first settled frame {}x{}", size.width, size.height);
            frames.push((size, px));
            s.close();
        }
        let [(s0, p0), (s1, p1), (s2, p2)] = &frames[..] else {
            unreachable!()
        };
        let ok = if s0 != s1 || s0 != s2 {
            println!(
                "frames: DIFFER in size ({}x{}, helper {}x{}, {}x{})",
                s0.width, s0.height, s1.width, s1.height, s2.width, s2.height
            );
            false
        } else {
            let px = |p: &[u8], i: usize| -> [u8; 4] { p[i * 4..i * 4 + 4].try_into().unwrap() };
            let n = p0.len() / 4;
            let noisy: Vec<usize> = (0..n).filter(|&i| px(p0, i) != px(p2, i)).collect();
            let wrong: Vec<usize> = (0..n)
                .filter(|&i| px(p0, i) == px(p2, i) && px(p1, i) != px(p0, i))
                .collect();
            let w = s0.width as usize;
            for &i in noisy.iter().take(4) {
                println!(
                    "  changed on the server at ({}, {}): {:02x?} then {:02x?}",
                    i % w,
                    i / w,
                    px(p0, i),
                    px(p2, i)
                );
            }
            for &i in wrong.iter().take(8) {
                println!(
                    "  ({}, {}): {:02x?} in-process, {:02x?} through the helper",
                    i % w,
                    i / w,
                    px(p0, i),
                    px(p1, i)
                );
            }
            // xrdp's RemoteFX is lossy, and right after its desktop starts the same
            // picture can come out a shade different from one session to the next.
            if !wrong.is_empty() {
                println!("frames: DIFFER ({} pixels)", wrong.len());
            } else if noisy.len() > n / 2 {
                println!(
                    "frames: can't compare: {} of {n} pixels changed on the server between sessions",
                    noisy.len()
                );
            } else {
                println!(
                    "frames: identical ({} of {n} pixels changed on the server between sessions)",
                    noisy.len()
                );
            }
            wrong.is_empty() && noisy.len() <= n / 2
        };
        if !ok && let Some(dir) = &a.dump {
            for (name, (size, px)) in ["in-process", "helper", "in-process-2"].iter().zip(&frames) {
                dump(&dir.join(format!("{name}.ppm")), *size, px)?;
            }
        }

        // 2 and 3: load and latency, the same in each mode.
        for (name, engine) in engines {
            let s = Session::open(engine, a)?;
            s.settle(quiet, true)?;
            if let Some(dir) = &a.dump {
                let (size, px) = s.snapshot();
                dump(&dir.join(format!("{name}-before.ppm")), size, &px)?;
            }
            let idle = measure(|| s.pump(a.idle))?;
            println!("{name}: idle   {idle}");
            let moving = measure(|| drag(&s, a.grab, a.moving))?;
            println!("{name}: moving {moving}");
            s.settle(quiet, false)?;
            if let Some(dir) = &a.dump {
                let (size, px) = s.snapshot();
                dump(&dir.join(format!("{name}-after.ppm")), size, &px)?;
            }
            // Focus the terminal, then type a letter and take it back, measuring both.
            for down in [true, false] {
                s.input(InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down,
                    x: a.grab.0,
                    y: a.grab.1,
                });
            }
            s.settle(Duration::from_millis(300), false)?;
            let mut lat = Vec::new();
            for i in 0..a.keys {
                const A: u8 = 0x1e;
                const BACKSPACE: u8 = 0x0e;
                lat.push(s.key_latency(if i % 2 == 0 { A } else { BACKSPACE })?);
                s.pump(Duration::from_millis(100))?;
            }
            println!("{name}: key to frame {}", stats(lat));
            s.close();
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(ok)
    }
}
