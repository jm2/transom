// SPDX-License-Identifier: Apache-2.0
//! Server certificate identity and the trust-on-first-use store.
//!
//! Flow (PLAN §9): FreeRDP validates against the system CA first; only certificates
//! it can't validate reach us. Those are checked against [`TrustStore`]: a known
//! fingerprint connects silently, an unknown one asks the user, and a *changed* one
//! is blocked by default with a prominent warning.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// A server certificate as presented to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInfo {
    pub host: String,
    pub port: u16,
    pub subject: String,
    pub issuer: String,
    /// SHA-256 over the DER certificate, formatted by [`format_fingerprint`].
    pub fingerprint_sha256: String,
}

/// SHA-256 fingerprint of a DER certificate, formatted the way `grdctl` and
/// `openssl x509 -fingerprint -sha256` print it: upper-case hex pairs joined by `:`.
pub fn fingerprint_sha256(der: &[u8]) -> String {
    format_fingerprint(&Sha256::digest(der))
}

/// Format raw digest bytes as `AB:CD:…`.
pub fn format_fingerprint(digest: &[u8]) -> String {
    let mut s = String::with_capacity(digest.len() * 3);
    for (i, b) in digest.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Normalise a fingerprint typed or pasted by a user (any case, with or without
/// `:`/spaces) for comparison. Returns `None` if it isn't 32 bytes of hex.
pub fn normalize_fingerprint(input: &str) -> Option<String> {
    let hex: String = input
        .chars()
        .filter(|c| !matches!(c, ':' | ' ' | '-'))
        .collect();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect::<Option<_>>()?;
    Some(format_fingerprint(&bytes))
}

/// Result of looking a certificate up in the [`TrustStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustStatus {
    /// This host:port presented this fingerprint before and the user trusted it.
    Trusted,
    /// Never seen: ask the user (show the fingerprint for out-of-band comparison).
    Unknown,
    /// This host:port previously presented a *different* certificate.
    Changed { previous: String },
}

/// Fingerprints the user chose to trust, persisted as TOML.
///
/// Every change re-reads the file and merges into it, under a lock, so two Transom
/// processes don't drop each other's certificates. An entry whose fingerprint can't be
/// read is kept, and counts as a different certificate: never as trusted, and never as
/// a host seen for the first time.
#[derive(Debug, Clone)]
pub struct TrustStore {
    path: PathBuf,
    /// Host key → fingerprint, normalised when it could be, as written otherwise.
    hosts: BTreeMap<String, String>,
    /// Whether changes are written to `path`. Off when the file couldn't be read, so
    /// a store that's empty for that reason never replaces it.
    saves: bool,
    /// Fingerprints the user trusted in this run that couldn't be saved: they're
    /// trusted until the program exits, whatever the file says meanwhile, and take the
    /// place of the file's entry for the same host.
    unsaved: BTreeMap<String, String>,
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct TrustFile {
    #[serde(default)]
    hosts: BTreeMap<String, String>,
}

/// Errors loading the trust store.
#[derive(Debug, thiserror::Error)]
pub enum TrustStoreError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("malformed trust store: {0}")]
    Parse(#[from] toml::de::Error),
}

impl From<TrustStoreError> for io::Error {
    fn from(e: TrustStoreError) -> Self {
        match e {
            TrustStoreError::Io(e) => e,
            TrustStoreError::Parse(e) => io::Error::new(io::ErrorKind::InvalidData, e),
        }
    }
}

/// How [`TrustStore::open`] found the trust store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustLoad {
    /// Read, or there was none yet.
    Loaded,
    /// The file couldn't be parsed: it was moved to `moved_to` (never over an earlier
    /// copy), and the store starts empty. `None` when another Transom moved it aside
    /// first: the copy is beside where the file was, under a name this one doesn't know.
    Reset {
        moved_to: Option<PathBuf>,
        error: String,
    },
    /// The file couldn't be read, or a damaged one couldn't be moved aside: the store
    /// is empty for this run, and saves nothing, so the file is left as it is.
    Unavailable { error: String },
}

