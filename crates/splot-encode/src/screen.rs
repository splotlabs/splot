// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Screen-content detection: drawn content (text, UI, graphics) has few
//! distinct values, far apart, in blocks that are not flat. Camera content has
//! many, or few that are close together after a contrast stretch.

use std::sync::Arc;

use splot_core::simd::SimdBackend;
use splot_recon::{BitDepth, PlaneSize, PlaneSlice, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::hme::Plane;
use crate::kernels::hash::{
    UNIFORM_8X8, copy_hashes, hash_col_4, hash_col_8, hash_row_4, hash_row_8, uniform_factor_4x4,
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

/// Frame-level screen classification from the single-pass `8x8` analyzer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FrameScreenClass {
    #[default]
    Natural,
    ScreenPure,
    MixedOverlay,
}

/// Per-frame screen classification, `64x64` superblock screen mask, and
/// dominant fractional-motion hint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScreenMap {
    pub(crate) class: FrameScreenClass,
    pub(crate) sb_mask: Vec<u64>,
    sb_cols: usize,
    pub(crate) frac_motion_dominant: bool,
}

impl ScreenMap {
    pub(crate) fn block_is_screen(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        match self.class {
            FrameScreenClass::Natural => false,
            FrameScreenClass::ScreenPure => true,
            FrameScreenClass::MixedOverlay => {
                if self.sb_cols == 0 {
                    return false;
                }
                let c0 = x >> 6;
                let c1 = (x + w.saturating_sub(1)) >> 6;
                let r0 = y >> 6;
                let r1 = (y + h.saturating_sub(1)) >> 6;
                for r in r0..=r1 {
                    for c in c0..=c1 {
                        let idx = r * self.sb_cols + c;
                        if (self.sb_mask.get(idx >> 6).copied().unwrap_or(0) >> (idx & 63)) & 1 != 0
                        {
                            return true;
                        }
                    }
                }
                false
            }
        }
    }
}

