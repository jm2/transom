// SPDX-License-Identifier: Apache-2.0
//! The macOS sandbox's profile: the text `sandbox_init` compiles, in SBPL (Seatbelt's
//! profile language, a Scheme dialect that Apple doesn't document). Everything here is
//! plain text, so it builds and is tested on Linux too; `macos` applies it.
//!
//! The profile refuses everything (`deny default`) and then allows, by path, by service
//! name and by kind of network address, what [`Rules`] lists: nothing else is allowed.
//! Paths must be the ones the kernel sees, with every link resolved (`/private/etc`,
//! not `/etc`): Seatbelt compares rules with the path of the file that is opened, not
//! with the name it was opened by. `macos::profile` resolves them before they get here.
//!
//! Only two escapes are used in string literals, `\\` and `\"`, which every Scheme reader
//! takes. A path that would need any other (one with a control character) or isn't
//! UTF-8 isn't written at all: [`Unwritable`]. macOS's file systems keep names in UTF-8,
//! and a control character in a folder's name is more often an attack than a folder
//! anyone shares.

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

/// The mach services every session may look up: the system's DNS resolver and what the
/// C library asks while resolving a name or reading the user's account.
pub(crate) const MACH_SERVICES: &[&str] = &[
    // mDNSResponder, which answers getaddrinfo: its XPC service (macOS 11 and later)…
    "com.apple.dnssd.service",
    // … and its older name.
    "com.apple.mDNSResponder",
    // The DNS configuration (search domains, resolvers per interface).
    "com.apple.SystemConfiguration.DNSConfiguration",
    // The user's account and groups (getpwuid), from Open Directory.
    "com.apple.system.opendirectoryd.libinfo",
    "com.apple.system.DirectoryService.libinfo_v1",
    // notifyd: the C library watches it for changes to the DNS configuration and the
    // time zone.
    "com.apple.system.notification_center",
];

/// The mach services a session that plays sound may look up: Core Audio's.
pub(crate) const AUDIO_SERVICES: &[&str] = &[
    "com.apple.audio.audiohald",
    "com.apple.audio.coreaudiod",
    "com.apple.audio.AudioComponentRegistrar",
];

/// mDNSResponder's socket, which getaddrinfo connects to before macOS 11 and when its
/// XPC service isn't used.
pub(crate) const MDNSRESPONDER: &str = "/private/var/run/mDNSResponder";

/// What a profile allows, every path already resolved ([`macos::profile`] does it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rules {
    /// Read, and map as code (dlopen): the system's libraries and frameworks, the
    /// helper's own and its bundle's.
    pub code: Vec<PathBuf>,
    /// Read: the system's data and configuration, and what the policy reads.
    pub read_only: Vec<PathBuf>,
    /// Read and write: FreeRDP's licence cache, the folders a connection shares.
    pub read_write: Vec<PathBuf>,
    /// The folders of `read_write`, which are written in but not themselves removed,
    /// renamed or replaced: Seatbelt's rule for a folder covers the folder's own name
    /// too, where landlock's covers only what is beneath it. A helper that could replace
    /// FreeRDP's licence cache with a link could have the next helper's sandbox, which
    /// resolves links, grant what the link points to.
    pub folders: Vec<PathBuf>,
    /// Read, write and ioctl, those files alone: serial ports, and `/dev/null`.
    pub devices: Vec<PathBuf>,
    /// Read those files alone: `/dev/random` and the like.
    pub read_files: Vec<PathBuf>,
    /// UNIX sockets it may connect to.
    pub unix_sockets: Vec<PathBuf>,
    /// Plays sound: Core Audio's services and its shared memory.
    pub audio: bool,
}

/// Why a path can't go into a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unwritable {
    NotAbsolute,
    NotUtf8,
    ControlCharacter,
}

impl fmt::Display for Unwritable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unwritable::NotAbsolute => "not a full path",
            Unwritable::NotUtf8 => "not UTF-8, which a sandbox profile can't hold",
            Unwritable::ControlCharacter => {
                "it has a control character, which a sandbox profile can't hold"
            }
        })
    }
}

impl std::error::Error for Unwritable {}