fn host_key(host: &str, port: u16) -> String {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let h = h.trim_end_matches('.');
    if h.contains(':') {
        format!("[{h}]:{port}")
    } else {
        format!("{h}:{port}")
    }
}

/// The entries of the trust store at `path` (none if there's no file). Fingerprints
/// are normalised where they can be, and kept as written where they can't.
fn read_hosts(path: &Path) -> Result<BTreeMap<String, String>, TrustStoreError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.into()),
    };
    let f: TrustFile = toml::from_str(&text)?;
    Ok(f.hosts
        .into_iter()
        .map(|(k, v)| {
            (
                k.to_ascii_lowercase(),
                normalize_fingerprint(&v).unwrap_or(v),
            )
        })
        .collect())
}

fn write_hosts(path: &Path, hosts: &BTreeMap<String, String>) -> io::Result<()> {
    let body = toml::to_string_pretty(&TrustFile {
        hosts: hosts.clone(),
    })
    .map_err(io::Error::other)?;
    let text = format!("# Transom: server certificates you chose to trust (SHA-256).\n{body}");
    crate::fsutil::write_atomic(path, text.as_bytes())
}

/// How long [`lock`] waits for another process to finish with the trust store: it
/// runs on the UI thread. A rewrite takes milliseconds; one that takes longer (a
/// stalled network share) fails instead of freezing the window.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

/// An exclusive lock on the trust store at `path`, held while it is read and
/// rewritten: a lock file beside it, as the file itself is replaced on every write.
/// `WouldBlock` if another process holds it for longer than [`LOCK_WAIT`].
fn lock(path: &Path) -> io::Result<std::fs::File> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock_path = path.with_file_name(format!(".{}.lock", name.to_string_lossy()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(lock_path)?;
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another Transom is still saving the trusted certificates",
                ));
            }
        }
    }
}

