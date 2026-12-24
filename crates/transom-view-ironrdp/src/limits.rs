// SPDX-License-Identifier: Apache-2.0
//! Limits IronRDP doesn't enforce, checked on each frame before the session decodes it.
//!
//! IronRDP reassembles three kinds of fragmented message without a bound of its own:
//! fast-path updates (it advertises 8 MiB in its Multifragment Update capability but
//! accepts any length), static virtual channel messages and dynamic virtual channel
//! messages (up to the 4 GiB their 32-bit lengths allow, on each channel). It also
//! decodes a pointer of any size, although it advertises at most 384×384. A server
//! could have the app allocate gigabytes. The guard reads the headers of each frame
//! and ends the session (or, for the clipboard, drops the message) before IronRDP
//! buffers anything over these limits.
//!
//! What it doesn't cover: a slow-path pointer (one frame, so at most 64 KiB in, about
//! 2 MiB decoded), and messages within these limits that decode to more (IronRDP's
//! ZGFX and graphics pipeline surfaces have budgets of their own, 256 MiB each).

use ironrdp_connector::ConnectionResult;
use ironrdp_core::{ReadCursor, decode_cursor};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_pdu::Action;
use ironrdp_pdu::fast_path::{FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode};
use ironrdp_pdu::rdp::vc::{ChannelControlFlags, ChannelPduHeader};
use transom_view_core::clipboard::MAX_CLIP_BYTES;

use crate::cliprdr::Clipboard;

/// A reassembled fast-path update: what IronRDP's Multifragment Update capability
/// advertises (`max_request_size`), which servers must stay within.
pub(crate) const MAX_FASTPATH_UPDATE: usize = 8 * 1024 * 1024;
/// A pointer's width and height: IronRDP's Large Pointer capability allows 384×384.
pub(crate) const MAX_POINTER_SIDE: u16 = 384;
/// A clipboard message: the most the clipboard accepts (`MAX_CLIP_BYTES`), with room
/// for its headers. A larger one is dropped and the request it answers fails.
pub(crate) const MAX_CLIPBOARD_MESSAGE: usize = MAX_CLIP_BYTES + 64 * 1024;
/// A message on any other static channel. The only other one is the dynamic channels'
/// carrier, whose messages are each at most a chunk (1600 bytes by default).
pub(crate) const MAX_CHANNEL_MESSAGE: usize = 1024 * 1024;
/// A reassembled dynamic channel message: IronRDP's own budget for what one graphics
/// pipeline PDU can decode to (256 MiB, for ZGFX and for the surfaces), with room for
/// headers. Display Control's messages are a few bytes.
pub(crate) const MAX_DVC_MESSAGE: usize = 257 * 1024 * 1024;

/// A clipboard message the guard dropped because it was too large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dropped {
    /// A Format Data Response: the oldest pending data request fails.
    FormatData,
    /// A File Contents Response for this stream.
    FileContents(u32),
}

/// What to do with a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Hand it to the session.
    Pass,
    /// Skip it: part of an oversized clipboard message. The first part says which
    /// request it answered.
    Drop(Option<Dropped>),
}

/// Follows a connection's frames, from the first after it's up.
#[derive(Debug)]
pub(crate) struct FrameGuard {
    io_channel: u16,
    message_channel: Option<u16>,
    clipboard: Option<u16>,
    drdynvc: Option<u16>,
    /// The bytes so far of the fast-path update being reassembled.
    fastpath: Option<usize>,
    /// The rest of an oversized clipboard message is being dropped.
    dropping_clipboard: bool,
    /// A fragmented message is under way on the dynamic channels' carrier.
    drdynvc_sequence: bool,
}

impl FrameGuard {
    pub(crate) fn new(result: &ConnectionResult) -> Self {
        let channels = &result.static_channels;
        Self {
            io_channel: result.io_channel_id,
            message_channel: result.message_channel_id,
            clipboard: channels.get_channel_id_by_type::<Clipboard>(),
            drdynvc: channels.get_channel_id_by_type::<DrdynvcClient>(),
            fastpath: None,
            dropping_clipboard: false,
            drdynvc_sequence: false,
        }
    }

    /// Check one frame as `read_pdu` returned it. `Err`: why the session must end.
    pub(crate) fn check(&mut self, action: Action, frame: &[u8]) -> Result<Verdict, String> {
        match action {
            Action::FastPath => self.fastpath(frame).map(|()| Verdict::Pass),
            Action::X224 => self.x224(frame),
        }
    }

