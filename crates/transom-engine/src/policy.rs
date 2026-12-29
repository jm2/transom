// SPDX-License-Identifier: Apache-2.0
//! What one session needs from the system beyond the helper's base (its libraries,
//! DNS, TLS trust, Kerberos configuration): the input to the sandbox (ADR 0009,
//! Containment).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use transom_view_core::config::{AudioMode, SessionConfig};
use transom_view_core::devices::{self, UsbDevice};
use transom_view_core::video::VideoDecode;

/// The files, devices and sockets a session's redirections need, and the features it
/// uses. Computed from the profile, so the sandbox is no wider than the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// FreeRDP's configuration folder, which the session reads but writes only in its
    /// [`WRITABLE_CONFIG_FOLDERS`] (in `read_write`). FreeRDP trusts, without asking, a
    /// server certificate stored in its `server` folder and CA certificates in its
    /// `certs` folder; Transom never has it store one (its own trust store decides,
    /// ADR 0001), so one there would have been put there by a helper, for a later
    /// session, in a helper or in the app, to trust.
    pub config_dir: Option<PathBuf>,
    /// Files and folders the session reads and writes: FreeRDP's licence cache (and,
    /// sharing printers, its printers' settings), drives shared with the server, and a
    /// Kerberos ticket cache kept on disk (it stores the tickets it gets for the server
    /// there).
    pub read_write: Vec<PathBuf>,
    /// Files and folders the session only reads beyond the sandbox's base (libraries,
    /// name resolution, TLS trust, Kerberos' configuration): what the libraries read
    /// about the devices it uses (their folders in sysfs, udev's record of a USB
    /// device), and VA-API's and Mesa's configuration.
    pub read_only: Vec<PathBuf>,
    /// Device nodes the session opens: serial ports, the GPU's render node for
    /// hardware video decoding, the usbfs nodes of the USB devices it shares.
    pub devices: Vec<PathBuf>,
    /// Folders the session lists without reading their files: where libdrm and
    /// libudev look for devices.
    pub list_only: Vec<PathBuf>,
    /// The USB devices the session shares: those the profile names that are attached
    /// when the helper starts (their nodes are in `devices`). FreeRDP gets them by
    /// bus address, so that it opens no other: one plugged in later isn't shared.
    pub usb: Vec<UsbDevice>,
    /// Unix sockets the session connects to: pcscd, CUPS, the sound server, a KCM
    /// ticket cache.
    pub unix_sockets: Vec<PathBuf>,
    /// The Kerberos ticket cache may be in the kernel's keyring (`KEYRING:`).
    pub kernel_keyring: bool,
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
    /// Without `KRB5CCNAME`: the cache krb5.conf names, if it names one this can read.
    pub default_ccache: Option<crate::krb5_conf::DefaultCcache>,
    /// For the default ticket cache's name.
    pub uid: u32,
    /// The USB devices attached now ([`devices::usb_devices`]).
    pub usb_devices: Vec<UsbDevice>,
    /// Where the system's `/dev`, `/sys`, `/run` and `/etc` are looked for: `None`
    /// for `/`; a folder of fakes in tests.
    pub root: Option<PathBuf>,
}

