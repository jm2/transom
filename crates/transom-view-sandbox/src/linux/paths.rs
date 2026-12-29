// SPDX-License-Identifier: Apache-2.0
//! What FreeRDP and the libraries it loads read while a session runs: the list a
//! sandboxed engine may read without the policy naming it.
//!
//! Found by tracing FreeRDP's client through a connection (strace, on Ubuntu 26.04 with
//! FreeRDP 3.33), then filled in for Fedora's and the Flatpak runtime's layouts. A path
//! a system doesn't have is left out; one the policy needs beyond these (a smart card's
//! PKCS #11 library, CUPS's client.conf) goes in [`Policy::read_only`](super::Policy).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::landlock::{READ_FILE, TRUNCATE, WRITE_FILE};

/// Read-only, files and folders alike.
const SYSTEM: &[&str] = &[
    // Libraries (the dynamic loader's, the plugins and codecs loaded during a session,
    // OpenSSL's providers) and the data under /usr/share: time zones, locales, gconv
    // modules, CA certificates. /app is the Flatpak's own (FreeRDP, pcsc-lite).
    "/usr",
    "/lib",
    "/lib64",
    "/lib32",
    "/libx32",
    "/app",
    "/etc/ld.so.cache",
    "/etc/ld.so.preload",
    // Resolving names (glibc's NSS and resolver) and the user's account (NSS's files).
    "/etc/nsswitch.conf",
    "/etc/host.conf",
    "/etc/hosts",
    "/etc/resolv.conf",
    "/etc/gai.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/passwd",
    "/etc/group",
    // TLS: OpenSSL's configuration and the CA certificates (Debian's, Fedora's and the
    // crypto policies the configuration includes).
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
    "/etc/crypto-policies",
    "/var/lib/crypto-config",
    // Kerberos and GSSAPI, with SSSD's published realm details that krb5.conf includes.
    "/etc/krb5.conf",
    "/etc/krb5.conf.d",
    "/etc/krb5",
    "/etc/gss",
    "/var/lib/sss/pubconf",
    // Time and locale.
    "/etc/localtime",
    "/etc/timezone",
    "/etc/locale.alias",
    // Transom's own folder for FreeRDP's machine-wide settings (crates/transom-view-freerdp,
    // sysconfig.rs); the Flatpak's is under /app/etc.
    "/etc/Transom/FreeRDP",
    // The process itself, and what the libraries read about the machine.
    "/proc/self",
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/filesystems",
    "/proc/sys/crypto",
    "/proc/sys/vm/overcommit_memory",
    "/sys/devices/system/cpu",
];

/// Environment variables that name files or folders the libraries read instead of, or
/// besides, their defaults (colon-separated lists where the library takes one).
const FROM_ENVIRONMENT: &[(&str, bool)] = &[
    ("SSL_CERT_FILE", false),
    ("SSL_CERT_DIR", true),
    ("OPENSSL_CONF", false),
    ("OPENSSL_MODULES", false),
    ("KRB5_CONFIG", true),
    ("TZDIR", false),
    ("LOCPATH", true),
    // VA-API drivers (the Flatpak's GL extensions set it), for hardware video decoding.
    ("LIBVA_DRIVERS_PATH", true),
];

/// The paths that the sandboxed process may read whatever the policy, with the ones
/// the environment names ([`FROM_ENVIRONMENT`]). Some may not exist.
pub fn system_read_only() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = SYSTEM.iter().map(PathBuf::from).collect();
    for (var, list) in FROM_ENVIRONMENT {
        let Some(value) = std::env::var_os(var) else {
            continue;
        };
        if *list {
            paths.extend(std::env::split_paths(&value).filter(|p| p.is_absolute()));
        } else if Path::new(&value).is_absolute() {
            paths.push(value.into());
        }
    }
    paths.extend(resolver_folder());
    paths
}

/// Where `/etc/resolv.conf` really is, when it links to a file in a folder of its own
/// (systemd-resolved's, NetworkManager's, the Flatpak's `/run/host/monitor`). The
/// resolver re-reads the file when it changes, and those programs change it by
/// replacing it: a rule on the file would keep the old one.
fn resolver_folder() -> Option<PathBuf> {
    let link = Path::new("/etc/resolv.conf");
    if !link.is_symlink() {
        return None;
    }
    let target = std::fs::canonicalize(link).ok()?;
    let folder = target.parent()?;
    // Only a folder kept for the resolver's files: not /etc, /run or /.
    let allowed = [
        "/run/systemd/resolve",
        "/run/NetworkManager",
        "/run/resolvconf",
        "/run/host/monitor",
    ];
    allowed
        .iter()
        .any(|a| folder == Path::new(a))
        .then(|| folder.to_path_buf())
}

/// Device nodes every process may use, with their rights: writing only to /dev/null.
pub(super) fn system_devices() -> [(&'static str, u64); 4] {
    [
        ("/dev/null", READ_FILE | WRITE_FILE | TRUNCATE),
        ("/dev/zero", READ_FILE),
        ("/dev/random", READ_FILE),
        ("/dev/urandom", READ_FILE),
    ]
}

/// Whether `path` is one of the system's paths or beneath one (for tests and the
/// self-test's messages).
#[allow(dead_code)]
pub(super) fn is_system(path: &Path) -> bool {
    system_read_only().iter().any(|p| path.starts_with(p))
        || system_devices().iter().any(|(p, _)| path == OsStr::new(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_home_runtime_folder_or_temporary_files() {
        for p in SYSTEM {
            for denied in [
                "/home",
                "/root",
                "/run/user",
                "/tmp",
                "/var/tmp",
                "/dev/shm",
            ] {
                assert!(!Path::new(p).starts_with(denied), "{p}");
            }
            // /proc only for this process and a few machine-wide files, never /proc/<pid>.
            assert_ne!(*p, "/proc");
            assert_ne!(*p, "/etc");
            assert_ne!(*p, "/");
        }
    }

    #[test]
    fn freerdp_and_the_resolver_are_covered() {
        for needed in [
            "/usr/lib/x86_64-linux-gnu/libfreerdp3.so.3",
            "/usr/lib/x86_64-linux-gnu/ossl-modules/legacy.so",
            "/etc/ssl/openssl.cnf",
            "/etc/resolv.conf",
            "/etc/Transom/FreeRDP/certificates.json",
            "/proc/self/status",
            "/dev/urandom",
        ] {
            assert!(is_system(Path::new(needed)), "{needed}");
        }
        assert!(!is_system(Path::new("/proc/1/cmdline")));
        assert!(!is_system(Path::new("/etc/shadow")));
    }
}
