// SPDX-License-Identifier: Apache-2.0
//! Windows: the helper in an AppContainer of its own, over two pipes (ADR 0010).
//!
//! Each running helper gets one of [`SLOTS`] AppContainer profiles, so that two
//! sessions' helpers, which hold different passwords, never share a package SID (a
//! process can open the processes of its own container). A slot is taken by opening
//! its lock file, `%LOCALAPPDATA%\Transom\engine-slots\<n>.lock`, with no sharing:
//! the user's other Transom processes, in this Windows session or another, see it
//! taken, and its holder's exit releases it, however it exits. An AppContainer can't
//! open that folder (the profiles are the user's, so their locks are too).
//!
//! The profile's folder holds the helper's FreeRDP folder and its temporary files.
//! Whatever a helper left there is the next session's input, and the app's to clean
//! up first, so it never follows a link the helper made: [`plain_folder`] and
//! [`remove`] act on the link itself. Before each session, the certificates a helper
//! could have left for FreeRDP to trust without asking are removed, and so are its
//! temporary files.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::Path;

use transom_view_core::config::SessionConfig;

/// Why a session's engine runs in Transom's process rather than in the helper on
/// Windows, as "it …": what it needs that an AppContainer doesn't give, and Transom
/// doesn't broker yet. `None`: it can run in the helper.
pub(super) fn in_process_reason(config: &SessionConfig) -> Option<&'static str> {
    let r = &config.redirections;
    if !r.usb.is_empty() {
        Some("it shares USB devices")
    } else if !r.drives.is_empty() {
        Some("it shares folders as drives, which the Windows helper can't open")
    } else if r.smartcards {
        Some("it shares smart cards, which the Windows helper can't reach")
    } else if r.printers {
        Some("it shares printers, which the Windows helper can't reach")
    } else if !r.serial_ports.is_empty() {
        Some("it shares serial ports, which the Windows helper can't open")
    } else if config.microphone {
        Some("it records from the microphone, which the Windows helper can't")
    } else if config.kerberos {
        // Windows' own tickets: an AppContainer needs the enterpriseAuthentication
        // capability for them, which would let it sign in anywhere as the user.
        Some("it signs in with your Kerberos tickets, which the Windows helper doesn't get")
    } else if is_loopback(&config.host) {
        Some("its server is on this computer, which the Windows helper can't reach")
    } else if config
        .gateway
        .as_ref()
        .is_some_and(|g| is_loopback(&g.host))
    {
        Some("its RD Gateway is on this computer, which the Windows helper can't reach")
    } else {
        None
    }
}

