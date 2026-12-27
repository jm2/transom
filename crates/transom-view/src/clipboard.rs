// SPDX-License-Identifier: Apache-2.0
//! Bridges the GDK clipboard and the RDP clipboard channel.
//!
//! "The session has focus" means the view or one of its followers (the other
//! monitors' windows in multi-monitor mode) has keyboard focus.
//!
//! Local → remote: when the local clipboard changes while the session has focus,
//! announce what it offers (a change made elsewhere is announced when the session
//! gets focus back). When the remote asks, read and convert it, but only while the
//! session has focus, only content that was announced, never what a password manager
//! marked as concealed, and never what we published from the remote. Reads need
//! focus because the local clipboard can change without GDK noticing: Wayland
//! compositors tell only the focused client about a new selection, and GDK on macOS
//! checks the pasteboard only when the application becomes active, yet a read
//! returns the current content. Local files are served only from the list the remote
//! was sent, and only while each is still the regular file that was listed.
//!
//! Remote → local: when the remote clipboard changes, fetch every format we
//! understand and publish them as one GDK content provider, again only while the
//! session has focus, so a background session can't replace the local clipboard.
//! Images are passed on as PNG bytes without being decoded here. The provider we
//! published is remembered so our own change notification doesn't bounce back.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use transom_view_core::clipboard::{
    self, ClipFormat, DownloadBudget, FileDescriptor, FileRange, Image, MAX_CLIP_BYTES,
    MAX_FILE_READS,
};
use transom_view_core::config::ClipboardMode;
use transom_view_core::engine::EngineCommand;

use crate::TransomView;

/// Most bytes of a local file served per remote request (the remote asks again).
const MAX_FILE_CHUNK: u32 = 8 * 1024 * 1024;
/// How long to wait for the remote to answer one file request.
const FILE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the remote has to deliver the clipboard content it announced.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Whether files are copied and pasted. Android refuses file names on its clipboard (the
/// app that puts them there is stopped with a `FileUriExposedException`).
const FILES: bool = !cfg!(target_os = "android");
/// How long a read of the local clipboard (or the walk of the files on it) may take
/// before the remote's request is answered with a failure.
const LOCAL_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// The clipboard types password managers put on secrets: KDE's password managers'
/// and KeePassXC's, and Windows' `ExcludeClipboardContentFromMonitorProcessing` (GDK
/// names a registered Windows format `application/x.windows.` and its name). macOS's
/// markers aren't visible through GDK: see [`PlatformClipboard`].
const CONCEALED_TYPES: &[&str] = &[
    "x-kde-passwordManagerHint",
    "application/x.windows.ExcludeClipboardContentFromMonitorProcessing",
];
/// The Windows formats that say whether the content may go into the clipboard history
/// and the cloud clipboard, by name and as GDK names them. Their data is a DWORD, 0 for
/// no: password managers put that on secrets, and such content isn't offered or sent to
/// the remote either. Other values don't conceal anything.
const OPT_OUT_TYPES: &[(&str, &str)] = &[
    (
        "CanIncludeInClipboardHistory",
        "application/x.windows.CanIncludeInClipboardHistory",
    ),
    (
        "CanUploadToCloudClipboard",
        "application/x.windows.CanUploadToCloudClipboard",
    ),
];

/// What the system clipboard reports that GDK doesn't, from the function given to
/// [`TransomView::set_platform_clipboard`]. On Windows the view asks the system itself
/// unless the application gives such a function.
///
/// On macOS GDK sees neither the markers password managers put on secrets
/// (`org.nspasteboard.ConcealedType`, which it maps to `application/octet-stream`)
/// nor pasteboard changes made while the application stays active. On Windows GDK
/// reports every change, but only once its main loop gets to it, and reads the
/// clipboard on a thread of its own: the clipboard's sequence number shows a change
/// GDK hasn't reported yet, or one made during a read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlatformClipboard {
    /// The content is marked concealed or transient (a password manager's secret):
    /// it is neither offered nor sent to the remote.
    pub concealed: bool,
    /// A counter that changes whenever the clipboard's content does (macOS:
    /// `NSPasteboard.changeCount`; Windows: the clipboard's sequence number). A change
    /// GDK didn't report is treated as a new copy: not served under the previous
    /// announcement, and on macOS announced. A read during which it changes isn't
    /// served.
    pub change_count: Option<i64>,
}

/// Without a function from the application: on Windows, what the system clipboard
/// holds now (its sequence number, and the marker for content clipboard monitors must
/// ignore, checked without opening the clipboard); elsewhere nothing.
fn system_clipboard() -> PlatformClipboard {
    #[cfg(windows)]
    {
        use transom_view_win32::clipboard::{has_format, sequence_number};
        PlatformClipboard {
            concealed: has_format("ExcludeClipboardContentFromMonitorProcessing"),
            // 0: this process can't see the clipboard (another window station).
            change_count: Some(sequence_number()).filter(|&n| n != 0).map(i64::from),
        }
    }
    #[cfg(not(windows))]
    PlatformClipboard::default()
}

/// Whether the system clipboard holds the registered Windows format `name` now (not
/// what GDK last saw). Always false elsewhere.
fn system_has_format(name: &str) -> bool {
    #[cfg(windows)]
    return transom_view_win32::clipboard::has_format(name);
    #[cfg(not(windows))]
    {
        let _ = name;
        false
    }
}

/// How GDK reports changes to the system clipboard, which decides what a change count
/// GDK hasn't seen means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reports {
    /// Every change, late (Windows). GDK's clipboard thread is told of each change and
    /// GDK's main loop reports it when it gets to it; meanwhile the count is ahead, and
    /// the clipboard holds something that wasn't announced: reads are refused until
    /// GDK's report, which announces it.
    ///
    /// While GDK holds a copy made in this process, the count is ignored: reads come
    /// from that copy, not the system clipboard, and another program's change is
    /// reported (ending the hold, and the reads started under it) before a read could
    /// return it. GDK writes such a copy to the system clipboard on its own thread,
    /// when it can open it (a second or more later if another program has it open),
    /// and moves the count by one for emptying it, one per format and more when Windows
    /// adds formats of its own; nothing reports when that's done. So the exact count
    /// macOS's own writes produce ([`Reports::Partial`]) can't be expected here.
    Late,
    /// Not every change (macOS): GDK checks the pasteboard only when the application
    /// becomes active. A change it didn't report is a copy made elsewhere: it's
    /// announced. GDK writes a copy made in this process once, after reporting it (one
    /// more), which is accepted.
    Partial,
}

impl Default for Reports {
    fn default() -> Self {
        if cfg!(windows) {
            Self::Late
        } else {
            Self::Partial
        }
    }
}

/// The platform's change count, as GDK's reports leave it.
#[derive(Debug, Default)]
struct Counts {
    reports: Reports,
    /// The count when GDK last reported a change.
    seen: Option<i64>,
}

impl Counts {
    /// GDK reported a change; the count is `now`.
    fn sync(&mut self, now: Option<i64>) {
        self.seen = now;
    }

    /// Whether the clipboard changed without GDK reporting it, the count being `now`.
    /// `local`: GDK holds a copy made in this process.
    fn unseen(&self, now: Option<i64>, local: bool) -> bool {
        if local && self.reports == Reports::Late {
            return false;
        }
        now.is_some() && now != self.seen
    }

    /// After a copy made in this process, reported at count `before`: accept `now` if
    /// it is GDK's own write of it (macOS: one more) and no other change.
    fn accept_own_write(&mut self, before: Option<i64>, now: Option<i64>) {
        let expected = before.and_then(|c| c.checked_add(1));
        if self.reports == Reports::Partial && expected.is_some() && now == expected {
            self.seen = expected;
        }
    }

    /// Whether a change GDK didn't report is announced (macOS: GDK may never report
    /// it) rather than left to GDK's report (Windows).
    fn announce_unseen(&self) -> bool {
        self.reports == Reports::Partial
    }
}

/// The clipboard when the remote asked for it, to tell whether what a read returns is
/// still what was asked for.
#[derive(Debug, Clone, Copy)]
struct AtRequest {
    count: Option<i64>,
    /// GDK held a copy made in this process: reads come from it.
    local: bool,
}

impl AtRequest {
    /// Whether nothing changed since, the count being `now`. A read of a copy made in
    /// this process comes from that copy whatever the count does (GDK writing it out
    /// moves it), and a change by another program ends the hold, which the read's
    /// epoch catches.
    fn unchanged(&self, now: Option<i64>) -> bool {
        self.local || self.count == now
    }
}

/// Whether a Windows history or cloud clipboard marker (see [`OPT_OUT_TYPES`]) with
/// this data says no: a DWORD 0. Data that can't be read (or too short) says no too.
fn opts_out(data: Option<&[u8]>) -> bool {
    data.and_then(|d| d.first_chunk::<4>())
        .is_none_or(|v| u32::from_le_bytes(*v) == 0)
}

type Probe = Rc<dyn Fn() -> PlatformClipboard>;

/// What a change of the session's focus calls for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusChange {
    /// Focus didn't change.
    None,
    /// Focus left: the remote may not read the local clipboard until it's back.
    Lost,
    /// Focus is back and nothing changed: the last announcement holds again.
    Restored,
    /// Focus is back and the local clipboard changed meanwhile: announce it.
    Announce,
    /// Focus is back and the remote copied last: apply what it copied, if that's
    /// still pending.
    ApplyRemote,
}

/// When the remote may read the local clipboard, and what to do when focus returns:
/// the bridge's bookkeeping, without GDK.
#[derive(Debug, Default)]
struct Gate {
    focused: bool,
    /// Bumped by everything that may change what a read of the local clipboard would
    /// send, or whether it may be sent: a local change, losing focus, a remote copy.
    /// A read started at one epoch is answered only if it's still the same one.
    epoch: u64,
    /// The epoch at which the last announcement was made (or restored).
    valid: Option<u64>,
    /// The last announcement still describes the local clipboard: no local change
    /// and no remote copy since.
    fresh: bool,
    /// The latest change was a local copy, not a remote one.
    local_newer: bool,
}

impl Gate {
    /// A new session: nothing announced yet.
    fn reset(&mut self, focused: bool) {
        *self = Self {
            focused,
            epoch: self.epoch + 1,
            ..Self::default()
        };
    }

    /// The local clipboard changed. Returns whether to announce it now (the session
    /// has focus); otherwise it's announced when focus returns.
    fn local_changed(&mut self) -> bool {
        self.epoch += 1;
        self.fresh = false;
        self.local_newer = true;
        self.focused
    }

    /// The remote copied something. Its format list supersedes ours (MS-RDPECLIP),
    /// so it no longer reads what we announced.
    fn remote_changed(&mut self) {
        self.epoch += 1;
        self.fresh = false;
        self.local_newer = false;
    }

    /// The local clipboard was announced to the remote.
    fn announced(&mut self) {
        self.valid = Some(self.epoch);
        self.fresh = true;
    }

    fn set_focus(&mut self, focused: bool) -> FocusChange {
        if focused == self.focused {
            return FocusChange::None;
        }
        self.focused = focused;
        // Either way, reads started before this point aren't answered.
        self.epoch += 1;
        if !focused {
            FocusChange::Lost
        } else if self.fresh {
            self.valid = Some(self.epoch);
            FocusChange::Restored
        } else if self.local_newer {
            FocusChange::Announce
        } else {
            FocusChange::ApplyRemote
        }
    }

    /// Whether the remote may read the local clipboard now.
    fn may_serve(&self) -> bool {
        self.focused && self.valid == Some(self.epoch)
    }

    /// Whether a read started at `epoch` may still be answered.
    fn still_valid(&self, epoch: u64) -> bool {
        self.may_serve() && self.epoch == epoch
    }
}

/// A local file offered to the remote: where it is, how it was described, and (on
/// Unix and Windows) which file it was, so that a different file put in its place
/// isn't read.
#[derive(Debug, Clone)]
struct LocalFile {
    path: PathBuf,
    desc: FileDescriptor,
    /// Device and inode when it was offered.
    #[cfg(unix)]
    id: (u64, u64),
    /// Volume and file ID when it was offered.
    #[cfg(windows)]
    id: transom_view_win32::fs::FileId,
}

