// SPDX-License-Identifier: Apache-2.0
//! The helper's side: run an engine for the UI at the other end of a socket
//! (ADR 0009).
//!
//! Three threads: the engine's own; the main thread, which reads the UI's messages
//! and passes them to the engine; and a sender, which takes the engine's events from
//! an [`EventQueue`] (frame updates merge there while the socket is full) and writes
//! them out. The socket's buffer is the only queue between the processes, so a slow UI
//! gets the latest pixels, not a backlog.
//!
//! Video frames go to the UI as dmabufs, by file descriptor, and the helper keeps each
//! one (the decoder's surface stays reserved) until the UI releases it. A frame that a
//! newer one replaces in the queue before it is sent is dropped there, which releases
//! its surface at once.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::UnixStream as Stream;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use transom_view_core::clipboard::MAX_CLIP_BYTES;
use transom_view_core::config::SessionConfig;
use transom_view_core::engine::{
    CertDecision, Credentials, DisconnectReason, EngineError, EngineEvent, EventQueue, Finished,
    PointerEvent, RdpEngine, Rect, SharedFrame, coalesce_damage,
};
use transom_view_core::video::{DmabufFrame, MAX_LAYER_RECTS, VideoUpdate};

use crate::io::{FrameReader, ReadError, write_all_parts};
#[cfg(windows)]
use crate::pipe::Stream;
#[cfg(unix)]
use crate::wire::VideoPlane;
use crate::wire::{
    self, BUILD, DecodeError, Direction, FromHelper, MAX_CLIP_FORMATS, MAX_PIXEL_BYTES, MAX_PLANES,
    MAX_POINTER_SIDE, MAX_STR, MAX_VIDEO_LAYERS, PROTOCOL, Start, ToHelper, VideoFrame, VideoLayer,
};

/// The video frames the UI holds, by id, until it releases them.
type Held = Arc<Mutex<HashMap<u64, Arc<DmabufFrame>>>>;

/// How long the engine gets to stop after the UI is gone.
const ENGINE_STOP: Duration = Duration::from_secs(30);
/// How long the last events get to reach the UI once the engine has stopped.
const SEND_LAST: Duration = Duration::from_secs(5);

/// Why the first message wasn't a session to start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("the UI closed the connection before starting a session")]
    Closed,
    #[error(transparent)]
    Read(#[from] ReadError),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error("the first message wasn't a session to start")]
    NotStart,
    #[error(
        "the UI is version {build} (protocol {protocol}); this helper is {BUILD} (protocol {PROTOCOL})"
    )]
    Version { protocol: u32, build: String },
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// The helper's end of the connection to the UI.
#[derive(Debug)]
pub struct Connection {
    out: Stream,
    reader: FrameReader<Stream>,
}

impl Connection {
    pub fn new(sock: Stream) -> io::Result<Self> {
        Ok(Self {
            out: sock.try_clone()?,
            reader: FrameReader::new(sock, Direction::ToHelper),
        })
    }

    /// The descriptors of the connection (it holds the socket twice, to read and to
    /// write), for a sandbox that closes all others.
    #[cfg(unix)]
    pub fn socket_fds(&self) -> [RawFd; 2] {
        [self.reader.get_ref().as_raw_fd(), self.out.as_raw_fd()]
    }

    /// Read the first message, which must start a session, from a UI of the same
    /// build. A UI of another build is told why before the error is returned.
    pub fn read_start(&mut self) -> Result<Start, StartError> {
        let frame = self.reader.read_frame()?.ok_or(StartError::Closed)?;
        let msg = wire::decode_to_helper(frame);
        self.reader.wipe();
        let start = match msg? {
            ToHelper::Start(s) => *s,
            _ => return Err(StartError::NotStart),
        };
        if start.protocol != PROTOCOL || start.build != BUILD {
            let err = StartError::Version {
                protocol: start.protocol,
                build: start.build.clone(),
            };
            self.started(Err(EngineError::Init(err.to_string())))?;
            return Err(err);
        }
        Ok(start)
    }

