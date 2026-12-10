// SPDX-License-Identifier: Apache-2.0
//! Clipboard formats and their RDP (Windows clipboard) encodings (MS-RDPECLIP).
//!
//! The toolkit side speaks MIME types; the wire speaks Windows clipboard formats.
//! These conversions are pure so they're tested on every platform.

use std::collections::HashMap;
use std::sync::Mutex;

/// Clipboard content kinds Transom exchanges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipFormat {
    /// `CF_UNICODETEXT`: UTF-16LE, NUL-terminated.
    Text,
    /// Registered "HTML Format" (`CF_HTML`): UTF-8 with a header of byte offsets.
    Html,
    /// Registered "PNG" format: a PNG file.
    Png,
    /// `CF_DIB`: BITMAPINFOHEADER + pixels (what most Windows apps put/expect).
    Dib,
    /// Registered "FileGroupDescriptorW": a list of files; contents are fetched
    /// separately with FileContents requests.
    Files,
}

/// Standard format ids.
pub const CF_TEXT: u32 = 1;
pub const CF_DIB: u32 = 8;
pub const CF_UNICODETEXT: u32 = 13;
pub const CF_DIBV5: u32 = 17;
/// Registered format names.
pub const HTML_FORMAT_NAME: &str = "HTML Format";
pub const PNG_FORMAT_NAME: &str = "PNG";
pub const FILES_FORMAT_NAME: &str = "FileGroupDescriptorW";
/// Ids we use for registered formats in *our* format lists (any id ≥ 0xC000 works;
/// the name is what identifies it).
pub const LOCAL_HTML_ID: u32 = 0xD010;
pub const LOCAL_PNG_ID: u32 = 0xD011;
pub const LOCAL_FILES_ID: u32 = 0xD012;
/// Upper bound for any clipboard payload read locally or accepted from the remote
/// (bytes), before and after conversion. Remote data over it is dropped before it is
/// copied; a local read stops once it is reached.
pub const MAX_CLIP_BYTES: usize = 64 * 1024 * 1024;

/// Most of the remote's reads of local files in progress at once. Each one holds up to
/// a chunk of a file in memory until its answer is sent, and the remote picks the
/// stream ids (one read per id), so without a limit a few kilobytes of requests could
/// tie up gigabytes. Requests past it are answered with a failure; a real server reads
/// a file one request at a time.
pub const MAX_FILE_READS: usize = 4;

/// The remote's reads of local files, from its request until the answer is handed to
/// the RDP stack, up to [`MAX_FILE_READS`].
///
/// Each read gets a number that its answer brings back. After a [`reset`](Self::reset)
/// (the channel went away, as on a redirection) the numbers of earlier reads match
/// nothing, so a late answer neither frees a newer read's place nor reaches the new
/// channel.
#[derive(Debug, Default)]
pub struct FileReads(Mutex<OpenReads>);

#[derive(Debug, Default)]
struct OpenReads {
    next: u64,
    /// Read number → the remote's stream id.
    open: HashMap<u64, u32>,
}

impl FileReads {
    fn lock(&self) -> std::sync::MutexGuard<'_, OpenReads> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start a read for the remote's stream `stream_id`: its number, or `None` when
    /// [`MAX_FILE_READS`] are in progress and the request is to be answered with a
    /// failure.
    pub fn start(&self, stream_id: u32) -> Option<u64> {
        let mut r = self.lock();
        if r.open.len() >= MAX_FILE_READS {
            return None;
        }
        r.next += 1;
        let read = r.next;
        r.open.insert(read, stream_id);
        Some(read)
    }

    /// The answer to read `read` is here: the stream id it answers, or `None` if that
    /// read isn't in progress (answered already, or started before a reset), when the
    /// answer is dropped.
    pub fn finish(&self, read: u64) -> Option<u32> {
        self.lock().open.remove(&read)
    }

    /// The channel went away: no read is in progress any more.
    pub fn reset(&self) {
        self.lock().open.clear();
    }

    /// Reads in progress.
    pub fn in_progress(&self) -> usize {
        self.lock().open.len()
    }
}

/// Most bytes of remote files one paste may stage on this computer (the sizes the
/// remote declares, which also bound what is written), however much space is free.
pub const MAX_DOWNLOAD_BYTES: u64 = 64 << 30;
/// Space a paste of remote files leaves free on the disk they are staged on.
pub const DOWNLOAD_FREE_RESERVE: u64 = 1 << 30;

/// How many more bytes of remote files a paste may stage: at most
/// [`MAX_DOWNLOAD_BYTES`], and no more than leaves [`DOWNLOAD_FREE_RESERVE`] free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadBudget {
    left: u64,
}

impl DownloadBudget {
    /// For a paste staged where `free` bytes are free (`None`: unknown).
    pub fn new(free: Option<u64>) -> Self {
        let room = free.map_or(u64::MAX, |f| f.saturating_sub(DOWNLOAD_FREE_RESERVE));
        Self {
            left: room.min(MAX_DOWNLOAD_BYTES),
        }
    }

    /// Whether files of these sizes fit, all together.
    pub fn fits(&self, sizes: impl IntoIterator<Item = u64>) -> bool {
        sizes
            .into_iter()
            .try_fold(0u64, u64::checked_add)
            .is_some_and(|total| total <= self.left)
    }

    /// Take `size` bytes for one file: `false` (and nothing taken) if they don't fit in
    /// what is left.
    pub fn take(&mut self, size: u64) -> bool {
        match self.left.checked_sub(size) {
            Some(left) => {
                self.left = left;
                true
            }
            None => false,
        }
    }
}

