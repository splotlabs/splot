// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Open-loop hierarchical motion estimation on source frames.
//!
//! Each frame's luma, reduced to 8 bits, has a full-resolution level and four
//! rounded 2x2-mean levels (half to a sixteenth per side), each covering
//! whole 64x64 superblocks and padded by replicated samples. The lookahead
//! keeps them, without the full level when the fast search does not read it.
//! The motion of a frame against another is searched
//! per superblock: a full search on the quarter level over the preset's
//! `hme_range`, scaled by the frames' distance; a search for a longer vector
//! from the sixteenth level when that one matches badly ([`far_motion`]), kept
//! when the superblocks around it confirm it ([`confirmed_far`]); a refinement
//! of [`REFINE`] samples around both on the half level; then full
//! searches at full resolution around that centre over `me_range`, shrunk
//! when the half-level SAD and vector are small, and around the zero vector
//! over half of that.
//! Each level first scores the zero (or inherited) vector, so ties keep it.
//! Every position scores the superblock's 8x8 blocks four horizontal
//! positions at a time; their SADs sum to 16x16, 32x32 and 64x64 blocks, and
//! each block keeps its best vector. Scores are integer SADs per superblock,
//! so the result does not depend on the thread count.

use std::sync::Arc;

use splot_core::simd::SimdBackend;
use splot_parallel::WorkerPool;

use crate::frame::{SourceFrame, SourcePlanes};
use crate::kernels::motion::{Grid, Motion, WAYS, block_sads, half_row, luma_row};
use crate::preset::PresetParams;
use fearless_simd::Simd;
use splot_recon::{PlaneSize, PlaneSlice, ReconSample};

/// The side of a superblock, the unit of the search, in full samples.
pub(crate) const SB: usize = 64;
/// Replicated samples around the full-resolution plane; level `l` keeps
/// `PAD >> l`. A block that a vector moves further out is not searched.
const PAD: usize = 128;
/// The half-level refinement radius around the quarter-level vector.
const REFINE: i16 = 2;
/// The radius of the search on the sixteenth level: 128 full samples, and 16
/// to 32 more to the sides, where [`scan`] scores whole groups of positions.
const FAR: i32 = 8;
/// The most by which two far vectors of one motion differ, in quarter samples.
const FAR_AGREES: u16 = 3;
/// The reference distance beyond which the coarse range stops growing.
const MAX_DISTANCE_SCALE: u64 = 6;
/// Mean half-level SADs per sample at or below which the full-resolution
/// range halves, and quarters when the vector is also within [`STILL_MV`]
/// full samples. Below the first, the quarter level needs no [`far_motion`].
const LOW_SAD: u32 = 4;
const STILL_SAD: u32 = 2;
const STILL_MV: i16 = 8;
/// Where each block size starts in a [`Tree`]: 64 8x8 blocks, then 16
/// 16x16, 4 32x32 and the 64x64 block, each in raster order.
const OFFSETS: [usize; 5] = [0, 64, 80, 84, 85];

/// The best motion of every block of one superblock, laid out by [`OFFSETS`].
type Tree = [Motion; 85];

/// One padded motion-search plane covering `width x height` samples.
pub(crate) struct Plane<T = u8> {
    samples: Vec<T>,
    pub(crate) stride: usize,
    pub(crate) pad: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl<T: Copy + Default> Plane<T> {
    /// The plane whose row `y` `fill` writes, padded by `pad` copies of its
    /// edge samples. It clears one row at a time, which is still in the cache
    /// when `fill` writes it.
    #[expect(clippy::inline_always, reason = "retain SIMD target features")]
    #[inline(always)]
    pub(crate) fn build(
        width: usize,
        height: usize,
        pad: usize,
        mut fill: impl FnMut(usize, &mut [T]),
    ) -> Self {
        let stride = width + 2 * pad;
        let mut samples = Vec::with_capacity(stride * (height + 2 * pad));
        for y in 0..height {
            let start = samples.len();
            samples.resize(start + stride, T::default());
            let row = &mut samples[start..];
            fill(y, &mut row[pad..pad + width]);
            let (left, right) = (row[pad], row[pad + width - 1]);
            row[..pad].fill(left);
            row[pad + width..].fill(right);
            let copies = if y == 0 { pad } else { 0 } + if y + 1 == height { pad } else { 0 };
            for _ in 0..copies {
                samples.extend_from_within(start..start + stride);
            }
        }
        Self {
            samples,
            stride,
            pad,
            width,
            height,
        }
    }

    /// The samples from `(x, y)` on, which may lie in the padding; `None`
    /// when a `w x h` block there leaves the padded plane.
    pub(crate) fn block(&self, x: i32, y: i32, w: usize, h: usize) -> Option<&[T]> {
        let px = usize::try_from(x + self.pad as i32).ok()?;
        let py = usize::try_from(y + self.pad as i32).ok()?;
        (px + w <= self.stride && py + h <= self.height + 2 * self.pad)
            .then(|| &self.samples[py * self.stride + px..])
    }

    /// The columns `x` where a block of `w` columns is inside the padded plane.
    pub(crate) const fn columns(&self, w: usize) -> core::ops::Range<i32> {
        let pad = self.pad as i32;
        -pad..self.stride as i32 - pad - w as i32 + 1
    }

    pub(crate) fn samples(&self) -> &[T] {
        &self.samples
    }

    pub(crate) fn packed(samples: Vec<T>, width: usize, height: usize) -> Self {
        debug_assert_eq!(samples.len(), width * height);
        Self {
            samples,
            stride: width,
            pad: 0,
            width,
            height,
        }
    }

    /// The visible samples of row `y`.
    pub(crate) fn row(&self, y: usize) -> &[T] {
        &self.samples[(y + self.pad) * self.stride + self.pad..][..self.width]
    }
}

impl<T: ReconSample> Plane<T> {
    /// The samples without the padding; `None` for a plane without samples.
    pub(crate) fn visible(&self) -> Option<PlaneSlice<'_, T>> {
        let samples = self.samples.get(self.pad * self.stride + self.pad..)?;
        PlaneSlice::from_strided(samples, self.stride, self.width, self.height).ok()
    }