    /// Tell the UI how starting the session went (the first message it reads).
    fn started(&mut self, result: Result<(), EngineError>) -> io::Result<()> {
        let mut buf = Vec::new();
        FromHelper::Started {
            protocol: PROTOCOL,
            build: BUILD.into(),
            result: result.map_err(|e| match e {
                EngineError::Config(m) => EngineError::Config(clamp(m)),
                EngineError::Init(m) => EngineError::Init(clamp(m)),
            }),
        }
        .encode(&mut buf)
        .map_err(io::Error::other)?;
        self.out.write_all(&buf)
    }

    /// Don't start the session: tell the UI why (it is `connect`'s error there).
    pub fn refuse(mut self, why: EngineError) -> io::Result<()> {
        tracing::warn!("not starting the session: {why}");
        self.started(Err(why))
    }

    /// Run the session: connect with `engine`, report the result, then pass commands
    /// and events until the engine ends or the UI goes away. Returns once the engine
    /// thread has finished, `Ok(true)`, or [`ENGINE_STOP`] passed without it, `Ok(false)`:
    /// the process may exit only then.
    pub fn run(mut self, engine: &dyn RdpEngine, config: SessionConfig) -> io::Result<bool> {
        let outbox = Arc::new(Outbox::default());
        let sink = outbox.clone();
        let handle = match engine.connect(config, Box::new(move |ev| sink.push(ev))) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("the engine didn't start: {e}");
                return self.started(Err(e)).map(|()| true);
            }
        };
        let finished = handle.finished();
        self.started(Ok(()))?;

        let pending = Arc::new(Mutex::new(Pending::default()));
        let held = Held::default();
        let mut sender = Sender {
            out: self.out.try_clone()?,
            pending: pending.clone(),
            frame: None,
            buf: Vec::new(),
            pixels: Vec::new(),
            held: held.clone(),
            last_frame: 0,
        };
        // An engine thread can end without a Disconnected (a panic): the sender then
        // ends the session once it has sent what was queued.
        let (ended, watched) = (outbox.clone(), finished.clone());
        thread::Builder::new()
            .name("transom-ipc-done".into())
            .spawn(move || {
                while !watched.wait(Duration::from_secs(3600)) {}
                ended.engine_ended();
            })?;
        let (events, done) = (outbox.clone(), finished.clone());
        let sent = Finished::new();
        let guard = sent.guard();
        let sending = thread::Builder::new()
            .name("transom-ipc-send".into())
            .spawn(move || {
                let _guard = guard;
                sender.run(&events, &done)
            })?;

        loop {
            let frame = match self.reader.read_frame() {
                Ok(Some(f)) => f,
                Ok(None) => {
                    tracing::debug!("the UI closed the connection");
                    break;
                }
                Err(e) => {
                    tracing::warn!("reading from the UI: {e}");
                    break;
                }
            };
            let msg = wire::decode_to_helper(frame);
            // A message that doesn't decode may still hold a password: wipe it too.
            if msg.as_ref().map_or(true, ToHelper::is_secret) {
                self.reader.wipe();
            }
            match msg {
                Ok(ToHelper::Command(cmd)) => {
                    handle.send(cmd);
                }
                Ok(ToHelper::AuthReply { id, credentials }) => pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .auth(id, credentials),
                Ok(ToHelper::CertReply { id, decision }) => pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cert(id, decision),
                Ok(ToHelper::GatewayReply { id, accept }) => pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .gateway(id, accept),
                Ok(ToHelper::VideoRelease { id }) => {
                    // An id the UI doesn't hold (released already) changes nothing.
                    let frame = held.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                    drop(frame);
                }
                Ok(ToHelper::Start(_)) => {
                    tracing::warn!("a second session start from the UI; ending");
                    break;
                }
                Err(e) => {
                    tracing::warn!("an invalid message from the UI: {e}");
                    break;
                }
            }
        }
        // Answers still waiting are cancellations now.
        pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        // Disconnects (and aborts a connection attempt) unless the engine has ended.
        drop(handle);
        let stopped = finished.wait(ENGINE_STOP);
        if !stopped {
            tracing::error!("the engine didn't stop within {} s", ENGINE_STOP.as_secs());
        }
        // What the engine said last (its Disconnected, usually) goes out before the
        // process exits; unless the UI has stopped reading and the sender is stuck.
        outbox.close();
        if !sent.wait(SEND_LAST) {
            tracing::warn!("the UI isn't reading; dropping what's left to send");
            let _ = self.out.shutdown(Shutdown::Both);
        }
        let _ = sending.join();
        Ok(stopped)
    }
}

