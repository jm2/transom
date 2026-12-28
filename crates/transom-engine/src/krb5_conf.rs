// SPDX-License-Identifier: Apache-2.0
//! The default Kerberos ticket cache that krb5.conf names (`[libdefaults]
//! default_ccache_name`), for a session that signs in with Kerberos without
//! `KRB5CCNAME`: the sandbox grants that cache, which the Kerberos library in the helper
//! then uses. Read as MIT Kerberos (FreeRDP's on Linux) reads it.

use std::path::{Path, PathBuf};

/// How deep `include` and `includedir` may nest (a file that includes itself stops here).
const MAX_DEPTH: u32 = 8;

/// The default cache krb5.conf names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultCcache {
    /// Its name, its `%{…}` tokens expanded.
    pub name: String,
    /// It's set in a `[libdefaults]` that follows a final `[libdefaults]*` in the same
    /// file or its includes. Kerberos before 1.22 uses it; 1.22 and later skip it and
    /// use their built-in default, so the caller grants the usual caches too.
    pub skipped_from_1_22: bool,
}

/// The default cache, from `KRB5_CONFIG`'s entries (separated by colons: files, or
/// folders of them; the first that sets it wins) or else `/etc/krb5.conf`. `None` if
/// none sets it, or it uses a token this can't expand: the caller then grants the usual
/// caches.
pub fn default_ccache_name(
    krb5_config: Option<&str>,
    uid: u32,
    tmpdir: Option<&Path>,
) -> Option<DefaultCcache> {
    let entries: Vec<PathBuf> = match krb5_config {
        Some(list) => list
            .split(':')
            .filter(|f| !f.is_empty())
            .map(PathBuf::from)
            .collect(),
        None => vec!["/etc/krb5.conf".into()],
    };
    for entry in &entries {
        let mut tree = Tree::default();
        if entry.is_dir() {
            for file in included_files(entry) {
                tree.read(&file, 0);
            }
        } else {
            tree.read(entry, 0);
        }
        if let Some(name) = tree.value {
            // Bytes that aren't UTF-8 in the name itself: a path this can't name.
            if name.contains(char::REPLACEMENT_CHARACTER) {
                return None;
            }
            return Some(DefaultCcache {
                name: expand(&name, uid, tmpdir)?,
                skipped_from_1_22: tree.skipped_from_1_22,
            });
        }
        // `[libdefaults]*`: the library reads no later entry's libdefaults.
        if tree.libdefaults_final {
            return None;
        }
    }
    None
}

/// What one of `KRB5_CONFIG`'s entries says, with everything it includes: the library
/// reads them as one tree, in the order they appear.
#[derive(Debug, Default)]
struct Tree {
    /// The first `default_ccache_name` at the top of `[libdefaults]`, as written.
    value: Option<String>,
    /// A `[libdefaults]*` header was seen.
    libdefaults_final: bool,
    /// `value` came from a `[libdefaults]` after a `[libdefaults]*`.
    skipped_from_1_22: bool,
}

impl Tree {
    fn read(&mut self, file: &Path, depth: u32) {
        if depth > MAX_DEPTH || self.value.is_some() {
            return;
        }
        // As bytes: the library reads any, and what this needs is ASCII.
        if let Ok(bytes) = std::fs::read(file) {
            self.parse(&String::from_utf8_lossy(&bytes), depth);
        }
    }

