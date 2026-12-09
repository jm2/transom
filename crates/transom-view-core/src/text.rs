// SPDX-License-Identifier: GPL-3.0-or-later
//! Showing text that came from somewhere untrusted (an `.rdp` file, a link, a server).

/// Bidirectional formatting characters. They reorder what's shown around them, so
/// `exe.txt` followed by U+202E can read as `txt.exe`.
pub const BIDI_CONTROLS: &[char] = &[
    '\u{061C}', // Arabic letter mark
    '\u{200E}', '\u{200F}', // left-to-right and right-to-left marks
    '\u{202A}', '\u{202B}', '\u{202C}', '\u{202D}', '\u{202E}', // embeddings, overrides
    '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}', // isolates
];

/// Characters that show as nothing (or as blank space), so they can hide part of a
/// name or make two different names look the same.
const INVISIBLE: &[char] = &[
    '\u{00AD}', // soft hyphen
    '\u{034F}', // combining grapheme joiner
    '\u{115F}', '\u{1160}', '\u{3164}', '\u{FFA0}', // Hangul fillers
    '\u{180E}', // Mongolian vowel separator
    '\u{200B}', '\u{200C}', '\u{200D}', // zero-width space, non-joiner, joiner
    '\u{2060}', // word joiner
    '\u{2061}', '\u{2062}', '\u{2063}', '\u{2064}', // invisible operators
    '\u{FEFF}', // zero-width no-break space (byte order mark)
];

/// Whether `c` is a control, bidi or invisible character, which [`for_display`] drops.
pub fn is_deceptive(c: char) -> bool {
    c.is_control() || BIDI_CONTROLS.contains(&c) || INVISIBLE.contains(&c)
}

/// `s` without control, bidi and invisible characters: for showing a name from an
/// untrusted source in a confirmation dialog or message, where those characters could
/// make it read as something else. Only for display; the value itself is unchanged.
pub fn for_display(s: &str) -> String {
    s.chars().filter(|&c| !is_deceptive(c)).collect()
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
        ] {
            assert_eq!(for_display(s), s);
        }
    }

    #[test]
    fn bidi_overrides_are_dropped() {
        assert_eq!(for_display("invoice\u{202E}fdp.rdp"), "invoicefdp.rdp");
        assert_eq!(for_display("\u{2067}admin\u{2069}"), "admin");
        assert_eq!(for_display("a\u{061C}b\u{200F}c"), "abc");
    }

    #[test]
    fn invisible_and_control_characters_are_dropped() {
        assert_eq!(for_display("adm\u{200B}in"), "admin");
        assert_eq!(for_display("\u{FEFF}corp\u{00AD}"), "corp");
        assert_eq!(for_display("line\nbreak\ttab\u{7}"), "linebreaktab");
        assert_eq!(for_display("a\u{3164}b"), "ab");
    }
}
