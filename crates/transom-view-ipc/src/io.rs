// SPDX-License-Identifier: Apache-2.0
//! Reading and writing frames on a stream (ADR 0009).

use std::io::{self, IoSlice, Read, Write};

use zeroize::Zeroize;

use crate::wire::{self, DecodeError, Direction, HEADER};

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

    /// The next whole frame (header included), or `None` at the end of the stream
    /// between frames. The body's length is checked against its type's cap before the
    /// body is read, so a frame never takes more memory than its type allows. If the
    /// body can't be read whole, the buffer is wiped: what arrived of it may be part of
    /// a password.
    pub fn read_frame(&mut self) -> Result<Option<&[u8]>, ReadError> {
        let mut header = [0u8; HEADER];
        if !read_full(&mut self.inner, &mut header)? {
            return Ok(None);
        }
        let (_, len) = wire::parse_header(self.dir, header)?;
        self.buf.clear();
        self.buf.extend_from_slice(&header);
        self.buf.resize(HEADER + len, 0);
        let body = match read_full(&mut self.inner, &mut self.buf[HEADER..]) {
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

/// Fill `buf`. `Ok(false)` if the stream ended before the first byte; an error if it
/// ended after it.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<bool, ReadError> {
    let mut done = 0;
    while done < buf.len() {
        match r.read(&mut buf[done..]) {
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

    #[test]
    fn parts_are_written_whole() {
        let mut out = Vec::new();
        write_all_parts(&mut out, &[b"ab", b"", b"cde"]).unwrap();
        assert_eq!(out, b"abcde");
    }
}
