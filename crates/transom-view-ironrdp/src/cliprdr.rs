// SPDX-License-Identifier: Apache-2.0
//! Clipboard redirection (MS-RDPECLIP) on ironrdp-cliprdr's PDUs.
//!
//! Format negotiation and data transfer only, as in the FreeRDP engine: the toolkit
//! side (what's on the local clipboard, MIME conversion, file lists and their paths)
//! lives in the widget. ironrdp-cliprdr's own `Cliprdr` processor isn't used because
//! it owns the file lists: it wants ours up front and announces them on their own, and
//! hands the server's over parsed. The widget reads ours only when the server asks and
//! decodes the server's itself.
//!
//! The session calls [`Clipboard::process`] while it decodes a PDU; the engine then
//! collects the events with [`Clipboard::take_events`].

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use ironrdp_cliprdr::pdu::{
    Capabilities, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, ClipboardPdu, ClipboardProtocolVersion, FileContentsFlags,
    FileContentsRequest, FileContentsResponse, FormatDataRequest, FormatDataResponse, FormatList,
    FormatListResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_svc::{ChannelFlags, SvcClientProcessor, SvcMessage, SvcProcessor};
use transom_view_core::clipboard::{
    CF_DIB, CF_UNICODETEXT, ClipFormat, FileRange, FileReads, LOCAL_FILES_ID, LOCAL_HTML_ID,
    LOCAL_PNG_ID, MAX_CLIP_BYTES,
};
use transom_view_core::engine::EngineEvent;

use crate::limits::Dropped;

/// The `cliprdr` static channel.
#[derive(Default)]
pub(crate) struct Clipboard {
    /// What the local clipboard offers (sent on Monitor Ready and on change; cleared
    /// when the server's own format list supersedes it).
    local: Vec<ClipFormat>,
    /// The server sent Monitor Ready and has our capabilities.
    ready: bool,
    /// Both sides announced long format names.
    long_names: bool,
    /// Server format ids for the formats it currently offers.
    remote_ids: HashMap<ClipFormat, u32>,
    /// Formats we've requested, in order (responses don't carry the format id).
    pending: VecDeque<ClipFormat>,
    /// Our outstanding FileContents requests: stream id → most bytes the answer may
    /// hold. Answers for any other stream are dropped.
    file_pending: HashMap<u32, u32>,
    /// The server's FileContents requests passed on to the UI and not answered yet: at
    /// most `MAX_FILE_READS`, the rest are refused here. The engine keeps it across
    /// connections and resets it for each new channel, so a late answer to a read
    /// from before a redirection matches nothing.
    file_serving: Arc<FileReads>,
    /// For the UI, collected while the session processes a PDU.
    events: Vec<EngineEvent>,
}

impl_as_any!(Clipboard);

// Not derived: the events can hold clipboard content, which doesn't go in logs.
impl std::fmt::Debug for Clipboard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clipboard")
            .field("local", &self.local)
            .field("ready", &self.ready)
            .field("remote", &self.remote_ids.keys())
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

impl Clipboard {
    /// A channel that will announce `local` once the server is ready, passing the
    /// server's file reads on through `file_serving`.
    pub(crate) fn new(local: Vec<ClipFormat>, file_serving: Arc<FileReads>) -> Self {
        Self {
            local,
            file_serving,
            ..Self::default()
        }
    }

    pub(crate) fn local(&self) -> &[ClipFormat] {
        &self.local
    }

    pub(crate) fn take_events(&mut self) -> Vec<EngineEvent> {
        std::mem::take(&mut self.events)
    }

    /// The local clipboard changed.
    pub(crate) fn set_local_formats(&mut self, formats: Vec<ClipFormat>) -> Vec<SvcMessage> {
        self.local = formats;
        if !self.ready {
            return Vec::new();
        }
        self.format_list().into_iter().collect()
    }

    /// Ask the server for its content in `format`.
    pub(crate) fn request(&mut self, format: ClipFormat) -> Vec<SvcMessage> {
        let id = self.remote_ids.get(&format).copied();
        let (true, Some(id)) = (self.ready, id) else {
            self.events
                .push(EngineEvent::ClipboardRemoteData { format, data: None });
            return Vec::new();
        };
        self.pending.push_back(format);
        vec![message(ClipboardPdu::FormatDataRequest(
            FormatDataRequest {
                format: ClipboardFormatId::new(id),
            },
        ))]
    }

    /// Answer a server data request.
    pub(crate) fn reply(&mut self, format: ClipFormat, data: Option<Vec<u8>>) -> Vec<SvcMessage> {
        if !self.ready {
            return Vec::new();
        }
        tracing::debug!(
            ?format,
            len = data.as_ref().map(Vec::len),
            "clipboard reply"
        );
        // Anything that wouldn't fit the PDU's 32-bit length is answered as a failure.
        let response = match data.filter(|d| u32::try_from(d.len()).is_ok()) {
            Some(d) => FormatDataResponse::new_data(d),
            None => FormatDataResponse::new_error(),
        };
        vec![message(ClipboardPdu::FormatDataResponse(response))]
    }

    /// Ask the server for (part of) one of its files.
    pub(crate) fn file_request(
        &mut self,
        stream_id: u32,
        index: u32,
        range: FileRange,
    ) -> Vec<SvcMessage> {
        let index = i32::try_from(index).ok().filter(|_| self.ready);
        let Some(index) = index else {
            self.events.push(EngineEvent::ClipboardFileData {
                stream_id,
                data: None,
            });
            return Vec::new();
        };
        let (flags, position, requested_size) = match range {
            FileRange::Size => (FileContentsFlags::SIZE, 0, 8),
            FileRange::Bytes { offset, len } => (FileContentsFlags::RANGE, offset, len),
        };
        self.file_pending.insert(stream_id, requested_size);
        vec![message(ClipboardPdu::FileContentsRequest(
            FileContentsRequest {
                stream_id,
                index,
                flags,
                position,
                requested_size,
                data_id: None,
            },
        ))]
    }

    /// The UI's answer to the server FileContents request it was given as `read`: sent
    /// for the stream that request was for, and its place freed. An answer to a request
    /// from a channel that's gone (a redirection since) is dropped.
    pub(crate) fn file_reply(&mut self, read: u64, data: Option<Vec<u8>>) -> Vec<SvcMessage> {
        let Some(stream_id) = self.file_serving.finish(read) else {
            tracing::debug!(read, "answer to a file read no longer in progress; dropped");
            return Vec::new();
        };
        if !self.ready {
            return Vec::new();
        }
        // The UI caps chunks well below this; the stream id shares the 32-bit length.
        let response =
            match data.filter(|d| u32::try_from(d.len()).is_ok_and(|n| n <= u32::MAX - 4)) {
                Some(d) => FileContentsResponse::new_data_response(stream_id, d),
                None => FileContentsResponse::new_error(stream_id),
            };
        vec![message(ClipboardPdu::FileContentsResponse(response))]
    }

    fn format_list(&self) -> Option<SvcMessage> {
        let formats: Vec<ClipboardFormat> = self
            .local
            .iter()
            .map(|f| {
                let (id, name) = f.wire();
                let format = ClipboardFormat::new(ClipboardFormatId::new(id));
                match name {
                    Some(n) => format.with_name(ClipboardFormatName::new(n)),
                    None => format,
                }
            })
            .collect();
        match FormatList::new_unicode(&formats, self.long_names) {
            Ok(list) => {
                tracing::debug!(local = ?self.local, "sent clipboard format list");
                Some(message(ClipboardPdu::FormatList(list)))
            }
            Err(e) => {
                tracing::warn!(%e, "clipboard format list not encoded");
                None
            }
        }
    }

    fn monitor_ready(&mut self) -> Vec<SvcMessage> {
        let caps = Capabilities::new(
            ClipboardProtocolVersion::V2,
            ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
                | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
                | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED,
        );
        self.ready = true;
        tracing::debug!("clipboard channel ready");
        let mut out = vec![message(ClipboardPdu::Capabilities(caps))];
        out.extend(self.format_list());
        out
    }

    fn server_format_list(&mut self, list: &FormatList<'_>) -> PduResult<Vec<SvcMessage>> {
        let mut ids = HashMap::new();
        let mut offered = Vec::new();
        for f in list.get_formats(self.long_names)? {
            let name = f.name().map(ClipboardFormatName::value);
            if let Some(cf) = ClipFormat::from_wire(f.id().value(), name)
                && !ids.contains_key(&cf)
            {
                ids.insert(cf, f.id().value());
                offered.push(cf);
            }
        }
        tracing::debug!(?offered, "remote clipboard formats");
        self.remote_ids = ids;
        // The server's copy supersedes ours (MS-RDPECLIP): it has no business reading
        // what we offered before, including our own publication of its content.
        self.local.clear();
        self.events
            .push(EngineEvent::ClipboardRemoteFormats(offered));
        Ok(vec![message(ClipboardPdu::FormatListResponse(
            FormatListResponse::Ok,
        ))])
    }

    fn server_data_request(&mut self, request: &FormatDataRequest) -> Vec<SvcMessage> {
        let id = request.format.value();
        let format = match id {
            CF_UNICODETEXT => Some(ClipFormat::Text),
            CF_DIB => Some(ClipFormat::Dib),
            LOCAL_HTML_ID => Some(ClipFormat::Html),
            LOCAL_PNG_ID => Some(ClipFormat::Png),
            LOCAL_FILES_ID => Some(ClipFormat::Files),
            _ => None,
        };
        match format {
            Some(f) if self.local.contains(&f) => {
                self.events.push(EngineEvent::ClipboardDataRequest(f));
                Vec::new()
            }
            _ => {
                tracing::debug!(id, "server requested a format we don't offer");
                vec![message(ClipboardPdu::FormatDataResponse(
                    FormatDataResponse::new_error(),
                ))]
            }
        }
    }

    fn server_data_response(&mut self, response: &FormatDataResponse<'_>) {
        let Some(format) = self.pending.pop_front() else {
            return;
        };
        let len = response.data().len();
        if len > MAX_CLIP_BYTES {
            tracing::debug!(?format, len, "remote clipboard data too large; dropped");
        }
        // The channel has already reassembled the PDU at whatever length the server
        // chose; it isn't copied again unless it's within the limit.
        let data =
            (!response.is_error() && len <= MAX_CLIP_BYTES).then(|| response.data().to_vec());
        tracing::debug!(
            ?format,
            len = data.as_ref().map(Vec::len),
            "remote clipboard data"
        );
        self.events
            .push(EngineEvent::ClipboardRemoteData { format, data });
    }

    fn server_file_request(&mut self, r: &FileContentsRequest) -> Vec<SvcMessage> {
        let range = if r.flags.contains(FileContentsFlags::SIZE) {
            FileRange::Size
        } else {
            FileRange::Bytes {
                offset: r.position,
                len: r.requested_size,
            }
        };
        let refuse = || {
            vec![message(ClipboardPdu::FileContentsResponse(
                FileContentsResponse::new_error(r.stream_id),
            ))]
        };
        // The decoder rejects negative indexes.
        let Ok(index) = u32::try_from(r.index) else {
            return refuse();
        };
        if !self.local.contains(&ClipFormat::Files) {
            return refuse();
        }
        // The server picks the stream ids, and each read holds a chunk of a file until
        // it's sent: only a few at a time (until `file_reply`).
        let Some(read) = self.file_serving.start(r.stream_id) else {
            tracing::debug!(stream = r.stream_id, "too many file reads at once; refused");
            return refuse();
        };
        self.events.push(EngineEvent::ClipboardFileRequest {
            read,
            stream_id: r.stream_id,
            index,
            range,
        });
        Vec::new()
    }

    /// The engine dropped an answer too large to buffer (`limits`): fail the request.
    pub(crate) fn dropped(&mut self, what: Dropped) {
        match what {
            Dropped::FormatData => {
                if let Some(format) = self.pending.pop_front() {
                    tracing::debug!(?format, "remote clipboard data too large; dropped");
                    self.events
                        .push(EngineEvent::ClipboardRemoteData { format, data: None });
                }
            }
            Dropped::FileContents(stream_id) => {
                if self.file_pending.remove(&stream_id).is_some() {
                    tracing::debug!(stream = stream_id, "file contents too large; dropped");
                    self.events.push(EngineEvent::ClipboardFileData {
                        stream_id,
                        data: None,
                    });
                }
            }
        }
    }

    fn server_file_response(&mut self, r: &FileContentsResponse<'_>) {
        let stream_id = r.stream_id();
        // Only answers to a request of ours, and no longer than what was asked for.
        let Some(max) = self.file_pending.remove(&stream_id) else {
            tracing::debug!(stream = stream_id, "unsolicited file contents; dropped");
            return;
        };
        let len = r.data().len();
        let fits = u32::try_from(len).is_ok_and(|n| n <= max);
        if !fits {
            tracing::debug!(len, max, "file contents longer than asked for; dropped");
        }
        let data = (!r.is_error() && fits).then(|| r.data().to_vec());
        self.events
            .push(EngineEvent::ClipboardFileData { stream_id, data });
    }
}

impl SvcProcessor for Clipboard {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"cliprdr\0")
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let pdu = ironrdp_core::decode::<ClipboardPdu<'_>>(payload)
            .map_err(|e| ironrdp_pdu::decode_err!(e))?;
        Ok(match pdu {
            ClipboardPdu::Capabilities(caps) => {
                self.long_names = caps
                    .flags()
                    .contains(ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES);
                Vec::new()
            }
            ClipboardPdu::MonitorReady => self.monitor_ready(),
            ClipboardPdu::FormatList(list) => self.server_format_list(&list)?,
            ClipboardPdu::FormatDataRequest(r) => self.server_data_request(&r),
            ClipboardPdu::FormatDataResponse(r) => {
                self.server_data_response(&r);
                Vec::new()
            }
            ClipboardPdu::FileContentsRequest(r) => self.server_file_request(&r),
            ClipboardPdu::FileContentsResponse(r) => {
                self.server_file_response(&r);
                Vec::new()
            }
            // Locking isn't announced, and the rest only goes client to server.
            other => {
                tracing::debug!(pdu = other.message_name(), "clipboard PDU ignored");
                Vec::new()
            }
        })
    }
}

