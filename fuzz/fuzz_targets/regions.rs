// SPDX-License-Identifier: Apache-2.0
//! The region arithmetic the GFX hooks keep per surface (`transom-view-core::video`),
//! where the video frame rather than the framebuffer holds a surface's pixels. The
//! server picks every rectangle and origin, and the tile grid it damages.
//!
//! Small coordinates: each step is compared, pixel by pixel, with a bitmap. Full
//! `u32` coordinates: no step panics, the rectangles never overlap, and a union or a
//! subtraction covers or clears exactly the rectangle (up to `u32::MAX`, where every
//! rectangle ends).
#![no_main]

use libfuzzer_sys::arbitrary::{Result, Unstructured};
use libfuzzer_sys::fuzz_target;
use transom_view_core::engine::Rect;
use transom_view_core::geometry::{Size, remote_desktop_size_ok};
use transom_view_core::tiles::TileGrid;
use transom_view_core::video::Region;

/// Steps per input: enough for regions of dozens of rectangles.
const STEPS: usize = 48;
/// The bitmap's side: small rectangles (ending by 32) moved by up to 15 stay inside.
const SIDE: u32 = 64;

fuzz_target!(|data: &[u8]| {
    let mut u = Unstructured::new(data);
    let _ = match u.int_in_range(0..=2u8) {
        Ok(0) => small(&mut u),
        Ok(1) => full(&mut u),
        _ => tiles(&mut u),
    };
});

fn small_rect(u: &mut Unstructured) -> Result<Rect> {
    Ok(Rect::new(
        u.int_in_range(0..=15)?,
        u.int_in_range(0..=15)?,
        u.int_in_range(0..=16)?,
        u.int_in_range(0..=16)?,
    ))
}

/// A set of pixels in `SIDE × SIDE`.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Bitmap(Vec<bool>);

impl Bitmap {
    fn new() -> Self {
        Self(vec![false; (SIDE * SIDE) as usize])
    }

    fn pixels(r: Rect) -> impl Iterator<Item = (u32, u32)> {
        (r.y..r.y + r.height).flat_map(move |y| (r.x..r.x + r.width).map(move |x| (x, y)))
    }

    fn set(&mut self, r: Rect, on: bool) {
        for (x, y) in Self::pixels(r) {
            self.0[(y * SIDE + x) as usize] = on;
        }
    }

    fn get(&self, x: u32, y: u32) -> bool {
        x < SIDE && y < SIDE && self.0[(y * SIDE + x) as usize]
    }

    /// The pixels `f` keeps, each moved to where `f` says.
    fn map(&self, f: impl Fn(u32, u32) -> Option<(u32, u32)>) -> Bitmap {
        let mut out = Bitmap::new();
        for y in 0..SIDE {
            for x in 0..SIDE {
                if self.get(x, y)
                    && let Some((x, y)) = f(x, y)
                {
                    out.0[(y * SIDE + x) as usize] = true;
                }
            }
        }
        out
    }

    /// `rects` as pixels; each pixel in at most one, and each rectangle non-empty.
    fn of(rects: &[Rect]) -> Bitmap {
        let mut out = Bitmap::new();
        for &r in rects {
            assert!(!r.is_empty(), "an empty rectangle: {r:?}");
            for (x, y) in Self::pixels(r) {
                assert!(x < SIDE && y < SIDE, "{r:?} outside the model");
                let p = &mut out.0[(y * SIDE + x) as usize];
                assert!(!*p, "rectangles overlap at ({x}, {y}): {rects:?}");
                *p = true;
            }
        }
        out
    }

    fn count(&self) -> u64 {
        self.0.iter().filter(|&&p| p).count() as u64
    }
}