/// Move the damaged trust store at `path` aside, to a name with the current time that
/// isn't taken yet (an earlier copy is never overwritten). Returns where it went.
fn move_aside(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?
        .to_string_lossy()
        .into_owned();
    let stamp = utc_stamp(std::time::SystemTime::now());
    for n in 0..1000u32 {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let aside = path.with_file_name(format!("{name}.broken-{stamp}{suffix}"));
        // A hard link fails rather than replace a file that's there (a rename, on
        // Windows too, would replace it, even one made a moment ago).
        match std::fs::hard_link(path, &aside) {
            Ok(()) => {
                std::fs::remove_file(path)?;
                return Ok(aside);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            // No hard links here (FAT, some network shares): rename, to a name that
            // wasn't taken just before.
            Err(_) => {
                if aside.symlink_metadata().is_ok() {
                    continue;
                }
                std::fs::rename(path, &aside)?;
                return Ok(aside);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free name to move the trust store aside",
    ))
}

/// `t` as `YYYYMMDD-HHMMSS` in UTC.
fn utc_stamp(t: std::time::SystemTime) -> String {
    let secs = t
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

impl TrustStore {
    /// Load from `path`; a missing file is an empty store.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, TrustStoreError> {
        let path = path.into();
        let hosts = read_hosts(&path)?;
        Ok(Self {
            path,
            hosts,
            saves: true,
            unsaved: BTreeMap::new(),
        })
    }

    /// Load from `path`, coping with a file that can't be used (and saying how in the
    /// [`TrustLoad`], for the user): one that can't be parsed is moved aside (if it
    /// still can't under the lock) and the store starts empty; one that can't be read
    /// is left alone, and the store is empty and saves nothing this run.
    pub fn open(path: impl Into<PathBuf>) -> (Self, TrustLoad) {
        let path = path.into();
        match Self::load(&path) {
            Ok(store) => (store, TrustLoad::Loaded),
            Err(TrustStoreError::Parse(_)) => Self::recover(path),
            Err(TrustStoreError::Io(e)) => (
                Self::unsaved(path),
                TrustLoad::Unavailable {
                    error: e.to_string(),
                },
            ),
        }
    }

    /// [`open`](Self::open) found the file damaged: decide what to do under the lock
    /// [`update`](Self::update) takes, on what the file holds now. Another Transom
    /// (in another session, sharing this folder) may have replaced it with a good one
    /// since, which is then loaded, not moved aside. If the lock can't be had, the
    /// file is left as it is and nothing is saved this run.
    fn recover(path: PathBuf) -> (Self, TrustLoad) {
        let _lock = match lock(&path) {
            Ok(lock) => lock,
            Err(e) => {
                return (
                    Self::unsaved(path),
                    TrustLoad::Unavailable {
                        error: format!(
                            "the file is damaged, and couldn't be locked to recover it: {e}"
                        ),
                    },
                );
            }
        };
        // Gone: another Transom found it damaged too, and moved it aside first. The
        // certificates trusted before are set aside all the same, so say so.
        if matches!(std::fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            return (
                Self {
                    path,
                    hosts: BTreeMap::new(),
                    saves: true,
                    unsaved: BTreeMap::new(),
                },
                TrustLoad::Reset {
                    moved_to: None,
                    error: "the file was damaged; another Transom moved it aside".into(),
                },
            );
        }
        match read_hosts(&path) {
            Ok(hosts) => (
                Self {
                    path,
                    hosts,
                    saves: true,
                    unsaved: BTreeMap::new(),
                },
                TrustLoad::Loaded,
            ),
            Err(TrustStoreError::Parse(e)) => match move_aside(&path) {
                Ok(moved_to) => (
                    Self {
                        path,
                        hosts: BTreeMap::new(),
                        saves: true,
                        unsaved: BTreeMap::new(),
                    },
                    TrustLoad::Reset {
                        moved_to: Some(moved_to),
                        error: e.to_string(),
                    },
                ),
                Err(m) => (
                    Self::unsaved(path),
                    TrustLoad::Unavailable {
                        error: format!("{e} (and it couldn't be moved aside: {m})"),
                    },
                ),
            },
            Err(TrustStoreError::Io(e)) => (
                Self::unsaved(path),
                TrustLoad::Unavailable {
                    error: e.to_string(),
                },
            ),
        }
    }

    /// An empty store for `path` that never writes it.
    pub fn unsaved(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            hosts: BTreeMap::new(),
            saves: false,
            unsaved: BTreeMap::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether changes are saved ([`remember`](Self::remember) fails otherwise).
    pub fn saves(&self) -> bool {
        self.saves
    }

    /// Read the file again, for what other Transom processes saved since. On error the
    /// store keeps what it had. A store that doesn't save doesn't read either.
    pub fn reload(&mut self) -> Result<(), TrustStoreError> {
        if self.saves {
            self.hosts = read_hosts(&self.path)?;
        }
        Ok(())
    }

    pub fn check(&self, host: &str, port: u16, fingerprint: &str) -> TrustStatus {
        let Some(fp) = normalize_fingerprint(fingerprint) else {
            return TrustStatus::Unknown;
        };
        let key = host_key(host, port);
        match self.unsaved.get(&key).or_else(|| self.hosts.get(&key)) {
            Some(known) if *known == fp => TrustStatus::Trusted,
            // Including an entry that can't be read: it's still a pin.
            Some(known) => TrustStatus::Changed {
                previous: known.clone(),
            },
            None => TrustStatus::Unknown,
        }
    }

    /// Trust `fingerprint` for host:port (replacing any previous one) and save. If
    /// saving fails it's trusted for the rest of this run all the same, in place of
    /// any previous one, through reloads and other hosts' saves.
    pub fn remember(&mut self, host: &str, port: u16, fingerprint: &str) -> io::Result<()> {
        let fp = normalize_fingerprint(fingerprint)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "bad fingerprint"))?;
        let key = host_key(host, port);
        let saved =
            self.update(|hosts| hosts.insert(key.clone(), fp.clone()).as_ref() != Some(&fp));
        match saved {
            Ok(_) => {
                self.unsaved.remove(&key);
                Ok(())
            }
            Err(e) => {
                self.unsaved.insert(key, fp);
                Err(e)
            }
        }
    }

    /// Forget host:port, for this run too, and save. Returns whether it was known.
    pub fn forget(&mut self, host: &str, port: u16) -> io::Result<bool> {
        let key = host_key(host, port);
        let was = self.unsaved.remove(&key).is_some() | self.hosts.remove(&key).is_some();
        if !self.saves {
            return Ok(was);
        }
        let on_disk = self.update(|hosts| hosts.remove(&key).is_some())?;
        Ok(was || on_disk)
    }

    /// Apply `change` to the file's current entries, under the lock, and write them if
    /// it returns that it changed something. Returns that.
    fn update(
        &mut self,
        change: impl FnOnce(&mut BTreeMap<String, String>) -> bool,
    ) -> io::Result<bool> {
        if !self.saves {
            return Err(io::Error::other(
                "the trusted certificates couldn't be read, so changes aren't saved",
            ));
        }
        let _lock = lock(&self.path)?;
        // Never write over a file that can't be read: that would drop its entries.
        let mut hosts = read_hosts(&self.path)?;
        let changed = change(&mut hosts);
        if changed {
            write_hosts(&self.path, &hosts)?;
        }
        self.hosts = hosts;
        Ok(changed)
    }
}

/// Extract the DER bytes of the first `CERTIFICATE` block in a PEM string.
pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find(BEGIN)? + BEGIN.len();
    let end = start + pem[start..].find(END)?;
    base64_decode(&pem[start..end])
}

