// SPDX-License-Identifier: Apache-2.0
//! transom-probe: a `TransomView` driven by a synthetic engine, plus readouts of
//! what the GTK backend reports. Written for the GTK-on-Android exploration
//! (docs/android-gtk-exploration.md); it builds and runs on the desktop too.
//!
//! The synthetic engine stands in for FreeRDP. It takes the desktop size and scale
//! the widget asks for (and every later resize request), paints a pattern in which
//! every pixel encodes its own coordinates (so a screenshot shows whether the
//! framebuffer reached the screen 1:1), logs the input the widget sends (RDP
//! scancodes), and in "busy" mode repaints part of the frame at 60 Hz.
//!
//! Everything goes to stderr, which the Android build sends to logcat
//! (tag "rust-stdio"); every line starts with "probe:".

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gdk, glib};
use transom_view::TransomView;
use transom_view::core::config::{
    AudioMode, CertPolicy, ClipboardMode, SecurityMode, SessionConfig,
};
use transom_view::core::engine::{
    DisconnectReason, EngineCommand, EngineError, EngineEvent, EngineHandle, EventSink,
    FrameData, Finished, InputEvent, RdpEngine, Rect, SharedFrame, Waker,
};
use transom_view::core::geometry::{FitMode, ScaleMode, Size, desktop_request};

macro_rules! log {
    ($($t:tt)*) => { eprintln!("probe: {}", format_args!($($t)*)) };
}

/// Percent of the frame's rows repainted per engine tick (0 = idle).
const BUSY_LEVELS: [u32; 4] = [0, 10, 33, 100];

#[derive(Debug, Default)]
struct Control {
    busy_percent: AtomicU32,
}

#[derive(Debug)]
struct SyntheticEngine {
    control: Arc<Control>,
}

#[derive(Debug)]
struct ParkWaker(std::thread::Thread);

impl Waker for ParkWaker {
    fn wake(&self) {
        self.0.unpark();
    }
}

impl RdpEngine for SyntheticEngine {
    fn connect(&self, config: SessionConfig, sink: EventSink) -> Result<EngineHandle, EngineError> {
        let (tx, rx) = mpsc::channel();
        let finished = Finished::new();
        let f = finished.clone();
        let control = self.control.clone();
        let thread = std::thread::Builder::new()
            .name("synthetic-engine".into())
            .spawn(move || run_engine(config, sink, rx, control, f))
            .map_err(|e| EngineError::Init(e.to_string()))?;
        Ok(EngineHandle::new(
            tx,
            Arc::new(ParkWaker(thread.thread().clone())),
            finished,
        ))
    }
}