#[derive(Default)]
struct State {
    mode: Option<ClipboardMode>,
    clipboard: Option<gdk::Clipboard>,
    handler: Option<glib::SignalHandlerId>,
    /// Counts sessions, so that work started for one never reaches the next.
    session: u64,
    gate: Gate,
    /// The remote formats on offer, those still to fetch, what's been fetched so far,
    /// and the fetch's timeout.
    offered: Vec<ClipFormat>,
    fetch: VecDeque<ClipFormat>,
    fetched: Vec<(ClipFormat, Vec<u8>)>,
    fetch_timeout: Option<glib::SourceId>,
    /// A remote clipboard change that arrived while unfocused, applied on focus.
    pending_remote: Option<Vec<ClipFormat>>,
    /// The provider we last put on the local clipboard.
    ours: Option<gdk::ContentProvider>,
    /// Local files offered to the remote (index = position in the descriptor we
    /// sent). Cleared whenever the clipboard content changes.
    local_files: Vec<LocalFile>,
    /// Remote reads in progress: of the local clipboard (one per format), and of
    /// local files (one per stream, at most `MAX_FILE_READS`).
    reading: HashSet<ClipFormat>,
    reading_files: HashSet<u32>,
    /// Outstanding remote file requests by stream id.
    file_waiters: HashMap<u32, async_channel::Sender<Option<Vec<u8>>>>,
    next_stream: u32,
    /// Where remote files are staged for this session (removed on stop), each
    /// download in a directory of its own, numbered.
    staging: Option<PathBuf>,
    next_download: u32,
    /// The application's view of the system clipboard, and its change count as GDK's
    /// reports leave it.
    probe: Option<Probe>,
    counts: Counts,
    /// What the Windows history and cloud clipboard markers on the local clipboard
    /// say, once read for its current content: whether they keep it from the remote.
    opt_out: Option<bool>,
}

impl State {
    fn cancel_fetch(&mut self) {
        self.offered.clear();
        self.fetch.clear();
        self.fetched.clear();
        if let Some(id) = self.fetch_timeout.take() {
            id.remove();
        }
    }
}

/// Per-view clipboard bridge.
#[derive(Clone, Default)]
pub struct ClipboardBridge(Rc<RefCell<State>>);

impl std::fmt::Debug for ClipboardBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardBridge").finish_non_exhaustive()
    }
}

impl ClipboardBridge {
    /// Start bridging for a new session.
    pub fn start(&self, view: &TransomView, mode: ClipboardMode) {
        self.stop();
        let cb = view.clipboard();
        let mut s = self.0.borrow_mut();
        s.mode = Some(mode);
        s.clipboard = Some(cb.clone());
        // "Focus" = the view (or a follower) is the focus widget of the active window
        // (has-focus), so switching to another window counts as leaving the session.
        s.gate.reset(view.session_has_focus());
        if mode.to_remote() {
            let weak = view.downgrade();
            let bridge = self.clone();
            s.handler = Some(cb.connect_changed(move |cb| {
                if let Some(view) = weak.upgrade() {
                    bridge.local_changed(&view, cb);
                }
            }));
            drop(s);
            self.local_changed(view, &cb);
        }
    }

