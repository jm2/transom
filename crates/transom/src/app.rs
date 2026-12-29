// SPDX-License-Identifier: GPL-3.0-or-later
//! Application setup, shared state, command line and `rdp://` / `.rdp` handling.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use transom_view::core::engine::Finished;
use transom_view::core::profile::ProfileStore;
use transom_view::core::secrecy::SecretString;
use transom_view::core::text::for_display;
use transom_view::core::trust::{TrustLoad, TrustStore};
use transom_view_freerdp::FreeRdpEngine;

use crate::session::Session;
use crate::window::MainWindow;

/// Application ID (PLAN §10.1: proposed, not final; change it here only).
pub const APP_ID: &str = "io.github.jm2.Transom";

/// App shortcuts: ⌘ on macOS (`<Meta>`; GTK's `<Primary>` means Ctrl there too),
/// Ctrl elsewhere.
///
/// Elsewhere they are disabled while a remote session has keyboard focus, because
/// Ctrl+Q, Ctrl+N… are common there. On macOS they stay local
/// ([`SHORTCUTS_STAY_LOCAL`]), by choice: ⌘ is the Mac's own modifier. With Send ⌘ as
/// Ctrl on, these keys are the ones ⌘ can't send (⌘F, ⌘N, ⌘O act here, not as Ctrl+F,
/// Ctrl+N, Ctrl+O there); the remote gets those from ⌃, which always reaches it.
pub fn app_shortcuts() -> &'static [(&'static str, &'static [&'static str])] {
    #[cfg(target_os = "macos")]
    {
        &[
            ("app.quit", &["<Meta>q"]),
            ("app.new-window", &["<Meta><Shift>n"]),
            ("win.new-connection", &["<Meta>n"]),
            ("win.import", &["<Meta>o"]),
            ("win.search", &["<Meta>f"]),
            // Mac equivalents of the Ctrl+Alt session chords (window.rs), which need
            // keys most Mac keyboards lack (Home, End, Break) and clash with
            // VoiceOver's own Ctrl+Option. ⌘↩ stands in for Ctrl+Alt+Enter, next to
            // the Mac's own ⌃⌘F; with Send ⌘ as Ctrl on, the remote's Ctrl+Enter is
            // then ⌃↩.
            (
                "win.fullscreen",
                &["<Meta>Return", "<Meta>KP_Enter", "<Meta><Control>f"],
            ),
            ("win.send-cad", &["<Meta><Alt>BackSpace"]),
            ("win.focus-chrome", &["<Meta>Escape"]),
        ]
    }
    #[cfg(not(target_os = "macos"))]
    {
        &[
            ("app.quit", &["<Control>q"]),
            ("app.new-window", &["<Control><Shift>n"]),
            ("win.new-connection", &["<Control>n"]),
            ("win.import", &["<Control>o"]),
            ("win.search", &["<Control>f"]),
        ]
    }
}

/// Whether [`app_shortcuts`] keep working while a session has keyboard focus.
pub const SHORTCUTS_STAY_LOCAL: bool = cfg!(target_os = "macos");

/// State shared by all windows.
pub struct AppState {
    pub profiles: ProfileStore,
    pub trust: RefCell<TrustStore>,
    /// The trust store couldn't be read at startup: the notice the first window shows
    /// (taken when shown), and what every certificate prompt adds for this run.
    trust_notice: RefCell<Option<TrustLoad>>,
    pub trust_warning: Option<&'static str>,
    pub engine: crate::engine::Engine,
    /// Engines still shutting down after their tab closed; awaited at exit.
    pub draining: RefCell<Vec<Finished>>,
    sessions: RefCell<Vec<Rc<Session>>>,
    windows: RefCell<Vec<Rc<MainWindow>>>,
    /// The last keyring change queued (`secret_op`), which the next one waits for.
    last_secret_op: RefCell<Option<glib::JoinHandle<()>>>,
    /// Keyring changes queued and not finished yet; `shutdown` waits for them.
    pending_secret_ops: Rc<Cell<usize>>,
    /// Send ⌘ to the remote as Ctrl (`app.command-as-ctrl`, macOS only).
    pub command_as_ctrl: Cell<bool>,
    /// `app.quit` is closing the windows (on Android, Back closes them otherwise, and
    /// not always).
    pub quitting: Cell<bool>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState").finish_non_exhaustive()
    }
}

