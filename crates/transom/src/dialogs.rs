// SPDX-License-Identifier: GPL-3.0-or-later
//! Certificate, credential, RD Gateway message and profile-editor dialogs.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use transom_view::core::config::GatewayConfig;
use transom_view::core::config::{AudioMode, CertPolicy, ClipboardMode, SecurityMode};
use transom_view::core::engine::{CertDecision, CertPrompt, GatewayMessage};
use transom_view::core::geometry::{FitMode, ScaleMode};
use transom_view::core::profile::{Gateway, Profile};
use transom_view::core::rdpfile::{split_host_port, valid_host};
use transom_view::core::secrecy::SecretString;
use transom_view::core::text::for_display;
use transom_view::core::trust::{TrustLoad, TrustStatus};

/// Ask whether to trust a certificate the system CA couldn't validate.
///
/// The default and close responses cancel: the prompt can appear in the middle of a
/// session (after a redirection, or through a gateway) while the user is typing, and
/// Enter must not trust a certificate for good. A *changed* certificate is the
/// dangerous case: trusting it is styled destructive. `store_warning`: the trust store
/// couldn't be read at startup (see `AppState`); `can_remember`: whether trusting it
/// for good is offered at all.
pub fn certificate(
    parent: &impl IsA<gtk::Widget>,
    prompt: &CertPrompt,
    status: &TrustStatus,
    store_warning: Option<&str>,
    can_remember: bool,
    done: impl FnOnce(CertDecision) + 'static,
) {
    let info = &prompt.info;
    // The certificate's names come from the server: drop the characters that could
    // make them read as something else, or add lines (a fake SHA-256 line, say).
    let host = for_display(&info.host);
    let (heading, body) = match status {
        TrustStatus::Changed { .. } => (
            "Server Identity Changed".to_string(),
            format!(
                "The certificate presented by {host} is different from the one you trusted \
                 before. This can happen after a reinstall or certificate renewal, but it \
                 can also mean someone is intercepting the connection.\n\nOnly continue if \
                 you know why it changed.",
            ),
        ),
        _ => (
            "Unverified Server".to_string(),
            format!(
                "The identity of {host} can't be verified automatically. Compare the \
                 fingerprint below with the one shown on the server (for GNOME Remote \
                 Desktop: Settings › System › Remote Desktop, or grdctl status).",
            ),
        ),
    };
    let body = match store_warning {
        Some(w) => format!("{body}\n\n{w}"),
        None => body,
    };
    let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));

    let details = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let mut lines = vec![
        ("Subject", info.subject.clone()),
        ("Issuer", info.issuer.clone()),
        ("SHA-256", info.fingerprint_sha256.clone()),
    ];
    if let TrustStatus::Changed { previous } = status {
        lines.push(("Previously", previous.clone()));
    }
    for (k, v) in lines {
        let label = gtk::Label::builder()
            .label(format!(
                "<b>{k}</b>\n<tt>{}</tt>",
                glib::markup_escape_text(&for_display(&v))
            ))
            .use_markup(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::Char)
            .selectable(true)
            .xalign(0.0)
            .build();
        details.append(&label);
    }
    dialog.set_extra_child(Some(&details));

    dialog.add_response("cancel", "_Cancel");
    dialog.add_response("once", "Connect _Once");
    if can_remember {
        dialog.add_response("trust", "_Trust and Connect");
        dialog.set_response_appearance(
            "trust",
            match status {
                TrustStatus::Changed { .. } => adw::ResponseAppearance::Destructive,
                _ => adw::ResponseAppearance::Suggested,
            },
        );
    }
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("cancel"));
    let done = RefCell::new(Some(done));
    dialog.connect_response(None, move |_, response| {
        let d = match response {
            "trust" => CertDecision::AcceptAndRemember,
            "once" => CertDecision::AcceptOnce,
            _ => CertDecision::Reject,
        };
        if let Some(f) = done.borrow_mut().take() {
            f(d);
        }
    });
    dialog.present(Some(parent));
}