    pub fn stop(&self) {
        let mut s = self.0.borrow_mut();
        if let (Some(cb), Some(id)) = (s.clipboard.take(), s.handler.take()) {
            cb.disconnect(id);
        }
        s.mode = None;
        s.session += 1;
        s.gate.reset(false);
        s.cancel_fetch();
        s.pending_remote = None;
        s.local_files.clear();
        s.reading.clear();
        s.reading_files.clear();
        s.file_waiters.clear(); // wakes pending downloads with an error
        s.opt_out = None;
        if let Some(dir) = s.staging.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    pub fn set_probe(&self, probe: Probe) {
        self.0.borrow_mut().probe = Some(probe);
    }

    fn platform(&self) -> PlatformClipboard {
        let probe = self.0.borrow().probe.clone();
        probe.map_or_else(system_clipboard, |p| p())
    }

    /// GDK reported a change: note the platform's change count. Returns it.
    fn sync_platform(&self) -> Option<i64> {
        let count = self.platform().change_count;
        self.0.borrow_mut().counts.sync(count);
        count
    }

    /// After a copy made in this process: accept the change count GDK's own write
    /// produced, one more than `before`, and no other. GDK on macOS (4.24) reports
    /// such a copy before writing it to the pasteboard, then writes it with one
    /// `clearContents` (one change). Reads of a copy made in this process come from
    /// GDK's own provider, not the pasteboard. Any other count means another
    /// application wrote as well: it stays unseen, so the next request is refused
    /// and the clipboard announced again. (Windows needs none of this: see
    /// [`Reports::Late`].)
    fn accept_own_write(&self, before: Option<i64>) {
        let now = self.platform().change_count;
        self.0.borrow_mut().counts.accept_own_write(before, now);
    }

    /// The platform clipboard changed without GDK reporting it (yet).
    fn changed_unseen(&self, cb: &gdk::Clipboard) -> bool {
        let now = self.platform().change_count;
        self.0.borrow().counts.unseen(now, cb.is_local())
    }

    /// The clipboard as a read started now would find it.
    fn at_request(&self, cb: &gdk::Clipboard) -> AtRequest {
        AtRequest {
            count: self.platform().change_count,
            local: cb.is_local(),
        }
    }

    fn concealed(&self, cb: &gdk::Clipboard) -> bool {
        let f = cb.formats();
        if CONCEALED_TYPES.iter().any(|t| f.contain_mime_type(t)) {
            return true;
        }
        // On Windows also what the system clipboard holds now, which GDK may not have
        // seen yet; but not while GDK holds a copy made in this process: reads come from
        // that, and the system clipboard holds what was there before until GDK has
        // written it.
        let system = !(cb.is_local() && self.0.borrow().counts.reports == Reports::Late);
        if system && self.platform().concealed {
            return true;
        }
        // A history or cloud clipboard marker, unless it was read for this content and
        // doesn't say no.
        let marked = OPT_OUT_TYPES
            .iter()
            .any(|(name, mime)| f.contain_mime_type(mime) || (system && system_has_format(name)));
        marked && self.0.borrow().opt_out != Some(false)
    }

    /// Whether the clipboard has history or cloud clipboard markers GDK can read that
    /// haven't been read for its current content.
    fn opt_out_unread(&self, cb: &gdk::Clipboard) -> bool {
        let f = cb.formats();
        self.0.borrow().opt_out.is_none()
            && OPT_OUT_TYPES
                .iter()
                .any(|(_, mime)| f.contain_mime_type(mime))
    }

    /// The clipboard holds what we published from the remote.
    fn holds_ours(&self, cb: &gdk::Clipboard) -> bool {
        let ours = self.0.borrow().ours.clone();
        ours.is_some() && cb.content() == ours
    }

    fn local_formats(&self, cb: &gdk::Clipboard) -> Vec<ClipFormat> {
        if self.concealed(cb) {
            return Vec::new();
        }
        let f = cb.formats();
        let mut out = Vec::new();
        if f.contain_mime_type("text/plain;charset=utf-8")
            || f.contain_mime_type("text/plain")
            || f.contains_type(glib::Type::STRING)
        {
            out.push(ClipFormat::Text);
        }
        if f.contain_mime_type("text/html") {
            out.push(ClipFormat::Html);
        }
        if FILES
            && (f.contains_type(gdk::FileList::static_type())
                || f.contain_mime_type("text/uri-list"))
        {
            out.push(ClipFormat::Files);
        }
        // Only images [`read_local_image`] reads: GDK lists a texture for any image
        // type it could decode (GIF, WebP, …), but those aren't size-checked before
        // decoding, so they aren't offered.
        if LOCAL_IMAGE_TYPES.iter().any(|t| f.contain_mime_type(t))
            || (cb.is_local() && f.contains_type(gdk::Texture::static_type()))
        {
            out.push(ClipFormat::Png);
            out.push(ClipFormat::Dib);
        }
        out
    }

    fn local_changed(&self, view: &TransomView, cb: &gdk::Clipboard) {
        let before = self.sync_platform();
        self.0.borrow_mut().opt_out = None;
        let own_write = self.0.borrow().counts.reports == Reports::Partial;
        if own_write && cb.is_local() && before.is_some() {
            // GDK writes a copy made in this process to the system clipboard right
            // after reporting it: accept the count that write produces once it has.
            let bridge = self.clone();
            glib::idle_add_local_once(move || bridge.accept_own_write(before));
        }
        // Our own publication of remote content: the remote has it already, and it
        // isn't offered back (nor read back: GDK would decode a remote image).
        if self.holds_ours(cb) {
            return;
        }
        let announce = {
            let mut s = self.0.borrow_mut();
            // The files offered before are gone: not readable by index any more.
            s.local_files.clear();
            // The local copy is newer than a remote change still pending or being
            // fetched (focus can return before GDK reports the copy): that must not
            // replace it.
            s.pending_remote = None;
            s.cancel_fetch();
            s.gate.local_changed()
        };
        // Copies made in other apps while this session is in the background aren't
        // offered to the remote until the user comes back to it.
        if announce {
            self.announce(view, cb);
        } else {
            tracing::debug!("local clipboard changed; announced when the session gets focus");
        }
    }

    fn announce(&self, view: &TransomView, cb: &gdk::Clipboard) {
        if self.opt_out_unread(cb) {
            self.announce_after_markers(view, cb);
            return;
        }
        let formats = self.local_formats(cb);
        {
            let mut s = self.0.borrow_mut();
            s.local_files.clear();
            s.gate.announced();
        }
        tracing::debug!(?formats, "announcing local clipboard");
        view.send_command(EngineCommand::ClipboardLocalFormats(formats));
    }

    /// [`announce`](Self::announce) once the clipboard's history and cloud clipboard
    /// markers are read (GDK reads on its own thread; reading them here could block the
    /// main loop on the program that copied). Until then nothing is offered and the
    /// remote's requests are refused; if the clipboard or the focus changes meanwhile,
    /// that change's own announcement is made instead.
    fn announce_after_markers(&self, view: &TransomView, cb: &gdk::Clipboard) {
        let (session, epoch) = {
            let mut s = self.0.borrow_mut();
            s.local_files.clear();
            (s.session, s.gate.epoch)
        };
        let (bridge, view, cb) = (self.clone(), view.clone(), cb.clone());
        glib::spawn_future_local(async move {
            let opt_out = glib::future_with_timeout(LOCAL_READ_TIMEOUT, read_opt_out(&cb))
                .await
                .unwrap_or(true);
            {
                let mut s = bridge.0.borrow_mut();
                if s.session != session || s.gate.epoch != epoch {
                    return;
                }
                s.opt_out = Some(opt_out);
            }
            if opt_out {
                tracing::debug!("the local clipboard is kept from the history or cloud clipboard");
            }
            bridge.announce(&view, &cb);
        });
    }

    /// The keyboard focus of the session's view or of one of its followers changed.
    pub fn focus_changed(&self, view: &TransomView) {
        let focused = view.session_has_focus();
        let (mode, cb) = {
            let s = self.0.borrow();
            (s.mode, s.clipboard.clone())
        };
        let (Some(mode), Some(cb)) = (mode, cb) else {
            return;
        };
        // macOS: a pasteboard change GDK didn't report is a copy made elsewhere. (On
        // Windows GDK reports it, late: that report announces it.)
        let announce_unseen = self.0.borrow().counts.announce_unseen();
        if focused && mode.to_remote() && announce_unseen && self.changed_unseen(&cb) {
            self.local_changed(view, &cb);
        }
        let change = self.0.borrow_mut().gate.set_focus(focused);
        if change != FocusChange::None {
            tracing::debug!(focused, ?change, "session focus");
        }
        match change {
            FocusChange::None | FocusChange::Lost | FocusChange::Restored => {}
            FocusChange::Announce => {
                // The local copy is newer than whatever the remote offered before.
                {
                    let mut s = self.0.borrow_mut();
                    s.pending_remote = None;
                    s.cancel_fetch();
                }
                if mode.to_remote() {
                    self.announce(view, &cb);
                }
            }
            FocusChange::ApplyRemote => {
                let pending = self.0.borrow_mut().pending_remote.take();
                if let Some(formats) = pending {
                    self.fetch_remote(view, formats);
                }
            }
        }
    }

    /// Whether the remote may read the local clipboard: the session has focus, the
    /// content is what we announced (at `epoch`, for a read already started), it
    /// isn't concealed, and it isn't what we published from the remote.
    fn may_serve(&self, cb: &gdk::Clipboard, epoch: Option<u64>) -> bool {
        let gate = {
            let s = self.0.borrow();
            match epoch {
                Some(e) => s.gate.still_valid(e),
                None => s.gate.may_serve(),
            }
        };
        let ok = gate && !self.changed_unseen(cb) && !self.holds_ours(cb) && !self.concealed(cb);
        if !ok {
            tracing::debug!(
                "not answering the remote's clipboard request (no focus, changed, concealed or its own)"
            );
        }
        ok
    }

    /// The remote asks for our clipboard in `format`.
    pub fn data_requested(&self, view: &TransomView, format: ClipFormat) {
        let refuse = || view.send_command(EngineCommand::ClipboardReply { format, data: None });
        let (mode, cb) = {
            let s = self.0.borrow();
            (s.mode, s.clipboard.clone())
        };
        let (Some(mode), Some(cb)) = (mode, cb) else {
            refuse();
            return;
        };
        if !mode.to_remote() {
            refuse();
            return;
        }
        if self.changed_unseen(&cb) {
            // What the clipboard holds now was never announced. macOS: announce it (if
            // the session has focus) instead of answering for the old content. Windows:
            // GDK hasn't reported it yet; its report announces it.
            if self.0.borrow().counts.announce_unseen() {
                self.local_changed(view, &cb);
            }
            refuse();
            return;
        }
        if !self.may_serve(&cb, None) {
            refuse();
            return;
        }
        let at_request = self.at_request(&cb);
        let (epoch, session) = {
            let mut s = self.0.borrow_mut();
            if !s.reading.insert(format) {
                drop(s);
                tracing::debug!(?format, "the remote is already reading this format");
                refuse();
                return;
            }
            (s.gate.epoch, s.session)
        };
        let view = view.clone();
        let bridge = self.clone();
        // Reads are bounded: an application that never delivers its clipboard mustn't
        // keep this format busy (and every later request for it refused).
        let timed_out = |format| {
            tracing::debug!(?format, "local clipboard read timed out");
        };
        glib::spawn_future_local(async move {
            if format == ClipFormat::Files {
                let mut files = match glib::future_with_timeout(
                    LOCAL_READ_TIMEOUT,
                    read_local_files(&cb),
                )
                .await
                {
                    Ok(files) => files.unwrap_or_default(),
                    Err(_) => {
                        timed_out(format);
                        Vec::new()
                    }
                };
                if !bridge.finish_read(session, format) {
                    return;
                }
                if !bridge.still_current(&cb, epoch, at_request) {
                    files.clear();
                }
                let descriptors: Vec<FileDescriptor> =
                    files.iter().map(|f| f.desc.clone()).collect();
                tracing::debug!(count = descriptors.len(), "offering local files");
                bridge.0.borrow_mut().local_files = files;
                let data =
                    (!descriptors.is_empty()).then(|| clipboard::encode_file_group(&descriptors));
                view.send_command(EngineCommand::ClipboardReply { format, data });
                return;
            }
            let mut data = match glib::future_with_timeout(
                LOCAL_READ_TIMEOUT,
                read_local(&cb, format),
            )
            .await
            {
                Ok(data) => data,
                Err(_) => {
                    timed_out(format);
                    None
                }
            };
            if !bridge.finish_read(session, format) {
                return;
            }
            // Reads are asynchronous: what they return may already be a newer copy (a
            // password the user copied meanwhile, or focus may have gone), which must
            // not reach the remote.
            if data.is_none() {
                tracing::debug!(?format, "could not read local clipboard");
            } else if !bridge.still_current(&cb, epoch, at_request) {
                data = None;
            }
            view.send_command(EngineCommand::ClipboardReply { format, data });
        });
    }

    /// Whether what a read started at `epoch` returned may be sent: it still
    /// [may be served](Self::may_serve), and the platform's change count hasn't moved
    /// since the request. GDK on Windows reads on a thread of its own, and a copy made meanwhile
    /// is what it reads, though its main loop reports it only later: the count shows
    /// that copy (every change moves it; rendering data on request doesn't).
    fn still_current(&self, cb: &gdk::Clipboard, epoch: u64, at_request: AtRequest) -> bool {
        let unchanged = at_request.unchanged(self.platform().change_count);
        if !unchanged {
            tracing::debug!("the local clipboard changed during the remote's read");
        }
        self.may_serve(cb, Some(epoch)) && unchanged
    }

    /// A read for `session` finished: whether that session is still the current one
    /// (otherwise there's no one to answer).
    fn finish_read(&self, session: u64, format: ClipFormat) -> bool {
        let mut s = self.0.borrow_mut();
        if s.session != session {
            return false;
        }
        s.reading.remove(&format);
        true
    }

    /// The remote clipboard changed.
    pub fn remote_formats(&self, view: &TransomView, formats: Vec<ClipFormat>) {
        {
            let mut s = self.0.borrow_mut();
            let Some(mode) = s.mode else {
                return;
            };
            // The remote's copy supersedes ours: it reads neither what we announced
            // nor the files in it, and an older remote change still pending is moot.
            s.gate.remote_changed();
            s.local_files.clear();
            s.pending_remote = None;
            s.cancel_fetch();
            if !mode.from_remote() || formats.is_empty() {
                return;
            }
            if !s.gate.focused {
                // Applied when the session gets focus back (latest change wins).
                s.pending_remote = Some(formats);
                return;
            }
        }
        self.fetch_remote(view, formats);
    }

    /// Fetch the remote's clipboard: files, text, HTML, and the best image format.
    fn fetch_remote(&self, view: &TransomView, formats: Vec<ClipFormat>) {
        let mut want: VecDeque<ClipFormat> =
            [ClipFormat::Files, ClipFormat::Text, ClipFormat::Html]
                .into_iter()
                .filter(|f| formats.contains(f) && (FILES || *f != ClipFormat::Files))
                .collect();
        if formats.contains(&ClipFormat::Png) {
            want.push_back(ClipFormat::Png);
        } else if formats.contains(&ClipFormat::Dib) {
            want.push_back(ClipFormat::Dib);
        }
        let first = {
            let mut s = self.0.borrow_mut();
            s.cancel_fetch();
            let first = want.front().copied();
            s.fetch = want;
            s.offered = formats;
            if first.is_some() {
                // A remote that never delivers mustn't leave the fetch hanging, nor
                // deliver much later.
                let weak = Rc::downgrade(&self.0);
                s.fetch_timeout = Some(glib::timeout_add_local_once(FETCH_TIMEOUT, move || {
                    if let Some(state) = weak.upgrade() {
                        let mut s = state.borrow_mut();
                        s.fetch_timeout = None; // this source is done
                        if !s.fetch.is_empty() {
                            tracing::warn!("the remote didn't deliver its clipboard in time");
                            s.cancel_fetch();
                        }
                    }
                }));
            }
            first
        };
        if let Some(f) = first {
            view.send_command(EngineCommand::ClipboardRequest(f));
        }
    }

    /// A requested remote format arrived.
    pub fn remote_data(&self, view: &TransomView, format: ClipFormat, data: Option<Vec<u8>>) {
        let mut s = self.0.borrow_mut();
        if s.fetch.front() != Some(&format) {
            return; // stale (the remote clipboard changed meanwhile)
        }
        if !s.gate.focused {
            // Focus left while the remote was answering: what it sends mustn't replace
            // the local clipboard while the user is elsewhere. Fetched again when the
            // session gets focus back.
            tracing::debug!("session lost focus during the remote clipboard transfer");
            let offered = std::mem::take(&mut s.offered);
            s.cancel_fetch();
            s.pending_remote = Some(offered);
            return;
        }
        s.fetch.pop_front();
        if let Some(d) = data.filter(|d| d.len() <= MAX_CLIP_BYTES) {
            s.fetched.push((format, d));
        }
        if let Some(next) = s.fetch.front().copied() {
            drop(s);
            view.send_command(EngineCommand::ClipboardRequest(next));
            return;
        }
        let fetched = std::mem::take(&mut s.fetched);
        s.cancel_fetch();
        let (Some(cb), session) = (s.clipboard.clone(), s.session) else {
            return;
        };
        drop(s);
        let providers: Vec<gdk::ContentProvider> = fetched
            .into_iter()
            .filter_map(|(f, d)| match f {
                ClipFormat::Files => self.files_provider(view, &d, session),
                _ => provider_for(f, d),
            })
            .collect();
        if providers.is_empty() {
            return;
        }
        let union = gdk::ContentProvider::new_union(&providers);
        self.0.borrow_mut().ours = Some(union.clone());
        // (Its change count is accepted by `local_changed`, which this triggers.)
        if let Err(e) = cb.set_content(Some(&union)) {
            tracing::warn!("setting local clipboard: {e}");
        }
    }
}

impl ClipboardBridge {
    /// The remote asks for (part of) one of the local files we offered.
    pub fn file_requested(
        &self,
        view: &TransomView,
        read: u64,
        stream_id: u32,
        index: u32,
        range: FileRange,
    ) {
        // Only files from the list sent for the current clipboard content (it's
        // cleared when that changes), one read per stream at a time, and only a few
        // streams at once: the remote picks the ids, and each read holds a chunk of a
        // file in memory (the engine limits them the same way, until each answer is
        // sent). Focus isn't needed: the list was read and sent while the session had
        // focus, these are files the user offered, and a paste in progress may
        // continue while the user is elsewhere.
        let (entry, session) = {
            let mut s = self.0.borrow_mut();
            let entry = s.local_files.get(index as usize).cloned();
            let entry = entry.filter(|_| {
                s.reading_files.len() < MAX_FILE_READS && s.reading_files.insert(stream_id)
            });
            (entry, s.session)
        };
        let Some(entry) = entry else {
            view.send_command(EngineCommand::ClipboardFileReply { read, data: None });
            return;
        };
        let view = view.clone();
        let bridge = self.clone();
        glib::spawn_future_local(async move {
            let data = match range {
                FileRange::Size => Some(entry.desc.size.to_le_bytes().to_vec()),
                FileRange::Bytes { offset, len } if !entry.desc.is_dir => {
                    gio::spawn_blocking(move || read_range(&entry, offset, len))
                        .await
                        .ok()
                        .flatten()
                }
                FileRange::Bytes { .. } => None,
            };
            {
                let mut s = bridge.0.borrow_mut();
                if s.session != session {
                    return;
                }
                s.reading_files.remove(&stream_id);
            }
            view.send_command(EngineCommand::ClipboardFileReply { read, data });
        });
    }

    /// Data for a remote file request arrived.
    pub fn file_data(&self, stream_id: u32, data: Option<Vec<u8>>) {
        if let Some(tx) = self.0.borrow_mut().file_waiters.remove(&stream_id) {
            let _ = tx.try_send(data);
        }
    }

    async fn request_file(
        &self,
        view: &TransomView,
        session: u64,
        index: u32,
        range: FileRange,
    ) -> Option<Vec<u8>> {
        let (tx, rx) = async_channel::bounded(1);
        let stream_id = {
            let mut s = self.0.borrow_mut();
            // Indices from one session's file list mean nothing to the next server.
            if s.session != session {
                tracing::warn!("files copied in an earlier session can't be fetched");
                return None;
            }
            s.next_stream = s.next_stream.wrapping_add(1);
            let id = s.next_stream;
            s.file_waiters.insert(id, tx);
            id
        };
        view.send_command(EngineCommand::ClipboardFileRequest {
            stream_id,
            index,
            range,
        });
        // A remote that never answers (or a session that ended) mustn't hang the
        // application that's pasting.
        let reply = glib::future_with_timeout(FILE_REQUEST_TIMEOUT, rx.recv()).await;
        self.0.borrow_mut().file_waiters.remove(&stream_id);
        match reply {
            Ok(r) => r.ok().flatten(),
            Err(_) => {
                tracing::warn!(stream_id, "remote didn't answer a file request");
                None
            }
        }
    }

    fn files_provider(
        &self,
        view: &TransomView,
        data: &[u8],
        session: u64,
    ) -> Option<gdk::ContentProvider> {
        let files = clipboard::decode_file_group_indexed(data)?;
        if files.is_empty() {
            return None;
        }
        tracing::debug!(count = files.len(), "remote offers files");
        let bridge = self.clone();
        let view = view.downgrade();
        let fetch: remote_files::Fetch = Rc::new(move || {
            let (bridge, view, files) = (bridge.clone(), view.clone(), files.clone());
            Box::pin(async move {
                let view = view
                    .upgrade()
                    .ok_or_else(|| "the remote session has ended".to_string())?;
                bridge.download(&view, &files, session).await
            })
        });
        Some(remote_files::RemoteFiles::new(fetch).upcast())
    }

