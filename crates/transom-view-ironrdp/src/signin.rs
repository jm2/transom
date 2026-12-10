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
//! - A redirection's password cookie replaces the password in the Client Info PDU,
//!   so a target without NLA gets the cookie and the account, never the password.

use transom_view_core::config::SecurityMode;
use transom_view_core::engine::Credentials;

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
    /// The redirection that led here gave a password cookie.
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
    /// No password: the redirection's cookie goes in its place, with this account.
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
    if !server.nla && server.cookie {
        // FreeRDP doesn't ask either: the cookie is all the target needs.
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

    #[test]
    fn a_redirection_cookie_replaces_the_password_without_nla() {
        let server = Server {
            cookie: true,
            ..TLS
        };
        match step(Some(&saved()), &account(), SecurityMode::Negotiate, server) {
            Step::Cookie { username, domain } => {
                assert_eq!(username, "alice");
                assert_eq!(domain.as_deref(), Some("CORP"));
            }
            other => panic!("expected Cookie, got {other:?}"),
        }
        // Without a user name to go with it, ask (as FreeRDP does).
        let nameless = Account::default();
        assert!(asked(step(
            None,
            &nameless,
            SecurityMode::Negotiate,
            server
        )));
        // Over NLA the cookie doesn't help CredSSP: the password is needed.
        let nla = Server {
            cookie: true,
            ..NLA
        };
        assert!(!asked(step(None, &account(), SecurityMode::Negotiate, nla)));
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
