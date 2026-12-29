// SPDX-License-Identifier: Apache-2.0
//! The DLLs a Windows program or DLL imports, read from its file: plain bytes, every
//! offset checked against the file (built everywhere, so that its tests run on any
//! system). For the self-tests, which copy a test program and the DLLs it needs where
//! an AppContainer can read them.

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn usize_at(b: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32_at(b, at)?).ok()
}

/// The names of the DLLs `image` (a PE file) imports directly, as written there (the
/// loader compares them without regard to case). `None` if it isn't a PE file whose
/// import table can be read.
pub(crate) fn imports(image: &[u8]) -> Option<Vec<String>> {
    if image.get(..2)? != b"MZ" {
        return None;
    }
    let pe = usize_at(image, 0x3C)?;
    if image.get(pe..pe.checked_add(4)?)? != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let sections = usize::from(u16_at(image, coff + 2)?);
    let optional = coff + 20;
    let optional_size = usize::from(u16_at(image, coff + 16)?);
    // The data directories, after the optional header's fixed part (PE32 or PE32+).
    let directories = match u16_at(image, optional)? {
        0x10B => optional + 96,
        0x20B => optional + 112,
        _ => return None,
    };
    let count = usize_at(image, directories - 4)?;
    if count < 2 {
        return Some(Vec::new());
    }
    // Entry 1: the import table.
    let import_rva = usize_at(image, directories + 8)?;
    if import_rva == 0 {
        return Some(Vec::new());
    }
    let table = optional.checked_add(optional_size)?;
    let offset = |rva: usize| -> Option<usize> {
        (0..sections).find_map(|i| {
            let s = table.checked_add(i.checked_mul(40)?)?;
            let size = usize_at(image, s + 8)?.max(usize_at(image, s + 16)?);
            let va = usize_at(image, s + 12)?;
            let raw = usize_at(image, s + 20)?;
            (va <= rva && rva < va.checked_add(size)?).then(|| rva - va + raw)
        })
    };
    let mut names = Vec::new();
    let mut at = offset(import_rva)?;
    loop {
        // IMAGE_IMPORT_DESCRIPTOR: 20 bytes, the name's RVA at 12; all zero at the end.
        let descriptor = image.get(at..at.checked_add(20)?)?;
        if descriptor.iter().all(|&b| b == 0) {
            return Some(names);
        }
        let name_at = offset(usize_at(image, at + 12)?)?;
        let rest = image.get(name_at..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        names.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        if names.len() > 4096 {
            return None;
        }
        at += 20;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PE32+ file with one section holding an import table for `dlls`.
    fn image(dlls: &[&str]) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        b[..2].copy_from_slice(b"MZ");
        let pe = 0x80usize;
        b[0x3C..0x40].copy_from_slice(&(pe as u32).to_le_bytes());
        b[pe..pe + 4].copy_from_slice(b"PE\0\0");
        let coff = pe + 4;
        b[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // one section
        let optional = coff + 20;
        let optional_size = 112 + 16 * 8;
        b[coff + 16..coff + 18].copy_from_slice(&(optional_size as u16).to_le_bytes());
        b[optional..optional + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        let directories = optional + 112;
        b[directories - 4..directories].copy_from_slice(&16u32.to_le_bytes());
        // The section: RVA 0x1000, at 0x200 in the file, 0x200 long.
        let section = optional + optional_size;
        b[section..section + 6].copy_from_slice(b".idata");
        for (field, value) in [(8, 0x200u32), (12, 0x1000), (16, 0x200), (20, 0x200)] {
            b[section + field..section + field + 4].copy_from_slice(&value.to_le_bytes());
        }
        b[directories + 8..directories + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        // The descriptors, then the names after them.
        let mut name_rva = 0x1000 + 20 * (dlls.len() as u32 + 1);
        for (i, dll) in dlls.iter().enumerate() {
            let d = 0x200 + 20 * i;
            b[d + 12..d + 16].copy_from_slice(&name_rva.to_le_bytes());
            let at = (name_rva - 0x1000 + 0x200) as usize;
            b[at..at + dll.len()].copy_from_slice(dll.as_bytes());
            name_rva += dll.len() as u32 + 1;
        }
        b
    }

    #[test]
    fn the_imports_are_read() {
        assert_eq!(
            imports(&image(&["KERNEL32.dll", "libunwind.dll"])).unwrap(),
            ["KERNEL32.dll", "libunwind.dll"]
        );
        assert_eq!(imports(&image(&[])).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn what_isnt_a_pe_file_has_no_imports() {
        assert_eq!(imports(b"MZ"), None);
        assert_eq!(imports(b"\x7fELF"), None);
        let mut cut = image(&["a.dll"]);
        cut.truncate(0x210);
        assert_eq!(imports(&cut), None);
        let mut wild = image(&["a.dll"]);
        wild[0x3C..0x40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(imports(&wild), None);
    }
}
