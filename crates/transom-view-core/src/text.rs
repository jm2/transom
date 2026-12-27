// SPDX-License-Identifier: Apache-2.0
//! Showing text that came from somewhere untrusted (an `.rdp` file, a link, a server).

/// Bidirectional formatting characters. They reorder what's shown around them, so
/// `exe.txt` followed by U+202E can read as `txt.exe`.
pub const BIDI_CONTROLS: &[char] = &[
    '\u{061C}', // Arabic letter mark
    '\u{200E}', '\u{200F}', // left-to-right and right-to-left marks
    '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', // embeddings, overrides
    '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', // isolates
];

/// Characters that aren't shown as themselves: every format character (Unicode
/// general category Cf, the bidi controls among them), the line and paragraph
/// separators (Zl, Zp), which start a new line in a label, and the rest of Unicode's
/// default-ignorable code points (variation selectors, Hangul fillers, …), which show
/// as nothing or as blank space. They can hide part of a name, make two different
/// names look the same, or add a line of their own. Inclusive ranges, in order, as of
/// Unicode 16; transom-view's tests compare them with GLib's character tables.
pub const HIDDEN: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),   // soft hyphen
    ('\u{034F}', '\u{034F}'),   // combining grapheme joiner
    ('\u{0600}', '\u{0605}'),   // Arabic number signs
    ('\u{061C}', '\u{061C}'),   // Arabic letter mark
    ('\u{06DD}', '\u{06DD}'),   // Arabic end of ayah
    ('\u{070F}', '\u{070F}'),   // Syriac abbreviation mark
    ('\u{0890}', '\u{0891}'),   // Arabic pound and piastre marks
    ('\u{08E2}', '\u{08E2}'),   // Arabic disputed end of ayah
    ('\u{115F}', '\u{1160}'),   // Hangul fillers
    ('\u{17B4}', '\u{17B5}'),   // Khmer inherent vowels
    ('\u{180B}', '\u{180F}'),   // Mongolian variation selectors, vowel separator
    ('\u{200B}', '\u{200F}'),   // zero-width space, (non-)joiner, LRM, RLM
    ('\u{2028}', '\u{202E}'),   // line and paragraph separators, bidi embeddings
    ('\u{2060}', '\u{206F}'),   // word joiner, invisible operators, isolates, …
    ('\u{3164}', '\u{3164}'),   // Hangul filler
    ('\u{FE00}', '\u{FE0F}'),   // variation selectors
    ('\u{FEFF}', '\u{FEFF}'),   // zero-width no-break space (byte order mark)
    ('\u{FFA0}', '\u{FFA0}'),   // halfwidth Hangul filler
    ('\u{FFF0}', '\u{FFFB}'),   // interlinear annotations (and reserved)
    ('\u{110BD}', '\u{110BD}'), // Kaithi number sign
    ('\u{110CD}', '\u{110CD}'), // Kaithi number sign above
    ('\u{13430}', '\u{1343F}'), // Egyptian hieroglyph format controls
    ('\u{1BCA0}', '\u{1BCA3}'), // shorthand format controls
    ('\u{1D173}', '\u{1D17A}'), // musical symbol formatting
    ('\u{E0000}', '\u{E0FFF}'), // tags, variation selectors supplement
];

