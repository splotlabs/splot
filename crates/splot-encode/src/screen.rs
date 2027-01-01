// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Screen-content detection: drawn content (text, UI, graphics) has few
//! distinct values, far apart, in blocks that are not flat. Camera content has
//! many, or few that are close together after a contrast stretch.

use std::sync::Arc;

use splot_core::simd::SimdBackend;
use splot_recon::{PlaneSize, PlaneSlice, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::hme::Plane;
use crate::kernels::hash::{
    UNIFORM_8X8, hash_col_4, hash_col_8, hash_row_4, hash_row_8, uniform_factor_4x4,
};
use crate::kernels::{BlockDims, sad_with};
use crate::preset::PresetParams;

const HASH_BUCKETS: usize = 1 << 14;
const HASH_BUCKET_MASK: usize = HASH_BUCKETS - 1;
const MAX_BUCKET_ENTRIES: usize = 16;
const MAX_HASH_SUBBLOCKS: usize = 2;
const MAX_HASH_CANDIDATES: usize = 8;
const MAX_DOMINANT_MVS: usize = 4;
/// The vote of a moved block for a frame vector; that of a still one is 1.
const MOVED_VOTE: usize = 1024;
const FULL: i32 = 8;

#[derive(Clone, Copy)]
struct HashEntry {
    hash: u32,
    packed_xy: u32,
}

struct DenseHashes {
    hashes: Vec<u32>,
    /// One bit per column, rounded up to words at each row.
    nonuniform: Vec<u16>,
    cols: usize,
    rows: usize,
}

impl DenseHashes {
    fn get(&self, x: usize, y: usize) -> Option<u32> {
        (x < self.cols
            && y < self.rows
            && self.nonuniform[y * self.cols.div_ceil(16) + x / 16] & (1 << (x % 16)) != 0)
            .then(|| self.hashes[y * self.cols + x])
    }

    /// The rows of the hashes of every 16th block across and down.
    fn samples(&self) -> impl Iterator<Item = impl Iterator<Item = Option<u32>>> {
        let rows = (0..self.rows).step_by(16);
        rows.map(move |y| (0..self.cols).step_by(16).map(move |x| self.get(x, y)))
    }

    /// Keep raster order even when a bucket needs thinning.
    #[expect(
        clippy::inline_always,
        reason = "keep bucket operations inside the mask traversal"
    )]
    #[inline(always)]
    fn visit(&self, mut visit: impl FnMut(usize, usize, u32)) {
        let words = self.cols.div_ceil(16);
        for (y, (row, masks)) in self
            .hashes
            .chunks(self.cols.max(1))
            .zip(self.nonuniform.chunks(words.max(1)))
            .enumerate()
        {
            for (i, (bucket, &mask)) in row.chunks(16).zip(masks).enumerate() {
                let mut bits = mask;
                if bits == u16::MAX {
                    for (offset, &h) in bucket.iter().enumerate() {
                        visit(i * 16 + offset, y, h);
                    }
                    continue;
                }
                while bits != 0 {
                    let offset = bits.trailing_zeros() as usize;
                    visit(i * 16 + offset, y, bucket[offset]);
                    bits &= bits - 1;
                }
            }
        }
    }
}

struct BlockHashTable {
    side: usize,
    offsets: Vec<u32>,
    entries: Vec<HashEntry>,
}

/// The block hash tables of the source that a reference frame was coded from,
/// which for a key frame is the temporally filtered one: the filter keeps the
/// samples that its neighbour repeats, which are the ones a copy needs. The
/// frame that searches them hashes its own source, so a copy has an equal hash
/// at every quantizer of the reference.
pub(crate) struct SourceHashTables {
    hash8: BlockHashTable,
    /// The [`DenseHashes::samples`] of the 8x8 blocks: a full bucket of `hash8`
    /// has only some of its blocks.
    samples8: Vec<Vec<Option<u32>>>,
    hash4: Option<BlockHashTable>,
}

struct RefHashTables {
    tables: Arc<SourceHashTables>,
    dominant: Vec<(i32, i32)>,
}

/// Block hashes of a source frame and the hash tables of its unscaled
/// references, for screen-content inter motion search.
pub(crate) struct InterHashIndex {
    backend: Option<SimdBackend>,
    source8: DenseHashes,
    source4: Option<DenseHashes>,
    refs: Vec<Option<RefHashTables>>,
}