impl ClipFormat {
    /// `(id, name)` to announce in a client format list.
    pub fn wire(self) -> (u32, Option<&'static str>) {
        match self {
            Self::Text => (CF_UNICODETEXT, None),
            Self::Html => (LOCAL_HTML_ID, Some(HTML_FORMAT_NAME)),
            Self::Png => (LOCAL_PNG_ID, Some(PNG_FORMAT_NAME)),
            Self::Dib => (CF_DIB, None),
            Self::Files => (LOCAL_FILES_ID, Some(FILES_FORMAT_NAME)),
        }
    }

    /// Recognise a server-announced format.
    pub fn from_wire(id: u32, name: Option<&str>) -> Option<Self> {
        match (id, name.unwrap_or("")) {
            (CF_UNICODETEXT, _) => Some(Self::Text),
            (CF_DIB, _) | (CF_DIBV5, _) => Some(Self::Dib),
            (_, HTML_FORMAT_NAME) => Some(Self::Html),
            (_, PNG_FORMAT_NAME) | (_, "image/png") => Some(Self::Png),
            (_, FILES_FORMAT_NAME) => Some(Self::Files),
            _ => None,
        }
    }
}

/// UTF-8 → `CF_UNICODETEXT` (CRLF line endings, as Windows expects).
pub fn encode_text(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2 + 2);
    let mut prev_cr = false;
    for c in s.chars() {
        if c == '\n' && !prev_cr {
            out.extend_from_slice(&(b'\r' as u16).to_le_bytes());
        }
        prev_cr = c == '\r';
        let mut buf = [0u16; 2];
        for u in c.encode_utf16(&mut buf) {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// `CF_UNICODETEXT` → UTF-8 (up to the first NUL; CRLF → LF; lossy on bad UTF-16).
pub fn decode_text(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units).replace("\r\n", "\n")
}

/// HTML fragment → `CF_HTML` (UTF-8 with the Version/StartHTML/… header).
pub fn encode_html(fragment: &str) -> Vec<u8> {
    const START: &str = "<html><body>\r\n<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->\r\n</body></html>";
    // Fixed-width offsets so the header length doesn't depend on the values.
    let header_len = format!(
        "Version:0.9\r\nStartHTML:{0:010}\r\nEndHTML:{0:010}\r\nStartFragment:{0:010}\r\nEndFragment:{0:010}\r\n",
        0
    )
    .len();
    let start_html = header_len;
    let start_frag = start_html + START.len();
    let end_frag = start_frag + fragment.len();
    let end_html = end_frag + END.len();
    format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_frag:010}\r\nEndFragment:{end_frag:010}\r\n{START}{fragment}{END}"
    )
    .into_bytes()
}

/// `CF_HTML` → the HTML fragment (falls back to the whole HTML part, then to the
/// raw text if there's no valid header).
pub fn decode_html(data: &[u8]) -> String {
    let data = data.split(|&b| b == 0).next().unwrap_or(data);
    let text = String::from_utf8_lossy(data);
    let field = |name: &str| -> Option<usize> {
        let i = text.find(name)? + name.len();
        let rest = &text[i..];
        let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
        rest[..end].trim().parse().ok()
    };
    let slice = |a: Option<usize>, b: Option<usize>| -> Option<String> {
        let (a, b) = (a?, b?);
        (a <= b && b <= data.len()).then(|| String::from_utf8_lossy(&data[a..b]).into_owned())
    };
    slice(field("StartFragment:"), field("EndFragment:"))
        .or_else(|| slice(field("StartHTML:"), field("EndHTML:")))
        .unwrap_or_else(|| text.into_owned())
}

/// A decoded image: straight-alpha RGBA, top-down rows, stride = width × 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Largest image we'll decode from the remote (guards allocations).
pub const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;

