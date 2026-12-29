// SPDX-License-Identifier: Apache-2.0
//! The messages between the UI and the engine helper, and their encoding (ADR 0009).
//!
//! A frame is a `u32` body length, a `u8` message type, then the body; everything is
//! little-endian. Strings, byte strings and lists are a `u32` length, then the items.
//! Each message type has its own size cap ([`body_cap`]), checked before the body is
//! read, and every length and count inside is checked against its own limit as it is
//! read, before anything is allocated. Nothing here allocates more than a small
//! multiple of the input it is given.
//!
//! [`decode_from_helper`] and [`decode_to_helper`] are pure: give them a whole frame.
//! The helper is untrusted (ADR 0009): what it sends is bounded here, and checked
//! against the session's state (the frame size) by the UI side.
//!
//! A message may come with file descriptors (on Linux, as `SCM_RIGHTS` with its first
//! byte): a [`FromHelper::FrameUpdate`] brings one per plane of each video frame it
//! describes, in the order it describes them, and no other message brings any
//! ([`FromHelper::fds`]). The decoder sees only the bytes; [`io`](crate::io) receives
//! the descriptors, and the UI side matches them to the message.

use std::path::PathBuf;
use std::sync::Arc;

use secrecy::{ExposeSecret, SecretString};
use transom_view_core::clipboard::{ClipFormat, FileRange, MAX_CLIP_BYTES};
use transom_view_core::config::{
    AudioMode, CertPolicy, ClipboardMode, GatewayConfig, SecurityMode, SessionConfig,
};
use transom_view_core::devices::{DriveShare, Redirections, SerialPort, UsbSelector};
use transom_view_core::engine::{
    AuthKind, CertDecision, ConnectStage, Credentials, DisconnectReason, EngineCommand,
    EngineError, GatewayMessageKind, InputEvent, MAX_DAMAGE_RECTS, MouseButton, PointerEvent,
    PointerImage, Rect,
};
use transom_view_core::geometry::{DesktopRequest, FitMode, ScaleFactors, ScaleMode, Size};
use transom_view_core::monitors::RemoteMonitor;
use transom_view_core::trust::CertInfo;
use transom_view_core::video::{MAX_LAYER_RECTS, VideoDecode};
use zeroize::Zeroize;

/// Bumped whenever the encoding changes. The UI and the helper are built from the same
/// source; a helper that answers with another version (or build) is refused.
pub const PROTOCOL: u32 = 2;
/// The build both sides must share.
pub const BUILD: &str = env!("CARGO_PKG_VERSION");

/// The frame header: the body length (`u32`) and the message type (`u8`).
pub const HEADER: usize = 5;
/// The longest string in any message, in bytes (UTF-8).
pub const MAX_STR: usize = 64 * 1024;
/// The longest path (a shared folder, a serial port, FreeRDP's configuration folder).
pub const MAX_PATH: usize = 4096;
/// The most pixel bytes in one [`FromHelper::Pixels`] message: a larger rectangle goes
/// as several bands of rows.
pub const MAX_PIXEL_BYTES: usize = 4 << 20;
/// The largest pointer image, per side.
pub const MAX_POINTER_SIDE: u32 = 512;
/// The most clipboard formats in one list (there are five kinds).
pub const MAX_CLIP_FORMATS: usize = 16;
/// The most monitors in a layout.
pub const MAX_MONITORS: usize = 64;
/// The most devices of one kind a profile shares (folders, serial ports, USB selectors).
pub const MAX_DEVICES: usize = 1024;
/// The most video layer changes in one [`FromHelper::FrameUpdate`]: a longer list goes
/// as several updates.
pub const MAX_VIDEO_LAYERS: usize = 16;
/// The most planes a video frame may describe (DRM's limit; NV12 has two).
pub const MAX_PLANES: usize = 4;
/// The most file descriptors one message brings: a plane's each, for every layer.
pub const MAX_FDS: usize = MAX_VIDEO_LAYERS * MAX_PLANES;

/// Message types, UI → helper.
mod to {
    pub const START: u8 = 1;
    pub const LAYOUT: u8 = 2;
    pub const LAYOUT_MONITORS: u8 = 3;
    pub const INPUT: u8 = 4;
    pub const CTRL_ALT_DEL: u8 = 5;
    pub const CLIPBOARD_LOCAL_FORMATS: u8 = 6;
    pub const CLIPBOARD_REQUEST: u8 = 7;
    pub const CLIPBOARD_REPLY: u8 = 8;
    pub const CLIPBOARD_FILE_REQUEST: u8 = 9;
    pub const CLIPBOARD_FILE_REPLY: u8 = 10;
    pub const VIDEO_UNSUPPORTED: u8 = 11;
    pub const DISCONNECT: u8 = 12;
    pub const AUTH_REPLY: u8 = 13;
    pub const CERT_REPLY: u8 = 14;
    pub const GATEWAY_REPLY: u8 = 15;
    pub const VIDEO_RELEASE: u8 = 16;
}

/// Message types, helper → UI. A separate range, so a stream read in the wrong
/// direction fails at once.
mod from {
    pub const STARTED: u8 = 64;
    pub const PROGRESS: u8 = 65;
    pub const CONNECTED: u8 = 66;
    pub const PIXELS: u8 = 67;
    pub const FRAME_UPDATE: u8 = 68;
    pub const VIDEO_RESET: u8 = 69;
    pub const DESKTOP_RESIZED: u8 = 70;
    pub const POINTER_IMAGE: u8 = 71;
    pub const POINTER_HIDDEN: u8 = 72;
    pub const POINTER_DEFAULT: u8 = 73;
    pub const POINTER_POSITION: u8 = 74;
    pub const AUTH_REQUIRED: u8 = 75;
    pub const CERTIFICATE_PROMPT: u8 = 76;
    pub const GATEWAY_MESSAGE: u8 = 77;
    pub const NOTICE: u8 = 78;
    pub const REDIRECTING: u8 = 79;
    pub const RESIZE_AVAILABLE: u8 = 80;
    pub const CLIPBOARD_REMOTE_FORMATS: u8 = 81;
    pub const CLIPBOARD_REMOTE_DATA: u8 = 82;
    pub const CLIPBOARD_DATA_REQUEST: u8 = 83;
    pub const CLIPBOARD_FILE_REQUEST: u8 = 84;
    pub const CLIPBOARD_FILE_DATA: u8 = 85;
    pub const DISCONNECTED: u8 = 86;
}

/// Which way a stream goes: it decides which message types may appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ToHelper,
    FromHelper,
}

/// A string field: its length prefix plus at most [`MAX_STR`] bytes.
const STR: usize = 4 + MAX_STR;
/// A small fixed-size message, or one with only numbers in it.
const SMALL: usize = 64;
/// The largest [`VideoLayer`]: surface, origin, a frame of [`MAX_PLANES`] planes, and
/// a region of [`MAX_LAYER_RECTS`].
const VIDEO_LAYER: usize = 2 + 8 + 1 + (8 + 12 + 8 + 4 + MAX_PLANES * 8) + 4 + MAX_LAYER_RECTS * 16;