impl AppState {
    /// Run a keyring change after the ones queued before it, so the last choice
    /// (save, forget, delete) is what stays, even when one waits on an unlock prompt.
    pub fn secret_op(&self, op: impl std::future::Future<Output = ()> + 'static) {
        let previous = self.last_secret_op.borrow_mut().take();
        let pending = self.pending_secret_ops.clone();
        pending.set(pending.get() + 1);
        let handle = glib::spawn_future_local(async move {
            if let Some(p) = previous {
                let _ = p.await;
            }
            op.await;
            pending.set(pending.get() - 1);
        });
        *self.last_secret_op.borrow_mut() = Some(handle);
    }

    fn new() -> Self {
        #[cfg(not(target_os = "android"))]
        let config = glib::user_config_dir().join("transom");
        // GTK puts GLib's directories in shared storage, where a computer connected by
        // USB can write: not the place to keep which certificates are trusted.
        #[cfg(target_os = "android")]
        let config = glib::home_dir().join("transom");
        let trust_path = config.join("known-hosts.toml");
        // A file that can't be parsed is moved aside (never over an earlier copy); one
        // that can't be read is left alone and nothing is saved this run, rather than
        // carrying on with an empty store saved over the real one. Either way the
        // first window says so: a server that was trusted before now gets the
        // first-visit prompt, not the changed-certificate warning.
        let (trust, load) = TrustStore::open(&trust_path);
        let trust_warning = match &load {
            TrustLoad::Loaded => None,
            TrustLoad::Reset { moved_to, error } => {
                match moved_to {
                    Some(to) => tracing::error!(
                        "{}: {error}; moved to {}",
                        trust_path.display(),
                        to.display()
                    ),
                    None => tracing::error!("{}: {error}", trust_path.display()),
                }
                Some(
                    "The certificates you trusted before were set aside at startup (the \
                     file was damaged), so Transom can't tell whether this one changed.",
                )
            }
            TrustLoad::Unavailable { error } => {
                tracing::error!(
                    "{}: {error}; certificates won't be remembered this run",
                    trust_path.display()
                );
                Some(
                    "The certificates you trusted before couldn't be read, so Transom \
                     can't tell whether this one changed, nor remember it.",
                )
            }
        };
        Self {
            profiles: ProfileStore::new(config.join("profiles")),
            trust: RefCell::new(trust),
            trust_notice: RefCell::new(Some(load).filter(|l| *l != TrustLoad::Loaded)),
            trust_warning,
            engine: crate::engine::Engine::new(
                glib::user_cache_dir().join("transom").join("freerdp"),
            ),
            draining: RefCell::new(Vec::new()),
            sessions: RefCell::new(Vec::new()),
            windows: RefCell::new(Vec::new()),
            last_secret_op: RefCell::new(None),
            pending_secret_ops: Rc::new(Cell::new(0)),
            command_as_ctrl: Cell::new(cfg!(target_os = "macos")),
            quitting: Cell::new(false),
        }
    }

    pub fn add_session(&self, s: Rc<Session>) {
        self.sessions.borrow_mut().push(s);
    }

    /// A session started or ended: Android keeps the app and its network running in the
    /// background only while it's told there is one.
    pub fn sessions_changed(&self) {
        #[cfg(target_os = "android")]
        transom_android::set_sessions(
            self.sessions
                .borrow()
                .iter()
                .filter(|s| s.running.get())
                .count(),
        );
    }

