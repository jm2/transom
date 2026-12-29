// SPDX-License-Identifier: Apache-2.0
//! What FreeRDP and the libraries it loads read on macOS while a session runs: the list
//! a sandboxed engine may read without the policy naming it.
//!
//! The paths are those the kernel reports, with links resolved: `/private/etc/hosts`,
//! not `/etc/hosts` (`macos::profile` resolves them again, in case a Mac differs). A
//! path this Mac doesn't have is left out.

use std::path::{Path, PathBuf};

/// Read, and map as code: the system's libraries and frameworks. Most are in the dyld
/// shared cache, mapped before the sandbox; these are for what is loaded later.
const SYSTEM_CODE: &[&str] = &[
    "/System/Library",
    "/usr/lib",
    "/Library/Apple/System/Library",
    // The OS cryptex (macOS 13 and later), where the shared cache and Safari's
    // frameworks are.
    "/System/Cryptexes/OS",
    "/System/Volumes/Preboot/Cryptexes/OS",
];

/// Read only.
const SYSTEM_DATA: &[&str] = &[
    // Time zones, locales, ICU's and the C library's data.
    "/usr/share",
    "/private/var/db/timezone",
    "/private/etc/localtime",
    // Resolving names (the resolver also asks mDNSResponder) and the user's account.
    "/private/etc/hosts",
    "/private/etc/resolv.conf",
    "/private/var/run/resolv.conf",
    "/private/etc/services",
    "/private/etc/protocols",
    "/private/etc/passwd",
    "/private/etc/group",
    // TLS: the system's OpenSSL configuration and CA certificates (the app bundle
    // brings its own, through the variables below).
    "/private/etc/ssl",
    // Kerberos.
    "/private/etc/krb5.conf",
    // CUPS' client configuration, for printers.
    "/private/etc/cups",
];

/// Devices every process reads.
const SYSTEM_FILES: &[&str] = &["/dev/random", "/dev/urandom", "/dev/zero"];

/// Environment variables that name files or folders the libraries read instead of, or
/// besides, their defaults (colon-separated lists where the library takes one).
const FROM_ENVIRONMENT: &[(&str, bool)] = &[
    ("SSL_CERT_FILE", false),
    ("SSL_CERT_DIR", true),
    ("OPENSSL_CONF", false),
    ("KRB5_CONFIG", true),
    ("TZDIR", false),
];

/// The paths of the variables in `vars`, from the environment.
fn from_environment(vars: &[(&str, bool)]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for (var, list) in vars {
        let Some(value) = std::env::var_os(var) else {
            continue;
        };
        if *list {
            paths.extend(std::env::split_paths(&value).filter(|p| p.is_absolute()));
        } else if Path::new(&value).is_absolute() {
            paths.push(value.into());
        }
    }
    paths
}

/// The folders the sandboxed process may read and load libraries from whatever the
/// policy: the system's, OpenSSL's providers (`OPENSSL_MODULES`), and the folders of
/// the libraries already loaded ([`loaded_library_folders`](super::loaded_library_folders)).
/// Some may not exist.
pub fn system_code() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = SYSTEM_CODE.iter().map(PathBuf::from).collect();
    paths.extend(from_environment(&[("OPENSSL_MODULES", false)]));
    paths.extend(super::loaded_library_folders());
    paths
}

/// The paths the sandboxed process may read whatever the policy, with the ones the
/// environment names ([`FROM_ENVIRONMENT`]). Some may not exist.
pub fn system_read_only() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = SYSTEM_DATA.iter().map(PathBuf::from).collect();
    paths.extend(from_environment(FROM_ENVIRONMENT));
    paths
}

/// The devices every process may read, each alone.
pub(super) fn system_files() -> Vec<PathBuf> {
    SYSTEM_FILES.iter().map(PathBuf::from).collect()
}

/// Whether `path` is one of the system's libraries (in the shared cache, or beneath
/// `/System` or `/usr/lib`).
pub(super) fn is_system(path: &Path) -> bool {
    ["/usr/lib", "/System", "/Library/Apple"]
        .iter()
        .any(|p| path.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_home_temporary_files_or_whole_volumes() {
        for p in SYSTEM_CODE.iter().chain(SYSTEM_DATA).chain(SYSTEM_FILES) {
            for denied in [
                "/Users",
                "/private/var/folders",
                "/private/tmp",
                "/tmp",
                "/var",
                "/Volumes",
                "/System/Volumes/Data",
            ] {
                assert!(!Path::new(p).starts_with(denied), "{p}");
            }
            for whole in [
                "/",
                "/System",
                "/private",
                "/private/etc",
                "/Library",
                "/etc",
            ] {
                assert_ne!(*p, whole);
            }
        }
    }

    #[test]
    fn freerdp_and_the_resolver_are_covered() {
        let all: Vec<PathBuf> = SYSTEM_CODE
            .iter()
            .chain(SYSTEM_DATA)
            .map(PathBuf::from)
            .collect();
        for needed in [
            "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
            "/usr/lib/libSystem.B.dylib",
            "/private/etc/hosts",
            "/private/var/run/resolv.conf",
            "/usr/share/zoneinfo/UTC",
            "/private/var/db/timezone/zoneinfo/UTC",
        ] {
            assert!(
                all.iter().any(|p| Path::new(needed).starts_with(p)),
                "{needed}"
            );
        }
        assert!(is_system(Path::new("/usr/lib/libz.1.dylib")));
        assert!(!is_system(Path::new("/opt/homebrew/lib/libfreerdp3.dylib")));
    }
}