fn run_engine(
    config: SessionConfig,
    sink: EventSink,
    rx: mpsc::Receiver<EngineCommand>,
    control: Arc<Control>,
    finished: Finished,
) {
    let _guard = finished.guard();
    let req = config.initial;
    log!(
        "engine: connect, initial request {}x{} desktop {}% device {}%",
        req.size.width, req.size.height, req.scale.desktop, req.scale.device
    );
    let frame = SharedFrame::new(req.size);
    paint_static(&mut frame.lock());
    sink(EngineEvent::Connected {
        desktop: req.size,
        scale: req.scale,
        frame: frame.clone(),
    });
    sink(EngineEvent::ResizeAvailable);
    sink(full_update(req.size));

    let mut tick = 0u32;
    let mut updates = 0u32;
    let mut painted_px = 0u64;
    let mut last_report = Instant::now();
    let mut last_move = Instant::now() - Duration::from_secs(10);
    loop {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                EngineCommand::Disconnect => {
                    log!("engine: disconnect");
                    sink(EngineEvent::Disconnected(DisconnectReason::Local));
                    return;
                }
                EngineCommand::Layout(r) => {
                    log!(
                        "engine: layout request {}x{} desktop {}% device {}%",
                        r.size.width, r.size.height, r.scale.desktop, r.scale.device
                    );
                    {
                        let mut f = frame.lock();
                        f.resize(r.size);
                        paint_static(&mut f);
                    }
                    sink(EngineEvent::DesktopResized(r.size));
                    sink(full_update(r.size));
                }
                EngineCommand::Input(InputEvent::MouseMove { x, y }) => {
                    if last_move.elapsed() >= Duration::from_secs(1) {
                        log!("engine: input MouseMove {x},{y} (moves logged once a second)");
                        last_move = Instant::now();
                    }
                }
                EngineCommand::Input(ev) => log!("engine: input {ev:?}"),
                EngineCommand::ClipboardLocalFormats(f) => {
                    log!("engine: local clipboard offers {f:?}")
                }
                other => log!("engine: command {other:?}"),
            }
        }
        let busy = control.busy_percent.load(Ordering::Relaxed);
        if busy > 0 {
            let damage = {
                let mut f = frame.lock();
                paint_busy(&mut f, tick, busy)
            };
            painted_px += u64::from(damage.width) * u64::from(damage.height);
            tick = tick.wrapping_add(1);
            updates += 1;
            sink(EngineEvent::FrameUpdate {
                damage: vec![damage],
                video: vec![],
            });
            std::thread::park_timeout(Duration::from_millis(16));
        } else {
            std::thread::park_timeout(Duration::from_millis(250));
        }
        let elapsed = last_report.elapsed();
        if elapsed >= Duration::from_secs(2) {
            if updates > 0 {
                let s = elapsed.as_secs_f64();
                log!(
                    "engine: busy {busy}%: {:.1} updates/s, {:.1} Mpx/s painted",
                    f64::from(updates) / s,
                    painted_px as f64 / s / 1e6
                );
            }
            updates = 0;
            painted_px = 0;
            last_report = Instant::now();
        }
    }
}

fn full_update(size: Size) -> EngineEvent {
    EngineEvent::FrameUpdate {
        damage: vec![Rect::new(0, 0, size.width, size.height)],
        video: vec![],
    }
}

/// Every pixel encodes its coordinates: B = x & 255, G = y & 255,
/// R = (x >> 8 & 7) << 5 | (y >> 8 & 7) << 2 | (x >> 11 & 1) << 1 | (x ^ y) & 1
/// (the last bit a 1-pixel checkerboard, so any resampling shows). Unique for
/// frames up to 4096×2048.
fn pattern_pixel(x: u32, y: u32) -> [u8; 4] {
    let r = (((x >> 8) & 7) << 5) | (((y >> 8) & 7) << 2) | (((x >> 11) & 1) << 1) | ((x ^ y) & 1);
    [(x & 255) as u8, (y & 255) as u8, r as u8, 255]
}

fn paint_static(f: &mut FrameData) {
    let (w, h, stride) = (f.size.width, f.size.height, f.stride);
    for y in 0..h {
        let row = &mut f.pixels[y as usize * stride..][..w as usize * 4];
        for x in 0..w {
            row[x as usize * 4..][..4].copy_from_slice(&pattern_pixel(x, y));
        }
    }
}

/// Repaint a band of `percent` of the rows that moves down each tick; every pixel in
/// it changes. Returns the damage.
fn paint_busy(f: &mut FrameData, tick: u32, percent: u32) -> Rect {
    let (w, h, stride) = (f.size.width, f.size.height, f.stride);
    let band = (h * percent / 100).max(1);
    let y0 = if band >= h { 0 } else { (tick * 7) % (h - band) };
    for y in y0..y0 + band {
        let row = &mut f.pixels[y as usize * stride..][..w as usize * 4];
        for x in 0..w {
            let v = (x.wrapping_add(tick * 5) ^ y) as u8;
            row[x as usize * 4..][..4].copy_from_slice(&[v, v.wrapping_mul(3), tick as u8, 255]);
        }
    }
    Rect::new(0, y0, w, band)
}

/// (utime + stime in clock ticks, resident bytes) of this process, from /proc.
fn proc_usage() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split(' ').collect();
    let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split(' ').nth(1)?.parse().ok()?;
    Some((ticks, pages * 4096))
}