/// A host name or address that is this computer: `localhost` (and its subdomains), or
/// a loopback address. A name that merely resolves to one isn't caught: its session
/// fails to connect in the helper.
fn is_loopback(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let name = host.to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        return true;
    }
    match host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
    {
        Ok(IpAddr::V4(a)) => a.is_loopback(),
        Ok(IpAddr::V6(a)) => {
            a.is_loopback() || a.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Environment variables the helper keeps (compared without regard to case, as
/// Windows does); everything else is cleared. `TEMP` and `TMP` are set to its own
/// folder. Not `PATH`: its DLLs are next to it, where the loader looks first, and the
/// only other folders an AppContainer could load from are Windows' own.
const KEEP_ENV: &[&str] = &[
    // Logging.
    "RUST_LOG",
    "RUST_BACKTRACE",
    "WLOG_LEVEL",
    "WLOG_FILTER",
    // Windows' own DLLs and services look for these.
    "SystemRoot",
    "SystemDrive",
    "windir",
    // CreateProcessW needs it in the block to start an AppContainer process (it fails
    // with ERROR_ENVVAR_NOT_FOUND otherwise), and points it at the profile's folder.
    "LOCALAPPDATA",
    // FreeRDP doesn't start without a home folder, though the helper can't open it.
    "USERPROFILE",
    // Locale and time zone.
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    // A CA bundle the user chose, for certificate validation, and OpenSSL's
    // configuration and providers.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "OPENSSL_CONF",
    "OPENSSL_MODULES",
];

/// The variables of `vars` the helper keeps.
pub(super) fn helper_env(
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let keep = |name: &OsStr| {
        name.to_str()
            .is_some_and(|n| KEEP_ENV.iter().any(|k| k.eq_ignore_ascii_case(n)))
    };
    vars.filter(|(k, _)| keep(k)).collect()
}

/// Remove whatever is at `path`, without following a link: a link (a symbolic link or
/// a junction) itself, a file, or a folder with everything in it (`remove_dir_all`
/// removes the links in it, not what they point to). Nothing there is no error.
pub(super) fn remove(path: &Path) -> io::Result<()> {
    let kind = match fs::symlink_metadata(path) {
        Ok(m) => m.file_type(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if kind.is_dir() {
        return fs::remove_dir_all(path);
    }
    // A link to a folder is removed as a folder on Windows.
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind) {
        return fs::remove_dir(path);
    }
    fs::remove_file(path)
}

/// Make `dir` a folder, not a link to one (nor a file): what is in its place otherwise
/// is removed first. Its parent must be a folder already.
pub(super) fn plain_folder(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => remove(dir)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::create_dir(dir)
}

/// The files of a FreeRDP folder that make it trust a certificate without asking: a
/// server's certificate it has stored (`server\`), and CA certificates (`certs\`).
/// Transom never has FreeRDP store one (its own trust store decides), so whatever is
/// there was put there by something else: by a compromised helper, for the next
/// session that uses the folder.
pub(super) fn clear_trust(freerdp: &Path) -> io::Result<()> {
    for sub in ["server", "certs"] {
        remove(&freerdp.join(sub))?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) use spawn::{HelperChild, explain, spawn};

#[cfg(windows)]
mod spawn {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::ExitStatus;

    use transom_view_core::engine::EngineError;
    use transom_view_win32::sandbox::{self, AppContainer, Child, Command};

    use super::{clear_trust, helper_env, plain_folder, remove};
    use crate::pipe::{BUFFER, Stream};

    /// The profiles' names: this, a dot, and the slot's number.
    const PROFILE: &str = "io.github.jm2.Transom.Engine";
    /// How many helpers can run at once.
    const SLOTS: usize = 32;
    /// The error for opening a file another process holds open with no sharing.
    const ERROR_SHARING_VIOLATION: i32 = 32;

    /// A running helper: its process, and the slot it holds until it has exited.
    #[derive(Debug)]
    pub(crate) struct HelperChild {
        // Dropped first: kills the helper if it hasn't exited, and waits for it.
        child: Child,
        _slot: File,
    }

    impl HelperChild {
        pub(crate) fn id(&self) -> u32 {
            self.child.id()
        }

        pub(crate) fn kill(&mut self) -> io::Result<()> {
            self.child.kill()
        }

        pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.child.try_wait()
        }

        pub(crate) fn wait(&mut self) -> io::Result<ExitStatus> {
            self.child.wait()
        }
    }

    fn init(what: &str) -> impl Fn(io::Error) -> EngineError + '_ {
        move |e| EngineError::Init(format!("{what}: {e}"))
    }

    /// A free slot: its lock (a file held open with no sharing) and its AppContainer.
    fn take_slot() -> Result<(File, AppContainer), EngineError> {
        let taking = init("taking an AppContainer for the engine helper");
        let locks = std::env::var_os("LOCALAPPDATA")
            .map(|d| Path::new(&d).join("Transom").join("engine-slots"))
            .ok_or_else(|| taking(io::Error::other("LOCALAPPDATA isn't set")))?;
        std::fs::create_dir_all(&locks).map_err(&taking)?;
        for n in 0..SLOTS {
            let lock = match OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .share_mode(0)
                .open(locks.join(format!("{n}.lock")))
            {
                Ok(f) => f,
                Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => continue,
                Err(e) => return Err(taking(e)),
            };
            let ac = AppContainer::create(
                &format!("{PROFILE}.{n}"),
                "Transom engine",
                sandbox::NETWORK,
            )
            .map_err(init("creating an AppContainer for the engine helper"))?;
            return Ok((lock, ac));
        }
        Err(EngineError::Init(format!(
            "{SLOTS} sessions already run in helper processes"
        )))
    }

    /// The app's standard error for the helper (FreeRDP logs to standard output: with
    /// the app's own log), or the null device if the app has none.
    fn log_handle() -> io::Result<OwnedHandle> {
        match io::stderr().as_handle().try_clone_to_owned() {
            Ok(h) => Ok(h),
            Err(_) => Ok(OpenOptions::new().write(true).open("NUL")?.into()),
        }
    }

    /// Start the helper `path` in a free slot: the connection to it, its process, and
    /// the FreeRDP folder it uses (its AppContainer's).
    pub(crate) fn spawn(path: &Path) -> Result<(Stream, HelperChild, PathBuf), EngineError> {
        let (slot, ac) = take_slot()?;
        let folder = ac
            .folder()
            .map_err(init("finding the engine helper's AppContainer folder"))?;
        // The profile service makes the folder, and the helper can't replace it (only
        // what is in it): it must be a folder, not a link.
        if !std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
            return Err(EngineError::Init(format!(
                "the engine helper's AppContainer folder {} isn't a folder",
                folder.display()
            )));
        }
        // No process runs in this AppContainer now (the slot was free), so what is in
        // its folder doesn't change while it is checked and cleared.
        let freerdp = folder.join("FreeRDP");
        let temp = folder.join("Temp");
        let prepare = init("preparing the engine helper's folders");
        remove(&temp).map_err(&prepare)?;
        for dir in [&freerdp, &temp] {
            plain_folder(dir).map_err(&prepare)?;
        }
        clear_trust(&freerdp).map_err(init("clearing the engine helper's certificates"))?;

        let pipes = init("creating the engine helper's pipes");
        let (to_helper, ours_w) = sandbox::pipe(BUFFER).map_err(&pipes)?;
        let (ours_r, from_helper) = sandbox::pipe(BUFFER).map_err(&pipes)?;
        let mut cmd = Command::new(path, &ac);
        cmd.arg("--ipc")
            .arg(format!("{:x}", sandbox::handle_value(&to_helper)))
            .arg(format!("{:x}", sandbox::handle_value(&from_helper)))
            .give(to_helper)
            .give(from_helper)
            .current_dir(&folder)
            .env("TEMP", &temp)
            .env("TMP", &temp);
        for (k, v) in helper_env(std::env::vars_os()) {
            cmd.env(k, v);
        }
        let log = init("the engine helper's log");
        cmd.stdin(File::open("NUL").map_err(&log)?.into())
            .stdout(log_handle().map_err(&log)?)
            .stderr(log_handle().map_err(&log)?);
        let child = cmd.spawn().map_err(|e| {
            EngineError::Init(format!(
                "starting the engine helper {} in an AppContainer: {e}",
                path.display()
            ))
        })?;
        tracing::info!(
            pid = child.id(),
            container = ac.name(),
            "engine helper started"
        );
        Ok((
            Stream::from_pipes(ours_r, ours_w),
            HelperChild { child, _slot: slot },
            freerdp,
        ))
    }

    /// What a helper that exited while starting most likely lacked, added to the error.
    pub(crate) fn explain(e: EngineError) -> EngineError {
        match e {
            // STATUS_DLL_NOT_FOUND, STATUS_ACCESS_DENIED: the loader couldn't open one of
            // its DLLs (or the program).
            EngineError::Init(m) if m.contains("0xc0000135") || m.contains("0xc0000022") => {
                EngineError::Init(format!(
                    "{m}: a library it needs is missing or can't be read from an AppContainer \
                     (its folder must let ALL APPLICATION PACKAGES read it, as Program Files does)"
                ))
            }
            e => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_computer_is_recognised() {
        for host in [
            "localhost",
            "LocalHost.",
            "tunnel.localhost",
            "127.0.0.1",
            "127.1.2.3",
            "::1",
            "[::1]",
            "::ffff:127.0.0.1",
        ] {
            assert!(is_loopback(host), "{host}");
        }
        for host in [
            "rdp.example.com",
            "10.0.0.1",
            "192.168.1.2",
            "fe80::1",
            "localhost.example",
        ] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    fn config(host: &str) -> SessionConfig {
        SessionConfig {
            host: host.into(),
            port: 3389,
            username: None,
            domain: None,
            password: None,
            security: Default::default(),
            cert_policy: Default::default(),
            scale_mode: Default::default(),
            fit_mode: Default::default(),
            clipboard: Default::default(),
            audio: Default::default(),
            microphone: false,
            kerberos: false,
            initial: transom_view_core::geometry::DesktopRequest {
                size: transom_view_core::geometry::Size::new(64, 48),
                scale: transom_view_core::geometry::ScaleFactors::UNSCALED,
            },
            monitors: Vec::new(),
            gateway: None,
            video_decode: Default::default(),
            redirections: Default::default(),
        }
    }

    #[test]
    fn sessions_that_need_what_an_appcontainer_lacks_stay_in_process() {
        use transom_view_core::config::GatewayConfig;
        use transom_view_core::devices::{DriveShare, UsbSelector};

        assert_eq!(in_process_reason(&config("rdp.example.com")), None);
        type Change = fn(&mut SessionConfig);
        let cases: [(&str, Change); 9] = [
            ("USB", |c| {
                c.redirections
                    .usb
                    .push(UsbSelector::VidPid { vid: 1, pid: 2 })
            }),
            ("drives", |c| {
                c.redirections.drives.push(DriveShare {
                    name: "home".into(),
                    path: "C:\\Users".into(),
                })
            }),
            ("smart cards", |c| c.redirections.smartcards = true),
            ("printers", |c| c.redirections.printers = true),
            ("serial", |c| {
                c.redirections
                    .serial_ports
                    .push(transom_view_core::devices::SerialPort {
                        name: "COM1".into(),
                        path: "COM1".into(),
                    })
            }),
            ("microphone", |c| c.microphone = true),
            ("Kerberos", |c| c.kerberos = true),
            ("loopback", |c| c.host = "127.0.0.1".into()),
            ("gateway", |c| {
                c.gateway = Some(GatewayConfig {
                    host: "localhost".into(),
                    port: 443,
                    username: None,
                    domain: None,
                    password: None,
                    same_credentials: true,
                })
            }),
        ];
        for (what, set) in cases {
            let mut c = config("rdp.example.com");
            set(&mut c);
            assert!(in_process_reason(&c).is_some(), "{what}");
        }
    }

    #[test]
    fn only_the_windows_variables_it_needs_are_kept() {
        let vars = [
            ("Path", r"C:\msys64\clang64\bin"),
            ("SystemRoot", r"C:\Windows"),
            ("USERPROFILE", r"C:\Users\ana"),
            ("APPDATA", r"C:\Users\ana\AppData\Roaming"),
            ("rust_log", "debug"),
            ("SSH_AUTH_SOCK", r"\\.\pipe\openssh-ssh-agent"),
            ("TEMP", r"C:\Users\ana\AppData\Local\Temp"),
        ];
        let kept: Vec<String> = helper_env(
            vars.iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        )
        .into_iter()
        .map(|(k, _)| k.into_string().unwrap())
        .collect();
        assert_eq!(kept, ["SystemRoot", "USERPROFILE", "rust_log"]);
    }

    #[test]
    fn a_stored_certificate_is_removed_before_a_session() {
        let dir = std::env::temp_dir().join(format!(
            "transom-ipc-trust-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["server", "certs", "licenses"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            std::fs::write(dir.join(sub).join("x.pem"), "x").unwrap();
        }
        clear_trust(&dir).unwrap();
        assert!(!dir.join("server").exists());
        assert!(!dir.join("certs").exists());
        assert!(
            dir.join("licenses").join("x.pem").exists(),
            "the licence store stays"
        );
        clear_trust(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A helper can put links in its folder, to anywhere the user can write. Cleaning
    /// up never goes through them. (Unix symbolic links stand in for junctions here:
    /// making either on Windows needs what tests don't have, a privilege or a
    /// `FSCTL_SET_REPARSE_POINT` of their own.)
    #[test]
    #[cfg(unix)]
    fn cleaning_up_never_follows_a_link_the_helper_made() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "transom-ipc-links-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        let outside = base.join("outside"); // the user's own files
        let folder = base.join("ac"); // the AppContainer's folder
        for sub in ["server", "certs", "FreeRDP"] {
            fs::create_dir_all(outside.join(sub)).unwrap();
            fs::write(outside.join(sub).join("keep"), "x").unwrap();
        }
        fs::create_dir_all(&folder).unwrap();
        let freerdp = folder.join("FreeRDP");

        // A link in the FreeRDP folder's place: replaced by a folder of its own.
        symlink(&outside, &freerdp).unwrap();
        plain_folder(&freerdp).unwrap();
        assert!(fs::symlink_metadata(&freerdp).unwrap().is_dir());
        // A link in server's place, a file in certs': both go, and nothing else.
        symlink(outside.join("server"), freerdp.join("server")).unwrap();
        fs::write(freerdp.join("certs"), "x").unwrap();
        clear_trust(&freerdp).unwrap();
        assert!(fs::symlink_metadata(freerdp.join("server")).is_err());
        assert!(fs::symlink_metadata(freerdp.join("certs")).is_err());
        // A folder with a link in it: the link goes, not what it points to.
        let temp = folder.join("Temp");
        fs::create_dir_all(&temp).unwrap();
        symlink(&outside, temp.join("escape")).unwrap();
        remove(&temp).unwrap();
        assert!(fs::symlink_metadata(&temp).is_err());

        for sub in ["server", "certs", "FreeRDP"] {
            assert!(outside.join(sub).join("keep").exists(), "{sub}");
        }
        fs::remove_dir_all(&base).unwrap();
    }
}