    /// The samples with the padding, and the padding.
    pub(crate) fn padded(&self) -> splot_recon::Result<(PlaneSlice<'_, T>, usize)> {
        let rows = self.height + 2 * self.pad;
        let samples = PlaneSlice::from_strided(&self.samples, self.stride, self.stride, rows)?;
        Ok((samples, self.pad))
    }

    /// The plane, including its padding, scaled by a Q12 brightness gain.
    pub(crate) fn scaled(&self, backend: SimdBackend, gain: u32) -> Self {
        let mut samples = vec![T::default(); self.samples.len()];
        crate::kernels::scale_samples(backend, &self.samples, &mut samples, gain);
        Self { samples, ..*self }
    }

    /// The plane of the rounded 2×2 means, padded by `pad`.
    pub(crate) fn halved<S: Simd>(&self, simd: S, pad: usize) -> Self {
        let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
        splot_core::in_scope!(
            simd,
            Self::build(
                width,
                height,
                pad,
                #[inline(always)]
                |y, out| {
                    let bottom = self.row((2 * y + 1).min(self.height - 1));
                    half_row(simd, self.row(2 * y), bottom, out);
                },
            )
        )
    }
}

impl Plane {
    /// The sample at `(x, y)`, clamped to the padded plane.
    pub(crate) fn sample(&self, x: i32, y: i32) -> u8 {
        let clamp =
            |v: i32, extent: usize| (v + self.pad as i32).clamp(0, extent as i32 - 1) as usize;
        let (x, y) = (clamp(x, self.stride), clamp(y, self.height + 2 * self.pad));
        self.samples[y * self.stride + x]
    }
}

/// The minimum 8x8 SAD over the 3×3 neighbourhood of each centre. Ties
/// favour the first centre, then rows and columns in `[0, -1, 1]` order.
/// Keep the four-position search bound for candidates at the padded edge.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
pub(crate) fn best_near<S: Simd>(
    simd: S,
    (current, reference): (&Plane, &Plane),
    (x, y): (i32, i32),
    centres: &[[i32; 2]],
) -> Option<(u32, [i32; 2])> {
    let source = current.block(x, y, 8, 8)?;
    let mut best = (u32::MAX, [0; 2]);
    for &[cx, cy] in centres {
        for dy in [0, -1, 1] {
            let (left, top) = (x + cx - 1, y + cy + dy);
            let Some(candidate) = reference.block(left, top, 8 + WAYS - 1, 8) else {
                continue;
            };
            let values = block_sads(
                simd,
                (source, current.stride),
                (candidate, reference.stride),
                [1, 0, 2],
            );
            for (sad, dx) in values.into_iter().zip([0, -1, 1]) {
                if sad < best.0 {
                    best = (sad, [cx + dx, cy + dy]);
                    if sad == 0 {
                        return Some(best);
                    }
                }
            }
        }
    }
    (best.0 != u32::MAX).then_some(best)
}

fn full_plane<S: Simd, T: ReconSample>(simd: S, luma: &[T], size: PlaneSize, shift: u32) -> Plane {
    let (width, height) = (size.width(), size.height());
    splot_core::in_scope!(
        simd,
        Plane::build(
            width.div_ceil(SB) * SB,
            height.div_ceil(SB) * SB,
            PAD,
            #[inline(always)]
            |y, out| {
                let row = &luma[y.min(height - 1) * width..][..width];
                luma_row(simd, row, shift, out);
            },
        )
    )
}

/// The levels of one frame's luma below the full one.
pub(crate) struct Pyramid {
    levels: [Arc<Plane>; 4],
}

impl Pyramid {
    /// Full-resolution luma shifted to eight bits, and the four levels below it.
    pub(crate) fn from_frame(backend: Option<SimdBackend>, frame: &SourceFrame) -> (Plane, Self) {
        let size = frame.plane_sizes()[0];
        let shift = u32::from(frame.bit_depth().bits() - 8);
        crate::kernels::encode_simd!(backend, simd => {
            let full = match frame.planes() {
                SourcePlanes::Eight([(luma, _), ..]) => full_plane(simd, luma, size, shift),
                SourcePlanes::Ten([(luma, _), ..]) => full_plane(simd, luma, size, shift),
            };
            let half = full.halved(simd, PAD / 2);
            let quarter = half.halved(simd, PAD / 4);
            let eighth = quarter.halved(simd, PAD / 8);
            let sixteenth = eighth.halved(simd, PAD / 16);
            let levels = [half, quarter, eighth, sixteenth].map(Arc::new);
            (full, Self { levels })
        })
    }

    /// Level `level` of `1..=4`: `1` is half and `4` a sixteenth per side. The
    /// pyramid holds no full level, so `0` clamps to half.
    pub(crate) fn level(&self, level: usize) -> &Plane {
        self.shared_level(level)
    }

    /// [`Self::level`] to hold without the rest of the pyramid.
    pub(crate) fn shared_level(&self, level: usize) -> &Arc<Plane> {
        &self.levels[level.clamp(1, 4) - 1]
    }
}

/// A frame as the search reads it: its full level and its pyramid.
pub(crate) type Levels<'a> = (&'a Plane, &'a Pyramid);