    /// Download the remote files into this session's staging directory and return
    /// the top-level paths. Only from the session that offered them, and only what
    /// fits a [`DownloadBudget`]: sizes past it (the remote declares them, up to
    /// `u64::MAX`) are refused before anything is written, or as soon as the remote
    /// reports a size it didn't declare. What a failed download wrote is removed.
    async fn download(
        &self,
        view: &TransomView,
        files: &[(u32, FileDescriptor)],
        session: u64,
    ) -> Result<Vec<PathBuf>, String> {
        let root = {
            let mut s = self.0.borrow_mut();
            if s.session != session {
                tracing::warn!("files copied in an earlier session can't be fetched");
                return Err("the files were copied in an earlier remote session".into());
            }
            let base = s.staging.get_or_insert_with(new_staging_dir).clone();
            s.next_download = s.next_download.wrapping_add(1);
            base.join(format!("{}", s.next_download))
        };
        // A directory of its own, made here (never one an earlier paste uses), so a
        // failed download removes only what it wrote.
        root.parent()
            .map_or(Ok(()), create_private_dir)
            .and_then(|()| new_private_dir(&root))
            .map_err(|e| format!("couldn't stage the remote files: {e}"))?;
        let result = self.download_into(view, files, session, &root).await;
        if result.is_err()
            && let Err(e) = std::fs::remove_dir_all(&root)
        {
            tracing::warn!(
                "couldn't remove a refused paste's files from {}: {e}",
                root.display()
            );
        }
        result
    }

    async fn download_into(
        &self,
        view: &TransomView,
        files: &[(u32, FileDescriptor)],
        session: u64,
        root: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        const CHUNK: u32 = 4 * 1024 * 1024;
        let failed = || "remote file transfer failed".to_string();
        let too_large = || {
            format!(
                "the remote files are too large to paste here: at most {} GiB at once, \
                 leaving at least {} GiB free on the disk",
                clipboard::MAX_DOWNLOAD_BYTES >> 30,
                clipboard::DOWNLOAD_FREE_RESERVE >> 30
            )
        };
        let mut budget = staging_budget(free_space(root));
        let declared = || files.iter().filter(|(_, d)| !d.is_dir).map(|(_, d)| d.size);
        if !budget.fits(declared()) {
            tracing::warn!(count = files.len(), "remote files too large to stage");
            return Err(too_large());
        }
        // Other downloads starting while this one runs count it as written already.
        let mut promise = StagingPromise::default();
        promise.add(declared().sum());
        let mut top = Vec::new();
        for &(i, ref d) in files {
            let path = root.join(&d.path);
            let first = root.join(d.path.split('/').next().unwrap_or(&d.path));
            if !top.contains(&first) {
                top.push(first);
            }
            if d.is_dir {
                create_private_dir(&path).map_err(|_| failed())?;
                continue;
            }
            if let Some(parent) = path.parent() {
                create_private_dir(parent).map_err(|_| failed())?;
            }
            let size = if d.size > 0 {
                d.size
            } else {
                let b = self
                    .request_file(view, session, i, FileRange::Size)
                    .await
                    .ok_or_else(failed)?;
                u64::from_le_bytes(
                    b.get(..8)
                        .and_then(|b| b.try_into().ok())
                        .ok_or_else(failed)?,
                )
            };
            // Declared sizes were checked above; a size reported only now is taken
            // from what is left.
            if !budget.take(size) {
                tracing::warn!(path = %d.path, size, "remote file too large to stage");
                return Err(too_large());
            }
            if d.size == 0 {
                promise.add(size);
            }
            let mut out = std::fs::File::create(&path).map_err(|_| failed())?;
            let mut offset = 0u64;
            while offset < size {
                // In u64 first: (size - offset) as u32 wraps for files over 4 GiB.
                let len = u64::from(CHUNK).min(size - offset) as u32;
                let chunk = self
                    .request_file(view, session, i, FileRange::Bytes { offset, len })
                    .await
                    .ok_or_else(failed)?;
                // Short, empty or oversized answers are errors, not the end of the file:
                // a truncated file must not look like a successful paste.
                if chunk.is_empty() || chunk.len() > len as usize {
                    tracing::warn!(path = %d.path, offset, "remote file transfer failed");
                    return Err(failed());
                }
                std::io::Write::write_all(&mut out, &chunk).map_err(|_| failed())?;
                offset += chunk.len() as u64;
                promise.written(chunk.len() as u64);
            }
        }
        tracing::debug!(root = %root.display(), "remote files staged");
        Ok(top)
    }
}

thread_local! {
    /// Bytes downloads in progress may still write, by what their budgets allowed.
    /// They all stage in the user's cache directory, whose free space doesn't show
    /// them yet: a download starting meanwhile doesn't count them as free.
    static STAGING_PROMISED: Cell<u64> = const { Cell::new(0) };
}

/// One download's part of [`STAGING_PROMISED`], given back as it's written and, the
/// rest, when the download ends (or fails).
#[derive(Default)]
struct StagingPromise(u64);

impl StagingPromise {
    fn add(&mut self, bytes: u64) {
        self.0 = self.0.saturating_add(bytes);
        STAGING_PROMISED.set(STAGING_PROMISED.get().saturating_add(bytes));
    }

    fn written(&mut self, bytes: u64) {
        let bytes = bytes.min(self.0);
        self.0 -= bytes;
        STAGING_PROMISED.set(STAGING_PROMISED.get().saturating_sub(bytes));
    }
}

impl Drop for StagingPromise {
    fn drop(&mut self) {
        self.written(self.0);
    }
}

/// The [`DownloadBudget`] for a download staged where `free` bytes are free, less
/// what downloads already running may still write there.
fn staging_budget(free: Option<u64>) -> DownloadBudget {
    DownloadBudget::new(free.map(|f| f.saturating_sub(STAGING_PROMISED.get())))
}

/// Bytes free on the filesystem holding `path`, if the system says.
fn free_space(path: &Path) -> Option<u64> {
    let attr = gio::FILE_ATTRIBUTE_FILESYSTEM_FREE.as_str();
    let info = gio::File::for_path(path)
        .query_filesystem_info(attr, gio::Cancellable::NONE)
        .ok()?;
    info.has_attribute(attr)
        .then(|| info.attribute_uint64(attr))
}

/// A new staging directory for this session's remote files, 0700. Leftovers of
/// sessions that ended without cleaning up (a crash) are removed after a day.
fn new_staging_dir() -> PathBuf {
    let base = glib::user_cache_dir().join("transom").join("clipboard");
    if let Ok(entries) = std::fs::read_dir(&base) {
        let day = std::time::Duration::from_secs(24 * 3600);
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > day);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    base.join(format!(
        "{}-{:x}",
        std::process::id(),
        glib::monotonic_time()
    ))
}

/// `create_dir_all`, with the new directories readable by this user only.
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(path)
}

/// A new directory readable by this user only; an error if `path` exists.
fn new_private_dir(path: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(path)
}

/// How many bytes a request for `len` bytes at `offset` of a file offered with
/// `size` bytes may read: at most [`MAX_FILE_CHUNK`], and nothing past `size`.
fn readable_len(size: u64, offset: u64, len: u32) -> u32 {
    size.saturating_sub(offset)
        .min(u64::from(len.min(MAX_FILE_CHUNK))) as u32
}

/// Open a file we offered, if it is still the regular file that was offered (by device
/// and inode on Unix, volume and file ID on Windows) and not a link put in its place
/// (which isn't followed).
fn open_offered(f: &LocalFile) -> Option<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        // O_NONBLOCK: a FIFO put in its place can't block the open (it's refused
        // below); it has no effect on regular files.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&f.path)
            .ok()?;
        let m = file.metadata().ok()?;
        (m.is_file() && (m.dev(), m.ino()) == f.id).then_some(file)
    }
    #[cfg(windows)]
    {
        // A link or junction put in its place is opened itself, not followed, and
        // refused, as is a different file.
        transom_view_win32::fs::open_file(&f.path, f.id).ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = f;
        None
    }
}

fn read_range(f: &LocalFile, offset: u64, len: u32) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = open_offered(f)?;
    let len = readable_len(f.desc.size, offset, len);
    let mut buf = Vec::with_capacity(len as usize);
    if len > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.take(u64::from(len)).read_to_end(&mut buf).ok()?;
    }
    Some(buf)
}

/// Expand the paths on the local clipboard into the files to offer: directories are
/// walked; symbolic links and special files (FIFOs, devices, sockets) are skipped,
/// so only what is really in the copied folders is offered.
///
/// The walk goes through folder handles: each folder is opened without following a
/// link, checked to be the one just looked at, and listed and descended from that
/// handle, so a folder swapped for a link meanwhile isn't followed. (On Windows the
/// folders are also held so that they can't be renamed or replaced during the walk:
/// see `transom_view_win32::fs`.)
#[cfg(any(unix, windows))]
fn walk_roots(roots: &[PathBuf]) -> Vec<LocalFile> {
    let mut walk = Walk::default();
    for r in roots {
        walk.root(r);
    }
    if walk.skipped > 0 {
        tracing::debug!(
            skipped = walk.skipped,
            "not offering symbolic links or special files"
        );
    }
    walk.out
}

#[cfg(any(unix, windows))]
#[derive(Default)]
struct Walk {
    out: Vec<LocalFile>,
    skipped: usize,
}

#[cfg(unix)]
impl Walk {
    /// A path the user copied. It's looked at by path, which needs only search
    /// permission on its folder (as any file the user picked); a folder is then opened
    /// without following a link, checked to be the one looked at, and walked from
    /// that handle.
    fn root(&mut self, path: &Path) {
        use rustix::fs::{Mode, OFlags};
        use std::os::unix::fs::MetadataExt;
        if self.out.len() >= clipboard::MAX_FILES {
            return;
        }
        let Some(name) = path.file_name() else {
            return;
        };
        let rel = name.to_string_lossy().into_owned();
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        let id = (meta.dev(), meta.ino());
        let ft = meta.file_type();
        if ft.is_file() {
            self.out.push(LocalFile {
                path: path.to_path_buf(),
                desc: FileDescriptor {
                    path: rel,
                    size: meta.len(),
                    is_dir: false,
                },
                id,
            });
        } else if ft.is_dir() {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::open(path, flags, Mode::empty())
                .ok()
                .filter(|fd| rustix::fs::fstat(fd).is_ok_and(|st| stat_id(&st) == id));
            let Some(fd) = fd else {
                self.skipped += 1; // swapped for something else since
                return;
            };
            self.out.push(LocalFile {
                path: path.to_path_buf(),
                desc: FileDescriptor {
                    path: rel.clone(),
                    size: 0,
                    is_dir: true,
                },
                id,
            });
            self.dir(&fd, path, &rel);
        } else {
            self.skipped += 1;
        }
    }

    /// `name` in the directory open at `dir` (at `path`, offered as `rel`): a regular
    /// file is listed, a directory listed and walked, anything else skipped.
    fn entry(
        &mut self,
        dir: std::os::fd::BorrowedFd<'_>,
        name: &std::ffi::OsStr,
        path: PathBuf,
        rel: String,
    ) {
        use rustix::fs::{AtFlags, FileType};
        if self.out.len() >= clipboard::MAX_FILES {
            return;
        }
        let Ok(st) = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
            return;
        };
        let id = stat_id(&st);
        match FileType::from_raw_mode(st.st_mode) {
            FileType::RegularFile => self.out.push(LocalFile {
                path,
                desc: FileDescriptor {
                    path: rel,
                    size: u64::try_from(st.st_size).unwrap_or(0),
                    is_dir: false,
                },
                id,
            }),
            FileType::Directory => {
                let Some(fd) = open_dir(dir, name, id) else {
                    self.skipped += 1; // swapped for something else since
                    return;
                };
                self.out.push(LocalFile {
                    path: path.clone(),
                    desc: FileDescriptor {
                        path: rel.clone(),
                        size: 0,
                        is_dir: true,
                    },
                    id,
                });
                self.dir(&fd, &path, &rel);
            }
            _ => self.skipped += 1,
        }
    }

    /// Walk the entries of the directory open at `fd` (at `path`, offered as `rel`).
    fn dir(&mut self, fd: &std::os::fd::OwnedFd, path: &Path, rel: &str) {
        use std::os::fd::AsFd;
        use std::os::unix::ffi::OsStrExt;
        let Ok(entries) = rustix::fs::Dir::read_from(fd) else {
            return;
        };
        let mut names: Vec<std::ffi::OsString> = entries
            .flatten()
            .map(|e| std::ffi::OsStr::from_bytes(e.file_name().to_bytes()).to_owned())
            .filter(|n| n != "." && n != "..")
            .collect();
        names.sort();
        for n in names {
            let rel = format!("{rel}/{}", n.to_string_lossy());
            self.entry(fd.as_fd(), &n, path.join(&n), rel);
        }
    }
}