/// Engine events waiting for the sender, merged as the in-process queue merges them.
#[derive(Debug, Default)]
struct Outbox {
    state: Mutex<OutboxState>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct OutboxState {
    events: EventQueue,
    /// The session is over: nothing more will be queued.
    closed: bool,
    /// The engine's thread has ended (it queues nothing more either).
    ended: bool,
}

impl Outbox {
    fn push(&self, ev: EngineEvent) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.events.push(ev);
        self.ready.notify_one();
    }

    fn close(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.ready.notify_one();
    }

    fn engine_ended(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).ended = true;
        self.ready.notify_one();
    }

    fn has_ended(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).ended
    }

    /// Everything queued, waiting for something; `None` once closed, or the engine has
    /// ended, and nothing is left.
    fn take(&self) -> Option<std::collections::VecDeque<EngineEvent>> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while s.events.is_empty() && !s.closed && !s.ended {
            s = self.ready.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        (!s.events.is_empty()).then(|| s.events.take())
    }
}

/// The engine's prompts waiting for the UI's answer, by request id.
#[derive(Debug, Default)]
struct Pending {
    next: u32,
    auth: HashMap<u32, SyncSender<Option<Credentials>>>,
    cert: HashMap<u32, SyncSender<CertDecision>>,
    gateway: HashMap<u32, SyncSender<bool>>,
}

impl Pending {
    fn id(&mut self) -> u32 {
        self.next = self.next.wrapping_add(1);
        self.next
    }

    // An answer to an id that isn't waiting (answered, or of another kind) is
    // ignored. Answers never block: each channel holds one.
    fn auth(&mut self, id: u32, c: Option<Credentials>) {
        if let Some(tx) = self.auth.remove(&id) {
            let _ = tx.try_send(c);
        }
    }

    fn cert(&mut self, id: u32, d: CertDecision) {
        if let Some(tx) = self.cert.remove(&id) {
            let _ = tx.try_send(d);
        }
    }

    fn gateway(&mut self, id: u32, accept: bool) {
        if let Some(tx) = self.gateway.remove(&id) {
            let _ = tx.try_send(accept);
        }
    }

    /// Drop every waiting reply: the engine reads that as cancel, reject or decline.
    fn forget(&mut self, id: u32) {
        self.auth.remove(&id);
        self.cert.remove(&id);
        self.gateway.remove(&id);
    }

    fn clear(&mut self) {
        self.auth.clear();
        self.cert.clear();
        self.gateway.clear();
    }
}

/// Writes the engine's events to the UI.
struct Sender {
    out: Stream,
    pending: Arc<Mutex<Pending>>,
    /// The engine's framebuffer (from `Connected`), read when an update is sent.
    frame: Option<SharedFrame>,
    buf: Vec<u8>,
    pixels: Vec<u8>,
    held: Held,
    /// The id of the last video frame sent.
    last_frame: u64,
}

impl Sender {
    fn run(&mut self, outbox: &Outbox, finished: &Finished) {
        while let Some(events) = outbox.take() {
            for ev in events {
                let last = matches!(ev, EngineEvent::Disconnected(_));
                if let Err(e) = self.send(ev) {
                    tracing::debug!("writing to the UI: {e}");
                    // The UI is gone: stop the session (the main thread reads EOF too).
                    let _ = self.out.shutdown(Shutdown::Both);
                    return;
                }
                if last {
                    // The engine ended the session; once its thread is done, end the
                    // main thread's read so the process can exit.
                    finished.wait(ENGINE_STOP);
                    let _ = self.out.shutdown(Shutdown::Read);
                }
            }
        }
        if outbox.has_ended() {
            // The engine's thread ended, with or without a Disconnected: end the main
            // thread's read, so the session ends and the UI sees the helper go.
            let _ = self.out.shutdown(Shutdown::Read);
        }
    }

    fn register(&self, add: impl FnOnce(&mut Pending, u32)) -> u32 {
        let mut p = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let id = p.id();
        add(&mut p, id);
        id
    }

