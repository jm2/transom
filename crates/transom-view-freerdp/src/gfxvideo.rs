// SPDX-License-Identifier: Apache-2.0
//! Zero-copy H.264 in the graphics pipeline (ADR 0006).
//!
//! FreeRDP's GDI implementation of MS-RDPEGFX keeps every surface in system memory.
//! We wrap its callbacks: AVC420 commands are decoded on the GPU (`hwdec`) instead,
//! and each surface tracks the region where its latest video frame, not system
//! memory, holds the current pixels. The renderer layers the frame (a dmabuf) over the
//! framebuffer, clipped to that region.
//!
//! Correctness of the system-memory copy is kept where FreeRDP needs it:
//! * commands that *write* pixels (other codecs, fills, copies, cache blits) take
//!   their area out of the video region (the framebuffer is current there again);
//! * commands that *read* pixels (surface-to-surface, surface-to-cache, codecs that
//!   only partly cover their rectangle) first copy the video pixels they need back
//!   into the surface, converted exactly like FreeRDP's own decoder would have.
//!
//! The renderer can't import dmabufs (or decoding fails): the region is copied back
//! and FreeRDP decodes from then on. Locking: the hook state is never held while
//! calling into FreeRDP (its callbacks re-enter, e.g. EndFrame → EndPaint).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use transom_view_core::engine::{EngineEvent, Rect};
use transom_view_core::video::{Region, VideoDecode, VideoUpdate};

use crate::engine::{State, state};
use crate::ffi;
use crate::hwdec::{H264Decoder, HwFrame, Nv12};

const OK: ffi::UINT = ffi::CHANNEL_RC_OK;

/// FreeRDP's own callbacks, called through after (or instead of) ours.
#[derive(Clone, Copy)]
struct Orig {
    surface_command: ffi::pcRdpgfxSurfaceCommand,
    solid_fill: ffi::pcRdpgfxSolidFill,
    surface_to_surface: ffi::pcRdpgfxSurfaceToSurface,
    surface_to_cache: ffi::pcRdpgfxSurfaceToCache,
    cache_to_surface: ffi::pcRdpgfxCacheToSurface,
    create_surface: ffi::pcRdpgfxCreateSurface,
    delete_surface: ffi::pcRdpgfxDeleteSurface,
    reset_graphics: ffi::pcRdpgfxResetGraphics,
    map_output: ffi::pcRdpgfxMapSurfaceToOutput,
    map_scaled_output: ffi::pcRdpgfxMapSurfaceToScaledOutput,
    map_window: ffi::pcRdpgfxMapSurfaceToWindow,
    map_scaled_window: ffi::pcRdpgfxMapSurfaceToScaledWindow,
    end_frame: ffi::pcRdpgfxEndFrame,
}

/// Most region rectangles taken into the video region from one AVC420 command, and
/// kept per surface (the server controls both counts, and region bookkeeping and
/// rendering cost grow with them). These switch strategy, they don't refuse: past
/// them, the video pixels go to the framebuffer instead (`flatten`). The hardware
/// decoder keeps decoding, since a software decoder taking over mid-stream would lack
/// the stream's parameter sets and reference frames until the next IDR.
const MAX_COMMAND_RECTS: usize = 64;
/// Also the most a layer's region may have on the engine helper's socket.
const MAX_SURFACE_RECTS: usize = transom_view_core::video::MAX_LAYER_RECTS;
/// Most region rectangles one AVC420 command may bring at all: one per 64 × 64 block
/// of an 8192 × 8192 surface. A command with more is decoded (to keep the decoder's
/// state) but its pixels are skipped, as for rectangles that overlap too much.
const MAX_REGION_RECTS: usize = 16384;
/// FreeRDP's `GDI_GFX_MAX_INVALID_RECTS`: a surface's invalid region past this many
/// rectangles becomes its bounding box (see [`invalidate`]).
const MAX_INVALID_RECTS: usize = 256;
/// Hardware decoders (one VA-API device and frame pool each) per session; further
/// surfaces decode in software.
const MAX_HW_DECODERS: usize = 4;

/// Why a surface stops decoding in hardware ([`Hooks::fall_back`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fallback {
    /// [`MAX_HW_DECODERS`] other surfaces have a hardware decoder.
    Limit,
    /// Mapped to a scaled output or a RemoteApp window, which aren't shown as layers.
    Unmappable,
    /// Hardware decoding failed: a decoder couldn't be created, or one couldn't decode
    /// what the server sent.
    Failed,
}

impl Fallback {
    /// Whether no surface gets a hardware decoder for the rest of the session. A
    /// failure does: the server chooses the stream, and could otherwise create, break
    /// and delete surfaces over and over, getting a new hardware decoder each time, and
    /// another run through the error paths of FFmpeg and the VA-API driver (FFmpeg
    /// before 9.1 leaks on a VA-API decode error, CVE-2026-125252). The other reasons
    /// concern that surface alone.
    ///
    /// Surfaces whose hardware decoder already has their stream keep it (until it
    /// fails too, or the surface goes): a software decoder started mid-stream would
    /// lack the stream's parameter sets and reference frames, and nothing in the
    /// graphics channel lets a client ask the server for a new IDR frame. So a session
    /// still runs through at most [`MAX_HW_DECODERS`] hardware failures.
    fn session_wide(self) -> bool {
        self == Self::Failed
    }
}

#[derive(Default)]
struct Surface {
    /// Size from Create Surface (pixels).
    size: (u32, u32),
    decoder: Option<H264Decoder>,
    frame: Option<Arc<HwFrame>>,
    /// Download of `frame`, made on the first read-back from it.
    nv12: Option<Nv12>,
    region: Region,
    origin: (u32, u32),
    /// Mapped to the output (not scaled, not a RemoteApp window): only those layers
    /// are shown; anything else falls back to software.
    mapped: bool,
    software: bool,
    /// `decoder` has been given this surface's stream, so it holds what a software
    /// decoder started now wouldn't have (see [`Fallback::session_wide`]).
    streaming: bool,
    new_frame: bool,
    dirty: bool,
    /// The renderer currently has a layer for this surface.
    shown: bool,
}