#[inline]
fn hash_bucket(hash: u32) -> usize {
    ((hash.wrapping_mul(0x9E37_79B9) >> 18) as usize) & HASH_BUCKET_MASK
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn compute_hashes<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    plane: PlaneSlice<'_, T>,
    side: usize,
    y_step: usize,
    row_fn: impl Fn(&[T], &mut [u32]),
    col_fn: impl Fn(&[&[u32]], &mut [u32]),
) -> DenseHashes {
    let (cols, rows) = (
        plane.width().saturating_sub(side - 1),
        plane.height().saturating_sub(side - 1),
    );
    if cols == 0 || rows == 0 {
        return DenseHashes {
            hashes: Vec::new(),
            nonuniform: Vec::new(),
            cols: 0,
            rows: 0,
        };
    }
    let mut hashes = vec![0u32; cols * rows];
    let words = cols.div_ceil(16);
    let mut nonuniform = vec![0u16; words * rows];
    let factor = if side == 8 {
        UNIFORM_8X8
    } else {
        uniform_factor_4x4()
    };
    let mut ring = vec![0u32; cols * side];
    for y in 0..plane.height() {
        let slot = (y % side) * cols;
        row_fn(plane.row(y), &mut ring[slot..slot + cols]);
        if y + 1 >= side {
            let top = y + 1 - side;
            let row = &mut hashes[top * cols..][..cols];
            if top.is_multiple_of(y_step) {
                let mut ptrs: [&[u32]; 8] = [&[]; 8];
                for (j, ptr) in ptrs[..side].iter_mut().enumerate() {
                    let s = ((top + j) % side) * cols;
                    *ptr = &ring[s..s + cols];
                }
                col_fn(&ptrs[..side], row);
            }
            crate::kernels::hash::mark_nonuniform(
                simd,
                plane.row(top),
                row,
                factor,
                &mut nonuniform[top * words..][..words],
            );
        }
    }
    DenseHashes {
        hashes,
        nonuniform,
        cols,
        rows,
    }
}

fn hashes_8x8<T: ReconSample>(
    backend: Option<SimdBackend>,
    plane: PlaneSlice<'_, T>,
    y_step: usize,
) -> DenseHashes {
    crate::kernels::encode_simd!(backend, simd => compute_hashes(
        simd, plane,
        8,
        y_step,
        |row, out| hash_row_8(simd, row, out),
        |rows, out| hash_col_8(simd, core::array::from_fn(|i| rows[i]), out),
    ))
}

fn hashes_4x4<T: ReconSample>(
    backend: Option<SimdBackend>,
    plane: PlaneSlice<'_, T>,
) -> DenseHashes {
    crate::kernels::encode_simd!(backend, simd => compute_hashes(
        simd, plane, 4, 1,
        |row, out| hash_row_4(simd, row, out),
        |rows, out| hash_col_4(simd, core::array::from_fn(|i| rows[i]), out),
    ))
}

/// Whether the positions of `plane` fit in a [`HashEntry`].
fn hashable<T: ReconSample>(plane: PlaneSlice<'_, T>) -> bool {
    let sides = 8..usize::from(u16::MAX);
    sides.contains(&plane.width()) && sides.contains(&plane.height())
}

impl SourceHashTables {
    /// The tables of the 8x8 luma blocks of `frame`, and of its 4x4 blocks
    /// when a frame of `preset` searches them; `None` for a frame that is not
    /// [`hashable`].
    pub(crate) fn new(
        backend: SimdBackend,
        frame: &SourceFrame,
        preset: &PresetParams,
    ) -> Option<Self> {
        let build_4x4 = preset.fast_me.values().iter().any(|&level| level <= 1)
            && preset.min_block_log2.values().iter().any(|&log2| log2 <= 2);
        match frame.planes() {
            SourcePlanes::Eight(planes) => {
                Self::of_luma(Some(backend), frame.views(planes)[0]?, build_4x4)
            }
            SourcePlanes::Ten(planes) => {
                Self::of_luma(Some(backend), frame.views(planes)[0]?, build_4x4)
            }
        }
    }

