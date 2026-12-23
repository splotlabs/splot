// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Open-loop hierarchical motion estimation on source frames.
//!
//! Each frame's luma, reduced to 8 bits, has a full-resolution level and two
//! rounded 2x2-mean levels (half and quarter per side), each covering
//! whole 64x64 superblocks and padded by replicated samples. The lookahead
//! keeps the two small levels and builds the full level from the source
//! frame for each search. The motion of a frame against another is searched
//! per superblock: a full search on the quarter level over the preset's
//! `hme_range`, scaled by the frames' distance; a refinement of [`REFINE`]
//! samples on the half level; then full searches at full resolution around
//! the zero vector over half the preset's `me_range` and around that centre
//! over `me_range`, shrunk when the half-level SAD and vector are small.
//! Each level first scores the zero (or inherited) vector, so ties keep it.
//! Every position scores the superblock's 8x8 blocks four horizontal
//! positions at a time; their SADs sum to 16x16, 32x32 and 64x64 blocks, and
//! each block keeps its best vector. Scores are integer SADs per superblock,
//! so the result does not depend on the thread count.

use splot_parallel::WorkerPool;

use crate::frame::{SourceFrame, SourcePlanes};
use crate::kernels::kernels;
use crate::kernels::motion::{Motion, WAYS, half_row, luma_row, sad8x8};
use crate::preset::PresetParams;
use splot_recon::{PlaneSize, PlaneSlice, ReconSample};