    fn send(&mut self, ev: EngineEvent) -> io::Result<()> {
        let mut prompt = None;
        let msg = match ev {
            EngineEvent::Progress(s) => FromHelper::Progress(s),
            EngineEvent::Connected {
                desktop,
                scale,
                frame,
            } => {
                self.frame = Some(frame);
                FromHelper::Connected { desktop, scale }
            }
            EngineEvent::FrameUpdate { damage, video } => return self.send_frame(damage, video),
            EngineEvent::VideoReset => FromHelper::VideoReset,
            EngineEvent::DesktopResized(s) => FromHelper::DesktopResized(s),
            EngineEvent::Pointer(PointerEvent::Image(p))
                if p.size.width.max(p.size.height) > MAX_POINTER_SIDE
                    || p.bgra.len() != p.size.width as usize * p.size.height as usize * 4 =>
            {
                tracing::debug!(?p.size, "pointer image too large to pass on; default pointer");
                FromHelper::Pointer(PointerEvent::Default)
            }
            EngineEvent::Pointer(p) => FromHelper::Pointer(p),
            EngineEvent::PointerPosition { x, y } => FromHelper::PointerPosition { x, y },
            EngineEvent::AuthRequired(r) => {
                let id = self.register(|p, id| {
                    p.auth.insert(id, r.reply);
                });
                prompt = Some(id);
                FromHelper::AuthRequired {
                    id,
                    kind: r.kind,
                    host: clamp(r.host),
                    username: r.username.map(clamp),
                    domain: r.domain.map(clamp),
                    unprotected: r.unprotected,
                }
            }
            EngineEvent::CertificatePrompt(c) => {
                let id = self.register(|p, id| {
                    p.cert.insert(id, c.reply);
                });
                prompt = Some(id);
                let mut info = c.info;
                info.host = clamp(info.host);
                info.subject = clamp(info.subject);
                info.issuer = clamp(info.issuer);
                info.fingerprint_sha256 = clamp(info.fingerprint_sha256);
                FromHelper::CertificatePrompt {
                    id,
                    info,
                    previous_fingerprint: c.previous_fingerprint.map(clamp),
                }
            }
            EngineEvent::GatewayMessage(m) => {
                let id = self.register(|p, id| {
                    p.gateway.insert(id, m.reply);
                });
                prompt = Some(id);
                FromHelper::GatewayMessage {
                    id,
                    kind: m.kind,
                    gateway: clamp(m.gateway),
                    text: clamp(m.text),
                    display_required: m.display_required,
                    consent_required: m.consent_required,
                }
            }
            EngineEvent::Notice(t) => FromHelper::Notice(clamp(t)),
            EngineEvent::Redirecting { target } => FromHelper::Redirecting {
                target: clamp(target),
            },
            EngineEvent::ResizeAvailable => FromHelper::ResizeAvailable,
            EngineEvent::ClipboardRemoteFormats(mut f) => {
                // The kinds, once each (there are fewer kinds than the limit).
                let mut seen = Vec::with_capacity(f.len().min(MAX_CLIP_FORMATS));
                f.retain(|x| {
                    !seen.contains(x) && {
                        seen.push(*x);
                        true
                    }
                });
                f.truncate(MAX_CLIP_FORMATS);
                FromHelper::ClipboardRemoteFormats(f)
            }
            EngineEvent::ClipboardRemoteData { format, data } => FromHelper::ClipboardRemoteData {
                format,
                data: data.filter(|d| d.len() <= MAX_CLIP_BYTES),
            },
            EngineEvent::ClipboardDataRequest(f) => FromHelper::ClipboardDataRequest(f),
            EngineEvent::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            } => FromHelper::ClipboardFileRequest {
                read,
                stream_id,
                index,
                range,
            },
            EngineEvent::ClipboardFileData { stream_id, data } => FromHelper::ClipboardFileData {
                stream_id,
                data: data.filter(|d| d.len() <= MAX_CLIP_BYTES),
            },
            EngineEvent::Disconnected(r) => FromHelper::Disconnected(match r {
                DisconnectReason::Remote(m) => DisconnectReason::Remote(clamp(m)),
                DisconnectReason::Network(m) => DisconnectReason::Network(clamp(m)),
                DisconnectReason::Protocol(m) => DisconnectReason::Protocol(clamp(m)),
                r => r,
            }),
        };
        self.buf.clear();
        if let Err(e) = msg.encode(&mut self.buf) {
            // Can't happen for what's clamped above; don't leave a prompt waiting.
            tracing::warn!("not passed to the UI: {e}");
            if let Some(id) = prompt {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .forget(id);
            }
            return Ok(());
        }
        self.out.write_all(&self.buf)
    }

    /// Send the current pixels of `damage` (clipped to the frame), in bands of at most
    /// [`MAX_PIXEL_BYTES`], then the update itself: with `video`, as several updates
    /// of at most [`MAX_VIDEO_LAYERS`] layers each if it has more, the damage in the
    /// last. The frame is locked only to copy the pixels out, never while writing.
    fn send_frame(&mut self, damage: Vec<Rect>, video: Vec<VideoUpdate>) -> io::Result<()> {
        let Some(frame) = &self.frame else {
            return Ok(()); // no framebuffer yet: nothing to show
        };
        let (size, rects) = {
            let f = frame.lock();
            let rects: Vec<Rect> = coalesce_damage(damage)
                .into_iter()
                .filter_map(|r| r.clip(f.size))
                .collect();
            self.pixels.clear();
            for r in &rects {
                let row = r.width as usize * 4;
                for y in r.y..r.y + r.height {
                    let at = y as usize * f.stride + r.x as usize * 4;
                    self.pixels.extend_from_slice(&f.pixels[at..at + row]);
                }
            }
            (f.size, rects)
        };
        let mut at = 0;
        for r in &rects {
            let row = r.width as usize * 4;
            let band = (MAX_PIXEL_BYTES / row).max(1) as u32;
            let mut y = 0;
            while y < r.height {
                let h = band.min(r.height - y);
                let len = row * h as usize;
                let part = Rect::new(r.x, r.y + y, r.width, h);
                let header = wire::pixels_header(size, part, len);
                write_all_parts(&mut self.out, &[&header, &self.pixels[at..at + len]])?;
                at += len;
                y += h;
            }
        }
        let mut damage = rects;
        let mut layers: Vec<(VideoLayer, Option<Arc<DmabufFrame>>)> =
            video.into_iter().map(|u| self.describe(u)).collect();
        loop {
            let rest = layers.split_off(layers.len().min(MAX_VIDEO_LAYERS));
            let (video, frames): (Vec<_>, Vec<_>) =
                std::mem::replace(&mut layers, rest).into_iter().unzip();
            let frames: Vec<Arc<DmabufFrame>> = frames.into_iter().flatten().collect();
            let last = layers.is_empty();
            self.buf.clear();
            FromHelper::FrameUpdate {
                damage: if last {
                    std::mem::take(&mut damage)
                } else {
                    Vec::new()
                },
                video,
            }
            .encode(&mut self.buf)
            .map_err(io::Error::other)?;
            #[cfg(unix)]
            {
                let fds: Vec<BorrowedFd<'_>> = frames
                    .iter()
                    .flat_map(|f| f.planes.iter().map(|p| p.fd.as_fd()))
                    .collect();
                send_with_fds(&mut self.out, &self.buf, &fds)?;
            }
            // No video frames on Windows (`DmabufFrame` has no values there), so no
            // descriptors to pass: the pipes carry bytes alone.
            #[cfg(windows)]
            {
                if let Some(f) = frames.first() {
                    match **f {}
                }
                self.out.write_all(&self.buf)?;
            }
            if last {
                return Ok(());
            }
        }
    }

    /// A video layer's change as it crosses, with its frame (now held for the UI,
    /// under a new id). A layer the protocol can't carry, which the engine doesn't
    /// make (its regions stay within [`MAX_LAYER_RECTS`], its frames have two planes),
    /// is removed instead.
    fn describe(&mut self, u: VideoUpdate) -> (VideoLayer, Option<Arc<DmabufFrame>>) {
        let planes = u.frame.as_deref().map_or(1, plane_count);
        if u.region.rects().len() > MAX_LAYER_RECTS || !(1..=MAX_PLANES).contains(&planes) {
            tracing::error!(
                surface = u.surface,
                rects = u.region.rects().len(),
                planes,
                "a video layer the UI can't be sent; removing it"
            );
            let removed = VideoLayer {
                surface: u.surface,
                origin: u.origin,
                frame: None,
                region: Vec::new(),
            };
            return (removed, None);
        }
        let frame = u.frame.map(|f| {
            self.last_frame += 1;
            let id = self.last_frame;
            // Held before it goes: the UI can release it as soon as it has it.
            self.held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, f.clone());
            (crossing(id, &f), f)
        });
        let (described, frame) = frame.unzip();
        let layer = VideoLayer {
            surface: u.surface,
            origin: u.origin,
            frame: described,
            region: u.region.rects().to_vec(),
        };
        (layer, frame)
    }
}