impl Env {
    pub fn from_process() -> Self {
        let path = |k| {
            std::env::var_os(k)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let text = |k| std::env::var(k).ok().filter(|v| !v.is_empty());
        let krb5ccname = text("KRB5CCNAME");
        let uid = rustix::process::getuid().as_raw();
        // What the Kerberos library in this process would read (the UI passes on
        // KRB5_CONFIG and TMPDIR).
        let default_ccache = match krb5ccname {
            Some(_) => None,
            None => crate::krb5_conf::default_ccache_name(
                text("KRB5_CONFIG").as_deref(),
                uid,
                path("TMPDIR").as_deref(),
            ),
        };
        Self {
            xdg_runtime_dir: path("XDG_RUNTIME_DIR"),
            pulse_server: text("PULSE_SERVER"),
            pcsclite_csock_name: path("PCSCLITE_CSOCK_NAME"),
            cups_server: text("CUPS_SERVER"),
            krb5ccname,
            default_ccache,
            uid,
            usb_devices: devices::usb_devices(),
            root: None,
        }
    }

    /// `path` (relative) under [`root`](Self::root).
    fn system(&self, path: &str) -> PathBuf {
        self.root.as_deref().unwrap_or(Path::new("/")).join(path)
    }
}

/// sssd-kcm's (and Heimdal's) socket, for a `KCM:` ticket cache.
const KCM: &str = "/run/.heim_org.h5l.kcm-socket";
/// pcscd's socket when `PCSCLITE_CSOCK_NAME` doesn't name one.
const PCSCD: &str = "/run/pcscd/pcscd.comm";
/// CUPS' local socket (FreeRDP's printer backend talks IPP to it) when `CUPS_SERVER`
/// doesn't name one (a Flatpak with `--socket=cups` sets it).
#[cfg(not(target_os = "macos"))]
const CUPS: &str = "/run/cups/cups.sock";
/// macOS's: cupsd's domain socket.
#[cfg(target_os = "macos")]
const CUPS: &str = "/private/var/run/cupsd";
/// The character device major of USB devices' usbfs nodes (`USB_DEVICE_MAJOR`).
const USB_DEVICE_MAJOR: u32 = 189;

/// The folders of FreeRDP's configuration folder that it writes in: its licence cache
/// (always), and its printers' settings (when printers are shared).
/// `sandbox::create_config_dir` creates them, since a sandboxed FreeRDP can't.
pub const WRITABLE_CONFIG_FOLDERS: [&str; 2] = ["licenses", "printers"];

impl SandboxPolicy {
    /// What `config` needs, for redirections as [`devices::usable`] leaves them (the
    /// engine drops the same ones).
    pub fn for_session(config: &SessionConfig, config_dir: &Path, env: &Env) -> Self {
        // What the engine shares of the session's redirections (`devices::usable`,
        // against the USB devices attached when the helper started).
        let (r, _) = devices::usable_with(&config.redirections, &env.usb_devices);
        let audio = config.audio == AudioMode::Local;
        let [licences, printers] = WRITABLE_CONFIG_FOLDERS.map(|f| config_dir.join(f));
        let mut p = Self {
            config_dir: Some(config_dir.to_owned()),
            read_write: std::iter::once(licences)
                .chain(r.printers.then_some(printers))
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
            p.unix_sockets.extend(pulse_sockets(env));
        }
        if config.kerberos {
            p.ticket_cache(env);
        }
        if config.video_decode != VideoDecode::Software {
            p.gpu(env);
        }
        // The attached devices the selectors match; `usable_with` dropped each selector
        // that matches one that can't be shared.
        p.usb(devices::usb_matching(&r.usb, &env.usb_devices), env);
        p
    }

    /// What hardware video decoding uses: the render node FFmpeg opens for VA-API
    /// (with no device named, it opens the first of renderD128 to renderD135 there
    /// is), the folder libdrm lists the GPU's nodes in, the GPU's folder in sysfs,
    /// where libdrm reads what it is (its vendor, its PCI address), and VA-API's and
    /// Mesa's configuration, where there is one. Without a render node, nothing:
    /// FFmpeg finds no device, and the engine decodes in software.
    fn gpu(&mut self, env: &Env) {
        let dri = env.system("dev/dri");
        let Some(name) = (128..136)
            .map(|n| format!("renderD{n}"))
            .find(|n| dri.join(n).exists())
        else {
            return;
        };
        self.devices.push(dri.join(&name));
        self.list_only.push(dri);
        let device = env.system("sys/class/drm").join(&name).join("device");
        match std::fs::canonicalize(&device) {
            Ok(folder) => self.read_only.push(folder),
            Err(e) => tracing::debug!(path = %device.display(), "the GPU's sysfs folder: {e}"),
        }
        for file in ["etc/libva.conf", "etc/drirc"] {
            let file = env.system(file);
            if file.exists() {
                self.read_only.push(file);
            }
        }
    }