/// The side of a superblock, the unit of the search, in full samples.
pub(crate) const SB: usize = 64;
/// Replicated samples around the full-resolution plane; level `l` keeps
/// `PAD >> l`. A block that a vector moves further out is not searched.
const PAD: usize = 128;
/// The half-level refinement radius around the quarter-level vector.
const REFINE: i16 = 2;
/// The reference distance beyond which the coarse range stops growing.
const MAX_DISTANCE_SCALE: u64 = 2;
/// Mean half-level SADs per sample at or below which the full-resolution
/// range halves, and quarters when the vector is also within [`STILL_MV`]
/// full samples.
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
    pad: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl<T: Copy + Default> Plane<T> {
    /// The plane whose row `y` `fill` writes, padded by `pad` copies of its
    /// edge samples.
    pub(crate) fn build(
        width: usize,
        height: usize,
        pad: usize,
        mut fill: impl FnMut(usize, &mut [T]),
    ) -> Self {
        let stride = width + 2 * pad;
        let mut samples = vec![T::default(); stride * (height + 2 * pad)];
        for y in 0..height {
            let row = &mut samples[(y + pad) * stride..][..stride];
            fill(y, &mut row[pad..pad + width]);
            let (left, right) = (row[pad], row[pad + width - 1]);
            row[..pad].fill(left);
            row[pad + width..].fill(right);
        }
        for y in 0..pad {
            samples.copy_within(pad * stride..(pad + 1) * stride, y * stride);
            let last = (pad + height - 1) * stride;
            samples.copy_within(last..last + stride, (pad + height + y) * stride);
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

    /// Builds a padded plane from per-row slices without zero-initializing the
    /// backing buffer.
    pub(crate) fn build_from_rows<'a>(
        width: usize,
        height: usize,
        pad: usize,
        mut row_at: impl FnMut(usize) -> &'a [T],
    ) -> Self
    where
        T: 'a,
    {
        if width == 0 || height == 0 {
            return Self::build(width, height, pad, |y, out| {
                out.copy_from_slice(&row_at(y)[..width]);
            });
        }
        let stride = width + 2 * pad;
        let mut samples = Vec::with_capacity(stride * (height + 2 * pad));
        let first = &row_at(0)[..width];
        samples.resize(pad, first[0]);
        samples.extend_from_slice(first);
        samples.resize(stride, first[width - 1]);
        for _ in 0..pad {
            samples.extend_from_within(..stride);
        }
        for y in 1..height {
            let row = &row_at(y)[..width];
            let cur = samples.len();
            samples.resize(cur + pad, row[0]);
            samples.extend_from_slice(row);
            samples.resize(cur + stride, row[width - 1]);
        }
        let last = (pad + height - 1) * stride;
        for _ in 0..pad {
            samples.extend_from_within(last..last + stride);
        }
        Self {
            samples,
            stride,
            pad,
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

    /// The plane of the rounded 2×2 means, padded by `pad`.
    pub(crate) fn halved(&self, pad: usize) -> Self {
        let (width, height) = (self.width.div_ceil(2), self.height.div_ceil(2));
        Self::build(width, height, pad, |y, out| {
            let bottom = self.row((2 * y + 1).min(self.height - 1));
            half_row(self.row(2 * y), bottom, 0, out);
        })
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
pub(crate) fn best_near(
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
            let values = sad8x8(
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

/// The full-resolution level of `frame`'s luma, shifted down to 8 bits and
/// covering whole superblocks.
pub(crate) fn full_level(frame: &SourceFrame) -> Plane {
    let size = frame.plane_sizes()[0];
    let shift = u32::from(frame.bit_depth().bits() - 8);
    match frame.planes() {
        SourcePlanes::Eight([(luma, _), ..]) => full_plane(luma, size, shift),
        SourcePlanes::Ten([(luma, _), ..]) => full_plane(luma, size, shift),
    }
}

fn full_plane<T: ReconSample>(luma: &[T], size: PlaneSize, shift: u32) -> Plane {
    let (width, height) = (size.width(), size.height());
    Plane::build(
        width.div_ceil(SB) * SB,
        height.div_ceil(SB) * SB,
        PAD,
        |y, out| {
            let row = &luma[y.min(height - 1) * width..][..width];
            luma_row(row, shift, out);
        },
    )
}

/// The half level of [`full_plane`] without the full one.
fn half_plane<T: ReconSample>(luma: &[T], size: PlaneSize, shift: u32) -> Plane {
    let (width, height) = (size.width(), size.height());
    Plane::build(
        width.div_ceil(SB) * SB / 2,
        height.div_ceil(SB) * SB / 2,
        PAD / 2,
        |y, out| {
            let r0 = &luma[(2 * y).min(height - 1) * width..][..width];
            let r1 = &luma[(2 * y + 1).min(height - 1) * width..][..width];
            half_row(r0, r1, shift, out);
        },
    )
}

/// The half and quarter levels of one frame's luma. The full level, which
/// holds most of the samples, is built from the source frame for each search
/// instead of being kept.
pub(crate) struct Pyramid {
    levels: [Plane; 2],
}

impl Pyramid {
    /// The levels below `full`.
    pub(crate) fn new(full: &Plane) -> Self {
        Self::from_half(full.halved(PAD / 2))
    }

    /// Builds half and quarter levels directly from `frame`'s luma without
    /// constructing a padded full-resolution `Plane`.
    pub(crate) fn from_source(frame: &SourceFrame) -> Self {
        let size = frame.plane_sizes()[0];
        let shift = u32::from(frame.bit_depth().bits() - 8);
        Self::from_half(match frame.planes() {
            SourcePlanes::Eight([(luma, _), ..]) => half_plane(luma, size, shift),
            SourcePlanes::Ten([(luma, _), ..]) => half_plane(luma, size, shift),
        })
    }

    fn from_half(half: Plane) -> Self {
        let quarter = half.halved(PAD / 4);
        Self {
            levels: [half, quarter],
        }
    }

    /// Level `level`: `1` half, `2` quarter per side. The pyramid holds no
    /// full level, so `0` clamps to half and larger values to quarter.
    pub(crate) fn level(&self, level: usize) -> &Plane {
        &self.levels[level.clamp(1, 2) - 1]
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
pub(crate) fn search(
    current: Levels<'_>,
    reference: Levels<'_>,
    distance: u64,
    ranges: Ranges,
    pool: Option<&WorkerPool>,
) -> FrameMotion {
    search_impl(current, reference, distance, ranges, false, pool)
}

/// Fast-preset [`search`] that shrinks coarse/half radii and probes only the
/// inherited centre at full resolution.
pub(crate) fn search_fast(
    current: Levels<'_>,
    reference: Levels<'_>,
    distance: u64,
    ranges: Ranges,
    pool: Option<&WorkerPool>,
) -> FrameMotion {
    search_impl(current, reference, distance, ranges, true, pool)
}

fn search_impl(
    current: Levels<'_>,
    reference: Levels<'_>,
    distance: u64,
    ranges: Ranges,
    fast: bool,
    pool: Option<&WorkerPool>,
) -> FrameMotion {
    let (sb_cols, sb_rows) = if fast {
        let half = current.1.level(1);
        (half.width / (SB / 2), half.height / (SB / 2))
    } else {
        (current.0.width / SB, current.0.height / SB)
    };
    let scale = distance.clamp(1, MAX_DISTANCE_SCALE) as i16;
    let coarse = ranges.coarse.saturating_mul(scale);
    let ranges = Ranges {
        coarse: if fast { coarse.min(2) } else { coarse },
        ..ranges
    };
    let row = |sy: usize| -> Vec<Tree> {
        (0..sb_cols)
            .map(|sx| search_superblock(current, reference, (sx, sy), ranges, fast))
            .collect()
    };
    let rows: Vec<Vec<Tree>> = match pool {
        Some(pool) => pool.map_range(sb_rows, row),
        None => (0..sb_rows).map(row).collect(),
    };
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

/// The three-level search of superblock `(sx, sy)`.
fn search_superblock(
    current: Levels<'_>,
    reference: Levels<'_>,
    (sx, sy): (usize, usize),
    ranges: Ranges,
    fast: bool,
) -> Tree {
    let level = |level: usize, windows: &[([i32; 2], i32)]| {
        let mut tree = [Motion::NONE; 85];
        let planes = if level == 0 {
            (current.0, reference.0)
        } else {
            (current.1.level(level), reference.1.level(level))
        };
        let origin = (((sx * SB) >> level) as i32, ((sy * SB) >> level) as i32);
        for &(centre, radius) in windows {
            scan(planes, origin, SB >> level, centre, radius, &mut tree);
        }
        tree
    };
    let doubled = |motion: Motion| motion.mv.map(|v| 2 * i32::from(v));
    let coarse = i32::from(ranges.coarse);
    let quarter = if fast {
        level(2, &[([0, 0], coarse)])[OFFSETS[1]]
    } else {
        level(2, &[([0, 0], 0), ([0, 0], coarse)])[OFFSETS[1]]
    };
    let centre = doubled(quarter);
    let refine = i32::from(if fast { 1 } else { REFINE });
    let half_tree = if fast {
        level(1, &[(centre, refine)])
    } else {
        level(1, &[(centre, 0), (centre, refine)])
    };
    if fast {
        let scale = |m: Motion| Motion {
            mv: m.mv.map(|v| v.saturating_mul(2)),
            sad: m.sad.saturating_mul(4),
        };
        let mut tree = [Motion::NONE; 85];
        for (i, &m) in half_tree[0..16].iter().enumerate() {
            let parent = scale(m);
            let child = Motion {
                mv: parent.mv,
                sad: m.sad,
            };
            tree[OFFSETS[1] + i] = parent;
            let (hx, hy) = (i % 4, i / 4);
            for dy in 0..2 {
                for dx in 0..2 {
                    tree[(2 * hy + dy) * 8 + (2 * hx + dx)] = child;
                }
            }
        }
        for (i, &m) in half_tree[OFFSETS[1]..OFFSETS[1] + 4].iter().enumerate() {
            tree[OFFSETS[2] + i] = scale(m);
        }
        tree[OFFSETS[3]] = scale(half_tree[OFFSETS[2]]);
        return tree;
    }
    let half = half_tree[OFFSETS[2]];
    let centre = doubled(half);
    let samples = ((SB / 2) * (SB / 2)) as u32;
    let still = centre.iter().all(|v| v.abs() <= i32::from(STILL_MV));
    let full = i32::from(ranges.full).max(1);
    let shrunk = if half.sad <= STILL_SAD * samples && still {
        full / 4
    } else if half.sad <= LOW_SAD * samples {
        full / 2
    } else {
        full
    };
    let windows = [
        ([0, 0], 0),
        ([0, 0], (full / 2).max(1)),
        (centre, shrunk.max(1)),
    ];
    level(0, &windows[..if centre == [0, 0] { 2 } else { 3 }])
}

/// Scores the `side x side` block at `origin` at every vector within
/// `radius` of `centre`, in rows of [`WAYS`] positions from the window's
/// left edge, and keeps each sub-block's best in `tree`. It stops when the
/// whole block matches, because no later vector is better.
fn scan(
    (current, reference): (&Plane, &Plane),
    (x, y): (i32, i32),
    side: usize,
    centre: [i32; 2],
    radius: i32,
    tree: &mut Tree,
) {
    let Some(source) = current.block(x, y, side, side) else {
        return;
    };
    let kernels = kernels();
    let grid = side / 8;
    let mut sums = [[0; WAYS]; 85];
    let groups = (2 * radius + WAYS as i32) / WAYS as i32;
    let whole = OFFSETS[grid.ilog2() as usize];
    for dy in -radius..=radius {
        if tree[whole].sad == 0 {
            return;
        }
        for group in 0..groups {
            let mv = [centre[0] - radius + group * WAYS as i32, centre[1] + dy];
            let (Ok(mv_x), Ok(mv_y)) = (i16::try_from(mv[0]), i16::try_from(mv[1])) else {
                continue;
            };
            let Some(candidate) = reference.block(x + mv[0], y + mv[1], side + WAYS - 1, side)
            else {
                continue;
            };
            let blocks = grid * grid;
            kernels.sad8x8_x4(
                (source, current.stride),
                (candidate, reference.stride),
                grid,
                &mut sums[..blocks],
            );
            kernels.keep_best(&sums[..blocks], [mv_x, mv_y], &mut tree[..blocks]);
            let (mut size, mut cols) = (0, grid);
            while cols > 1 {
                let (lower, upper) = sums.split_at_mut(OFFSETS[size + 1]);
                let blocks = (cols / 2) * (cols / 2);
                kernels.sad_quads(
                    &lower[OFFSETS[size]..][..cols * cols],
                    cols,
                    &mut upper[..blocks],
                );
                let best = &mut tree[OFFSETS[size + 1]..][..blocks];
                kernels.keep_best(&upper[..blocks], [mv_x, mv_y], best);
                (size, cols) = (size + 1, cols / 2);
            }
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
        let full = full_level(frame);
        let pyramid = Pyramid::new(&full);
        (full, pyramid)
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
        search(current, reference, distance, ranges, pool)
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
        let narrow = Ranges {
            coarse: 5,
            ..ranges
        };
        let near = search_pair(&frames, 1, narrow, None);
        assert!(
            near.blocks(1).1.iter().all(|m| m.mv != [-37, 0]),
            "the coarse range bounds the search"
        );
        let far = search_pair(&frames, 2, narrow, None);
        let found = far.blocks(1).1.iter().filter(|m| m.mv == [-37, 0]).count();
        assert!(found >= 30, "distance scales the range: {found}");
    }

    #[test]
    fn worker_pools_give_the_same_motion() {
        let config = Config::new(320, 200);
        let frames = pair(&config, 5);
        let ranges = Ranges::new(&PRESETS[0]);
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
        let direct = [Pyramid::from_source(&source), Pyramid::from_source(&high)];
        assert_eq!(ten.0.samples, eight.0.samples);
        for level in 1..=2 {
            for pyramid in [&ten.1, &direct[0], &direct[1]] {
                assert_eq!(pyramid.level(level).samples, eight.1.level(level).samples);
            }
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
        let pick = |dx| best_near((full, full), (x, 32), &[[dx, 0], [-1, 0]]);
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
}
