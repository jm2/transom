// SPDX-License-Identifier: Apache-2.0
//! Reading and writing frames on a stream (ADR 0009), and on Linux the file
//! descriptors that come with them.
//!
//! Descriptors go with a frame's first byte (`SCM_RIGHTS`, one `sendmsg` for the
//! frame). A UNIX stream socket hands them over with the first read that takes a byte
//! of that send, and the reader never reads past the end of the frame it is reading:
//! so the descriptors that arrive while a frame is read are that frame's, and
//! [`FrameReader::read_frame_with_fds`] returns them with it.

use std::io::{self, IoSlice, Read, Write};

use zeroize::Zeroize;

use crate::wire::{self, DecodeError, Direction, HEADER};

#[cfg(target_os = "linux")]
pub use self::fds::send_with_fds;

/// Why a frame couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The stream ended inside a frame.
    #[error("the stream ended inside a message")]
    Truncated,
    /// The header names an unknown type, or a body over its type's cap.
    #[error(transparent)]
    Header(#[from] DecodeError),
}

/// Reads frames going one way, into one reused buffer.
#[derive(Debug)]
pub struct FrameReader<R> {
    inner: R,
    dir: Direction,
    buf: Vec<u8>,
}

impl<R: Read> FrameReader<R> {
    /// The next whole frame (header included), or `None` at the end of the stream
    /// between frames. The body's length is checked against its type's cap before the
    /// body is read, so a frame never takes more memory than its type allows. If the
    /// body can't be read whole, the buffer is wiped: what arrived of it may be part of
    /// a password.
    pub fn read_frame(&mut self) -> Result<Option<&[u8]>, ReadError> {
        self.read_with(|r, buf| r.read(buf))
    }
}

