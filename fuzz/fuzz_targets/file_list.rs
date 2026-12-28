// SPDX-License-Identifier: Apache-2.0
//! A copied file list from the server (`FileGroupDescriptorW`), and the path
//! sanitising that every name in it goes through before Transom creates the file.
//!
//! What decodes must already be safe: each name relative, `/`-separated, with no
//! empty, `.` or `..` part and none Windows would read as another name or a device,
//! and stable when sanitised again. Each entry keeps the server's own index, in
//! order. The list Transom would send for the same files decodes to them again.
#![no_main]

use libfuzzer_sys::fuzz_target;
use transom_view_core::clipboard::{
    MAX_FILES, decode_file_group, decode_file_group_indexed, encode_file_group,
    sanitize_relative_path,
};
use transom_view_core::text::BIDI_CONTROLS;

/// UTF-16 units of a name that a `FILEDESCRIPTORW` holds, as Transom writes one.
const NAME_UNITS: usize = 259;

fuzz_target!(|data: &[u8]| {
    if let Some(entries) = decode_file_group_indexed(data) {
        let count = u32::from_le_bytes(data[..4].try_into().expect("decoded"));
        assert!(entries.len() <= MAX_FILES);
        assert!(
            entries.windows(2).all(|w| w[0].0 < w[1].0),
            "indices out of order"
        );
        assert!(entries.iter().all(|(i, _)| *i < count));
        for (_, f) in &entries {
            safe(&f.path);
        }
        let files: Vec<_> = entries.into_iter().map(|(_, f)| f).collect();
        assert_eq!(decode_file_group(data).as_ref(), Some(&files));
        // Names Transom can write whole (it cuts longer ones) come back the same.
        let whole: Vec<_> = files
            .into_iter()
            .filter(|f| f.path.encode_utf16().count() <= NAME_UNITS)
            .collect();
        assert_eq!(decode_file_group(&encode_file_group(&whole)), Some(whole));
    }
    if let Some(path) = sanitize_relative_path(&String::from_utf8_lossy(data)) {
        safe(&path);
    }
});

fn safe(path: &str) {
    assert!(!path.is_empty());
    assert!(!path.contains('\\') && !path.contains(':'), "{path:?}");
    for part in path.split('/') {
        assert!(!part.is_empty() && part != "." && part != "..", "{path:?}");
        assert!(!part.ends_with(['.', ' ']), "{path:?}");
        assert!(
            !part
                .chars()
                .any(|c| c.is_control() || BIDI_CONTROLS.contains(&c)),
            "{path:?}"
        );
    }
    assert_eq!(
        sanitize_relative_path(path).as_deref(),
        Some(path),
        "not stable"
    );
}