/// Show a message from the RD Gateway: terms to accept or decline before the connection
/// goes on (`consent_required`), or a notice. `done` gets whether the user accepted
/// (always true for a notice).
///
/// The text is the gateway's: shown as plain text, never markup, without the
/// characters that could make it read as something else (the engine has removed them),
/// in a box of its own below Transom's words. As for a certificate, the default and
/// close responses decline: the message can arrive while the user is typing, and Enter
/// must not accept terms nobody read.
pub fn gateway_message(
    parent: &impl IsA<gtk::Widget>,
    msg: &GatewayMessage,
    done: impl FnOnce(bool) + 'static,
) {
    let gateway = for_display(&msg.gateway);
    let consent = msg.consent_required;
    let (heading, body) = if consent {
        (
            "Accept the RD Gateway's Terms?",
            format!(
                "The RD Gateway {gateway} asks you to accept these terms before you \
                 connect. If you decline, the connection ends."
            ),
        )
    } else {
        (
            "Message from the RD Gateway",
            format!("The RD Gateway {gateway} sent this message."),
        )
    };
    let dialog = adw::AlertDialog::new(Some(heading), Some(&body));
    // A read-only text view: plain text by construction, selectable and scrollable from
    // the keyboard, and (unlike a selectable label) not all selected when it gets focus.
    let text = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(12)
        .right_margin(12)
        .build();
    text.buffer().set_text(&msg.text);
    // A long text scrolls rather than growing the dialog past the window.
    let scroller = gtk::ScrolledWindow::builder()
        .child(&text)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(320)
        .build();
    scroller.add_css_class("card");
    scroller.set_overflow(gtk::Overflow::Hidden); // the card's rounded corners
    dialog.set_extra_child(Some(&scroller));
    if consent {
        dialog.add_response("decline", "_Decline");
        dialog.add_response("accept", "_Accept");
        dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
        dialog.set_close_response("decline");
        dialog.set_default_response(Some("decline"));
    } else {
        dialog.add_response("ok", "_OK");
        dialog.set_close_response("ok");
        dialog.set_default_response(Some("ok"));
    }
    let done = RefCell::new(Some(done));
    dialog.connect_response(None, move |_, response| {
        if let Some(f) = done.borrow_mut().take() {
            f(!consent || response == "accept");
        }
    });
    dialog.present(Some(parent));
}

/// Tell the user that the trust store at `path` couldn't be used at startup (see
/// `TrustStore::open`).
pub fn trust_store_problem(parent: &impl IsA<gtk::Widget>, path: &Path, load: &TrustLoad) {
    let (heading, body) = match load {
        TrustLoad::Loaded => return,
        TrustLoad::Reset { moved_to, error } => (
            "Trusted Certificates Set Aside",
            format!(
                "The list of server certificates you chose to trust couldn't be read, so \
                 {} and a new list started.\n\nUntil you trust them again, servers you \
                 trusted before are shown as unverified, and a changed certificate \
                 looks like a new one: compare fingerprints carefully.\n\n{error}",
                match moved_to {
                    Some(to) => format!("it was moved to {}", to.display()),
                    None => format!(
                        "another Transom window moved it aside (a copy is kept in {})",
                        path.parent().unwrap_or(path).display()
                    ),
                }
            ),
        ),
        TrustLoad::Unavailable { error } => (
            "Trusted Certificates Unavailable",
            format!(
                "The list of server certificates you chose to trust ({}) couldn't be \
                 read: {error}\n\nUntil Transom is restarted with it readable, servers \
                 you trusted before are shown as unverified, a changed certificate looks \
                 like a new one, and certificates can't be remembered. The file is left \
                 as it is.",
                path.display()
            ),
        ),
    };
    let dialog = adw::AlertDialog::new(Some(heading), Some(&body));
    dialog.add_response("close", "_Close");
    dialog.present(Some(parent));
}

/// Entered credentials.
#[derive(Debug)]
pub struct EnteredCredentials {
    pub username: String,
    pub domain: Option<String>,
    pub password: SecretString,
    pub remember: bool,
}