/// Open the directory `name` in `dir` without following a link, if it's still the
/// directory `id` that was looked at.
#[cfg(unix)]
fn open_dir(
    dir: std::os::fd::BorrowedFd<'_>,
    name: &std::ffi::OsStr,
    id: (u64, u64),
) -> Option<std::os::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).ok()?;
    (stat_id(&rustix::fs::fstat(&fd).ok()?) == id).then_some(fd)
}

/// Device and inode, as std's `MetadataExt` gives them (what `open_offered` compares).
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // dev_t and ino_t differ between platforms
fn stat_id(st: &rustix::fs::Stat) -> (u64, u64) {
    (st.st_dev as u64, st.st_ino as u64)
}

#[cfg(windows)]
impl Walk {
    /// A path the user copied: opened without following a link at its end (a folder is
    /// held open, and walked from that handle).
    fn root(&mut self, path: &Path) {
        if self.out.len() >= clipboard::MAX_FILES {
            return;
        }
        let Some(name) = path.file_name() else {
            return;
        };
        let Ok(entry) = transom_view_win32::fs::open(path) else {
            return;
        };
        self.entry(
            entry,
            path.to_path_buf(),
            name.to_string_lossy().into_owned(),
        );
    }

    /// An entry at `path`, offered as `rel`: a regular file is listed, a folder listed
    /// and walked, anything else (links, junctions, devices) skipped.
    fn entry(&mut self, entry: transom_view_win32::fs::Entry, path: PathBuf, rel: String) {
        use transom_view_win32::fs::Entry;
        match entry {
            Entry::File { id, size } => self.out.push(LocalFile {
                path,
                desc: FileDescriptor {
                    path: rel,
                    size,
                    is_dir: false,
                },
                id,
            }),
            Entry::Dir(dir) => {
                self.out.push(LocalFile {
                    path: path.clone(),
                    desc: FileDescriptor {
                        path: rel.clone(),
                        size: 0,
                        is_dir: true,
                    },
                    id: dir.id(),
                });
                self.dir(&dir, &path, &rel);
            }
            Entry::Link | Entry::Other => self.skipped += 1,
        }
    }

    /// Walk the entries of the folder held at `dir` (at `path`, offered as `rel`),
    /// each opened through that handle.
    fn dir(&mut self, dir: &transom_view_win32::fs::Dir, path: &Path, rel: &str) {
        let Ok(mut names) = dir.names() else {
            return;
        };
        names.sort();
        for n in names {
            if self.out.len() >= clipboard::MAX_FILES {
                return;
            }
            let Ok(entry) = dir.open(&n) else {
                continue;
            };
            let rel = format!("{rel}/{}", n.to_string_lossy());
            self.entry(entry, path.join(&n), rel);
        }
    }
}

/// [`walk_roots`] elsewhere: there's no walk that a folder swapped for a link can't
/// lead astray, so no files are offered.
#[cfg(not(any(unix, windows)))]
fn walk_roots(_roots: &[PathBuf]) -> Vec<LocalFile> {
    Vec::new()
}

/// The files on the local clipboard, expanded by [`walk_roots`].
async fn read_local_files(cb: &gdk::Clipboard) -> Option<Vec<LocalFile>> {
    let v = cb
        .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
        .await
        .ok()?;
    let list = v.get::<gdk::FileList>().ok()?;
    let roots: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
    gio::spawn_blocking(move || walk_roots(&roots)).await.ok()
}

/// A content provider that downloads remote files only when something pastes.
mod remote_files {
    use std::cell::RefCell;
    use std::future::Future;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::rc::Rc;

    use gtk::prelude::*;
    use gtk::subclass::prelude::*;
    use gtk::{gdk, gio, glib};

    /// Download the files; `Err` says why it failed, for the application pasting them.
    pub type Fetch = Rc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Vec<PathBuf>, String>>>>>;

    /// Where a read waiting for a download already running gets its result.
    pub type Waiter = async_channel::Sender<Result<Vec<PathBuf>, String>>;

    mod imp {
        use super::*;
        use gtk::gdk::subclass::prelude::ContentProviderImpl;

        #[derive(Default)]
        #[allow(missing_debug_implementations)] // holds a closure
        pub struct RemoteFiles {
            pub fetch: RefCell<Option<Fetch>>,
            pub done: RefCell<Option<Vec<PathBuf>>>,
            /// While a download runs: the reads waiting for it.
            pub waiting: RefCell<Option<Vec<Waiter>>>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for RemoteFiles {
            const NAME: &'static str = "TransomRemoteFiles";
            type Type = super::RemoteFiles;
            type ParentType = gdk::ContentProvider;
        }

        impl ObjectImpl for RemoteFiles {}

        impl ContentProviderImpl for RemoteFiles {
            fn formats(&self) -> gdk::ContentFormats {
                gdk::ContentFormatsBuilder::new()
                    .add_mime_type("text/uri-list")
                    .add_mime_type("x-special/gnome-copied-files")
                    .build()
            }

            fn write_mime_type_future(
                &self,
                mime_type: &str,
                stream: &gio::OutputStream,
                io_priority: glib::Priority,
            ) -> Pin<Box<dyn Future<Output = Result<(), glib::Error>> + 'static>> {
                let obj = self.obj().clone();
                let (mime, stream) = (mime_type.to_string(), stream.clone());
                Box::pin(async move {
                    let paths = obj
                        .ensure()
                        .await
                        .map_err(|e| glib::Error::new(gio::IOErrorEnum::Failed, &e))?;
                    let uris: Vec<String> = paths
                        .iter()
                        .map(|p| gio::File::for_path(p).uri().to_string())
                        .collect();
                    let text = if mime == "x-special/gnome-copied-files" {
                        format!("copy\n{}", uris.join("\n"))
                    } else {
                        uris.iter().map(|u| format!("{u}\r\n")).collect()
                    };
                    stream
                        .write_all_future(text.into_bytes(), io_priority)
                        .await
                        .map_err(|(_, e)| e)?;
                    Ok(())
                })
            }
        }
    }

    glib::wrapper! {
        pub struct RemoteFiles(ObjectSubclass<imp::RemoteFiles>) @extends gdk::ContentProvider;
    }

    impl RemoteFiles {
        pub fn new(fetch: Fetch) -> Self {
            let obj: Self = glib::Object::new();
            *obj.imp().fetch.borrow_mut() = Some(fetch);
            obj
        }

        /// Download once; later pastes reuse the staged copy, and reads that come while
        /// the download runs (a file manager asks for several types at once) wait for
        /// it rather than download the files again.
        pub(super) async fn ensure(&self) -> Result<Vec<PathBuf>, String> {
            const FAILED: &str = "remote file transfer failed";
            let imp = self.imp();
            if let Some(done) = imp.done.borrow().clone() {
                return Ok(done);
            }
            let running = imp.waiting.borrow_mut().as_mut().map(|waiting| {
                let (tx, rx) = async_channel::bounded(1);
                waiting.push(tx);
                rx
            });
            if let Some(rx) = running {
                return rx.recv().await.unwrap_or_else(|_| Err(FAILED.into()));
            }
            let fetch = imp
                .fetch
                .borrow()
                .clone()
                .ok_or_else(|| FAILED.to_string())?;
            *imp.waiting.borrow_mut() = Some(Vec::new());
            // Should this read be dropped first, the waiting ones get an error rather
            // than wait for ever.
            let _running = Running(self.clone());
            let result = fetch().await;
            if let Ok(paths) = &result {
                *imp.done.borrow_mut() = Some(paths.clone());
            }
            for tx in imp.waiting.borrow_mut().take().unwrap_or_default() {
                let _ = tx.try_send(result.clone());
            }
            result
        }
    }

    /// A download in progress: ends the wait of the reads waiting for it when dropped.
    struct Running(RemoteFiles);

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.imp().waiting.borrow_mut().take();
        }
    }
}

fn provider_for(format: ClipFormat, data: Vec<u8>) -> Option<gdk::ContentProvider> {
    Some(match format {
        ClipFormat::Text => {
            gdk::ContentProvider::for_value(&clipboard::decode_text(&data).to_value())
        }
        ClipFormat::Html => gdk::ContentProvider::for_bytes(
            "text/html",
            &glib::Bytes::from_owned(clipboard::decode_html(&data).into_bytes()),
        ),
        // Passed on undecoded: GDK documents its image loaders as unsuitable for
        // untrusted data, and the application that pastes decodes it anyway. This
        // bridge doesn't read it back either (what we published isn't offered to the
        // remote), but another session that offers it to its server does: GDK's PNG
        // loader decodes it then.
        ClipFormat::Png if clipboard::png_acceptable(&data) => {
            gdk::ContentProvider::for_bytes("image/png", &glib::Bytes::from_owned(data))
        }
        ClipFormat::Png => return None,
        ClipFormat::Files => return None, // handled by files_provider
        ClipFormat::Dib => {
            let img = clipboard::dib_to_image(&data)?;
            let tex = gdk::MemoryTexture::new(
                img.width as i32,
                img.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(img.rgba),
                img.width as usize * 4,
            );
            gdk::ContentProvider::for_value(&tex.upcast::<gdk::Texture>().to_value())
        }
    })
}

/// Read `stream` to the end, or `None` once it holds more than [`MAX_CLIP_BYTES`]
/// (the rest isn't read).
async fn read_stream(stream: gio::InputStream) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() {
            return Some(out);
        }
        out.extend_from_slice(&chunk);
        if out.len() > MAX_CLIP_BYTES {
            tracing::debug!("local clipboard content too large; not sent");
            return None;
        }
    }
}

/// Up to the first `n` bytes of `stream`.
async fn read_head(stream: gio::InputStream, n: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() < n {
        let chunk = stream
            .read_bytes_future(n - out.len(), glib::Priority::DEFAULT)
            .await
            .ok()?;
        if chunk.is_empty() {
            break;
        }
        out.extend_from_slice(&chunk);
    }
    Some(out)
}

/// Whether the history and cloud clipboard markers GDK lists on the clipboard keep its
/// content from the remote (see [`opts_out`]).
async fn read_opt_out(cb: &gdk::Clipboard) -> bool {
    for (_, mime) in OPT_OUT_TYPES {
        if !cb.formats().contain_mime_type(mime) {
            continue;
        }
        let data = match cb.read_future(&[mime], glib::Priority::DEFAULT).await {
            Ok((stream, _)) => read_head(stream, 4).await,
            Err(_) => None,
        };
        if opts_out(data.as_deref()) {
            return true;
        }
    }
    false
}

/// `data`, if it's within [`MAX_CLIP_BYTES`].
fn within_limit(data: Vec<u8>) -> Option<Vec<u8>> {
    (data.len() <= MAX_CLIP_BYTES).then_some(data)
}