    pub fn session_for(&self, child: &gtk::Widget) -> Option<Rc<Session>> {
        self.sessions
            .borrow()
            .iter()
            .find(|s| s.root.upcast_ref::<gtk::Widget>() == child)
            .cloned()
    }

    pub fn take_session(&self, child: &gtk::Widget) -> Option<Rc<Session>> {
        let mut v = self.sessions.borrow_mut();
        let i = v
            .iter()
            .position(|s| s.root.upcast_ref::<gtk::Widget>() == child)?;
        Some(v.remove(i))
    }

    pub fn window_for(&self, widget: &impl IsA<gtk::Widget>) -> Option<Rc<MainWindow>> {
        let root = widget.root()?;
        self.windows
            .borrow()
            .iter()
            .find(|w| w.window.upcast_ref::<gtk::Root>() == &root)
            .cloned()
    }

    #[cfg(target_os = "android")]
    pub fn has_window(&self, w: &MainWindow) -> bool {
        self.windows.borrow().iter().any(|x| std::ptr::eq(&**x, w))
    }

    pub fn forget_window(&self, w: &MainWindow) {
        self.windows.borrow_mut().retain(|x| !std::ptr::eq(&**x, w));
    }

    pub fn refresh_all(&self) {
        for w in self.windows.borrow().iter() {
            w.refresh();
        }
    }