/// The largest body (after the type byte) a message of type `tag` may have going in
/// `dir`, or `None` if there's no such type.
pub fn body_cap(dir: Direction, tag: u8) -> Option<usize> {
    let clip = 32 + MAX_CLIP_BYTES;
    Some(match dir {
        Direction::ToHelper => match tag {
            // The configuration: host names, user names, passwords and the devices.
            to::START => 4 << 20,
            to::LAYOUT | to::INPUT | to::CTRL_ALT_DEL | to::CLIPBOARD_REQUEST => SMALL,
            to::CLIPBOARD_FILE_REQUEST | to::VIDEO_UNSUPPORTED | to::DISCONNECT => SMALL,
            to::CERT_REPLY | to::GATEWAY_REPLY | to::VIDEO_RELEASE => SMALL,
            to::LAYOUT_MONITORS => 4 + MAX_MONITORS * 25,
            to::CLIPBOARD_LOCAL_FORMATS => 4 + MAX_CLIP_FORMATS,
            to::CLIPBOARD_REPLY | to::CLIPBOARD_FILE_REPLY => clip,
            to::AUTH_REPLY => SMALL + 3 * STR,
            _ => return None,
        },
        Direction::FromHelper => match tag {
            from::STARTED => SMALL + 2 * STR,
            from::PROGRESS | from::CONNECTED | from::VIDEO_RESET | from::DESKTOP_RESIZED => SMALL,
            from::POINTER_HIDDEN | from::POINTER_DEFAULT | from::POINTER_POSITION => SMALL,
            from::RESIZE_AVAILABLE | from::CLIPBOARD_DATA_REQUEST => SMALL,
            from::CLIPBOARD_FILE_REQUEST => SMALL,
            // The frame's size and the rectangle (24 bytes), then its rows.
            from::PIXELS => 8 + 16 + MAX_PIXEL_BYTES,
            from::FRAME_UPDATE => 4 + MAX_DAMAGE_RECTS * 16 + 4 + MAX_VIDEO_LAYERS * VIDEO_LAYER,
            from::POINTER_IMAGE => 16 + 4 + (MAX_POINTER_SIDE * MAX_POINTER_SIDE * 4) as usize,
            from::AUTH_REQUIRED => SMALL + 3 * STR,
            from::CERTIFICATE_PROMPT => SMALL + 5 * STR,
            from::GATEWAY_MESSAGE => SMALL + 2 * STR,
            from::NOTICE | from::REDIRECTING => SMALL + STR,
            from::CLIPBOARD_REMOTE_FORMATS => 4 + MAX_CLIP_FORMATS,
            from::CLIPBOARD_REMOTE_DATA | from::CLIPBOARD_FILE_DATA => clip,
            from::DISCONNECTED => SMALL + STR,
            _ => return None,
        },
    })
}

/// A frame that isn't a valid message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("unknown message type {0}")]
    UnknownType(u8),
    #[error("message type {tag} is {len} bytes, more than its limit of {cap}")]
    TooLarge { tag: u8, len: usize, cap: usize },
    #[error("the frame's length doesn't match its header")]
    Length,
    #[error("the message ends early")]
    Truncated,
    #[error("{0} extra bytes after the message")]
    Trailing(usize),
    #[error("{what} is too long ({len}, at most {max})")]
    Limit {
        what: &'static str,
        len: usize,
        max: usize,
    },
    #[error("invalid {0}")]
    Invalid(&'static str),
}

/// A message that can't be encoded (a field over its limit).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{what} is too long ({len}, at most {max})")]
pub struct EncodeError {
    pub what: &'static str,
    pub len: usize,
    pub max: usize,
}

/// The length and type in a frame header, checked against the type's cap.
pub fn parse_header(dir: Direction, header: [u8; HEADER]) -> Result<(u8, usize), DecodeError> {
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let tag = header[4];
    let cap = body_cap(dir, tag).ok_or(DecodeError::UnknownType(tag))?;
    if len > cap {
        return Err(DecodeError::TooLarge { tag, len, cap });
    }
    Ok((tag, len))
}

// ---- messages ------------------------------------------------------------------------

/// The first message, UI → helper: who it is, and the session to open.
#[derive(Debug)]
pub struct Start {
    pub protocol: u32,
    pub build: String,
    /// FreeRDP's configuration folder (`FreeRdpEngine::new`).
    pub config_dir: PathBuf,
    /// With its passwords: they cross only here, and in [`ToHelper::AuthReply`].
    pub config: SessionConfig,
}

/// UI → helper.
#[derive(Debug)]
pub enum ToHelper {
    Start(Box<Start>),
    Command(EngineCommand),
    /// The answer to [`FromHelper::AuthRequired`] `id`; `None` cancels.
    AuthReply {
        id: u32,
        credentials: Option<Credentials>,
    },
    CertReply {
        id: u32,
        decision: CertDecision,
    },
    GatewayReply {
        id: u32,
        accept: bool,
    },
    /// The UI is done with video frame `id` ([`VideoFrame::id`]): the helper may reuse
    /// its buffer.
    VideoRelease {
        id: u64,
    },
}

impl ToHelper {
    /// Whether the message carries a password: its buffers are wiped after use.
    pub fn is_secret(&self) -> bool {
        matches!(self, Self::Start(_) | Self::AuthReply { .. })
    }
}

/// Helper → UI. Borrows the bulk of [`Pixels`](Self::Pixels) from the frame it was
/// decoded from.
#[derive(Debug)]
pub enum FromHelper<'a> {
    /// The first message: the helper's version, and what `RdpEngine::connect` returned.
    Started {
        protocol: u32,
        build: String,
        result: Result<(), EngineError>,
    },
    Progress(ConnectStage),
    /// The session's framebuffer exists, at this size (all black).
    Connected {
        desktop: Size,
        scale: ScaleFactors,
    },
    /// The current pixels of `rect` (rows of `rect.width × 4` bytes, top to bottom) in
    /// a framebuffer of size `frame`. A [`FrameUpdate`](Self::FrameUpdate) follows.
    Pixels {
        frame: Size,
        rect: Rect,
        data: &'a [u8],
    },
    /// The end of a frame update: these regions changed, and these video layers (in
    /// order; their frames' buffers come with the message as file descriptors).
    FrameUpdate {
        damage: Vec<Rect>,
        video: Vec<VideoLayer>,
    },
    VideoReset,
    DesktopResized(Size),
    Pointer(PointerEvent),
    PointerPosition {
        x: u32,
        y: u32,
    },
    AuthRequired {
        id: u32,
        kind: AuthKind,
        host: String,
        username: Option<String>,
        domain: Option<String>,
        unprotected: bool,
    },
    CertificatePrompt {
        id: u32,
        info: CertInfo,
        previous_fingerprint: Option<String>,
    },
    GatewayMessage {
        id: u32,
        kind: GatewayMessageKind,
        gateway: String,
        text: String,
        display_required: bool,
        consent_required: bool,
    },
    Notice(String),
    Redirecting {
        target: String,
    },
    ResizeAvailable,
    ClipboardRemoteFormats(Vec<ClipFormat>),
    ClipboardRemoteData {
        format: ClipFormat,
        data: Option<Vec<u8>>,
    },
    ClipboardDataRequest(ClipFormat),
    ClipboardFileRequest {
        read: u64,
        stream_id: u32,
        index: u32,
        range: FileRange,
    },
    ClipboardFileData {
        stream_id: u32,
        data: Option<Vec<u8>>,
    },
    Disconnected(DisconnectReason),
}

/// A video layer's change, as `VideoUpdate` (ADR 0006) says it, with its frame
/// described ([`VideoFrame`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoLayer {
    pub surface: u16,
    pub origin: (u32, u32),
    /// A new frame, or `None` to keep the one shown.
    pub frame: Option<VideoFrame>,
    /// Where on the surface the frame is current, as non-overlapping rectangles;
    /// empty removes the layer. The decoder bounds the count, the UI checks the rest
    /// (`Region::from_disjoint`).
    pub region: Vec<Rect>,
}