/// `s` as an SBPL string literal: in double quotes, with `\` and `"` escaped.
pub(crate) fn string(s: &str) -> Result<String, Unwritable> {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => return Err(Unwritable::ControlCharacter),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

/// A path filter, `(KIND "PATH")`: `subpath` (the path and everything beneath it) or
/// `literal` (the path alone).
fn path(kind: &str, p: &Path) -> Result<String, Unwritable> {
    if !p.is_absolute() {
        return Err(Unwritable::NotAbsolute);
    }
    let s = p.to_str().ok_or(Unwritable::NotUtf8)?;
    Ok(format!("({kind} {})", string(s)?))
}

/// `(global-name "NAME")`, for the static names above.
fn global_name(name: &str) -> String {
    format!(
        "(global-name {})",
        string(name).expect("a static service name")
    )
}

/// A profile being written.
struct Profile(String);

impl Profile {
    fn new() -> Self {
        Profile("(version 1)\n(deny default)\n".into())
    }

    fn comment(&mut self, text: &str) {
        for line in text.lines() {
            let _ = writeln!(self.0, ";; {line}");
        }
    }

    /// `(allow OPERATIONS FILTER…)`, or nothing without filters: an `allow` without a
    /// filter would allow the operations everywhere ([`allow_everywhere`]).
    ///
    /// [`allow_everywhere`]: Self::allow_everywhere
    fn allow(&mut self, operations: &str, filters: &[String]) {
        if filters.is_empty() {
            return;
        }
        let _ = write!(self.0, "(allow {operations}");
        for f in filters {
            let _ = write!(self.0, "\n  {f}");
        }
        self.0.push_str(")\n");
    }

    /// `(allow OPERATIONS)`: the operations on anything.
    fn allow_everywhere(&mut self, operations: &str) {
        let _ = writeln!(self.0, "(allow {operations})");
    }

    /// `(deny OPERATIONS FILTER)`, for what `deny default` refuses already but Seatbelt
    /// doesn't refuse without a rule of its own ([`OTHER_PROCESSES`]).
    fn deny(&mut self, operations: &str, filter: &str) {
        let _ = writeln!(self.0, "(deny {operations} {filter})");
    }
}

/// What the profile refuses explicitly, last, so that nothing before it allows it:
/// other processes' information, and their arguments and environment. `deny default`
/// should refuse both, yet on CI's first run a sandboxed process read its parent's
/// `kern.procargs2`. Others found Seatbelt refuses it only with both denies explicit,
/// and only for a process in another process group: the app starts the helper in a
/// group of its own (transom-view-ipc).
pub(crate) const OTHER_PROCESSES: [(&str, &str); 2] = [
    ("process-info*", "(target others)"),
    ("sysctl-read", "(sysctl-name-prefix \"kern.procargs\")"),
];

/// The filters for `paths`, or the first that can't be written, and why.
fn paths(kind: &str, paths: &[PathBuf]) -> Result<Vec<String>, (PathBuf, Unwritable)> {
    paths
        .iter()
        .map(|p| path(kind, p).map_err(|why| (p.clone(), why)))
        .collect()
}

/// The profile for `rules`. `Err`: a path that can't be written, and why.
pub(crate) fn write(rules: &Rules) -> Result<String, (PathBuf, Unwritable)> {
    let mut p = Profile::new();

    p.comment("The process itself: its own information and signals, and the system's\nsettings, but not the arguments and environment of other processes.");
    p.allow("process-info*", &["(target self)".into()]);
    p.allow("signal", &["(target self)".into()]);
    p.allow(
        "sysctl-read",
        &["(require-not (sysctl-name-prefix \"kern.procargs\"))".into()],
    );

    p.comment("Any file's metadata (stat, readlink), as landlock allows on Linux: not\nlisting a folder or reading a file.");
    p.allow_everywhere("file-read-metadata");

    p.comment("Libraries and frameworks: the system's and the helper's own.");
    p.allow(
        "file-read* file-map-executable",
        &paths("subpath", &rules.code)?,
    );
    p.comment("Data and configuration it reads.");
    p.allow("file-read*", &paths("subpath", &rules.read_only)?);
    p.allow("file-read*", &paths("literal", &rules.read_files)?);
    p.comment("FreeRDP's licence cache and the folders the connection shares.");
    p.allow(
        "file-read* file-write*",
        &paths("subpath", &rules.read_write)?,
    );
    p.comment("Devices: /dev/null and the serial ports the connection shares.");
    p.allow(
        "file-read* file-write-data file-ioctl",
        &paths("literal", &rules.devices)?,
    );

    p.comment("The network: any host and port, as a client; the DNS resolver; the\nsockets the connection's devices use. Not listening, and no other socket.");
    let mut outbound = vec!["(remote ip)".to_string()];
    outbound.extend(paths("literal", &[PathBuf::from(MDNSRESPONDER)])?);
    outbound.extend(paths("literal", &rules.unix_sockets)?);
    p.allow("network-outbound", &outbound);
    p.allow(
        "mach-lookup",
        &MACH_SERVICES
            .iter()
            .map(|n| global_name(n))
            .collect::<Vec<_>>(),
    );
    p.allow(
        "ipc-posix-shm-read-data",
        &["(ipc-posix-name \"apple.shm.notification_center\")".into()],
    );

    if rules.audio {
        p.comment("Sound: Core Audio's services, and the shared memory it plays through.");
        p.allow(
            "mach-lookup",
            &AUDIO_SERVICES
                .iter()
                .map(|n| global_name(n))
                .collect::<Vec<_>>(),
        );
        p.allow(
            "ipc-posix-shm-read-data ipc-posix-shm-write-data",
            &["(ipc-posix-name-regex #\"^AudioIO\")".into()],
        );
    }

    p.comment("The folders it writes in can't themselves be removed, renamed or replaced.");
    for folder in paths("literal", &rules.folders)? {
        p.deny("file-write*", &folder);
    }
    p.comment("Other processes, refused again explicitly (OTHER_PROCESSES).");
    for (operations, filter) in OTHER_PROCESSES {
        p.deny(operations, filter);
    }
    Ok(p.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_escape_quotes_and_backslashes() {
        assert_eq!(string("/a b/c").unwrap(), r#""/a b/c""#);
        assert_eq!(
            string(r#"/x"y\z"#).unwrap(),
            r#""/x\"y\\z""#,
            "a quote can't end the string early, nor a backslash escape the closing quote"
        );
        assert_eq!(string("/naïve/日本").unwrap(), "\"/naïve/日本\"");
        assert_eq!(
            string("/a)(allow default").unwrap(),
            "\"/a)(allow default\""
        );
        for bad in ["/a\nb", "/a\rb", "/a\tb", "/a\0b", "/a\u{7f}b", "/a\u{85}b"] {
            assert_eq!(string(bad), Err(Unwritable::ControlCharacter), "{bad:?}");
        }
    }

    #[test]
    fn paths_must_be_full_and_utf8() {
        assert_eq!(
            path("subpath", Path::new("/Users/me/Shared")).unwrap(),
            "(subpath \"/Users/me/Shared\")"
        );
        assert_eq!(
            path("literal", Path::new("relative")),
            Err(Unwritable::NotAbsolute)
        );
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let p = Path::new(std::ffi::OsStr::from_bytes(b"/a\xffb"));
            assert_eq!(path("literal", p), Err(Unwritable::NotUtf8));
        }
    }

    /// The profile's text, outside string literals: what a reader takes as code.
    fn code(profile: &str) -> String {
        let mut out = String::new();
        let mut in_string = false;
        let mut escaped = false;
        for c in profile.chars() {
            if in_string {
                match (escaped, c) {
                    (true, _) => escaped = false,
                    (false, '\\') => escaped = true,
                    (false, '"') => in_string = false,
                    _ => {}
                }
            } else if c == '"' {
                in_string = true;
            } else {
                out.push(c);
            }
        }
        assert!(!in_string, "an unterminated string");
        out
    }

    /// The rules of `profile`, comments left out, each on one line.
    fn rules_of(profile: &str) -> Vec<String> {
        let mut rules = Vec::new();
        let mut current = String::new();
        let mut depth = 0i32;
        for line in profile
            .lines()
            .filter(|l| !l.trim_start().starts_with(";;"))
        {
            for c in code(line).chars() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                assert!(depth >= 0, "unbalanced: {profile}");
            }
            current.push_str(line.trim());
            current.push(' ');
            if depth == 0 {
                rules.push(current.trim().to_string());
                current.clear();
            }
        }
        assert_eq!(depth, 0, "unbalanced: {profile}");
        rules
    }

    fn sample() -> Rules {
        Rules {
            code: vec!["/System/Library".into(), "/usr/lib".into()],
            read_only: vec!["/private/etc/hosts".into()],
            read_write: vec![
                "/Users/me/Library/Caches/transom/freerdp/licenses".into(),
                r#"/Users/me/My "Shared" \ Folder"#.into(),
                "/tmp/krb5cc_501".into(),
            ],
            folders: vec![
                "/Users/me/Library/Caches/transom/freerdp/licenses".into(),
                r#"/Users/me/My "Shared" \ Folder"#.into(),
            ],
            devices: vec!["/dev/null".into(), "/dev/cu.usbserial".into()],
            read_files: vec!["/dev/urandom".into()],
            unix_sockets: vec!["/private/var/run/cupsd".into()],
            audio: false,
        }
    }

    #[test]
    fn it_refuses_by_default_and_allows_by_name() {
        let profile = write(&sample()).unwrap();
        let rules = rules_of(&profile);
        assert_eq!(rules[0], "(version 1)");
        assert_eq!(rules[1], "(deny default)");
        // The explicit denies come last: the folders it writes in, then other processes.
        let denies: Vec<String> = [
            r#"(deny file-write* (literal "/Users/me/Library/Caches/transom/freerdp/licenses"))"#
                .to_string(),
            r#"(deny file-write* (literal "/Users/me/My \"Shared\" \\ Folder"))"#.to_string(),
        ]
        .into_iter()
        .chain(
            OTHER_PROCESSES
                .iter()
                .map(|(o, f)| format!("(deny {o} {f})")),
        )
        .collect();
        let (allows, last) = rules[2..].split_at(rules.len() - 2 - denies.len());
        assert_eq!(last, denies.as_slice());
        // No rule but these allows anything without a filter.
        for r in allows {
            assert!(r.starts_with("(allow "), "{r}");
            if r == "(allow file-read-metadata)" {
                continue;
            }
            assert!(
                r.contains(" ("),
                "an allow without a filter allows everywhere: {r}"
            );
        }
        // Nothing allows all of a kind of operation beyond metadata.
        for everything in [
            "(allow default)",
            "(allow file-read*)",
            "(allow file-write*)",
            "(allow mach-lookup)",
            "(allow network-outbound)",
            "(allow network*)",
            "(allow process-exec",
            "(allow process-fork",
            "(allow network-bind",
            "(allow network-inbound",
            "(allow iokit-open",
        ] {
            assert!(!profile.contains(everything), "{everything}:\n{profile}");
        }
        // The awkward folder is one string, its quote and backslash escaped.
        assert!(
            profile.contains(r#"(subpath "/Users/me/My \"Shared\" \\ Folder")"#),
            "{profile}"
        );
        assert!(profile.contains("(literal \"/private/var/run/cupsd\")"));
        assert!(profile.contains(&format!("(literal \"{MDNSRESPONDER}\")")));
        assert!(!profile.contains("coreaudiod"));
    }

    #[test]
    fn writes_only_into_the_writable_folders() {
        let profile = write(&sample()).unwrap();
        let writes: Vec<String> = rules_of(&profile)
            .into_iter()
            .filter(|r| r.starts_with("(allow") && r.contains("file-write"))
            .collect();
        assert_eq!(writes.len(), 2, "{writes:?}");
        // The folders it writes in, themselves: refused.
        let folders: Vec<String> = rules_of(&profile)
            .into_iter()
            .filter(|r| r.starts_with("(deny file-write* (literal "))
            .collect();
        assert_eq!(folders.len(), 2, "{folders:?}");
        assert!(!folders.iter().any(|r| r.contains("krb5cc")), "{folders:?}");
        assert!(writes[0].contains("transom/freerdp") && writes[0].contains("Folder"));
        assert!(!writes[0].contains("/System") && !writes[0].contains("/usr/lib"));
        assert!(writes[1].starts_with("(allow file-read* file-write-data file-ioctl"));
        assert!(writes[1].contains("(literal \"/dev/cu.usbserial\")"));
        assert!(!writes[1].contains("subpath"));
        // Mapping as code only from the library folders.
        let code: Vec<String> = rules_of(&profile)
            .into_iter()
            .filter(|r| r.contains("file-map-executable"))
            .collect();
        assert_eq!(code.len(), 1);
        assert!(!code[0].contains("freerdp") && !code[0].contains("Folder"));
    }

    #[test]
    fn empty_lists_allow_nothing() {
        let profile = write(&Rules::default()).unwrap();
        assert!(!profile.contains("file-map-executable"), "{profile}");
        assert!(!profile.contains("file-write"), "{profile}");
        assert!(!profile.contains("subpath"), "{profile}");
        // The resolver stays reachable, and nothing else by path.
        let outbound: Vec<String> = rules_of(&profile)
            .into_iter()
            .filter(|r| r.contains("network-outbound"))
            .collect();
        assert_eq!(
            outbound,
            [format!(
                "(allow network-outbound (remote ip) (literal \"{MDNSRESPONDER}\"))"
            )]
        );
    }

    #[test]
    fn sound_adds_core_audio() {
        let profile = write(&Rules {
            audio: true,
            ..Rules::default()
        })
        .unwrap();
        for name in AUDIO_SERVICES {
            assert!(profile.contains(&format!("(global-name \"{name}\")")));
        }
        assert!(profile.contains("AudioIO"));
    }

    #[test]
    fn an_unwritable_path_names_itself() {
        let bad = PathBuf::from("/Users/me/evil\n(allow default)");
        let err = write(&Rules {
            read_write: vec!["/ok".into(), bad.clone()],
            ..Rules::default()
        })
        .unwrap_err();
        assert_eq!(err, (bad, Unwritable::ControlCharacter));
    }
}
