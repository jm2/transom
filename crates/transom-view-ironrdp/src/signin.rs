// SPDX-License-Identifier: Apache-2.0
//! Which credentials a connection sends, decided again for every server it reaches:
//! the one the user chose, then each server redirection's target. The policy is the
//! FreeRDP engine's (`authenticate_ex` there):
//!
//! - The credentials the session has (the saved password, or what the user entered
//!   earlier in this connection) go without asking only over NLA, or without NLA when
//!   the profile chose exactly TLS. NLA binds the password to the server's certificate
//!   key; without it the password goes to whoever answered TLS, and a server, or
//!   someone on the path to it, can decline NLA to have it sent.
//! - Anything else is asked for, naming the server, and saying when the password
//!   would go without NLA. A server that needs credentials is asked about even if the
//!   user wasn't asked (or entered nothing) for an earlier one.
//! - A redirection can name the account to use on its target (`LB_USERNAME`,
//!   `LB_DOMAIN`); it replaces the session's own for that target.
//! - A redirection's password cookie, which the broker issued for its target, takes
//!   the password's place without asking, with the account the session has (or the
//!   one the redirection named), as in FreeRDP: there `utils_authenticate` doesn't
//!   prompt when a cookie is set, and `nla_client_setup_identity` makes it CredSSP's
//!   password. Over NLA it goes only to a server that proves it knows it already;
//!   without NLA it goes in the Client Info PDU, so the target gets the cookie and the
//!   account, never the password.

use transom_view_core::config::SecurityMode;
use transom_view_core::engine::Credentials;
use zeroize::Zeroizing;

/// The account the next sign-in starts from, as FreeRDP keeps it in its settings:
/// the profile's, then what a redirection named or what was last sent or entered.
/// The sign-in prompt is filled in from it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Account {
    pub username: Option<String>,
    pub domain: Option<String>,
}

impl Account {
    /// What was sent or entered becomes the account for later servers.
    pub fn remember(&mut self, c: &Credentials) {
        self.username = Some(c.username.clone()).filter(|u| !u.is_empty());
        self.domain = c.domain.clone().filter(|d| !d.is_empty());
    }
}

/// What the engine knows about the server it's signing in to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Server {
    /// It negotiated NLA (CredSSP).
    pub nla: bool,
    /// The redirection that led here gave a password cookie this server can take:
    /// without NLA any cookie (the Client Info PDU carries its bytes), over NLA one
    /// that reads as a password ([`cookie_password`]).
    pub cookie: bool,
    /// The redirection that led here named the user name (`LB_USERNAME`) or the
    /// domain (`LB_DOMAIN`), now in the [`Account`].
    pub named_username: bool,
    pub named_domain: bool,
}

/// What one server gets.
#[derive(Debug)]
pub(crate) enum Step {
    /// These credentials, without asking.
    Send(Credentials),
    /// The redirection's cookie in the password's place, with this account: as
    /// CredSSP's password over NLA, in the Client Info PDU without it.
    Cookie {
        username: String,
        domain: Option<String>,
    },
    /// Ask the user first. `unprotected`: the server declined NLA, so the password
    /// would go to it directly.
    Ask { unprotected: bool },
}

/// Decide for one server. `known`: the credentials the session has (the saved
/// password, or the last ones the user entered); `security`: the profile's choice.
pub(crate) fn step(
    known: Option<&Credentials>,
    account: &Account,
    security: SecurityMode,
    server: Server,
) -> Step {
    if server.cookie {
        // FreeRDP doesn't ask either (with NLA or without): the cookie is what the
        // broker issued for this target. Without a user name, it asks.
        if let Some(username) = account.username.clone().filter(|u| !u.is_empty()) {
            return Step::Cookie {
                username,
                domain: account.domain.clone(),
            };
        }
    }
    // Without NLA only when the profile chose exactly that (legacy RDP security is
    // refused before connecting, and a server picking TLS under it would be asked
    // about, as in the FreeRDP engine).
    let automatic = server.nla || security == SecurityMode::Tls;
    match known {
        Some(c) if automatic => Step::Send(for_account(c, account, server)),
        _ => Step::Ask {
            unprotected: !server.nla,
        },
    }
}

