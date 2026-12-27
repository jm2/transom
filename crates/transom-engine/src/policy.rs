// SPDX-License-Identifier: Apache-2.0
//! What one session needs from the system beyond the helper's base (its libraries,
//! DNS, TLS trust, Kerberos configuration): the input to the sandbox (ADR 0009,
//! Containment).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use transom_view_core::config::{AudioMode, SessionConfig};
use transom_view_core::devices;

/// The files, devices and sockets a session's redirections need, and the features it
/// uses. Computed from the profile, so the sandbox is no wider than the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Folders the session reads and writes: drives shared with the server, and
    /// FreeRDP's configuration folder.
    pub read_write: Vec<PathBuf>,
    /// Files the session only reads: a Kerberos ticket cache.
    pub read_only: Vec<PathBuf>,
    /// Device nodes the session opens: serial ports.
    pub devices: Vec<PathBuf>,
    /// Unix sockets the session connects to: pcscd, CUPS, the sound server.
    pub unix_sockets: Vec<PathBuf>,
    /// Plays sound locally.
    pub audio: bool,
    /// Records from the microphone.
    pub microphone: bool,
    /// Signs in with Kerberos (the KDC is reached over the network, like the server).
    pub kerberos: bool,
}

/// Where FreeRDP's sockets and files are, from the helper's environment (the UI passes
/// on only the variables these need).
#[derive(Debug, Clone, Default)]
pub struct Env {
    pub xdg_runtime_dir: Option<PathBuf>,
    pub pulse_server: Option<String>,
    pub pcsclite_csock_name: Option<PathBuf>,
    pub cups_server: Option<String>,
    pub krb5ccname: Option<String>,
}

impl Env {
    pub fn from_process() -> Self {
        let path = |k| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let text = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            xdg_runtime_dir: path("XDG_RUNTIME_DIR"),
            pulse_server: text("PULSE_SERVER"),
            pcsclite_csock_name: path("PCSCLITE_CSOCK_NAME"),
            cups_server: text("CUPS_SERVER"),
            krb5ccname: text("KRB5CCNAME"),
        }
    }
}

/// pcscd's socket when `PCSCLITE_CSOCK_NAME` doesn't name one.
const PCSCD: &str = "/run/pcscd/pcscd.comm";
/// CUPS' local socket (FreeRDP's printer backend talks IPP to it) when `CUPS_SERVER`
/// doesn't name one (a Flatpak with `--socket=cups` sets it).
const CUPS: &str = "/run/cups/cups.sock";

impl SandboxPolicy {
    /// What `config` needs, for redirections as [`devices::usable`] leaves them (the
    /// engine drops the same ones).
    pub fn for_session(config: &SessionConfig, config_dir: &Path, env: &Env) -> Self {
        let (r, _) = devices::usable(&config.redirections);
        let audio = config.audio == AudioMode::Local;
        let mut p = Self {
            read_write: std::iter::once(config_dir.to_owned())
                .chain(r.drives.iter().map(|d| d.path.clone()))
                .collect(),
            devices: r.serial_ports.iter().map(|s| s.path.clone()).collect(),
            audio,
            microphone: config.microphone,
            kerberos: config.kerberos,
            ..Self::default()
        };
        if r.smartcards {
            p.unix_sockets.push(
                env.pcsclite_csock_name
                    .clone()
                    .unwrap_or_else(|| PCSCD.into()),
            );
        }
        if r.printers {
            match env.cups_server.as_deref() {
                // A host name: CUPS over the network, no socket.
                Some(s) if !s.starts_with('/') => {}
                Some(s) => p.unix_sockets.push(s.into()),
                None => p.unix_sockets.push(CUPS.into()),
            }
        }
        if audio || config.microphone {
            p.unix_sockets.extend(pulse_socket(env));
        }
        if config.kerberos
            && let Some(cache) = env.krb5ccname.as_deref().and_then(ccache_path)
        {
            p.read_only.push(cache);
        }
        p
    }
}

/// The PulseAudio (or PipeWire-Pulse) socket: `PULSE_SERVER` if it names a local
/// socket, else `$XDG_RUNTIME_DIR/pulse/native`.
fn pulse_socket(env: &Env) -> Option<PathBuf> {
    if let Some(s) = &env.pulse_server {
        // "unix:/path", or a bare path; other forms (tcp:) aren't sockets on disk.
        let path = s.strip_prefix("unix:").unwrap_or(s);
        return Path::new(path).is_absolute().then(|| path.into());
    }
    Some(env.xdg_runtime_dir.as_ref()?.join("pulse").join("native"))
}