/// A video frame (a dmabuf), described. A file descriptor per plane comes with the
/// message; the UI checks the format, the size and the planes against the buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    /// The helper's name for the frame, for [`ToHelper::VideoRelease`].
    pub id: u64,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc.
    pub fourcc: u32,
    /// DRM format modifier.
    pub modifier: u64,
    /// At least one, at most [`MAX_PLANES`].
    pub planes: Vec<VideoPlane>,
}

/// Where a plane is in its buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPlane {
    pub offset: u32,
    pub stride: u32,
}

impl FromHelper<'_> {
    /// How many file descriptors come with this message: one per plane of each video
    /// frame, for a frame update; none for anything else.
    pub fn fds(&self) -> usize {
        match self {
            Self::FrameUpdate { video, .. } => video
                .iter()
                .filter_map(|l| l.frame.as_ref())
                .map(|f| f.planes.len())
                .sum(),
            _ => 0,
        }
    }
}

// ---- writing -------------------------------------------------------------------------

/// Builds one frame: header, then the body.
struct Writer<'a> {
    out: &'a mut Vec<u8>,
    start: usize,
}

impl<'a> Writer<'a> {
    fn new(out: &'a mut Vec<u8>, tag: u8) -> Self {
        let start = out.len();
        out.extend_from_slice(&[0, 0, 0, 0, tag]);
        Self { out, start }
    }

    fn finish(self) {
        let len = (self.out.len() - self.start - HEADER) as u32;
        self.out[self.start..self.start + 4].copy_from_slice(&len.to_le_bytes());
    }

    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }
    fn u16(&mut self, v: u16) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn i16(&mut self, v: i16) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn len(&mut self, what: &'static str, len: usize, max: usize) -> Result<(), EncodeError> {
        if len > max {
            return Err(EncodeError { what, len, max });
        }
        self.u32(len as u32);
        Ok(())
    }

    fn bytes(&mut self, what: &'static str, v: &[u8], max: usize) -> Result<(), EncodeError> {
        self.len(what, v.len(), max)?;
        self.out.extend_from_slice(v);
        Ok(())
    }

    fn str(&mut self, what: &'static str, v: &str) -> Result<(), EncodeError> {
        self.bytes(what, v.as_bytes(), MAX_STR)
    }

    fn opt_str(&mut self, what: &'static str, v: Option<&str>) -> Result<(), EncodeError> {
        self.bool(v.is_some());
        v.map_or(Ok(()), |v| self.str(what, v))
    }

    fn opt_bytes(&mut self, what: &'static str, v: Option<&[u8]>) -> Result<(), EncodeError> {
        self.bool(v.is_some());
        v.map_or(Ok(()), |v| self.bytes(what, v, MAX_CLIP_BYTES))
    }

    fn path(&mut self, what: &'static str, p: &std::path::Path) -> Result<(), EncodeError> {
        #[cfg(unix)]
        let b = std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str());
        #[cfg(not(unix))]
        let b = p.to_string_lossy();
        #[cfg(not(unix))]
        let b = b.as_bytes();
        self.bytes(what, b, MAX_PATH)
    }

    fn size(&mut self, s: Size) {
        self.u32(s.width);
        self.u32(s.height);
    }

    fn rect(&mut self, r: Rect) {
        self.u32(r.x);
        self.u32(r.y);
        self.u32(r.width);
        self.u32(r.height);
    }

    fn scale(&mut self, s: ScaleFactors) {
        self.u32(s.desktop);
        self.u32(s.device);
    }

    fn desktop_request(&mut self, r: DesktopRequest) {
        self.size(r.size);
        self.scale(r.scale);
    }

    fn monitors(&mut self, m: &[RemoteMonitor]) -> Result<(), EncodeError> {
        self.len("monitor layout", m.len(), MAX_MONITORS)?;
        for m in m {
            self.i32(m.x);
            self.i32(m.y);
            self.size(m.size);
            self.scale(m.scale);
            self.bool(m.primary);
        }
        Ok(())
    }

    fn clip_formats(&mut self, f: &[ClipFormat]) -> Result<(), EncodeError> {
        self.len("clipboard format list", f.len(), MAX_CLIP_FORMATS)?;
        for f in f {
            self.u8(clip_format_code(*f));
        }
        Ok(())
    }

    fn file_range(&mut self, r: FileRange) {
        match r {
            FileRange::Size => self.u8(0),
            FileRange::Bytes { offset, len } => {
                self.u8(1);
                self.u64(offset);
                self.u32(len);
            }
        }
    }

    fn input(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::Key {
                scancode,
                extended,
                down,
            } => {
                self.u8(0);
                self.u8(scancode);
                self.bool(extended);
                self.bool(down);
            }
            InputEvent::Pause => self.u8(1),
            InputEvent::Unicode { code_unit, down } => {
                self.u8(2);
                self.u16(code_unit);
                self.bool(down);
            }
            InputEvent::MouseMove { x, y } => {
                self.u8(3);
                self.u32(x);
                self.u32(y);
            }
            InputEvent::MouseButton { button, down, x, y } => {
                self.u8(4);
                self.u8(match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Back => 3,
                    MouseButton::Forward => 4,
                });
                self.bool(down);
                self.u32(x);
                self.u32(y);
            }
            InputEvent::Wheel { delta, x, y } => {
                self.u8(5);
                self.i16(delta);
                self.u32(x);
                self.u32(y);
            }
            InputEvent::HWheel { delta, x, y } => {
                self.u8(6);
                self.i16(delta);
                self.u32(x);
                self.u32(y);
            }
            InputEvent::SyncLocks {
                caps,
                num,
                scroll,
                kana,
            } => {
                self.u8(7);
                self.bool(caps);
                self.bool(num);
                self.bool(scroll);
                self.bool(kana);
            }
        }
    }

    fn secret(&mut self, what: &'static str, s: &SecretString) -> Result<(), EncodeError> {
        self.str(what, s.expose_secret())
    }

    fn opt_secret(
        &mut self,
        what: &'static str,
        s: Option<&SecretString>,
    ) -> Result<(), EncodeError> {
        self.bool(s.is_some());
        s.map_or(Ok(()), |s| self.secret(what, s))
    }

    fn config(&mut self, c: &SessionConfig) -> Result<(), EncodeError> {
        // Destructured, so a new field is a compile error here until it crosses too.
        let SessionConfig {
            host,
            port,
            username,
            domain,
            password,
            security,
            cert_policy,
            scale_mode,
            fit_mode,
            clipboard,
            audio,
            microphone,
            kerberos,
            initial,
            monitors,
            gateway,
            video_decode,
            redirections,
        } = c;
        self.str("host", host)?;
        self.u16(*port);
        self.opt_str("user name", username.as_deref())?;
        self.opt_str("domain", domain.as_deref())?;
        self.opt_secret("password", password.as_ref())?;
        self.u8(match security {
            SecurityMode::Negotiate => 0,
            SecurityMode::Nla => 1,
            SecurityMode::Tls => 2,
            SecurityMode::Rdp => 3,
        });
        self.u8(match cert_policy {
            CertPolicy::Verify => 0,
            CertPolicy::Ignore => 1,
        });
        match scale_mode {
            ScaleMode::MatchLocal => self.u8(0),
            ScaleMode::Fixed(p) => {
                self.u8(1);
                self.u32(*p);
            }
            ScaleMode::Legacy100 => self.u8(2),
        }
        self.u8(match fit_mode {
            FitMode::Fit => 0,
            FitMode::Scroll => 1,
        });
        self.u8(match clipboard {
            ClipboardMode::Both => 0,
            ClipboardMode::ToRemote => 1,
            ClipboardMode::FromRemote => 2,
            ClipboardMode::Off => 3,
        });
        self.u8(match audio {
            AudioMode::Local => 0,
            AudioMode::Remote => 1,
            AudioMode::Off => 2,
        });
        self.bool(*microphone);
        self.bool(*kerberos);
        self.desktop_request(*initial);
        self.monitors(monitors)?;
        self.bool(gateway.is_some());
        if let Some(g) = gateway {
            let GatewayConfig {
                host,
                port,
                username,
                domain,
                password,
                same_credentials,
            } = g;
            self.str("RD Gateway host", host)?;
            self.u16(*port);
            self.opt_str("RD Gateway user name", username.as_deref())?;
            self.opt_str("RD Gateway domain", domain.as_deref())?;
            self.opt_secret("RD Gateway password", password.as_ref())?;
            self.bool(*same_credentials);
        }
        self.u8(match video_decode {
            VideoDecode::Auto => 0,
            VideoDecode::Software => 1,
            VideoDecode::Verify => 2,
        });
        let Redirections {
            drives,
            smartcards,
            printers,
            serial_ports,
            usb,
        } = redirections;
        self.len("shared folders", drives.len(), MAX_DEVICES)?;
        for d in drives {
            self.str("drive name", &d.name)?;
            self.path("shared folder", &d.path)?;
        }
        self.bool(*smartcards);
        self.bool(*printers);
        self.len("serial ports", serial_ports.len(), MAX_DEVICES)?;
        for p in serial_ports {
            self.str("serial port name", &p.name)?;
            self.path("serial port", &p.path)?;
        }
        self.len("USB devices", usb.len(), MAX_DEVICES)?;
        for u in usb {
            match u {
                UsbSelector::VidPid { vid, pid } => {
                    self.u8(0);
                    self.u16(*vid);
                    self.u16(*pid);
                }
            }
        }
        Ok(())
    }

    fn video_layer(&mut self, l: &VideoLayer) -> Result<(), EncodeError> {
        self.u16(l.surface);
        self.u32(l.origin.0);
        self.u32(l.origin.1);
        self.bool(l.frame.is_some());
        if let Some(f) = &l.frame {
            self.u64(f.id);
            self.u32(f.width);
            self.u32(f.height);
            self.u32(f.fourcc);
            self.u64(f.modifier);
            self.len("video frame planes", f.planes.len(), MAX_PLANES)?;
            for p in &f.planes {
                self.u32(p.offset);
                self.u32(p.stride);
            }
        }
        self.len("video region", l.region.len(), MAX_LAYER_RECTS)?;
        for r in &l.region {
            self.rect(*r);
        }
        Ok(())
    }

    fn pointer_image(&mut self, p: &PointerImage) -> Result<(), EncodeError> {
        let side = p.size.width.max(p.size.height) as usize;
        if side > MAX_POINTER_SIDE as usize {
            return Err(EncodeError {
                what: "pointer image",
                len: side,
                max: MAX_POINTER_SIDE as usize,
            });
        }
        self.size(p.size);
        self.u32(p.hotspot.0);
        self.u32(p.hotspot.1);
        let max = (MAX_POINTER_SIDE * MAX_POINTER_SIDE * 4) as usize;
        self.bytes("pointer image", &p.bgra, max)
    }

    fn reason(&mut self, r: &DisconnectReason) -> Result<(), EncodeError> {
        match r {
            DisconnectReason::Local => self.u8(0),
            DisconnectReason::Remote(m) => {
                self.u8(1);
                self.str("reason", m)?;
            }
            DisconnectReason::AuthenticationFailed => self.u8(2),
            DisconnectReason::CertificateRejected => self.u8(3),
            DisconnectReason::Network(m) => {
                self.u8(4);
                self.str("reason", m)?;
            }
            DisconnectReason::Protocol(m) => {
                self.u8(5);
                self.str("reason", m)?;
            }
        }
        Ok(())
    }
}