/// What a credentials prompt shows.
#[derive(Debug)]
pub struct CredentialPrompt<'a> {
    /// Who is asking ("pc.example", "the RD Gateway gw.example").
    pub target: &'a str,
    pub username: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub can_remember: bool,
    pub failed_before: bool,
    /// Shown below the request (a server that declined NLA).
    pub warning: Option<&'a str>,
}

/// Ask for a user name and password. `None` = cancelled.
pub fn credentials(
    parent: &impl IsA<gtk::Widget>,
    prompt: CredentialPrompt<'_>,
    done: impl FnOnce(Option<EnteredCredentials>) + 'static,
) {
    let CredentialPrompt {
        target,
        username,
        domain,
        can_remember,
        failed_before,
        warning,
    } = prompt;
    let mut body = if failed_before {
        format!("The user name or password for {target} wasn't accepted. Try again.")
    } else {
        format!("Log in to {target}.")
    };
    if let Some(w) = warning {
        body = format!("{body}\n\n{w}");
    }
    let dialog = adw::AlertDialog::new(Some("Authentication Required"), Some(&body));
    let group = adw::PreferencesGroup::new();
    let user = adw::EntryRow::builder()
        .title("User Name")
        .text(username.unwrap_or_default())
        .build();
    let dom = adw::EntryRow::builder()
        .title("Domain (optional)")
        .text(domain.unwrap_or_default())
        .build();
    let pass = adw::PasswordEntryRow::builder().title("Password").build();
    // Storing a password is opt-in.
    let remember = adw::SwitchRow::builder()
        .title("Remember Password")
        .active(false)
        .sensitive(can_remember)
        .build();
    group.add(&user);
    group.add(&dom);
    group.add(&pass);
    if can_remember {
        group.add(&remember);
    }
    dialog.set_extra_child(Some(&group));
    dialog.add_response("cancel", "_Cancel");
    dialog.add_response("login", "_Log In");
    dialog.set_response_appearance("login", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("login"));
    dialog.set_close_response("cancel");
    // Enter in the password field activates the default response ("login").
    pass.set_activates_default(true);
    let first: gtk::Widget = if username.is_some_and(|u| !u.is_empty()) {
        pass.clone().upcast()
    } else {
        user.clone().upcast()
    };
    let done = RefCell::new(Some(done));
    dialog.connect_response(None, move |_, response| {
        let result = (response == "login").then(|| EnteredCredentials {
            username: user.text().to_string(),
            domain: Some(dom.text().to_string()).filter(|d| !d.is_empty()),
            password: SecretString::from(pass.text().to_string()),
            remember: can_remember && remember.is_active(),
        });
        if let Some(f) = done.borrow_mut().take() {
            f(result);
        }
    });
    dialog.present(Some(parent));
    // Only a widget in a window takes focus.
    first.grab_focus();
}

