// SPDX-License-Identifier: Apache-2.0
//! A process's command line and environment block as `CreateProcessW` takes them:
//! plain UTF-16, built everywhere, so that its tests run on any system.

/// Why an argument or a variable can't be passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Invalid {
    /// A NUL ends the string early.
    Nul,
    /// A quote in the program's path, which can't be quoted (paths can't hold one).
    QuoteInProgram,
    /// A variable's name is empty or holds `=`.
    Name,
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Nul => "an argument or variable holds a NUL",
            Self::QuoteInProgram => "the program's path holds a quote",
            Self::Name => "a variable's name is empty or holds '='",
        })
    }
}

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;
const EQUALS: u16 = b'=' as u16;

/// The command line for `program` and `args`, NUL-terminated, quoted so that the
/// Microsoft C runtime (and Rust's `std::env::args`) reads back exactly `args`.
///
/// The program is always quoted, and is read by other rules than the arguments: up to
/// the next quote, with no escapes. The arguments follow the runtime's rules: a quote
/// is `\"`, and backslashes are doubled only before a quote (an escaped one or the
/// closing one).
pub(crate) fn command_line(program: &[u16], args: &[&[u16]]) -> Result<Vec<u16>, Invalid> {
    if program.contains(&0) {
        return Err(Invalid::Nul);
    }
    if program.contains(&QUOTE) {
        return Err(Invalid::QuoteInProgram);
    }
    let mut line = Vec::with_capacity(program.len() + 3);
    line.push(QUOTE);
    line.extend_from_slice(program);
    line.push(QUOTE);
    for arg in args {
        line.push(SPACE);
        push_arg(&mut line, arg)?;
    }
    line.push(0);
    Ok(line)
}

fn push_arg(line: &mut Vec<u16>, arg: &[u16]) -> Result<(), Invalid> {
    if arg.contains(&0) {
        return Err(Invalid::Nul);
    }
    if !arg.is_empty() && !arg.iter().any(|&c| c == SPACE || c == TAB || c == QUOTE) {
        line.extend_from_slice(arg);
        return Ok(());
    }
    line.push(QUOTE);
    let mut backslashes = 0;
    for &c in arg {
        if c == BACKSLASH {
            backslashes += 1;
            continue;
        }
        if c == QUOTE {
            // Each backslash before it doubled, and the quote escaped.
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
        } else {
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        }
        backslashes = 0;
        line.push(c);
    }
    // Before the closing quote, backslashes are doubled too.
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    line.push(QUOTE);
    Ok(())
}