fn clip_format_code(f: ClipFormat) -> u8 {
    match f {
        ClipFormat::Text => 0,
        ClipFormat::Html => 1,
        ClipFormat::Png => 2,
        ClipFormat::Dib => 3,
        ClipFormat::Files => 4,
    }
}

impl ToHelper {
    /// Append this message's frame to `out`. On an error `out` is as it was, and the
    /// bytes of the partly written frame (which may hold a password) are zeroed first.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let start = out.len();
        let r = self
            .encode_inner(out)
            .and_then(|()| check_body(Direction::ToHelper, out, start));
        if r.is_err() {
            out[start..].zeroize();
            out.truncate(start);
        }
        r
    }

    fn encode_inner(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        use EngineCommand as C;
        let tag = match self {
            Self::Start(_) => to::START,
            Self::Command(c) => match c {
                C::Layout(_) => to::LAYOUT,
                C::LayoutMonitors(_) => to::LAYOUT_MONITORS,
                C::Input(_) => to::INPUT,
                C::CtrlAltDel => to::CTRL_ALT_DEL,
                C::ClipboardLocalFormats(_) => to::CLIPBOARD_LOCAL_FORMATS,
                C::ClipboardRequest(_) => to::CLIPBOARD_REQUEST,
                C::ClipboardReply { .. } => to::CLIPBOARD_REPLY,
                C::ClipboardFileRequest { .. } => to::CLIPBOARD_FILE_REQUEST,
                C::ClipboardFileReply { .. } => to::CLIPBOARD_FILE_REPLY,
                C::VideoUnsupported => to::VIDEO_UNSUPPORTED,
                C::Disconnect => to::DISCONNECT,
            },
            Self::AuthReply { .. } => to::AUTH_REPLY,
            Self::CertReply { .. } => to::CERT_REPLY,
            Self::GatewayReply { .. } => to::GATEWAY_REPLY,
            Self::VideoRelease { .. } => to::VIDEO_RELEASE,
        };
        let mut w = Writer::new(out, tag);
        match self {
            Self::Start(s) => {
                w.u32(s.protocol);
                w.str("build", &s.build)?;
                w.path("configuration folder", &s.config_dir)?;
                w.config(&s.config)?;
            }
            Self::Command(c) => match c {
                C::Layout(r) => w.desktop_request(*r),
                C::LayoutMonitors(m) => w.monitors(m)?,
                C::Input(ev) => w.input(*ev),
                C::CtrlAltDel | C::VideoUnsupported | C::Disconnect => {}
                C::ClipboardLocalFormats(f) => w.clip_formats(f)?,
                C::ClipboardRequest(f) => w.u8(clip_format_code(*f)),
                C::ClipboardReply { format, data } => {
                    w.u8(clip_format_code(*format));
                    w.opt_bytes("clipboard data", data.as_deref())?;
                }
                C::ClipboardFileRequest {
                    stream_id,
                    index,
                    range,
                } => {
                    w.u32(*stream_id);
                    w.u32(*index);
                    w.file_range(*range);
                }
                C::ClipboardFileReply { read, data } => {
                    w.u64(*read);
                    w.opt_bytes("file data", data.as_deref())?;
                }
            },
            Self::AuthReply { id, credentials } => {
                w.u32(*id);
                w.bool(credentials.is_some());
                if let Some(c) = credentials {
                    w.str("user name", &c.username)?;
                    w.opt_str("domain", c.domain.as_deref())?;
                    w.secret("password", &c.password)?;
                }
            }
            Self::CertReply { id, decision } => {
                w.u32(*id);
                w.u8(match decision {
                    CertDecision::Reject => 0,
                    CertDecision::AcceptOnce => 1,
                    CertDecision::AcceptAndRemember => 2,
                });
            }
            Self::GatewayReply { id, accept } => {
                w.u32(*id);
                w.bool(*accept);
            }
            Self::VideoRelease { id } => w.u64(*id),
        }
        w.finish();
        Ok(())
    }
}