/// A redirection's password cookie as CredSSP's password, read as FreeRDP reads it:
/// UTF-16LE up to the first NUL (`nla_client_setup_identity`). `None` if it isn't
/// text (an unpaired surrogate), or is empty.
pub(crate) fn cookie_password(cookie: &[u8]) -> Option<Zeroizing<String>> {
    let (units, _odd_byte) = cookie.as_chunks::<2>();
    let units = units
        .iter()
        .map(|&b| u16::from_le_bytes(b))
        .take_while(|&u| u != 0);
    // Room for the worst case (3 bytes of UTF-8 per unit), so the secret is never
    // reallocated and left behind unzeroed.
    let mut password = Zeroizing::new(String::with_capacity(cookie.len() / 2 * 3));
    for c in char::decode_utf16(units) {
        password.push(c.ok()?);
    }
    (!password.is_empty()).then_some(password)
}

/// `c` with the user name and domain a redirection named, as the FreeRDP engine
/// does: the account's name replaces the credentials' when the redirection named it,
/// or when the credentials have none.
fn for_account(c: &Credentials, account: &Account, server: Server) -> Credentials {
    let username = match account.username.as_deref().filter(|u| !u.is_empty()) {
        Some(u) if server.named_username || c.username.is_empty() => u.to_owned(),
        _ => c.username.clone(),
    };
    let domain = match account.domain.as_deref().filter(|d| !d.is_empty()) {
        Some(d) if server.named_domain || c.domain.is_none() => Some(d.to_owned()),
        _ => c.domain.clone(),
    };
    Credentials {
        username,
        domain,
        password: c.password.clone(),
    }
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret as _;

    use super::*;

    fn saved() -> Credentials {
        Credentials {
            username: "alice".into(),
            domain: Some("CORP".into()),
            password: "hunter2".into(),
        }
    }

    fn account() -> Account {
        Account {
            username: Some("alice".into()),
            domain: Some("CORP".into()),
        }
    }

    const NLA: Server = Server {
        nla: true,
        cookie: false,
        named_username: false,
        named_domain: false,
    };
    const TLS: Server = Server { nla: false, ..NLA };

    fn sent(s: Step) -> (String, Option<String>, String) {
        match s {
            Step::Send(c) => (c.username, c.domain, c.password.expose_secret().to_owned()),
            other => panic!("expected Send, got {other:?}"),
        }
    }

    fn asked(s: Step) -> bool {
        match s {
            Step::Ask { unprotected } => unprotected,
            other => panic!("expected Ask, got {other:?}"),
        }
    }

    #[test]
    fn saved_credentials_go_over_nla_without_asking() {
        for security in [
            SecurityMode::Negotiate,
            SecurityMode::Nla,
            SecurityMode::Tls,
        ] {
            let s = step(Some(&saved()), &account(), security, NLA);
            assert_eq!(sent(s).2, "hunter2");
        }
    }

    #[test]
    fn without_nla_saved_credentials_go_only_if_the_profile_chose_tls() {
        // Negotiate allowed NLA, and this server (or someone on the path) declined it.
        assert!(asked(step(
            Some(&saved()),
            &account(),
            SecurityMode::Negotiate,
            TLS
        )));
        let s = step(Some(&saved()), &account(), SecurityMode::Tls, TLS);
        assert_eq!(sent(s).2, "hunter2");
    }

    #[test]
    fn a_redirection_target_without_nla_is_asked_about_again() {
        // First server over NLA: sent. The target, reached by a redirection, declines
        // NLA: the same credentials don't follow without asking.
        let known = saved();
        let first = step(Some(&known), &account(), SecurityMode::Negotiate, NLA);
        assert!(matches!(first, Step::Send(_)));
        let target = step(Some(&known), &account(), SecurityMode::Negotiate, TLS);
        assert!(
            asked(target),
            "the prompt says the password goes without NLA"
        );
    }

    #[test]
    fn a_server_that_needs_credentials_is_asked_about_when_none_are_known() {
        // Nothing saved, nothing entered yet (e.g. an earlier server took a
        // redirection cookie instead): an NLA server is asked about, protected.
        assert!(!asked(step(None, &account(), SecurityMode::Negotiate, NLA)));
        assert!(asked(step(None, &account(), SecurityMode::Tls, TLS)));
    }

    fn cookie(s: Step) -> (String, Option<String>) {
        match s {
            Step::Cookie { username, domain } => (username, domain),
            other => panic!("expected Cookie, got {other:?}"),
        }
    }

    #[test]
    fn a_redirection_cookie_replaces_the_password_with_nla_or_without() {
        for base in [NLA, TLS] {
            let server = Server {
                cookie: true,
                ..base
            };
            // Whatever the session knows, and whatever the profile chose: the cookie,
            // without asking.
            for known in [Some(saved()), None] {
                for security in [SecurityMode::Negotiate, SecurityMode::Tls] {
                    let (user, domain) = cookie(step(known.as_ref(), &account(), security, server));
                    assert_eq!((user.as_str(), domain.as_deref()), ("alice", Some("CORP")));
                }
            }
            // Without a user name to go with it, ask (as FreeRDP does).
            let nameless = Account::default();
            let s = step(None, &nameless, SecurityMode::Negotiate, server);
            assert_eq!(asked(s), !base.nla);
        }
    }

    #[test]
    fn the_cookie_goes_with_the_account_the_redirection_named() {
        let broker = Account {
            username: Some("bob".into()),
            domain: Some("BRANCH".into()),
        };
        let server = Server {
            cookie: true,
            named_username: true,
            named_domain: true,
            ..NLA
        };
        let (user, domain) = cookie(step(Some(&saved()), &broker, SecurityMode::Nla, server));
        assert_eq!((user.as_str(), domain.as_deref()), ("bob", Some("BRANCH")));
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn a_cookie_reads_as_a_password_as_freerdp_reads_it() {
        let read = |c: &[u8]| cookie_password(c).map(|p| p.as_str().to_owned());
        assert_eq!(read(&utf16("c00kie-é-𝄞")).as_deref(), Some("c00kie-é-𝄞"));
        // Up to the first NUL, and whole UTF-16 units only.
        let mut c = utf16("abc\0rest");
        c.push(b'x');
        assert_eq!(read(&c).as_deref(), Some("abc"));
        // Not text, or nothing: no password (the user is asked instead).
        assert_eq!(read(&[0x00, 0xd8, b'a', 0]), None);
        assert_eq!(read(&utf16("\0abc")), None);
        assert_eq!(read(&[]), None);
    }

    #[test]
    fn the_account_a_redirection_names_replaces_the_sessions() {
        let broker = Account {
            username: Some("bob".into()),
            domain: Some("BRANCH".into()),
        };
        let named = Server {
            named_username: true,
            named_domain: true,
            ..NLA
        };
        let (user, domain, password) =
            sent(step(Some(&saved()), &broker, SecurityMode::Nla, named));
        assert_eq!(
            (user.as_str(), domain.as_deref(), password.as_str()),
            ("bob", Some("BRANCH"), "hunter2")
        );
        // Not named by this redirection: the credentials keep their own account.
        let (user, domain, _) = sent(step(Some(&saved()), &broker, SecurityMode::Nla, NLA));
        assert_eq!((user.as_str(), domain.as_deref()), ("alice", Some("CORP")));
        // Credentials without a user name or domain take the account's.
        let bare = Credentials {
            username: String::new(),
            domain: None,
            password: "pw".into(),
        };
        let (user, domain, _) = sent(step(Some(&bare), &broker, SecurityMode::Nla, NLA));
        assert_eq!((user.as_str(), domain.as_deref()), ("bob", Some("BRANCH")));
    }

    #[test]
    fn what_was_entered_becomes_the_account() {
        let mut a = account();
        a.remember(&Credentials {
            username: String::new(),
            domain: Some(String::new()),
            password: "x".into(),
        });
        assert_eq!(a, Account::default());
        a.remember(&saved());
        assert_eq!(a, account());
    }
}