/// The block hash tables of the source that a reference frame was coded from,
/// which for a key frame is the temporally filtered one: the filter keeps the
/// samples that its neighbour repeats, which are the ones a copy needs. The
/// frame that searches them hashes its own source, so a copy has an equal hash
/// at every quantizer of the reference.
pub(crate) struct SourceHashTables {
    hash8: BlockHashTable,
    hash8_grad: BlockHashTable,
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
    source8_grad: Option<DenseHashes>,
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

fn nonuniform_from_hashes(
    hashes: Vec<u32>,
    cols: usize,
    rows: usize,
    nonuniform_src: Option<&[u16]>,
) -> DenseHashes {
    let words = cols.div_ceil(16);
    let nonuniform = match nonuniform_src {
        Some(src) if src.len() == words * rows => src.to_vec(),
        _ => {
            let mut mask = vec![0u16; words * rows];
            for (row, dst) in hashes.chunks(cols).zip(mask.chunks_mut(words)) {
                for (w_idx, chunk) in row.chunks(16).enumerate() {
                    let mut bits = 0u16;
                    for (bit, &h) in chunk.iter().enumerate() {
                        bits |= u16::from(h != 0) << bit;
                    }
                    dst[w_idx] = bits;
                }
            }
            mask
        }
    };
    DenseHashes {
        hashes,
        nonuniform,
        cols,
        rows,
    }
}

fn hashes_8x8_grad<T: ReconSample>(
    backend: Option<SimdBackend>,
    plane: PlaneSlice<'_, T>,
    bit_depth: BitDepth,
    nonuniform_src: Option<&[u16]>,
) -> DenseHashes {
    let (cols, rows) = (
        plane.width().saturating_sub(7),
        plane.height().saturating_sub(7),
    );
    if cols == 0 || rows == 0 {
        return DenseHashes {
            hashes: Vec::new(),
            nonuniform: Vec::new(),
            cols: 0,
            rows: 0,
        };
    }
    let scale = (bit_depth.bits() as u32).saturating_sub(8);
    let hashes = copy_hashes::<T, 8, true>(
        backend,
        plane.samples(),
        plane.stride_samples(),
        (plane.width(), plane.height()),
        scale + 2,
    );
    nonuniform_from_hashes(hashes, cols, rows, nonuniform_src)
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
            SourcePlanes::Eight(planes) => Self::of_luma(
                Some(backend),
                frame.views(planes)[0]?,
                BitDepth::Eight,
                build_4x4,
            ),
            SourcePlanes::Ten(planes) => Self::of_luma(
                Some(backend),
                frame.views(planes)[0]?,
                BitDepth::Ten,
                build_4x4,
            ),
        }
    }

    pub(crate) fn of_luma<T: ReconSample>(
        backend: Option<SimdBackend>,
        plane: PlaneSlice<'_, T>,
        bit_depth: BitDepth,
        build_4x4: bool,
    ) -> Option<Self> {
        hashable(plane).then(|| {
            let mut buckets = vec![Bucket::default(); HASH_BUCKETS];
            let mut table =
                |hashes: &DenseHashes, side| BlockHashTable::build(hashes, side, &mut buckets);
            let dense8 = hashes_8x8(backend, plane, 1);
            let dense8_grad = hashes_8x8_grad(backend, plane, bit_depth, Some(&dense8.nonuniform));
            Self {
                hash8: table(&dense8, 8),
                hash8_grad: table(&dense8_grad, 8),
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
    #[cfg(test)]
    pub(crate) fn build<T: ReconSample>(
        backend: Option<SimdBackend>,
        source: &Plane<T>,
        tables: impl IntoIterator<Item = Option<Arc<SourceHashTables>>>,
        search_4x4: bool,
        fast: bool,
    ) -> Option<Self> {
        Self::build_with(backend, source, tables, search_4x4, fast, None)
    }

    /// Builds [`Self`] with optional gradient-hash fallback for lossy quantizers.
    pub(crate) fn build_with<T: ReconSample>(
        backend: Option<SimdBackend>,
        source: &Plane<T>,
        tables: impl IntoIterator<Item = Option<Arc<SourceHashTables>>>,
        search_4x4: bool,
        fast: bool,
        grad_bit_depth: Option<BitDepth>,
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
            source8_grad: grad_bit_depth.map(|bd| hashes_8x8_grad(backend, source, bd, None)),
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
            if best.is_none_or(|(_, _, sad)| sad > area)
                && let Some(s8_grad) = &self.source8_grad
            {
                lookup_table(&rt.tables.hash8_grad, s8_grad, block, &score, &mut best);
            }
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
/// Lower luma range (in 8-bit steps) of low-contrast screen UI/text blocks.
const SCREEN_RANGE_8BIT: u16 = 32;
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

/// Returns `(flat_pairs, sharp_edges, low_contrast_step)` across the `56`
/// horizontal adjacent pairs in an `8x8` block.
#[inline(never)]
fn block_texture_stats<T: ReconSample>(
    samples: &[T],
    stride: usize,
    scale: u32,
) -> (usize, usize, bool) {
    let flat_thresh = 1u16 << scale;
    let sharp_thresh = 16u16 << scale;
    let step_thresh = 12u16 << scale;
    let mut flat_pairs = 0usize;
    let mut sharp_edges = 0usize;
    let mut has_step = false;
    for r in 0..BLOCK {
        let row = &samples[r * stride..r * stride + BLOCK];
        for pair in row.windows(2) {
            let diff = pair[0].to_u16().abs_diff(pair[1].to_u16());
            flat_pairs += usize::from(diff <= flat_thresh);
            sharp_edges += usize::from(diff >= sharp_thresh);
            has_step |= diff >= step_thresh;
        }
    }
    (flat_pairs, sharp_edges, has_step)
}

/// Whether `frame` looks like screen content by the luma of its whole 8x8
/// blocks; `None` when it shows too little of either kind.
#[cfg(test)]
pub(crate) fn is_screen_content(backend: Option<SimdBackend>, frame: &SourceFrame) -> Option<bool> {
    classify_frame(backend, frame).0
}

/// Single-pass `8x8` screen analyzer returning `(is_screen_decision, ScreenMap)`.
pub(crate) fn classify_frame(
    backend: Option<SimdBackend>,
    frame: &SourceFrame,
) -> (Option<bool>, ScreenMap) {
    let Some(luma) = frame.plane_sizes().first() else {
        return (None, ScreenMap::default());
    };
    let scale = frame.bit_depth().max_sample().count_ones() - 8;
    match frame.planes() {
        SourcePlanes::Eight([(samples, _), ..]) => analyze_luma(backend, samples, *luma, scale),
        SourcePlanes::Ten([(samples, _), ..]) => analyze_luma(backend, samples, *luma, scale),
    }
}

/// Single-pass luma block classifier in `8 + scale` bits.
fn analyze_luma<T: ReconSample>(
    backend: Option<SimdBackend>,
    samples: &[T],
    size: PlaneSize,
    scale: u32,
) -> (Option<bool>, ScreenMap) {
    let (width, height) = (size.width(), size.height());
    let sb_cols = width.div_ceil(64);
    let sb_rows = height.div_ceil(64);
    let total_sbs = sb_cols * sb_rows;
    let mut sb_screen = vec![0u16; total_sbs];
    let (textured, drawn, natural_textured) = crate::kernels::encode_simd!(backend, simd => {
        let (mut textured, mut drawn, mut natural_textured) = (0usize, 0usize, 0usize);
        for y in (0..height / BLOCK * BLOCK).step_by(BLOCK) {
            let sb_r = y >> 6;
            for x in (0..width / BLOCK * BLOCK).step_by(BLOCK) {
                let ptr = &samples[y * width + x..];
                let (colours, range) = crate::kernels::screen_block(
                    simd, ptr, width, DRAWN_COLOURS, SCREEN_RANGE_8BIT << scale,
                );
                let is_textured = range > FLAT_RANGE_8BIT << scale;
                textured += usize::from(is_textured);
                if !is_textured {
                    continue;
                }
                let (flat_pairs, sharp_edges, has_step) = block_texture_stats(ptr, width, scale);
                let strict_drawn = colours <= DRAWN_COLOURS && range >= (DRAWN_RANGE_8BIT << scale);
                drawn += usize::from(strict_drawn);
                let screen_like = strict_drawn
                    || (colours <= DRAWN_COLOURS
                        && range > (SCREEN_RANGE_8BIT << scale)
                        && has_step)
                    || (range > (SCREEN_RANGE_8BIT << scale)
                        && sharp_edges * 100 >= 56 * 35
                        && flat_pairs * 100 >= 56 * 40);
                if screen_like {
                    sb_screen[sb_r * sb_cols + (x >> 6)] += 1;
                } else if flat_pairs * 100 < 56 * 25 {
                    natural_textured += 1;
                }
            }
        }
        (textured, drawn, natural_textured)
    });
    let blocks = (width / BLOCK) * (height / BLOCK);
    let (screen, natural) = SCREEN_SHARES_64;
    let decision = if drawn > 0 && drawn * DRAWN_AREA >= blocks && drawn * 64 >= textured * screen {
        Some(true)
    } else {
        (textured * TEXTURED_AREA >= blocks && drawn * 64 < textured * natural).then_some(false)
    };
    let mut sb_mask = vec![0u64; total_sbs.div_ceil(64)];
    let mut screen_sbs = 0usize;
    for (idx, &cnt) in sb_screen.iter().enumerate() {
        let is_sb_screen = cnt >= 2 || (cnt == 1 && blocks <= 32 && natural_textured == 0);
        if is_sb_screen {
            sb_mask[idx >> 6] |= 1u64 << (idx & 63);
            screen_sbs += 1;
        }
    }
    let class = if screen_sbs == 0 {
        FrameScreenClass::Natural
    } else if total_sbs > 0
        && screen_sbs * 100 >= total_sbs * 35
        && natural_textured * 100 < blocks.max(1) * 45
    {
        FrameScreenClass::ScreenPure
    } else {
        FrameScreenClass::MixedOverlay
    };
    (
        decision,
        ScreenMap {
            class,
            sb_mask,
            sb_cols,
            frac_motion_dominant: false,
        },
    )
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
        let tables = SourceHashTables::of_luma(
            backend,
            reference.visible().unwrap(),
            BitDepth::Eight,
            false,
        );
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

    #[test]
    fn screen_map_distinguishes_natural_mixed_overlay_and_screen_pure() {
        for (bd, scale) in [(BitDepth::Eight, 1u16), (BitDepth::Ten, 4u16)] {
            let mut cfg = Config::new(128, 128);
            cfg.bit_depth = bd;
            let chroma = || vec![128 * scale; 64 * 64];
            let mk =
                |luma: Vec<u16>| SourceFrame::new(&cfg, 0, [luma, chroma(), chroma()]).unwrap();
            let pure = mk((0..128 * 128)
                .map(|i| text(i % 128, i / 128) * scale)
                .collect());
            let nat = mk((0..128 * 128)
                .map(|i| noise(i % 128, i / 128) * scale)
                .collect());
            let mixed = mk((0..128 * 128)
                .map(|i| {
                    let (x, y) = (i % 128, i / 128);
                    if x < 64 && y < 64 {
                        text(x, y) * scale
                    } else {
                        noise(x, y) * scale
                    }
                })
                .collect());
            let (_, m_pure) = classify_frame(crate::simd_backend(), &pure);
            let (_, m_nat) = classify_frame(crate::simd_backend(), &nat);
            let (_, m_mix) = classify_frame(crate::simd_backend(), &mixed);
            assert_eq!(m_pure.class, FrameScreenClass::ScreenPure, "{bd:?}");
            assert_eq!(m_nat.class, FrameScreenClass::Natural, "{bd:?}");
            assert_eq!(m_mix.class, FrameScreenClass::MixedOverlay, "{bd:?}");
            assert!(m_mix.block_is_screen(0, 0, 16, 16));
            assert!(!m_mix.block_is_screen(64, 64, 16, 16));
        }
    }

    #[test]
    fn inter_hash_index_grad_fallback_matches_dimmed_shifted_block() {
        let backend = crate::simd_backend();
        let draw = |x: usize, y: usize| -> u8 {
            let edge = ((x % 4) + (y % 4) * 2).is_multiple_of(3);
            if edge { 30 } else { 210 }
        };
        let ref8 = Plane::<u8>::build(128, 128, 0, |y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                *out = if (16..32).contains(&x) && (16..32).contains(&y) {
                    draw(x - 16, y - 16)
                } else {
                    200
                };
            }
        });
        let src8 = Plane::<u8>::build(128, 128, 0, |y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                *out = if (80..96).contains(&x) && (64..80).contains(&y) {
                    draw(x - 80, y - 64).saturating_add(12)
                } else {
                    212
                };
            }
        });
        let tables8 =
            SourceHashTables::of_luma(backend, ref8.visible().unwrap(), BitDepth::Eight, false)
                .map(Arc::new);
        let idx8 = InterHashIndex::build_with(
            backend,
            &src8,
            [tables8],
            false,
            false,
            Some(BitDepth::Eight),
        )
        .unwrap();
        let hit8 = idx8.search(&src8, &ref8, 0, (80, 64, 16, 16), &|_, _| 0);
        assert_eq!(hit8.map(|(mv, ..)| mv), Some((-64, -48)));

        let ref10 = Plane::<u16>::build(128, 128, 0, |y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                *out = if (16..32).contains(&x) && (16..32).contains(&y) {
                    u16::from(draw(x - 16, y - 16)) << 2
                } else {
                    800
                };
            }
        });
        let src10 = Plane::<u16>::build(128, 128, 0, |y, row| {
            for (x, out) in row.iter_mut().enumerate() {
                *out = if (80..96).contains(&x) && (64..80).contains(&y) {
                    (u16::from(draw(x - 80, y - 64)) << 2) + 48
                } else {
                    848
                };
            }
        });
        let tables10 =
            SourceHashTables::of_luma(backend, ref10.visible().unwrap(), BitDepth::Ten, false)
                .map(Arc::new);
        let idx10 = InterHashIndex::build_with(
            backend,
            &src10,
            [tables10],
            false,
            false,
            Some(BitDepth::Ten),
        )
        .unwrap();
        let hit10 = idx10.search(&src10, &ref10, 0, (80, 64, 16, 16), &|_, _| 0);
        assert_eq!(hit10.map(|(mv, ..)| mv), Some((-64, -48)));
    }

    fn header_scc_flags(packet: &[u8]) -> (bool, bool, bool) {
        use splot_core::headers::frame::{
            init_core_from_prefix, parse_core_body, parse_frame_header_prefix,
        };
        let parsed = parse_annex_b_obus_partial(packet);
        let seq_obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let seq = parse_sequence_header(&mut BitReader::new(seq_obu.payload, ByteOffset::new(0)))
            .unwrap();
        let tile = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::ClosedLoopKey)
            .unwrap();
        let mut r = BitReader::new(tile.payload, ByteOffset::new(0));
        assert!(r.read_flag().unwrap());
        let prefix = parse_frame_header_prefix(&mut r, tile.header.obu_type, Some(true)).unwrap();
        let mut core = init_core_from_prefix(&prefix, tile.header.obu_type, true);
        parse_core_body(&mut r, &mut core, &seq, None, None).unwrap();
        (
            seq.general.single_picture_header_flag,
            core.allow_screen_content_tools.unwrap(),
            core.allow_intrabc.unwrap(),
        )
    }

    #[test]
    fn single_picture_and_dynamic_screen_headers_conform() {
        let mut sp_nat = Config::new(128, 128);
        sp_nat.preset = Preset::new(6).unwrap();
        sp_nat.single_picture = true;
        sp_nat.rate_control = RateControlMode::ConstantQp { qp: 120 };
        let nat = (0..128 * 128)
            .map(|i| noise(i % 128, i / 128))
            .collect::<Vec<_>>();
        let sp_frame =
            SourceFrame::new(&sp_nat, 0, [nat, vec![128; 64 * 64], vec![128; 64 * 64]]).unwrap();
        let mut enc = Encoder::new(sp_nat).unwrap();
        enc.send_frame(sp_frame).unwrap();
        enc.flush().unwrap();
        let pkt = enc.receive_packet().unwrap().unwrap();
        assert_eq!(header_scc_flags(&pkt.data), (true, false, false));

        let mut sp_scr = Config::new(128, 128);
        sp_scr.preset = Preset::new(6).unwrap();
        sp_scr.single_picture = true;
        sp_scr.rate_control = RateControlMode::ConstantQp { qp: 120 };
        let scr = (0..128 * 128)
            .map(|i| text(i % 128, i / 128))
            .collect::<Vec<_>>();
        let sp_scr_frame =
            SourceFrame::new(&sp_scr, 0, [scr, vec![128; 64 * 64], vec![128; 64 * 64]]).unwrap();
        let mut enc = Encoder::new(sp_scr).unwrap();
        enc.send_frame(sp_scr_frame).unwrap();
        enc.flush().unwrap();
        let pkt = enc.receive_packet().unwrap().unwrap();
        assert_eq!(header_scc_flags(&pkt.data), (true, true, true));

        let mut auto_cfg = Config::new(128, 128);
        auto_cfg.preset = Preset::new(6).unwrap();
        auto_cfg.keyint = core::num::NonZeroU32::new(64).unwrap();
        auto_cfg.rate_control = RateControlMode::ConstantQp { qp: 120 };
        auto_cfg.preset_overrides = vec![("mini_gop_size".into(), "4".into())];
        let seen_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_tap = Arc::clone(&seen_buf);
        let mut enc = Encoder::new(auto_cfg.clone()).unwrap().with_tap(Box::new(
            move |coder, _, plan, _, coded| {
                let core = coded.header();
                if let Ok(mut guard) = seen_tap.lock() {
                    guard.push((
                        coder.sequence.general.seq_header_id.get(),
                        plan.display_index,
                        core.allow_screen_content_tools
                            .or_else(|| core.inter.as_ref()?.allow_screen_content_tools),
                        core.force_integer_mv
                            .or_else(|| core.inter.as_ref()?.force_integer_mv),
                    ));
                }
            },
        ));
        for pts in 0..8u64 {
            let luma: Vec<u16> = (0..128 * 128)
                .map(|i| {
                    let (x, y) = (i % 128, i / 128);
                    match pts {
                        3 | 4 => noise(x + pts as usize * 3, y),
                        5 | 6 if x >= 64 || y >= 64 => noise(x + pts as usize, y),
                        _ => text(x + pts as usize * 2, y),
                    }
                })
                .collect();
            let sf = SourceFrame::new(
                &auto_cfg,
                pts,
                [luma, vec![128; 64 * 64], vec![128; 64 * 64]],
            )
            .unwrap();
            enc.send_frame(sf).unwrap();
        }
        enc.flush().unwrap();
        let mut packets = Vec::new();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.extend(pkt.data);
        }
        let seen = core::mem::take(&mut *seen_buf.lock().unwrap());
        let seq_ids: Vec<u8> = seen.iter().map(|r| r.0).collect();
        assert!(
            seq_ids.iter().all(|&id| id == 0),
            "transient frames should not reset CVS: {seen:?}"
        );
        assert!(
            seen.iter().any(|r| r.1 == 3 && r.2 == Some(false)),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|r| r.1 == 5 && r.2 == Some(true) && r.3 == Some(false)),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|r| r.1 == 1 && r.2 == Some(true) && r.3 == Some(true)),
            "{seen:?}"
        );
        assert!(!crate::test_support::decode(&packets).is_empty());
    }

    fn dynamic_scroll_stream(half_pel: bool, threads: usize) -> (Vec<Vec<u8>>, Vec<(u64, bool)>) {
        let mut cfg = Config::new(128, 128);
        cfg.preset = Preset::new(6).unwrap();
        cfg.content_class = crate::ContentClass::Screen;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 110 };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides = vec![("mini_gop_size".into(), "4".into())];
        let flags_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let flags_tap = Arc::clone(&flags_buf);
        let mut enc =
            Encoder::new(cfg.clone())
                .unwrap()
                .with_tap(Box::new(move |_, _, plan, _, coded| {
                    let core = coded.header();
                    let imv = core
                        .force_integer_mv
                        .or_else(|| core.inter.as_ref()?.force_integer_mv)
                        .unwrap_or(false);
                    if let Ok(mut guard) = flags_tap.lock() {
                        guard.push((plan.display_index, imv));
                    }
                }));
        let sample = |x: f64| {
            let phase = x.rem_euclid(16.0);
            if phase < 2.0 {
                220.0
            } else if phase < 3.0 {
                220.0 - 200.0 * (phase - 2.0)
            } else if phase < 15.0 {
                20.0
            } else {
                20.0 + 200.0 * (phase - 15.0)
            }
        };
        for pts in 0..6u64 {
            let shift = if half_pel {
                pts as f64 * 1.5
            } else {
                (pts * 2) as f64
            };
            let luma = (0..128 * 128)
                .map(|i| {
                    let (x, y) = (i % 128, i / 128);
                    let row_band = ((y / 12) & 1) == 0;
                    if row_band {
                        sample(x as f64 - shift).round() as u16
                    } else {
                        20
                    }
                })
                .collect();
            let sf = SourceFrame::new(&cfg, pts, [luma, vec![128; 64 * 64], vec![128; 64 * 64]])
                .unwrap();
            enc.send_frame(sf).unwrap();
        }
        enc.flush().unwrap();
        let mut units = Vec::new();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            units.push(pkt.data);
        }
        let flags: Vec<(u64, bool)> = core::mem::take(&mut *flags_buf.lock().unwrap());
        (units, flags)
    }

    #[test]
    fn fractional_scroll_drops_force_integer_mv_deterministically() {
        let (whole_units, whole_flags) = dynamic_scroll_stream(false, 1);
        let (half_units, half_flags) = dynamic_scroll_stream(true, 1);
        let (half_units_2t, _) = dynamic_scroll_stream(true, 2);
        assert_eq!(half_units, half_units_2t, "2T == 1T");
        assert!(whole_flags.iter().any(|&(idx, imv)| idx > 0 && imv));
        assert!(half_flags.iter().any(|&(idx, imv)| idx > 0 && !imv));
        assert!(!crate::test_support::decode(&whole_units.concat()).is_empty());
        assert!(!crate::test_support::decode(&half_units.concat()).is_empty());
    }

    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_dynamic_screen_mixed_and_scroll_like_splot() {
        let avmdec = crate::test_support::required_avm_decoder();
        for (preset, depth, chroma, qp) in [
            (3, BitDepth::Eight, PixelFormat::Yuv420, 120),
            (6, BitDepth::Ten, PixelFormat::Yuv444, 120),
            (8, BitDepth::Eight, PixelFormat::Yuv422, 130),
            (10, BitDepth::Ten, PixelFormat::Monochrome, 0),
        ] {
            let scale = if depth == BitDepth::Ten { 4u16 } else { 1u16 };
            let mut cfg = Config::new(128, 128);
            cfg.preset = Preset::new(preset).unwrap();
            cfg.bit_depth = depth;
            cfg.chroma = chroma;
            cfg.rate_control = RateControlMode::ConstantQp { qp };
            cfg.preset_overrides = vec![("mini_gop_size".into(), "4".into())];
            let mut enc = Encoder::new(cfg.clone()).unwrap();
            let sizes = cfg.plane_sizes().unwrap();
            for pts in 0..6u64 {
                let luma = (0..128 * 128)
                    .map(|i| {
                        let (x, y) = (i % 128, i / 128);
                        let mixed = pts >= 3 && x >= 64 && y >= 64;
                        if mixed {
                            noise(x + pts as usize * 3, y) * scale
                        } else {
                            text(x + pts as usize * 2, y) * scale
                        }
                    })
                    .collect();
                let u = sizes
                    .get(1)
                    .map_or_else(Vec::new, |s| vec![128 * scale; s.width() * s.height()]);
                let v = sizes
                    .get(2)
                    .map_or_else(Vec::new, |s| vec![128 * scale; s.width() * s.height()]);
                enc.send_frame(SourceFrame::new(&cfg, pts, [luma, u, v]).unwrap())
                    .unwrap();
            }
            enc.flush().unwrap();
            let mut units = Vec::new();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                units.push(pkt.data);
            }
            let layouts = vec![
                crate::test_support::FrameLayout {
                    width: 128,
                    height: 128,
                    chroma,
                    bit_depth: depth,
                };
                units.len()
            ];
            let avm = crate::test_support::avm_decode_segments(
                &avmdec,
                &units,
                &layouts,
                &format!("screen-p{preset}-{depth:?}-{chroma:?}-qp{qp}"),
            )
            .concat();
            crate::test_support::assert_same_samples(
                &avm,
                &crate::test_support::decode(&units.concat()),
                "dynamic screen AVM parity",
            );
        }
    }

    #[test]
    fn explicit_screen_content_keeps_intrabc_on_multi_color_gradients() {
        let (w, h) = (256usize, 128usize);
        let mut cfg = Config::new(w as u32, h as u32);
        cfg.content_class = crate::ContentClass::Screen;
        cfg.chroma = PixelFormat::Yuv420;
        cfg.rate_control = RateControlMode::ConstantQp { qp: 80 };
        let make_frame = |c: &Config| {
            let mut luma = vec![0u16; w * h];
            for y in 0..h {
                for x in 0..w {
                    let lx = if x >= 128 { x - 128 } else { x };
                    let v = 30 + ((lx * 3 + y * 5 + ((lx ^ y) & 15) * 4) % 190);
                    luma[y * w + x] = v as u16;
                }
            }
            let uv = vec![128u16; (w / 2) * (h / 2)];
            SourceFrame::new(c, 0, [luma, uv.clone(), uv]).unwrap()
        };
        let (_, map) = classify_frame(crate::simd_backend(), &make_frame(&cfg));
        assert_eq!(map.class, FrameScreenClass::Natural);

        for p in [0u8, 6] {
            let mut c_on = cfg.clone();
            c_on.preset = Preset::new(p).unwrap();
            let mut enc = Encoder::new(c_on.clone()).unwrap();
            enc.send_frame(make_frame(&c_on)).unwrap();
            enc.flush().unwrap();
            let pkt_on = enc.receive_packet().unwrap().unwrap();
            let (_, core) = crate::test_support::coded_frame_headers(&pkt_on.data)
                .into_iter()
                .next()
                .unwrap();
            assert_eq!(core.allow_screen_content_tools, Some(true), "p{p}");
            assert_eq!(
                core.intrabc.and_then(|i| i.allow_local_intrabc),
                Some(true),
                "p{p}"
            );

            let mut c_off = cfg.clone();
            c_off.preset = Preset::new(p).unwrap();
            c_off.preset_overrides = vec![("intrabc".into(), "0".into())];
            let mut enc_off = Encoder::new(c_off.clone()).unwrap();
            enc_off.send_frame(make_frame(&c_off)).unwrap();
            enc_off.flush().unwrap();
            let pkt_off = enc_off.receive_packet().unwrap().unwrap();
            assert!(
                pkt_on.data.len() * 2 < pkt_off.data.len(),
                "p{p}: on={} off={}",
                pkt_on.data.len(),
                pkt_off.data.len()
            );
        }
    }

    #[test]
    fn scheduled_resize_recomputes_screen_map_in_coded_coordinates() {
        let (w, h) = (256usize, 192usize);
        let mut base = Config::new(w as u32, h as u32);
        base.bit_depth = BitDepth::Eight;
        base.preset = Preset::new(8).unwrap();
        base.content_class = crate::ContentClass::Auto;
        base.chroma = PixelFormat::Yuv420;
        base.rate_control = RateControlMode::ConstantQp { qp: 100 };
        base.resize_schedule = vec![16];

        let run = |threads: usize| {
            let mut cfg = base.clone();
            cfg.threads = threads.into();
            let mut enc = Encoder::new(cfg.clone()).unwrap();
            for frame_idx in 0..2 {
                let mut luma = vec![0u16; w * h];
                for y in 0..h {
                    for x in 0..w {
                        let shift = frame_idx * 4;
                        luma[y * w + x] = if (x + shift) % 16 < 2 || y % 16 < 2 {
                            220
                        } else {
                            40
                        };
                    }
                }
                let uv = vec![128u16; (w / 2) * (h / 2)];
                enc.send_frame(
                    SourceFrame::new(&cfg, frame_idx as u64, [luma, uv.clone(), uv]).unwrap(),
                )
                .unwrap();
            }
            enc.flush().unwrap();
            let mut packets = Vec::new();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                packets.push(pkt.data);
            }
            packets
        };

        let pkts_1t = run(1);
        let pkts_2t = run(2);
        assert!(!pkts_1t.is_empty());
        assert_eq!(pkts_1t, pkts_2t);
        let parsed = parse_annex_b_obus_partial(&pkts_1t[0]);
        assert!(
            parsed
                .obus
                .iter()
                .any(|o| o.header.obu_type == ObuType::ClosedLoopKey)
        );
    }
}