/// Ask before connecting to a session that came from a file or link (anyone can send
/// one). Shows where it goes, and what it would share; the clipboard and microphone
/// stay off unless the user turns them on. `None` = cancelled.
///
/// Returns the dialog so automated checks can answer it (see `MainWindow`).
pub fn confirm_untrusted(
    parent: &impl IsA<gtk::Widget>,
    profile: Profile,
    source: &str,
    done: impl FnOnce(Option<Profile>) + 'static,
) -> adw::AlertDialog {
    // Everything shown here comes from the file or link: drop the control, bidi and
    // invisible characters that could make a name read as something else.
    let heading = format!("Connect to {}?", for_display(&profile.host));
    let body = format!(
        "This connection comes from {}. Connect only if you trust where it came from.",
        for_display(source)
    );
    let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
    let group = adw::PreferencesGroup::new();
    // Rows are plain text (no markup).
    let row = |title: &str, value: &str| {
        let r = adw::ActionRow::builder()
            .title(title)
            .subtitle(for_display(value))
            .use_markup(false)
            .subtitle_selectable(true)
            .build();
        r.add_css_class("property");
        group.add(&r);
    };
    row("Computer", &profile.address());
    if let Some(u) = profile.username.as_deref().filter(|u| !u.is_empty()) {
        match profile.domain.as_deref().filter(|d| !d.is_empty()) {
            Some(d) => row("User", &format!("{d}\\{u}")),
            None => row("User", u),
        }
    }
    if let Some(g) = profile.gateway.as_ref().filter(|g| !g.host.is_empty()) {
        let gw = transom_view::core::rdpfile::join_host_port(&g.host, g.port);
        row(
            if g.same_credentials {
                "RD Gateway (receives your password too)"
            } else {
                "RD Gateway"
            },
            &gw,
        );
    }
    let clipboard = adw::SwitchRow::builder()
        .title("Share Clipboard")
        .subtitle("Copy and paste between this computer and the remote one")
        .active(false)
        .build();
    let wants_clipboard = profile.clipboard != ClipboardMode::Off;
    if wants_clipboard {
        group.add(&clipboard);
    }
    let mic = adw::SwitchRow::builder()
        .title("Use Microphone")
        .active(false)
        .build();
    if profile.microphone {
        group.add(&mic);
    }
    dialog.set_extra_child(Some(&group));
    dialog.add_response("cancel", "_Cancel");
    dialog.add_response("connect", "C_onnect");
    dialog.set_response_appearance("connect", adw::ResponseAppearance::Suggested);
    // Enter doesn't connect: the user should read this first.
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let wants_mic = profile.microphone;
    let pending = RefCell::new(Some((done, profile)));
    dialog.connect_response(None, move |_, response| {
        let Some((f, mut profile)) = pending.borrow_mut().take() else {
            return;
        };
        if response != "connect" {
            f(None);
            return;
        }
        if !(wants_clipboard && clipboard.is_active()) {
            profile.clipboard = ClipboardMode::Off;
        }
        profile.microphone = wants_mic && mic.is_active();
        f(Some(profile));
    });
    dialog.present(Some(parent));
    dialog
}

/// Profile editor outcome.
pub enum EditorResult {
    Saved(Box<Profile>),
    Deleted(String),
    /// Forget the profile's saved password (the dialog stays open), then call back
    /// with the outcome.
    ForgetPassword(String, Box<dyn FnOnce(Result<(), String>)>),
}

const SCALE_CHOICES: &[(&str, ScaleMode)] = &[
    ("Match This Display (Sharpest)", ScaleMode::MatchLocal),
    ("Fixed 100%", ScaleMode::Fixed(100)),
    ("Fixed 125%", ScaleMode::Fixed(125)),
    ("Fixed 150%", ScaleMode::Fixed(150)),
    ("Fixed 200%", ScaleMode::Fixed(200)),
    ("Legacy (Stretch 100%)", ScaleMode::Legacy100),
];
const CLIPBOARD_CHOICES: &[(&str, ClipboardMode)] = &[
    ("Both Directions", ClipboardMode::Both),
    ("Only to Remote", ClipboardMode::ToRemote),
    ("Only from Remote", ClipboardMode::FromRemote),
    ("Off", ClipboardMode::Off),
];
const AUDIO_CHOICES: &[(&str, AudioMode)] = &[
    ("Play on This Computer", AudioMode::Local),
    ("Play on Remote Computer", AudioMode::Remote),
    ("Off", AudioMode::Off),
];
const SECURITY_CHOICES: &[(&str, SecurityMode)] = &[
    ("Automatic", SecurityMode::Negotiate),
    ("NLA Only", SecurityMode::Nla),
    ("TLS Only", SecurityMode::Tls),
    ("Allow Legacy RDP Security", SecurityMode::Rdp),
];

fn combo<T: PartialEq + Copy>(title: &str, choices: &[(&str, T)], current: T) -> adw::ComboRow {
    let model = gtk::StringList::new(&choices.iter().map(|(l, _)| *l).collect::<Vec<_>>());
    let row = adw::ComboRow::builder().title(title).model(&model).build();
    row.set_selected(choices.iter().position(|(_, v)| *v == current).unwrap_or(0) as u32);
    row
}