/// How many planes (buffers) a video frame has.
#[cfg(unix)]
fn plane_count(f: &DmabufFrame) -> usize {
    f.planes.len()
}

/// Video frame `f` as it crosses, as frame `id`: its size, format and planes' layout
/// (their buffers go with the message, as descriptors).
#[cfg(unix)]
fn crossing(id: u64, f: &DmabufFrame) -> VideoFrame {
    VideoFrame {
        id,
        width: f.width,
        height: f.height,
        fourcc: f.fourcc,
        modifier: f.modifier,
        planes: f
            .planes
            .iter()
            .map(|p| VideoPlane {
                offset: p.offset,
                stride: p.stride,
            })
            .collect(),
    }
}

// Windows has no video frames: `DmabufFrame` has no values there.
#[cfg(windows)]
fn plane_count(f: &DmabufFrame) -> usize {
    match *f {}
}

#[cfg(windows)]
fn crossing(_: u64, f: &DmabufFrame) -> VideoFrame {
    match *f {}
}

/// Write `frame` with `fds` going with it: only Linux passes descriptors (and has
/// video frames to pass).
#[cfg(unix)]
fn send_with_fds(out: &mut Stream, frame: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return crate::io::send_with_fds(out, frame, fds);
    #[cfg(not(target_os = "linux"))]
    {
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "video frames can't be passed on this system",
            ));
        }
        out.write_all(frame)
    }
}