    /// What sharing `attached` uses: each device's usbfs node; its folder in sysfs
    /// (libusb reads its descriptors there and libudev its uevent; its interfaces'
    /// folders are inside); udev's record of it, where udev keeps one (libudev skips a
    /// device whose record it can't read); and the folders libudev and libusb list to
    /// find devices. Other devices' folders stay closed, so libusb finds only these.
    ///
    /// A device whose folder isn't found is left out: libusb wouldn't find it, and
    /// FreeRDP crashes when it can't open a device it was given.
    fn usb(&mut self, attached: Vec<UsbDevice>, env: &Env) {
        let mut shared = Vec::new();
        for d in attached {
            // The node's minor number, as the kernel numbers usbfs nodes.
            let (Some(bus), Some(address)) = (d.bus.checked_sub(1), d.address.checked_sub(1))
            else {
                continue;
            };
            let minor = u32::from(bus) * 128 + u32::from(address);
            let sysfs = env.system(&format!("sys/dev/char/{USB_DEVICE_MAJOR}:{minor}"));
            match std::fs::canonicalize(&sysfs) {
                Ok(folder) => self.read_only.push(folder),
                Err(e) => {
                    tracing::warn!(device = %d.label(), "not sharing it: its sysfs folder: {e}");
                    continue;
                }
            }
            let record = env.system(&format!("run/udev/data/c{USB_DEVICE_MAJOR}:{minor}"));
            if record.exists() {
                self.read_only.push(record);
            }
            self.devices.push(d.node.clone());
            shared.push(d);
        }
        if !shared.is_empty() {
            for folder in ["sys/bus", "sys/class", "dev/bus/usb"] {
                let folder = env.system(folder);
                if folder.is_dir() {
                    self.list_only.push(folder);
                }
            }
        }
        self.usb = shared;
    }