/// The name, host and port to save from the editor's Name, Host and Port. Either
/// field can stand in for the other: a connection without a name is listed by its
/// address, and with Host empty a Name that reads as an address (`host`,
/// `host:port`, `[v6]:port`; no spaces) is the host, leaving the name empty. A port
/// typed with the address overrides `port`. `None`: there is no host, or the port
/// typed is 0 (the Port row allows 1–65535).
fn name_and_host(name: &str, host: &str, port: u16) -> Option<(String, String, u16)> {
    let name = name.trim();
    let (name, address) = match host.trim() {
        "" if name.contains(char::is_whitespace) => return None,
        "" => ("", name),
        h => (name, h),
    };
    let (host, typed) = split_host_port(address)?;
    (valid_host(&host) && typed != Some(0)).then(|| (name.to_string(), host, typed.unwrap_or(port)))
}

/// What the editor says about an address it can't save.
const ADDRESS_RULE: &str = "Use letters, digits and hyphens (an international name in its \
                            xn-- form), or an IP address written out in full";

/// The editor's Gateway Address: `Ok(None)` when empty, the host and port when it's a
/// valid address (as [`valid_host`] checks a connection's host), `Err` otherwise.
fn gateway_field(text: &str) -> Result<Option<(String, Option<u16>)>, ()> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    match split_host_port(text) {
        Some((host, port)) if valid_host(&host) && port != Some(0) => Ok(Some((host, port))),
        _ => Err(()),
    }
}