#[derive(Default)]
struct Stats {
    frames: u64,
    readback_px: u64,
    verified: u64,
    mismatched_px: u64,
    /// Surface commands per codec id (verify-mode diagnostics).
    codecs: std::collections::BTreeMap<u32, u64>,
}

pub(crate) struct Hooks {
    orig: Orig,
    verify: bool,
    /// Hardware decoding was turned off: surfaces created later start in software.
    all_software: bool,
    surfaces: HashMap<u16, Surface>,
    /// Removed surfaces whose layer must be dropped by the renderer.
    removed: Vec<u16>,
    stats: Stats,
}

/// Per-session video state, in `State`.
#[derive(Default)]
pub(crate) struct Video {
    hooks: Mutex<Option<Hooks>>,
    /// Set by the renderer (`EngineCommand::VideoUnsupported`); acted on by the next
    /// graphics callback, on the channel thread that owns the surfaces.
    disable: AtomicBool,
    /// Hardware decoding was turned off for this session (the renderer can't import
    /// the frames, or decoding failed): a later graphics channel (after a reconnect,
    /// a redirection or a resize) stays in software too.
    off: AtomicBool,
}

impl std::fmt::Debug for Video {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Video").finish_non_exhaustive()
    }
}

impl Video {
    pub(crate) fn request_disable(&self) {
        self.off.store(true, Ordering::SeqCst);
        self.disable.store(true, Ordering::SeqCst);
    }

    /// Emit a `FrameUpdate` with `damage` and the video layer changes since the last
    /// one (nothing if both are empty).
    ///
    /// Updates are emitted with the hooks locked, as are the `VideoReset`s of
    /// `attach`/`detach`: a paint on another thread can't take changes from a graphics
    /// channel and deliver them after that channel's reset.
    pub(crate) fn emit_frame(&self, st: &State, damage: Vec<Rect>) {
        let mut g = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        let video = g.as_mut().map(|h| self.updates(h)).unwrap_or_default();
        if !damage.is_empty() || !video.is_empty() {
            st.emit(EngineEvent::FrameUpdate { damage, video });
        }
    }

    /// Emit `ev`, on which the renderer drops every video layer (a redirection), then
    /// send the layers that are current again so none stays missing.
    pub(crate) fn emit_reset(&self, st: &State, ev: EngineEvent) {
        let mut g = self.hooks.lock().unwrap_or_else(|e| e.into_inner());
        st.emit(ev);
        let Some(h) = g.as_mut() else { return };
        h.removed.clear();
        for s in h.surfaces.values_mut() {
            s.shown = false;
            s.dirty = true;
        }
        let video = self.updates(h);
        if !video.is_empty() {
            st.emit(EngineEvent::FrameUpdate {
                damage: Vec::new(),
                video,
            });
        }
    }

    /// Video layer changes since the last call (hooks locked by the caller).
    fn updates(&self, h: &mut Hooks) -> Vec<VideoUpdate> {
        let mut out: Vec<VideoUpdate> = h
            .removed
            .drain(..)
            .map(|surface| VideoUpdate {
                surface,
                origin: (0, 0),
                frame: None,
                region: Region::new(),
            })
            .collect();
        let mut failed = Vec::new();
        for (&id, s) in h.surfaces.iter_mut() {
            if !s.dirty {
                continue;
            }
            s.dirty = false;
            let visible = s.mapped && !s.software && !s.region.is_empty();
            if !visible {
                if s.shown {
                    s.shown = false;
                    out.push(VideoUpdate {
                        surface: id,
                        origin: s.origin,
                        frame: None,
                        region: Region::new(),
                    });
                }
                continue;
            }
            let frame = if s.new_frame || !s.shown {
                match s.frame.as_ref().map(|f| f.export()) {
                    Some(Ok(d)) => Some(Arc::new(d)),
                    Some(Err(e)) => {
                        tracing::warn!("dmabuf export failed, using software decoding: {e}");
                        failed.push(id);
                        continue;
                    }
                    None => continue,
                }
            } else {
                None
            };
            s.new_frame = false;
            s.shown = true;
            out.push(VideoUpdate {
                surface: id,
                origin: s.origin,
                frame,
                region: s.region.clone(),
            });
        }
        if !failed.is_empty() {
            // Read-back needs the surface memory: leave it to the channel thread.
            self.request_disable();
        }
        out
    }
}