    /// Where the Kerberos tickets are: `KRB5CCNAME`, or, without it, the default that
    /// krb5.conf names, or, if it names none this can read, those of the usual three
    /// that exist. A default that only Kerberos before 1.22 reads gets both.
    fn ticket_cache(&mut self, env: &Env) {
        let (name, usual) = match (&env.krb5ccname, &env.default_ccache) {
            (Some(name), _) => (Some(name.as_str()), false),
            (None, Some(d)) => (Some(d.name.as_str()), d.skipped_from_1_22),
            (None, None) => (None, true),
        };
        if let Some(name) = name {
            match ccache(name) {
                Ccache::Disk(path) => self.read_write.push(path),
                Ccache::Keyring => self.kernel_keyring = true,
                Ccache::Kcm => self.unix_sockets.push(KCM.into()),
                Ccache::Other => {}
            }
        }
        if usual {
            let file = PathBuf::from(format!("/tmp/krb5cc_{}", env.uid));
            if file.exists() && !self.read_write.contains(&file) {
                self.read_write.push(file);
            }
            if Path::new(KCM).exists() && !self.unix_sockets.iter().any(|s| s == Path::new(KCM)) {
                self.unix_sockets.push(KCM.into());
            }
            self.kernel_keyring = true;
        }
    }
}

/// The PulseAudio (or PipeWire-Pulse) sockets: each local one `PULSE_SERVER` names (it
/// can list several, separated by spaces), else `$XDG_RUNTIME_DIR/pulse/native`.
fn pulse_sockets(env: &Env) -> Vec<PathBuf> {
    if let Some(s) = &env.pulse_server {
        // "unix:/path", or a bare path; other forms (tcp:, {machine-id}…) aren't
        // sockets on disk.
        return s
            .split_whitespace()
            .filter_map(|address| {
                let path = address.strip_prefix("unix:").unwrap_or(address);
                Path::new(path).is_absolute().then(|| path.into())
            })
            .collect();
    }
    env.xdg_runtime_dir
        .iter()
        .map(|dir| dir.join("pulse").join("native"))
        .collect()
}

/// Where a ticket cache is kept.
#[derive(Debug, PartialEq, Eq)]
enum Ccache {
    /// A file, or a folder of them (`DIR:`).
    Disk(PathBuf),
    Keyring,
    Kcm,
    /// In memory, or nothing we know.
    Other,
}

/// The cache a `KRB5CCNAME` names.
fn ccache(name: &str) -> Ccache {
    let disk = |path: &str| {
        let path = Path::new(OsStr::new(path));
        if path.is_absolute() {
            Ccache::Disk(path.to_owned())
        } else {
            Ccache::Other
        }
    };
    match name.split_once(':') {
        Some(("FILE", p)) => disk(p),
        // "DIR::/dir/tkt" is one cache of the collection in /dir, which also keeps the
        // name of the primary one: the folder.
        Some(("DIR", p)) => match p.strip_prefix(':') {
            Some(file) => match Path::new(file).parent() {
                Some(dir) => disk(&dir.to_string_lossy()),
                None => Ccache::Other,
            },
            None => disk(p),
        },
        Some(("KEYRING", _)) => Ccache::Keyring,
        Some(("KCM", _)) => Ccache::Kcm,
        Some(_) => Ccache::Other, // MEMORY:, API:, …
        None => disk(name),
    }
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
            // Hardware decoding looks for the machine's GPU: see `a_gpu_for_hardware_video`.
            video_decode: VideoDecode::Software,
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
        // Read, and written only in the licence cache: not where FreeRDP keeps the
        // certificates it trusts.
        assert_eq!(
            p,
            SandboxPolicy {
                config_dir: Some("/cfg".into()),
                read_write: vec!["/cfg/licenses".into()],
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
            default_ccache: None,
            uid: 1000,
            usb_devices: Vec::new(),
            root: None,
        };
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &env);
        // The missing folder is dropped, as the engine drops it. (In a Flatpak without
        // the pcsc and cups sockets, smart cards and printers would be too.)
        assert_eq!(
            p.read_write,
            [
                PathBuf::from("/cfg/licenses"),
                "/cfg/printers".into(),
                dir,
                "/tmp/krb5cc_1000".into()
            ]
        );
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
        assert!(p.read_only.is_empty() && !p.kernel_keyring);
        assert!(p.audio && p.kerberos && !p.microphone);
    }

    #[test]
    fn sockets_come_from_the_environment() {
        let env = |pulse: &str| Env {
            xdg_runtime_dir: Some("/run/user/1".into()),
            pulse_server: Some(pulse.into()),
            ..Default::default()
        };
        let none: [PathBuf; 0] = [];
        assert_eq!(
            pulse_sockets(&env("unix:/tmp/pulse.sock")),
            [PathBuf::from("/tmp/pulse.sock")]
        );
        assert_eq!(pulse_sockets(&env("tcp:localhost")), none);
        // A list: each local socket in it.
        assert_eq!(
            pulse_sockets(&env("tcp:h unix:/a/native  /b/native {id}unix:/c")),
            [PathBuf::from("/a/native"), PathBuf::from("/b/native")]
        );
        assert_eq!(
            pulse_sockets(&Env {
                xdg_runtime_dir: Some("/run/user/1".into()),
                ..Default::default()
            }),
            [PathBuf::from("/run/user/1/pulse/native")]
        );
        assert_eq!(pulse_sockets(&Env::default()), none);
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
        let disk = |p: &str| Ccache::Disk(p.into());
        assert_eq!(ccache("FILE:/tmp/k"), disk("/tmp/k"));
        assert_eq!(ccache("DIR::/run/k/tkt"), disk("/run/k"));
        assert_eq!(ccache("DIR:/run/k"), disk("/run/k"));
        assert_eq!(ccache("/tmp/k"), disk("/tmp/k"));
        assert_eq!(ccache("KEYRING:persistent:1000"), Ccache::Keyring);
        assert_eq!(ccache("KCM:"), Ccache::Kcm);
        assert_eq!(ccache("KCM:1000"), Ccache::Kcm);
        assert_eq!(ccache("MEMORY:x"), Ccache::Other);
        assert_eq!(ccache("FILE:relative"), Ccache::Other);
    }