impl<R> FrameReader<R> {
    pub fn new(inner: R, dir: Direction) -> Self {
        Self {
            inner,
            dir,
            buf: Vec::new(),
        }
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    /// [`read_frame`](Self::read_frame), reading with `recv`.
    fn read_with(
        &mut self,
        mut recv: impl FnMut(&mut R, &mut [u8]) -> io::Result<usize>,
    ) -> Result<Option<&[u8]>, ReadError> {
        let mut header = [0u8; HEADER];
        if !read_full(&mut self.inner, &mut header, &mut recv)? {
            return Ok(None);
        }
        let (_, len) = wire::parse_header(self.dir, header)?;
        self.buf.clear();
        self.buf.extend_from_slice(&header);
        self.buf.resize(HEADER + len, 0);
        let body = match read_full(&mut self.inner, &mut self.buf[HEADER..], &mut recv) {
            Ok(true) => Ok(()),
            Ok(false) if len == 0 => Ok(()),
            Ok(false) => Err(ReadError::Truncated),
            Err(e) => Err(e),
        };
        if let Err(e) = body {
            self.wipe();
            return Err(e);
        }
        Ok(Some(&self.buf))
    }

    /// Zero the buffer (after a message that carried a password).
    pub fn wipe(&mut self) {
        self.buf.zeroize();
    }
}

/// Fill `buf` from `r` with `recv`. `Ok(false)` if the stream ended before the first
/// byte; an error if it ended after it.
fn read_full<R>(
    r: &mut R,
    buf: &mut [u8],
    recv: &mut impl FnMut(&mut R, &mut [u8]) -> io::Result<usize>,
) -> Result<bool, ReadError> {
    let mut done = 0;
    while done < buf.len() {
        match recv(r, &mut buf[done..]) {
            Ok(0) if done == 0 => return Ok(false),
            Ok(0) => return Err(ReadError::Truncated),
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

/// Write all of `parts`, in order, with as few system calls as the stream allows.
pub fn write_all_parts(w: &mut impl Write, parts: &[&[u8]]) -> io::Result<()> {
    let mut slices: Vec<IoSlice<'_>> = parts.iter().map(|p| IoSlice::new(p)).collect();
    let mut rest = &mut slices[..];
    // Drop leading empty parts: a write of nothing but empty slices returns 0.
    IoSlice::advance_slices(&mut rest, 0);
    while !rest.is_empty() {
        match w.write_vectored(rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => IoSlice::advance_slices(&mut rest, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
mod fds {
    use std::io::{self, IoSlice, IoSliceMut, Write};
    use std::mem::MaybeUninit;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    use rustix::net::{
        RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
        SendAncillaryMessage, SendFlags,
    };

    use super::{FrameReader, ReadError};
    use crate::wire::MAX_FDS;

    /// Room for [`MAX_FDS`] descriptors in one control message.
    const SPACE: usize = rustix::cmsg_space!(ScmRights(MAX_FDS));

    impl FrameReader<UnixStream> {
        /// The next whole frame, as [`read_frame`](Self::read_frame) reads it, with the
        /// descriptors that came with it in `fds` (cleared first; they close when
        /// dropped). More than [`MAX_FDS`] is an error, and so are any the control
        /// buffer had no room for (the kernel closes those). Whether the frame should
        /// have come with these is the caller's to check.
        pub fn read_frame_with_fds(
            &mut self,
            fds: &mut Vec<OwnedFd>,
        ) -> Result<Option<&[u8]>, ReadError> {
            fds.clear();
            self.read_with(|sock, buf| recv_with_fds(sock, buf, fds))
        }
    }

    /// One `recvmsg` into `buf`, adding the descriptors that come with it to `fds`
    /// (close-on-exec: the UI starts other helpers).
    fn recv_with_fds(
        sock: &mut UnixStream,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> io::Result<usize> {
        let mut space = [MaybeUninit::uninit(); SPACE];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let msg = rustix::net::recvmsg(
            &*sock,
            &mut [IoSliceMut::new(buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        )?;
        for m in control.drain() {
            if let RecvAncillaryMessage::ScmRights(received) = m {
                fds.extend(received);
            }
        }
        if msg.flags.contains(ReturnFlags::CTRUNC) || fds.len() > MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("more than {MAX_FDS} file descriptors with one message"),
            ));
        }
        Ok(msg.bytes)
    }

    /// Write `frame` (one whole frame) with `fds`, at most [`MAX_FDS`], going with its
    /// first byte.
    pub fn send_with_fds(
        sock: &mut UnixStream,
        frame: &[u8],
        fds: &[BorrowedFd<'_>],
    ) -> io::Result<()> {
        if fds.is_empty() {
            return sock.write_all(frame);
        }
        if fds.len() > MAX_FDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} file descriptors, more than {MAX_FDS}", fds.len()),
            ));
        }
        let mut space = [MaybeUninit::uninit(); SPACE];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !control.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::Error::other("no room for the file descriptors"));
        }
        let sent = loop {
            match rustix::net::sendmsg(
                &*sock,
                &[IoSlice::new(frame)],
                &mut control,
                SendFlags::NOSIGNAL,
            ) {
                Ok(0) if !frame.is_empty() => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => break n,
                // Nothing went: send it all again.
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        };
        // The descriptors went with the first part; the rest follows without them.
        sock.write_all(&frame[sent..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{FromHelper, ToHelper, decode_from_helper};
    use transom_view_core::engine::EngineCommand;

    #[test]
    fn frames_are_read_one_at_a_time() {
        let mut out = Vec::new();
        FromHelper::Notice("one".into()).encode(&mut out).unwrap();
        FromHelper::VideoReset.encode(&mut out).unwrap();
        let mut r = FrameReader::new(&out[..], Direction::FromHelper);
        assert!(matches!(
            decode_from_helper(r.read_frame().unwrap().unwrap()),
            Ok(FromHelper::Notice(t)) if t == "one"
        ));
        assert!(matches!(
            decode_from_helper(r.read_frame().unwrap().unwrap()),
            Ok(FromHelper::VideoReset)
        ));
        assert!(r.read_frame().unwrap().is_none());
    }

    #[test]
    fn a_body_over_its_cap_is_refused_before_it_is_read() {
        // A notice claiming 1 GiB: refused from the header alone.
        let mut frame = (1u32 << 30).to_le_bytes().to_vec();
        frame.push(78);
        let mut r = FrameReader::new(&frame[..], Direction::FromHelper);
        assert!(matches!(
            r.read_frame(),
            Err(ReadError::Header(DecodeError::TooLarge { .. }))
        ));
        assert_eq!(r.buf.capacity(), 0);
    }

    #[test]
    fn the_wrong_direction_is_an_unknown_type() {
        let mut out = Vec::new();
        ToHelper::Command(EngineCommand::CtrlAltDel)
            .encode(&mut out)
            .unwrap();
        let mut r = FrameReader::new(&out[..], Direction::FromHelper);
        assert!(matches!(
            r.read_frame(),
            Err(ReadError::Header(DecodeError::UnknownType(5)))
        ));
    }

    #[test]
    fn a_stream_that_ends_inside_a_frame_is_an_error() {
        let mut out = Vec::new();
        FromHelper::Notice("cut short".into())
            .encode(&mut out)
            .unwrap();
        for cut in 1..out.len() {
            let mut r = FrameReader::new(&out[..cut], Direction::FromHelper);
            assert!(
                matches!(r.read_frame(), Err(ReadError::Truncated)),
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn a_secret_cut_short_is_wiped() {
        use secrecy::SecretString;
        use transom_view_core::engine::Credentials;
        let mut out = Vec::new();
        ToHelper::AuthReply {
            id: 1,
            credentials: Some(Credentials {
                username: "ana".into(),
                domain: None,
                password: SecretString::from("hunter2".to_string()),
            }),
        }
        .encode(&mut out)
        .unwrap();
        // The stream ends just before the password's last byte.
        let mut r = FrameReader::new(&out[..out.len() - 1], Direction::ToHelper);
        assert!(matches!(r.read_frame(), Err(ReadError::Truncated)));
        assert!(r.buf.is_empty());
    }

    #[cfg(target_os = "linux")]
    mod descriptors {
        use std::io::{IoSlice, Write};
        use std::mem::MaybeUninit;
        use std::os::fd::{AsFd, OwnedFd};
        use std::os::unix::net::UnixStream;

        use rustix::fs::MemfdFlags;
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};

        use super::*;
        use crate::wire::MAX_FDS;

        fn memfd() -> OwnedFd {
            rustix::fs::memfd_create("transom-test", MemfdFlags::CLOEXEC).unwrap()
        }

        fn notice(text: &str) -> Vec<u8> {
            let mut out = Vec::new();
            FromHelper::Notice(text.into()).encode(&mut out).unwrap();
            out
        }

        #[test]
        fn descriptors_come_with_their_frame() {
            let (mut a, b) = UnixStream::pair().unwrap();
            let (one, two) = (memfd(), memfd());
            rustix::fs::ftruncate(&two, 4096).unwrap();
            send_with_fds(&mut a, &notice("first"), &[]).unwrap();
            send_with_fds(&mut a, &notice("second"), &[one.as_fd(), two.as_fd()]).unwrap();
            send_with_fds(&mut a, &notice("third"), &[]).unwrap();
            drop(a);
            let mut r = FrameReader::new(b, Direction::FromHelper);
            let mut fds = Vec::new();
            let mut got = Vec::new();
            while let Some(frame) = r.read_frame_with_fds(&mut fds).unwrap() {
                let Ok(FromHelper::Notice(t)) = decode_from_helper(frame) else {
                    panic!("not a notice");
                };
                got.push((t, fds.len()));
                if fds.len() == 2 {
                    // The same files, in order.
                    let size = rustix::fs::fstat(&fds[1]).unwrap().st_size;
                    assert_eq!(size, 4096);
                }
            }
            assert_eq!(
                got,
                [
                    ("first".into(), 0),
                    ("second".into(), 2),
                    ("third".into(), 0)
                ]
            );
        }

        #[test]
        fn a_frame_sent_in_parts_keeps_its_descriptors() {
            // A frame larger than the socket's buffer goes in several writes.
            let (mut a, b) = UnixStream::pair().unwrap();
            let big = notice(&"x".repeat(crate::wire::MAX_STR));
            let fd = memfd();
            let sending = std::thread::spawn(move || {
                send_with_fds(&mut a, &big, &[fd.as_fd()]).unwrap();
                send_with_fds(&mut a, &notice("after"), &[]).unwrap();
            });
            let mut r = FrameReader::new(b, Direction::FromHelper);
            let mut fds = Vec::new();
            assert!(r.read_frame_with_fds(&mut fds).unwrap().is_some());
            assert_eq!(fds.len(), 1);
            assert!(r.read_frame_with_fds(&mut fds).unwrap().is_some());
            assert!(fds.is_empty());
            sending.join().unwrap();
        }

        #[test]
        fn too_many_descriptors_are_refused_both_ways() {
            let (mut a, b) = UnixStream::pair().unwrap();
            let files: Vec<OwnedFd> = (0..=MAX_FDS).map(|_| memfd()).collect();
            let borrowed: Vec<_> = files.iter().map(|f| f.as_fd()).collect();
            assert!(send_with_fds(&mut a, &notice("no"), &borrowed).is_err());
            // Sent past the sender's check: the reader refuses them.
            let frame = notice("too many");
            let mut space =
                vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS + 1))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            assert!(control.push(SendAncillaryMessage::ScmRights(&borrowed)));
            rustix::net::sendmsg(
                &a,
                &[IoSlice::new(&frame)],
                &mut control,
                SendFlags::empty(),
            )
            .unwrap();
            a.flush().unwrap();
            let mut r = FrameReader::new(b, Direction::FromHelper);
            let mut fds = Vec::new();
            assert!(matches!(
                r.read_frame_with_fds(&mut fds),
                Err(ReadError::Io(e)) if e.kind() == io::ErrorKind::InvalidData
            ));
        }
    }

    #[test]
    fn parts_are_written_whole() {
        let mut out = Vec::new();
        write_all_parts(&mut out, &[b"ab", b"", b"cde"]).unwrap();
        assert_eq!(out, b"abcde");
    }
}