    /// Close every session and wait (bounded) for the engines to exit, so FreeRDP
    /// is never torn down by process exit.
    fn shutdown(&self) {
        for s in self.sessions.take() {
            s.close();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        for f in self.draining.borrow_mut().drain(..) {
            let left = deadline.saturating_duration_since(Instant::now());
            if !f.wait(left) {
                tracing::warn!("an RDP engine did not shut down in time");
            }
        }
        // Let queued keyring changes finish (a forgotten password must not stay
        // saved because the app quit first). The main loop has stopped, so run its
        // context here, bounded: a keyring that waits on an unlock prompt can't hold
        // up the exit for long.
        let ctx = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.pending_secret_ops.get() > 0 && Instant::now() < deadline {
            if !ctx.iteration(false) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if self.pending_secret_ops.get() > 0 {
            tracing::warn!("a saved-password change didn't finish before exit");
        }
    }
}

pub fn new_window(app: &adw::Application, state: &Rc<AppState>) -> Rc<MainWindow> {
    let w = MainWindow::new(app, state.clone());
    state.windows.borrow_mut().push(w.clone());
    // A trust store that couldn't be read: said in the first window, once it's shown.
    if let Some(load) = state.trust_notice.borrow_mut().take() {
        let (window, path) = (w.window.clone(), state.trust.borrow().path().to_owned());
        glib::idle_add_local_once(move || {
            crate::dialogs::trust_store_problem(&window, &path, &load)
        });
    }
    w
}

fn active_window(app: &adw::Application, state: &Rc<AppState>) -> Rc<MainWindow> {
    let current = app.active_window();
    let found = current.and_then(|cw| {
        state
            .windows
            .borrow()
            .iter()
            .find(|w| w.window.upcast_ref::<gtk::Window>() == &cw)
            .cloned()
    });
    found.unwrap_or_else(|| {
        let w = new_window(app, state);
        w.window.present();
        w
    })
}

/// See the `connect_open` handler in [`run`]: only macOS routes files through `open`.
#[cfg(target_os = "macos")]
const OPEN_FLAGS: gio::ApplicationFlags = gio::ApplicationFlags::HANDLES_OPEN;
#[cfg(not(target_os = "macos"))]
const OPEN_FLAGS: gio::ApplicationFlags = gio::ApplicationFlags::empty();

/// Imports a `.rdp` file; `fallback` names it if it has no basename.
fn open_rdp_file(
    w: &Rc<MainWindow>,
    file: &gio::File,
    fallback: &str,
    password: Option<SecretString>,
) {
    let name = file
        .basename()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_else(|| fallback.to_owned());
    let (w, file) = (w.clone(), file.clone());
    glib::spawn_future_local(async move {
        match crate::window::read_rdp_file(&file).await {
            Ok(bytes) => w.open_rdp_bytes(&bytes, &name, password),
            // GIO's message can name the file's full path.
            Err(e) => w.toast(&for_display(&format!("Couldn't open {name}: {e}"))),
        }
    });
}

/// The key the invoking process adds to the command line's options when it had a `--`
/// ([`separator_given`]). Not an option, so it can't be given on the command line.
const SEPARATOR_KEY: &str = "transom-separator-given";

/// Whether this process's own command line has a `--` (`args` with the program name).
///
/// GOption drops the `--` when nothing after it looks like an option, so the instance
/// that handles the command line can't always see it; and on Windows GApplication
/// reads the process's command line itself, ignoring what it's given, so it can't be
/// trimmed beforehand either. Only whether a `--` is there is taken from here, never
/// which arguments follow it: the handlers put it before the link, where nothing in
/// the link can move it, but Rust and Windows split the rest of a command line
/// slightly differently.
fn separator_given(args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    args.into_iter().skip(1).any(|a| a == "--")
}

/// The addresses, links and files on a command line (`args` without the program
/// name), and how many arguments were refused. GOption has already taken
/// `--password-file` out, but skip it here too.
///
/// After `--` nothing is an option, and only one argument is a target. The Windows
/// handlers run `transom.exe -- "%1"`: a link with a quote in it can't add
/// `--password-file` (which would send that file's first line to the link's server as
/// the password), and when a launcher doesn't escape the quotes, splitting the link
/// into more arguments, those aren't opened: reading a file on another computer's
/// share (`rdp://x" "\\attacker.example\s\a.rdp`) sends it the user's Windows
/// sign-in response, before any dialog. `separator`: the command line had a `--`
/// that GOption dropped ([`separator_given`]); then only the first target is opened.
fn command_line_targets(
    args: impl IntoIterator<Item = String>,
    separator: bool,
) -> (Vec<String>, usize) {
    let mut targets = Vec::new();
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        if a == "--" {
            targets.extend(args.next());
            return (targets, args.count());
        }
        if a == "--password-file" {
            args.next(); // consumed by handle-local-options
            continue;
        }
        if a.starts_with("--password-file=") {
            continue;
        }
        targets.push(a);
    }
    let refused = if separator {
        targets.split_off(targets.len().min(1)).len()
    } else {
        0
    };
    (targets, refused)
}

pub fn run() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        // Command line, not HANDLES_OPEN: GIO's GFile parsing mangles Microsoft-style
        // links (rdp://full%20address=s:host:port&… becomes rdp://full%20address=s:0/),
        // so rdp:// arguments must be read raw. macOS also needs HANDLES_OPEN (below).
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE | OPEN_FLAGS)
        .build();
    app.add_main_option(
        "password-file",
        glib::Char::from(0),
        glib::OptionFlags::NONE,
        glib::OptionArg::Filename,
        "Read the password for an address given on the command line from FILE",
        Some("FILE"),
    );
    // In the invoking process, which passes its options on to the one that handles
    // the command line (the first Transom running).
    app.connect_handle_local_options(|_, options| {
        if separator_given(std::env::args_os()) {
            options.insert(SEPARATOR_KEY, true);
        }
        std::ops::ControlFlow::Continue(())
    });
    let state: Rc<RefCell<Option<Rc<AppState>>>> = Rc::new(RefCell::new(None));
    let st = state.clone();
    app.connect_startup(move |app| {
        let s = Rc::new(AppState::new());
        *st.borrow_mut() = Some(s.clone());
        setup_app_actions(app, &s);
    });
    let st = state.clone();
    app.connect_activate(move |app| {
        let Some(s) = st.borrow().clone() else { return };
        // On Android, each comes from a new activity, which needs a window of its own.
        if cfg!(target_os = "android") {
            new_window(app, &s).window.present();
        } else {
            active_window(app, &s).window.present();
        }
    });
    let st = state.clone();
    app.connect_command_line(move |app, cmd| {
        let Some(s) = st.borrow().clone() else {
            return glib::ExitCode::FAILURE;
        };
        let separator = cmd
            .options_dict()
            .lookup::<bool>(SEPARATOR_KEY)
            .ok()
            .flatten()
            .unwrap_or(false);
        let (targets, refused) = command_line_targets(
            cmd.arguments()
                .into_iter()
                .skip(1)
                .map(|a| a.to_string_lossy().into_owned()),
            separator,
        );
        let w = active_window(app, &s);
        w.window.present();
        if refused > 0 {
            w.toast(&format!(
                "Opened only the first file or link handed to Transom; {refused} more \
                 argument{} ignored (a link with quotes in it can look like several)",
                if refused == 1 { " was" } else { "s were" }
            ));
        }
        // --password-file belongs to this invocation only: read it here, in the primary
        // instance (relative to the invoking process's directory), and give it to the
        // first address or file of this command line. Never kept for later links.
        let mut password = None;
        if let Some(path) = cmd
            .options_dict()
            .lookup::<PathBuf>("password-file")
            .ok()
            .flatten()
        {
            let path = match cmd.cwd() {
                Some(cwd) if path.is_relative() => cwd.join(path),
                _ => path,
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    password = Some(SecretString::from(
                        text.lines().next().unwrap_or("").to_string(),
                    ));
                }
                Err(e) => {
                    w.toast(&format!("Couldn't read {}: {e}", path.display()));
                    return glib::ExitCode::from(2);
                }
            }
            if targets.is_empty() {
                w.toast("--password-file needs an address or .rdp file to go with it");
            }
        }
        for t in targets {
            let password = password.take();
            if t.to_ascii_lowercase().starts_with("rdp://") {
                open_link(&w, &t, password);
            } else {
                open_rdp_file(&w, &cmd.create_file_for_arg(&t), &t, password);
            }
        }
        glib::ExitCode::SUCCESS
    });
    // macOS delivers Finder's "Open With" (and `open file.rdp`) as an Apple Event,
    // which GTK forwards to the open signal, never to the command line. rdp:// links
    // (kAEGetURL) come through transom-macos instead (below).
    #[cfg(target_os = "macos")]
    {
        let st = state.clone();
        app.connect_open(move |app, files, _hint| {
            let Some(s) = st.borrow().clone() else { return };
            let w = active_window(app, &s);
            w.window.present();
            for file in files {
                if file.has_uri_scheme("rdp") {
                    open_link(&w, &file.uri(), None);
                } else {
                    open_rdp_file(&w, file, &file.uri(), None);
                }
            }
        });
    }
    let st = state.clone();
    app.connect_shutdown(move |_| {
        if let Some(s) = st.borrow().as_ref() {
            s.shutdown();
        }
    });

    // macOS delivers links as Apple Events, which GTK doesn't forward (see
    // transom-macos). Registered before the app runs, so the link an app launch was
    // started for isn't missed; the handler runs on the main thread.
    #[cfg(target_os = "macos")]
    {
        let app = app.downgrade();
        let st = state.clone();
        transom_macos::on_open_url(move |url| {
            let (app, st) = (app.clone(), st.clone());
            // From the main loop: at launch the event can come before startup.
            glib::idle_add_local_once(move || {
                let (Some(app), Some(s)) = (app.upgrade(), st.borrow().clone()) else {
                    tracing::warn!("a link arrived before the app started; ignored");
                    return;
                };
                let w = active_window(&app, &s);
                w.window.present();
                open_link(&w, &url, None);
            });
            // The event is handled inside GDK's NSRunLoop wait, which an idle source
            // added from this thread doesn't interrupt: without a wakeup the link waits
            // for the next unrelated event (mouse, focus) when the app is already running.
            glib::MainContext::default().wakeup();
        });
    }

    #[cfg(target_os = "android")]
    watch_android(&app, &state);

    crate::dev::install(&app);
    app.run()
}