/// The search radii of a preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ranges {
    /// Quarter-level radius against the adjacent frame.
    coarse: i16,
    /// Full-resolution radius around the coarse vector.
    full: i16,
}

impl Ranges {
    pub(crate) fn new(preset: &PresetParams) -> Self {
        Self {
            coarse: i16::from(preset.hme_range),
            full: i16::from(preset.me_range),
        }
    }
}

/// Aggregated open-loop SAD and motion-spread statistics for a `64x64`,
/// `128x128`, or `256x256` region from [`FrameMotion::blocks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RegionMotion {
    pub(crate) sum_sad: u64,
    pub(crate) max_child_sad: u32,
    pub(crate) min_child_sad: u32,
    pub(crate) max_mv_l1_spread: u32,
}

/// The best vector and SAD of every 8x8, 16x16, 32x32 and 64x64 block of a
/// frame against one reference.
pub(crate) struct FrameMotion {
    sb_cols: usize,
    blocks: [Vec<Motion>; 4],
}

impl FrameMotion {
    /// The blocks of side `8 << size` in raster order over the superblock
    /// grid, and how many there are per row.
    pub(crate) fn blocks(&self, size: usize) -> (usize, &[Motion]) {
        let size = size.min(3);
        (self.sb_cols << (3 - size), &self.blocks[size])
    }

    /// Aggregated `(best_sad_sb, median_sb, top_left_sb)` 64x64 superblock
    /// vectors covering a `128x128` / `256x256` leaf `(left, top, width, height)`.
    pub(crate) fn region_seeds(
        &self,
        (left, top, width, height): (usize, usize, usize, usize),
    ) -> [Option<Motion>; 3] {
        if self.sb_cols == 0 || width <= SB && height <= SB {
            return [None; 3];
        }
        let (cols, sbs) = self.blocks(3);
        let rows = sbs.len() / cols.max(1);
        let c0 = left / SB;
        let r0 = top / SB;
        let c1 = (left + width).div_ceil(SB).min(cols);
        let r1 = (top + height).div_ceil(SB).min(rows);
        let mut best: Option<Motion> = None;
        let mut top_left: Option<Motion> = None;
        let mut xs = [0i16; 16];
        let mut ys = [0i16; 16];
        let mut n = 0usize;
        for r in r0..r1 {
            for c in c0..c1 {
                let m = sbs[r * cols + c];
                if m.sad == u32::MAX {
                    continue;
                }
                if r == r0 && c == c0 {
                    top_left = Some(m);
                }
                if best.is_none_or(|b| m.sad < b.sad) {
                    best = Some(m);
                }
                if n < xs.len() {
                    xs[n] = m.mv[0];
                    ys[n] = m.mv[1];
                    n += 1;
                }
            }
        }
        let median = best.filter(|_| n >= 2).map(|b| {
            xs[..n].sort_unstable();
            ys[..n].sort_unstable();
            Motion {
                sad: b.sad,
                mv: [xs[n / 2], ys[n / 2]],
            }
        });
        [best, median, top_left]
    }