/// Edit (or create) a profile.
pub fn profile_editor(
    parent: &impl IsA<gtk::Widget>,
    profile: Profile,
    is_new: bool,
    done: impl Fn(EditorResult) + 'static,
) {
    let dialog = adw::Dialog::builder()
        .title(if is_new {
            "New Connection"
        } else {
            "Edit Connection"
        })
        .content_width(460)
        .build();
    let page = adw::PreferencesPage::new();

    let general = adw::PreferencesGroup::new();
    let name = adw::EntryRow::builder()
        .title("Name")
        .text(&profile.name)
        .build();
    let host = adw::EntryRow::builder()
        .title("Host")
        .text(&profile.host)
        .build();
    let port_row = adw::SpinRow::with_range(1.0, 65535.0, 1.0);
    port_row.set_title("Port");
    port_row.set_value(profile.port as f64);
    let user = adw::EntryRow::builder()
        .title("User Name")
        .text(profile.username.clone().unwrap_or_default())
        .build();
    let domain = adw::EntryRow::builder()
        .title("Domain")
        .text(profile.domain.clone().unwrap_or_default())
        .build();
    for w in [&name, &host] {
        general.add(w);
    }
    general.add(&port_row);
    general.add(&user);
    general.add(&domain);
    page.add(&general);
    // Without this, the only way to forget a saved password is to log in with
    // Remember Password off.
    let forget = adw::ButtonRow::builder()
        .title("_Forget Saved Password")
        .use_underline(true)
        .build();
    forget.add_css_class("destructive-action");
    if !is_new && crate::secrets::AVAILABLE {
        let group = adw::PreferencesGroup::new();
        group.add(&forget);
        page.add(&group);
    }

    let display = adw::PreferencesGroup::builder().title("Display").build();
    let scale = combo("Scaling", SCALE_CHOICES, profile.scale);
    let fit = adw::SwitchRow::builder()
        .title("Scale to Window")
        .subtitle("When the remote desktop can't be resized, shrink it to fit instead of scrolling")
        .active(profile.fit == FitMode::Fit)
        .build();
    display.add(&scale);
    display.add(&fit);
    let multimon = adw::SwitchRow::builder()
        .title("Use All Monitors in Fullscreen")
        .subtitle("Each monitor shows its part of one remote desktop, at its own scale")
        .active(profile.multimon)
        .visible(!cfg!(target_os = "android"))
        .build();
    display.add(&multimon);
    page.add(&display);

    let devices = adw::PreferencesGroup::builder().title("Sharing").build();
    let clip = combo("Clipboard", CLIPBOARD_CHOICES, profile.clipboard);
    devices.add(&clip);
    let audio = combo("Sound", AUDIO_CHOICES, profile.audio);
    devices.add(&audio);
    let mic = adw::SwitchRow::builder()
        .title("Microphone")
        .subtitle("Let the remote computer use this computer's microphone")
        .active(profile.microphone)
        .build();
    devices.add(&mic);
    page.add(&devices);
    let (local_devices, redirections) = crate::devices_ui::group(&profile.redirections);
    // None of them is available to an Android app (core::devices::usable).
    local_devices.set_visible(!cfg!(target_os = "android"));
    page.add(&local_devices);

    let security = adw::PreferencesGroup::builder().title("Security").build();
    let sec = combo("Protocol Security", SECURITY_CHOICES, profile.security);
    // Legacy RDP security has no certificate, and with it allowed anyone on the
    // network can make the connection use it. TLS Only sends the password to the
    // server directly. Say so while one of them is chosen.
    let explain = |sec: &adw::ComboRow| {
        let (text, warn) =
            match SECURITY_CHOICES[sec.selected() as usize % SECURITY_CHOICES.len()].1 {
                SecurityMode::Rdp => (
                    "Insecure: anyone on the network can read your password and the session",
                    true,
                ),
                SecurityMode::Tls => (
                    "Your password goes to the server directly; NLA is safer when it supports it",
                    false,
                ),
                _ => ("", false),
            };
        sec.set_subtitle(text);
        if warn {
            sec.add_css_class("warning");
        } else {
            sec.remove_css_class("warning");
        }
    };
    explain(&sec);
    sec.connect_selected_notify(explain);
    let ignore_cert = adw::SwitchRow::builder()
        .title("Ignore Certificate Problems")
        .subtitle("Insecure: anyone on the network could impersonate this server")
        .active(profile.certificate == CertPolicy::Ignore)
        .build();
    ignore_cert.add_css_class("warning");
    let kerberos = adw::SwitchRow::builder()
        .title("Use Kerberos Ticket")
        .subtitle("Single sign-on with your Kerberos login (kinit); no password needed")
        .active(profile.kerberos)
        .visible(!cfg!(target_os = "android"))
        .build();
    security.add(&sec);
    security.add(&kerberos);
    security.add(&ignore_cert);
    page.add(&security);

    let gateway = adw::PreferencesGroup::builder()
        .title("RD Gateway")
        .description("Connect through a Remote Desktop Gateway (HTTPS)")
        .build();
    let gw_host = adw::EntryRow::builder()
        .title("Gateway Address (optional)")
        .text(
            profile
                .gateway
                .as_ref()
                .map(gateway_address)
                .unwrap_or_default(),
        )
        .build();
    let gw_same = adw::SwitchRow::builder()
        .title("Use the Same Credentials")
        .subtitle("Log in to the gateway with this connection's user name and password")
        .active(profile.gateway.as_ref().is_none_or(|g| g.same_credentials))
        .build();
    gateway.add(&gw_host);
    gateway.add(&gw_same);
    page.add(&gateway);

    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    buttons.set_halign(gtk::Align::Center);
    buttons.set_margin_bottom(12);
    let save = gtk::Button::with_mnemonic(if is_new { "_Add" } else { "_Save" });
    save.add_css_class("suggested-action");
    save.add_css_class("pill");
    buttons.append(&save);
    let export = gtk::Button::with_mnemonic("_Export…");
    export.add_css_class("pill");
    export.set_tooltip_text(Some("Save as an .rdp file"));
    if !is_new {
        buttons.append(&export);
    }
    let delete = gtk::Button::with_mnemonic("_Delete");
    delete.add_css_class("destructive-action");
    delete.add_css_class("pill");
    if !is_new {
        buttons.append(&delete);
    }
    let footer = adw::PreferencesGroup::new();
    footer.add(&buttons);
    page.add(&footer);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&page));
    dialog.set_child(Some(&toolbar));

    let validate = glib::clone!(
        #[weak]
        save,
        #[weak]
        name,
        #[weak]
        host,
        #[weak]
        gw_host,
        move || {
            // Marked from the start, for a connection saved before the rules for
            // addresses were stricter (connecting to it fails until it's corrected).
            let host_text = host.text();
            let host_ok = host_text.trim().is_empty() || name_and_host("", &host_text, 0).is_some();
            let gateway_ok = gateway_field(&gw_host.text()).is_ok();
            for (row, ok) in [(&host, host_ok), (&gw_host, gateway_ok)] {
                if ok {
                    row.remove_css_class("error");
                    row.set_tooltip_text(None);
                } else {
                    row.add_css_class("error");
                    row.set_tooltip_text(Some(ADDRESS_RULE));
                }
            }
            save.set_sensitive(gateway_ok && name_and_host(&name.text(), &host_text, 0).is_some());
        }
    );
    validate();
    let v = validate.clone();
    name.connect_changed(move |_| v());
    let v = validate.clone();
    gw_host.connect_changed(move |_| v());
    host.connect_changed(move |_| validate());

    let done = Rc::new(done);
    let id = profile.id.clone();
    let f = done.clone();
    forget.connect_activated(move |row| {
        row.set_sensitive(false);
        let row = row.downgrade();
        let reply = move |result: Result<(), String>| {
            let Some(row) = row.upgrade() else { return };
            match result {
                Ok(()) => row.set_title("Saved Password Forgotten"),
                Err(e) => {
                    row.set_sensitive(true);
                    let alert = adw::AlertDialog::new(
                        Some("Couldn't Forget the Password"),
                        Some(&format!("The keyring reported: {e}")),
                    );
                    alert.add_response("close", "_Close");
                    alert.present(Some(&row));
                }
            }
        };
        f(EditorResult::ForgetPassword(id.clone(), Box::new(reply)));
    });
    let d = done.clone();
    let original = profile.clone();
    save.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            let opt =
                |e: &adw::EntryRow| Some(e.text().trim().to_string()).filter(|s| !s.is_empty());
            let Some((n, h, port)) =
                name_and_host(&name.text(), &host.text(), port_row.value() as u16)
            else {
                return;
            };
            let mut p = original.clone();
            (p.name, p.host, p.port) = (n, h, port);
            p.username = opt(&user);
            p.domain = opt(&domain);
            p.scale = SCALE_CHOICES[scale.selected() as usize % SCALE_CHOICES.len()].1;
            p.multimon = multimon.is_active();
            p.kerberos = kerberos.is_active();
            p.fit = if fit.is_active() {
                FitMode::Fit
            } else {
                FitMode::Scroll
            };
            p.clipboard = CLIPBOARD_CHOICES[clip.selected() as usize % CLIPBOARD_CHOICES.len()].1;
            p.audio = AUDIO_CHOICES[audio.selected() as usize % AUDIO_CHOICES.len()].1;
            p.microphone = mic.is_active();
            p.redirections = redirections.borrow().clone();
            // Save is insensitive while the address is invalid.
            let Ok(gateway) = gateway_field(&gw_host.text()) else {
                return;
            };
            p.gateway = gateway.map(|(host, port)| Gateway {
                host,
                port: port.filter(|&p| p != GatewayConfig::DEFAULT_PORT),
                username: original.gateway.as_ref().and_then(|g| g.username.clone()),
                same_credentials: gw_same.is_active(),
            });
            p.security = SECURITY_CHOICES[sec.selected() as usize % SECURITY_CHOICES.len()].1;
            p.certificate = if ignore_cert.is_active() {
                CertPolicy::Ignore
            } else {
                CertPolicy::Verify
            };
            d(EditorResult::Saved(Box::new(p)));
            dialog.close();
        }
    ));
    let export_profile = profile.clone();
    export.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            let p = export_profile.clone();
            let file_dialog = gtk::FileDialog::builder()
                .title("Export Connection")
                .initial_name(format!("{}.rdp", p.display_name()))
                .build();
            let parent = dialog.root().and_downcast::<gtk::Window>();
            file_dialog.save(parent.as_ref(), gtk::gio::Cancellable::NONE, move |res| {
                if let Ok(file) = res
                    && let Err(e) = crate::window::write_file(&file, &p.to_rdp().to_utf16le_bytes())
                {
                    tracing::warn!("exporting {}: {e}", file.uri());
                }
            });
        }
    ));
    let id = profile.id.clone();
    delete.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            done(EditorResult::Deleted(id.clone()));
            dialog.close();
        }
    ));
    dialog.present(Some(parent));
}