/// A graphics channel opened. The renderer drops every video layer (any left from an
/// earlier channel belong to surfaces that no longer exist), and the hooks are
/// installed on the freshly initialised pipeline (after FreeRDP's
/// gdi_graphics_pipeline_init) if hardware decoding is wanted and works.
///
/// The function pointers are never restored: FreeRDP's GDI sets all of them again
/// whenever a graphics channel opens, and clears `custom` when one closes, after which
/// the hooks find no state and do nothing.
///
/// # Safety
/// `gfx` must be the live RdpgfxClientContext set up by FreeRDP's GDI.
pub(crate) unsafe fn attach(state: &State, gfx: *mut ffi::RdpgfxClientContext) {
    let mut hooks = state.video.hooks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = hooks.take() {
        // No detach for the previous channel: its surfaces are gone all the same.
        old.log_stats();
    }
    state.emit(EngineEvent::VideoReset);
    if state.config.video_decode == VideoDecode::Software
        || !crate::hwdec::available()
        || state.video.off.load(Ordering::SeqCst)
    {
        return;
    }
    let ours: unsafe extern "C" fn(
        *mut ffi::RdpgfxClientContext,
        *const ffi::RDPGFX_SURFACE_COMMAND,
    ) -> ffi::UINT = surface_command;
    // SAFETY: valid context per the contract; we replace FreeRDP's function
    // pointers with ours and keep the originals to call through.
    let orig = unsafe {
        let g = &mut *gfx;
        if g.custom.is_null()
            || g.SurfaceCommand
                .is_some_and(|f| std::ptr::fn_addr_eq(f, ours))
        {
            // FreeRDP's GDI didn't (re)initialise this pipeline: there are no
            // originals to wrap, and wrapping our own hooks would recurse.
            tracing::warn!("graphics pipeline not set up by FreeRDP's GDI; software");
            return;
        }
        let orig = Orig {
            surface_command: g.SurfaceCommand,
            solid_fill: g.SolidFill,
            surface_to_surface: g.SurfaceToSurface,
            surface_to_cache: g.SurfaceToCache,
            cache_to_surface: g.CacheToSurface,
            create_surface: g.CreateSurface,
            delete_surface: g.DeleteSurface,
            reset_graphics: g.ResetGraphics,
            map_output: g.MapSurfaceToOutput,
            map_scaled_output: g.MapSurfaceToScaledOutput,
            map_window: g.MapSurfaceToWindow,
            map_scaled_window: g.MapSurfaceToScaledWindow,
            end_frame: g.EndFrame,
        };
        g.SurfaceCommand = Some(surface_command);
        g.SolidFill = Some(solid_fill);
        g.SurfaceToSurface = Some(surface_to_surface);
        g.SurfaceToCache = Some(surface_to_cache);
        g.CacheToSurface = Some(cache_to_surface);
        g.CreateSurface = Some(create_surface);
        g.DeleteSurface = Some(delete_surface);
        g.ResetGraphics = Some(reset_graphics);
        g.MapSurfaceToOutput = Some(map_output);
        g.MapSurfaceToScaledOutput = Some(map_scaled_output);
        g.MapSurfaceToWindow = Some(map_window);
        g.MapSurfaceToScaledWindow = Some(map_scaled_window);
        g.EndFrame = Some(end_frame);
        orig
    };
    *hooks = Some(Hooks {
        orig,
        verify: state.config.video_decode == VideoDecode::Verify,
        all_software: false,
        surfaces: HashMap::new(),
        removed: Vec::new(),
        stats: Stats::default(),
    });
    tracing::info!("graphics pipeline: H.264 decoded on the GPU (zero-copy)");
}

pub(crate) fn hw_available() -> bool {
    crate::hwdec::available()
}

/// The graphics channel closed: drop decoders and layers. FreeRDP has already deleted
/// the surfaces through our `delete_surface` (its OnClose runs before
/// ChannelDisconnected), so the renderer is told to drop every layer here: no paint
/// would deliver those removals once the hooks are gone.
pub(crate) fn detach(state: &State) {
    let mut g = state.video.hooks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(h) = g.take() {
        h.log_stats();
        state.emit(EngineEvent::VideoReset);
    }
}

impl Hooks {
    fn log_stats(&self) {
        let s = &self.stats;
        tracing::info!(
            frames = s.frames,
            readback_px = s.readback_px,
            verified = s.verified,
            mismatched_px = s.mismatched_px,
            "hardware H.264 statistics"
        );
        if self.verify {
            // Machine-readable for scripts/hwdec-check.sh.
            println!(
                "HWDEC VERIFY: frames={} verified={} mismatched_px={} readback_px={} codecs={:?}",
                s.frames, s.verified, s.mismatched_px, s.readback_px, s.codecs
            );
        }
    }
}

// ---- helpers -----------------------------------------------------------------

/// Our state from a graphics context (`custom` is FreeRDP's rdpGdi).
///
/// # Safety
/// `gfx` must be a valid graphics context set up by FreeRDP's GDI: `custom` is null
/// or its `rdpGdi`, whose context is a Transom context.
unsafe fn state_of<'a>(gfx: *mut ffi::RdpgfxClientContext) -> Option<&'a State> {
    // SAFETY: FreeRDP's GDI sets `custom` to its rdpGdi, whose context is ours.
    unsafe {
        let gdi = (*gfx).custom as *mut ffi::rdpGdi;
        if gdi.is_null() {
            return None;
        }
        state((*gdi).context)
    }
}

/// `r` clipped to a `w`×`h` surface; `None` if nothing is left.
fn clip(r: Rect, w: u32, h: u32) -> Option<Rect> {
    let x2 = r.x.saturating_add(r.width).min(w);
    let y2 = r.y.saturating_add(r.height).min(h);
    (r.x < x2 && r.y < y2).then(|| Rect::new(r.x, r.y, x2 - r.x, y2 - r.y))
}

/// Add `r` to a surface's invalid region as FreeRDP's GDI does
/// (`gdi_surface_invalidate_rect`): past [`MAX_INVALID_RECTS`] rectangles the region
/// becomes its bounding box, so a union never works on more than that many however
/// many rectangles a command brings.
///
/// # Safety
/// `region` must be a valid, initialised REGION16 that nothing else is using.
unsafe fn invalidate(region: *mut ffi::REGION16, r: &ffi::RECTANGLE_16) {
    // SAFETY: per the contract. `region16_extents` points into `region` (never null
    // for a valid one); the extents are copied before the region is cleared.
    unsafe {
        if ffi::region16_union_rect(region, region, r) == 0
            || ffi::region16_n_rects(region) as usize <= MAX_INVALID_RECTS
        {
            return;
        }
        let extents = ffi::region16_extents(region);
        if extents.is_null() {
            return;
        }
        let extents = *extents;
        ffi::region16_clear(region);
        ffi::region16_union_rect(region, region, &extents);
    }
}

fn rect16(r: &ffi::RECTANGLE_16) -> Rect {
    Rect::new(
        r.left as u32,
        r.top as u32,
        r.right.saturating_sub(r.left) as u32,
        r.bottom.saturating_sub(r.top) as u32,
    )
}