impl FromHelper<'_> {
    /// Append this message's frame to `out`. On an error `out` is as it was.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let start = out.len();
        let r = self
            .encode_inner(out)
            .and_then(|()| check_body(Direction::FromHelper, out, start));
        if r.is_err() {
            out.truncate(start);
        }
        r
    }

    fn encode_inner(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let tag = match self {
            Self::Started { .. } => from::STARTED,
            Self::Progress(_) => from::PROGRESS,
            Self::Connected { .. } => from::CONNECTED,
            Self::Pixels { .. } => from::PIXELS,
            Self::FrameUpdate { .. } => from::FRAME_UPDATE,
            Self::VideoReset => from::VIDEO_RESET,
            Self::DesktopResized(_) => from::DESKTOP_RESIZED,
            Self::Pointer(PointerEvent::Image(_)) => from::POINTER_IMAGE,
            Self::Pointer(PointerEvent::Hidden) => from::POINTER_HIDDEN,
            Self::Pointer(PointerEvent::Default) => from::POINTER_DEFAULT,
            Self::PointerPosition { .. } => from::POINTER_POSITION,
            Self::AuthRequired { .. } => from::AUTH_REQUIRED,
            Self::CertificatePrompt { .. } => from::CERTIFICATE_PROMPT,
            Self::GatewayMessage { .. } => from::GATEWAY_MESSAGE,
            Self::Notice(_) => from::NOTICE,
            Self::Redirecting { .. } => from::REDIRECTING,
            Self::ResizeAvailable => from::RESIZE_AVAILABLE,
            Self::ClipboardRemoteFormats(_) => from::CLIPBOARD_REMOTE_FORMATS,
            Self::ClipboardRemoteData { .. } => from::CLIPBOARD_REMOTE_DATA,
            Self::ClipboardDataRequest(_) => from::CLIPBOARD_DATA_REQUEST,
            Self::ClipboardFileRequest { .. } => from::CLIPBOARD_FILE_REQUEST,
            Self::ClipboardFileData { .. } => from::CLIPBOARD_FILE_DATA,
            Self::Disconnected(_) => from::DISCONNECTED,
        };
        let mut w = Writer::new(out, tag);
        match self {
            Self::Started {
                protocol,
                build,
                result,
            } => {
                w.u32(*protocol);
                w.str("build", build)?;
                match result {
                    Ok(()) => w.u8(0),
                    Err(EngineError::Config(m)) => {
                        w.u8(1);
                        w.str("error", m)?;
                    }
                    Err(EngineError::Init(m)) => {
                        w.u8(2);
                        w.str("error", m)?;
                    }
                }
            }
            Self::Progress(s) => w.u8(match s {
                ConnectStage::Contacting => 0,
                ConnectStage::Authenticating => 1,
                ConnectStage::Configuring => 2,
            }),
            Self::Connected { desktop, scale } => {
                w.size(*desktop);
                w.scale(*scale);
            }
            Self::Pixels { frame, rect, data } => {
                w.size(*frame);
                w.rect(*rect);
                // The rest of the body; its length is the rectangle's.
                if data.len() > MAX_PIXEL_BYTES {
                    return Err(EncodeError {
                        what: "pixels",
                        len: data.len(),
                        max: MAX_PIXEL_BYTES,
                    });
                }
                w.out.extend_from_slice(data);
            }
            Self::FrameUpdate { damage, video } => {
                w.len("damage", damage.len(), MAX_DAMAGE_RECTS)?;
                for r in damage {
                    w.rect(*r);
                }
                w.len("video layers", video.len(), MAX_VIDEO_LAYERS)?;
                for l in video {
                    w.video_layer(l)?;
                }
            }
            Self::VideoReset | Self::ResizeAvailable => {}
            Self::Pointer(PointerEvent::Hidden | PointerEvent::Default) => {}
            Self::DesktopResized(s) => w.size(*s),
            Self::Pointer(PointerEvent::Image(p)) => w.pointer_image(p)?,
            Self::PointerPosition { x, y } => {
                w.u32(*x);
                w.u32(*y);
            }
            Self::AuthRequired {
                id,
                kind,
                host,
                username,
                domain,
                unprotected,
            } => {
                w.u32(*id);
                w.u8(match kind {
                    AuthKind::Server => 0,
                    AuthKind::Gateway => 1,
                });
                w.str("host", host)?;
                w.opt_str("user name", username.as_deref())?;
                w.opt_str("domain", domain.as_deref())?;
                w.bool(*unprotected);
            }
            Self::CertificatePrompt {
                id,
                info,
                previous_fingerprint,
            } => {
                w.u32(*id);
                w.str("host", &info.host)?;
                w.u16(info.port);
                w.str("subject", &info.subject)?;
                w.str("issuer", &info.issuer)?;
                w.str("fingerprint", &info.fingerprint_sha256)?;
                w.opt_str("previous fingerprint", previous_fingerprint.as_deref())?;
            }
            Self::GatewayMessage {
                id,
                kind,
                gateway,
                text,
                display_required,
                consent_required,
            } => {
                w.u32(*id);
                w.u8(match kind {
                    GatewayMessageKind::Consent => 0,
                    GatewayMessageKind::Service => 1,
                });
                w.str("RD Gateway", gateway)?;
                w.str("message", text)?;
                w.bool(*display_required);
                w.bool(*consent_required);
            }
            Self::Notice(t) => w.str("notice", t)?,
            Self::Redirecting { target } => w.str("redirection target", target)?,
            Self::ClipboardRemoteFormats(f) => w.clip_formats(f)?,
            Self::ClipboardRemoteData { format, data } => {
                w.u8(clip_format_code(*format));
                w.opt_bytes("clipboard data", data.as_deref())?;
            }
            Self::ClipboardDataRequest(f) => w.u8(clip_format_code(*f)),
            Self::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            } => {
                w.u64(*read);
                w.u32(*stream_id);
                w.u32(*index);
                w.file_range(*range);
            }
            Self::ClipboardFileData { stream_id, data } => {
                w.u32(*stream_id);
                w.opt_bytes("file data", data.as_deref())?;
            }
            Self::Disconnected(r) => w.reason(r)?,
        }
        w.finish();
        Ok(())
    }
}

/// Whether the frame written at `out[start..]` is within its type's cap: each field
/// is within its own limit, but together they can be over it (a thousand shared folders
/// with long paths), and the reader would refuse the frame.
fn check_body(dir: Direction, out: &[u8], start: usize) -> Result<(), EncodeError> {
    let len = out.len() - start - HEADER;
    // Every type the encoders write has a cap.
    let max = body_cap(dir, out[start + 4]).unwrap_or(0);
    if len > max {
        return Err(EncodeError {
            what: "the message",
            len,
            max,
        });
    }
    Ok(())
}