/// Minimal standard-alphabet base64 decoder that ignores whitespace.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    }
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let (mut acc, mut bits, mut pad) = (0u32, 0u32, 0usize);
    for &c in input.as_bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return None; // data after padding
        }
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (pad <= 2).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pem_decodes() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\naGVs\nbG8=\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_to_der(pem).as_deref(), Some(&b"hello"[..]));
        assert_eq!(pem_to_der("no pem"), None);
        assert_eq!(
            base64_decode("aGVsbG8gd29ybGQ="),
            Some(b"hello world".to_vec())
        );
        assert_eq!(base64_decode("a!=="), None);
    }

    #[test]
    fn trust_store_flow() {
        let path = std::env::temp_dir()
            .join(format!("transom-trust-{}", std::process::id()))
            .join("known-hosts.toml");
        let a = fingerprint_sha256(b"cert a");
        let b = fingerprint_sha256(b"cert b");
        let mut s = TrustStore::load(&path).unwrap();
        assert_eq!(s.check("Host.LAN.", 3389, &a), TrustStatus::Unknown);
        s.remember("host.lan", 3389, &a.to_lowercase()).unwrap();
        // Reload from disk; host matching ignores case and a trailing dot.
        let s2 = TrustStore::load(&path).unwrap();
        assert_eq!(s2.check("HOST.lan.", 3389, &a), TrustStatus::Trusted);
        assert_eq!(s2.check("host.lan", 3390, &a), TrustStatus::Unknown);
        assert_eq!(
            s2.check("host.lan", 3389, &b),
            TrustStatus::Changed {
                previous: a.clone()
            }
        );
        let mut s3 = s2.clone();
        s3.remember("[fe80::1]", 3389, &b).unwrap();
        assert_eq!(s3.check("fe80::1", 3389, &b), TrustStatus::Trusted);
        assert!(s3.forget("host.lan", 3389).unwrap());
        assert!(!s3.forget("host.lan", 3389).unwrap());
        assert_eq!(
            TrustStore::load(&path).unwrap().check("host.lan", 3389, &a),
            TrustStatus::Unknown
        );
        std::fs::write(&path, "hosts = 5").unwrap();
        assert!(TrustStore::load(&path).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    /// A fresh directory for one test, removed on drop.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!(
                "transom-trust-{name}-{}-{:x}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_damaged_file_is_moved_aside_without_overwriting_an_earlier_one() {
        let d = Dir::new("parse");
        let path = d.0.join("known-hosts.toml");
        std::fs::write(&path, "hosts = 5").unwrap();
        let (s, load) = TrustStore::open(&path);
        let TrustLoad::Reset {
            moved_to: Some(moved_to),
            ..
        } = load
        else {
            panic!("{load:?}")
        };
        assert!(s.saves());
        assert_eq!(std::fs::read_to_string(&moved_to).unwrap(), "hosts = 5");
        assert!(!path.exists());
        // Damaged again in the same second: a second copy, the first one kept.
        std::fs::write(&path, "[[[").unwrap();
        let (_, load) = TrustStore::open(&path);
        let TrustLoad::Reset {
            moved_to: Some(second),
            ..
        } = load
        else {
            panic!("{load:?}")
        };
        assert_ne!(second, moved_to);
        assert_eq!(std::fs::read_to_string(&moved_to).unwrap(), "hosts = 5");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "[[[");
    }

    #[test]
    fn a_damaged_file_is_moved_aside_only_if_still_damaged_under_the_lock() {
        let d = Dir::new("recover");
        let path = d.0.join("known-hosts.toml");
        let a = fingerprint_sha256(b"a");
        // Another Transom (another session, the same folder) is in the middle of a
        // save when this one finds the file damaged: it can't have the lock, so it
        // leaves the file alone and saves nothing.
        std::fs::write(&path, "hosts = 5").unwrap();
        let held = lock(&path).unwrap();
        let (mut s, load) = TrustStore::open(&path);
        assert!(matches!(load, TrustLoad::Unavailable { .. }), "{load:?}");
        assert!(!s.saves());
        assert!(s.remember("pc.lan", 3389, &a).is_err());
        drop(held);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hosts = 5");
        assert_eq!(
            entries(&d.0),
            [".known-hosts.toml.lock", "known-hosts.toml"]
        );
        // It replaced the damaged file with a good one after this one read it: under
        // the lock the good one is read, and kept where it is.
        let good = BTreeMap::from([(host_key("pc.lan", 3389), normalize_fingerprint(&a).unwrap())]);
        write_hosts(&path, &good).unwrap();
        let (s, load) = TrustStore::recover(path.clone());
        assert_eq!(load, TrustLoad::Loaded);
        assert_eq!(s.check("pc.lan", 3389, &a), TrustStatus::Trusted);
        assert_eq!(
            entries(&d.0),
            [".known-hosts.toml.lock", "known-hosts.toml"]
        );
        // It moved the damaged file aside before this one got the lock: the store
        // starts empty and saves, and the user is still told the history was set aside.
        std::fs::remove_file(&path).unwrap();
        let (s, load) = TrustStore::recover(path.clone());
        assert!(
            matches!(load, TrustLoad::Reset { moved_to: None, .. }),
            "{load:?}"
        );
        assert!(s.saves());
        assert_eq!(s.check("pc.lan", 3389, &a), TrustStatus::Unknown);
    }

    #[test]
    fn a_file_that_cant_be_read_is_never_replaced() {
        let d = Dir::new("io");
        // A directory where the file should be: reading it fails, but not with
        // NotFound (like EIO, EACCES or a sharing violation).
        let path = d.0.join("known-hosts.toml");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "kept").unwrap();
        let (mut s, load) = TrustStore::open(&path);
        assert!(matches!(load, TrustLoad::Unavailable { .. }), "{load:?}");
        assert!(!s.saves());
        let a = fingerprint_sha256(b"a");
        assert_eq!(s.check("pc", 3389, &a), TrustStatus::Unknown);
        // Remembering is refused (the certificate is accepted for this run only).
        assert!(s.remember("pc", 3389, &a).is_err());
        assert_eq!(s.check("pc", 3389, &a), TrustStatus::Trusted);
        assert!(s.forget("pc", 3389).unwrap());
        assert!(s.reload().is_ok());
        assert_eq!(
            std::fs::read_to_string(path.join("inside")).unwrap(),
            "kept"
        );
        assert_eq!(entries(&d.0), ["known-hosts.toml"]);
    }

    #[test]
    fn entries_that_cant_be_read_are_kept_and_still_count() {
        let d = Dir::new("raw");
        let path = d.0.join("known-hosts.toml");
        std::fs::write(
            &path,
            "[hosts]\n\"old.lan:3389\" = \"SHA256:not-a-fingerprint\"\n",
        )
        .unwrap();
        let mut s = TrustStore::load(&path).unwrap();
        let a = fingerprint_sha256(b"a");
        // Not trusted, and not the mild first-visit prompt either.
        assert_eq!(
            s.check("old.lan", 3389, &a),
            TrustStatus::Changed {
                previous: "SHA256:not-a-fingerprint".into()
            }
        );
        // Saving another entry keeps it.
        s.remember("new.lan", 3389, &a).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("SHA256:not-a-fingerprint"), "{text}");
        assert_eq!(
            TrustStore::load(&path).unwrap().check("new.lan", 3389, &a),
            TrustStatus::Trusted
        );
    }

    #[test]
    fn two_processes_keep_each_others_certificates() {
        let d = Dir::new("merge");
        let path = d.0.join("known-hosts.toml");
        let (a, b) = (fingerprint_sha256(b"a"), fingerprint_sha256(b"b"));
        let mut one = TrustStore::load(&path).unwrap();
        let mut two = TrustStore::load(&path).unwrap();
        one.remember("a.lan", 3389, &a).unwrap();
        two.remember("b.lan", 3389, &b).unwrap();
        // Two's save merged one's entry instead of dropping it.
        let disk = TrustStore::load(&path).unwrap();
        assert_eq!(disk.check("a.lan", 3389, &a), TrustStatus::Trusted);
        assert_eq!(disk.check("b.lan", 3389, &b), TrustStatus::Trusted);
        // One sees two's entry once it reads the file again.
        assert_eq!(one.check("b.lan", 3389, &b), TrustStatus::Unknown);
        one.reload().unwrap();
        assert_eq!(one.check("b.lan", 3389, &b), TrustStatus::Trusted);
        // Forgetting in one process removes what another saved too.
        assert!(two.forget("a.lan", 3389).unwrap());
        one.reload().unwrap();
        assert_eq!(one.check("a.lan", 3389, &a), TrustStatus::Unknown);
        // A file damaged since isn't written over, and the store keeps what it had.
        std::fs::write(&path, "[[[").unwrap();
        assert!(one.remember("c.lan", 3389, &a).is_err());
        assert!(one.reload().is_err());
        assert_eq!(one.check("b.lan", 3389, &b), TrustStatus::Trusted);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[[[");
    }

    #[test]
    fn a_held_lock_is_waited_for_only_briefly() {
        let d = Dir::new("lock");
        let path = d.0.join("known-hosts.toml");
        let a = fingerprint_sha256(b"a");
        let mut s = TrustStore::load(&path).unwrap();
        s.remember("a.lan", 3389, &a).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        // Another process in the middle of a rewrite that doesn't finish.
        let held = lock(&path).unwrap();
        let started = std::time::Instant::now();
        let e = s.remember("b.lan", 3389, &a).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        assert!(
            started.elapsed() < LOCK_WAIT * 10,
            "{:?}",
            started.elapsed()
        );
        // Trusted for this run, not saved, and the file untouched.
        assert_eq!(s.check("b.lan", 3389, &a), TrustStatus::Trusted);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        drop(held);
        s.remember("b.lan", 3389, &a).unwrap();
        assert_eq!(
            TrustStore::load(&path).unwrap().check("b.lan", 3389, &a),
            TrustStatus::Trusted
        );
    }

    #[test]
    fn a_certificate_that_couldnt_be_saved_stays_trusted_for_the_run() {
        let d = Dir::new("unsaved");
        let path = d.0.join("known-hosts.toml");
        let (a, b, x) = (
            fingerprint_sha256(b"a"),
            fingerprint_sha256(b"b"),
            fingerprint_sha256(b"x"),
        );
        let mut s = TrustStore::load(&path).unwrap();
        s.remember("pc.lan", 3389, &a).unwrap();
        // The user replaces it with b while another process holds the lock.
        let held = lock(&path).unwrap();
        assert!(s.remember("pc.lan", 3389, &b).is_err());
        drop(held);
        // Re-reading the file (before every prompt) and saving another host (which
        // takes in the file's entries) keep b, in place of a.
        s.reload().unwrap();
        s.remember("other.lan", 3389, &x).unwrap();
        s.reload().unwrap();
        assert_eq!(s.check("pc.lan", 3389, &b), TrustStatus::Trusted);
        assert_eq!(
            s.check("pc.lan", 3389, &a),
            TrustStatus::Changed {
                previous: normalize_fingerprint(&b).unwrap()
            }
        );
        // Nothing else is trusted: not for another host, nor another fingerprint.
        assert_eq!(s.check("new.lan", 3389, &b), TrustStatus::Unknown);
        assert!(matches!(
            s.check("pc.lan", 3389, &x),
            TrustStatus::Changed { .. }
        ));
        // Only this run: another process (or the next run) still has a.
        assert_eq!(
            TrustStore::load(&path).unwrap().check("pc.lan", 3389, &a),
            TrustStatus::Trusted
        );
        // Saved once the lock is free, and forgetting removes it from both.
        s.remember("pc.lan", 3389, &b).unwrap();
        assert_eq!(
            TrustStore::load(&path).unwrap().check("pc.lan", 3389, &b),
            TrustStatus::Trusted
        );
        let held = lock(&path).unwrap();
        assert!(s.remember("pc.lan", 3389, &x).is_err());
        drop(held);
        assert!(s.forget("pc.lan", 3389).unwrap());
        assert_eq!(s.check("pc.lan", 3389, &x), TrustStatus::Unknown);
        assert_eq!(s.check("pc.lan", 3389, &b), TrustStatus::Unknown);
    }

    #[test]
    fn stamps_are_utc_dates() {
        let at = |s: u64| utc_stamp(std::time::UNIX_EPOCH + std::time::Duration::from_secs(s));
        assert_eq!(at(0), "19700101-000000");
        assert_eq!(at(951_782_400), "20000229-000000");
        assert_eq!(at(1_765_359_845), "20251210-094405");
        assert_eq!(at(4_102_444_799), "20991231-235959");
    }

    #[test]
    fn known_digest() {
        // sha256("") = e3b0c442…
        let f = fingerprint_sha256(b"");
        assert!(f.starts_with("E3:B0:C4:42:98:FC"));
        assert_eq!(f.len(), 32 * 3 - 1);
    }

    #[test]
    fn normalize_round_trip() {
        let f = fingerprint_sha256(b"abc");
        assert_eq!(
            normalize_fingerprint(&f.to_lowercase().replace(':', " ")),
            Some(f.clone())
        );
        assert_eq!(normalize_fingerprint(&f), Some(f));
        assert_eq!(normalize_fingerprint("AB:CD"), None);
    }
}