/// Run `f` on the hooks (unlocked again before returning), first acting on a pending
/// disable request. `None` if not installed.
///
/// # Safety
/// As for [`state_of`], and only on the graphics channel's thread, which owns the
/// surfaces' memory that falling back to software writes.
unsafe fn with_hooks<R>(
    gfx: *mut ffi::RdpgfxClientContext,
    f: impl FnOnce(&mut Hooks) -> R,
) -> Option<(R, Orig)> {
    // SAFETY: valid graphics context (FreeRDP callback contract).
    let st = unsafe { state_of(gfx) }?;
    let mut g = st.video.hooks.lock().unwrap_or_else(|e| e.into_inner());
    let h = g.as_mut()?;
    if st.video.disable.swap(false, Ordering::SeqCst) {
        // SAFETY: as above; we're on the channel thread that owns surface memory.
        unsafe { h.all_to_software(gfx) };
        tracing::info!("hardware H.264 off; FreeRDP decodes from now on");
    }
    let r = f(h);
    if h.all_software {
        // `f` may have turned hardware decoding off (a failure, `Fallback::Failed`):
        // a later graphics channel starts in software too.
        st.video.off.store(true, Ordering::SeqCst);
    }
    Some((r, h.orig))
}

impl Hooks {
    /// Copy the video pixels of `area` (surface coordinates, may overlap) back into
    /// surface `id`'s memory and take them out of its video region.
    ///
    /// # Safety
    /// `gfx` must be the graphics context these hooks are installed on, and this must
    /// run on its channel thread, which owns the surfaces' memory.
    unsafe fn read_back(&mut self, gfx: *mut ffi::RdpgfxClientContext, id: u16, area: &[Rect]) {
        if area.is_empty() {
            return;
        }
        let Some(s) = self.surfaces.get_mut(&id) else {
            return;
        };
        let Some(frame) = s.frame.clone() else { return };
        if s.nv12.is_none() {
            match frame.download() {
                Ok(n) => s.nv12 = Some(n),
                Err(e) => {
                    tracing::warn!("read-back failed ({e}); dropping the video region");
                    s.region = Region::new();
                    s.dirty = true;
                    return;
                }
            }
        }
        // SAFETY: FreeRDP's surface for `id` (BGRX, `scanline` bytes per row,
        // `height` rows); we're on the channel thread, which owns its memory.
        unsafe {
            let get = (*gfx).GetSurfaceData.expect("GetSurfaceData");
            let surf = get(gfx, id) as *mut ffi::gdiGfxSurface;
            if surf.is_null() {
                return;
            }
            let surf = &mut *surf;
            let len = surf.scanline as usize * surf.height as usize;
            let dst = std::slice::from_raw_parts_mut(surf.data, len);
            let nv12 = s.nv12.as_ref().expect("downloaded");
            for r in area {
                let Some(r) = r.intersect(Rect::new(0, 0, surf.width, surf.height)) else {
                    continue;
                };
                nv12.to_bgrx(r, dst, surf.scanline as usize);
                let r16 = ffi::RECTANGLE_16 {
                    left: r.x as u16,
                    top: r.y as u16,
                    right: (r.x + r.width) as u16,
                    bottom: (r.y + r.height) as u16,
                };
                invalidate(&mut surf.invalidRegion, &r16);
                s.region.subtract_rect(r);
                self.stats.readback_px += r.width as u64 * r.height as u64;
            }
        }
        s.dirty = true;
        // SAFETY: forwarded contract.
        unsafe { self.bound(gfx, id) };
    }

    /// Keep surface `id`'s video region within `MAX_SURFACE_RECTS`: a hole cut into it
    /// splits a rectangle, so repeated writes could fragment it without bound.
    ///
    /// # Safety
    /// `gfx` must be the graphics context these hooks are installed on, and this must
    /// run on its channel thread, which owns the surfaces' memory.
    unsafe fn bound(&mut self, gfx: *mut ffi::RdpgfxClientContext, id: u16) {
        let over = self
            .surfaces
            .get(&id)
            .is_some_and(|s| s.region.rects().len() > MAX_SURFACE_RECTS);
        if over {
            tracing::debug!(surface = id, "video region too fragmented; flattening");
            // SAFETY: forwarded contract.
            unsafe { self.flatten(gfx, id) };
        }
    }

    /// Before a command writes `r` of surface `id`: copy back the video pixels inside
    /// `r` if the command may not overwrite all of them (`partial`), then hand `r`
    /// to the framebuffer.
    ///
    /// # Safety
    /// `gfx` must be the graphics context these hooks are installed on, and this must
    /// run on its channel thread, which owns the surfaces' memory.
    unsafe fn before_write(
        &mut self,
        gfx: *mut ffi::RdpgfxClientContext,
        id: u16,
        r: Rect,
        partial: bool,
    ) {
        let Some(s) = self.surfaces.get_mut(&id) else {
            return;
        };
        if s.region.is_empty() {
            return;
        }
        if partial {
            let area = s.region.intersect_rect(r);
            // SAFETY: forwarded contract.
            unsafe { self.read_back(gfx, id, area.rects()) };
        }
        let Some(s) = self.surfaces.get_mut(&id) else {
            return;
        };
        s.region.subtract_rect(r);
        s.dirty = true;
        // SAFETY: forwarded contract.
        unsafe { self.bound(gfx, id) };
    }

    /// Copy surface `id`'s whole video region into its memory and empty the region.
    /// The surface keeps its hardware decoder: later frames start a new region.
    ///
    /// # Safety
    /// `gfx` must be the graphics context these hooks are installed on, and this must
    /// run on its channel thread, which owns the surfaces' memory.
    unsafe fn flatten(&mut self, gfx: *mut ffi::RdpgfxClientContext, id: u16) {
        let area = match self.surfaces.get(&id) {
            Some(s) => s.region.clone(),
            None => return,
        };
        // SAFETY: forwarded contract.
        unsafe { self.read_back(gfx, id, area.rects()) };
        if let Some(s) = self.surfaces.get_mut(&id) {
            s.region = Region::new();
            s.dirty = true;
        }
    }