    pub(crate) fn of_luma<T: ReconSample>(
        backend: Option<SimdBackend>,
        plane: PlaneSlice<'_, T>,
        build_4x4: bool,
    ) -> Option<Self> {
        hashable(plane).then(|| {
            let mut buckets = vec![Bucket::default(); HASH_BUCKETS];
            let mut table =
                |hashes: &DenseHashes, side| BlockHashTable::build(hashes, side, &mut buckets);
            let dense8 = hashes_8x8(backend, plane, 1);
            Self {
                hash8: table(&dense8, 8),
                samples8: dense8.samples().map(Iterator::collect).collect(),
                hash4: build_4x4.then(|| table(&hashes_4x4(backend, plane), 4)),
            }
        })
    }
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    /// Population on the first pass, then its excess over the bucket limit.
    count: u32,
    /// For an oversubscribed bucket this starts each step at
    /// LIMIT − 1 + written × population − seen × LIMIT.
    /// A balance below LIMIT therefore selects exactly the next target.
    balance: u32,
    pos: u32,
}

impl BlockHashTable {
    fn build(dense: &DenseHashes, side: usize, buckets: &mut [Bucket]) -> Self {
        const LIMIT: u32 = MAX_BUCKET_ENTRIES as u32;
        buckets.fill(Bucket::default());
        dense.visit(
            #[inline(always)]
            |_, _, h| buckets[hash_bucket(h)].count += 1,
        );
        let mut offsets = vec![0u32; HASH_BUCKETS + 1];
        let mut total = 0u32;
        for (start, q) in offsets.iter_mut().zip(&mut *buckets) {
            *start = total;
            q.pos = total;
            q.balance = LIMIT - 1;
            total += q.count.min(LIMIT);
            q.count = q.count.saturating_sub(LIMIT);
        }
        offsets[HASH_BUCKETS] = total;
        let mut entries = vec![
            HashEntry {
                hash: 0,
                packed_xy: 0
            };
            total as usize
        ];
        dense.visit(
            #[inline(always)]
            |x, y, h| {
                let q = &mut buckets[hash_bucket(h)];
                if q.balance < LIMIT {
                    entries[q.pos as usize] = HashEntry {
                        hash: h,
                        packed_xy: (x as u32) | ((y as u32) << 16),
                    };
                    q.pos += 1;
                    q.balance += q.count;
                } else {
                    q.balance -= LIMIT;
                }
            },
        );
        Self {
            side,
            offsets,
            entries,
        }
    }

    #[inline]
    fn bucket(&self, hash: u32) -> &[HashEntry] {
        let b = hash_bucket(hash);
        &self.entries[self.offsets[b] as usize..self.offsets[b + 1] as usize]
    }
}

/// The main vectors of the blocks of `src8` in `reference`, the best first:
/// each has the most votes of the blocks that no vector before it explains,
/// then the most votes of all. A block that is not the same in its own place
/// has moved: its vote, which its equal blocks share, outweighs those of still
/// blocks. The extension of the source past the edges of the reference has no
/// vote.
fn dominant_frame_mvs(src8: &DenseHashes, reference: &SourceHashTables) -> Vec<(i32, i32)> {
    let mut votes = Vec::new();
    let mut explained = Vec::new();
    for (row, (hashes, before)) in src8.samples().zip(&reference.samples8).enumerate() {
        for (col, (hash, &before)) in hashes.zip(before).enumerate() {
            let Some(hash) = hash else {
                continue;
            };
            let equal = || {
                let bucket = reference.hash8.bucket(hash).iter();
                bucket.filter(|entry| entry.hash == hash)
            };
            let count = equal().count();
            if (1..=4).contains(&count) {
                let still = before == Some(hash);
                let weight = if still { 1 } else { MOVED_VOTE / count };
                let block = explained.len();
                explained.push(false);
                votes.extend(equal().map(|entry| {
                    let (x, y) = (entry.packed_xy & 0xFFFF, entry.packed_xy >> 16);
                    let mv = (x as i32 - 16 * col as i32, y as i32 - 16 * row as i32);
                    (mv, block, weight)
                }));
            }
        }
    }
    votes.sort_unstable_by_key(|&(mv, ..)| mv);
    let mut runs: Vec<_> = votes
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|run| run.len() >= 2 && run[0].0 != (0, 0))
        .collect();
    let mut mvs = Vec::with_capacity(MAX_DOMINANT_MVS);
    while mvs.len() < MAX_DOMINANT_MVS {
        let main = (0..runs.len()).min_by_key(|&i| {
            let (mut new, mut all) = (0, 0);
            for &(_, block, weight) in runs[i] {
                new += if explained[block] { 0 } else { weight };
                all += weight;
            }
            let (dx, dy) = runs[i][0].0;
            let order = (dx.abs() + dy.abs(), dx, dy);
            (core::cmp::Reverse((new, all)), order)
        });
        let Some(main) = main else {
            break;
        };
        let main = runs.swap_remove(main);
        mvs.push(main[0].0);
        for &(_, block, _) in main {
            explained[block] = true;
        }
    }
    mvs
}

