// SPDX-License-Identifier: Apache-2.0
//! The default Kerberos ticket cache that krb5.conf names (`[libdefaults]
//! default_ccache_name`), for a session that signs in with Kerberos without
//! `KRB5CCNAME`: the sandbox grants that cache, which the Kerberos library in the helper
//! then uses. Read as MIT Kerberos (FreeRDP's on Linux) reads it.

use std::path::{Path, PathBuf};

/// How deep `include` and `includedir` may nest (a file that includes itself stops here).
const MAX_DEPTH: u32 = 8;

/// The default cache's name, its `%{…}` tokens expanded, from `KRB5_CONFIG`'s files
/// (separated by colons; the first that sets it wins) or else `/etc/krb5.conf`. `None`
/// if no file sets it, or it uses a token this can't expand: the caller then grants the
/// usual caches.
pub fn default_ccache_name(
    krb5_config: Option<&str>,
    uid: u32,
    tmpdir: Option<&Path>,
) -> Option<String> {
    let files: Vec<PathBuf> = match krb5_config {
        Some(list) => list
            .split(':')
            .filter(|f| !f.is_empty())
            .map(PathBuf::from)
            .collect(),
        None => vec!["/etc/krb5.conf".into()],
    };
    let name = files.iter().find_map(|f| lookup(f, 0))?;
    expand(&name, uid, tmpdir)
}

/// The first `default_ccache_name` in `[libdefaults]` of `file` and what it includes,
/// in the order the library reads them.
fn lookup(file: &Path, depth: u32) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    lookup_in(&text, depth)
}

fn lookup_in(text: &str, depth: u32) -> Option<String> {
    let mut libdefaults = false;
    // Inside a subsection (`EXAMPLE.COM = { … }`): its relations aren't libdefaults'.
    let mut nested = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        // An included file starts with its own section; the including file's goes on
        // after it.
        if let Some(dir) = directive(line, "includedir") {
            let found = included_files(Path::new(dir))
                .into_iter()
                .find_map(|f| lookup(&f, depth + 1));
            if found.is_some() {
                return found;
            }
            continue;
        }
        if let Some(file) = directive(line, "include") {
            if let Some(found) = lookup(Path::new(file), depth + 1) {
                return Some(found);
            }
            continue;
        }
        if let Some(section) = line.strip_prefix('[') {
            libdefaults = section.split(']').next() == Some("libdefaults");
            nested = 0;
            continue;
        }
        if nested > 0 {
            if line.starts_with('}') {
                nested -= 1;
            } else if line.ends_with('{') {
                nested += 1;
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value == "{" {
            nested += 1;
            continue;
        }
        // A trailing `*` marks a value as final; it's still the value.
        if libdefaults && key.trim().trim_end_matches('*').trim() == "default_ccache_name" {
            return Some(unquote(value));
        }
    }
    None
}

/// The argument of `include FILE` or `includedir DIR`.
fn directive<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(name)?;
    rest.starts_with([' ', '\t']).then(|| rest.trim())
}

/// The files of an `includedir` the library reads, in its order (sorted): names of only
/// letters, digits, `-` and `_`, or ending in `.conf`, and not starting with a dot.
fn included_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| {
            !n.starts_with('.')
                && (n.ends_with(".conf")
                    || n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        })
        .collect();
    names.sort();
    names.into_iter().map(|n| dir.join(n)).collect()
}

/// A value without the quotes around it, if it has them (`\"` and `\\` inside).
fn unquote(value: &str) -> String {
    match value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        Some(inner) => inner.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => value.to_owned(),
    }
}