    /// Aggregates SAD and `L1` vector spread across the `64x64` superblocks
    /// inside `(x, y, side)` for `side` in `[64, 128, 256]`. Returns `None` if
    /// `(x, y)` is outside the frame grid, unaligned to `64`, or any covered
    /// cell has `sad == u32::MAX`.
    pub(crate) fn region_stats(&self, (x, y, side): (usize, usize, usize)) -> Option<RegionMotion> {
        if self.sb_cols == 0
            || !matches!(side, 64 | 128 | 256)
            || !x.is_multiple_of(SB)
            || !y.is_multiple_of(SB)
        {
            return None;
        }
        let (cols, sbs) = self.blocks(3);
        let rows = sbs.len() / cols;
        let (c0, r0) = (x / SB, y / SB);
        if c0 >= cols || r0 >= rows {
            return None;
        }
        let span = side / SB;
        let (c1, r1) = ((c0 + span).min(cols), (r0 + span).min(rows));
        let mut mvs = [[0i16; 2]; 16];
        let mut count = 0usize;
        let mut sum_sad = 0u64;
        let mut max_child_sad = 0u32;
        let mut min_child_sad = u32::MAX;
        for r in r0..r1 {
            for c in c0..c1 {
                let m = sbs[r * cols + c];
                if m.sad == u32::MAX {
                    return None;
                }
                sum_sad += u64::from(m.sad);
                max_child_sad = max_child_sad.max(m.sad);
                min_child_sad = min_child_sad.min(m.sad);
                mvs[count] = m.mv;
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let mut max_mv_l1_spread = 0u32;
        for i in 0..count {
            for j in i + 1..count {
                let dx = i32::from(mvs[i][0]).abs_diff(i32::from(mvs[j][0]));
                let dy = i32::from(mvs[i][1]).abs_diff(i32::from(mvs[j][1]));
                max_mv_l1_spread = max_mv_l1_spread.max(dx + dy);
            }
        }
        Some(RegionMotion {
            sum_sad,
            max_child_sad,
            min_child_sad,
            max_mv_l1_spread,
        })
    }
}

#[cfg(test)]
impl FrameMotion {
    /// A field over `sb_cols x sb_rows` superblocks whose block of side
    /// `8 << size` at `(col, row)` holds `motion(size, col, row)`.
    pub(crate) fn from_fn(
        (sb_cols, sb_rows): (usize, usize),
        motion: impl Fn(usize, usize, usize) -> Motion,
    ) -> Self {
        let blocks = core::array::from_fn(|size| {
            let (cols, rows) = (sb_cols << (3 - size), sb_rows << (3 - size));
            (0..cols * rows)
                .map(|i| motion(size, i % cols, i / cols))
                .collect()
        });
        Self { sb_cols, blocks }
    }
}

/// The motion of `current` against `reference`, `distance` frames apart, on
/// `pool` by superblock rows when there is one.
#[cfg(test)]
pub(crate) fn search(
    backend: Option<SimdBackend>,
    current: Levels<'_>,
    reference: Levels<'_>,
    distance: u64,
    ranges: Ranges,
    pool: Option<&WorkerPool>,
) -> FrameMotion {
    search_with(backend, current, reference, (distance, true), ranges, pool)
}

/// [`search`] with explicit control over coarse pyramid fallback beyond `PAD`.
pub(crate) fn search_with(
    backend: Option<SimdBackend>,
    current: Levels<'_>,
    reference: Levels<'_>,
    (distance, far_coarse): (u64, bool),
    ranges: Ranges,
    pool: Option<&WorkerPool>,
) -> FrameMotion {
    let (sb_cols, sb_rows) = (current.0.width / SB, current.0.height / SB);
    let max_scale = if current.0.width.min(current.0.height) >= 256 {
        MAX_DISTANCE_SCALE
    } else {
        2
    };
    let scale = distance.clamp(1, max_scale) as i16;
    let coarse = ranges.coarse.saturating_mul(scale);
    let ranges = Ranges { coarse, ..ranges };
    let rows: Vec<Vec<Tree>> = crate::kernels::encode_simd!(backend, simd => {
        let kernels = Grid { simd, backend };
        let starts = map_rows(pool, sb_rows, |sy| {
            let start = |sx| {
                quarter_motion(
                    kernels,
                    (current.1, reference.1),
                    (sx, sy),
                    ranges,
                    (distance, far_coarse),
                )
            };
            (0..sb_cols).map(start).collect()
        });
        map_rows(pool, sb_rows, |sy| {
            let tree = |(sx, &(near, _)): (usize, &Start)| {
                let start = (near, confirmed_far(&starts, (sx, sy)));
                search_superblock(kernels, current, reference, (sx, sy), start, ranges)
            };
            starts[sy].iter().enumerate().map(tree).collect()
        })
    });
    let blocks = core::array::from_fn(|size| {
        let (side, cols) = (8 >> size, sb_cols << (3 - size));
        let mut blocks = vec![Motion::NONE; cols * (sb_rows << (3 - size))];
        for (sy, row) in rows.iter().enumerate() {
            for (sx, tree) in row.iter().enumerate() {
                for (i, &motion) in tree[OFFSETS[size]..OFFSETS[size + 1]].iter().enumerate() {
                    blocks[(sy * side + i / side) * cols + sx * side + i % side] = motion;
                }
            }
        }
        blocks
    });
    FrameMotion { sb_cols, blocks }
}

fn map_rows<T: Send>(
    pool: Option<&WorkerPool>,
    rows: usize,
    row: impl Fn(usize) -> Vec<T> + Sync,
) -> Vec<Vec<T>> {
    match pool {
        Some(pool) => pool.map_range(rows, row),
        None => (0..rows).map(row).collect(),
    }
}

/// The quarter-level motion of a superblock around the zero vector, and the
/// one that [`far_motion`] finds.
type Start = (Motion, Option<Motion>);

fn quarter_motion<S: Simd>(
    kernels: Grid<S>,
    planes: (&Pyramid, &Pyramid),
    (sx, sy): (usize, usize),
    ranges: Ranges,
    (distance, far_coarse): (u64, bool),
) -> Start {
    let mut tree = [Motion::NONE; 85];
    let levels = (planes.0.level(2), planes.1.level(2));
    let origin = [sx, sy].map(|at| (at * SB / 4) as i32);
    let scaled = i32::from(ranges.coarse);
    let q_pad_max = (PAD as i32 / 4) - 4;
    let small_frame = planes.0.level(0).width.min(planes.0.level(0).height) < 256 / 2;
    if !far_coarse || scaled <= q_pad_max || small_frame || distance <= 2 {
        for radius in [0, scaled.min(q_pad_max)] {
            kernels.scan(
                levels,
                (origin[0], origin[1]),
                SB / 4,
                ([0, 0], radius),
                (false, false),
                &mut tree,
            );
        }
    } else {
        let e_pad_max = (PAD as i32 / 8) - 2;
        let e_radius = (scaled / 2).clamp(1, e_pad_max);
        let e_windows: [([i32; 2], i32); 2] = if scaled / 2 > e_pad_max {
            let mut stree = [Motion::NONE; 85];
            let s_levels = (planes.0.level(4), planes.1.level(4));
            let s_origin = [sx, sy].map(|at| ((at * SB) >> 4) as i32 - 2);
            let r4 = (scaled / 4).clamp(1, 32);
            kernels.scan(
                s_levels,
                (s_origin[0], s_origin[1]),
                (SB / 16).max(8),
                ([0, 0], r4),
                (false, false),
                &mut stree,
            );
            let c4 = doubled(stree[OFFSETS[0]]);
            [(c4, i32::from(REFINE)), (c4, 0)]
        } else {
            [([0, 0], 0), ([0, 0], e_radius)]
        };
        let mut etree = [Motion::NONE; 85];
        let e_levels = (planes.0.level(3), planes.1.level(3));
        let e_origin = [sx, sy].map(|at| (at * SB / 8) as i32);
        let count = usize::from(scaled / 2 <= e_pad_max) + 1;
        for &(centre, radius) in &e_windows[..count] {
            kernels.scan(
                e_levels,
                (e_origin[0], e_origin[1]),
                SB / 8,
                (centre, radius),
                (false, false),
                &mut etree,
            );
        }
        let coarse_mv = doubled(etree[OFFSETS[0]]);
        for (centre, radius) in [
            ([0, 0], 0),
            ([0, 0], q_pad_max),
            (coarse_mv, i32::from(REFINE)),
        ] {
            kernels.scan(
                levels,
                (origin[0], origin[1]),
                SB / 4,
                (centre, radius),
                (false, false),
                &mut tree,
            );
        }
    }
    let near = tree[OFFSETS[1]];
    (near, far_motion(kernels, planes, (sx, sy), near.sad))
}

/// The far motion of superblock `(sx, sy)` when a neighbour found nearly the
/// same one, or when its SAD is below 7/16 of the near one. Of the far vectors
/// in water and in crowds, 10% to 16% agree with a neighbour: the others match
/// by chance and cost more than they save. In pans and in fast objects, 42% to
/// 95% agree.
fn confirmed_far(starts: &[Vec<Start>], (sx, sy): (usize, usize)) -> Option<Motion> {
    let found = |sx: usize, sy: usize| starts.get(sy)?.get(sx).copied();
    let (near, own) = found(sx, sy)?;
    let own = own?;
    let agrees = |(sx, sy): (usize, usize)| {
        found(sx, sy)
            .and_then(|start| start.1)
            .is_some_and(|far| (0..2).all(|i| own.mv[i].abs_diff(far.mv[i]) <= FAR_AGREES))
    };
    let neighbours = [
        (sx.wrapping_sub(1), sy),
        (sx + 1, sy),
        (sx, sy.wrapping_sub(1)),
        (sx, sy + 1),
    ];
    (own.sad < near.sad / 16 * 7 || neighbours.into_iter().any(agrees)).then_some(own)
}

/// The quarter-level motion of superblock `(sx, sy)` from a search over
/// [`FAR`], when its SAD is clearly below `near`, the least SAD around the
/// zero vector. On the sixteenth level an 8x8 block covers the superblock and
/// half of each neighbour: a smaller area finds more vectors that match by
/// chance.
fn far_motion<S: Simd>(
    kernels: Grid<S>,
    (current, reference): (&Pyramid, &Pyramid),
    (sx, sy): (usize, usize),
    near: u32,
) -> Option<Motion> {
    let samples = ((SB / 4) * (SB / 4)) as u32;
    if near < LOW_SAD * samples {
        return None;
    }
    let best = |level: usize, margin: i32, centre: [i32; 2], radius: i32| {
        let origin = [sx, sy].map(|at| ((at * SB) >> level) as i32 - margin);
        let side = (SB >> level) + 2 * margin as usize;
        let mut tree = [Motion::NONE; 85];
        kernels.scan(
            (current.level(level), reference.level(level)),
            (origin[0], origin[1]),
            side,
            (centre, radius),
            (true, false),
            &mut tree,
        );
        tree[OFFSETS[(side / 8).ilog2() as usize]]
    };
    let sixteenth = best(4, 2, [-(WAYS as i32) / 2, 0], FAR);
    let eighth = best(3, 0, doubled(sixteenth), 1);
    let quarter = best(2, 0, doubled(eighth), 1);
    (quarter.sad < near / 4 * 3).then_some(quarter)
}

/// The vector of `motion` on the next larger level.
fn doubled(motion: Motion) -> [i32; 2] {
    motion.mv.map(|v| 2 * i32::from(v))
}

/// The search of superblock `(sx, sy)` on the half and the full level, from
/// its near and far motion on the quarter level.
fn search_superblock<S: Simd>(
    kernels: Grid<S>,
    current: Levels<'_>,
    reference: Levels<'_>,
    (sx, sy): (usize, usize),
    (near, far): Start,
    ranges: Ranges,
) -> Tree {
    let level = |level: usize, windows: &[([i32; 2], i32)], parts: bool| {
        let mut tree = [Motion::NONE; 85];
        let planes = if level == 0 {
            (current.0, reference.0)
        } else {
            (current.1.level(level), reference.1.level(level))
        };
        let origin = (((sx * SB) >> level) as i32, ((sy * SB) >> level) as i32);
        for &(centre, radius) in windows {
            kernels.scan(
                planes,
                origin,
                SB >> level,
                (centre, radius),
                (parts, level == 0),
                &mut tree,
            );
        }
        tree
    };
    let centre = doubled(near);
    let far = far.map(doubled);
    let refine = i32::from(REFINE);
    let windows = [
        (centre, 0),
        (centre, refine),
        (far.unwrap_or(centre), refine),
    ];
    let half = level(1, &windows[..2 + usize::from(far.is_some())], false)[OFFSETS[2]];
    let centre = doubled(half);
    let samples = ((SB / 2) * (SB / 2)) as u32;
    let still = centre.iter().all(|v| v.abs() <= i32::from(STILL_MV));
    let full = i32::from(ranges.full).max(1);
    let range = if half.sad <= STILL_SAD * samples && still {
        full / 4
    } else if half.sad <= LOW_SAD * samples {
        full / 2
    } else {
        full
    };
    let windows = [
        ([0, 0], 0),
        ([0, 0], (range / 2).max(1)),
        (centre, range.max(1)),
    ];
    level(0, &windows[..if centre == [0, 0] { 2 } else { 3 }], true)
}

impl<S: Simd> Grid<S> {
    /// Scores the `side x side` block at `origin` over `window`, using a
    /// coarse stride-2 octagon plus `[±2]` refinement at full resolution when
    /// `radius > 8` and a dense square otherwise.
    fn scan(
        self,
        (current, reference): (&Plane, &Plane),
        (x, y): (i32, i32),
        side: usize,
        (centre, radius): ([i32; 2], i32),
        (parts, allow_stride2_oct): (bool, bool),
        tree: &mut Tree,
    ) {
        let Some(source) = current.block(x, y, side, side) else {
            return;
        };
        let grid = side / 8;
        let whole_size = grid.ilog2() as usize;
        let whole = OFFSETS[whole_size];
        let mut sums = [[0u32; WAYS]; 85];
        let mut scan_window =
            |win_centre: [i32; 2], win_radius: i32, stride2_oct: bool| -> [i32; 2] {
                splot_core::in_scope!(self.simd, {
                    let mut dy = if stride2_oct {
                        -(win_radius & !1)
                    } else {
                        -win_radius
                    };
                    let step = if stride2_oct { 2 } else { 1 };
                    while dy <= win_radius {
                        if tree[whole].sad == 0 {
                            break;
                        }
                        let x_rad = if stride2_oct {
                            win_radius.min((win_radius * 3) / 2 - dy.abs()).max(0)
                        } else {
                            win_radius
                        };
                        let groups = (2 * x_rad + WAYS as i32) / WAYS as i32;
                        for group in 0..groups {
                            let mv = [
                                win_centre[0] - x_rad + group * WAYS as i32,
                                win_centre[1] + dy,
                            ];
                            let (Ok(mv_x), Ok(mv_y)) = (i16::try_from(mv[0]), i16::try_from(mv[1]))
                            else {
                                continue;
                            };
                            let Some(candidate) =
                                reference.block(x + mv[0], y + mv[1], side + WAYS - 1, side)
                            else {
                                continue;
                            };
                            let blocks = grid * grid;
                            self.sad8x8_x4(
                                (source, current.stride),
                                (candidate, reference.stride),
                                grid,
                                &mut sums[..blocks],
                            );
                            if parts || grid == 1 {
                                self.keep_best(&sums[..blocks], [mv_x, mv_y], &mut tree[..blocks]);
                            }
                            let (mut size, mut cols) = (0, grid);
                            while cols > 1 {
                                let (lower, upper) = sums.split_at_mut(OFFSETS[size + 1]);
                                let blocks = (cols / 2) * (cols / 2);
                                self.sad_quads(
                                    &lower[OFFSETS[size]..][..cols * cols],
                                    cols,
                                    &mut upper[..blocks],
                                );
                                if parts || blocks == 1 {
                                    let start = OFFSETS[size + 1];
                                    self.keep_best(
                                        &upper[..blocks],
                                        [mv_x, mv_y],
                                        &mut tree[start..][..blocks],
                                    );
                                }
                                (size, cols) = (size + 1, cols / 2);
                            }
                        }
                        dy += step;
                    }
                });
                tree[whole].mv.map(i32::from)
            };
        if allow_stride2_oct && radius > 8 {
            let winner = scan_window(centre, radius, true);
            scan_window(winner, 2, false);
        } else {
            scan_window(centre, radius, false);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use splot_parallel::ThreadCount;
    use splot_recon::BitDepth;

    use super::*;
    use crate::config::Config;
    use crate::lookahead::tests::frame;
    use crate::preset::PRESETS;

    /// A frame of smooth, non-repeating texture moved right by `shift`
    /// samples, so that the coarse levels keep its structure.
    pub(crate) fn smooth(config: &Config, shift: usize) -> SourceFrame {
        moved(config, 0, |_, _| (shift as f64, 0.0))
    }

    /// The texture of [`smooth`] at `pts`, with the luma sample at `(x, y)`
    /// moved right and down by `motion(x, y)` and chroma moved alike.
    pub(crate) fn moved(
        config: &Config,
        pts: u64,
        motion: impl Fn(usize, usize) -> (f64, f64),
    ) -> SourceFrame {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            (0..size.width() * size.height())
                .map(|i| {
                    let (x, y) = (i % size.width(), i / size.width());
                    let sub = usize::from(plane > 0);
                    let (dx, dy) = motion(x << sub, y << sub);
                    let (x, y) = (
                        x as f64 - dx / (1 << sub) as f64,
                        y as f64 - dy / (1 << sub) as f64,
                    );
                    let v = 120.0
                        + 50.0 * (0.21 * x + 0.05 * y).sin()
                        + 40.0 * (0.13 * y - 0.04 * x).cos()
                        + 25.0 * (0.0011 * x * y).sin();
                    v.round() as u16
                })
                .collect()
        });
        SourceFrame::new(config, pts, planes).unwrap()
    }

    /// The full level and the pyramid of `frame`.
    fn levels(frame: &SourceFrame) -> (Plane, Pyramid) {
        Pyramid::from_frame(crate::simd_backend(), frame)
    }

    fn pair(config: &Config, shift: usize) -> [(Plane, Pyramid); 2] {
        [levels(&smooth(config, shift)), levels(&smooth(config, 0))]
    }

    fn search_pair(
        [current, reference]: &[(Plane, Pyramid); 2],
        distance: u64,
        ranges: Ranges,
        pool: Option<&WorkerPool>,
    ) -> FrameMotion {
        let (current, reference) = ((&current.0, &current.1), (&reference.0, &reference.1));
        search(
            crate::simd_backend(),
            current,
            reference,
            distance,
            ranges,
            pool,
        )
    }

    /// A pan of 37 samples, beyond the full-resolution range, is found
    /// through the coarse levels in every block size of the superblocks
    /// whose samples all move.
    #[test]
    fn finds_a_pan_beyond_the_full_resolution_range() {
        let config = Config::new(200, 136);
        let frames = pair(&config, 37);
        let ranges = Ranges {
            coarse: 12,
            full: 8,
        };
        let motion = search_pair(&frames, 1, ranges, None);
        for size in 0..4 {
            let (cols, blocks) = motion.blocks(size);
            assert_eq!(blocks.len(), cols * (3 << (3 - size)));
            let side = 8 << size;
            let interior = |i: usize| {
                let (x, y) = (i % cols * side, i / cols * side);
                (64..192).contains(&x) && y < 128
            };
            let found = blocks
                .iter()
                .enumerate()
                .filter(|&(i, m)| interior(i) && m.mv == [-37, 0] && m.sad == 0)
                .count();
            let total = (0..blocks.len()).filter(|&i| interior(i)).count();
            assert_eq!(found, total, "size {size}");
        }
    }

    /// In a flat picture, which needs no far search, the coarse range bounds
    /// the search, and the distance of the frames scales it.
    #[test]
    fn distance_scales_the_quarter_level_range() {
        let config = Config::new(200, 136);
        let flat = |shift| {
            let planes = smooth(&config, shift).samples().map(|mut plane| {
                for sample in &mut plane {
                    *sample = 100 + *sample / 12;
                }
                plane
            });
            levels(&SourceFrame::new(&config, 0, planes).unwrap())
        };
        let frames = [flat(37), flat(0)];
        let ranges = Ranges { coarse: 5, full: 8 };
        let found = [1, 2].map(|distance| {
            let motion = search_pair(&frames, distance, ranges, None);
            let (_, blocks) = motion.blocks(1);
            blocks.iter().filter(|m| m.mv == [-37, 0]).count()
        });
        assert!(found[0] == 0 && found[1] >= 24, "{found:?}");
    }

    /// A far vector counts when a neighbour found nearly the same one, or when
    /// it matches much better than the near one.
    #[test]
    fn a_far_vector_needs_a_neighbour_or_a_strong_match() {
        let motion = |sad, mv| Motion { sad, mv };
        let start = |sad, mv| (motion(1600, [0, 0]), Some(motion(sad, mv)));
        let alone = start(1000, [30, -9]);
        let strong = start(699, [-30, 9]);
        let none = (motion(1600, [0, 0]), None);
        let kept = |starts: &[Vec<Start>]| {
            let kept = |sy| (0..3).filter(move |&sx| confirmed_far(starts, (sx, sy)).is_some());
            (0..2)
                .flat_map(|sy| kept(sy).map(move |sx| (sx, sy)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kept(&[vec![alone, none, strong], vec![none, alone, none]]),
            [(2, 0)]
        );
        let near = start(1000, [33, -12]);
        assert_eq!(
            kept(&[
                vec![alone, none, none],
                vec![near, start(1000, [37, -12]), none]
            ]),
            [(0, 0), (0, 1)]
        );
    }

    /// The sixteenth level finds pans of 144 by 40 samples, which the range
    /// of the quarter level misses, and a still picture keeps the zero vector.
    #[test]
    fn finds_a_pan_beyond_the_quarter_level_range() {
        let config = Config::new(640, 384);
        let ranges = Ranges { coarse: 1, full: 1 };
        for left in [true, false] {
            let ends = [panned(&config, (0, 0)), panned(&config, (144, 40))];
            let [now, then] = if left { [1, 0] } else { [0, 1] }.map(|i| &ends[i]);
            let found = |now: &(Plane, Pyramid), mv: [i16; 2]| {
                let motion = search(
                    crate::simd_backend(),
                    (&now.0, &now.1),
                    (&then.0, &then.1),
                    1,
                    ranges,
                    None,
                );
                let (cols, blocks) = motion.blocks(3);
                let inside =
                    |i: &usize| (3..7).contains(&(i % cols)) && (1..5).contains(&(i / cols));
                (0..blocks.len())
                    .filter(inside)
                    .filter(|&i| blocks[i].mv == mv)
                    .count()
            };
            let pan = if left { [144, 40] } else { [-144, -40] };
            assert_eq!(found(now, pan), 16);
            assert_eq!(found(then, [0, 0]), 16);
        }
    }

    /// The levels of a frame of random squares of 24 samples, moved left and
    /// up by `pan`.
    fn panned(config: &Config, (left, up): (usize, usize)) -> (Plane, Pyramid) {
        let sizes = config.plane_sizes().unwrap();
        let planes = core::array::from_fn(|plane| {
            let width = sizes[plane].width();
            let sample = |i: usize| {
                let cell = (i % width + left) / 24 + 97 * ((i / width + up) / 24);
                let mixed = (cell as u32).wrapping_mul(0x9E37_79B1);
                40 + ((mixed ^ mixed >> 15).wrapping_mul(0x85EB_CA77) >> 25) as u16
            };
            (0..width * sizes[plane].height()).map(sample).collect()
        });
        levels(&SourceFrame::new(config, 0, planes).unwrap())
    }

    #[test]
    fn worker_pools_give_the_same_motion() {
        let config = Config::new(640, 384);
        let frames = [panned(&config, (112, 40)), panned(&config, (0, 0))];
        let ranges = Ranges::new(&PRESETS[8]);
        let serial = search_pair(&frames, 2, ranges, None);
        for threads in [1usize, 2, 8] {
            let pool = WorkerPool::new(ThreadCount::from(threads)).unwrap();
            let parallel = search_pair(&frames, 2, ranges, Some(&pool));
            for size in 0..4 {
                assert_eq!(
                    serial.blocks(size),
                    parallel.blocks(size),
                    "{threads} threads"
                );
            }
        }
    }

    #[test]
    fn levels_halve_and_pad() {
        let config = Config::new(70, 10);
        let (full, pyramid) = levels(&frame(&config, 0, 0, 0));
        let half = pyramid.level(1);
        assert_eq!(
            (full.width, full.height, half.width, pyramid.level(2).height),
            (128, 64, 64, 16)
        );
        let mean = (0..4)
            .map(|i| u16::from(full.sample(2 + i % 2, 4 + i / 2)))
            .sum::<u16>();
        assert_eq!(u16::from(half.sample(1, 2)), (mean + 2) / 4);
        assert_eq!(full.sample(-200, 3), full.sample(0, 3));
        assert_eq!(full.sample(127 + 9, 70), full.sample(127, 63));
        assert!(full.block(-128, -128, 8, 8).is_some() && full.block(-129, 0, 8, 8).is_none());
    }

    /// A 10-bit frame drops its two low bits: with different low bits in
    /// every sample it gives the levels of the 8-bit frame.
    #[test]
    fn ten_bit_frames_shift_to_eight_bits() {
        let eight = Config::new(71, 39);
        let mut ten = eight.clone();
        ten.bit_depth = BitDepth::Ten;
        let source = frame(&eight, 0, 0, 0);
        let planes = core::array::from_fn(|plane| {
            let samples = &source.samples()[plane];
            samples
                .iter()
                .enumerate()
                .map(|(i, &v)| (v << 2) | (i as u16 * 7 % 4))
                .collect()
        });
        let high = SourceFrame::new(&ten, 0, planes).unwrap();
        let ten = levels(&high);
        let eight = levels(&source);
        assert_eq!(ten.0.samples, eight.0.samples);
        for level in 1..=2 {
            assert_eq!(ten.1.level(level).samples, eight.1.level(level).samples);
        }
        assert!(
            eight.0.samples.iter().any(|&s| s > 63),
            "the samples use all 8 bits"
        );
    }

    /// A frame smaller than one 8x8 block fills a whole superblock with
    /// copies of its edges and searches like any other.
    #[test]
    fn frames_smaller_than_a_block_search_one_superblock() {
        let config = Config::new(5, 3);
        let frames = [1, 0].map(|i| levels(&frame(&config, i, i as usize, 0)));
        let full = &frames[0].0;
        assert_eq!((full.width, full.height), (64, 64));
        assert_eq!(full.sample(63, 63), full.sample(4, 2));
        assert_eq!(full.sample(-1, -1), full.sample(0, 0));
        let x = (full.stride - full.pad - 10) as i32;
        let pick = |dx| crate::kernels::encode_simd!(simd => best_near(simd, (full, full), (x, 32), &[[dx, 0], [-1, 0]]));
        assert_eq!(pick(0), Some((0, [0, 0])));
        assert_eq!(pick(1), Some((0, [-1, 0])));
        let motion = search_pair(&frames, 1, Ranges::new(&PRESETS[6]), None);
        for size in 0..4 {
            let (cols, blocks) = motion.blocks(size);
            assert_eq!((cols, blocks.len()), (8 >> size, 64 >> (2 * size)));
            let valid = blocks.iter().all(|m| m.sad != Motion::NONE.sad);
            assert!(valid, "size {size}");
        }
    }

    #[test]
    fn distance_beyond_two_routes_through_coarser_levels() {
        let config = Config::new(384, 256);
        let frames = [panned(&config, (160, 0)), panned(&config, (0, 0))];
        let ranges = Ranges {
            coarse: 12,
            full: 4,
        };
        let motion = search_pair(&frames, 4, ranges, None);
        let (cols, blocks) = motion.blocks(3);
        let found: Vec<_> = (0..blocks.len())
            .filter(|&i| (0..3).contains(&(i % cols)) && (1..3).contains(&(i / cols)))
            .map(|i| ((i % cols, i / cols), blocks[i]))
            .collect();
        let hits = found.iter().filter(|(_, m)| m.mv == [160, 0]).count();
        assert_eq!(
            hits, 6,
            "expected distance=4 coarse search to recover 160px pan: {found:?}"
        );
    }

    #[test]
    fn region_seeds_aggregates_large_blocks() {
        let field = FrameMotion::from_fn((4, 4), |size, col, row| {
            if size < 3 {
                return Motion::NONE;
            }
            Motion {
                sad: 100 + ((col + row * 4) as u32) * 10,
                mv: [col as i16 * 4, row as i16 * 2],
            }
        });
        assert_eq!(field.region_seeds((0, 0, 64, 64)), [None; 3]);
        let [best, median, top_left] = field.region_seeds((0, 0, 256, 256));
        assert_eq!(top_left.unwrap().mv, [0, 0]);
        assert_eq!(best.unwrap().mv, [0, 0]);
        assert_eq!(median.unwrap().mv, [8, 4]);
    }

    #[test]
    fn region_stats_reports_spread_extremes_and_consensus() {
        let field = FrameMotion::from_fn((4, 4), |size, col, row| {
            if size < 3 {
                return Motion::NONE;
            }
            let outlier = col == 3 && row == 3;
            Motion {
                sad: if outlier {
                    900
                } else {
                    100 + (col + row) as u32
                },
                mv: if outlier { [40, -24] } else { [4, 2] },
            }
        });
        assert!(field.region_stats((256, 0, 64)).is_none());
        assert!(field.region_stats((0, 0, 32)).is_none());
        let top_left = field.region_stats((0, 0, 128)).unwrap();
        assert_eq!(top_left.max_mv_l1_spread, 0);
        assert_eq!(top_left.sum_sad, 404);
        let full = field.region_stats((0, 0, 256)).unwrap();
        assert_eq!(full.min_child_sad, 100);
        assert_eq!(full.max_child_sad, 900);
        assert_eq!(full.max_mv_l1_spread, 62);
    }
}