    /// A new surface (Create Surface replaces one with the same id): in software once
    /// hardware decoding is off.
    fn create(&mut self, id: u16, size: (u32, u32)) {
        let new = Surface {
            size,
            software: self.all_software,
            ..Default::default()
        };
        if let Some(old) = self.surfaces.insert(id, new)
            && old.shown
        {
            self.removed.push(id);
        }
    }

    /// Delete Surface: its decoder goes with it.
    fn delete(&mut self, id: u16) {
        if self.surfaces.remove(&id).is_some_and(|s| s.shown) {
            self.removed.push(id);
        }
    }

    /// Stop hardware decoding for surface `id`, for `why`: for that surface, or for
    /// the whole session ([`Fallback::session_wide`]).
    ///
    /// # Safety
    /// As for [`Self::fall_back_to_software`].
    unsafe fn fall_back(&mut self, gfx: *mut ffi::RdpgfxClientContext, id: u16, why: Fallback) {
        if why.session_wide() {
            self.all_software = true;
            // Those not yet decoding in hardware switch now, at the start of their
            // stream; those that are keep their decoder.
            let idle: Vec<u16> = self
                .surfaces
                .iter()
                .filter(|&(&other, s)| other != id && !s.software && !s.streaming)
                .map(|(&other, _)| other)
                .collect();
            tracing::warn!(
                surface = id,
                "hardware H.264 failed: no new hardware decoder for the rest of the session"
            );
            for other in idle {
                // SAFETY: forwarded contract.
                unsafe { self.fall_back_to_software(gfx, other) };
            }
        }
        // SAFETY: forwarded contract.
        unsafe { self.fall_back_to_software(gfx, id) };
    }

    /// Stop hardware decoding for every surface, and for those created later.
    ///
    /// # Safety
    /// As for [`Self::fall_back_to_software`].
    unsafe fn all_to_software(&mut self, gfx: *mut ffi::RdpgfxClientContext) {
        self.all_software = true;
        let ids: Vec<u16> = self.surfaces.keys().copied().collect();
        for id in ids {
            // SAFETY: forwarded contract.
            unsafe { self.fall_back_to_software(gfx, id) };
        }
    }

    /// Stop hardware decoding for surface `id` (FreeRDP's software decoder takes over;
    /// the video pixels are copied back first).
    ///
    /// # Safety
    /// `gfx` must be the graphics context these hooks are installed on, and this must
    /// run on its channel thread, which owns the surfaces' memory.
    unsafe fn fall_back_to_software(&mut self, gfx: *mut ffi::RdpgfxClientContext, id: u16) {
        let area = match self.surfaces.get(&id) {
            Some(s) => s.region.clone(),
            None => return,
        };
        // SAFETY: forwarded contract.
        unsafe { self.read_back(gfx, id, area.rects()) };
        if let Some(s) = self.surfaces.get_mut(&id) {
            s.software = true;
            s.decoder = None;
            s.streaming = false;
            s.frame = None;
            s.nv12 = None;
            s.region = Region::new();
            s.dirty = true;
        }
    }
}

// ---- callbacks ---------------------------------------------------------------

/// Call FreeRDP's original callback (if it had one).
///
/// # Safety
/// `gfx` and `pdu` are what FreeRDP passed to the hook being forwarded.
unsafe fn through<P>(
    f: Option<unsafe extern "C" fn(*mut ffi::RdpgfxClientContext, *const P) -> ffi::UINT>,
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const P,
) -> ffi::UINT {
    match f {
        // SAFETY: FreeRDP's own callback with the arguments it gave us.
        Some(f) => unsafe { f(gfx, pdu) },
        None => OK,
    }
}

macro_rules! call {
    ($orig:expr, $field:ident, $gfx:expr, $pdu:expr) => {
        through($orig.$field, $gfx, $pdu)
    };
}