fn describe(window: &gtk::ApplicationWindow, view: &TransomView) -> String {
    let display = WidgetExt::display(window);
    let mut out = format!(
        "display {} | renderer {}",
        display.type_().name(),
        window
            .renderer()
            .map(|r| r.type_().name().to_string())
            .unwrap_or_else(|| "none".into())
    );
    if let Some(surface) = window.surface() {
        let s = surface.scale();
        out += &format!(
            "\nsurface {}x{} logical, scale {} (scale-factor {}) = {:.1}x{:.1} device px",
            surface.width(),
            surface.height(),
            s,
            surface.scale_factor(),
            f64::from(surface.width()) * s,
            f64::from(surface.height()) * s
        );
        if let Some(m) = display.monitor_at_surface(&surface) {
            let g = m.geometry();
            out += &format!(
                "\nmonitor {:?} {:?} {:?}: {}x{} at {},{} logical, scale {} (factor {}), {} mHz",
                m.connector().map(|s| s.to_string()),
                m.manufacturer().map(|s| s.to_string()),
                m.model().map(|s| s.to_string()),
                g.width(),
                g.height(),
                g.x(),
                g.y(),
                m.scale(),
                m.scale_factor(),
                m.refresh_rate()
            );
        }
        if let Ok(t) = surface.clone().downcast::<gdk::Toplevel>() {
            out += &format!(
                "\ntoplevel state {:?}, shortcuts inhibited {}",
                t.state(),
                t.is_shortcuts_inhibited()
            );
        }
    }
    out += &format!(
        "\nmonitors {} | view {}x{} logical | window active {} fullscreen {}",
        display.monitors().n_items(),
        view.width(),
        view.height(),
        window.is_active(),
        window.is_fullscreen()
    );
    out
}