    /// As MIT's profile parser (prof_parse.c) reads a file, for what this needs.
    fn parse(&mut self, text: &str, depth: u32) {
        // An included file starts outside any section; the including file's goes on
        // after it.
        let mut libdefaults = false;
        // That section is a copy after a final one, which Kerberos 1.22 and later skip.
        let mut after_final = false;
        // Inside a subsection (`EXAMPLE.COM = { … }`): its relations aren't libdefaults'.
        let mut nested = 0usize;
        // `NAME =` alone opens a subsection whose `{` is on the next line.
        let mut brace_next = false;
        for raw in text.lines() {
            if self.value.is_some() {
                return;
            }
            // Directives count only at the start of a line.
            if let Some(dir) = directive(raw, "includedir") {
                for file in included_files(Path::new(dir)) {
                    self.read(&file, depth + 1);
                }
                continue;
            }
            if let Some(file) = directive(raw, "include") {
                self.read(Path::new(file), depth + 1);
                continue;
            }
            let line = raw.trim();
            if line.is_empty() || line.starts_with(['#', ';']) {
                continue;
            }
            if std::mem::take(&mut brace_next) && line.starts_with('{') {
                nested += 1;
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                let (name, rest) = header.split_once(']').unwrap_or((header, ""));
                libdefaults = name == "libdefaults";
                if libdefaults {
                    after_final = self.libdefaults_final;
                    if rest.starts_with('*') {
                        self.libdefaults_final = true;
                    }
                }
                nested = 0;
                continue;
            }
            if line.starts_with('}') {
                nested = nested.saturating_sub(1);
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim_start();
            if value.is_empty() || value.starts_with(['#', ';']) {
                brace_next = true;
                continue;
            }
            if let Some(after) = value.strip_prefix('{') {
                let after = after.trim_start();
                if after.is_empty() || after.starts_with(['#', ';']) {
                    nested += 1;
                    continue;
                }
            }
            // A `*` after the name marks the value final; it's still the value.
            let key = key.trim().split('*').next().unwrap_or("");
            if nested == 0 && libdefaults && key == "default_ccache_name" {
                self.value = Some(parse_value(value));
                self.skipped_from_1_22 = after_final;
                return;
            }
        }
    }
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

/// A relation's value: a quoted one ends at its closing quote (with `\n`, `\t`, `\b`,
/// and a backslash before any other character for that character), an unquoted one at
/// the end of the line, as the library reads them.
fn parse_value(value: &str) -> String {
    let Some(quoted) = value.strip_prefix('"') else {
        return value.trim_end().to_owned();
    };
    let mut out = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{8}'),
                Some(c) => out.push(c),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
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

    fn value(conf: &str) -> Option<String> {
        tree(conf).value
    }

    fn tree(conf: &str) -> Tree {
        let mut tree = Tree::default();
        tree.parse(conf, 0);
        tree
    }

    /// A folder for one test's files, emptied first.
    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("transom-krb5-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir(&d).unwrap();
        d
    }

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
    OTHER.ORG =
    {
        default_ccache_name = FILE:/brace/on/the/next/line
    }
    default_ccache_name = DIR:/run/user/%{uid}/krb5cc
    default_ccache_name = FILE:/later
";
        assert_eq!(value(conf).as_deref(), Some("DIR:/run/user/%{uid}/krb5cc"));
        assert_eq!(value("[realms]\ndefault_ccache_name = x\n"), None);
    }

    #[test]
    fn values_are_read_as_the_library_reads_them() {
        let v = |line: &str| value(&format!("[libdefaults]\n{line}\n"));
        assert_eq!(
            v(" default_ccache_name* = \"FILE:/a b\"").as_deref(),
            Some("FILE:/a b")
        );
        // A quoted value ends at its quote; an unquoted one keeps all of the line.
        assert_eq!(
            v("default_ccache_name = \"FILE:/tmp/krb5cc_1000\" # cache").as_deref(),
            Some("FILE:/tmp/krb5cc_1000")
        );
        assert_eq!(
            v(r#"default_ccache_name = "FILE:/a\"b\\c\tz""#).as_deref(),
            Some("FILE:/a\"b\\c\tz")
        );
        assert_eq!(
            v("default_ccache_name = FILE:/x # not a comment  ").as_deref(),
            Some("FILE:/x # not a comment")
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
        let d = scratch("includes");
        let confd = d.join("krb5.conf.d");
        std::fs::create_dir(&confd).unwrap();
        // Read: 10-a.conf, then 20_b; never .hidden.conf or notes.txt.
        let libdefaults = |v: &str| format!("[libdefaults]\ndefault_ccache_name = {v}\n");
        std::fs::write(confd.join(".hidden.conf"), libdefaults("H")).unwrap();
        std::fs::write(confd.join("notes.txt"), libdefaults("N")).unwrap();
        std::fs::write(confd.join("10-a.conf"), "[realms]\n").unwrap();
        std::fs::write(confd.join("20_b"), libdefaults("KCM:")).unwrap();
        let main = d.join("krb5.conf");
        std::fs::write(
            &main,
            format!(
                "includedir {}\n{}",
                confd.display(),
                libdefaults("FILE:/late")
            ),
        )
        .unwrap();
        let name = |list: String| default_ccache_name(Some(&list), 1, None).map(|d| d.name);
        assert_eq!(name(main.display().to_string()).as_deref(), Some("KCM:"));
        // KRB5_CONFIG: a missing file is skipped, and the first that sets it wins.
        let other = d.join("other.conf");
        std::fs::write(&other, libdefaults("FILE:/o")).unwrap();
        let missing = d.join("missing");
        assert_eq!(
            name(format!(
                "{}:{}:{}",
                missing.display(),
                other.display(),
                main.display()
            ))
            .as_deref(),
            Some("FILE:/o")
        );
        // Bytes that aren't UTF-8 (a Latin-1 comment) don't hide the file; in the name
        // itself they make it one this can't grant.
        let latin1 = d.join("latin1.conf");
        let mut text = b"# Ren\xe9's\n".to_vec();
        text.extend(libdefaults("FILE:/l").as_bytes());
        std::fs::write(&latin1, &text).unwrap();
        assert_eq!(
            name(latin1.display().to_string()).as_deref(),
            Some("FILE:/l")
        );
        std::fs::write(
            &latin1,
            b"[libdefaults]\ndefault_ccache_name = FILE:/\xe9\n",
        )
        .unwrap();
        assert_eq!(name(latin1.display().to_string()), None);
        // A folder in KRB5_CONFIG is read as an includedir is.
        assert_eq!(name(confd.display().to_string()).as_deref(), Some("KCM:"));
        // An indented directive isn't one.
        let indented = d.join("indented.conf");
        std::fs::write(&indented, format!(" include {}\n", other.display())).unwrap();
        assert_eq!(name(indented.display().to_string()), None);
        // A file that includes itself ends.
        let selfie = d.join("self.conf");
        std::fs::write(&selfie, format!("include {}\n", selfie.display())).unwrap();
        assert_eq!(name(selfie.display().to_string()), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_final_libdefaults_hides_later_entries() {
        let d = scratch("final");
        let first = d.join("first.conf");
        let second = d.join("second.conf");
        std::fs::write(
            &second,
            "[libdefaults]\ndefault_ccache_name = FILE:/second\n",
        )
        .unwrap();
        let name = || {
            default_ccache_name(
                Some(&format!("{}:{}", first.display(), second.display())),
                1,
                None,
            )
            .map(|d| d.name)
        };
        std::fs::write(&first, "[libdefaults]*\ndefault_realm = EXAMPLE.COM\n").unwrap();
        assert_eq!(name(), None);
        // Without the `*`, the second file's value counts.
        std::fs::write(&first, "[libdefaults]\ndefault_realm = EXAMPLE.COM\n").unwrap();
        assert_eq!(name().as_deref(), Some("FILE:/second"));
        // In the same file, or in a file it includes, Kerberos 1.22 and later skip a copy
        // after a final section, and earlier releases read it: the value is marked.
        let late = tree(
            "[libdefaults]*\ndefault_realm = A\n[libdefaults]\ndefault_ccache_name = FILE:/late\n",
        );
        assert_eq!(late.value.as_deref(), Some("FILE:/late"));
        assert!(late.skipped_from_1_22);
        let own = tree("[libdefaults]*\ndefault_ccache_name = FILE:/own\n[libdefaults]\n");
        assert_eq!(own.value.as_deref(), Some("FILE:/own"));
        assert!(!own.skipped_from_1_22);
        let plain = tree(
            "[libdefaults]\ndefault_realm = A\n[libdefaults]\ndefault_ccache_name = FILE:/x\n",
        );
        assert!(!plain.skipped_from_1_22);
        std::fs::write(
            &second,
            "[libdefaults]\ndefault_ccache_name = FILE:/%{uid}\n",
        )
        .unwrap();
        std::fs::write(
            &first,
            format!("[libdefaults]*\ninclude {}\n", second.display()),
        )
        .unwrap();
        assert_eq!(
            default_ccache_name(Some(&first.display().to_string()), 7, None),
            Some(DefaultCcache {
                name: "FILE:/7".into(),
                skipped_from_1_22: true
            })
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