/// The file or folder a `KRB5CCNAME` names, for the types kept on disk.
fn ccache_path(name: &str) -> Option<PathBuf> {
    let path = match name.split_once(':') {
        Some(("FILE" | "DIR", p)) => p.strip_prefix(':').unwrap_or(p),
        Some(_) => return None, // KEYRING:, KCM:, MEMORY:, …
        None => name,
    };
    let path = Path::new(OsStr::new(path));
    path.is_absolute().then(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use transom_view_core::config::{CertPolicy, SecurityMode};
    use transom_view_core::devices::{DriveShare, Redirections, SerialPort};
    use transom_view_core::geometry::{DesktopRequest, ScaleFactors, Size};

    use super::*;

    fn config(redirections: Redirections) -> SessionConfig {
        SessionConfig {
            host: "h".into(),
            port: 3389,
            username: None,
            domain: None,
            password: Some(SecretString::from("x".to_string())),
            security: SecurityMode::Negotiate,
            cert_policy: CertPolicy::Verify,
            scale_mode: Default::default(),
            fit_mode: Default::default(),
            clipboard: Default::default(),
            audio: AudioMode::Off,
            microphone: false,
            kerberos: false,
            initial: DesktopRequest {
                size: Size::new(800, 600),
                scale: ScaleFactors::UNSCALED,
            },
            monitors: Vec::new(),
            gateway: None,
            video_decode: Default::default(),
            redirections,
        }
    }

    #[test]
    fn a_plain_session_needs_only_its_config_folder() {
        let p = SandboxPolicy::for_session(
            &config(Redirections::default()),
            Path::new("/cfg"),
            &Env::default(),
        );
        assert_eq!(
            p,
            SandboxPolicy {
                read_write: vec!["/cfg".into()],
                ..Default::default()
            }
        );
    }

    #[test]
    fn redirections_widen_it() {
        let dir = std::env::temp_dir();
        let mut c = config(Redirections {
            drives: vec![
                DriveShare {
                    name: "tmp".into(),
                    path: dir.clone(),
                },
                DriveShare {
                    name: "gone".into(),
                    path: "/nonexistent/folder".into(),
                },
            ],
            smartcards: true,
            printers: true,
            serial_ports: vec![SerialPort {
                name: "COM1".into(),
                path: "/dev/null".into(),
            }],
            usb: Vec::new(),
        });
        c.audio = AudioMode::Local;
        c.kerberos = true;
        let env = Env {
            xdg_runtime_dir: Some("/run/user/1000".into()),
            pulse_server: None,
            pcsclite_csock_name: None,
            cups_server: None,
            krb5ccname: Some("FILE:/tmp/krb5cc_1000".into()),
        };
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &env);
        // The missing folder is dropped, as the engine drops it. (In a Flatpak without
        // the pcsc and cups sockets, smart cards and printers would be too.)
        assert_eq!(p.read_write, [PathBuf::from("/cfg"), dir]);
        assert_eq!(p.devices, [PathBuf::from("/dev/null")]);
        if devices::flatpak_sockets().is_none() {
            assert_eq!(
                p.unix_sockets,
                [
                    PathBuf::from(PCSCD),
                    CUPS.into(),
                    "/run/user/1000/pulse/native".into()
                ]
            );
        }
        assert_eq!(p.read_only, [PathBuf::from("/tmp/krb5cc_1000")]);
        assert!(p.audio && p.kerberos && !p.microphone);
    }

    #[test]
    fn sockets_come_from_the_environment() {
        let env = |pulse: &str| Env {
            xdg_runtime_dir: Some("/run/user/1".into()),
            pulse_server: Some(pulse.into()),
            ..Default::default()
        };
        assert_eq!(
            pulse_socket(&env("unix:/tmp/pulse.sock")),
            Some("/tmp/pulse.sock".into())
        );
        assert_eq!(pulse_socket(&env("tcp:localhost")), None);
        assert_eq!(
            pulse_socket(&Env {
                xdg_runtime_dir: Some("/run/user/1".into()),
                ..Default::default()
            }),
            Some("/run/user/1/pulse/native".into())
        );
        assert_eq!(pulse_socket(&Env::default()), None);
    }

    #[test]
    fn the_cups_socket_comes_from_cups_server() {
        if devices::flatpak_sockets().is_some() {
            return; // printers depend on the sandbox's grants there
        }
        let printers = config(Redirections {
            printers: true,
            ..Default::default()
        });
        let sockets = |cups: Option<&str>| {
            let env = Env {
                cups_server: cups.map(str::to_string),
                ..Default::default()
            };
            SandboxPolicy::for_session(&printers, Path::new("/cfg"), &env).unix_sockets
        };
        assert_eq!(sockets(None), [PathBuf::from(CUPS)]);
        assert_eq!(
            sockets(Some("/run/flatpak/cups")),
            [PathBuf::from("/run/flatpak/cups")]
        );
        assert!(sockets(Some("printers.example:631")).is_empty());
    }

    #[test]
    fn only_ticket_caches_on_disk_are_files() {
        assert_eq!(ccache_path("FILE:/tmp/k"), Some("/tmp/k".into()));
        assert_eq!(ccache_path("DIR::/run/k/tkt"), Some("/run/k/tkt".into()));
        assert_eq!(ccache_path("DIR:/run/k"), Some("/run/k".into()));
        assert_eq!(ccache_path("/tmp/k"), Some("/tmp/k".into()));
        assert_eq!(ccache_path("KEYRING:persistent:1000"), None);
        assert_eq!(ccache_path("KCM:"), None);
        assert_eq!(ccache_path("FILE:relative"), None);
    }
}