unsafe extern "C" fn surface_command(
    gfx: *mut ffi::RdpgfxClientContext,
    cmd: *const ffi::RDPGFX_SURFACE_COMMAND,
) -> ffi::UINT {
    // SAFETY: FreeRDP passes a valid context and command.
    let c = unsafe { &*cmd };
    let id = c.surfaceId as u16;
    let rect = Rect::new(
        c.left,
        c.top,
        c.right.saturating_sub(c.left),
        c.bottom.saturating_sub(c.top),
    );
    enum Next {
        Software,
        Done,
        Verify(Arc<HwFrame>, Vec<Rect>),
    }
    // SAFETY: valid context; the closure runs with the hooks locked, calling only
    // libavcodec and our own surface bookkeeping (no FreeRDP callbacks).
    let r = unsafe {
        with_hooks(gfx, |h| {
            *h.stats.codecs.entry(c.codecId).or_default() += 1;
            let avc = c.codecId == ffi::RDPGFX_CODECID_AVC420 && !c.extra.is_null();
            let usable = h.surfaces.get(&id).is_some_and(|s| !s.software);
            if !(avc && usable) {
                // Another codec (or a software surface): it may write only parts of
                // its rectangle (RemoteFX tiles, alpha), so keep what it doesn't.
                // Progressive commands come with an empty rectangle but may paint
                // anywhere on the surface: treat them as covering all of it.
                let r = if rect.width == 0 || rect.height == 0 {
                    let (w, hh) = h.surfaces.get(&id).map_or((0, 0), |s| s.size);
                    Rect::new(0, 0, w, hh)
                } else {
                    rect
                };
                h.before_write(gfx, id, r, true);
                return Next::Software;
            }
            let bs = &*(c.extra as *const ffi::RDPGFX_AVC420_BITMAP_STREAM);
            let data = std::slice::from_raw_parts(bs.data, bs.length as usize);
            let n = if bs.meta.regionRects.is_null() {
                0
            } else {
                bs.meta.numRegionRects as usize
            };
            let (sw, sh) = h.surfaces.get(&id).map_or((0, 0), |s| s.size);
            // FreeRDP bounds the count only by the PDU's length.
            let too_many = n > MAX_REGION_RECTS;
            // Clipped to the surface: FreeRDP checks only that each is well formed.
            let rects: Vec<Rect> = if n == 0 || too_many {
                Vec::new()
            } else {
                std::slice::from_raw_parts(bs.meta.regionRects, n)
                    .iter()
                    .filter_map(|r| clip(rect16(r), sw, sh))
                    .collect()
            };
            let decoders = h.surfaces.values().filter(|s| s.decoder.is_some()).count();
            let all_software = h.all_software;
            let s = h.surfaces.get_mut(&id).expect("checked");
            if s.decoder.is_none() && (all_software || decoders >= MAX_HW_DECODERS) {
                tracing::info!(
                    surface = id,
                    all_software,
                    "no hardware decoder for this surface; software"
                );
                h.fall_back(gfx, id, Fallback::Limit);
                return Next::Software;
            }
            if s.decoder.is_none() {
                // The decoder refuses streams larger than the surface they draw on.
                // H.264 codes whole macroblocks, so a 1280×761 surface arrives as a
                // 1280×768 picture: allow for alignment (64 covers any encoder's).
                let align = |v: u32| u64::from(v.div_ceil(64) * 64);
                let max_pixels = (align(sw) * align(sh)).max(64 * 64) as i64;
                match H264Decoder::new(max_pixels) {
                    Ok(d) => {
                        s.decoder = Some(d);
                        s.streaming = true;
                    }
                    Err(e) => {
                        // The probe found one working: the device is failing now.
                        tracing::warn!("hardware decoder: {e}");
                        h.fall_back(gfx, id, Fallback::Failed);
                        return Next::Software;
                    }
                }
            }
            match s.decoder.as_mut().expect("set").decode(data) {
                Ok(Some(frame)) => {
                    let frame = Arc::new(frame);
                    s.frame = Some(frame.clone());
                    s.nv12 = None;
                    if too_many || rects.len() > MAX_COMMAND_RECTS {
                        // Too many to track: this frame goes to the framebuffer, as
                        // FreeRDP's decoder would put it (the earlier region from the
                        // same frame first, then the command's rectangles).
                        tracing::debug!(
                            surface = id,
                            rects = n,
                            "many video rectangles; flattening"
                        );
                        h.flatten(gfx, id);
                        // Converting each rectangle repeats the work where they
                        // overlap (FreeRDP accepts any number of copies of the whole
                        // surface). An encoder's rectangles don't overlap much: past
                        // twice the surface, or past MAX_REGION_RECTS rectangles, skip
                        // this frame's pixels instead (the decoder keeps its state;
                        // nothing outside the mask is drawn).
                        let area: u64 = rects
                            .iter()
                            .map(|r| u64::from(r.width) * u64::from(r.height))
                            .sum();
                        if !too_many && area <= 2 * u64::from(sw) * u64::from(sh) {
                            h.read_back(gfx, id, &rects);
                        } else {
                            tracing::debug!(
                                surface = id,
                                rects = n,
                                "video rectangles overlap; frame skipped"
                            );
                        }
                    } else {
                        for r in &rects {
                            s.region.union_rect(*r);
                        }
                        h.bound(gfx, id);
                    }
                    let s = h.surfaces.get_mut(&id).expect("checked");
                    s.new_frame = true;
                    s.dirty = true;
                    h.stats.frames += 1;
                    if h.verify {
                        Next::Verify(frame, rects)
                    } else {
                        Next::Done
                    }
                }
                Ok(None) => Next::Done,
                Err(e) => {
                    tracing::warn!("hardware H.264 decode failed ({e}); software from now on");
                    h.fall_back(gfx, id, Fallback::Failed);
                    Next::Software
                }
            }
        })
    };
    match r {
        None => OK, // not installed: unreachable (hooks are only set with state)
        Some((Next::Done, _)) => OK,
        // SAFETY: forwarding FreeRDP's arguments.
        Some((Next::Software, orig)) => unsafe { call!(orig, surface_command, gfx, cmd) },
        Some((Next::Verify(frame, rects), orig)) => {
            // FreeRDP decodes too (into the framebuffer, which the test compares the
            // rendered video against); check the decoders agree on every pixel.
            // SAFETY: forwarding FreeRDP's arguments.
            let rc = unsafe { call!(orig, surface_command, gfx, cmd) };
            // SAFETY: as above; surface memory read on its owning thread.
            unsafe { verify(gfx, id, &frame, &rects) };
            rc
        }
    }
}

/// Verify mode: hardware-decoded pixels (converted like FreeRDP) vs FreeRDP's own.
///
/// # Safety
/// `gfx` must be a valid graphics context, and this must run on its channel thread,
/// which owns surface `id`'s memory.
unsafe fn verify(gfx: *mut ffi::RdpgfxClientContext, id: u16, frame: &HwFrame, rects: &[Rect]) {
    let Ok(nv12) = frame.download() else { return };
    // SAFETY: FreeRDP's surface memory, on the channel thread.
    let (mismatch, total) = unsafe {
        let get = (*gfx).GetSurfaceData.expect("GetSurfaceData");
        let surf = get(gfx, id) as *mut ffi::gdiGfxSurface;
        if surf.is_null() {
            return;
        }
        let surf = &*surf;
        let stride = surf.scanline as usize;
        let have = std::slice::from_raw_parts(surf.data, stride * surf.height as usize);
        let mut mine = have.to_vec();
        let mut mismatch = 0u64;
        let mut total = 0u64;
        let mut maxd = 0;
        let mut at = (0, 0, [0u8; 3], [0u8; 3]);
        for r in rects {
            let Some(r) = r.intersect(Rect::new(0, 0, surf.width, surf.height)) else {
                continue;
            };
            nv12.to_bgrx_freerdp_pairing(r, &mut mine, stride);
            for y in r.y..r.y + r.height {
                for x in r.x..r.x + r.width {
                    let o = y as usize * stride + x as usize * 4;
                    total += 1;
                    if mine[o..o + 3] != have[o..o + 3] {
                        mismatch += 1;
                        let d = (0..3)
                            .map(|k| (mine[o + k] as i32 - have[o + k] as i32).abs())
                            .max()
                            .unwrap_or(0);
                        if d > maxd {
                            maxd = d;
                            at = (
                                x,
                                y,
                                [mine[o], mine[o + 1], mine[o + 2]],
                                [have[o], have[o + 1], have[o + 2]],
                            );
                        }
                    }
                }
            }
        }
        if mismatch > 0 {
            tracing::debug!(
                maxd,
                ?at,
                ?rects,
                w = surf.width,
                h = surf.height,
                fw = nv12.width,
                fh = nv12.height,
                "verify detail (x, y, hw BGR, sw BGR)"
            );
        }
        (mismatch, total)
    };
    // SAFETY: as above.
    unsafe {
        with_hooks(gfx, |h| {
            h.stats.verified += 1;
            h.stats.mismatched_px += mismatch;
            if mismatch > 0 && h.stats.verified <= 5 {
                tracing::warn!(
                    mismatch,
                    total,
                    "hardware and software H.264 decodes differ"
                );
            }
        });
    }
}