impl InterHashIndex {
    /// The index of `source` over the `tables` of its list references, `None`
    /// for a reference without them. With `fast`, only the first reference and
    /// the even rows of the source are hashed.
    pub(crate) fn build<T: ReconSample>(
        backend: Option<SimdBackend>,
        source: &Plane<T>,
        tables: impl IntoIterator<Item = Option<Arc<SourceHashTables>>>,
        search_4x4: bool,
        fast: bool,
    ) -> Option<Self> {
        let source = source.visible()?;
        if !hashable(source) {
            return None;
        }
        let source8 = hashes_8x8(backend, source, if fast { 2 } else { 1 });
        let refs = tables
            .into_iter()
            .enumerate()
            .map(|(idx, tables)| {
                let tables = tables.filter(|_| !(fast && idx > 0))?;
                let dominant = dominant_frame_mvs(&source8, &tables);
                Some(RefHashTables { tables, dominant })
            })
            .collect();
        Some(Self {
            backend,
            source8,
            source4: search_4x4.then(|| hashes_4x4(backend, source)),
            refs,
        })
    }

    pub(crate) fn dominant(&self, ref_frame: usize) -> &[(i32, i32)] {
        match self.refs.get(ref_frame).and_then(Option::as_ref) {
            Some(rt) => &rt.dominant,
            None => &[],
        }
    }

    pub(crate) fn search<T: ReconSample>(
        &self,
        source: &Plane<T>,
        ref_plane: &Plane<T>,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        rate: &impl Fn(i32, i32) -> u64,
    ) -> Option<((i32, i32), u64, u32)> {
        let rt = self.refs.get(ref_frame)?.as_ref()?;
        let (left, top, width, height) = block;
        let dims = BlockDims::new(width, height).ok()?;
        let src_ptr = source.block(left as i32, top as i32, width, height)?;
        let score = |dx, dy| {
            let pred = ref_plane.block(left as i32 + dx, top as i32 + dy, width, height)?;
            let sad = sad_with(
                self.backend,
                (src_ptr, source.stride),
                (pred, ref_plane.stride),
                dims,
            );
            Some((u64::from(sad) + rate(dx * FULL, dy * FULL), sad))
        };
        let mut best: Option<((i32, i32), u64, u32)> = None;
        for &(dx, dy) in &rt.dominant {
            if let Some((cost, sad)) = score(dx, dy)
                && best.is_none_or(|(_, bc, _)| cost < bc)
            {
                best = Some(((dx, dy), cost, sad));
                if sad == 0 {
                    return best;
                }
            }
        }
        let area = (width * height) as u32;
        if best.is_some_and(|(_, _, sad)| sad <= area) {
            return best;
        }
        if width >= 8 && height >= 8 {
            lookup_table(&rt.tables.hash8, &self.source8, block, &score, &mut best);
        } else if let (Some(h4), Some(s4)) = (&rt.tables.hash4, &self.source4) {
            lookup_table(h4, s4, block, &score, &mut best);
        }
        best
    }
}