/// Whether `c` is a control character (Cc), a format character (Cf), a line or
/// paragraph separator (Zl, Zp) or another invisible character: what [`for_display`]
/// drops.
pub fn is_deceptive(c: char) -> bool {
    c.is_control() || HIDDEN.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// `s` without control, format, separator and invisible characters: for showing a
/// name from an untrusted source in a confirmation dialog or message, where those
/// characters could make it read as something else, or add lines of their own. Only
/// for display; the value itself is unchanged.
pub fn for_display(s: &str) -> String {
    s.chars().filter(|&c| !is_deceptive(c)).collect()
}

/// `s`, a message from an untrusted source, for showing as plain text in a box of its
/// own (an RD Gateway's notice, say): like [`for_display`], but its lines stay. Every
/// line break (CR LF, CR, LF, a line or paragraph separator) becomes `\n`, with at
/// most one empty line in a row; a tab becomes a space, and white space at the end of
/// each line and at either end of the message goes. Past `max_chars` characters it is
/// cut, and ends with "…" (counted) to say so.
pub fn message_for_display(s: &str, max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in s
        .replace("\r\n", "\n")
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
    {
        let line: String = line
            .chars()
            .map(|c| if c == '\t' { ' ' } else { c })
            .filter(|&c| !is_deceptive(c))
            .collect();
        let line = line.trim_end();
        if line.is_empty() && lines.last().is_some_and(|l| l.is_empty()) {
            continue;
        }
        lines.push(line.to_string());
    }
    let text = lines.join("\n");
    let text = text.trim();
    if text.chars().nth(max_chars).is_none() {
        return text.to_string();
    }
    let keep: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", keep.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_unchanged() {
        for s in [
            "Office PC",
            "pc.example.com:3390",
            "DOMAIN\\user",
            "Bürocomputer",
            "会議室",
            "مكتب",
            "ห้องประชุม", // Thai combining marks stay
        ] {
            assert_eq!(for_display(s), s);
        }
    }

    #[test]
    fn bidi_overrides_are_dropped() {
        assert_eq!(for_display("invoice\u{202E}fdp.rdp"), "invoicefdp.rdp");
        assert_eq!(for_display("\u{2067}admin\u{2069}"), "admin");
        assert_eq!(for_display("a\u{061C}b\u{200F}c"), "abc");
        assert!(BIDI_CONTROLS.iter().all(|&c| is_deceptive(c)));
    }

    #[test]
    fn invisible_and_control_characters_are_dropped() {
        assert_eq!(for_display("adm\u{200B}in"), "admin");
        assert_eq!(for_display("\u{FEFF}corp\u{00AD}"), "corp");
        assert_eq!(for_display("line\nbreak\ttab\u{7}"), "linebreaktab");
        assert_eq!(for_display("a\u{3164}b"), "ab");
    }

    #[test]
    fn separators_and_other_format_characters_are_dropped() {
        // Finding: a user name with two line separators added a line of its own to the
        // "Connect to …?" dialog.
        assert_eq!(
            for_display("bob\u{2028}\u{2028}RD Gateway: none"),
            "bobRD Gateway: none"
        );
        assert_eq!(for_display("a\u{2029}b"), "ab");
        // Deprecated format characters, interlinear annotations, tags, Mongolian
        // variation selectors, musical formatting, variation selectors, Arabic number
        // signs, Egyptian hieroglyph and shorthand format controls.
        for c in [
            '\u{206A}',
            '\u{206F}',
            '\u{FFF9}',
            '\u{FFFB}',
            '\u{E0001}',
            '\u{E0041}',
            '\u{E007F}',
            '\u{180B}',
            '\u{180F}',
            '\u{1D173}',
            '\u{1D17A}',
            '\u{FE0F}',
            '\u{E0100}',
            '\u{0600}',
            '\u{13430}',
            '\u{1BCA0}',
        ] {
            assert!(is_deceptive(c), "U+{:04X}", c as u32);
            assert_eq!(for_display(&format!("x{c}y")), "xy", "U+{:04X}", c as u32);
        }
        // Their neighbours are ordinary characters.
        for c in [
            '\u{2027}',
            '\u{2030}',
            '\u{205F}',
            '\u{FE10}',
            '\u{1D172}',
            'a',
        ] {
            assert!(!is_deceptive(c), "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn the_table_is_ordered() {
        for w in HIDDEN.windows(2) {
            assert!(w[0].0 <= w[0].1 && w[0].1 < w[1].0, "{w:?}");
        }
    }

    #[test]
    fn a_message_keeps_its_lines() {
        let m = "Terms of use\r\n\r\nThis system is for authorised users.\nActivity is logged.";
        assert_eq!(
            message_for_display(m, 1000),
            "Terms of use\n\nThis system is for authorised users.\nActivity is logged."
        );
        // A lone CR, and the line and paragraph separators, are line breaks too.
        assert_eq!(
            message_for_display("a\rb\u{2028}c\u{2029}d", 100),
            "a\nb\nc\nd"
        );
        // Tabs are spaces; plain text is otherwise unchanged.
        assert_eq!(
            message_for_display("Bürozeit:\t9–17 Uhr", 100),
            "Bürozeit: 9–17 Uhr"
        );
    }

    #[test]
    fn a_message_loses_hidden_characters_and_blank_space() {
        // Bidi overrides, invisible and control characters go, as in names.
        assert_eq!(
            message_for_display("Accept\u{202E}tpecca\u{200B} \u{7}now", 100),
            "Accepttpecca now"
        );
        // At most one empty line in a row, however the blank lines are made up (spaces,
        // tabs, invisible characters), and none at either end.
        assert_eq!(
            message_for_display("\n\n  first \t\n \n\t\n\u{200B}\n\n\nsecond\n\n", 100),
            "first\n\nsecond"
        );
        assert_eq!(message_for_display("\u{FEFF}\r\n \u{200B}", 100), "");
    }

    #[test]
    fn a_long_message_is_cut_and_says_so() {
        assert_eq!(message_for_display("abcdef", 6), "abcdef");
        assert_eq!(message_for_display("abcdefg", 6), "abcde…");
        // Characters, not bytes; and no space before the ellipsis.
        assert_eq!(message_for_display("äö üß", 4), "äö…");
        let long = "x".repeat(100_000);
        assert_eq!(message_for_display(&long, 32_768).chars().count(), 32_768);
    }
}