fn u32le(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(at..at + 4)?.try_into().ok()?))
}
fn i32le(d: &[u8], at: usize) -> Option<i32> {
    u32le(d, at).map(|v| v as i32)
}
fn u16le(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

/// How to read a DIB's pixels, worked out (and checked against its length) before
/// any is decoded.
struct DibLayout {
    width: u32,
    height: u32,
    bottom_up: bool,
    compression: u32,
    masks: [u32; 4],
    bytes_pp: usize,
    stride: usize,
    pixels: std::ops::Range<usize>,
}

/// The layout of the DIB `d` (header first), if Transom decodes it: a header of at
/// least 40 bytes, 24 or 32 bpp, uncompressed or 32 bpp BI_BITFIELDS with contiguous
/// masks (what Windows actually produces), at most [`MAX_IMAGE_PIXELS`], and all its
/// pixel rows in `d`. `pixels_at`: where the pixels start, as a BMP file's header
/// says (after an ICC profile or padding, say), which must be past the header, masks
/// and palette; `None` for a packed `CF_DIB`, where they follow those directly.
fn dib_layout(d: &[u8], pixels_at: Option<usize>) -> Option<DibLayout> {
    let header_size = u32le(d, 0)? as usize;
    let width = i32le(d, 4)?;
    let height = i32le(d, 8)?;
    let bpp = u16le(d, 14)?;
    let compression = u32le(d, 16)?;
    let colors_used = u32le(d, 32)? as usize;
    if header_size < 40 || width <= 0 || height == 0 {
        return None;
    }
    let (w, h) = (width as u32, height.unsigned_abs());
    if (w as u64) * (h as u64) > MAX_IMAGE_PIXELS {
        return None;
    }
    // Masks: in the V4/V5 header, or right after a 40-byte header for BI_BITFIELDS.
    let mut after_headers = header_size;
    let masks = match compression {
        0 => [0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0],
        3 if header_size >= 56 => [u32le(d, 40)?, u32le(d, 44)?, u32le(d, 48)?, u32le(d, 52)?],
        3 if header_size >= 52 => [u32le(d, 40)?, u32le(d, 44)?, u32le(d, 48)?, 0],
        3 => {
            after_headers += 12;
            [u32le(d, 40)?, u32le(d, 44)?, u32le(d, 48)?, 0]
        }
        _ => return None,
    };
    if bpp <= 8 {
        return None; // palettes: not produced by modern apps
    }
    // A mask with a gap (0x8000_0001) would overflow the channel scaling below.
    let contiguous = |m: u32| m == 0 || (m >> m.trailing_zeros()).wrapping_add(1).is_power_of_two();
    if !masks.into_iter().all(contiguous) {
        return None;
    }
    let after_headers = after_headers.checked_add(colors_used.checked_mul(4)?)?;
    let start = match pixels_at {
        None => after_headers,
        Some(at) if at >= after_headers => at,
        Some(_) => return None,
    };
    let bytes_pp = match bpp {
        24 => 3,
        32 => 4,
        _ => return None,
    };
    let stride = (w as usize)
        .checked_mul(bytes_pp)?
        .div_ceil(4)
        .checked_mul(4)?;
    let end = start.checked_add(stride.checked_mul(h as usize)?)?;
    if end > d.len() {
        return None;
    }
    Some(DibLayout {
        width: w,
        height: h,
        bottom_up: height > 0,
        compression,
        masks,
        bytes_pp,
        stride,
        pixels: start..end,
    })
}

/// The pixels of the DIB `d`, as `layout` (from [`dib_layout`] for `d`) says.
fn decode_dib(d: &[u8], layout: &DibLayout) -> Image {
    let DibLayout {
        width: w,
        height: h,
        bottom_up,
        compression,
        masks: [rmask, gmask, bmask, amask],
        bytes_pp,
        stride,
        ..
    } = *layout;
    let pixels = &d[layout.pixels.clone()];
    let chan = |px: u32, mask: u32| -> u8 {
        if mask == 0 {
            return 255;
        }
        let shift = mask.trailing_zeros();
        let bits = (mask >> shift).count_ones();
        let v = (px & mask) >> shift;
        // Masks are contiguous (checked by dib_layout); `v` then fits in `bits` bits.
        if bits >= 8 {
            (v >> (bits - 8)) as u8
        } else {
            (v * 255 / ((1 << bits) - 1)) as u8
        }
    };
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    let mut any_alpha = false;
    for row in 0..h as usize {
        let src_row = if bottom_up { h as usize - 1 - row } else { row };
        let line = &pixels[src_row * stride..][..w as usize * bytes_pp];
        for px in line.chunks_exact(bytes_pp) {
            if bytes_pp == 3 {
                rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
            } else {
                let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                let a = if amask == 0 && compression == 0 {
                    px[3]
                } else {
                    chan(v, amask)
                };
                any_alpha |= a != 0;
                rgba.extend_from_slice(&[chan(v, rmask), chan(v, gmask), chan(v, bmask), a]);
            }
        }
    }
    // A 32-bit BI_RGB DIB whose "alpha" byte is all zero means opaque.
    if bytes_pp == 4 && !any_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }
    Image {
        width: w,
        height: h,
        rgba,
    }
}

/// `CF_DIB` / `CF_DIBV5` → RGBA. Supports uncompressed 24/32 bpp and 32 bpp
/// BI_BITFIELDS with the standard masks (what Windows actually produces).
pub fn dib_to_image(d: &[u8]) -> Option<Image> {
    let layout = dib_layout(d, None)?;
    Some(decode_dib(d, &layout))
}

/// A BMP file's DIB (all after the 14-byte file header) and where in it the pixels
/// start, by the header's `bfOffBits`.
fn bmp_dib(data: &[u8]) -> Option<(&[u8], usize)> {
    if !data.starts_with(b"BM") {
        return None;
    }
    let pixels_at = usize::try_from(u32le(data, 10)?).ok()?.checked_sub(14)?;
    Some((data.get(14..)?, pixels_at))
}

/// A BMP file → RGBA, if it's one Transom decodes (as [`dib_to_image`] does, with the
/// pixels where the file header says): what GDK on Windows offers for a `CF_DIB`
/// (Windows screenshots, Paint).
pub fn bmp_to_image(data: &[u8]) -> Option<Image> {
    let (dib, pixels_at) = bmp_dib(data)?;
    let layout = dib_layout(dib, Some(pixels_at))?;
    Some(decode_dib(dib, &layout))
}

/// RGBA → `CF_DIB`: 32 bpp BI_RGB, bottom-up (the most compatible form).
pub fn image_to_dib(img: &Image) -> Vec<u8> {
    let (w, h) = (img.width as usize, img.height as usize);
    let mut d = Vec::with_capacity(40 + w * h * 4);
    d.extend_from_slice(&40u32.to_le_bytes());
    d.extend_from_slice(&(img.width as i32).to_le_bytes());
    d.extend_from_slice(&(img.height as i32).to_le_bytes()); // positive = bottom-up
    d.extend_from_slice(&1u16.to_le_bytes()); // planes
    d.extend_from_slice(&32u16.to_le_bytes()); // bpp
    d.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    d.extend_from_slice(&((w * h * 4) as u32).to_le_bytes());
    d.extend_from_slice(&2835i32.to_le_bytes()); // 72 dpi
    d.extend_from_slice(&2835i32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    for row in (0..h).rev() {
        for px in img.rgba[row * w * 4..][..w * 4].as_chunks::<4>().0 {
            d.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    d
}

/// What a FileContents request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileRange {
    /// The file's size (reply: 8 bytes, little-endian u64).
    Size,
    /// `len` bytes at `offset`.
    Bytes { offset: u64, len: u32 },
}

/// One entry of a `FileGroupDescriptorW`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDescriptor {
    /// Relative path with `/` separators (converted to/from `\` on the wire).
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

const FD_ATTRIBUTES: u32 = 0x0000_0004;
const FD_FILESIZE: u32 = 0x0000_0040;
const FD_SHOWPROGRESSUI: u32 = 0x0000_4000;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILEDESCRIPTORW_LEN: usize = 592;
/// Upper bound on entries we accept from a remote descriptor.
pub const MAX_FILES: usize = 100_000;

/// Make a remote-supplied relative path safe to create under a staging directory:
/// `/` separators, no empty, `.` or `..` components, no drive letters, no NUL or
/// control characters, no Windows device names, no name ending in a dot or a space.
/// Returns `None` if nothing usable remains.
pub fn sanitize_relative_path(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    if parts.is_empty() || parts.iter().any(|p| !safe_component(p)) {
        return None;
    }
    Some(parts.join("/"))
}

/// One path component from the remote: no drive or stream colon, no control, bidi
/// override or line separator characters (which can disguise `exe.txt` as `txt.exe`,
/// or break the name over lines), not a Windows device name (`CON`, `COM1.txt`,
/// `CONIN$`, …), which opens a device instead of a file there, and not ending in a dot
/// or a space, which Windows drops (`CON.` is `CON`, `a.txt ` another name for
/// `a.txt`).
fn safe_component(p: &str) -> bool {
    use crate::text::BIDI_CONTROLS;
    if p.contains(':')
        || p.ends_with(['.', ' '])
        || p.chars().any(|c| {
            c.is_control() || BIDI_CONTROLS.contains(&c) || matches!(c, '\u{2028}' | '\u{2029}')
        })
    {
        return false;
    }
    let stem = p
        .split('.')
        .next()
        .unwrap_or(p)
        .trim_end()
        .to_ascii_uppercase();
    !windows_device(&stem)
}

/// Whether `stem` (a name up to its first dot, upper-cased) names a Windows device:
/// `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, and `COM` or `LPT` followed by a
/// digit or a superscript ¹, ² or ³ (which Windows counts as digits there).
fn windows_device(stem: &str) -> bool {
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    stem.strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            let mut chars = n.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'), None)
            )
        })
}