/// `s`, cut to at most [`MAX_STR`] bytes at a character boundary.
fn clamp(mut s: String) -> String {
    if s.len() > MAX_STR {
        let mut end = MAX_STR;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn the_connection_names_its_descriptors() {
        let (a, _b) = Stream::pair().unwrap();
        let raw = a.as_raw_fd();
        let conn = Connection::new(a).unwrap();
        let [read, write] = conn.socket_fds();
        assert_eq!(read, raw);
        assert_ne!(write, read);
    }

    #[test]
    #[cfg(unix)]
    fn a_frame_replaced_before_it_is_sent_is_released_at_once() {
        use std::sync::mpsc;
        use transom_view_core::video::{FOURCC_NV12, Region};

        struct Returned(u32, Mutex<mpsc::Sender<u32>>);
        impl Drop for Returned {
            fn drop(&mut self) {
                let _ = self.1.lock().unwrap().send(self.0);
            }
        }
        let (tx, returned) = mpsc::channel();
        let update = |n: u32| {
            let frame = DmabufFrame::new(
                16,
                16,
                FOURCC_NV12,
                0,
                Vec::new(),
                Box::new(Returned(n, Mutex::new(tx.clone()))),
            );
            let mut region = Region::new();
            region.union_rect(Rect::new(0, 0, 16, 16));
            EngineEvent::FrameUpdate {
                damage: Vec::new(),
                video: vec![VideoUpdate {
                    surface: 1,
                    origin: (0, 0),
                    frame: Some(Arc::new(frame)),
                    region,
                }],
            }
        };
        // The socket is busy: two updates of one layer wait in the queue.
        let outbox = Outbox::default();
        outbox.push(update(1));
        outbox.push(update(2));
        assert_eq!(returned.try_recv(), Ok(1));
        let mut queued = outbox.take().unwrap();
        assert_eq!(queued.len(), 1);
        match queued.pop_front() {
            Some(EngineEvent::FrameUpdate { video, .. }) => {
                assert_eq!(video.len(), 1);
                drop(video);
                assert_eq!(returned.try_recv(), Ok(2));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn clamp_cuts_at_a_character_boundary() {
        let s = "é".repeat(MAX_STR); // 2 bytes each
        let c = clamp(format!("x{s}"));
        assert!(c.len() <= MAX_STR && c.len() >= MAX_STR - 1);
        assert_eq!(clamp("short".into()), "short");
    }
}