    fn fastpath(&mut self, frame: &[u8]) -> Result<(), String> {
        let mut cursor = ReadCursor::new(frame);
        if decode_cursor::<FastPathHeader>(&mut cursor).is_err() {
            return Ok(()); // the session reports it
        }
        // One frame can hold several updates, as IronRDP decodes them.
        while !cursor.is_empty() {
            let Ok(update) = decode_cursor::<FastPathUpdatePdu<'_>>(&mut cursor) else {
                // IronRDP ends the session, or drops the rest and any update in progress.
                self.fastpath = None;
                return Ok(());
            };
            let len = update.data.len();
            // Mirrors IronRDP's reassembly (`fast_path.rs`, `CompleteData`).
            let total = match update.fragmentation {
                Fragmentation::Single => {
                    self.fastpath = None;
                    len
                }
                Fragmentation::First => {
                    self.fastpath = Some(len);
                    len
                }
                Fragmentation::Next | Fragmentation::Last => {
                    let total = self.fastpath.map_or(len, |n| n.saturating_add(len));
                    self.fastpath = (update.fragmentation == Fragmentation::Next
                        && self.fastpath.is_some())
                    .then_some(total);
                    total
                }
            };
            if total > MAX_FASTPATH_UPDATE {
                return Err(format!(
                    "the server sent a fast-path update of more than {total} bytes, more than \
                     the {MAX_FASTPATH_UPDATE} the client allows"
                ));
            }
            if matches!(
                update.fragmentation,
                Fragmentation::Single | Fragmentation::First
            ) {
                let complete = update.fragmentation == Fragmentation::Single;
                check_pointer(update.update_code, update.data, complete)?;
            }
        }
        Ok(())
    }

    fn x224(&mut self, frame: &[u8]) -> Result<Verdict, String> {
        // Anything else (share control and data on the I/O channel, the MCS PDUs) is a
        // single frame of at most 64 KiB.
        let Ok(data) = ironrdp_pdu::mcs::decode_send_data_indication(frame) else {
            return Ok(Verdict::Pass);
        };
        let channel = data.channel_id;
        if channel == self.io_channel || Some(channel) == self.message_channel {
            return Ok(Verdict::Pass);
        }
        let mut cursor = ReadCursor::new(data.user_data);
        let Ok(header) = decode_cursor::<ChannelPduHeader>(&mut cursor) else {
            return Ok(Verdict::Pass); // the session reports it
        };
        let chunk = cursor.remaining();
        let first = header.flags.contains(ChannelControlFlags::FLAG_FIRST);
        let last = header.flags.contains(ChannelControlFlags::FLAG_LAST);
        // IronRDP skips its length checks for compressed data, and the client's
        // Virtual Channel capability says it doesn't take any.
        if header
            .flags
            .contains(ChannelControlFlags::PACKET_COMPRESSED)
        {
            return Err(
                "the server compressed virtual channel data, which the client doesn't \
                        allow"
                    .into(),
            );
        }
        // Every chunk carries the whole message's length.
        let declared = usize::try_from(header.length).unwrap_or(usize::MAX);

        if Some(channel) == self.clipboard {
            if self.dropping_clipboard {
                self.dropping_clipboard = !last;
                return Ok(Verdict::Drop(None));
            }
            if declared <= MAX_CLIPBOARD_MESSAGE {
                return Ok(Verdict::Pass);
            }
            if !first {
                return Err(too_large("clipboard", declared, MAX_CLIPBOARD_MESSAGE));
            }
            let dropped = oversized_clipboard_message(chunk)
                .ok_or_else(|| too_large("clipboard", declared, MAX_CLIPBOARD_MESSAGE))?;
            tracing::debug!(?dropped, declared, "clipboard message too large; dropped");
            self.dropping_clipboard = !last;
            return Ok(Verdict::Drop(Some(dropped)));
        }

        if declared > MAX_CHANNEL_MESSAGE {
            return Err(too_large("virtual channel", declared, MAX_CHANNEL_MESSAGE));
        }
        if Some(channel) == self.drdynvc {
            // Where a message starts (`ironrdp-svc`'s `dechunkify`): a first chunk, or
            // an unfragmented message outside a sequence.
            let starts = first || (!last && !self.drdynvc_sequence);
            if first {
                self.drdynvc_sequence = !last;
            } else if last {
                self.drdynvc_sequence = false;
            }
            if starts {
                let complete = !self.drdynvc_sequence;
                check_dvc_message(chunk, complete)?;
            }
        }
        Ok(Verdict::Pass)
    }
}

fn too_large(what: &str, declared: usize, limit: usize) -> String {
    format!(
        "the server sent a {declared}-byte {what} message, more than the {limit} the client \
         allows"
    )
}