/// `host` or `host:port` (port shown only when not 443; IPv6 literals bracketed).
fn gateway_address(g: &Gateway) -> String {
    let host = if g.host.contains(':') {
        format!("[{}]", g.host)
    } else {
        g.host.clone()
    };
    match g.port {
        Some(p) if p != GatewayConfig::DEFAULT_PORT => format!("{host}:{p}"),
        _ => host,
    }
}

#[cfg(test)]
mod tests {
    use super::{gateway_field, name_and_host};

    fn nh(name: &str, host: &str) -> Option<(String, String, u16)> {
        name_and_host(name, host, 3389)
    }

    #[test]
    fn host_alone_or_with_a_name() {
        let s = |a: &str, b: &str, p| Some((a.to_string(), b.to_string(), p));
        assert_eq!(nh("", "pc.example"), s("", "pc.example", 3389));
        assert_eq!(
            nh(" Office PC ", " pc.example "),
            s("Office PC", "pc.example", 3389)
        );
        assert_eq!(nh("Lab", "[fe80::1]"), s("Lab", "fe80::1", 3389));
        assert_eq!(nh("Lab", "fe80::1"), s("Lab", "fe80::1", 3389));
        assert_eq!(nh("Lab", "pc.example:3390"), s("Lab", "pc.example", 3390));
    }