fn lookup_table(
    table: &BlockHashTable,
    src_hashes: &DenseHashes,
    (left, top, width, height): (usize, usize, usize, usize),
    score: &impl Fn(i32, i32) -> Option<(u64, u32)>,
    best: &mut Option<((i32, i32), u64, u32)>,
) {
    let side = table.side;
    if width < side || height < side {
        return;
    }
    let probes = [
        (0usize, 0usize),
        (width - side, height - side),
        ((width - side) / 2, (height - side) / 2),
        (width - side, 0),
        (0, height - side),
        ((width - side) / 4, (height - side) / 4),
    ];
    let mut chosen = [(usize::MAX, 0usize, 0usize, 0u32); MAX_HASH_SUBBLOCKS];
    let mut seen_probes = [(usize::MAX, usize::MAX); 6];
    let mut nseen = 0usize;
    for &(ox, oy) in &probes {
        if seen_probes[..nseen].contains(&(ox, oy)) {
            continue;
        }
        seen_probes[nseen] = (ox, oy);
        nseen += 1;
        let (sx, sy) = (left + ox, top + oy);
        let Some(h) = src_hashes.get(sx, sy) else {
            continue;
        };
        let matches = table.bucket(h).iter().filter(|e| e.hash == h).count();
        if matches == 0 {
            continue;
        }
        if let Some(pos) = chosen.iter().position(|&(c, ..)| matches < c) {
            chosen.copy_within(pos..MAX_HASH_SUBBLOCKS - 1, pos + 1);
            chosen[pos] = (matches, ox, oy, h);
        }
    }
    let mut cands = [(0i32, 0i32); MAX_HASH_CANDIDATES];
    let mut ncands = 0usize;
    for &(matches, ox, oy, h) in &chosen {
        if matches == usize::MAX {
            break;
        }
        let (bx, by) = ((left + ox) as i32, (top + oy) as i32);
        for entry in table.bucket(h) {
            if entry.hash != h {
                continue;
            }
            let delta = (
                (entry.packed_xy & 0xFFFF) as i32 - bx,
                (entry.packed_xy >> 16) as i32 - by,
            );
            if !cands[..ncands].contains(&delta) {
                cands[ncands] = delta;
                ncands += 1;
                if ncands >= MAX_HASH_CANDIDATES {
                    break;
                }
            }
        }
        if ncands >= MAX_HASH_CANDIDATES {
            break;
        }
    }
    for &(dx, dy) in &cands[..ncands] {
        let Some((cost, sad)) = score(dx, dy) else {
            continue;
        };
        if best.is_none_or(|(_, bc, _)| cost < bc) {
            *best = Some(((dx, dy), cost, sad));
            if sad == 0 {
                break;
            }
        }
    }
}

/// The side of the luma blocks the detector counts.
const BLOCK: usize = 8;
/// A block with at most this many luma values looks drawn when its range is
/// also at least [`DRAWN_RANGE_8BIT`].
const DRAWN_COLOURS: usize = 8;
/// The least luma range (in 8-bit steps) of a drawn block.
const DRAWN_RANGE_8BIT: u16 = 48;
/// A luma range at most this (in 8-bit steps) is flat.
const FLAT_RANGE_8BIT: u16 = 8;
/// The share of drawn blocks among the blocks that are not flat, in 1/64, from
/// which a frame is screen content and below which it is natural: measured at
/// least 5.4/64 on 34 screen clips and screenshots, at most 2.4/64 on 86
/// camera, animation and game clips.
const SCREEN_SHARES_64: (usize, usize) = (4, 3);
/// Screen content draws at least one block of this many: a title on black
/// draws fewer.
const DRAWN_AREA: usize = 32;
/// Natural content has at least one block of this many that is not flat.
const TEXTURED_AREA: usize = 8;

/// Whether `frame` looks like screen content by the luma of its whole 8x8
/// blocks; `None` when it shows too little of either kind.
pub(crate) fn is_screen_content(backend: Option<SimdBackend>, frame: &SourceFrame) -> Option<bool> {
    let luma = frame.plane_sizes().first()?;
    let scale = frame.bit_depth().max_sample().count_ones() - 8;
    match frame.planes() {
        SourcePlanes::Eight([(samples, _), ..]) => looks_drawn(backend, samples, *luma, scale),
        SourcePlanes::Ten([(samples, _), ..]) => looks_drawn(backend, samples, *luma, scale),
    }
}

/// [`is_screen_content`] of luma `samples` of `8 + scale` bits.
fn looks_drawn<T: ReconSample>(
    backend: Option<SimdBackend>,
    samples: &[T],
    size: PlaneSize,
    scale: u32,
) -> Option<bool> {
    let (width, height) = (size.width(), size.height());
    let (textured, drawn) = crate::kernels::encode_simd!(backend, simd => {
        let (mut textured, mut drawn) = (0usize, 0usize);
        for y in (0..height / BLOCK * BLOCK).step_by(BLOCK) {
            for x in (0..width / BLOCK * BLOCK).step_by(BLOCK) {
                let (colours, range) = crate::kernels::screen_block(
                    simd, &samples[y * width + x..], width, DRAWN_COLOURS, DRAWN_RANGE_8BIT << scale,
                );
                textured += usize::from(range > FLAT_RANGE_8BIT << scale);
                drawn += usize::from(colours <= DRAWN_COLOURS);
            }
        }
        (textured, drawn)
    });
    let blocks = (width / BLOCK) * (height / BLOCK);
    let (screen, natural) = SCREEN_SHARES_64;
    if drawn > 0 && drawn * DRAWN_AREA >= blocks && drawn * 64 >= textured * screen {
        Some(true)
    } else {
        (textured * TEXTURED_AREA >= blocks && drawn * 64 < textured * natural).then_some(false)
    }
}