    #[test]
    fn without_krb5ccname_the_cache_krb5_conf_names() {
        let mut c = config(Redirections::default());
        c.kerberos = true;
        let default = |skipped_from_1_22| crate::krb5_conf::DefaultCcache {
            name: "DIR:/run/user/1000/krb5cc".into(),
            skipped_from_1_22,
        };
        let env = Env {
            default_ccache: Some(default(false)),
            ..Default::default()
        };
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &env);
        assert_eq!(
            p.read_write,
            [
                PathBuf::from("/cfg/licenses"),
                "/run/user/1000/krb5cc".into()
            ]
        );
        assert!(!p.kernel_keyring && p.unix_sockets.is_empty());
        // One that Kerberos 1.22 and later skip: that cache, and the usual ones too.
        let both = Env {
            default_ccache: Some(default(true)),
            ..env.clone()
        };
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &both);
        assert_eq!(
            p.read_write[..2],
            [
                PathBuf::from("/cfg/licenses"),
                "/run/user/1000/krb5cc".into()
            ]
        );
        assert!(p.kernel_keyring);
        // KRB5CCNAME wins.
        let env = Env {
            krb5ccname: Some("KCM:".into()),
            ..env
        };
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &env);
        assert_eq!(p.unix_sockets, [PathBuf::from(KCM)]);
        assert_eq!(p.read_write, [PathBuf::from("/cfg/licenses")]);
    }

    #[test]
    fn without_krb5ccname_the_usual_caches_that_exist() {
        let mut c = config(Redirections::default());
        c.kerberos = true;
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &Env::default());
        // KEYRING: can't be checked from here; the others only if they exist.
        assert!(p.kernel_keyring);
        assert_eq!(p.read_write[0], PathBuf::from("/cfg/licenses"));
        let mut k = c.clone();
        k.kerberos = false;
        let none = SandboxPolicy::for_session(&k, Path::new("/cfg"), &Env::default());
        assert!(!none.kernel_keyring && none.unix_sockets.is_empty());
    }

    /// A folder of fakes for `/dev`, `/sys`, `/run` and `/etc`, removed when dropped.
    struct Root(PathBuf);

    impl Root {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("transom-engine-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Root(std::fs::canonicalize(dir).unwrap())
        }

        fn path(&self, p: &str) -> PathBuf {
            self.0.join(p)
        }

        fn dir(&self, p: &str) -> PathBuf {
            let p = self.path(p);
            std::fs::create_dir_all(&p).unwrap();
            p
        }

        fn file(&self, p: &str) -> PathBuf {
            let p = self.path(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            p
        }

        fn link(&self, p: &str, target: &str) {
            let p = self.path(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, p).unwrap();
        }

        fn env(&self, usb_devices: Vec<UsbDevice>) -> Env {
            Env {
                usb_devices,
                root: Some(self.0.clone()),
                ..Env::default()
            }
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_gpu_for_hardware_video() {
        let root = Root::new("gpu");
        root.file("dev/dri/card1");
        let node = root.file("dev/dri/renderD129");
        let gpu = root.dir("sys/devices/pci0000:00/0000:00:02.0/drm/renderD129");
        root.link(
            "sys/class/drm/renderD129",
            "../../devices/pci0000:00/0000:00:02.0/drm/renderD129",
        );
        root.link(
            "sys/devices/pci0000:00/0000:00:02.0/drm/renderD129/device",
            "../../../0000:00:02.0",
        );
        let libva = root.file("etc/libva.conf");
        let mut c = config(Redirections::default());
        c.video_decode = VideoDecode::Auto;
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &root.env(Vec::new()));
        // The first render node there is, as FFmpeg picks one; the GPU's folder, not
        // its render node's (libdrm reads the PCI device's files).
        assert_eq!(p.devices, [node]);
        assert_eq!(p.list_only, [root.path("dev/dri")]);
        assert_eq!(
            p.read_only,
            [gpu.parent().unwrap().parent().unwrap().to_owned(), libva]
        );
        assert!(p.usb.is_empty());
        // Decoding in software: no GPU.
        c.video_decode = VideoDecode::Software;
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &root.env(Vec::new()));
        assert!(p.devices.is_empty() && p.list_only.is_empty() && p.read_only.is_empty());
        // No render node: nothing either (FFmpeg finds no device and the engine
        // decodes in software).
        let none = Root::new("no-gpu");
        none.file("dev/dri/card0");
        c.video_decode = VideoDecode::Auto;
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &none.env(Vec::new()));
        assert!(p.devices.is_empty() && p.list_only.is_empty() && p.read_only.is_empty());
    }

    fn usb(root: &Root, bus: u8, address: u8, vid: u16, classes: &[u8]) -> UsbDevice {
        UsbDevice {
            bus,
            address,
            vid,
            pid: 0xfffe,
            classes: classes.to_vec(),
            manufacturer: None,
            product: None,
            node: root.file(&format!("dev/bus/usb/{bus:03}/{address:03}")),
        }
    }

    #[test]
    fn the_usb_devices_attached_and_nothing_else() {
        use transom_view_core::devices::UsbSelector;
        let root = Root::new("usb");
        // Bus 1, device 2 (minor 1) has a folder and a udev record; bus 2, device 5
        // (minor 132) a folder only.
        let one = root.dir("sys/devices/pci0000:00/0000:00:14.0/usb1/1-2");
        root.dir("sys/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0");
        root.link(
            "sys/dev/char/189:1",
            "../../devices/pci0000:00/0000:00:14.0/usb1/1-2",
        );
        let record = root.file("run/udev/data/c189:1");
        let two = root.dir("sys/devices/pci0000:00/0000:00:14.0/usb2/2-1");
        root.link(
            "sys/dev/char/189:132",
            "../../devices/pci0000:00/0000:00:14.0/usb2/2-1",
        );
        root.dir("sys/bus/usb/devices");
        root.dir("sys/class");
        let shared = [
            usb(&root, 1, 2, 0xfff0, &[0xff]),
            usb(&root, 2, 5, 0xfff1, &[0x08]),
        ];
        let keyboard = usb(&root, 1, 3, 0xfff2, &[0x03]);
        let other = usb(&root, 1, 4, 0xfff3, &[0xff]);
        // Selected, but gone from sysfs (unplugged since it was listed).
        let gone = usb(&root, 1, 6, 0xfff4, &[0xff]);
        let attached = vec![
            shared[0].clone(),
            keyboard.clone(),
            other,
            gone.clone(),
            shared[1].clone(),
        ];
        let select = |d: &UsbDevice| d.selector();
        let c = config(Redirections {
            usb: vec![
                select(&shared[0]),
                select(&keyboard),
                select(&shared[1]),
                select(&gone),
                // Not attached: nothing to open.
                UsbSelector::VidPid {
                    vid: 0xfff9,
                    pid: 1,
                },
            ],
            ..Default::default()
        });
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &root.env(attached));
        // The input device stays local; the one not selected and the one gone are out
        // of reach.
        assert_eq!(p.usb, shared);
        assert_eq!(p.devices, [shared[0].node.clone(), shared[1].node.clone()]);
        assert_eq!(p.read_only, [one, record, two]);
        assert_eq!(
            p.list_only,
            [
                root.path("sys/bus"),
                root.path("sys/class"),
                root.path("dev/bus/usb")
            ]
        );
        // None of them attached: nothing.
        let p = SandboxPolicy::for_session(&c, Path::new("/cfg"), &root.env(Vec::new()));
        assert!(p.usb.is_empty() && p.devices.is_empty() && p.list_only.is_empty());
    }
}