/// What Android asks for comes on its own threads: handle it in the main loop.
#[cfg(target_os = "android")]
fn watch_android(app: &adw::Application, state: &Rc<RefCell<Option<Rc<AppState>>>>) {
    use glib::thread_guard::ThreadGuard;
    use transom_android::Event;

    let main = std::sync::Arc::new(ThreadGuard::new((app.downgrade(), state.clone())));
    transom_android::on_event(move |event| {
        let main = main.clone();
        glib::idle_add_once(move || {
            let (app, state) = main.get_ref();
            let (Some(app), Some(state)) = (app.upgrade(), state.borrow().clone()) else {
                return;
            };
            match event {
                Event::Link(link) => open_link(&active_window(&app, &state), &link, None),
                Event::File { name, content } => {
                    active_window(&app, &state).open_rdp_bytes(&content, &name, None)
                }
                Event::Disconnect => {
                    let windows = state.windows.borrow().clone();
                    windows.iter().for_each(|w| w.close_sessions());
                }
            }
        });
    });
}

/// Connect to an `rdp://` link (command line, desktop handler, or macOS), after
/// confirmation: links come from web pages and mail.
fn open_link(w: &Rc<MainWindow>, link: &str, password: Option<SecretString>) {
    match transom_view::core::rdpfile::RdpFile::from_uri(link)
        .ok()
        .and_then(|f| transom_view::core::profile::Profile::from_rdp(&f))
    {
        Some(p) => w.open_untrusted(p, "a link", password),
        None => {
            // Don't echo a whole hostile link into the UI, or its hidden characters.
            let link = for_display(link);
            let shown: String = link.chars().take(80).collect();
            let more = if link.chars().count() > 80 { "…" } else { "" };
            w.toast(&format!("Invalid link: {shown}{more}"));
        }
    }
}