unsafe extern "C" fn solid_fill(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_SOLID_FILL_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU (FreeRDP callback contract).
    unsafe {
        let p = &*pdu;
        let rects: Vec<Rect> = if p.fillRects.is_null() {
            Vec::new()
        } else {
            std::slice::from_raw_parts(p.fillRects, p.fillRectCount as usize)
                .iter()
                .map(rect16)
                .collect()
        };
        let orig = with_hooks(gfx, |h| {
            for r in rects {
                h.before_write(gfx, p.surfaceId, r, false);
            }
        });
        match orig {
            Some((_, o)) => call!(o, solid_fill, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn surface_to_surface(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_SURFACE_TO_SURFACE_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        let p = &*pdu;
        let src = rect16(&p.rectSrc);
        let pts = if p.destPts.is_null() {
            &[][..]
        } else {
            std::slice::from_raw_parts(p.destPts, p.destPtsCount as usize)
        };
        let orig = with_hooks(gfx, |h| {
            if let Some(s) = h.surfaces.get(&p.surfaceIdSrc) {
                let area = s.region.intersect_rect(src);
                h.read_back(gfx, p.surfaceIdSrc, area.rects());
            }
            for pt in pts {
                let d = Rect::new(pt.x as u32, pt.y as u32, src.width, src.height);
                h.before_write(gfx, p.surfaceIdDest, d, false);
            }
        });
        match orig {
            Some((_, o)) => call!(o, surface_to_surface, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn surface_to_cache(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_SURFACE_TO_CACHE_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        let p = &*pdu;
        let src = rect16(&p.rectSrc);
        let orig = with_hooks(gfx, |h| {
            if let Some(s) = h.surfaces.get(&p.surfaceId) {
                let area = s.region.intersect_rect(src);
                h.read_back(gfx, p.surfaceId, area.rects());
            }
        });
        match orig {
            Some((_, o)) => call!(o, surface_to_cache, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn cache_to_surface(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_CACHE_TO_SURFACE_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU; the cache entry belongs to FreeRDP's GDI.
    unsafe {
        let p = &*pdu;
        let (w, h) = match (*gfx).GetCacheSlotData {
            Some(get) => {
                let e = get(gfx, p.cacheSlot) as *const ffi::gdiGfxCacheEntry;
                if e.is_null() {
                    (0, 0)
                } else {
                    ((*e).width, (*e).height)
                }
            }
            None => (0, 0),
        };
        let pts = if p.destPts.is_null() {
            &[][..]
        } else {
            std::slice::from_raw_parts(p.destPts, p.destPtsCount as usize)
        };
        let orig = with_hooks(gfx, |hk| {
            for pt in pts {
                hk.before_write(
                    gfx,
                    p.surfaceId,
                    Rect::new(pt.x as u32, pt.y as u32, w, h),
                    false,
                );
            }
        });
        match orig {
            Some((_, o)) => call!(o, cache_to_surface, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn create_surface(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_CREATE_SURFACE_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        let id = (*pdu).surfaceId;
        let size = ((*pdu).width as u32, (*pdu).height as u32);
        match with_hooks(gfx, |h| h.create(id, size)) {
            Some((_, o)) => call!(o, create_surface, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn delete_surface(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_DELETE_SURFACE_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        let id = (*pdu).surfaceId;
        match with_hooks(gfx, |h| h.delete(id)) {
            Some((_, o)) => call!(o, delete_surface, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn reset_graphics(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_RESET_GRAPHICS_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        match with_hooks(gfx, |h| {
            for (id, s) in h.surfaces.drain() {
                if s.shown {
                    h.removed.push(id);
                }
            }
        }) {
            Some((_, o)) => call!(o, reset_graphics, gfx, pdu),
            None => OK,
        }
    }
}

unsafe extern "C" fn map_output(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_MAP_SURFACE_TO_OUTPUT_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    unsafe {
        let p = &*pdu;
        let Some((_, o)) = with_hooks(gfx, |_| ()) else {
            return OK;
        };
        // FreeRDP checks that the surface exists and isn't mapped to a window, and that
        // the origin is at most 32766, not that the surface lies within the desktop
        // (the renderer clips each layer to it). Record the mapping only once FreeRDP
        // has accepted it.
        let rc = call!(o, map_output, gfx, pdu);
        if rc == OK {
            with_hooks(gfx, |h| {
                if let Some(s) = h.surfaces.get_mut(&p.surfaceId) {
                    s.origin = (p.outputOriginX, p.outputOriginY);
                    s.mapped = true;
                    s.dirty = true;
                }
            });
        }
        rc
    }
}

/// Scaled outputs and RemoteApp windows aren't shown as layers: software for those.
///
/// # Safety
/// As for [`with_hooks`].
unsafe fn unmappable(gfx: *mut ffi::RdpgfxClientContext, id: u16) -> Option<Orig> {
    // SAFETY: forwarded contract.
    unsafe {
        with_hooks(gfx, |h| {
            h.fall_back(gfx, id, Fallback::Unmappable);
            if let Some(s) = h.surfaces.get_mut(&id) {
                s.mapped = false;
            }
        })
        .map(|(_, o)| o)
    }
}

unsafe extern "C" fn map_scaled_output(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_MAP_SURFACE_TO_SCALED_OUTPUT_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    match unsafe { unmappable(gfx, (*pdu).surfaceId) } {
        // SAFETY: forwarding FreeRDP's arguments.
        Some(o) => unsafe { call!(o, map_scaled_output, gfx, pdu) },
        None => OK,
    }
}

unsafe extern "C" fn map_window(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_MAP_SURFACE_TO_WINDOW_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    match unsafe { unmappable(gfx, (*pdu).surfaceId) } {
        // SAFETY: forwarding FreeRDP's arguments.
        Some(o) => unsafe { call!(o, map_window, gfx, pdu) },
        None => OK,
    }
}

unsafe extern "C" fn map_scaled_window(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU.
    match unsafe { unmappable(gfx, (*pdu).surfaceId) } {
        // SAFETY: forwarding FreeRDP's arguments.
        Some(o) => unsafe { call!(o, map_scaled_window, gfx, pdu) },
        None => OK,
    }
}

unsafe extern "C" fn end_frame(
    gfx: *mut ffi::RdpgfxClientContext,
    pdu: *const ffi::RDPGFX_END_FRAME_PDU,
) -> ffi::UINT {
    // SAFETY: valid context and PDU. FreeRDP's EndFrame flushes surfaces to the
    // framebuffer (→ our end_paint, which attaches the video updates); a frame with
    // only video changes paints nothing, so send those here.
    unsafe {
        let Some((_, o)) = with_hooks(gfx, |_| ()) else {
            return OK;
        };
        let rc = call!(o, end_frame, gfx, pdu);
        if let Some(st) = state_of(gfx) {
            st.video.emit_frame(st, Vec::new());
        }
        rc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hooks() -> Hooks {
        Hooks {
            orig: Orig {
                surface_command: None,
                solid_fill: None,
                surface_to_surface: None,
                surface_to_cache: None,
                cache_to_surface: None,
                create_surface: None,
                delete_surface: None,
                reset_graphics: None,
                map_output: None,
                map_scaled_output: None,
                map_window: None,
                map_scaled_window: None,
                end_frame: None,
            },
            verify: false,
            all_software: false,
            surfaces: HashMap::new(),
            removed: Vec::new(),
            stats: Stats::default(),
        }
    }

    fn software(h: &Hooks) -> Vec<u16> {
        let mut ids: Vec<u16> = h
            .surfaces
            .iter()
            .filter(|(_, s)| s.software)
            .map(|(&id, _)| id)
            .collect();
        ids.sort();
        ids
    }

    /// [`Hooks::fall_back`] where no surface has a video region.
    fn fall_back(h: &mut Hooks, id: u16, why: Fallback) {
        assert!(h.surfaces.values().all(|s| s.region.is_empty()));
        // SAFETY: with no video region, falling back copies no pixels back into
        // surface memory, so it never uses the graphics context (null here).
        unsafe { h.fall_back(std::ptr::null_mut(), id, why) }
    }

    #[test]
    fn a_hardware_failure_turns_new_hardware_decoders_off_for_the_session() {
        let mut h = hooks();
        for id in 1..=3 {
            h.create(id, (64, 64));
        }
        // The decoder limit, a scaled or RemoteApp surface: that surface only.
        fall_back(&mut h, 1, Fallback::Limit);
        fall_back(&mut h, 2, Fallback::Unmappable);
        assert_eq!(software(&h), [1, 2]);
        assert!(!h.all_software);
        // A server deleting and creating a surface gets a fresh one, for now.
        h.delete(1);
        h.create(1, (64, 64));
        assert_eq!(software(&h), [2]);

        // Surface 5 is decoding in hardware (its decoder has the stream).
        h.create(5, (64, 64));
        h.surfaces.get_mut(&5).unwrap().streaming = true;

        // A decode error (or a decoder that can't be created): every surface not yet
        // decoding in hardware...
        fall_back(&mut h, 3, Fallback::Failed);
        assert_eq!(software(&h), [1, 2, 3]);
        // ...and every later one, however the server goes about it.
        h.delete(3);
        h.create(3, (64, 64));
        h.create(4, (64, 64));
        h.create(1, (128, 128));
        assert_eq!(software(&h), [1, 2, 3, 4]);
        assert!(h.all_software);
        // The one mid-stream keeps its decoder, until that fails too.
        assert!(h.surfaces[&5].streaming);
        fall_back(&mut h, 5, Fallback::Failed);
        assert_eq!(software(&h), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn invalidate_keeps_the_region_small() {
        let mut region = std::mem::MaybeUninit::<ffi::REGION16>::uninit();
        let r = region.as_mut_ptr();
        // SAFETY: region16_init initialises the region, which only this test uses;
        // region16_uninit frees it. region16_extents points into it.
        unsafe {
            ffi::region16_init(r);
            // 100 000 separate 1×1 rectangles (every other pixel of every other row):
            // unbounded, each union would cost more than the one before.
            for i in 0..100_000u32 {
                let (x, y) = ((i % 500) as u16 * 2, (i / 500) as u16 * 2);
                let px = ffi::RECTANGLE_16 {
                    left: x,
                    top: y,
                    right: x + 1,
                    bottom: y + 1,
                };
                invalidate(r, &px);
                assert!(ffi::region16_n_rects(r) as usize <= MAX_INVALID_RECTS);
            }
            let e = *ffi::region16_extents(r);
            assert_eq!((e.left, e.top, e.right, e.bottom), (0, 0, 999, 399));
            ffi::region16_uninit(r);
        }
    }
}
