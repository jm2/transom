// SPDX-License-Identifier: Apache-2.0
//! The logging setup the app and the example programs share: `RUST_LOG`, except that
//! libraries known to log secrets are held back whatever it asks for.
//!
//! sspi (the CredSSP and NTLM code under IronRDP) logs the plaintext credentials,
//! password included. Up to 0.23 it did so at debug level: `#[instrument]` on its
//! `encrypt_message` recorded the buffers it was about to encrypt, which for CredSSP
//! are the TSCredentials, and `write_password_credentials` logged what it returned.
//! 0.24 redacts those, but `write_ts_credentials` still records its return value at
//! trace level, and that's the encoded TSCredentials. So the `sspi` target is capped
//! at `info`.
//!
//! The cap is a filter of its own, not a directive added to the `EnvFilter`. An
//! `EnvFilter` applies the most specific directive that matches: an added `sspi=info`
//! would replace `RUST_LOG=sspi=trace` (same target, so the later one wins) and beat
//! `debug` or `trace` (no target), but `sspi::credssp=debug` or
//! `sspi[encrypt_message]=debug` are more specific and would win over it. Every
//! filter in a stack must agree before anything is recorded, so a separate one can't
//! be overridden from `RUST_LOG`.

use tracing_subscriber::filter::{EnvFilter, LevelFilter, Targets};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

/// Log targets whose debug output can hold secrets, and the most they may log.
pub const CAPPED_TARGETS: &[(&str, LevelFilter)] = &[("sspi", LevelFilter::INFO)];

/// The cap, as a filter for any subscriber: [`CAPPED_TARGETS`] at their levels,
/// everything else left to the other filters.
pub fn cap() -> Targets {
    Targets::new()
        .with_default(LevelFilter::TRACE)
        .with_targets(CAPPED_TARGETS.iter().copied())
}

/// The subscriber [`init`] installs, writing to `writer`.
pub fn subscriber<W>(filter: EnvFilter, writer: W) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .finish()
        .with(cap())
}

/// Log to stderr as `filter` says (usually built from `RUST_LOG`), capped.
pub fn init(filter: EnvFilter) {
    subscriber(filter, std::io::stderr).init();
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Collects what the subscriber writes.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'w> MakeWriter<'w> for Capture {
        type Writer = Capture;

        fn make_writer(&'w self) -> Capture {
            self.clone()
        }
    }

    /// What `RUST_LOG=directives` lets through of what sspi logs (as its
    /// `#[instrument(level = "debug", ...)]` spans and events do).
    fn logged(directives: &str) -> String {
        let out = Capture::default();
        let sub = subscriber(EnvFilter::new(directives), out.clone());
        tracing::subscriber::with_default(sub, || {
            tracing::debug!(target: "sspi::credssp", secret = "hunter2", "event");
            tracing::trace!(target: "sspi::ntlm", secret = "hunter2", "event");
            let span = tracing::debug_span!(
                target: "sspi::credssp",
                "encrypt_message",
                message = "hunter2"
            );
            span.in_scope(|| {
                tracing::info!(target: "transom", "inside");
                tracing::debug!(target: "sspi::credssp", "inside");
            });
            tracing::info!(target: "sspi::credssp", "kept at info");
            tracing::debug!(target: "transom_view", "not capped");
        });
        String::from_utf8(out.0.lock().unwrap().clone()).unwrap()
    }

    #[test]
    fn sspi_debug_output_is_capped_whatever_rust_log_says() {
        for directives in [
            "debug",
            "trace",
            "sspi=trace",
            "sspi::credssp=trace",
            "sspi[encrypt_message]=trace",
            "[encrypt_message]=trace",
            "sspi::credssp[encrypt_message]{message}=trace",
            "info,sspi=trace,sspi::credssp=debug",
        ] {
            let out = logged(directives);
            assert!(!out.contains("hunter2"), "RUST_LOG={directives}:\n{out}");
        }
        // sspi's own info and the rest are as RUST_LOG says.
        for directives in ["trace", "sspi=trace"] {
            assert!(
                logged(directives).contains("kept at info"),
                "RUST_LOG={directives}"
            );
        }
        let out = logged("trace");
        assert!(
            out.contains("not capped") && out.contains("inside"),
            "{out}"
        );
        assert!(!logged("info").contains("not capped"));
    }

    #[test]
    fn an_env_filter_directive_alone_would_not_hold() {
        // Why the cap is a separate filter: in an EnvFilter, a more specific directive
        // from RUST_LOG beats an added `sspi=info`.
        let filter =
            EnvFilter::new("sspi::credssp=debug").add_directive("sspi=info".parse().unwrap());
        let out = Capture::default();
        let sub = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(out.clone())
            .finish();
        tracing::subscriber::with_default(sub, || {
            tracing::debug!(target: "sspi::credssp", secret = "hunter2", "event");
        });
        assert!(String::from_utf8_lossy(&out.0.lock().unwrap()).contains("hunter2"));
    }

    /// What Transom's own crates log, at every level.
    fn transom_events() {
        tracing::trace!(target: "transom", "trace line");
        tracing::debug!(target: "transom", "debug line");
        tracing::info!(target: "transom", "info line");
        tracing::debug!(target: "transom::window", "window debug");
        tracing::debug!(target: "transom_view::clipboard", "clipboard debug");
        tracing::debug!(target: "transom_view_freerdp::engine", "freerdp debug");
        tracing::trace!(target: "transom_view_ironrdp::engine", "ironrdp trace");
        let span = tracing::debug_span!(target: "transom_view", "connect", host = "h");
        span.in_scope(|| tracing::debug!(target: "transom_view", "in a span"));
    }

    /// The lines without their timestamps.
    fn lines(out: &Capture) -> Vec<String> {
        String::from_utf8_lossy(&out.0.lock().unwrap())
            .lines()
            .map(|l| l.split_once(' ').map_or(l, |(_, rest)| rest).to_owned())
            .collect()
    }

    #[test]
    fn transoms_own_targets_are_as_rust_log_says() {
        // The cap only holds back `sspi`: for Transom's targets the capped subscriber
        // writes exactly what the same EnvFilter writes without it.
        for directives in [
            "transom=debug", // README: `RUST_LOG=transom=debug transom`
            "transom=trace",
            "transom_view_ironrdp=trace,transom=info",
            "debug",
            "info",
        ] {
            let capped = Capture::default();
            let sub = subscriber(EnvFilter::new(directives), capped.clone());
            tracing::subscriber::with_default(sub, transom_events);
            let plain = Capture::default();
            let sub = tracing_subscriber::fmt()
                .with_env_filter(EnvFilter::new(directives))
                .with_writer(plain.clone())
                .finish();
            tracing::subscriber::with_default(sub, transom_events);
            let (capped, plain) = (lines(&capped), lines(&plain));
            assert!(!plain.is_empty(), "RUST_LOG={directives}");
            assert_eq!(capped, plain, "RUST_LOG={directives}");
        }
        // And `transom=debug` covers every Transom crate (EnvFilter targets match as
        // prefixes), down to debug.
        let out = Capture::default();
        let sub = subscriber(EnvFilter::new("transom=debug"), out.clone());
        tracing::subscriber::with_default(sub, transom_events);
        let out = lines(&out).join("\n");
        for line in [
            "debug line",
            "window debug",
            "clipboard debug",
            "freerdp debug",
            "in a span",
        ] {
            assert!(out.contains(line), "{line}:\n{out}");
        }
        assert!(!out.contains("trace line") && !out.contains("ironrdp trace"));
    }
}
