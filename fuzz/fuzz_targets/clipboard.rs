// SPDX-License-Identifier: Apache-2.0
//! The clipboard formats the server sends (`transom-view-core::clipboard`), all on
//! each input: text, HTML, DIBs and BMP files, the image headers sized before
//! anything decodes them, and a format list's ids and names.
//!
//! None may panic. What decodes must hold together (an image has exactly its
//! pixels, within the limit), and must survive being sent back: text and HTML as
//! Transom encodes them, an image as the DIB it writes.
#![no_main]

use libfuzzer_sys::fuzz_target;
use transom_view_core::clipboard::{
    ClipFormat, Image, MAX_IMAGE_PIXELS, bmp_dimensions, bmp_to_image, decode_html, decode_text,
    dib_to_image, encode_html, encode_text, image_dimensions, image_to_dib, local_image_acceptable,
    png_acceptable, png_dimensions,
};

fuzz_target!(|data: &[u8]| {
    text(data);
    html(data);
    if let Some(img) = dib_to_image(data) {
        image(&img);
    }
    if let Some(img) = bmp_to_image(data) {
        image(&img);
        assert_eq!(bmp_dimensions(data), Some((img.width, img.height)));
    }
    sizes(data);
    format(data);
});

/// `CF_UNICODETEXT`: no NUL survives, and what Transom sends back decodes the same
/// (less carriage returns: CRLF becomes LF on the way in).
fn text(data: &[u8]) {
    let s = decode_text(data);
    assert!(!s.contains('\0'));
    let s = s.replace('\r', "");
    assert_eq!(decode_text(&encode_text(&s)), s);
}

/// `CF_HTML`: the offsets are the server's, and the fragment survives a round trip.
fn html(data: &[u8]) {
    let fragment = decode_html(data);
    assert!(!fragment.contains('\0'));
    assert_eq!(decode_html(&encode_html(&fragment)), fragment);
}

/// A decoded image: not empty, within the limit, its pixels exactly `width × height`,
/// and the DIB Transom would send for it decodes to it again.
fn image(img: &Image) {
    assert!(img.width > 0 && img.height > 0);
    let pixels = u64::from(img.width) * u64::from(img.height);
    assert!(pixels <= MAX_IMAGE_PIXELS);
    assert_eq!(img.rgba.len() as u64, pixels * 4);
    let dib = image_to_dib(img);
    assert_eq!(dib.len() as u64, 40 + pixels * 4);
    assert_eq!(dib_to_image(&dib).as_ref(), Some(img));
}

/// The header sniffers: an image accepted for the clipboard is never past the limit.
fn sizes(data: &[u8]) {
    let within =
        |(w, h): (u32, u32)| w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_IMAGE_PIXELS;
    if png_acceptable(data) {
        assert!(png_dimensions(data).is_some_and(within));
    }
    if local_image_acceptable(data) {
        assert!(image_dimensions(data).is_some_and(within));
    }
}

/// A format list entry, its id from the first four bytes and its name from the rest:
/// what Transom recognises, it announces the same way.
fn format(data: &[u8]) {
    let Some((id, name)) = data.split_first_chunk::<4>() else {
        return;
    };
    let name = String::from_utf8_lossy(name);
    for name in [None, Some(name.as_ref())] {
        if let Some(f) = ClipFormat::from_wire(u32::from_le_bytes(*id), name) {
            let (id, name) = f.wire();
            assert_eq!(ClipFormat::from_wire(id, name), Some(f));
        }
    }
}