/// The complexity and the least complexity
/// ([`crate::FramePlanInfo::complexity`]) of `frame` as a key frame of screen
/// content: one for each 16x16 samples, plus the luma differences between
/// neighbours, across and down, in 8-bit steps and each at most 16.
pub(crate) fn key_complexity(backend: Option<SimdBackend>, frame: &SourceFrame) -> (u64, u64) {
    match frame.planes() {
        SourcePlanes::Eight([(luma, width), ..]) => {
            crate::kernels::luma_contrast(backend, luma, width)
        }
        SourcePlanes::Ten([(luma, width), ..]) => {
            crate::kernels::luma_contrast(backend, luma, width)
        }
    }
}

#[cfg(test)]
mod tests {
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::sequence::parse_sequence_header;
    use splot_core::span::ByteOffset;
    use splot_core::types::ObuType;

    use super::*;
    use crate::config::{Config, RateControlMode};
    use crate::preset::Preset;
    use crate::{BitDepth, Encoder, PixelFormat};

    #[test]
    fn hashes_keep_raster_order_across_masks_and_bucket_limits() {
        fn check<T: ReconSample>() {
            let backend = crate::simd_backend();
            let mut buckets = vec![Bucket::default(); HASH_BUCKETS];
            for w in 8..=40 {
                let (stride, h) = (w + 5, 37);
                let samples = (0..stride * h)
                    .map(|i| {
                        let (x, y) = (i % stride, i / stride);
                        let value = match y {
                            0..=9 => 1,
                            10..=25 => ((x + y) & 1) as u16,
                            _ => noise(x, y),
                        };
                        T::try_from_u16(value * if T::MAX_VALUE == 255 { 1 } else { 4 }).unwrap()
                    })
                    .collect::<Vec<_>>();
                let plane = PlaneSlice::from_strided(&samples, stride, w, h).unwrap();
                for (dense, side, factor) in [
                    (hashes_4x4(backend, plane), 4, uniform_factor_4x4()),
                    (hashes_8x8(backend, plane, 1), 8, UNIFORM_8X8),
                    (hashes_8x8(backend, plane, 2), 8, UNIFORM_8X8),
                ] {
                    let mut raw = Vec::new();
                    for y in 0..dense.rows {
                        for x in 0..dense.cols {
                            let hash = dense.hashes[y * dense.cols + x];
                            let first = u32::from(samples[y * stride + x].to_u16());
                            let keep = hash != first.wrapping_mul(factor);
                            assert_eq!(dense.get(x, y), keep.then_some(hash));
                            if keep {
                                raw.push((hash, (x | (y << 16)) as u32));
                            }
                        }
                    }
                    raw.sort_by_key(|&(hash, _)| hash_bucket(hash));
                    let table = BlockHashTable::build(&dense, side, &mut buckets);
                    let mut total = 0;
                    for group in raw.chunk_by(|a, b| hash_bucket(a.0) == hash_bucket(b.0)) {
                        let found = table.bucket(group[0].0);
                        let kept = group.len().min(MAX_BUCKET_ENTRIES);
                        assert_eq!(found.len(), kept);
                        for (i, e) in found.iter().enumerate() {
                            assert_eq!(
                                (e.hash, e.packed_xy),
                                group[(i * group.len()).div_ceil(kept)]
                            );
                        }
                        total += kept;
                    }
                    assert_eq!(table.entries.len(), total);
                }
            }
        }
        check::<u8>();
        check::<u16>();
    }

