// SPDX-License-Identifier: Apache-2.0
//! Reading the `FILE_FULL_DIR_INFO` entries that `GetFileInformationByHandleEx` writes
//! into a buffer: plain bytes, every offset and length checked against the buffer
//! (built everywhere, so that its tests run on any system).

/// `offsetof(FILE_FULL_DIR_INFO, FileName)`: the fixed part of each entry.
pub(crate) const NAME_OFFSET: usize = 68;
/// `offsetof(FILE_FULL_DIR_INFO, NextEntryOffset)`.
pub(crate) const NEXT_OFFSET: usize = 0;
/// `offsetof(FILE_FULL_DIR_INFO, FileNameLength)`.
pub(crate) const NAME_LENGTH_OFFSET: usize = 60;

/// The names of the entries in `buf` (UTF-16, without `.` and `..`), added to `out`.
/// `None` if an entry doesn't fit in the buffer or the chain doesn't move forward: then
/// nothing from `buf` is added.
pub(crate) fn names(buf: &[u8], out: &mut Vec<Vec<u16>>) -> Option<()> {
    let u32_at = |at: usize| -> Option<usize> {
        let b = buf.get(at..at.checked_add(4)?)?;
        usize::try_from(u32::from_le_bytes([b[0], b[1], b[2], b[3]])).ok()
    };
    let mut found = Vec::new();
    let mut at = 0usize;
    loop {
        let next = u32_at(at.checked_add(NEXT_OFFSET)?)?;
        let len = u32_at(at.checked_add(NAME_LENGTH_OFFSET)?)?;
        let start = at.checked_add(NAME_OFFSET)?;
        let name = buf.get(start..start.checked_add(len)?)?;
        if len % 2 != 0 {
            return None;
        }
        let name: Vec<u16> = name
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        if name != [u16::from(b'.')] && name != [u16::from(b'.'); 2] {
            found.push(name);
        }
        if next == 0 {
            out.append(&mut found);
            return Some(());
        }
        // The next entry starts after this one's name (each is padded to 8 bytes).
        if next < NAME_OFFSET + len {
            return None;
        }
        at = at.checked_add(next)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One entry as the file system writes it, padded to 8 bytes unless it's the last.
    fn entry(name: &str, last: bool) -> Vec<u8> {
        let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let size = (NAME_OFFSET + wide.len()).next_multiple_of(8);
        let next = if last { 0 } else { size };
        let mut e = vec![0u8; NAME_OFFSET];
        e[NEXT_OFFSET..NEXT_OFFSET + 4]
            .copy_from_slice(&u32::try_from(next).unwrap().to_le_bytes());
        e[NAME_LENGTH_OFFSET..NAME_LENGTH_OFFSET + 4]
            .copy_from_slice(&u32::try_from(wide.len()).unwrap().to_le_bytes());
        e.extend_from_slice(&wide);
        if !last {
            e.resize(size, 0);
        }
        e
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn entries_are_read_without_dot_and_dot_dot() {
        let mut buf = entry(".", false);
        buf.extend(entry("..", false));
        buf.extend(entry("a.txt", false));
        buf.extend(entry("Grüße ünd ✓", true));
        let mut out = Vec::new();
        assert_eq!(names(&buf, &mut out), Some(()));
        assert_eq!(out, [utf16("a.txt"), utf16("Grüße ünd ✓")]);
        // A later buffer adds to what's there.
        assert_eq!(names(&entry("b", true), &mut out), Some(()));
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn a_broken_buffer_adds_nothing() {
        let good = {
            let mut b = entry("a", false);
            b.extend(entry("b", true));
            b
        };
        let mut out = Vec::new();
        // Cut short: in the header, in the name, or a chain that runs past the end.
        for cut in [10, NAME_OFFSET + 1, good.len() - 1] {
            assert_eq!(names(&good[..cut], &mut out), None, "cut at {cut}");
        }
        // A name length past the buffer, or odd.
        for len in [u32::MAX, 1_000_000, 3] {
            let mut b = good.clone();
            b[NAME_LENGTH_OFFSET..NAME_LENGTH_OFFSET + 4].copy_from_slice(&len.to_le_bytes());
            assert_eq!(names(&b, &mut out), None, "name length {len}");
        }
        // A next entry that overlaps this one (or points back at it) never loops.
        for next in [1u32, NAME_OFFSET as u32, u32::MAX] {
            let mut b = good.clone();
            b[NEXT_OFFSET..NEXT_OFFSET + 4].copy_from_slice(&next.to_le_bytes());
            assert_eq!(names(&b, &mut out), None, "next {next}");
        }
        assert!(out.is_empty(), "nothing from a broken buffer: {out:?}");
        assert_eq!(names(&[], &mut out), None);
    }
}