fn setup_app_actions(app: &adw::Application, state: &Rc<AppState>) {
    let quit = gio::SimpleAction::new("quit", None);
    let s = state.clone();
    quit.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| {
            s.quitting.set(true);
            for w in app.windows() {
                w.close();
            }
            app.quit();
        }
    ));
    app.add_action(&quit);

    let new_win = gio::SimpleAction::new("new-window", None);
    let s = state.clone();
    new_win.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| new_window(&app, &s).window.present()
    ));
    app.add_action(&new_win);

    let about = gio::SimpleAction::new("about", None);
    about.connect_activate(glib::clone!(
        #[weak]
        app,
        move |_, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Transom")
                .application_icon(APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments("A focused, HiDPI-correct remote desktop client")
                .license_type(gtk::License::Gpl30)
                .website("https://github.com/jm2/transom")
                .build();
            dialog.add_credit_section(
                Some("Built on"),
                &[&format!("FreeRDP {}", FreeRdpEngine::freerdp_version())],
            );
            dialog.present(app.active_window().as_ref());
        }
    ));
    app.add_action(&about);

    // macOS: ⌘C, ⌘V… reach the remote as Ctrl+C, Ctrl+V (default), or as Win+C…
    if cfg!(target_os = "macos") {
        let action = gio::SimpleAction::new_stateful(
            "command-as-ctrl",
            None,
            &state.command_as_ctrl.get().to_variant(),
        );
        let st = Rc::downgrade(state);
        action.connect_activate(move |a, _| {
            let on = !a.state().and_then(|v| v.get::<bool>()).unwrap_or(true);
            a.set_state(&on.to_variant());
            if let Some(s) = st.upgrade() {
                s.command_as_ctrl.set(on);
                for session in s.sessions.borrow().iter() {
                    session.set_command_as_ctrl(on);
                }
            }
        });
        app.add_action(&action);
    }

    for (action, accels) in app_shortcuts() {
        app.set_accels_for_action(action, accels);
    }
}