/// An environment block for `CREATE_UNICODE_ENVIRONMENT`: `name=value` strings, each
/// NUL-terminated, sorted by name without regard to case (as `CreateProcessW` wants
/// them), then a final NUL. A name may appear once: a later one replaces an earlier
/// one that differs only in case, as Windows' names do.
pub(crate) fn environment_block(vars: &[(&[u16], &[u16])]) -> Result<Vec<u16>, Invalid> {
    let upper = |name: &[u16]| -> Vec<u16> {
        name.iter()
            .map(|&c| match u8::try_from(c) {
                Ok(b) => u16::from(b.to_ascii_uppercase()),
                Err(_) => c,
            })
            .collect()
    };
    let mut sorted: Vec<(Vec<u16>, &[u16], &[u16])> = Vec::with_capacity(vars.len());
    for &(name, value) in vars {
        if name.is_empty() || name.contains(&EQUALS) {
            return Err(Invalid::Name);
        }
        if name.contains(&0) || value.contains(&0) {
            return Err(Invalid::Nul);
        }
        let key = upper(name);
        match sorted.iter_mut().find(|(k, _, _)| *k == key) {
            Some(slot) => *slot = (key, name, value),
            None => sorted.push((key, name, value)),
        }
    }
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut block = Vec::new();
    for (_, name, value) in sorted {
        block.extend_from_slice(name);
        block.push(EQUALS);
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        // An empty block is still two NULs.
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn line(program: &str, args: &[&str]) -> String {
        let args: Vec<Vec<u16>> = args.iter().map(|a| w(a)).collect();
        let args: Vec<&[u16]> = args.iter().map(Vec::as_slice).collect();
        let mut l = command_line(&w(program), &args).unwrap();
        assert_eq!(l.pop(), Some(0));
        String::from_utf16(&l).unwrap()
    }

    /// The Microsoft C runtime's reading of the arguments after the program (the rules
    /// since 2008, which Rust's std follows too).
    fn parse_args(s: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut chars = s.chars().peekable();
        loop {
            while chars.next_if(|&c| c == ' ' || c == '\t').is_some() {}
            if chars.peek().is_none() {
                return out;
            }
            let mut arg = String::new();
            let mut quoted = false;
            while let Some(&c) = chars.peek() {
                if !quoted && (c == ' ' || c == '\t') {
                    break;
                }
                chars.next();
                match c {
                    '\\' => {
                        let mut n = 1;
                        while chars.next_if_eq(&'\\').is_some() {
                            n += 1;
                        }
                        if chars.peek() == Some(&'"') {
                            arg.extend(std::iter::repeat_n('\\', n / 2));
                            if n % 2 == 1 {
                                chars.next();
                                arg.push('"');
                            }
                        } else {
                            arg.extend(std::iter::repeat_n('\\', n));
                        }
                    }
                    '"' if quoted && chars.peek() == Some(&'"') => {
                        chars.next();
                        arg.push('"');
                    }
                    '"' => quoted = !quoted,
                    c => arg.push(c),
                }
            }
            out.push(arg);
        }
    }

    #[test]
    fn plain_arguments_stay_as_they_are() {
        assert_eq!(
            line(
                r"C:\Program Files\Transom\bin\transom-engine.exe",
                &["--ipc", "1a4", "2b8"]
            ),
            r#""C:\Program Files\Transom\bin\transom-engine.exe" --ipc 1a4 2b8"#
        );
    }

    #[test]
    fn arguments_read_back_as_they_were() {
        let cases: &[&str] = &[
            "",
            " ",
            "a b",
            "tab\there",
            r#"say "hi""#,
            r"C:\path\",
            r"C:\path with space\",
            r#"back\\"slash"#,
            r#"\""#,
            r"\\server\share",
            r#"trailing\\"#,
            r#"""#,
            "naïve ünïcode",
        ];
        for &case in cases {
            let l = line("p", &[case, "next"]);
            let rest = l.strip_prefix("\"p\" ").unwrap();
            assert_eq!(parse_args(rest), [case, "next"], "{case:?} as {rest}");
        }
    }

    #[test]
    fn what_cant_be_passed_is_refused() {
        assert_eq!(command_line(&w("a\"b"), &[]), Err(Invalid::QuoteInProgram));
        assert_eq!(command_line(&w("a\0b"), &[]), Err(Invalid::Nul));
        assert_eq!(command_line(&w("p"), &[&w("a\0")]), Err(Invalid::Nul));
        assert_eq!(
            environment_block(&[(&w("A=B"), &w("c"))]),
            Err(Invalid::Name)
        );
        assert_eq!(environment_block(&[(&w(""), &w("c"))]), Err(Invalid::Name));
        assert_eq!(
            environment_block(&[(&w("A"), &w("c\0"))]),
            Err(Invalid::Nul)
        );
    }

    #[test]
    fn the_environment_is_sorted_without_regard_to_case() {
        let vars = [
            ("windir", "C:\\Windows"),
            ("Path", "C:\\bin"),
            ("TEMP", "C:\\t"),
            ("path", "D:\\bin"),
        ];
        let vars: Vec<(Vec<u16>, Vec<u16>)> = vars.iter().map(|(k, v)| (w(k), w(v))).collect();
        let vars: Vec<(&[u16], &[u16])> = vars
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let block = environment_block(&vars).unwrap();
        assert_eq!(
            String::from_utf16(&block).unwrap(),
            "path=D:\\bin\0TEMP=C:\\t\0windir=C:\\Windows\0\0"
        );
        assert_eq!(environment_block(&[]).unwrap(), [0, 0]);
    }
}