fn build(app: &gtk::Application) {
    let control = Arc::new(Control::default());
    let view = TransomView::new();
    view.set_hexpand(true);
    view.set_vexpand(true);
    view.set_focusable(true);

    let info = gtk::Label::new(None);
    info.set_xalign(0.0);
    info.set_selectable(true);
    info.add_css_class("monospace");
    info.add_css_class("caption");

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let busy = gtk::Button::with_label("Busy: 0%");
    let second = gtk::Button::with_label("New window");
    let fullscreen = gtk::Button::with_label("Fullscreen");
    let inhibit = gtk::Button::with_label("Inhibit shortcuts");
    let copy = gtk::Button::with_label("Copy text");
    let copy_file = gtk::Button::with_label("Copy file");
    let paste = gtk::Button::with_label("Paste");
    for b in [&busy, &second, &fullscreen, &inhibit, &copy, &copy_file, &paste] {
        b.set_focus_on_click(false);
        buttons.append(b);
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.append(&buttons);
    content.append(&info);
    content.append(&view);

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Transom probe")
        .default_width(1200)
        .default_height(800)
        .child(&content)
        .build();

    // Keys as GTK delivers them, before the view turns them into scancodes.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(|_, keyval, keycode, state| {
        log!(
            "gtk key press keyval {:?} keycode {keycode} state {state:?}",
            keyval.name().map(|s| s.to_string())
        );
        glib::Propagation::Proceed
    });
    keys.connect_key_released(|_, keyval, keycode, _| {
        log!("gtk key release keyval {:?} keycode {keycode}", keyval.name().map(|s| s.to_string()));
    });
    window.add_controller(keys);

    {
        let control = control.clone();
        busy.connect_clicked(move |b| {
            let cur = control.busy_percent.load(Ordering::Relaxed);
            let i = BUSY_LEVELS.iter().position(|&l| l == cur).unwrap_or(0);
            let next = BUSY_LEVELS[(i + 1) % BUSY_LEVELS.len()];
            control.busy_percent.store(next, Ordering::Relaxed);
            b.set_label(&format!("Busy: {next}%"));
            log!("busy set to {next}%");
        });
    }
    // PROBE_BUSY=10 starts a load without a click, for headless runs.
    if let Some(pct) = std::env::var("PROBE_BUSY").ok().and_then(|v| v.parse::<u32>().ok()) {
        control.busy_percent.store(pct, Ordering::Relaxed);
        busy.set_label(&format!("Busy: {pct}%"));
        log!("busy set to {pct}%");
    }
    {
        let app = app.clone();
        second.connect_clicked(move |_| {
            let w = gtk::Window::builder()
                .application(&app)
                .title("Second window")
                .default_width(500)
                .default_height(300)
                .child(&gtk::Label::new(Some("A second toplevel")))
                .build();
            w.connect_close_request(|_| {
                log!("second window closed");
                glib::Propagation::Proceed
            });
            w.present();
            log!("second window presented");
        });
    }
    {
        let window = window.clone();
        fullscreen.connect_clicked(move |_| {
            if window.is_fullscreen() {
                window.unfullscreen();
            } else {
                window.fullscreen();
            }
            log!("fullscreen toggled (was {})", window.is_fullscreen());
        });
    }
    {
        let window = window.clone();
        inhibit.connect_clicked(move |_| {
            if let Some(t) = window.surface().and_then(|s| s.downcast::<gdk::Toplevel>().ok()) {
                t.inhibit_system_shortcuts(None::<&gdk::Event>);
                log!("inhibit_system_shortcuts requested; inhibited now {}", t.is_shortcuts_inhibited());
            }
        });
    }
    {
        let window = window.clone();
        copy.connect_clicked(move |_| {
            let text = format!("transom-probe {:?}", Instant::now());
            WidgetExt::display(&window).clipboard().set_text(&text);
            log!("local clipboard set to text");
        });
    }
    {
        // What Transom does when the remote copies files: a FileList of local paths,
        // which GTK serializes as text/uri-list with file:// URIs.
        let window = window.clone();
        copy_file.connect_clicked(move |_| {
            let path = glib::user_cache_dir().join("probe-clip.txt");
            if let Err(e) = std::fs::write(&path, b"transom-probe file\n") {
                log!("copy file: writing {} failed: {e}", path.display());
                return;
            }
            let list = gdk::FileList::from_array(&[gtk::gio::File::for_path(&path)]);
            let provider = gdk::ContentProvider::for_value(&list.to_value());
            match WidgetExt::display(&window).clipboard().set_content(Some(&provider)) {
                Ok(()) => log!("copy file: clipboard set to {}", path.display()),
                Err(e) => log!("copy file: set_content failed: {e}"),
            }
        });
    }
    {
        // What Transom does when the local side pastes: text, a FileList, or the
        // bytes of some other type.
        let window = window.clone();
        paste.connect_clicked(move |_| {
            let cb = WidgetExt::display(&window).clipboard();
            log!("paste: formats {}", cb.formats().to_str());
            glib::MainContext::default().spawn_local(async move {
                match cb.read_text_future().await {
                    Ok(Some(t)) => log!("paste: text, {} bytes", t.len()),
                    Ok(None) => log!("paste: no text"),
                    Err(e) => log!("paste: text failed: {e}"),
                }
                match cb.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT).await {
                    Ok(v) => match v.get::<gdk::FileList>() {
                        Ok(l) => {
                            for f in l.files() {
                                log!("paste: file uri {} path {:?}", f.uri(), f.path());
                            }
                        }
                        Err(e) => log!("paste: file list type mismatch: {e}"),
                    },
                    Err(e) => log!("paste: file list failed: {e}"),
                }
                let formats = cb.formats();
                for mime in formats.mime_types() {
                    if mime.starts_with("text/") {
                        continue;
                    }
                    match cb.read_future(&[mime.as_str()], glib::Priority::DEFAULT).await {
                        Ok((stream, got)) => {
                            let mut n = 0usize;
                            loop {
                                match stream.read_bytes_future(65536, glib::Priority::DEFAULT).await {
                                    Ok(b) if b.is_empty() => break,
                                    Ok(b) => n += b.len(),
                                    Err(e) => {
                                        log!("paste: reading {got} failed after {n} bytes: {e}");
                                        break;
                                    }
                                }
                            }
                            log!("paste: {got}, {n} bytes");
                        }
                        Err(e) => log!("paste: {mime} failed: {e}"),
                    }
                }
            });
        });
    }
    WidgetExt::display(&window).clipboard().connect_changed(|c| {
        log!("local clipboard changed: {}", c.formats().to_str());
    });
    window.connect_is_active_notify(|w| log!("window active {}", w.is_active()));
    window.connect_realize(|w| {
        if let Some(s) = w.surface() {
            s.connect_scale_factor_notify(|s| log!("surface scale-factor now {}", s.scale_factor()));
            s.connect_notify_local(Some("scale"), |s, _| log!("surface scale now {}", s.scale()));
            s.connect_notify_local(Some("state"), |s, _| {
                if let Ok(t) = s.clone().downcast::<gdk::Toplevel>() {
                    log!("toplevel state {:?}", t.state());
                }
            });
            s.connect_notify_local(Some("shortcuts-inhibited"), |s, _| {
                if let Ok(t) = s.clone().downcast::<gdk::Toplevel>() {
                    log!("shortcuts inhibited {}", t.is_shortcuts_inhibited());
                }
            });
        }
        match WidgetExt::display(w).prepare_gl() {
            Ok(()) => log!("display GL: ok"),
            Err(e) => log!("display GL: {e}"),
        }
    });

    // Frames painted, as the frame clock sees them.
    let painted = Rc::new(Cell::new(0u32));
    window.connect_map({
        let painted = painted.clone();
        move |w| {
            if let Some(fc) = w.frame_clock() {
                let painted = painted.clone();
                fc.connect_after_paint(move |_| painted.set(painted.get() + 1));
            }
        }
    });

    let mut last = (Instant::now(), proc_usage().map(|u| u.0).unwrap_or(0));
    glib::timeout_add_seconds_local(2, {
        let (window, view, info, painted) = (window.clone(), view.clone(), info.clone(), painted.clone());
        move || {
            let text = describe(&window, &view);
            info.set_label(&text);
            let now = Instant::now();
            let s = now.duration_since(last.0).as_secs_f64();
            let (ticks, rss) = proc_usage().unwrap_or((last.1, 0));
            let cpu = (ticks - last.1) as f64 / 100.0 / s * 100.0;
            log!(
                "stats: {:.1} frames/s painted, frame clock fps {:.1}, CPU {:.0}%, RSS {} MB",
                f64::from(painted.replace(0)) / s,
                window.frame_clock().map(|f| f.fps()).unwrap_or(0.0),
                cpu,
                rss / 1_000_000
            );
            last = (now, ticks);
            glib::ControlFlow::Continue
        }
    });

    window.present();
    log!("window presented");

    // Connect once the view has a size, so the initial request is a real one.
    let engine = SyntheticEngine { control };
    glib::timeout_add_local_once(Duration::from_millis(800), {
        let (window, view) = (window.clone(), view.clone());
        move || {
            log!("{}", describe(&window, &view).replace('\n', "\nprobe: "));
            let config = SessionConfig {
                host: "synthetic".into(),
                port: 3389,
                username: None,
                domain: None,
                password: None,
                security: SecurityMode::default(),
                cert_policy: CertPolicy::Verify,
                scale_mode: ScaleMode::MatchLocal,
                fit_mode: FitMode::Fit,
                clipboard: ClipboardMode::Both,
                audio: AudioMode::Off,
                microphone: false,
                kerberos: false,
                initial: desktop_request(ScaleMode::MatchLocal, Default::default(), 1.0),
                monitors: vec![],
                gateway: None,
                video_decode: Default::default(),
                redirections: Default::default(),
            };
            if let Err(e) = view.connect_session(&engine, config) {
                log!("connect failed: {e}");
            }
            view.grab_focus();
        }
    });
    view.connect_desktop_resized(|_, w, h| log!("view: desktop resized {w}x{h}"));
    view.connect_first_frame(|_| log!("view: first frame"));
}

fn main() -> glib::ExitCode {
    log!(
        "start: args {:?}, GTK {}.{}.{}",
        std::env::args().collect::<Vec<_>>(),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version()
    );
    let app = gtk::Application::builder()
        .application_id("io.github.jm2.transom.explore.Probe")
        .build();
    app.connect_activate(build);
    app.connect_shutdown(|_| log!("application shutdown"));
    let code = app.run_with_args::<&str>(&[]);
    log!("main returning {code:?}");
    code
}