    #[test]
    fn a_name_stands_in_for_a_missing_host() {
        let s = |b: &str, p| Some((String::new(), b.to_string(), p));
        assert_eq!(nh("pc.example", ""), s("pc.example", 3389));
        assert_eq!(nh(" 10.0.0.5:3390 ", "  "), s("10.0.0.5", 3390));
        assert_eq!(nh("[fe80::1]:3390", ""), s("fe80::1", 3390));
    }

    #[test]
    fn no_host() {
        assert_eq!(nh("", ""), None);
        assert_eq!(nh("Office PC", ""), None);
        assert_eq!(nh("", "pc.example:port"), None);
        assert_eq!(nh("", "[]"), None);
    }

    #[test]
    fn hosts_and_gateways_are_checked_like_files() {
        // The numeric shorthands getaddrinfo reads as another address, and raw Unicode.
        for h in ["2130706433", "0x7f.1", "10.1", "bücher.example", "|5"] {
            assert_eq!(nh("Lab", h), None, "{h:?}");
            assert_eq!(gateway_field(h), Err(()), "{h:?}");
        }
        assert_eq!(gateway_field(""), Ok(None));
        assert_eq!(gateway_field("  "), Ok(None));
        assert_eq!(
            gateway_field("gw.example:8443"),
            Ok(Some(("gw.example".into(), Some(8443))))
        );
        assert_eq!(
            gateway_field("[2001:db8::1]"),
            Ok(Some(("2001:db8::1".into(), None)))
        );
        assert_eq!(gateway_field("gw.example:0"), Err(()));
        assert_eq!(gateway_field("gw.example:port"), Err(()));
    }

    #[test]
    fn port_zero_is_not_a_port() {
        assert_eq!(nh("Lab", "pc.example:0"), None);
        assert_eq!(nh("pc.example:0", ""), None);
        assert_eq!(nh("[fe80::1]:0", ""), None);
        // A typed port still overrides the Port row; without one, the row's value.
        assert_eq!(
            name_and_host("", "pc.example:1", 3390).map(|r| r.2),
            Some(1)
        );
        assert_eq!(
            name_and_host("", "pc.example", 3390).map(|r| r.2),
            Some(3390)
        );
    }
}