/// The header of a [`FromHelper::Pixels`] frame whose `data` is `len` bytes, for
/// sending the pixels from another buffer without copying them into the frame.
pub fn pixels_header(frame: Size, rect: Rect, len: usize) -> [u8; HEADER + 24] {
    let mut h = [0u8; HEADER + 24];
    h[..4].copy_from_slice(&((24 + len) as u32).to_le_bytes());
    h[4] = from::PIXELS;
    for (i, v) in [
        frame.width,
        frame.height,
        rect.x,
        rect.y,
        rect.width,
        rect.height,
    ]
    .into_iter()
    .enumerate()
    {
        h[HEADER + i * 4..][..4].copy_from_slice(&v.to_le_bytes());
    }
    h
}

// ---- reading -------------------------------------------------------------------------

/// Reads a message body; every read is bounds-checked.
struct Reader<'a> {
    buf: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::Invalid("boolean")),
        }
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn i16(&mut self) -> Result<i16, DecodeError> {
        Ok(i16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    /// A length prefix, at most `max`. A count of items is also bounded by what's
    /// left: each item takes at least `min_item` bytes, so a list can't claim more
    /// items than the frame holds.
    fn len(
        &mut self,
        what: &'static str,
        max: usize,
        min_item: usize,
    ) -> Result<usize, DecodeError> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(DecodeError::Limit { what, len, max });
        }
        if len.saturating_mul(min_item) > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        Ok(len)
    }

    fn bytes(&mut self, what: &'static str, max: usize) -> Result<&'a [u8], DecodeError> {
        let len = self.len(what, max, 1)?;
        self.take(len)
    }

    fn str(&mut self, what: &'static str) -> Result<String, DecodeError> {
        let b = self.bytes(what, MAX_STR)?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| DecodeError::Invalid(what))
    }

    fn opt<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, DecodeError>,
    ) -> Result<Option<T>, DecodeError> {
        if self.bool()? {
            f(self).map(Some)
        } else {
            Ok(None)
        }
    }

    fn opt_str(&mut self, what: &'static str) -> Result<Option<String>, DecodeError> {
        self.opt(|r| r.str(what))
    }

    fn secret(&mut self, what: &'static str) -> Result<SecretString, DecodeError> {
        self.str(what).map(SecretString::from)
    }

    fn path(&mut self, what: &'static str) -> Result<PathBuf, DecodeError> {
        let b = self.bytes(what, MAX_PATH)?;
        #[cfg(unix)]
        return Ok(PathBuf::from(
            <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b),
        ));
        #[cfg(not(unix))]
        return std::str::from_utf8(b)
            .map(PathBuf::from)
            .map_err(|_| DecodeError::Invalid(what));
    }

    fn size(&mut self) -> Result<Size, DecodeError> {
        Ok(Size::new(self.u32()?, self.u32()?))
    }

    /// A rectangle whose right and bottom edges fit in a `u32`.
    fn rect(&mut self) -> Result<Rect, DecodeError> {
        let r = Rect::new(self.u32()?, self.u32()?, self.u32()?, self.u32()?);
        if r.x.checked_add(r.width).is_none() || r.y.checked_add(r.height).is_none() {
            return Err(DecodeError::Invalid("rectangle"));
        }
        Ok(r)
    }

    fn video_layer(&mut self) -> Result<VideoLayer, DecodeError> {
        let surface = self.u16()?;
        let origin = (self.u32()?, self.u32()?);
        let frame = self.opt(|r| {
            let (id, width, height) = (r.u64()?, r.u32()?, r.u32()?);
            let (fourcc, modifier) = (r.u32()?, r.u64()?);
            let n = r.len("video frame planes", MAX_PLANES, 8)?;
            if n == 0 {
                return Err(DecodeError::Invalid("video frame without planes"));
            }
            let planes = (0..n)
                .map(|_| {
                    Ok(VideoPlane {
                        offset: r.u32()?,
                        stride: r.u32()?,
                    })
                })
                .collect::<Result<_, _>>()?;
            Ok(VideoFrame {
                id,
                width,
                height,
                fourcc,
                modifier,
                planes,
            })
        })?;
        let n = self.len("video region", MAX_LAYER_RECTS, 16)?;
        let region = (0..n).map(|_| self.rect()).collect::<Result<_, _>>()?;
        Ok(VideoLayer {
            surface,
            origin,
            frame,
            region,
        })
    }

    fn scale(&mut self) -> Result<ScaleFactors, DecodeError> {
        Ok(ScaleFactors {
            desktop: self.u32()?,
            device: self.u32()?,
        })
    }

    fn desktop_request(&mut self) -> Result<DesktopRequest, DecodeError> {
        Ok(DesktopRequest {
            size: self.size()?,
            scale: self.scale()?,
        })
    }

    fn monitors(&mut self) -> Result<Vec<RemoteMonitor>, DecodeError> {
        let n = self.len("monitor layout", MAX_MONITORS, 25)?;
        (0..n)
            .map(|_| {
                Ok(RemoteMonitor {
                    x: self.i32()?,
                    y: self.i32()?,
                    size: self.size()?,
                    scale: self.scale()?,
                    primary: self.bool()?,
                })
            })
            .collect()
    }

    fn clip_format(&mut self) -> Result<ClipFormat, DecodeError> {
        Ok(match self.u8()? {
            0 => ClipFormat::Text,
            1 => ClipFormat::Html,
            2 => ClipFormat::Png,
            3 => ClipFormat::Dib,
            4 => ClipFormat::Files,
            _ => return Err(DecodeError::Invalid("clipboard format")),
        })
    }

    fn clip_formats(&mut self) -> Result<Vec<ClipFormat>, DecodeError> {
        let n = self.len("clipboard format list", MAX_CLIP_FORMATS, 1)?;
        (0..n).map(|_| self.clip_format()).collect()
    }

    fn clip_data(&mut self, what: &'static str) -> Result<Option<Vec<u8>>, DecodeError> {
        self.opt(|r| r.bytes(what, MAX_CLIP_BYTES).map(<[u8]>::to_vec))
    }

    fn file_range(&mut self) -> Result<FileRange, DecodeError> {
        Ok(match self.u8()? {
            0 => FileRange::Size,
            1 => FileRange::Bytes {
                offset: self.u64()?,
                len: self.u32()?,
            },
            _ => return Err(DecodeError::Invalid("file range")),
        })
    }

    fn input(&mut self) -> Result<InputEvent, DecodeError> {
        Ok(match self.u8()? {
            0 => InputEvent::Key {
                scancode: self.u8()?,
                extended: self.bool()?,
                down: self.bool()?,
            },
            1 => InputEvent::Pause,
            2 => InputEvent::Unicode {
                code_unit: self.u16()?,
                down: self.bool()?,
            },
            3 => InputEvent::MouseMove {
                x: self.u32()?,
                y: self.u32()?,
            },
            4 => InputEvent::MouseButton {
                button: match self.u8()? {
                    0 => MouseButton::Left,
                    1 => MouseButton::Right,
                    2 => MouseButton::Middle,
                    3 => MouseButton::Back,
                    4 => MouseButton::Forward,
                    _ => return Err(DecodeError::Invalid("mouse button")),
                },
                down: self.bool()?,
                x: self.u32()?,
                y: self.u32()?,
            },
            5 => InputEvent::Wheel {
                delta: self.i16()?,
                x: self.u32()?,
                y: self.u32()?,
            },
            6 => InputEvent::HWheel {
                delta: self.i16()?,
                x: self.u32()?,
                y: self.u32()?,
            },
            7 => InputEvent::SyncLocks {
                caps: self.bool()?,
                num: self.bool()?,
                scroll: self.bool()?,
                kana: self.bool()?,
            },
            _ => return Err(DecodeError::Invalid("input event")),
        })
    }

    fn config(&mut self) -> Result<SessionConfig, DecodeError> {
        let host = self.str("host")?;
        let port = self.u16()?;
        let username = self.opt_str("user name")?;
        let domain = self.opt_str("domain")?;
        let password = self.opt(|r| r.secret("password"))?;
        let security = match self.u8()? {
            0 => SecurityMode::Negotiate,
            1 => SecurityMode::Nla,
            2 => SecurityMode::Tls,
            3 => SecurityMode::Rdp,
            _ => return Err(DecodeError::Invalid("security mode")),
        };
        let cert_policy = match self.u8()? {
            0 => CertPolicy::Verify,
            1 => CertPolicy::Ignore,
            _ => return Err(DecodeError::Invalid("certificate policy")),
        };
        let scale_mode = match self.u8()? {
            0 => ScaleMode::MatchLocal,
            1 => ScaleMode::Fixed(self.u32()?),
            2 => ScaleMode::Legacy100,
            _ => return Err(DecodeError::Invalid("scale mode")),
        };
        let fit_mode = match self.u8()? {
            0 => FitMode::Fit,
            1 => FitMode::Scroll,
            _ => return Err(DecodeError::Invalid("fit mode")),
        };
        let clipboard = match self.u8()? {
            0 => ClipboardMode::Both,
            1 => ClipboardMode::ToRemote,
            2 => ClipboardMode::FromRemote,
            3 => ClipboardMode::Off,
            _ => return Err(DecodeError::Invalid("clipboard mode")),
        };
        let audio = match self.u8()? {
            0 => AudioMode::Local,
            1 => AudioMode::Remote,
            2 => AudioMode::Off,
            _ => return Err(DecodeError::Invalid("audio mode")),
        };
        let microphone = self.bool()?;
        let kerberos = self.bool()?;
        let initial = self.desktop_request()?;
        let monitors = self.monitors()?;
        let gateway = self.opt(|r| {
            Ok(GatewayConfig {
                host: r.str("RD Gateway host")?,
                port: r.u16()?,
                username: r.opt_str("RD Gateway user name")?,
                domain: r.opt_str("RD Gateway domain")?,
                password: r.opt(|r| r.secret("RD Gateway password"))?,
                same_credentials: r.bool()?,
            })
        })?;
        let video_decode = match self.u8()? {
            0 => VideoDecode::Auto,
            1 => VideoDecode::Software,
            2 => VideoDecode::Verify,
            _ => return Err(DecodeError::Invalid("video decoding")),
        };
        let n = self.len("shared folders", MAX_DEVICES, 8)?;
        let drives = (0..n)
            .map(|_| {
                Ok(DriveShare {
                    name: self.str("drive name")?,
                    path: self.path("shared folder")?,
                })
            })
            .collect::<Result<_, DecodeError>>()?;
        let smartcards = self.bool()?;
        let printers = self.bool()?;
        let n = self.len("serial ports", MAX_DEVICES, 8)?;
        let serial_ports = (0..n)
            .map(|_| {
                Ok(SerialPort {
                    name: self.str("serial port name")?,
                    path: self.path("serial port")?,
                })
            })
            .collect::<Result<_, DecodeError>>()?;
        let n = self.len("USB devices", MAX_DEVICES, 5)?;
        let usb = (0..n)
            .map(|_| match self.u8()? {
                0 => Ok(UsbSelector::VidPid {
                    vid: self.u16()?,
                    pid: self.u16()?,
                }),
                _ => Err(DecodeError::Invalid("USB selector")),
            })
            .collect::<Result<_, DecodeError>>()?;
        Ok(SessionConfig {
            host,
            port,
            username,
            domain,
            password,
            security,
            cert_policy,
            scale_mode,
            fit_mode,
            clipboard,
            audio,
            microphone,
            kerberos,
            initial,
            monitors,
            gateway,
            video_decode,
            redirections: Redirections {
                drives,
                smartcards,
                printers,
                serial_ports,
                usb,
            },
        })
    }

    fn reason(&mut self) -> Result<DisconnectReason, DecodeError> {
        Ok(match self.u8()? {
            0 => DisconnectReason::Local,
            1 => DisconnectReason::Remote(self.str("reason")?),
            2 => DisconnectReason::AuthenticationFailed,
            3 => DisconnectReason::CertificateRejected,
            4 => DisconnectReason::Network(self.str("reason")?),
            5 => DisconnectReason::Protocol(self.str("reason")?),
            _ => return Err(DecodeError::Invalid("disconnect reason")),
        })
    }

    fn pointer_image(&mut self) -> Result<PointerImage, DecodeError> {
        let size = self.size()?;
        if size.width > MAX_POINTER_SIDE || size.height > MAX_POINTER_SIDE {
            return Err(DecodeError::Invalid("pointer size"));
        }
        let hotspot = (self.u32()?, self.u32()?);
        let max = (MAX_POINTER_SIDE * MAX_POINTER_SIDE * 4) as usize;
        let bgra = self.bytes("pointer image", max)?;
        if bgra.len() != size.width as usize * size.height as usize * 4 {
            return Err(DecodeError::Invalid("pointer image length"));
        }
        Ok(PointerImage {
            size,
            hotspot,
            bgra: Arc::from(bgra),
        })
    }

    fn end(&self) -> Result<(), DecodeError> {
        match self.buf.len() {
            0 => Ok(()),
            n => Err(DecodeError::Trailing(n)),
        }
    }
}