/// Text read as `mime`: UTF-8, or for plain `text/plain` the locale's character set
/// (as GDK writes it).
fn decode_local_text(bytes: &[u8], mime: &str) -> String {
    if mime == "text/plain" {
        let (utf8, charset) = glib::charset();
        if !utf8
            && let Some(charset) = charset
            && let Ok((converted, _)) = glib::convert(bytes, "UTF-8", charset.as_str())
        {
            return String::from_utf8_lossy(&converted).into_owned();
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// The image types read from the local clipboard: those [`clipboard::image_dimensions`]
/// reads the size of, before anything decodes them. Windows offers screenshots as
/// BMP (a `CF_DIB`), many macOS applications as TIFF.
const LOCAL_IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/tiff", "image/bmp"];

/// The local clipboard's image file, read without decoding it: one of
/// [`LOCAL_IMAGE_TYPES`], at most [`MAX_CLIP_BYTES`], and of at most
/// `MAX_IMAGE_PIXELS` by its header (a small file can declare a huge image).
async fn read_local_image(cb: &gdk::Clipboard) -> Option<Vec<u8>> {
    let (stream, _) = cb
        .read_future(LOCAL_IMAGE_TYPES, glib::Priority::DEFAULT)
        .await
        .ok()?;
    let data = read_stream(stream).await?;
    let ok = clipboard::local_image_acceptable(&data);
    if !ok {
        tracing::debug!("local clipboard image too large or of another type; not sent");
    }
    ok.then_some(data)
}

/// An image file checked by [`read_local_image`], decoded, if the image is the size
/// its header gave (what the checks were made on). Run off the main thread.
fn decode_local_image(data: Vec<u8>) -> Option<gdk::Texture> {
    if !clipboard::local_image_acceptable(&data) {
        return None;
    }
    let (w, h) = clipboard::image_dimensions(&data)?;
    let size = (i32::try_from(w).ok()?, i32::try_from(h).ok()?);
    let tex = if data.starts_with(b"BM") {
        // Decoded by Transom's own code, as a remote bitmap is, not by gdk-pixbuf
        // (and only the kinds it decodes passed `local_image_acceptable`).
        let img = clipboard::bmp_to_image(&data)?;
        let stride = usize::try_from(img.width).ok()? * 4;
        gdk::MemoryTexture::new(
            i32::try_from(img.width).ok()?,
            i32::try_from(img.height).ok()?,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(img.rgba),
            stride,
        )
        .upcast()
    } else {
        gdk::Texture::from_bytes(&glib::Bytes::from_owned(data)).ok()?
    };
    ((tex.width(), tex.height()) == size).then_some(tex)
}

/// An image file checked by [`read_local_image`], decoded and encoded as a PNG, within
/// [`MAX_CLIP_BYTES`]: the remote gets the picture, not the file the local
/// application made, whose metadata (text chunks, EXIF with where a photo was taken,
/// and so on) stays on this computer. Run off the main thread.
fn reencode_image(data: Vec<u8>) -> Option<Vec<u8>> {
    texture_to_png(&decode_local_image(data)?)
}

/// An image file checked by [`read_local_image`] as a `CF_DIB`, if that fits in
/// [`MAX_CLIP_BYTES`] (checked before decoding). Run off the main thread.
fn image_file_to_dib(data: Vec<u8>) -> Option<Vec<u8>> {
    let (w, h) = clipboard::image_dimensions(&data)?;
    if !clipboard::dib_fits(w, h) {
        tracing::debug!(
            w,
            h,
            "local clipboard image too large for a bitmap; not sent"
        );
        return None;
    }
    texture_to_dib(&decode_local_image(data)?)
}

/// The local clipboard's image when it holds one as a texture (copied in this
/// process, so already decoded): taken as it is, rather than have GDK encode it as a
/// PNG before its size is checked.
fn local_texture(cb: &gdk::Clipboard) -> Option<gdk::Texture> {
    if !cb.formats().contains_type(gdk::Texture::static_type()) {
        return None;
    }
    cb.content()?
        .value(gdk::Texture::static_type())
        .ok()?
        .get()
        .ok()
}

fn texture_size(tex: &gdk::Texture) -> Option<(u32, u32)> {
    Some((
        u32::try_from(tex.width()).ok()?,
        u32::try_from(tex.height()).ok()?,
    ))
}

/// `tex` as a PNG, if it has at most `MAX_IMAGE_PIXELS` (checked before encoding) and
/// the PNG fits in [`MAX_CLIP_BYTES`]. Run off the main thread.
fn texture_to_png(tex: &gdk::Texture) -> Option<Vec<u8>> {
    let (w, h) = texture_size(tex)?;
    if u64::from(w) * u64::from(h) > clipboard::MAX_IMAGE_PIXELS {
        tracing::debug!(w, h, "local clipboard image too large; not sent");
        return None;
    }
    within_limit(tex.save_to_png_bytes().to_vec())
}

/// `tex` as a `CF_DIB`, if that fits in [`MAX_CLIP_BYTES`] (checked before converting).
/// Run off the main thread.
fn texture_to_dib(tex: &gdk::Texture) -> Option<Vec<u8>> {
    let (w, h) = texture_size(tex)?;
    if !clipboard::dib_fits(w, h) {
        tracing::debug!(
            w,
            h,
            "local clipboard image too large for a bitmap; not sent"
        );
        return None;
    }
    let mut dl = gdk::TextureDownloader::new(tex);
    dl.set_format(gdk::MemoryFormat::R8g8b8a8);
    let (bytes, stride) = dl.download_bytes();
    let (w, h) = (w as usize, h as usize);
    let mut rgba = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        rgba.extend_from_slice(bytes.get(row * stride..)?.get(..w * 4)?);
    }
    Some(clipboard::image_to_dib(&Image {
        width: w as u32,
        height: h as u32,
        rgba,
    }))
}

/// Read the local clipboard in `format`, within [`MAX_CLIP_BYTES`] before and after
/// converting it: text and HTML are read as bytes up to the limit, and images as files
/// (PNG, JPEG, TIFF, BMP) whose size is checked before anything decodes them, or as a texture already
/// decoded whose size is checked before anything encodes it; then, off the main
/// thread, they're encoded (again) as a PNG or a bitmap.
async fn read_local(cb: &gdk::Clipboard, format: ClipFormat) -> Option<Vec<u8>> {
    match format {
        ClipFormat::Text => {
            let (stream, mime) = cb
                .read_future(
                    &["text/plain;charset=utf-8", "text/plain"],
                    glib::Priority::DEFAULT,
                )
                .await
                .ok()?;
            let bytes = read_stream(stream).await?;
            within_limit(clipboard::encode_text(&decode_local_text(&bytes, &mime)))
        }
        ClipFormat::Html => {
            let (stream, _) = cb
                .read_future(&["text/html"], glib::Priority::DEFAULT)
                .await
                .ok()?;
            let bytes = read_stream(stream).await?;
            // Firefox (and some others) write UTF-16 with a BOM.
            let html = if bytes.starts_with(&[0xFF, 0xFE]) {
                let u: Vec<u16> = bytes[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .collect();
                String::from_utf16_lossy(&u)
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            within_limit(clipboard::encode_html(&html))
        }
        ClipFormat::Png => {
            let encode: Box<dyn FnOnce() -> Option<Vec<u8>> + Send> = match local_texture(cb) {
                Some(tex) => Box::new(move || texture_to_png(&tex)),
                None => {
                    let data = read_local_image(cb).await?;
                    Box::new(move || reencode_image(data))
                }
            };
            gio::spawn_blocking(encode).await.ok().flatten()
        }
        ClipFormat::Files => None, // handled by read_local_files
        ClipFormat::Dib => {
            let convert: Box<dyn FnOnce() -> Option<Vec<u8>> + Send> = match local_texture(cb) {
                Some(tex) => Box::new(move || texture_to_dib(&tex)),
                None => {
                    let data = read_local_image(cb).await?;
                    Box::new(move || image_file_to_dib(data))
                }
            };
            gio::spawn_blocking(convert).await.ok().flatten()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every test that uses a GDK image calls this first. Tests run in parallel, and
    /// GObject can deadlock when one thread registers `GdkTexture` (holding that type,
    /// waiting for GObject's class lock) while another initialises a class that needs it
    /// (the reverse). The app can't: `local_texture` looks the type up on the main
    /// thread before an image goes to a worker.
    fn register_texture_type() {
        gdk::Texture::static_type();
    }

    fn focused_and_announced() -> Gate {
        let mut g = Gate::default();
        g.reset(true);
        assert!(g.local_changed());
        g.announced();
        g
    }

    #[test]
    fn served_only_while_focused_and_announced() {
        let mut g = Gate::default();
        g.reset(false);
        assert!(
            !g.local_changed(),
            "a copy made while unfocused waits for focus"
        );
        assert!(!g.may_serve());
        assert_eq!(g.set_focus(true), FocusChange::Announce);
        assert!(!g.may_serve(), "not before it's announced");
        g.announced();
        assert!(g.may_serve());
    }

    #[test]
    fn losing_focus_stops_reads_even_without_a_change_notification() {
        // Finding: mutter tells only the focused client about a new selection, so a
        // copy made in another app may never reach us; a read would still return it.
        let mut g = focused_and_announced();
        let epoch = g.epoch;
        assert!(g.still_valid(epoch));
        assert_eq!(g.set_focus(false), FocusChange::Lost);
        assert!(!g.may_serve());
        assert!(!g.still_valid(epoch), "a read in flight isn't answered");
        // Back, with nothing changed: the announcement holds again, but the read
        // started before focus left still isn't answered.
        assert_eq!(g.set_focus(true), FocusChange::Restored);
        assert!(g.may_serve());
        assert!(!g.still_valid(epoch));
        assert!(g.still_valid(g.epoch));
    }

    #[test]
    fn a_copy_made_elsewhere_is_announced_on_return() {
        let mut g = focused_and_announced();
        g.set_focus(false);
        assert!(!g.local_changed());
        assert_eq!(g.set_focus(true), FocusChange::Announce);
        assert!(
            !g.may_serve(),
            "the old announcement doesn't cover the new copy"
        );
    }

    #[test]
    fn a_change_during_a_read_drops_it() {
        let mut g = focused_and_announced();
        let epoch = g.epoch;
        assert!(g.local_changed());
        assert!(!g.still_valid(epoch));
        g.announced();
        assert!(
            !g.still_valid(epoch),
            "not even after the new copy is announced"
        );
    }

    #[test]
    fn the_remotes_copy_supersedes_ours() {
        let mut g = focused_and_announced();
        g.remote_changed();
        assert!(!g.may_serve());
        g.set_focus(false);
        // Nothing copied locally since: on return, the remote's copy is applied, and
        // ours isn't announced over it.
        assert_eq!(g.set_focus(true), FocusChange::ApplyRemote);
        assert!(!g.may_serve());
        // A local copy after the remote's wins.
        g.set_focus(false);
        g.local_changed();
        assert_eq!(g.set_focus(true), FocusChange::Announce);
    }

    #[test]
    fn a_new_session_starts_unannounced() {
        let mut g = focused_and_announced();
        let epoch = g.epoch;
        g.reset(true);
        assert!(!g.may_serve());
        assert!(!g.still_valid(epoch));
        assert_eq!(g.set_focus(true), FocusChange::None);
    }

    #[test]
    fn file_reads_stop_at_the_offered_size() {
        assert_eq!(readable_len(100, 0, 10), 10);
        assert_eq!(readable_len(100, 95, 10), 5);
        assert_eq!(readable_len(100, 100, 10), 0);
        assert_eq!(readable_len(100, u64::MAX, u32::MAX), 0);
        assert_eq!(readable_len(0, 0, 4096), 0, "a /proc file offered as empty");
        assert_eq!(readable_len(u64::MAX, 0, u32::MAX), MAX_FILE_CHUNK);
    }

    #[test]
    fn downloads_running_at_once_share_the_free_space() {
        const GIB: u64 = 1 << 30;
        let free = Some(10 * GIB);
        // Alone: all but the 1 GiB reserve.
        assert!(staging_budget(free).fits([9 * GIB]));
        let mut first = StagingPromise::default();
        first.add(4 * GIB);
        // A second download starting now doesn't count the first's 4 GiB as free.
        assert!(!staging_budget(free).fits([9 * GIB]));
        assert!(staging_budget(free).fits([5 * GIB]));
        assert!(!staging_budget(free).fits([5 * GIB + 1]));
        // What the first has written shows in the free space instead.
        first.written(3 * GIB);
        assert!(staging_budget(Some(7 * GIB)).fits([5 * GIB]));
        assert!(!staging_budget(Some(7 * GIB)).fits([5 * GIB + 1]));
        // Ended, written or not: nothing is held any more.
        drop(first);
        assert_eq!(STAGING_PROMISED.get(), 0);
        assert!(staging_budget(free).fits([9 * GIB]));
    }

    #[test]
    fn reads_during_a_download_wait_for_it() {
        let calls = Rc::new(Cell::new(0u32));
        let c = calls.clone();
        let fetch: remote_files::Fetch = Rc::new(move || {
            c.set(c.get() + 1);
            Box::pin(async {
                glib::timeout_future(Duration::from_millis(20)).await;
                Ok(vec![PathBuf::from("/staged/a.txt")])
            })
        });
        let files = remote_files::RemoteFiles::new(fetch);
        let ctx = glib::MainContext::new();
        ctx.block_on(async {
            let reads: Vec<_> = (0..3)
                .map(|_| {
                    let files = files.clone();
                    glib::spawn_future_local(async move { files.ensure().await })
                })
                .collect();
            for read in reads {
                assert_eq!(
                    read.await.unwrap(),
                    Ok(vec![PathBuf::from("/staged/a.txt")])
                );
            }
            // And later reads reuse the staged copy.
            assert_eq!(
                files.ensure().await,
                Ok(vec![PathBuf::from("/staged/a.txt")])
            );
        });
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn a_download_never_stages_into_an_existing_directory() {
        let base = std::env::temp_dir().join(format!(
            "transom-staging-test-{}-{}",
            std::process::id(),
            glib::monotonic_time()
        ));
        create_private_dir(&base).unwrap();
        let root = base.join("1");
        new_private_dir(&root).unwrap();
        // An earlier paste's directory (or anything else by that name) is refused,
        // so a failed download can't remove it.
        let again = new_private_dir(&root).unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn local_jpeg_tiff_and_bmp_images_are_read() {
        register_texture_type();
        const JPEG_HEX: &str = concat!(
            "ffd8ffe000104a46494600010200000100010000ffc00011080001000203001100011101021101ff",
            "db0043000302020302020303030304030304050805050404050a070706080c0a0c0c0b0a0b0b0d0e",
            "12100d0e110e0b0b1016101113141515150c0f171816141812141514ffdb00430103040405040509",
            "050509140d0b0d141414141414141414141414141414141414141414141414141414141414141414",
            "1414141414141414141414141414141414ffc4001f00000105010101010101000000000000000001",
            "02030405060708090a0bffc400b5100002010303020403050504040000017d010203000411051221",
            "31410613516107227114328191a1082342b1c11552d1f02433627282090a161718191a2526272829",
            "2a3435363738393a434445464748494a535455565758595a636465666768696a737475767778797a",
            "838485868788898a92939495969798999aa2a3a4a5a6a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6",
            "c7c8c9cad2d3d4d5d6d7d8d9dae1e2e3e4e5e6e7e8e9eaf1f2f3f4f5f6f7f8f9faffc4001f010003",
            "0101010101010101010000000000000102030405060708090a0bffc400b511000201020404030407",
            "05040400010277000102031104052131061241510761711322328108144291a1b1c109233352f015",
            "6272d10a162434e125f11718191a262728292a35363738393a434445464748494a53545556575859",
            "5a636465666768696a737475767778797a82838485868788898a92939495969798999aa2a3a4a5a6",
            "a7a8a9aab2b3b4b5b6b7b8b9bac2c3c4c5c6c7c8c9cad2d3d4d5d6d7d8d9dae2e3e4e5e6e7e8e9ea",
            "f2f3f4f5f6f7f8f9faffda000c03000001110211003f00f81fc43ff21fd4bfebe65ffd0cd7fa35c0",
            "9ff249e53ff60d43ff004d44c38cff00e4a7ccff00ebfd6ffd3923ffd9",
        );
        let hex = |h: &str| -> Vec<u8> {
            (0..h.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                .collect()
        };
        let has = |data: &[u8], what: &[u8]| data.windows(what.len()).any(|w| w == what);
        let pixels = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let rgba_of = |dib: Vec<u8>| clipboard::dib_to_image(&dib).unwrap().rgba;

        // JPEG (as a camera or a browser copies a photo), with EXIF: re-encoded as a
        // PNG without it, and as a bitmap.
        let plain = hex(JPEG_HEX);
        let mut jpeg = plain[..2].to_vec();
        let exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\0GPS 51.5N 0.1W";
        jpeg.extend_from_slice(&[0xFF, 0xE1]);
        jpeg.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
        jpeg.extend_from_slice(exif);
        jpeg.extend_from_slice(&plain[2..]);
        assert!(clipboard::local_image_acceptable(&jpeg));
        let png = reencode_image(jpeg.clone()).expect("a JPEG is re-encoded");
        assert_eq!(clipboard::png_dimensions(&png), Some((2, 1)));
        assert!(!has(&png, b"Exif") && !has(&png, b"GPS"));
        let img = clipboard::dib_to_image(&image_file_to_dib(jpeg.clone()).unwrap()).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        // One whose header claims 65535 × 65535 isn't decoded.
        let mut huge = jpeg;
        let sof = huge.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        huge[sof + 5..sof + 9].copy_from_slice(&[0xFF; 4]);
        assert_eq!(reencode_image(huge.clone()), None);
        assert_eq!(image_file_to_dib(huge), None);

        // TIFF (as many macOS applications copy an image): lossless.
        let tex = gdk::MemoryTexture::new(
            2,
            1,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(pixels.to_vec()),
            8,
        );
        let tiff = tex.save_to_tiff_bytes().to_vec();
        assert_eq!(clipboard::image_dimensions(&tiff), Some((2, 1)));
        assert_eq!(rgba_of(image_file_to_dib(tiff.clone()).unwrap()), pixels);
        let png = reencode_image(tiff).unwrap();
        assert_eq!(rgba_of(image_file_to_dib(png).unwrap()), pixels);

        // BMP (as GDK on Windows offers a screenshot's CF_DIB): 32 bpp, bottom-up.
        let mut bmp = b"BM".to_vec();
        for v in [54 + 8u32, 0, 54, 40, 2, 1] {
            bmp.extend_from_slice(&v.to_le_bytes());
        }
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        for v in [0u32, 8, 0, 0, 0, 0] {
            bmp.extend_from_slice(&v.to_le_bytes());
        }
        bmp.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        assert_eq!(clipboard::image_dimensions(&bmp), Some((2, 1)));
        assert_eq!(rgba_of(image_file_to_dib(bmp.clone()).unwrap()), pixels);
        let png = reencode_image(bmp.clone()).unwrap();
        assert_eq!(rgba_of(image_file_to_dib(png).unwrap()), pixels);
        // The same pixels 16 bytes further on (after an ICC profile, say), as the file
        // header's bfOffBits says: read from there, not from right after the header.
        let mut gap = bmp[..54].to_vec();
        gap[2..6].copy_from_slice(&(54u32 + 16 + 8).to_le_bytes());
        gap[10..14].copy_from_slice(&(54u32 + 16).to_le_bytes());
        gap.extend_from_slice(&[0xAA; 16]);
        gap.extend_from_slice(&bmp[54..]);
        assert_eq!(rgba_of(image_file_to_dib(gap.clone()).unwrap()), pixels);
        assert_eq!(
            rgba_of(image_file_to_dib(reencode_image(gap).unwrap()).unwrap()),
            pixels
        );
        // A kind Transom doesn't decode (8 bpp, with a palette) isn't accepted, so it
        // isn't read or sent (rather than sent as garbage).
        let mut indexed = bmp.clone();
        indexed[28..30].copy_from_slice(&8u16.to_le_bytes());
        assert!(!clipboard::local_image_acceptable(&indexed));
        assert_eq!(reencode_image(indexed.clone()), None);
        assert_eq!(image_file_to_dib(indexed), None);

        // Other types aren't decoded.
        assert_eq!(reencode_image(b"GIF89a\x02\0\x01\0".to_vec()), None);
    }

    #[test]
    fn textures_are_size_checked_before_converting() {
        register_texture_type();
        let tex = gdk::MemoryTexture::new(
            2,
            1,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(vec![255u8, 0, 0, 255, 0, 0, 255, 128]),
            8,
        )
        .upcast::<gdk::Texture>();
        let dib = texture_to_dib(&tex).unwrap();
        let img = clipboard::dib_to_image(&dib).unwrap();
        assert_eq!(img.rgba, [255, 0, 0, 255, 0, 0, 255, 128]);
        let png = texture_to_png(&tex).unwrap();
        assert_eq!(clipboard::png_dimensions(&png), Some((2, 1)));
        // One whose bitmap would be past the limit isn't downloaded at all (the
        // pixels, never touched, aren't even in memory).
        let (w, h) = (4096, 4097);
        let big = gdk::MemoryTexture::new(
            w,
            h,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(vec![0u8; (w * h * 4) as usize]),
            (w * 4) as usize,
        )
        .upcast::<gdk::Texture>();
        assert!(!clipboard::dib_fits(w as u32, h as u32));
        assert_eq!(texture_to_dib(&big), None);
    }

    #[test]
    fn local_images_are_size_checked_before_decoding() {
        register_texture_type();
        let tex = gdk::MemoryTexture::new(
            2,
            1,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(vec![255u8, 0, 0, 255, 0, 0, 255, 128]),
            8,
        );
        let png = tex.save_to_png_bytes().to_vec();
        assert!(clipboard::png_acceptable(&png));
        let dib = image_file_to_dib(png.clone()).expect("a small image converts");
        let img = clipboard::dib_to_image(&dib).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.rgba, [255, 0, 0, 255, 0, 0, 255, 128]);
        // A header that claims an image too large for a bitmap within the limit isn't
        // decoded, nor passed on when it's past the pixel limit.
        let mut forged = png;
        forged[16..20].copy_from_slice(&8192u32.to_be_bytes());
        forged[20..24].copy_from_slice(&8192u32.to_be_bytes());
        assert_eq!(image_file_to_dib(forged.clone()), None);
        forged[16..20].copy_from_slice(&65535u32.to_be_bytes());
        assert!(!clipboard::png_acceptable(&forged));
    }

    /// A PNG chunk: length, type, data and CRC-32.
    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc = !0u32;
        for &b in &out[4..] {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
        out
    }

    #[test]
    fn local_images_are_sent_without_their_metadata() {
        register_texture_type();
        let tex = gdk::MemoryTexture::new(
            2,
            1,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(vec![255u8, 0, 0, 255, 0, 0, 255, 128]),
            8,
        );
        let plain = tex.save_to_png_bytes().to_vec();
        // After the 33-byte signature and IHDR: a comment and EXIF data, as a camera,
        // a phone or an image editor writes them.
        let mut png = plain[..33].to_vec();
        png.extend(png_chunk(b"tEXt", b"Comment\0secret note"));
        png.extend(png_chunk(
            b"eXIf",
            b"MM\0\x2a\0\0\0\x08\0\0\0\0\0\0GPS 51.5N 0.1W",
        ));
        png.extend_from_slice(&plain[33..]);
        let has = |data: &[u8], what: &[u8]| data.windows(what.len()).any(|w| w == what);
        assert!(clipboard::png_acceptable(&png));
        assert!(has(&png, b"tEXt") && has(&png, b"secret note") && has(&png, b"GPS"));

        let sent = reencode_image(png).expect("a small image is re-encoded");
        for what in [&b"tEXt"[..], b"eXIf", b"secret note", b"GPS"] {
            assert!(!has(&sent, what), "{}", String::from_utf8_lossy(what));
        }
        // The picture itself is unchanged.
        let img = clipboard::dib_to_image(&image_file_to_dib(sent).unwrap()).unwrap();
        assert_eq!((img.width, img.height), (2, 1));
        assert_eq!(img.rgba, [255, 0, 0, 255, 0, 0, 255, 128]);
        // Not a PNG, or a damaged one (a header changed after its checksum): nothing
        // is sent.
        assert_eq!(reencode_image(b"not a png".to_vec()), None);
        let mut damaged = plain;
        damaged[16..20].copy_from_slice(&3u32.to_be_bytes());
        assert_eq!(reencode_image(damaged), None);
    }

    #[test]
    fn local_text_stays_within_the_limit() {
        assert_eq!(
            decode_local_text("grüß".as_bytes(), "text/plain;charset=utf-8"),
            "grüß"
        );
        // Encoding doubles ASCII text (UTF-16): what passed the read can still be too
        // large to send.
        let text = "a".repeat(MAX_CLIP_BYTES / 2);
        assert_eq!(within_limit(clipboard::encode_text(&text)), None);
        let text = "a".repeat(MAX_CLIP_BYTES / 2 - 1);
        assert!(within_limit(clipboard::encode_text(&text)).is_some());
    }

    fn counts(reports: Reports, seen: i64) -> Counts {
        let mut c = Counts {
            reports,
            seen: None,
        };
        c.sync(Some(seen));
        c
    }

    #[test]
    fn windows_changes_are_unseen_until_gdk_reports_them() {
        let mut c = counts(Reports::Late, 10);
        assert!(!c.unseen(Some(10), false));
        // Another program copied; GDK hasn't reported it yet: reads are refused, and
        // GDK's report announces it (not this).
        assert!(c.unseen(Some(13), false));
        assert!(!c.announce_unseen());
        c.sync(Some(13));
        assert!(!c.unseen(Some(13), false));
        // No count (no probe, or no access to the clipboard): nothing is unseen.
        assert!(!c.unseen(None, false));
    }

    #[test]
    fn windows_ignores_the_count_while_gdk_holds_our_copy() {
        // A copy made in this process, reported at 10. GDK writes it out later, moving
        // the count by however many formats it has: none of that is a foreign change.
        let mut c = counts(Reports::Late, 10);
        for now in [10, 11, 14, 40] {
            assert!(!c.unseen(Some(now), true), "own write at {now}");
        }
        // And nothing is accepted for it: once GDK no longer holds the copy (another
        // program's change, which GDK reports), the count is synced at that report.
        c.accept_own_write(Some(10), Some(11));
        assert!(c.unseen(Some(11), false));
    }

    #[test]
    fn macos_accepts_exactly_its_own_write() {
        let mut c = counts(Reports::Partial, 10);
        assert!(c.announce_unseen());
        // Our own copy is written once: one more is accepted...
        c.accept_own_write(Some(10), Some(11));
        assert!(!c.unseen(Some(11), true));
        // ...but more means another program wrote too, even while GDK holds our copy.
        let mut c = counts(Reports::Partial, 10);
        c.accept_own_write(Some(10), Some(12));
        assert!(c.unseen(Some(12), true));
        c.accept_own_write(None, Some(11));
        assert!(c.unseen(Some(11), false));
    }

    #[test]
    fn a_read_is_served_only_if_the_count_held_still() {
        let foreign = AtRequest {
            count: Some(10),
            local: false,
        };
        assert!(foreign.unchanged(Some(10)));
        // A copy made while GDK's thread read: what it read may be that copy.
        assert!(!foreign.unchanged(Some(11)));
        assert!(!foreign.unchanged(None));
        // A read of our own copy comes from it, whatever GDK's write of it does to the
        // count (another program's copy ends the hold and changes the epoch).
        let own = AtRequest {
            count: Some(10),
            local: true,
        };
        assert!(own.unchanged(Some(17)));
        // No count at all: nothing to compare.
        let none = AtRequest {
            count: None,
            local: false,
        };
        assert!(none.unchanged(None));
    }

    #[test]
    fn history_and_cloud_markers_conceal_only_when_zero() {
        assert!(opts_out(Some(&[0, 0, 0, 0])));
        assert!(!opts_out(Some(&[1, 0, 0, 0])));
        assert!(!opts_out(Some(&[0, 0, 0, 1])));
        // GDK reads a registered format's whole allocation, which can be longer.
        assert!(opts_out(Some(&[0, 0, 0, 0, 1, 1])));
        assert!(!opts_out(Some(&[1, 0, 0, 0, 0, 0, 0, 0])));
        // Unreadable or too short: kept from the remote.
        assert!(opts_out(None));
        assert!(opts_out(Some(&[])));
        assert!(opts_out(Some(&[1, 0, 0])));
        // GDK's names for them, and for the marker that conceals by being there.
        for (name, mime) in OPT_OUT_TYPES {
            assert_eq!(*mime, format!("application/x.windows.{name}"));
        }
        assert!(
            CONCEALED_TYPES
                .contains(&"application/x.windows.ExcludeClipboardContentFromMonitorProcessing")
        );
    }

    /// A scratch directory under the system temp dir, removed on drop.
    #[cfg(unix)]
    struct Scratch(PathBuf);

    #[cfg(unix)]
    impl Scratch {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "transom-clip-test-{name}-{}-{:x}",
                std::process::id(),
                glib::monotonic_time()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    #[cfg(unix)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_walk_skips_links_and_special_files() {
        use std::os::unix::fs::symlink;
        let t = Scratch::new("walk");
        let outside = t.0.join("outside.txt");
        std::fs::write(&outside, "not offered").unwrap();
        let dir = t.0.join("copied");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), "world!").unwrap();
        symlink(&outside, dir.join("link-out")).unwrap();
        symlink("/proc/self/environ", dir.join("environ")).unwrap();
        symlink(&t.0, dir.join("loop")).unwrap();
        // A FIFO would block a reader; skip that part where mkfifo isn't available.
        let fifo = std::process::Command::new("mkfifo")
            .arg(dir.join("fifo"))
            .status()
            .is_ok_and(|s| s.success());
        let root_link = t.0.join("root-link");
        symlink(&outside, &root_link).unwrap();

        let files = walk_roots(&[dir.clone(), root_link]);
        let names: Vec<(&str, u64, bool)> = files
            .iter()
            .map(|f| (f.desc.path.as_str(), f.desc.size, f.desc.is_dir))
            .collect();
        assert_eq!(
            names,
            [
                ("copied", 0, true),
                ("copied/a.txt", 5, false),
                ("copied/sub", 0, true),
                ("copied/sub/b.txt", 6, false),
            ]
        );
        if fifo {
            assert!(dir.join("fifo").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_from_a_folder_that_can_only_be_searched_is_offered() {
        use std::os::unix::fs::PermissionsExt;
        let t = Scratch::new("searchonly");
        let folder = t.0.join("folder");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("a.txt"), "offered").unwrap();
        std::fs::write(folder.join("sub").join("b.txt"), "offered").unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o711)).unwrap();
        let out = walk_roots(&[folder.join("a.txt"), folder.join("sub")]);
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        let names: Vec<_> = out.iter().map(|f| f.desc.path.as_str()).collect();
        assert_eq!(names, ["a.txt", "sub", "sub/b.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn the_walk_doesnt_follow_a_folder_swapped_for_a_link() {
        use std::os::fd::AsFd;
        use std::os::unix::fs::{MetadataExt, symlink};
        let t = Scratch::new("dirswap");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "not offered").unwrap();
        let copied = t.0.join("copied");
        std::fs::create_dir_all(copied.join("sub")).unwrap();
        std::fs::write(copied.join("sub").join("a.txt"), "offered").unwrap();
        let a_id = {
            let m = std::fs::metadata(copied.join("sub").join("a.txt")).unwrap();
            (m.dev(), m.ino())
        };
        let flags = rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY;
        let parent = rustix::fs::open(&copied, flags, rustix::fs::Mode::empty()).unwrap();
        let sub = std::ffi::OsStr::new("sub");
        let st =
            rustix::fs::statat(parent.as_fd(), sub, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).unwrap();
        let id = stat_id(&st);
        let swap = |to: &Path| {
            std::fs::rename(copied.join("sub"), copied.join("sub-moved")).unwrap();
            symlink(to, copied.join("sub")).unwrap();
        };
        let unswap = || {
            std::fs::remove_file(copied.join("sub")).unwrap();
            std::fs::rename(copied.join("sub-moved"), copied.join("sub")).unwrap();
        };

        // Swapped for a link after it was looked at, before it's opened: refused, even
        // when the link leads back to the very same folder.
        swap(&copied.join("sub-moved"));
        assert!(open_dir(parent.as_fd(), sub, id).is_none());
        unswap();

        // Swapped after it was opened: the walk goes on from the handle, in the
        // folder that was copied, not where the link leads.
        let fd = open_dir(parent.as_fd(), sub, id).expect("the folder as it was");
        swap(&outside);
        let mut walk = Walk::default();
        walk.dir(&fd, &copied.join("sub"), "copied/sub");
        let found: Vec<(&str, (u64, u64))> = walk
            .out
            .iter()
            .map(|f| (f.desc.path.as_str(), f.id))
            .collect();
        assert_eq!(found, [("copied/sub/a.txt", a_id)]);
        unswap();
    }

    #[cfg(unix)]
    #[test]
    fn reads_refuse_a_file_swapped_after_the_copy() {
        use std::os::unix::fs::symlink;
        let t = Scratch::new("swap");
        let path = t.0.join("doc.txt");
        std::fs::write(&path, "0123456789").unwrap();
        let secret = t.0.join("secret.txt");
        std::fs::write(&secret, "SECRET-SECRET-SECRET").unwrap();
        let files = walk_roots(std::slice::from_ref(&path));
        let [f] = files.as_slice() else {
            panic!("one file expected")
        };
        // Keeps the original inode allocated, so a replacement can't reuse its number.
        let _original = std::fs::File::open(&path).unwrap();

        assert_eq!(read_range(f, 0, 4).as_deref(), Some(&b"0123"[..]));
        assert_eq!(read_range(f, 8, 100).as_deref(), Some(&b"89"[..]));
        assert_eq!(read_range(f, 10, 100).as_deref(), Some(&b""[..]));

        // Grown after the copy (same file): still only the size that was offered.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut w| std::io::Write::write_all(&mut w, b"ABCDEF"))
            .unwrap();
        assert_eq!(read_range(f, 8, 100).as_deref(), Some(&b"89"[..]));

        // Replaced by a symbolic link: not followed.
        std::fs::remove_file(&path).unwrap();
        symlink(&secret, &path).unwrap();
        assert_eq!(read_range(f, 0, 100), None);

        // Replaced by another regular file: a different inode.
        std::fs::remove_file(&path).unwrap();
        std::fs::copy(&secret, &path).unwrap();
        assert_eq!(read_range(f, 0, 100), None);

        // Replaced by a FIFO: refused without blocking.
        std::fs::remove_file(&path).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .is_ok_and(|s| s.success());
        if fifo {
            assert_eq!(read_range(f, 0, 100), None);
        }
    }

    /// A scratch folder under the system temp folder, removed on drop.
    #[cfg(windows)]
    struct Scratch(PathBuf);

    #[cfg(windows)]
    impl Scratch {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "transom-clip-test-{name}-{}-{:x}",
                std::process::id(),
                glib::monotonic_time()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    #[cfg(windows)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A junction at `link` to the folder `target` (unlike a symbolic link, it needs no
    /// privilege).
    #[cfg(windows)]
    fn junction(link: &Path, target: &Path) {
        let ok = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(ok, "mklink /J {} {}", link.display(), target.display());
    }

    #[cfg(windows)]
    #[test]
    fn the_walk_skips_junctions() {
        let t = Scratch::new("walk");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "not offered").unwrap();
        let dir = t.0.join("copied");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        std::fs::write(dir.join("sub").join("b.txt"), "world!").unwrap();
        junction(&dir.join("out"), &outside);
        junction(&dir.join("loop"), &t.0);
        let root_link = t.0.join("root-link");
        junction(&root_link, &outside);

        let files = walk_roots(&[dir.clone(), root_link]);
        let names: Vec<(&str, u64, bool)> = files
            .iter()
            .map(|f| (f.desc.path.as_str(), f.desc.size, f.desc.is_dir))
            .collect();
        assert_eq!(
            names,
            [
                ("copied", 0, true),
                ("copied/a.txt", 5, false),
                ("copied/sub", 0, true),
                ("copied/sub/b.txt", 6, false),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_walk_doesnt_follow_a_folder_swapped_for_a_junction() {
        use transom_view_win32::fs::{self, Entry};
        let t = Scratch::new("dirswap");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "not offered").unwrap();
        let copied = t.0.join("copied");
        std::fs::create_dir_all(copied.join("sub")).unwrap();
        std::fs::write(copied.join("sub").join("a.txt"), "offered").unwrap();
        let Ok(Entry::Dir(held)) = fs::open(&copied) else {
            panic!("a folder expected");
        };
        // The folder being walked can't be renamed or replaced meanwhile...
        assert!(std::fs::rename(&copied, t.0.join("copied-moved")).is_err());
        // ...and a folder in it swapped for a junction after the listing isn't
        // followed: the junction is skipped, the folder found under its new name.
        std::fs::rename(copied.join("sub"), copied.join("sub-moved")).unwrap();
        junction(&copied.join("sub"), &outside);
        let mut walk = Walk::default();
        walk.dir(&held, &copied, "copied");
        let found: Vec<&str> = walk.out.iter().map(|f| f.desc.path.as_str()).collect();
        assert_eq!(found, ["copied/sub-moved", "copied/sub-moved/a.txt"]);
        assert_eq!(walk.skipped, 1);
    }

    #[cfg(windows)]
    #[test]
    fn reads_refuse_a_file_swapped_after_the_copy() {
        let t = Scratch::new("swap");
        let path = t.0.join("doc.txt");
        std::fs::write(&path, "0123456789").unwrap();
        let secret = t.0.join("secret.txt");
        std::fs::write(&secret, "SECRET-SECRET-SECRET").unwrap();
        let files = walk_roots(std::slice::from_ref(&path));
        let [f] = files.as_slice() else {
            panic!("one file expected")
        };

        assert_eq!(read_range(f, 0, 4).as_deref(), Some(&b"0123"[..]));
        assert_eq!(read_range(f, 8, 100).as_deref(), Some(&b"89"[..]));
        assert_eq!(read_range(f, 10, 100).as_deref(), Some(&b""[..]));

        // Grown after the copy (same file): still only the size that was offered.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut w| std::io::Write::write_all(&mut w, b"ABCDEF"))
            .unwrap();
        assert_eq!(read_range(f, 8, 100).as_deref(), Some(&b"89"[..]));

        // Moved aside and replaced by another regular file: a different file ID.
        let aside = t.0.join("doc-moved.txt");
        std::fs::rename(&path, &aside).unwrap();
        std::fs::copy(&secret, &path).unwrap();
        assert_eq!(read_range(f, 0, 100), None);

        // Replaced by a junction: not followed.
        std::fs::remove_file(&path).unwrap();
        junction(&path, &t.0);
        assert_eq!(read_range(f, 0, 100), None);

        // The file itself, back where it was: read again.
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&aside, &path).unwrap();
        assert_eq!(read_range(f, 0, 4).as_deref(), Some(&b"0123"[..]));
    }
}
