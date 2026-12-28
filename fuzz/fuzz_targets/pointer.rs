// SPDX-License-Identifier: Apache-2.0
//! The remote cursor's size and hotspot as GTK gets them (`geometry::cursor_logical`).
//! The server picks both, FreeRDP decodes the image, and the scales come from the
//! toolkit and the viewport (any `f64`, briefly not finite while a surface is made).
//!
//! The cursor is never empty and its hotspot is always inside it, whatever the
//! inputs.
#![no_main]

use libfuzzer_sys::arbitrary::{Result, Unstructured};
use libfuzzer_sys::fuzz_target;
use transom_view_core::geometry::{Size, cursor_logical};

fuzz_target!(|data: &[u8]| {
    let _ = check(&mut Unstructured::new(data));
});

fn check(u: &mut Unstructured) -> Result<()> {
    let size = Size::new(u.arbitrary()?, u.arbitrary()?);
    let hotspot = (u.arbitrary()?, u.arbitrary()?);
    let (ratio, scale) = (
        f64::from_bits(u.arbitrary()?),
        f64::from_bits(u.arbitrary()?),
    );
    let (w, h, hx, hy) = cursor_logical(size, hotspot, ratio, scale);
    assert!(w >= 1 && h >= 1, "{w}×{h} for {size:?} at {ratio}, {scale}");
    assert!(
        (0..w).contains(&hx) && (0..h).contains(&hy),
        "hotspot ({hx}, {hy}) outside {w}×{h}"
    );
    Ok(())
}