/// The type and body of a whole frame, with the header checked.
fn split(dir: Direction, frame: &[u8]) -> Result<(u8, &[u8]), DecodeError> {
    let header: [u8; HEADER] = frame
        .get(..HEADER)
        .and_then(|h| h.try_into().ok())
        .ok_or(DecodeError::Truncated)?;
    let (tag, len) = parse_header(dir, header)?;
    let body = &frame[HEADER..];
    if body.len() != len {
        return Err(DecodeError::Length);
    }
    Ok((tag, body))
}

/// Decode one whole frame (header included) sent by the UI.
pub fn decode_to_helper(frame: &[u8]) -> Result<ToHelper, DecodeError> {
    let (tag, body) = split(Direction::ToHelper, frame)?;
    let mut r = Reader { buf: body };
    let msg = match tag {
        to::START => ToHelper::Start(Box::new(Start {
            protocol: r.u32()?,
            build: r.str("build")?,
            config_dir: r.path("configuration folder")?,
            config: r.config()?,
        })),
        to::LAYOUT => ToHelper::Command(EngineCommand::Layout(r.desktop_request()?)),
        to::LAYOUT_MONITORS => ToHelper::Command(EngineCommand::LayoutMonitors(r.monitors()?)),
        to::INPUT => ToHelper::Command(EngineCommand::Input(r.input()?)),
        to::CTRL_ALT_DEL => ToHelper::Command(EngineCommand::CtrlAltDel),
        to::CLIPBOARD_LOCAL_FORMATS => {
            ToHelper::Command(EngineCommand::ClipboardLocalFormats(r.clip_formats()?))
        }
        to::CLIPBOARD_REQUEST => {
            ToHelper::Command(EngineCommand::ClipboardRequest(r.clip_format()?))
        }
        to::CLIPBOARD_REPLY => ToHelper::Command(EngineCommand::ClipboardReply {
            format: r.clip_format()?,
            data: r.clip_data("clipboard data")?,
        }),
        to::CLIPBOARD_FILE_REQUEST => ToHelper::Command(EngineCommand::ClipboardFileRequest {
            stream_id: r.u32()?,
            index: r.u32()?,
            range: r.file_range()?,
        }),
        to::CLIPBOARD_FILE_REPLY => ToHelper::Command(EngineCommand::ClipboardFileReply {
            read: r.u64()?,
            data: r.clip_data("file data")?,
        }),
        to::VIDEO_UNSUPPORTED => ToHelper::Command(EngineCommand::VideoUnsupported),
        to::DISCONNECT => ToHelper::Command(EngineCommand::Disconnect),
        to::AUTH_REPLY => ToHelper::AuthReply {
            id: r.u32()?,
            credentials: r.opt(|r| {
                Ok(Credentials {
                    username: r.str("user name")?,
                    domain: r.opt_str("domain")?,
                    password: r.secret("password")?,
                })
            })?,
        },
        to::CERT_REPLY => ToHelper::CertReply {
            id: r.u32()?,
            decision: match r.u8()? {
                0 => CertDecision::Reject,
                1 => CertDecision::AcceptOnce,
                2 => CertDecision::AcceptAndRemember,
                _ => return Err(DecodeError::Invalid("certificate decision")),
            },
        },
        to::GATEWAY_REPLY => ToHelper::GatewayReply {
            id: r.u32()?,
            accept: r.bool()?,
        },
        to::VIDEO_RELEASE => ToHelper::VideoRelease { id: r.u64()? },
        t => return Err(DecodeError::UnknownType(t)),
    };
    r.end()?;
    Ok(msg)
}