fn small(u: &mut Unstructured) -> Result<()> {
    let mut region = Region::new();
    let mut model = Bitmap::new();
    for _ in 0..STEPS {
        match u.int_in_range(0..=4u8)? {
            0 => {
                let r = small_rect(u)?;
                region.union_rect(r);
                model.set(r, true);
            }
            1 => {
                let r = small_rect(u)?;
                region.subtract_rect(r);
                model.set(r, false);
            }
            2 => {
                let r = small_rect(u)?;
                let inside = model
                    .map(|x, y| (r.intersect(Rect::new(x, y, 1, 1)).is_some()).then_some((x, y)));
                assert_eq!(Bitmap::of(region.intersect_rect(r).rects()), inside);
            }
            3 => {
                let (dx, dy) = (u.int_in_range(0..=15)?, u.int_in_range(0..=15)?);
                let moved = model.map(|x, y| Some((x + dx, y + dy)));
                assert_eq!(Bitmap::of(region.translated(dx, dy).rects()), moved);
            }
            _ => {
                let origin = (u.int_in_range(0..=15)?, u.int_in_range(0..=15)?);
                let bounds = Rect::new(
                    u.int_in_range(0..=SIDE - 1)?,
                    u.int_in_range(0..=SIDE - 1)?,
                    u.int_in_range(0..=SIDE)?,
                    u.int_in_range(0..=SIDE)?,
                );
                let shown = model.map(|x, y| {
                    let (x, y) = (x + origin.0, y + origin.1);
                    bounds.intersect(Rect::new(x, y, 1, 1)).map(|_| (x, y))
                });
                let placed: Vec<Rect> = region.placed(origin, bounds).collect();
                assert_eq!(Bitmap::of(&placed), shown);
            }
        }
        assert_eq!(Bitmap::of(region.rects()), model);
        assert_eq!(region.area(), model.count());
        assert_eq!(region.is_empty(), model.count() == 0);
    }
    Ok(())
}

fn full_rect(u: &mut Unstructured) -> Result<Rect> {
    Ok(Rect::new(
        u.arbitrary()?,
        u.arbitrary()?,
        u.arbitrary()?,
        u.arbitrary()?,
    ))
}

/// Pixels in `r`, which ends at `u32::MAX` if it would end past it.
fn area(r: Rect) -> u64 {
    let w = r.x.saturating_add(r.width) - r.x;
    let h = r.y.saturating_add(r.height) - r.y;
    u64::from(w) * u64::from(h)
}

fn disjoint(rects: &[Rect]) {
    for (i, a) in rects.iter().enumerate() {
        assert!(area(*a) > 0, "an empty rectangle: {a:?}");
        for b in &rects[i + 1..] {
            assert!(a.intersect(*b).is_none(), "{a:?} and {b:?} overlap");
        }
    }
}

fn full(u: &mut Unstructured) -> Result<()> {
    let mut region = Region::new();
    for _ in 0..STEPS / 2 {
        let r = full_rect(u)?;
        match u.int_in_range(0..=3u8)? {
            0 => {
                region.union_rect(r);
                assert_eq!(
                    region.intersect_rect(r).area(),
                    area(r),
                    "after adding {r:?}"
                );
            }
            1 => {
                region.subtract_rect(r);
                assert!(region.intersect_rect(r).is_empty(), "after removing {r:?}");
            }
            2 => {
                let inside = region.intersect_rect(r);
                for &i in inside.rects() {
                    assert_eq!(r.intersect(i), Some(i), "{i:?} outside {r:?}");
                }
                assert!(inside.area() <= region.area());
            }
            _ => {
                let origin = (u.arbitrary()?, u.arbitrary()?);
                for p in region.placed(origin, r) {
                    assert_eq!(r.intersect(p), Some(p), "{p:?} outside {r:?}");
                }
                let moved = region.translated(origin.0, origin.1);
                assert_eq!(moved.rects().len(), region.rects().len());
            }
        }
        let sum: u64 = region.rects().iter().map(|&r| area(r)).sum();
        assert_eq!(region.area(), sum);
    }
    // Once, not per step: a union of large rectangles can be thousands of pieces.
    disjoint(region.rects());
    Ok(())
}

/// The tiles a damage rectangle touches, on a desktop the engine accepts: each in the
/// grid, and together covering the damage's part of the desktop.
fn tiles(u: &mut Unstructured) -> Result<()> {
    let size = Size::new(u.int_in_range(1..=32766)?, u.int_in_range(1..=32766)?);
    if !remote_desktop_size_ok(size) {
        return Ok(());
    }
    let grid = TileGrid::new(size);
    for _ in 0..8 {
        let damage = full_rect(u)?;
        let mut covered = 0u64;
        for t in grid.tiles_for(damage) {
            assert!(t < grid.len(), "tile {t} of {}", grid.len());
            let rect = grid.tile_rect(t);
            assert!(
                rect.intersect(damage).is_some(),
                "tile {t} misses {damage:?}"
            );
            covered += area(rect.intersect(damage).expect("checked"));
        }
        let want = damage.clip(size).map_or(0, area);
        assert_eq!(covered, want, "{damage:?} on {size:?}");
    }
    Ok(())
}