/// A fast-path pointer update's size, from its first (or only) fragment. Without the
/// whole header in a first fragment, the size can't be checked before it's buffered.
fn check_pointer(code: UpdateCode, data: &[u8], complete: bool) -> Result<(), String> {
    // Where width and height are (MS-RDPBCGR 2.2.9.1.1.4.4, .4.5, .4.6): a colour
    // pointer starts with its cache index and hotspot, a new or large pointer with
    // its bit depth before them.
    let at = match code {
        UpdateCode::ColorPointer => 6,
        UpdateCode::NewPointer | UpdateCode::LargePointer => 8,
        _ => return Ok(()),
    };
    let (Some(w), Some(h)) = (u16_at(data, at), u16_at(data, at + 2)) else {
        return if complete {
            Ok(()) // IronRDP rejects the truncated update
        } else {
            Err("the server split a pointer update before its size".into())
        };
    };
    if w > MAX_POINTER_SIDE || h > MAX_POINTER_SIDE {
        return Err(format!(
            "the server sent a {w}×{h} pointer, larger than the \
             {MAX_POINTER_SIDE}×{MAX_POINTER_SIDE} the client allows"
        ));
    }
    Ok(())
}

/// The start of a message on the dynamic channels' carrier (MS-RDPEDYC 2.2.3): a
/// Data First PDU's total length. `complete`: the whole message is in `chunk`.
fn check_dvc_message(chunk: &[u8], complete: bool) -> Result<(), String> {
    const DATA_FIRST: u8 = 0x02;
    const DATA_FIRST_COMPRESSED: u8 = 0x06;
    let Some(&header) = chunk.first() else {
        return Ok(());
    };
    let cmd = header >> 4;
    if cmd != DATA_FIRST && cmd != DATA_FIRST_COMPRESSED {
        return Ok(()); // bounded by the carrier's own message
    }
    // cbChId (bits 0–1) and Sp, the length's size (bits 2–3): 1, 2 or 4 bytes.
    let field = |bits: u8| match bits {
        0 => 1,
        1 => 2,
        _ => 4,
    };
    let at = 1 + field(header & 0x03);
    let length = match field((header >> 2) & 0x03) {
        1 => chunk.get(at).map(|&b| u32::from(b)),
        2 => u16_at(chunk, at).map(u32::from),
        _ => chunk
            .get(at..at + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
    };
    let Some(length) = length else {
        return if complete {
            Ok(()) // IronRDP rejects the truncated PDU
        } else {
            Err("the server split a dynamic channel PDU before its header".into())
        };
    };
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    if length > MAX_DVC_MESSAGE {
        return Err(too_large("dynamic channel", length, MAX_DVC_MESSAGE));
    }
    Ok(())
}

/// Which clipboard request an oversized message answers (MS-RDPECLIP 2.2.1: the
/// message type first, then flags and length; a File Contents Response's stream id
/// right after). `None`: a message type that's never this large.
fn oversized_clipboard_message(chunk: &[u8]) -> Option<Dropped> {
    const CB_FORMAT_DATA_RESPONSE: u16 = 0x0005;
    const CB_FILECONTENTS_RESPONSE: u16 = 0x0009;
    match u16_at(chunk, 0)? {
        CB_FORMAT_DATA_RESPONSE => Some(Dropped::FormatData),
        CB_FILECONTENTS_RESPONSE => {
            let id = chunk.get(8..12)?;
            Some(Dropped::FileContents(u32::from_le_bytes([
                id[0], id[1], id[2], id[3],
            ])))
        }
        _ => None,
    }
}

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use ironrdp_core::encode_vec;
    use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
    use ironrdp_pdu::x224::X224;

    use super::*;

    const IO: u16 = 1003;
    const CLIP: u16 = 1004;
    const DRDYNVC: u16 = 1005;
    const OTHER: u16 = 1006;

    fn guard() -> FrameGuard {
        FrameGuard {
            io_channel: IO,
            message_channel: None,
            clipboard: Some(CLIP),
            drdynvc: Some(DRDYNVC),
            fastpath: None,
            dropping_clipboard: false,
            drdynvc_sequence: false,
        }
    }

    /// A fast-path frame holding `updates`.
    fn fastpath(updates: &[(Fragmentation, UpdateCode, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for &(fragmentation, update_code, data) in updates {
            body.extend(
                encode_vec(&FastPathUpdatePdu {
                    fragmentation,
                    update_code,
                    compression_flags: None,
                    compression_type: None,
                    data,
                })
                .unwrap(),
            );
        }
        let header =
            FastPathHeader::new(ironrdp_pdu::fast_path::EncryptionFlags::empty(), body.len());
        let mut frame = encode_vec(&header).unwrap();
        frame.extend(body);
        frame
    }

    /// A static channel chunk on `channel`, declaring `length` for the whole message.
    fn chunk(channel: u16, length: u32, flags: ChannelControlFlags, data: &[u8]) -> Vec<u8> {
        let mut user_data = encode_vec(&ChannelPduHeader { length, flags }).unwrap();
        user_data.extend_from_slice(data);
        encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: 1002,
            channel_id: channel,
            user_data: Cow::Owned(user_data),
        })))
        .unwrap()
    }

    const FIRST: ChannelControlFlags = ChannelControlFlags::FLAG_FIRST;
    const LAST: ChannelControlFlags = ChannelControlFlags::FLAG_LAST;

    fn whole() -> ChannelControlFlags {
        FIRST | LAST
    }

    fn pass(g: &mut FrameGuard, action: Action, frame: &[u8]) -> bool {
        g.check(action, frame).unwrap() == Verdict::Pass
    }

    #[test]
    fn fast_path_reassembly_stops_at_what_the_client_advertised() {
        let mut g = guard();
        let piece = vec![0u8; 16 * 1024];
        assert!(pass(
            &mut g,
            Action::FastPath,
            &fastpath(&[(Fragmentation::First, UpdateCode::Bitmap, &piece)])
        ));
        // 8 MiB in 16 KiB pieces is accepted ...
        for _ in 1..(MAX_FASTPATH_UPDATE / piece.len()) {
            let next = fastpath(&[(Fragmentation::Next, UpdateCode::Bitmap, &piece)]);
            assert!(pass(&mut g, Action::FastPath, &next));
        }
        // ... one more piece isn't.
        let err = g
            .check(
                Action::FastPath,
                &fastpath(&[(Fragmentation::Last, UpdateCode::Bitmap, &piece)]),
            )
            .unwrap_err();
        assert!(err.contains("fast-path update"), "{err}");
    }

    #[test]
    fn fast_path_counts_restart_with_each_update() {
        let mut g = guard();
        let piece = vec![0u8; 30 * 1024];
        for _ in 0..1000 {
            // Many complete updates, in one frame or several, never add up.
            let frame = fastpath(&[
                (Fragmentation::First, UpdateCode::Bitmap, &piece[..10]),
                (Fragmentation::Last, UpdateCode::Bitmap, &piece[..10]),
                (Fragmentation::Single, UpdateCode::Bitmap, &piece),
            ]);
            assert!(pass(&mut g, Action::FastPath, &frame));
        }
        assert_eq!(g.fastpath, None);
    }

    fn large_pointer(w: u16, h: u16) -> Vec<u8> {
        let mut p = vec![0u8; 8]; // xorBpp, cacheIndex, hotSpot
        p.extend(w.to_le_bytes());
        p.extend(h.to_le_bytes());
        p.extend([0u8; 8]); // mask lengths
        p
    }

    #[test]
    fn pointers_larger_than_advertised_are_refused() {
        let mut g = guard();
        let ok = large_pointer(384, 384);
        assert!(pass(
            &mut g,
            Action::FastPath,
            &fastpath(&[(Fragmentation::Single, UpdateCode::LargePointer, &ok)])
        ));
        let big = large_pointer(4096, 32);
        let err = g
            .check(
                Action::FastPath,
                &fastpath(&[(Fragmentation::First, UpdateCode::LargePointer, &big)]),
            )
            .unwrap_err();
        assert!(err.contains("4096×32 pointer"), "{err}");
        // A colour pointer has no bit depth before its size.
        let mut color = vec![0u8; 6];
        color.extend(1000u16.to_le_bytes());
        color.extend(1u16.to_le_bytes());
        assert!(
            g.check(
                Action::FastPath,
                &fastpath(&[(Fragmentation::Single, UpdateCode::ColorPointer, &color)])
            )
            .is_err()
        );
        // A first fragment too short to show the size isn't let through.
        assert!(
            g.check(
                Action::FastPath,
                &fastpath(&[(Fragmentation::First, UpdateCode::NewPointer, &[0; 4])])
            )
            .is_err()
        );
    }

    #[test]
    fn static_channel_messages_are_bounded() {
        let mut g = guard();
        let small = chunk(OTHER, 100, whole(), &[0; 100]);
        assert!(pass(&mut g, Action::X224, &small));
        let huge = chunk(OTHER, u32::MAX, FIRST, &[0; 1600]);
        assert!(g.check(Action::X224, &huge).is_err());
        let compressed = chunk(
            OTHER,
            100,
            whole() | ChannelControlFlags::PACKET_COMPRESSED,
            &[0; 100],
        );
        assert!(g.check(Action::X224, &compressed).is_err());
        // The I/O channel carries single frames: not checked as a channel message.
        assert!(pass(
            &mut g,
            Action::X224,
            &chunk(IO, u32::MAX, FIRST, &[0; 16])
        ));
        // Nor is anything that isn't a Send Data Indication (here MCS's Disconnect
        // Provider Ultimatum, in TPKT and X.224 data headers).
        let other = [0x03, 0x00, 0x00, 0x09, 0x02, 0xf0, 0x80, 0x21, 0x80];
        assert!(pass(&mut g, Action::X224, &other));
    }

    #[test]
    fn an_oversized_clipboard_answer_is_dropped_and_its_request_failed() {
        let mut g = guard();
        let declared = u32::try_from(MAX_CLIPBOARD_MESSAGE + 1).unwrap();
        // CB_FORMAT_DATA_RESPONSE, flags, length, then data.
        let mut start = vec![0x05, 0x00, 0x01, 0x00];
        start.extend((declared - 8).to_le_bytes());
        start.extend([0u8; 1592]);
        assert_eq!(
            g.check(Action::X224, &chunk(CLIP, declared, FIRST, &start))
                .unwrap(),
            Verdict::Drop(Some(Dropped::FormatData))
        );
        let middle = chunk(CLIP, declared, ChannelControlFlags::empty(), &[0; 1600]);
        assert_eq!(g.check(Action::X224, &middle).unwrap(), Verdict::Drop(None));
        let end = chunk(CLIP, declared, LAST, &[0; 1600]);
        assert_eq!(g.check(Action::X224, &end).unwrap(), Verdict::Drop(None));
        // The next message goes through.
        assert!(pass(
            &mut g,
            Action::X224,
            &chunk(CLIP, 8, whole(), &[0; 8])
        ));

        // A File Contents Response names its stream.
        let mut file = vec![0x09, 0x00, 0x01, 0x00];
        file.extend((declared - 8).to_le_bytes());
        file.extend(7u32.to_le_bytes());
        assert_eq!(
            g.check(Action::X224, &chunk(CLIP, declared, FIRST, &file))
                .unwrap(),
            Verdict::Drop(Some(Dropped::FileContents(7)))
        );
        // Anything else that large ends the session.
        let mut g = guard();
        let list = [0x02, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff];
        assert!(
            g.check(Action::X224, &chunk(CLIP, declared, FIRST, &list))
                .is_err()
        );
    }

    /// A Data First PDU on dynamic channel 3 declaring `length` (4-byte field).
    fn data_first(length: u32) -> Vec<u8> {
        let mut pdu = vec![0x02 << 4 | 0b10 << 2]; // cmd, Sp = 4 bytes, cbChId = 1 byte
        pdu.push(3);
        pdu.extend(length.to_le_bytes());
        pdu.extend([0u8; 100]);
        pdu
    }

    #[test]
    fn dynamic_channel_messages_are_bounded() {
        let mut g = guard();
        let ok = data_first(u32::try_from(MAX_DVC_MESSAGE).unwrap());
        assert!(pass(
            &mut g,
            Action::X224,
            &chunk(DRDYNVC, 106, whole(), &ok)
        ));
        let huge = data_first(u32::MAX);
        let err = g
            .check(Action::X224, &chunk(DRDYNVC, 106, whole(), &huge))
            .unwrap_err();
        assert!(err.contains("dynamic channel"), "{err}");
        // Also when the carrier's message is itself in chunks: the first holds it.
        let mut g = guard();
        assert!(
            g.check(Action::X224, &chunk(DRDYNVC, 3000, FIRST, &huge))
                .is_err()
        );
        // A first chunk that cuts the header short isn't let through ...
        let mut g = guard();
        assert!(
            g.check(Action::X224, &chunk(DRDYNVC, 3000, FIRST, &huge[..3]))
                .is_err()
        );
        // ... and later chunks aren't read as headers.
        let mut g = guard();
        assert!(pass(
            &mut g,
            Action::X224,
            &chunk(DRDYNVC, 3000, FIRST, &ok)
        ));
        let middle = chunk(DRDYNVC, 3000, ChannelControlFlags::empty(), &huge);
        assert!(pass(&mut g, Action::X224, &middle));
        assert!(pass(
            &mut g,
            Action::X224,
            &chunk(DRDYNVC, 3000, LAST, &huge)
        ));
        assert!(
            g.check(Action::X224, &chunk(DRDYNVC, 106, whole(), &huge))
                .is_err()
        );
    }
}
