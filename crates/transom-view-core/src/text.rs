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
}