/// Width and height from a PNG's IHDR, if `data` starts like a PNG.
pub fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !data.starts_with(SIG) || data.get(12..16)? != b"IHDR" {
        return None;
    }
    let be = |at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    Some((be(16)?, be(20)?))
}

/// Whether a PNG is small enough to pass on, from the remote to the local clipboard or
/// back: at most [`MAX_CLIP_BYTES`], and an image of at most [`MAX_IMAGE_PIXELS`]
/// (applications that paste it decode it; Transom doesn't). The size comes from the
/// header, before anything decodes it: a small file can declare a huge image.
pub fn png_acceptable(data: &[u8]) -> bool {
    data.len() <= MAX_CLIP_BYTES
        && png_dimensions(data)
            .is_some_and(|(w, h)| w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_IMAGE_PIXELS)
}

/// Width and height from a JPEG's frame header (the first SOF marker, found by
/// following segment lengths as libjpeg does), if `data` starts like a JPEG. `None`
/// for anything else in the way, rather than search on for a marker.
pub fn jpeg_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let be = |at: usize| -> Option<u16> {
        Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
    };
    let mut at = 2;
    loop {
        // Fill bytes (0xFF) may precede a marker.
        while *data.get(at)? == 0xFF && *data.get(at + 1)? == 0xFF {
            at += 1;
        }
        if *data.get(at)? != 0xFF {
            return None;
        }
        let marker = *data.get(at + 1)?;
        at += 2;
        match marker {
            // Markers without a segment: TEM, RSTn.
            0x01 | 0xD0..=0xD7 => continue,
            // SOI again, EOI, or the scan's start, before any frame header.
            0xD8..=0xDA => return None,
            // SOF0–SOF15, less DHT, JPG and DAC: precision, height, width.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                return Some((u32::from(be(at + 5)?), u32::from(be(at + 3)?)));
            }
            _ => {}
        }
        let len = usize::from(be(at)?);
        if len < 2 {
            return None;
        }
        at += len;
    }
}

/// Width and height from the first image of a TIFF (its first directory, the one
/// GDK loads), if `data` starts like a classic TIFF. `None` if either is missing,
/// given twice, or not a single SHORT or LONG.
pub fn tiff_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let le = match data.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u16_at = |at: usize| -> Option<u16> {
        let b: [u8; 2] = data.get(at..at + 2)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let b: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    let ifd = usize::try_from(u32_at(4)?).ok()?;
    let (mut width, mut height) = (None, None);
    for entry in 0..usize::from(u16_at(ifd)?) {
        let e = ifd.checked_add(2 + 12 * entry)?;
        let slot = match u16_at(e)? {
            256 => &mut width,
            257 => &mut height,
            _ => continue,
        };
        if slot.is_some() || u32_at(e + 4)? != 1 {
            return None;
        }
        *slot = Some(match u16_at(e + 2)? {
            3 => u32::from(u16_at(e + 8)?),
            4 => u32_at(e + 8)?,
            _ => return None,
        });
    }
    Some((width?, height?))
}

/// Width and height of a BMP file [`bmp_to_image`] decodes, from its headers (all of
/// them checked, and the pixel rows' length, before anything is decoded). Others
/// (BITMAPCOREHEADER, palettes, RLE, …) give `None`: they aren't read.
pub fn bmp_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let (dib, pixels_at) = bmp_dib(data)?;
    dib_layout(dib, Some(pixels_at)).map(|l| (l.width, l.height))
}

/// Width and height from the header of a PNG, JPEG, TIFF or BMP file (by its first
/// bytes, as GDK picks its decoder), before anything decodes it.
pub fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    png_dimensions(data)
        .or_else(|| jpeg_dimensions(data))
        .or_else(|| tiff_dimensions(data))
        .or_else(|| bmp_dimensions(data))
}

/// Whether an image copied on this computer may be decoded for the remote: a PNG,
/// JPEG, TIFF or BMP file of at most [`MAX_CLIP_BYTES`], whose header gives an image
/// of at most [`MAX_IMAGE_PIXELS`] (a small file can declare a huge image).
pub fn local_image_acceptable(data: &[u8]) -> bool {
    data.len() <= MAX_CLIP_BYTES
        && image_dimensions(data)
            .is_some_and(|(w, h)| w > 0 && h > 0 && u64::from(w) * u64::from(h) <= MAX_IMAGE_PIXELS)
}