/// Decode one whole frame (header included) sent by the helper. Structural checks
/// only: the UI side checks rectangles against its frame.
pub fn decode_from_helper(frame: &[u8]) -> Result<FromHelper<'_>, DecodeError> {
    let (tag, body) = split(Direction::FromHelper, frame)?;
    let mut r = Reader { buf: body };
    let msg = match tag {
        from::STARTED => FromHelper::Started {
            protocol: r.u32()?,
            build: r.str("build")?,
            result: match r.u8()? {
                0 => Ok(()),
                1 => Err(EngineError::Config(r.str("error")?)),
                2 => Err(EngineError::Init(r.str("error")?)),
                _ => return Err(DecodeError::Invalid("connect result")),
            },
        },
        from::PROGRESS => FromHelper::Progress(match r.u8()? {
            0 => ConnectStage::Contacting,
            1 => ConnectStage::Authenticating,
            2 => ConnectStage::Configuring,
            _ => return Err(DecodeError::Invalid("connection stage")),
        }),
        from::CONNECTED => FromHelper::Connected {
            desktop: r.size()?,
            scale: r.scale()?,
        },
        from::PIXELS => {
            let frame = r.size()?;
            let rect = r.rect()?;
            let data = r.take(r.buf.len())?;
            // Exactly the rectangle's rows, computed without overflow (a rectangle
            // can be 2³²-1 on a side, and w × h × 4 then exceeds a u64).
            let want = (u64::from(rect.width) * u64::from(rect.height)).checked_mul(4);
            if want != Some(data.len() as u64) {
                return Err(DecodeError::Invalid("pixel data length"));
            }
            FromHelper::Pixels { frame, rect, data }
        }
        from::FRAME_UPDATE => {
            let n = r.len("damage", MAX_DAMAGE_RECTS, 16)?;
            let damage = (0..n).map(|_| r.rect()).collect::<Result<_, _>>()?;
            // A layer is at least its surface, origin, frame flag and region length.
            let n = r.len("video layers", MAX_VIDEO_LAYERS, 15)?;
            let video = (0..n).map(|_| r.video_layer()).collect::<Result<_, _>>()?;
            FromHelper::FrameUpdate { damage, video }
        }
        from::VIDEO_RESET => FromHelper::VideoReset,
        from::DESKTOP_RESIZED => FromHelper::DesktopResized(r.size()?),
        from::POINTER_IMAGE => FromHelper::Pointer(PointerEvent::Image(r.pointer_image()?)),
        from::POINTER_HIDDEN => FromHelper::Pointer(PointerEvent::Hidden),
        from::POINTER_DEFAULT => FromHelper::Pointer(PointerEvent::Default),
        from::POINTER_POSITION => FromHelper::PointerPosition {
            x: r.u32()?,
            y: r.u32()?,
        },
        from::AUTH_REQUIRED => FromHelper::AuthRequired {
            id: r.u32()?,
            kind: match r.u8()? {
                0 => AuthKind::Server,
                1 => AuthKind::Gateway,
                _ => return Err(DecodeError::Invalid("credential kind")),
            },
            host: r.str("host")?,
            username: r.opt_str("user name")?,
            domain: r.opt_str("domain")?,
            unprotected: r.bool()?,
        },
        from::CERTIFICATE_PROMPT => FromHelper::CertificatePrompt {
            id: r.u32()?,
            info: CertInfo {
                host: r.str("host")?,
                port: r.u16()?,
                subject: r.str("subject")?,
                issuer: r.str("issuer")?,
                fingerprint_sha256: r.str("fingerprint")?,
            },
            previous_fingerprint: r.opt_str("previous fingerprint")?,
        },
        from::GATEWAY_MESSAGE => FromHelper::GatewayMessage {
            id: r.u32()?,
            kind: match r.u8()? {
                0 => GatewayMessageKind::Consent,
                1 => GatewayMessageKind::Service,
                _ => return Err(DecodeError::Invalid("RD Gateway message kind")),
            },
            gateway: r.str("RD Gateway")?,
            text: r.str("message")?,
            display_required: r.bool()?,
            consent_required: r.bool()?,
        },
        from::NOTICE => FromHelper::Notice(r.str("notice")?),
        from::REDIRECTING => FromHelper::Redirecting {
            target: r.str("redirection target")?,
        },
        from::RESIZE_AVAILABLE => FromHelper::ResizeAvailable,
        from::CLIPBOARD_REMOTE_FORMATS => FromHelper::ClipboardRemoteFormats(r.clip_formats()?),
        from::CLIPBOARD_REMOTE_DATA => FromHelper::ClipboardRemoteData {
            format: r.clip_format()?,
            data: r.clip_data("clipboard data")?,
        },
        from::CLIPBOARD_DATA_REQUEST => FromHelper::ClipboardDataRequest(r.clip_format()?),
        from::CLIPBOARD_FILE_REQUEST => FromHelper::ClipboardFileRequest {
            read: r.u64()?,
            stream_id: r.u32()?,
            index: r.u32()?,
            range: r.file_range()?,
        },
        from::CLIPBOARD_FILE_DATA => FromHelper::ClipboardFileData {
            stream_id: r.u32()?,
            data: r.clip_data("file data")?,
        },
        from::DISCONNECTED => FromHelper::Disconnected(r.reason()?),
        t => return Err(DecodeError::UnknownType(t)),
    };
    r.end()?;
    Ok(msg)
}

#[cfg(test)]
mod tests;