#[cfg(test)]
mod tests {
    use super::{command_line_targets, separator_given};

    /// What the instance handling the command line gets, from `args` as typed: GOption
    /// takes the options out, and the `--` when nothing after it looks like one.
    fn targets(args: &[&str]) -> (Vec<String>, usize) {
        let separator = separator_given(
            std::iter::once("transom")
                .chain(args.iter().copied())
                .map(std::ffi::OsString::from),
        );
        let mut parsed: Vec<String> = Vec::new();
        let mut it = args.iter();
        while let Some(&a) = it.next() {
            if a == "--" {
                parsed.push(a.into());
                parsed.extend(it.by_ref().map(|a| a.to_string()));
            } else if a == "--password-file" {
                it.next();
            } else if !a.starts_with("--password-file=") {
                parsed.push(a.into());
            }
        }
        if let Some(i) = parsed.iter().position(|a| a == "--")
            && !parsed[i + 1..].iter().any(|a| a.starts_with('-'))
        {
            parsed.remove(i);
        }
        command_line_targets(parsed, separator)
    }

    #[test]
    fn password_file_is_not_a_target() {
        assert_eq!(
            targets(&["--password-file", "pw.txt", "pc.example"]),
            (vec!["pc.example".into()], 0)
        );
        assert_eq!(
            targets(&["--password-file=pw.txt", "a.rdp"]),
            (vec!["a.rdp".into()], 0)
        );
        // Also when GOption leaves it in.
        assert_eq!(
            command_line_targets(["--password-file=pw".into(), "a.rdp".into()], false),
            (vec!["a.rdp".into()], 0)
        );
    }

    #[test]
    fn nothing_after_double_dash_is_an_option() {
        assert_eq!(
            targets(&["--", "rdp://full%20address=s:pc"]),
            (vec!["rdp://full%20address=s:pc".into()], 0)
        );
        assert_eq!(
            targets(&["--", "--password-file", "x"]),
            (vec!["--password-file".into()], 1)
        );
        assert_eq!(targets(&["--", "--"]), (vec!["--".into()], 0));
    }

    #[test]
    fn only_one_target_after_double_dash() {
        // What `transom.exe -- "%1"` gets from a link with quotes in it: the extra
        // arguments are refused, a password file and a share on another computer
        // among them, whether GOption keeps the `--` or drops it.
        assert_eq!(
            targets(&["--", "rdp://a", "--password-file=C:\\secret.txt", "b"]),
            (vec!["rdp://a".into()], 2)
        );
        assert_eq!(
            targets(&["--", "rdp://x", "\\\\attacker.example\\s\\a.rdp"]),
            (vec!["rdp://x".into()], 1)
        );
        assert_eq!(
            targets(&["--password-file", "pw", "--", "a.rdp", "b.rdp", "c.rdp"]),
            (vec!["a.rdp".into()], 2)
        );
        assert_eq!(targets(&["--"]), (vec![], 0));
        // The `--` itself is looked for only in the process's own command line.
        assert!(separator_given(["transom.exe", "--", "x"].map(Into::into)));
        assert!(!separator_given(["--", "x"].map(Into::into)));
        assert!(!separator_given(
            ["transom.exe", "x", "---"].map(Into::into)
        ));
    }

    #[test]
    fn several_targets_without_double_dash_still_open() {
        // Linux desktop entries run `transom %U`, which can pass several files or
        // links; macOS passes them as open events, not arguments.
        assert_eq!(
            targets(&["/home/u/a.rdp", "rdp://b"]),
            (vec!["/home/u/a.rdp".into(), "rdp://b".into()], 0)
        );
    }
}