/// Whether a `width × height` image fits in a `CF_DIB` (32 bits per pixel, as
/// [`image_to_dib`] writes it) of at most [`MAX_CLIP_BYTES`]: checked before a local
/// image is decoded to make one.
pub fn dib_fits(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && (u64::from(width) * u64::from(height))
            .saturating_mul(4)
            .saturating_add(40)
            <= MAX_CLIP_BYTES as u64
}

/// Encode a `FileGroupDescriptorW` (MS-RDPECLIP 2.2.5.2.3.1).
pub fn encode_file_group(files: &[FileDescriptor]) -> Vec<u8> {
    let mut d = Vec::with_capacity(4 + files.len() * FILEDESCRIPTORW_LEN);
    d.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for f in files {
        let start = d.len();
        d.extend_from_slice(&(FD_ATTRIBUTES | FD_FILESIZE | FD_SHOWPROGRESSUI).to_le_bytes());
        d.extend_from_slice(&[0; 16 + 8 + 8]); // clsid, sizel, pointl
        let attrs = if f.is_dir {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        d.extend_from_slice(&attrs.to_le_bytes());
        d.extend_from_slice(&[0; 24]); // creation, access, write times
        d.extend_from_slice(&((f.size >> 32) as u32).to_le_bytes());
        d.extend_from_slice(&(f.size as u32).to_le_bytes());
        let name: Vec<u16> = f.path.replace('/', "\\").encode_utf16().take(259).collect();
        for u in &name {
            d.extend_from_slice(&u.to_le_bytes());
        }
        d.resize(start + FILEDESCRIPTORW_LEN, 0);
    }
    d
}

/// Decode a `FileGroupDescriptorW`. Entries with unsafe names are dropped.
pub fn decode_file_group(d: &[u8]) -> Option<Vec<FileDescriptor>> {
    Some(
        decode_file_group_indexed(d)?
            .into_iter()
            .map(|(_, f)| f)
            .collect(),
    )
}

/// [`decode_file_group`], with each entry's position in the remote's list: entries
/// with unsafe names are dropped, and file contents must still be requested by the
/// remote's own index.
pub fn decode_file_group_indexed(d: &[u8]) -> Option<Vec<(u32, FileDescriptor)>> {
    let count = u32le(d, 0)? as usize;
    if count > MAX_FILES || d.len() < 4 + count * FILEDESCRIPTORW_LEN {
        return None;
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let e = &d[4 + i * FILEDESCRIPTORW_LEN..][..FILEDESCRIPTORW_LEN];
        let flags = u32le(e, 0)?;
        let attrs = if flags & FD_ATTRIBUTES != 0 {
            u32le(e, 36)?
        } else {
            0
        };
        let size = if flags & FD_FILESIZE != 0 {
            ((u32le(e, 64)? as u64) << 32) | u32le(e, 68)? as u64
        } else {
            0
        };
        let units: Vec<u16> = e[72..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .take_while(|&u| u != 0)
            .collect();
        if let Some(path) = sanitize_relative_path(&String::from_utf16_lossy(&units)) {
            out.push((
                i as u32,
                FileDescriptor {
                    path,
                    size,
                    is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0,
                },
            ));
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn text_round_trip_and_crlf() {
        let e = encode_text("a\nb\r\nc ✓ 𝄞");
        assert_eq!(&e[e.len() - 2..], &[0, 0]);
        assert_eq!(decode_text(&e), "a\nb\nc ✓ 𝄞");
        // Windows text: CRLF on the wire.
        assert_eq!(&e[2..6], &[b'\r', 0, b'\n', 0]);
        assert_eq!(decode_text(&[b'h', 0, b'i', 0, 0, 0, b'x', 0]), "hi");
    }

    #[test]
    fn html_round_trip() {
        let frag = "<b>bold</b> & <i>ünïcode</i>";
        let enc = encode_html(frag);
        assert_eq!(decode_html(&enc), frag);
        let text = String::from_utf8(enc).unwrap();
        assert!(text.starts_with("Version:0.9\r\nStartHTML:"));
        // Offsets point at the right bytes.
        assert!(decode_html(b"no header <p>x</p>").contains("<p>x</p>"));
    }

    #[test]
    fn dib_windows_24bpp_bottom_up() {
        // 2x2, 24 bpp, rows padded to 8 bytes. Bottom row first: blue, green; top: red, white.
        let mut d = Vec::new();
        for v in [40u32, 2, 2] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&24u16.to_le_bytes());
        d.extend_from_slice(&[0; 24]);
        d.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0]); // bottom: blue, green (BGR)
        d.extend_from_slice(&[0, 0, 255, 255, 255, 255, 0, 0]); // top: red, white
        let img = dib_to_image(&d).unwrap();
        assert_eq!(
            img.rgba,
            vec![
                255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255
            ]
        );
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(dib_to_image(&[]), None);
        assert_eq!(dib_to_image(&[40, 0, 0, 0]), None);
        let mut huge = image_to_dib(&Image {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        });
        huge[4..8].copy_from_slice(&100_000i32.to_le_bytes());
        huge[8..12].copy_from_slice(&100_000i32.to_le_bytes());
        assert_eq!(dib_to_image(&huge), None);
    }

    #[test]
    fn wire_mapping() {
        for f in [
            ClipFormat::Text,
            ClipFormat::Html,
            ClipFormat::Png,
            ClipFormat::Dib,
        ] {
            let (id, name) = f.wire();
            assert_eq!(ClipFormat::from_wire(id, name), Some(f));
        }
        assert_eq!(ClipFormat::from_wire(CF_DIBV5, None), Some(ClipFormat::Dib));
        assert_eq!(
            ClipFormat::from_wire(0xC123, Some("Rich Text Format")),
            None
        );
    }

    #[test]
    fn file_group_round_trip() {
        let files = vec![
            FileDescriptor {
                path: "dir".into(),
                size: 0,
                is_dir: true,
            },
            FileDescriptor {
                path: "dir/räksmörgås.txt".into(),
                size: 5_000_000_000,
                is_dir: false,
            },
        ];
        let enc = encode_file_group(&files);
        assert_eq!(enc.len(), 4 + 2 * 592);
        assert_eq!(decode_file_group(&enc).unwrap(), files);
        assert_eq!(decode_file_group(&enc[..100]), None);
    }

    #[test]
    fn hostile_paths_are_neutralised() {
        assert_eq!(
            sanitize_relative_path("..\\..\\etc\\passwd").as_deref(),
            Some("etc/passwd")
        );
        assert_eq!(sanitize_relative_path("/abs/x").as_deref(), Some("abs/x"));
        assert_eq!(sanitize_relative_path("C:\\Windows\\x"), None);
        assert_eq!(sanitize_relative_path("a\\.\\b").as_deref(), Some("a/b"));
        assert_eq!(sanitize_relative_path(".."), None);
        assert_eq!(sanitize_relative_path("bad\u{1}name"), None);
        let evil = encode_file_group(&[FileDescriptor {
            path: "../../x".into(),
            size: 1,
            is_dir: false,
        }]);
        assert_eq!(decode_file_group(&evil).unwrap()[0].path, "x");
        assert_eq!(
            ClipFormat::from_wire(0xC0FF, Some(FILES_FORMAT_NAME)),
            Some(ClipFormat::Files)
        );
    }

    /// What a DIB written from `img` reads back as: a 32-bit DIB whose alpha bytes are all
    /// zero is opaque (`dib_to_image`), so a fully transparent image comes back opaque.
    fn read_back(img: &Image) -> Image {
        let mut want = img.clone();
        if want.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 0) {
            for px in want.rgba.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        want
    }

    #[test]
    fn a_fully_transparent_image_reads_back_opaque() {
        // Found by dib_round_trip (w = 1, h = 1): its only pixel had alpha 0.
        let img = Image {
            width: 1,
            height: 1,
            rgba: vec![237, 18, 0, 0],
        };
        let back = dib_to_image(&image_to_dib(&img)).unwrap();
        assert_eq!(back.rgba, [237, 18, 0, 255]);
        assert_eq!(back, read_back(&img));
    }

    proptest! {
        #[test]
        fn dib_round_trip(w in 1u32..40, h in 1u32..40, seed in any::<u64>()) {
            let mut x = seed | 1;
            let rgba: Vec<u8> = (0..w * h * 4).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
            let img = Image { width: w, height: h, rgba };
            prop_assert_eq!(dib_to_image(&image_to_dib(&img)).unwrap(), read_back(&img));
        }

        #[test]
        fn text_round_trip_any(s in "[^\r\0]*") {
            prop_assert_eq!(decode_text(&encode_text(&s)), s);
        }
    }

    #[test]
    fn remote_names_that_disguise_or_open_devices_are_refused() {
        assert_eq!(
            sanitize_relative_path("dir/report.txt"),
            Some("dir/report.txt".into())
        );
        for bad in [
            "CON",
            "dir/nul.txt",
            "COM1.log",
            "lpt9",
            "a\u{202E}txt.exe",
            "x:y",
        ] {
            assert_eq!(sanitize_relative_path(bad), None, "{bad:?}");
        }
        assert!(sanitize_relative_path("COM10").is_some()); // only COM1–COM9 are devices
        assert!(sanitize_relative_path("console.txt").is_some());
    }

    #[test]
    fn superscript_device_names_and_trailing_dots_are_refused() {
        // Finding: the device check counted bytes, and ¹ ² ³ are two bytes each.
        for bad in [
            "COM\u{00B9}",
            "com\u{00B2}.txt",
            "COM\u{00B3}",
            "LPT\u{00B9}",
            "lpt\u{00B2}",
            "LPT\u{00B3}.log",
            "CONIN$",
            "conout$.txt",
            "dir/CONIN$",
            "COM0",
            "LPT0.txt",
            "NUL .txt",
            // Windows drops a trailing dot or space: these are CON, a.txt and dir.
            "CON.",
            "a.txt ",
            "dir./x",
            "dir /x",
            "name...",
            "line\u{2028}break",
        ] {
            assert_eq!(sanitize_relative_path(bad), None, "{bad:?}");
        }
        for ok in [
            "COM\u{00B9}0",
            "COMX",
            "LPT\u{2074}", // superscript four isn't a device digit
            "CONINX$",
            ".hidden",
            "a. b",
            "dir/.config/x",
            "räksmörgås.txt",
        ] {
            assert!(sanitize_relative_path(ok).is_some(), "{ok:?}");
        }
    }

    #[test]
    fn file_reads_are_limited() {
        let reads = FileReads::default();
        let first: Vec<u64> = (0..MAX_FILE_READS as u32)
            .map(|id| reads.start(id).unwrap())
            .collect();
        // Thousands of requests with fresh stream ids get no more than the limit.
        assert!((0..10_000).all(|id| reads.start(id).is_none()));
        assert_eq!(reads.in_progress(), MAX_FILE_READS);
        // An answer frees its place once, for the stream it was started for.
        assert_eq!(reads.finish(first[1]), Some(1));
        assert_eq!(reads.finish(first[1]), None);
        let again = reads.start(77).unwrap();
        assert!(reads.start(78).is_none());
        // The channel went away (a redirection): answers to its reads match nothing,
        // so they free no place of the new channel's reads and aren't sent to it.
        reads.reset();
        assert_eq!(reads.in_progress(), 0);
        let new: Vec<u64> = (0..MAX_FILE_READS as u32)
            .map(|id| reads.start(id).unwrap())
            .collect();
        for old in first.iter().chain([&again]) {
            assert_eq!(reads.finish(*old), None);
        }
        assert!(reads.start(99).is_none());
        assert!(new.iter().all(|n| !first.contains(n) && *n != again));
    }

    #[test]
    fn image_headers_are_read_before_decoding() {
        // JPEG: APP0, then SOF0 (8-bit, 300 high, 400 wide), with fill bytes.
        let mut jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xFF, 0xC0, 0, 11, 8,
        ];
        jpeg.extend_from_slice(&[0x01, 0x2C, 0x01, 0x90, 3, 0, 0, 0]);
        assert_eq!(jpeg_dimensions(&jpeg), Some((400, 300)));
        assert_eq!(image_dimensions(&jpeg), Some((400, 300)));
        assert!(local_image_acceptable(&jpeg));
        // A DHT segment isn't a frame header; a scan before any frame header, or
        // garbage between segments, is refused rather than searched past.
        let mut dht = vec![0xFF, 0xD8, 0xFF, 0xC4, 0, 4, 0, 0];
        dht.extend_from_slice(&jpeg[8..]);
        assert_eq!(jpeg_dimensions(&dht), Some((400, 300)));
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]), None);
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0x00, 0xFF, 0xC0]), None);
        assert_eq!(jpeg_dimensions(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 1]), None);
        // 65535 × 65535 in a few bytes.
        let mut huge = jpeg.clone();
        huge[14..18].copy_from_slice(&[0xFF; 4]);
        assert_eq!(jpeg_dimensions(&huge), Some((65535, 65535)));
        assert!(!local_image_acceptable(&huge));
        // A height left to a later DNL marker (0) isn't accepted.
        let mut dnl = jpeg.clone();
        dnl[14..16].copy_from_slice(&[0, 0]);
        assert!(!local_image_acceptable(&dnl));

        // TIFF, both byte orders: width as a SHORT, height as a LONG.
        let tiff_le: Vec<u8> = [
            &b"II*\0"[..],
            &8u32.to_le_bytes(),
            &2u16.to_le_bytes(),
            &[0, 1, 3, 0, 1, 0, 0, 0, 0x90, 0x01, 0, 0],
            &[1, 1, 4, 0, 1, 0, 0, 0, 0x2C, 0x01, 0, 0],
        ]
        .concat();
        assert_eq!(tiff_dimensions(&tiff_le), Some((400, 300)));
        let tiff_be: Vec<u8> = [
            &b"MM\0*"[..],
            &8u32.to_be_bytes(),
            &2u16.to_be_bytes(),
            &[1, 0, 0, 3, 0, 0, 0, 1, 0x01, 0x90, 0, 0],
            &[1, 1, 0, 4, 0, 0, 0, 1, 0, 0, 0x01, 0x2C],
        ]
        .concat();
        assert_eq!(image_dimensions(&tiff_be), Some((400, 300)));
        // A size given twice, missing, or past the end isn't trusted.
        let mut twice = tiff_le.clone();
        twice[22..24].copy_from_slice(&256u16.to_le_bytes());
        assert_eq!(tiff_dimensions(&twice), None);
        assert_eq!(tiff_dimensions(&tiff_le[..20]), None);
        let mut far = tiff_le.clone();
        far[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(tiff_dimensions(&far), None);

        // BMP: only those Transom decodes, with all their pixel rows (see
        // bmp_files_are_read_where_their_header_says).
        let mut bmp = bmp_file(400, -300, 24, 0, 0);
        assert_eq!(bmp_dimensions(&bmp), Some((400, 300)));
        assert_eq!(image_dimensions(&bmp), Some((400, 300)));
        assert!(local_image_acceptable(&bmp));
        bmp[22..26].copy_from_slice(&i32::MIN.to_le_bytes());
        assert!(!local_image_acceptable(&bmp));
        bmp[22..26].copy_from_slice(&300i32.to_le_bytes());
        bmp[18..22].copy_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(bmp_dimensions(&bmp), None);

        // Other formats (GIF, WebP, …) aren't read at all.
        assert_eq!(image_dimensions(b"GIF89a\x01\0\x01\0"), None);
        assert!(!local_image_acceptable(b"RIFF\0\0\0\0WEBPVP8 "));
    }

    /// A BMP file: `width` × `height` (negative: top-down), `bpp` bits per pixel
    /// (each pixel's bytes `0x10 + x`, rows padded with 0xEE), `compression`, and a
    /// gap of `gap` bytes (0xAA) between the headers and the pixels.
    fn bmp_file(width: i32, height: i32, bpp: u16, compression: u32, gap: usize) -> Vec<u8> {
        let bytes_pp = usize::from(bpp / 8).max(1);
        let w = width.unsigned_abs() as usize;
        let stride = (w * bytes_pp).div_ceil(4) * 4;
        let rows = height.unsigned_abs() as usize;
        let at = 54 + gap;
        let mut f = b"BM".to_vec();
        for v in [(at + stride * rows) as u32, 0, at as u32, 40] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&width.to_le_bytes());
        f.extend_from_slice(&height.to_le_bytes());
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&bpp.to_le_bytes());
        for v in [compression, (stride * rows) as u32, 0, 0, 0, 0] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.resize(at, 0xAA);
        for _ in 0..rows {
            let mut row: Vec<u8> = (0..w * bytes_pp)
                .map(|x| 0x10u8.wrapping_add(x as u8))
                .collect();
            row.resize(stride, 0xEE);
            f.extend(row);
        }
        f
    }

    #[test]
    fn bmp_files_are_read_where_their_header_says() {
        // Two 24-bit pixels, BGR on file: 10 11 12, 13 14 15.
        let want = [0x12, 0x11, 0x10, 255, 0x15, 0x14, 0x13, 255];
        let packed = bmp_file(2, 1, 24, 0, 0);
        assert_eq!(bmp_to_image(&packed).unwrap().rgba, want);
        // Pixels further on (after an ICC profile, padding or extra masks): read from
        // where bfOffBits says, not from right after the header.
        let gap = bmp_file(2, 1, 24, 0, 20);
        assert_eq!(bmp_dimensions(&gap), Some((2, 1)));
        assert_eq!(bmp_to_image(&gap).unwrap().rgba, want);
        let offset = |f: &[u8], at: u32| {
            let mut f = f.to_vec();
            f[10..14].copy_from_slice(&at.to_le_bytes());
            f
        };
        // bfOffBits inside the headers, past the end, too near the end for the rows,
        // or wrapping: refused, before anything is decoded.
        for at in [0, 14, 53, 75, 74 + 8 + 1, u32::MAX] {
            let f = offset(&gap, at);
            assert_eq!(bmp_dimensions(&f), None, "{at}");
            assert!(!local_image_acceptable(&f), "{at}");
            assert_eq!(bmp_to_image(&f), None, "{at}");
        }
        // A short last row.
        assert_eq!(bmp_dimensions(&packed[..packed.len() - 1]), None);
        // Variants Transom doesn't decode aren't read at all: palettes, RLE,
        // BI_ALPHABITFIELDS, 16 bpp, BITMAPCOREHEADER.
        for (bpp, compression) in [(8, 0), (8, 1), (4, 2), (32, 6), (16, 0)] {
            let f = bmp_file(2, 1, bpp, compression, 0);
            assert_eq!(bmp_dimensions(&f), None, "{bpp} bpp, {compression}");
            assert!(!local_image_acceptable(&f), "{bpp} bpp, {compression}");
        }
        let mut core = b"BM".to_vec();
        for v in [26u32 + 8, 0, 26, 12] {
            core.extend_from_slice(&v.to_le_bytes());
        }
        core.extend_from_slice(&[2, 0, 1, 0, 1, 0, 24, 0]);
        core.extend_from_slice(&[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0, 0]);
        assert_eq!(bmp_dimensions(&core), None);
        assert!(!local_image_acceptable(&core));
    }

    #[test]
    fn downloads_are_bounded() {
        const GIB: u64 = 1 << 30;
        // A declared size of u64::MAX, or sizes that overflow together, never fit.
        let b = DownloadBudget::new(None);
        assert!(!b.fits([u64::MAX]));
        assert!(!b.fits([u64::MAX / 2 + 1, u64::MAX / 2 + 1]));
        assert!(!b.fits([MAX_DOWNLOAD_BYTES + 1]));
        assert!(b.fits([MAX_DOWNLOAD_BYTES]));
        // The free space, less the reserve.
        let b = DownloadBudget::new(Some(10 * GIB));
        assert!(b.fits([4 * GIB, 5 * GIB]));
        assert!(!b.fits([4 * GIB, 5 * GIB, 1]));
        assert!(!DownloadBudget::new(Some(GIB / 2)).fits([1]));
        assert!(DownloadBudget::new(Some(GIB / 2)).fits([0, 0]));
        // A huge disk is still capped.
        assert!(!DownloadBudget::new(Some(u64::MAX)).fits([MAX_DOWNLOAD_BYTES + 1]));
        // Taking, file by file (sizes the remote reports only when asked).
        let mut b = DownloadBudget::new(Some(3 * GIB));
        assert!(b.take(GIB));
        assert!(!b.take(GIB + 1));
        assert!(b.take(GIB));
        assert!(!b.take(1));
        assert!(b.take(0));
    }

    #[test]
    fn local_images_are_checked_before_decoding() {
        let png = |w: u32, h: u32| {
            let mut p = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
            p.extend_from_slice(&w.to_be_bytes());
            p.extend_from_slice(&h.to_be_bytes());
            p
        };
        // A few bytes that declare 65535 × 65535 pixels.
        assert!(!png_acceptable(&png(65535, 65535)));
        assert!(png_acceptable(&png(8192, 8192)));
        let mut big = png(16, 16);
        big.resize(MAX_CLIP_BYTES + 1, 0);
        assert!(!png_acceptable(&big));
        // A DIB of a decoded image must fit the same limit: 4 bytes a pixel.
        assert!(dib_fits(4096, 4095));
        assert!(!dib_fits(4096, 4096));
        assert!(!dib_fits(8192, 8192));
        assert!(!dib_fits(0, 10));
        assert!(!dib_fits(u32::MAX, u32::MAX));
    }

    #[test]
    fn dib_masks_with_gaps_are_rejected_not_overflowed() {
        // 1x1, 32 bpp, BI_BITFIELDS with a red mask that has a gap.
        let mut d = Vec::new();
        for v in [40u32, 1, 1] {
            d.extend_from_slice(&v.to_le_bytes());
        }
        d[8..12].copy_from_slice(&1u32.to_le_bytes());
        d.truncate(8);
        d.extend_from_slice(&1i32.to_le_bytes()); // height
        d.extend_from_slice(&1u16.to_le_bytes()); // planes
        d.extend_from_slice(&32u16.to_le_bytes()); // bpp
        d.extend_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        d.extend_from_slice(&[0; 20]);
        for m in [0x8000_0001u32, 0x0000_FF00, 0x0000_00FF] {
            d.extend_from_slice(&m.to_le_bytes());
        }
        d.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // the pixel
        assert!(dib_to_image(&d).is_none());
        // The same image with a contiguous red mask decodes (so the header is valid).
        d[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        assert!(dib_to_image(&d).is_some());
    }

    #[test]
    fn png_size_is_read_from_the_header() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), Some((640, 480)));
        assert!(png_acceptable(&png));
        let mut bomb = png.clone();
        bomb[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        assert!(!png_acceptable(&bomb));
        assert!(!png_acceptable(b"GIF89a"));
    }
}