/// `name` with its `%{…}` tokens replaced as the library replaces them, or `None` for a
/// token it doesn't know here (`%{username}`, the install's folders).
fn expand(name: &str, uid: u32, tmpdir: Option<&Path>) -> Option<String> {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(at) = rest.find("%{") {
        out.push_str(&rest[..at]);
        let (token, after) = rest[at + 2..].split_once('}')?;
        match token {
            "uid" | "euid" | "USERID" => out.push_str(&uid.to_string()),
            "TEMP" => match tmpdir {
                Some(dir) => out.push_str(&dir.to_string_lossy()),
                None => out.push_str("/tmp"),
            },
            "null" => {}
            _ => return None,
        }
        rest = after;
    }
    out.push_str(rest);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_libdefaults_value_counts() {
        let conf = "\
# a comment
[realms]
 EXAMPLE.COM = {
  default_ccache_name = FILE:/not/this
 }
[libdefaults]
    default_realm = EXAMPLE.COM
    EXAMPLE.COM = {
        default_ccache_name = FILE:/nor/this
    }
    default_ccache_name = DIR:/run/user/%{uid}/krb5cc
    default_ccache_name = FILE:/later
";
        assert_eq!(
            lookup_in(conf, 0).as_deref(),
            Some("DIR:/run/user/%{uid}/krb5cc")
        );
        assert_eq!(lookup_in("[realms]\ndefault_ccache_name = x\n", 0), None);
        assert_eq!(
            lookup_in("[libdefaults]\n default_ccache_name* = \"FILE:/a b\"\n", 0).as_deref(),
            Some("FILE:/a b")
        );
    }

    #[test]
    fn tokens_are_expanded_as_the_library_does() {
        let tmp = Path::new("/var/tmp");
        assert_eq!(
            expand("KEYRING:persistent:%{uid}", 1000, None).as_deref(),
            Some("KEYRING:persistent:1000")
        );
        assert_eq!(
            expand("FILE:%{TEMP}/krb5cc_%{USERID}%{null}", 7, Some(tmp)).as_deref(),
            Some("FILE:/var/tmp/krb5cc_7")
        );
        assert_eq!(
            expand("FILE:%{TEMP}/k", 7, None).as_deref(),
            Some("FILE:/tmp/k")
        );
        assert_eq!(expand("FILE:/home/%{username}/k", 7, None), None);
        assert_eq!(expand("FILE:/k%{uid", 7, None), None);
    }

    #[test]
    fn includes_are_read_in_place_and_in_order() {
        let d = &std::env::temp_dir().join(format!("transom-krb5-conf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(d);
        std::fs::create_dir(d).unwrap();
        let confd = d.join("krb5.conf.d");
        std::fs::create_dir(&confd).unwrap();
        // Read: 10-a.conf, then 20_b; never .hidden.conf or notes.txt.
        std::fs::write(
            confd.join(".hidden.conf"),
            "[libdefaults]\ndefault_ccache_name = H\n",
        )
        .unwrap();
        std::fs::write(
            confd.join("notes.txt"),
            "[libdefaults]\ndefault_ccache_name = N\n",
        )
        .unwrap();
        std::fs::write(confd.join("10-a.conf"), "[realms]\n").unwrap();
        std::fs::write(
            confd.join("20_b"),
            "[libdefaults]\ndefault_ccache_name = KCM:\n",
        )
        .unwrap();
        let main = d.join("krb5.conf");
        std::fs::write(
            &main,
            format!(
                "includedir {}\n[libdefaults]\ndefault_ccache_name = FILE:/late\n",
                confd.display()
            ),
        )
        .unwrap();
        assert_eq!(lookup(&main, 0).as_deref(), Some("KCM:"));
        // KRB5_CONFIG: a missing file is skipped, and the first that sets it wins.
        let other = d.join("other.conf");
        std::fs::write(&other, "[libdefaults]\ndefault_ccache_name = FILE:/o\n").unwrap();
        let list = format!(
            "{}:{}:{}",
            d.join("missing").display(),
            other.display(),
            main.display()
        );
        assert_eq!(
            default_ccache_name(Some(&list), 1, None).as_deref(),
            Some("FILE:/o")
        );
        // A file that includes itself ends.
        let selfie = d.join("self.conf");
        std::fs::write(&selfie, format!("include {}\n", selfie.display())).unwrap();
        assert_eq!(lookup(&selfie, 0), None);
        std::fs::remove_dir_all(d).unwrap();
    }
}