    /// A drawn sample that depends on all bits of its place.
    fn ink(x: usize, y: usize) -> u8 {
        let mut ink = (((y << 16) | x) as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        ink = (ink ^ (ink >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        if ink >> 63 == 0 { 20 } else { 230 }
    }

    /// The main vectors from one frame to the next. Past its edges, the source
    /// of a search has copies of them.
    fn mains(
        before: impl Fn(usize, usize) -> u8,
        now: impl Fn(usize, usize) -> u8,
    ) -> Vec<(i32, i32)> {
        let plane = |sample: &dyn Fn(usize, usize) -> u8, (width, height)| {
            Plane::build(width, height, 0, |y, row| {
                for (x, out) in row.iter_mut().enumerate() {
                    *out = sample(x.min(639), y.min(359));
                }
            })
        };
        let backend = crate::simd_backend();
        let reference = plane(&before, (640, 360));
        let tables = SourceHashTables::of_luma(backend, reference.visible().unwrap(), false);
        let source = plane(&now, (704, 424));
        let index = InterHashIndex::build(backend, &source, [tables.map(Arc::new)], false, false);
        index.unwrap().dominant(0).to_vec()
    }

    /// Each glyph of the header is there twice, at its own distance.
    #[test]
    fn a_page_moves_by_its_scroll_under_a_still_header() {
        let page = |scroll| {
            move |x: usize, y: usize| match y {
                0..48 => ink(x / 16 * (x / 16) % 41 * 16 + x % 16, 1000 + y),
                _ => ink(x, y + scroll),
            }
        };
        for (before, now) in [(40, 3), (40, 41), (40, 77), (40, 340), (340, 40)] {
            let first = mains(page(before), page(now)).first().copied();
            assert_eq!(first, Some((0, now as i32 - before as i32)));
        }
    }

    /// The page repeats every 100 rows, so many blocks agree on the distances to
    /// the copies, which show nothing that the scroll does not.
    #[test]
    fn a_picture_has_a_main_vector_beside_a_page_that_repeats() {
        let page = |scroll: usize, left: usize| {
            move |x: usize, y: usize| match (x.wrapping_sub(left), y) {
                (0..160, 200..264) => ink(x - left, 2000 + y),
                _ => ink(x, (y + scroll) % 100),
            }
        };
        let mvs = mains(page(0, 400), page(7, 410));
        assert_eq!(mvs[0], (0, 7));
        assert!(mvs.contains(&(-10, 0)), "{mvs:?}");
    }

    fn frame(bit_depth: BitDepth, luma: impl Fn(usize, usize) -> u16) -> SourceFrame {
        let mut config = Config::new(64, 32);
        config.bit_depth = bit_depth;
        config.chroma = PixelFormat::Yuv420;
        let y = (0..64 * 32).map(|i| luma(i % 64, i / 64)).collect();
        let chroma = || vec![128 << (bit_depth.max_sample().count_ones() - 8); 32 * 16];
        SourceFrame::new(&config, 0, [y, chroma(), chroma()]).unwrap()
    }

    #[test]
    fn contrast_counts_each_edge_once_in_eight_bit_steps() {
        for (depth, jump, cost) in [
            (BitDepth::Eight, 255, 16),
            (BitDepth::Ten, 63, 15),
            (BitDepth::Ten, 1023, 16),
        ] {
            let frame = frame(depth, |x, y| if (x + y) % 2 == 0 { 0 } else { jump });
            assert_eq!(
                key_complexity(crate::simd_backend(), &frame),
                (8 + cost * (63 * 32 + 64 * 31), 8)
            );
        }
    }

    fn text(x: usize, y: usize) -> u16 {
        if (x * 7 + y * 3) % 11 < 3 { 20 } else { 230 }
    }

    fn noise(x: usize, y: usize) -> u16 {
        ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
    }

    /// The frames have 32 blocks: the area of each content is a number of them.
    #[test]
    fn a_frame_shows_its_content_from_the_least_area_on() {
        let split =
            |blocks: usize, first: fn(usize, usize) -> u16, rest: fn(usize, usize) -> u16| {
                move |x: usize, y: usize| {
                    if y / 8 * 8 + x / 8 < blocks {
                        first(x, y)
                    } else {
                        rest(x, y)
                    }
                }
            };
        let blank = |_, _| 16;
        let stretched = |x, y| ((x + 3 * y) % 7) as u16 * 2 + 100;
        for (name, luma, expected) in [
            ("a page", split(32, text, blank), Some(true)),
            ("text on black", split(1, text, blank), Some(true)),
            ("text in a picture", split(2, text, noise), Some(true)),
            ("less text in a picture", split(1, text, noise), Some(false)),
            ("camera", split(32, noise, blank), Some(false)),
            ("camera on black", split(4, noise, blank), Some(false)),
            ("less camera on black", split(3, noise, blank), None),
            (
                "steps of few colours",
                split(32, stretched, blank),
                Some(false),
            ),
            ("blank", split(0, text, blank), None),
        ] {
            for (bit_depth, scale) in [(BitDepth::Eight, 1), (BitDepth::Ten, 4)] {
                let frame = frame(bit_depth, |x, y| luma(x, y) * scale);
                assert_eq!(
                    is_screen_content(crate::simd_backend(), &frame),
                    expected,
                    "{name} {bit_depth:?}"
                );
            }
        }
    }

    /// The letters of a title cover less than the least area.
    #[test]
    fn a_title_on_black_shows_no_content() {
        let config = Config::new(128, 128);
        let letters = |x: usize, y: usize| (56..64).contains(&y) && (32..80).contains(&x);
        for (rows, expected) in [(1, None), (2, Some(true))] {
            let luma = (0..128 * 128).map(|i| match (i % 128, i / 128) {
                (x, y) if letters(x, y) || rows == 2 && letters(x, y.wrapping_sub(8)) => text(x, y),
                _ => 16,
            });
            let planes = [luma.collect(), vec![128; 64 * 64], vec![128; 64 * 64]];
            let frame = SourceFrame::new(&config, 0, planes).unwrap();
            assert_eq!(
                is_screen_content(crate::simd_backend(), &frame),
                expected,
                "{rows} rows"
            );
        }
    }

    /// Sequence header of the stream the encoder writes for `frame` at `preset`.
    fn encoded_sequence_at(
        frame: SourceFrame,
        preset: u8,
        rate_control: RateControlMode,
        overrides: &[(&str, &str)],
    ) -> splot_core::headers::sequence::SequenceHeader {
        let mut config = Config::new(64, 32);
        config.preset_overrides = overrides
            .iter()
            .map(|&(field, value)| (field.into(), value.into()))
            .collect();
        config.bit_depth = frame.bit_depth();
        config.preset = Preset::new(preset).unwrap();
        config.rate_control = rate_control;
        let mut encoder = Encoder::new(config).unwrap();
        encoder.send_frame(frame).unwrap();
        encoder.flush().unwrap();
        let packet = encoder.receive_packet().unwrap().unwrap();
        let parsed = parse_annex_b_obus_partial(&packet.data);
        let obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        parse_sequence_header(&mut BitReader::new(obu.payload, ByteOffset::new(0))).unwrap()
    }

    /// Sequence header of the stream the encoder writes for `frame` at p10.
    fn encoded_sequence(
        frame: SourceFrame,
        rate_control: RateControlMode,
        overrides: &[(&str, &str)],
    ) -> splot_core::headers::sequence::SequenceHeader {
        encoded_sequence_at(frame, 10, rate_control, overrides)
    }

    /// The encoder turns screen tools and IntraBC DRL on for screen content
    /// only; preset overrides win over the switch in both lossy and lossless
    /// modes.
    #[test]
    fn the_encoder_enables_fsc_for_screen_content() {
        let lossy = RateControlMode::ConstantQp { qp: 120 };
        let lossless = RateControlMode::ConstantQp { qp: 0 };
        let text = frame(BitDepth::Ten, |x, y| 4 * text(x, y));
        let seq = encoded_sequence(text.clone(), lossy, &[]);
        assert!(seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 2);
        let seq = encoded_sequence(text.clone(), lossy, &[("fsc", "0"), ("intrabc_drl", "0")]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(text, lossless, &[]);
        assert!(seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 2);
        let noise = frame(BitDepth::Eight, noise);
        let seq = encoded_sequence(noise.clone(), lossy, &[]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise.clone(), lossless, &[]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise, lossy, &[("fsc", "1")]);
        assert!(seq.transform_quant_entropy.enable_fsc);
    }

    /// At p0, auto-detected screen content selects `SCREEN_PRESETS[0]`'s
    /// partition policy (`enable_ext_partitions = true`, `64x64`
    /// superblocks) while natural content leaves extended partitions off.
    #[test]
    fn p0_screen_detection_sets_screen_partition_limits() {
        let lossy = RateControlMode::ConstantQp { qp: 120 };
        let text = frame(BitDepth::Eight, text);
        let seq = encoded_sequence_at(text, 0, lossy, &[]);
        assert!(seq.partition.enable_ext_partitions);
        assert_eq!(
            seq.partition.seq_sb_size(),
            splot_core::headers::sequence::SuperblockSize::Block64x64
        );
        let noise = frame(BitDepth::Eight, noise);
        let seq = encoded_sequence_at(noise, 0, lossy, &[]);
        assert!(!seq.partition.enable_ext_partitions);
    }
}