impl SvcClientProcessor for Clipboard {}

/// MS-RDPBCGR: clipboard PDUs are chunked, so they carry `CHANNEL_FLAG_SHOW_PROTOCOL`.
fn message(pdu: ClipboardPdu<'static>) -> SvcMessage {
    SvcMessage::from(pdu).with_flags(ChannelFlags::SHOW_PROTOCOL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ironrdp_core::encode_vec;
    use transom_view_core::clipboard::MAX_FILE_READS;

    fn pdu(p: ClipboardPdu<'_>) -> Vec<u8> {
        encode_vec(&p).unwrap()
    }

    /// A message as the server would decode it. (`ClipboardPdu` has no owned form, so
    /// its bytes are leaked; tests only.)
    fn decode(m: &SvcMessage) -> ClipboardPdu<'static> {
        let bytes: &'static [u8] = Vec::leak(m.encode_unframed_pdu().unwrap());
        ironrdp_core::decode::<ClipboardPdu<'_>>(bytes).unwrap()
    }

    fn ready(local: Vec<ClipFormat>) -> Clipboard {
        let mut c = Clipboard::new(local, Arc::default());
        let caps = Capabilities::new(
            ClipboardProtocolVersion::V2,
            ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES,
        );
        assert!(
            c.process(&pdu(ClipboardPdu::Capabilities(caps)))
                .unwrap()
                .is_empty()
        );
        let out = c.process(&pdu(ClipboardPdu::MonitorReady)).unwrap();
        assert!(matches!(decode(&out[0]), ClipboardPdu::Capabilities(_)));
        assert!(matches!(decode(&out[1]), ClipboardPdu::FormatList(_)));
        c
    }

    fn server_offers(c: &mut Clipboard, formats: &[ClipboardFormat]) {
        let list = FormatList::new_unicode(formats, true).unwrap();
        let out = c.process(&pdu(ClipboardPdu::FormatList(list))).unwrap();
        assert!(matches!(
            decode(&out[0]),
            ClipboardPdu::FormatListResponse(FormatListResponse::Ok)
        ));
    }

    #[test]
    fn monitor_ready_announces_the_local_formats_with_their_names() {
        let c = ready(vec![ClipFormat::Text, ClipFormat::Html]);
        let ClipboardPdu::FormatList(list) = decode(&c.format_list().unwrap()) else {
            panic!("not a format list");
        };
        let formats = list.get_formats(true).unwrap();
        assert_eq!(formats[0].id().value(), CF_UNICODETEXT);
        assert_eq!(formats[1].id().value(), LOCAL_HTML_ID);
        assert_eq!(
            formats[1].name().map(ClipboardFormatName::value),
            Some("HTML Format")
        );
    }

    #[test]
    fn local_formats_wait_for_monitor_ready() {
        let mut c = Clipboard::new(Vec::new(), Arc::default());
        assert!(c.set_local_formats(vec![ClipFormat::Text]).is_empty());
        let out = c.process(&pdu(ClipboardPdu::MonitorReady)).unwrap();
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn a_server_copy_replaces_ours_and_maps_registered_formats() {
        let mut c = ready(vec![ClipFormat::Text]);
        server_offers(
            &mut c,
            &[
                ClipboardFormat::new(ClipboardFormatId::new(0xC123))
                    .with_name(ClipboardFormatName::new("PNG")),
                ClipboardFormat::new(ClipboardFormatId::new(CF_UNICODETEXT)),
                ClipboardFormat::new(ClipboardFormatId::new(0xC999))
                    .with_name(ClipboardFormatName::new("Something Else")),
            ],
        );
        assert!(c.local().is_empty());
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardRemoteFormats(f)] if f == &[ClipFormat::Png, ClipFormat::Text]
        ));
        let out = c.request(ClipFormat::Png);
        assert!(matches!(
            decode(&out[0]),
            ClipboardPdu::FormatDataRequest(r) if r.format.value() == 0xC123
        ));
        c.process(&pdu(ClipboardPdu::FormatDataResponse(
            FormatDataResponse::new_data(&b"\x89PNG"[..]),
        )))
        .unwrap();
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardRemoteData { format: ClipFormat::Png, data: Some(d) }] if d == b"\x89PNG"
        ));
    }

    #[test]
    fn requests_for_formats_not_offered_fail_at_once() {
        let mut c = ready(Vec::new());
        assert!(c.request(ClipFormat::Text).is_empty());
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardRemoteData { data: None, .. }]
        ));
        let req = FormatDataRequest {
            format: ClipboardFormatId::new(CF_UNICODETEXT),
        };
        let out = c
            .process(&pdu(ClipboardPdu::FormatDataRequest(req)))
            .unwrap();
        assert!(matches!(decode(&out[0]), ClipboardPdu::FormatDataResponse(r) if r.is_error()));
        assert!(c.take_events().is_empty());
    }

    #[test]
    fn server_data_requests_reach_the_ui_only_for_offered_formats() {
        let mut c = ready(vec![ClipFormat::Text]);
        let req = FormatDataRequest {
            format: ClipboardFormatId::new(CF_UNICODETEXT),
        };
        assert!(
            c.process(&pdu(ClipboardPdu::FormatDataRequest(req)))
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardDataRequest(ClipFormat::Text)]
        ));
        let out = c.reply(ClipFormat::Text, Some(b"h\0i\0\0\0".to_vec()));
        assert!(matches!(
            decode(&out[0]),
            ClipboardPdu::FormatDataResponse(r) if !r.is_error() && r.data() == b"h\0i\0\0\0"
        ));
    }

    #[test]
    fn file_contents_only_for_our_requests_and_within_the_asked_length() {
        let mut c = ready(Vec::new());
        let out = c.file_request(
            7,
            2,
            FileRange::Bytes {
                offset: 1 << 33,
                len: 4,
            },
        );
        let ClipboardPdu::FileContentsRequest(r) = decode(&out[0]) else {
            panic!("not a file contents request");
        };
        assert_eq!(
            (r.stream_id, r.index, r.position, r.requested_size),
            (7, 2, 1 << 33, 4)
        );
        // Too long: dropped, and the stream is retired.
        let long = FileContentsResponse::new_data_response(7, &b"12345"[..]);
        c.process(&pdu(ClipboardPdu::FileContentsResponse(long)))
            .unwrap();
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardFileData {
                stream_id: 7,
                data: None
            }]
        ));
        let late = FileContentsResponse::new_data_response(7, &b"1234"[..]);
        c.process(&pdu(ClipboardPdu::FileContentsResponse(late)))
            .unwrap();
        assert!(c.take_events().is_empty());
    }

    #[test]
    fn server_file_requests_need_files_on_offer() {
        let req = FileContentsRequest {
            stream_id: 3,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };
        let mut c = ready(vec![ClipFormat::Text]);
        let out = c
            .process(&pdu(ClipboardPdu::FileContentsRequest(req.clone())))
            .unwrap();
        assert!(matches!(decode(&out[0]), ClipboardPdu::FileContentsResponse(r) if r.is_error()));
        let mut c = ready(vec![ClipFormat::Files]);
        assert!(
            c.process(&pdu(ClipboardPdu::FileContentsRequest(req)))
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            &c.take_events()[..],
            [EngineEvent::ClipboardFileRequest {
                read: 1,
                stream_id: 3,
                index: 0,
                range: FileRange::Size
            }]
        ));
    }

    fn server_file_request(stream_id: u32) -> Vec<u8> {
        pdu(ClipboardPdu::FileContentsRequest(FileContentsRequest {
            stream_id,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        }))
    }

    #[test]
    fn server_file_reads_are_bounded_and_answered_for_their_own_stream() {
        let mut c = ready(vec![ClipFormat::Files]);
        let mut reads = Vec::new();
        for stream in 10..10 + MAX_FILE_READS as u32 {
            assert!(c.process(&server_file_request(stream)).unwrap().is_empty());
            let [EngineEvent::ClipboardFileRequest { read, .. }] = &c.take_events()[..] else {
                panic!("not passed on");
            };
            reads.push(*read);
        }
        // One more is refused here, without reaching the UI.
        let out = c.process(&server_file_request(99)).unwrap();
        assert!(matches!(
            decode(&out[0]),
            ClipboardPdu::FileContentsResponse(r) if r.is_error() && r.stream_id() == 99
        ));
        assert!(c.take_events().is_empty());
        // An answer goes to the stream its read was for, once, and frees a place.
        let out = c.file_reply(reads[1], Some(b"12345678".to_vec()));
        assert!(matches!(
            decode(&out[0]),
            ClipboardPdu::FileContentsResponse(r) if !r.is_error() && r.stream_id() == 11
        ));
        assert!(c.file_reply(reads[1], None).is_empty());
        assert!(c.process(&server_file_request(12)).unwrap().is_empty());
    }

    /// The engine keeps the reads across a redirection: a late answer to a read the
    /// previous server made reaches neither the new server nor frees one of its places.
    #[test]
    fn a_late_file_answer_after_a_redirection_is_dropped() {
        let reads = Arc::<FileReads>::default();
        let mut old = Clipboard::new(vec![ClipFormat::Files], Arc::clone(&reads));
        old.ready = true;
        old.process(&server_file_request(5)).unwrap();
        let [EngineEvent::ClipboardFileRequest { read: late, .. }] = &old.take_events()[..] else {
            panic!("not passed on");
        };
        // The redirection: the engine resets the reads for the next channel.
        reads.reset();
        let mut new = Clipboard::new(vec![ClipFormat::Files], Arc::clone(&reads));
        new.ready = true;
        new.process(&server_file_request(5)).unwrap();
        let [EngineEvent::ClipboardFileRequest { read: current, .. }] = &new.take_events()[..]
        else {
            panic!("not passed on");
        };
        assert_ne!(late, current);
        assert!(new.file_reply(*late, Some(b"old".to_vec())).is_empty());
        assert_eq!(reads.in_progress(), 1);
        assert_eq!(new.file_reply(*current, None).len(), 1);
    }
}
