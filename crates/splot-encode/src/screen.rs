// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Screen-content detection: drawn content (text, UI, graphics) has few
//! distinct values, far apart, in blocks that are not flat. Camera content has
//! many, or few that are close together after a contrast stretch.

use std::sync::{Arc, OnceLock};

use splot_recon::{PlaneSize, ReconSample};

use crate::frame::{SourceFrame, SourcePlanes};
use crate::hme::Plane;
use crate::kernels::{BlockDims, kernels};

const HASH_BUCKETS: usize = 1 << 14;
const HASH_BUCKET_MASK: usize = HASH_BUCKETS - 1;
const MAX_BUCKET_ENTRIES: usize = 16;
const MAX_HASH_SUBBLOCKS: usize = 2;
const MAX_HASH_CANDIDATES: usize = 8;
const MAX_DOMINANT_MVS: usize = 4;
const FULL: i32 = 8;

#[derive(Clone, Copy)]
struct HashEntry {
    hash: u32,
    packed_xy: u32,
}

struct DenseHashes {
    hashes: Vec<u32>,
    cols: usize,
    rows: usize,
}

impl DenseHashes {
    fn get(&self, x: usize, y: usize) -> Option<u32> {
        (x < self.cols && y < self.rows).then(|| self.hashes[y * self.cols + x])
    }
}

struct BlockHashTable {
    side: usize,
    uniform_factor: u32,
    offsets: Vec<u32>,
    entries: Vec<HashEntry>,
}

pub(crate) struct StaticRefHashTables {
    hash8: Arc<BlockHashTable>,
    coarse8: Option<Arc<BlockHashTable>>,
    hash4: Option<Arc<BlockHashTable>>,
    coarse_shift: u8,
}

struct RefHashTables {
    tables: Arc<StaticRefHashTables>,
    dominant: [(i32, i32); MAX_DOMINANT_MVS],
    dominant_len: usize,
}

/// Per-frame exact and coarse block hash tables over unscaled references for
/// screen-content inter motion search.
pub(crate) struct InterHashIndex {
    source8: DenseHashes,
    source_coarse8: Option<DenseHashes>,
    source4: Option<DenseHashes>,
    refs: Vec<Option<RefHashTables>>,
}

#[inline]
fn hash_bucket(hash: u32) -> usize {
    ((hash.wrapping_mul(0x9E37_79B9) >> 18) as usize) & HASH_BUCKET_MASK
}

pub(crate) fn uniform_factor_8x8() -> u32 {
    let ones = [1u16; 8];
    let mut r = [0u32; 1];
    kernels().row_hashes(&ones, &mut r);
    let mut out = [0u32; 1];
    kernels().column_hashes([&r; 8], &mut out);
    out[0]
}

pub(crate) fn hash_row_4(row: &[u16], out: &mut [u32]) {
    let count = row.len().saturating_sub(3).min(out.len());
    for (x, dst) in out[..count].iter_mut().enumerate() {
        let (a, b, c, d) = (
            u32::from(row[x]),
            u32::from(row[x + 1]),
            u32::from(row[x + 2]),
            u32::from(row[x + 3]),
        );
        *dst = a
            .wrapping_add(b.wrapping_mul(0x9E37_79B1))
            .wrapping_add(c.wrapping_mul(0x6C07_8965))
            .wrapping_add(d.wrapping_mul(0x2545_F491));
    }
}

pub(crate) fn hash_col_4(rows: [&[u32]; 4], out: &mut [u32]) {
    let count = rows
        .iter()
        .map(|r| r.len())
        .min()
        .unwrap_or(0)
        .min(out.len());
    for x in 0..count {
        out[x] = rows[0][x]
            .wrapping_add(rows[1][x].wrapping_mul(0x85EB_CA77))
            .wrapping_add(rows[2][x].wrapping_mul(0xC2B2_AE3D))
            .wrapping_add(rows[3][x].wrapping_mul(0x27D4_EB2F));
    }
}

pub(crate) fn uniform_factor_4x4() -> u32 {
    let ones = [1u16; 4];
    let mut r = [0u32; 1];
    hash_row_4(&ones, &mut r);
    let mut out = [0u32; 1];
    hash_col_4([&r; 4], &mut out);
    out[0]
}

fn compute_hashes(
    plane: &Plane<u16>,
    side: usize,
    y_step: usize,
    row_fn: impl Fn(&[u16], &mut [u32]),
    col_fn: impl Fn(&[&[u32]], &mut [u32]),
) -> DenseHashes {
    let (cols, rows) = (
        plane.width.saturating_sub(side - 1),
        plane.height.saturating_sub(side - 1),
    );
    if cols == 0 || rows == 0 {
        return DenseHashes {
            hashes: Vec::new(),
            cols: 0,
            rows: 0,
        };
    }
    let mut hashes = vec![0u32; cols * rows];
    let mut ring = vec![0u32; cols * side];
    for y in 0..plane.height {
        let slot = (y % side) * cols;
        row_fn(&plane.row(y)[..plane.width], &mut ring[slot..slot + cols]);
        if y + 1 >= side {
            let top = y + 1 - side;
            if y_step > 1 && !top.is_multiple_of(y_step) {
                continue;
            }
            let mut ptrs: [&[u32]; 8] = [&[]; 8];
            for (j, ptr) in ptrs[..side].iter_mut().enumerate() {
                let s = ((top + j) % side) * cols;
                *ptr = &ring[s..s + cols];
            }
            col_fn(&ptrs[..side], &mut hashes[top * cols..][..cols]);
        }
    }
    DenseHashes { hashes, cols, rows }
}

fn compute_coarse_8x8(plane: &Plane<u16>, shift: u8) -> DenseHashes {
    let (cols, rows) = (
        plane.width.saturating_sub(7),
        plane.height.saturating_sub(7),
    );
    if cols == 0 || rows == 0 {
        return DenseHashes {
            hashes: Vec::new(),
            cols: 0,
            rows: 0,
        };
    }
    let cols4 = plane.width - 3;
    let mut hashes = vec![0u32; cols * rows];
    let mut h4_ring = vec![0u32; cols4 * 4];
    let mut q4_ring = vec![0u32; cols4 * 5];
    let half = 1u32 << shift.saturating_sub(1);
    for y in 0..plane.height {
        let row = &plane.row(y)[..plane.width];
        let hdst = &mut h4_ring[(y % 4) * cols4..][..cols4];
        for (x, dst) in hdst.iter_mut().enumerate() {
            *dst = u32::from(row[x])
                + u32::from(row[x + 1])
                + u32::from(row[x + 2])
                + u32::from(row[x + 3]);
        }
        if y >= 3 {
            let ty4 = y - 3;
            let r0 = &h4_ring[(ty4 % 4) * cols4..][..cols4];
            let r1 = &h4_ring[((ty4 + 1) % 4) * cols4..][..cols4];
            let r2 = &h4_ring[((ty4 + 2) % 4) * cols4..][..cols4];
            let r3 = &h4_ring[((ty4 + 3) % 4) * cols4..][..cols4];
            let qdst = &mut q4_ring[(ty4 % 5) * cols4..][..cols4];
            for x in 0..cols4 {
                qdst[x] = r0[x] + r1[x] + r2[x] + r3[x];
            }
            if ty4 >= 4 {
                let ty = ty4 - 4;
                let qt = &q4_ring[(ty % 5) * cols4..][..cols4];
                let qm = &q4_ring[((ty + 2) % 5) * cols4..][..cols4];
                let qb = &q4_ring[((ty + 4) % 5) * cols4..][..cols4];
                let out = &mut hashes[ty * cols..][..cols];
                for x in 0..cols {
                    let (q00, q01, q10, q11, qmid) = (
                        ((qt[x] + half) >> shift).min(15),
                        ((qt[x + 4] + half) >> shift).min(15),
                        ((qb[x] + half) >> shift).min(15),
                        ((qb[x + 4] + half) >> shift).min(15),
                        ((qm[x + 2] + half) >> shift).min(15),
                    );
                    out[x] = if q00 == q01 && q00 == q10 && q00 == q11 && q00 == qmid {
                        0
                    } else {
                        (1 << 20) | q00 | (q01 << 4) | (q10 << 8) | (q11 << 12) | (qmid << 16)
                    };
                }
            }
        }
    }
    DenseHashes { hashes, cols, rows }
}

struct HashBuildScratch {
    raw_counts: Vec<u32>,
    seen: Vec<u32>,
    write_pos: Vec<u32>,
}

impl HashBuildScratch {
    fn new() -> Self {
        Self {
            raw_counts: vec![0u32; HASH_BUCKETS],
            seen: vec![0u32; HASH_BUCKETS],
            write_pos: vec![0u32; HASH_BUCKETS],
        }
    }
}

impl BlockHashTable {
    fn build(
        plane: &Plane<u16>,
        dense: &DenseHashes,
        side: usize,
        uniform_factor: u32,
        scratch: &mut HashBuildScratch,
    ) -> Self {
        scratch.raw_counts.fill(0);
        let raw_counts = &mut scratch.raw_counts;
        for y in 0..dense.rows {
            let row = plane.row(y);
            let hrow = &dense.hashes[y * dense.cols..][..dense.cols];
            for (&h, &sample) in hrow.iter().zip(&row[..dense.cols]) {
                if h != u32::from(sample).wrapping_mul(uniform_factor) {
                    raw_counts[hash_bucket(h)] += 1;
                }
            }
        }
        let mut offsets = vec![0u32; HASH_BUCKETS + 1];
        let mut total = 0u32;
        for (b, &cnt) in raw_counts.iter().enumerate() {
            offsets[b] = total;
            total += cnt.min(MAX_BUCKET_ENTRIES as u32);
        }
        offsets[HASH_BUCKETS] = total;
        let mut entries = vec![
            HashEntry {
                hash: 0,
                packed_xy: 0
            };
            total as usize
        ];
        scratch.seen.fill(0);
        scratch.write_pos.copy_from_slice(&offsets[..HASH_BUCKETS]);
        let (seen, write_pos) = (&mut scratch.seen, &mut scratch.write_pos);
        for y in 0..dense.rows {
            let row = plane.row(y);
            let hrow = &dense.hashes[y * dense.cols..][..dense.cols];
            for x in 0..dense.cols {
                let h = hrow[x];
                if h == u32::from(row[x]).wrapping_mul(uniform_factor) {
                    continue;
                }
                let b = hash_bucket(h);
                let raw = raw_counts[b];
                let pos = write_pos[b];
                if raw <= MAX_BUCKET_ENTRIES as u32 {
                    entries[pos as usize] = HashEntry {
                        hash: h,
                        packed_xy: (x as u32) | ((y as u32) << 16),
                    };
                    write_pos[b] = pos + 1;
                } else {
                    let w = pos - offsets[b];
                    let s = seen[b];
                    seen[b] = s + 1;
                    if w < MAX_BUCKET_ENTRIES as u32
                        && u64::from(s) * MAX_BUCKET_ENTRIES as u64 >= u64::from(w) * u64::from(raw)
                    {
                        entries[pos as usize] = HashEntry {
                            hash: h,
                            packed_xy: (x as u32) | ((y as u32) << 16),
                        };
                        write_pos[b] = pos + 1;
                    }
                }
            }
        }
        Self {
            side,
            uniform_factor,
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

fn dominant_frame_mvs(
    source: &Plane<u16>,
    src8: &DenseHashes,
    src_coarse: Option<&DenseHashes>,
    hash8: &BlockHashTable,
    coarse8: Option<&BlockHashTable>,
    u8x8: u32,
) -> ([(i32, i32); MAX_DOMINANT_MVS], usize) {
    let mut votes = [(0i32, 0i32, 0u16); 32];
    let mut nvotes = 0usize;
    let add_vote = |votes: &mut [(i32, i32, u16); 32], nvotes: &mut usize, dx: i32, dy: i32| {
        if (dx, dy) == (0, 0) {
            return;
        }
        if let Some(slot) = votes[..*nvotes].iter_mut().find(|v| v.0 == dx && v.1 == dy) {
            slot.2 = slot.2.saturating_add(1);
        } else if *nvotes < votes.len() {
            votes[*nvotes] = (dx, dy, 1);
            *nvotes += 1;
        }
    };
    let try_exact = |votes: &mut [(i32, i32, u16); 32],
                     nvotes: &mut usize,
                     sx: usize,
                     sy: usize,
                     sample: u16| {
        let h = src8.hashes[sy * src8.cols + sx];
        if h == u32::from(sample).wrapping_mul(u8x8) {
            return false;
        }
        let b = hash8.bucket(h);
        let cnt = b.iter().filter(|e| e.hash == h).count();
        if (1..=4).contains(&cnt) {
            for e in b.iter().filter(|e| e.hash == h) {
                add_vote(
                    votes,
                    nvotes,
                    (e.packed_xy & 0xFFFF) as i32 - sx as i32,
                    (e.packed_xy >> 16) as i32 - sy as i32,
                );
            }
            true
        } else {
            false
        }
    };
    for sy in (0..src8.rows).step_by(16) {
        let row = source.row(sy);
        for sx in (0..src8.cols).step_by(16) {
            let used_exact = try_exact(&mut votes, &mut nvotes, sx, sy, row[sx]);
            if !used_exact && let (Some(src_coarse), Some(coarse8)) = (src_coarse, coarse8) {
                let ch = src_coarse.hashes[sy * src_coarse.cols + sx];
                if ch != 0 {
                    let b = coarse8.bucket(ch);
                    let cnt = b.iter().filter(|e| e.hash == ch).count();
                    if (1..=2).contains(&cnt) {
                        for e in b.iter().filter(|e| e.hash == ch) {
                            add_vote(
                                &mut votes,
                                &mut nvotes,
                                (e.packed_xy & 0xFFFF) as i32 - sx as i32,
                                (e.packed_xy >> 16) as i32 - sy as i32,
                            );
                        }
                    }
                }
            }
        }
    }
    votes[..nvotes].sort_unstable_by_key(|vote| core::cmp::Reverse(vote.2));
    let mut out = [(0i32, 0i32); MAX_DOMINANT_MVS];
    let mut len = 0usize;
    for &(dx, dy, cnt) in &votes[..nvotes] {
        if cnt < 2 || len >= MAX_DOMINANT_MVS {
            break;
        }
        out[len] = (dx, dy);
        len += 1;
    }
    (out, len)
}

pub(crate) type HashRef<'a> = (
    &'a Plane<u16>,
    bool,
    Option<&'a OnceLock<Arc<StaticRefHashTables>>>,
);

impl InterHashIndex {
    #[cfg(test)]
    pub(crate) fn build(
        source: &Plane<u16>,
        references: &[(&Plane<u16>, bool)],
        build_4x4: bool,
        coarse_shift: u8,
    ) -> Option<Self> {
        let refs: Vec<_> = references.iter().map(|&(p, s)| (p, s, None)).collect();
        Self::build_with_cache(source, &refs, build_4x4, coarse_shift, false)
    }

    pub(crate) fn build_with_cache(
        source: &Plane<u16>,
        references: &[HashRef<'_>],
        build_4x4: bool,
        coarse_shift: u8,
        fast: bool,
    ) -> Option<Self> {
        let within = |p: &Plane<u16>| {
            (8..usize::from(u16::MAX)).contains(&p.width)
                && (8..usize::from(u16::MAX)).contains(&p.height)
        };
        if !within(source) {
            return None;
        }
        let k = kernels();
        let col8 = |rows: &[&[u32]], out: &mut [u32]| {
            k.column_hashes(core::array::from_fn(|i| rows[i]), out);
        };
        let col4 = |rows: &[&[u32]], out: &mut [u32]| {
            hash_col_4(core::array::from_fn(|i| rows[i]), out);
        };
        let (u8x8, u4x4) = (uniform_factor_8x8(), uniform_factor_4x4());
        let source8 = compute_hashes(
            source,
            8,
            if fast { 2 } else { 1 },
            |r, o| k.row_hashes(r, o),
            col8,
        );
        let source_coarse8 = (!fast).then(|| compute_coarse_8x8(source, coarse_shift));
        let source4 = build_4x4.then(|| compute_hashes(source, 4, 1, hash_row_4, col4));
        let mut scratch: Option<HashBuildScratch> = None;
        let refs = references
            .iter()
            .enumerate()
            .map(|(idx, &(ref_plane, scaled, cache))| {
                (!scaled && within(ref_plane) && !(fast && idx > 0)).then(|| {
                    let tables = cache
                        .and_then(OnceLock::get)
                        .filter(|t| {
                            t.coarse_shift == coarse_shift
                                && (t.coarse8.is_some() || fast)
                                && (t.hash4.is_some() || !build_4x4)
                        })
                        .map_or_else(
                            || {
                                let s = scratch.get_or_insert_with(HashBuildScratch::new);
                                let d8 = compute_hashes(
                                    ref_plane,
                                    8,
                                    1,
                                    |r, o| k.row_hashes(r, o),
                                    col8,
                                );
                                let hash8 =
                                    Arc::new(BlockHashTable::build(ref_plane, &d8, 8, u8x8, s));
                                let coarse8 = (!fast).then(|| {
                                    let dc = compute_coarse_8x8(ref_plane, coarse_shift);
                                    Arc::new(BlockHashTable::build(ref_plane, &dc, 8, 0, s))
                                });
                                let hash4 = build_4x4.then(|| {
                                    let d4 = compute_hashes(ref_plane, 4, 1, hash_row_4, col4);
                                    Arc::new(BlockHashTable::build(ref_plane, &d4, 4, u4x4, s))
                                });
                                let built = Arc::new(StaticRefHashTables {
                                    hash8,
                                    coarse8,
                                    hash4,
                                    coarse_shift,
                                });
                                if let Some(slot) = cache {
                                    let _ = slot.set(Arc::clone(&built));
                                }
                                built
                            },
                            Arc::clone,
                        );
                    let (dominant, dominant_len) = dominant_frame_mvs(
                        source,
                        &source8,
                        source_coarse8.as_ref(),
                        &tables.hash8,
                        tables.coarse8.as_deref(),
                        u8x8,
                    );
                    RefHashTables {
                        tables,
                        dominant,
                        dominant_len,
                    }
                })
            })
            .collect();
        Some(Self {
            source8,
            source_coarse8,
            source4,
            refs,
        })
    }

    pub(crate) fn dominant(&self, ref_frame: usize) -> &[(i32, i32)] {
        match self.refs.get(ref_frame).and_then(Option::as_ref) {
            Some(rt) => &rt.dominant[..rt.dominant_len],
            None => &[],
        }
    }

    pub(crate) fn search(
        &self,
        source: &Plane<u16>,
        ref_plane: &Plane<u16>,
        ref_frame: usize,
        block: (usize, usize, usize, usize),
        rate: &impl Fn(i32, i32) -> u64,
    ) -> Option<((i32, i32), u64, u32)> {
        let rt = self.refs.get(ref_frame)?.as_ref()?;
        let (left, top, width, height) = block;
        let dims = BlockDims::new(width, height).ok()?;
        let src_ptr = source.block(left as i32, top as i32, width, height)?;
        let k = kernels();
        let mut best: Option<((i32, i32), u64, u32)> = None;
        for &(dx, dy) in &rt.dominant[..rt.dominant_len] {
            if let Some(pred_ptr) =
                ref_plane.block(left as i32 + dx, top as i32 + dy, width, height)
            {
                let sad = k.sad(src_ptr, source.stride, pred_ptr, ref_plane.stride, dims);
                let cost = u64::from(sad) + rate(dx * FULL, dy * FULL);
                if best.is_none_or(|(_, bc, _)| cost < bc) {
                    best = Some(((dx, dy), cost, sad));
                    if sad == 0 {
                        return best;
                    }
                }
            }
        }
        let area = (width * height) as u32;
        if best.is_some_and(|(_, _, sad)| sad <= area) {
            return best;
        }
        if width >= 8 && height >= 8 {
            lookup_table(
                source,
                ref_plane,
                &rt.tables.hash8,
                &self.source8,
                block,
                dims,
                src_ptr,
                rate,
                &mut best,
            );
            if best.is_none_or(|(_, _, sad)| sad > area)
                && let (Some(c8), Some(sc8)) = (&rt.tables.coarse8, &self.source_coarse8)
            {
                lookup_table(
                    source, ref_plane, c8, sc8, block, dims, src_ptr, rate, &mut best,
                );
            }
        } else if let (Some(h4), Some(s4)) = (&rt.tables.hash4, &self.source4) {
            lookup_table(
                source, ref_plane, h4, s4, block, dims, src_ptr, rate, &mut best,
            );
        }
        best
    }
}

#[expect(clippy::too_many_arguments, reason = "hash table lookup helper")]
fn lookup_table(
    source: &Plane<u16>,
    ref_plane: &Plane<u16>,
    table: &BlockHashTable,
    src_hashes: &DenseHashes,
    (left, top, width, height): (usize, usize, usize, usize),
    dims: BlockDims,
    src_ptr: &[u16],
    rate: &impl Fn(i32, i32) -> u64,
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
        let Some(&sample) = source.row(sy).get(sx) else {
            continue;
        };
        if h == u32::from(sample).wrapping_mul(table.uniform_factor) {
            continue;
        }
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
    let k = kernels();
    for &(dx, dy) in &cands[..ncands] {
        let Some(pred_ptr) = ref_plane.block(left as i32 + dx, top as i32 + dy, width, height)
        else {
            continue;
        };
        let sad = k.sad(src_ptr, source.stride, pred_ptr, ref_plane.stride, dims);
        let cost = u64::from(sad) + rate(dx * FULL, dy * FULL);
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
/// The share of drawn blocks among the blocks that are not flat, in 1/64,
/// that marks screen content: measured at least 5.4/64 on 34 screen clips and
/// screenshots, at most 2.4/64 on 86 camera, animation and game clips.
const SCREEN_SHARE_64: usize = 4;

/// Whether `frame` looks like screen content by the luma of its whole 8x8
/// blocks.
pub(crate) fn is_screen_content(frame: &SourceFrame) -> bool {
    let Some(luma) = frame.plane_sizes().first() else {
        return false;
    };
    let scale = frame.bit_depth().max_sample().count_ones() - 8;
    match frame.planes() {
        SourcePlanes::Eight([(samples, _), ..]) => looks_drawn(samples, *luma, scale),
        SourcePlanes::Ten([(samples, _), ..]) => looks_drawn(samples, *luma, scale),
    }
}

/// [`is_screen_content`] of luma `samples` of `8 + scale` bits.
fn looks_drawn<T: ReconSample>(samples: &[T], size: PlaneSize, scale: u32) -> bool {
    let (width, height) = (size.width(), size.height());
    let mut block = [T::default(); BLOCK * BLOCK];
    let (mut textured, mut drawn) = (0usize, 0usize);
    for y in (0..height / BLOCK * BLOCK).step_by(BLOCK) {
        for x in (0..width / BLOCK * BLOCK).step_by(BLOCK) {
            for (dy, dst) in block.chunks_exact_mut(BLOCK).enumerate() {
                let at = (y + dy) * width + x;
                if let Some(src) = samples.get(at..at + BLOCK) {
                    dst.copy_from_slice(src);
                }
            }
            let (colours, range) = kernels().block_colours(&block, DRAWN_COLOURS);
            if range > FLAT_RANGE_8BIT << scale {
                textured += 1;
                let far_apart = range >= DRAWN_RANGE_8BIT << scale;
                drawn += usize::from(colours <= DRAWN_COLOURS && far_apart);
            }
        }
    }
    textured > 0 && drawn * 64 >= textured * SCREEN_SHARE_64
}

/// The complexity and the least complexity
/// ([`crate::FramePlanInfo::complexity`]) of `frame` as a key frame of screen
/// content: one for each 16x16 samples, plus the luma differences between
/// neighbours, across and down, in 8-bit steps and each at most 16.
pub(crate) fn key_complexity(frame: &SourceFrame) -> (u64, u64) {
    let scale = frame.bit_depth().max_sample().count_ones() - 8;
    match frame.planes() {
        SourcePlanes::Eight([(luma, width), ..]) => luma_contrast(luma, width, scale),
        SourcePlanes::Ten([(luma, width), ..]) => luma_contrast(luma, width, scale),
    }
}

/// [`key_complexity`] of rows of `width` luma samples of `8 + scale` bits.
fn luma_contrast<T: ReconSample>(luma: &[T], width: usize, scale: u32) -> (u64, u64) {
    let contrast = |a: &[T], b: &[T]| -> u64 {
        let pairs = a.iter().zip(b);
        pairs
            .map(|(a, b)| u64::from((a.to_u16().abs_diff(b.to_u16()) >> scale).min(16)))
            .sum()
    };
    let rows = luma.chunks_exact(width);
    let across: u64 = rows.map(|row| contrast(row, &row[1..])).sum();
    let least = (luma.len() / 256) as u64;
    (least + across + contrast(luma, &luma[width..]), least)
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

    fn frame(bit_depth: BitDepth, luma: impl Fn(usize, usize) -> u16) -> SourceFrame {
        let mut config = Config::new(64, 32);
        config.bit_depth = bit_depth;
        config.chroma = PixelFormat::Yuv420;
        let y = (0..64 * 32).map(|i| luma(i % 64, i / 64)).collect();
        let chroma = || vec![128 << (bit_depth.max_sample().count_ones() - 8); 32 * 16];
        SourceFrame::new(&config, 0, [y, chroma(), chroma()]).unwrap()
    }

    #[test]
    fn text_on_a_flat_page_is_screen_content() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let scale = bit_depth.max_sample() / 255;
            let text = frame(bit_depth, |x, y| {
                if (x * 7 + y * 3) % 11 < 3 {
                    20 * scale
                } else {
                    230 * scale
                }
            });
            assert!(is_screen_content(&text), "{bit_depth:?}");
        }
    }

    #[test]
    fn camera_texture_and_flat_frames_are_not() {
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        assert!(!is_screen_content(&noise));
        assert!(!is_screen_content(&frame(BitDepth::Ten, |_, _| 512)));
        for (bit_depth, scale) in [(BitDepth::Eight, 1), (BitDepth::Ten, 4)] {
            let stretched = frame(bit_depth, |x, y| {
                (((x + 3 * y) % 7) as u16 * 2 + 100) * scale
            });
            assert!(!is_screen_content(&stretched), "{bit_depth:?}");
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
        let text = frame(BitDepth::Ten, |x, y| {
            if (x * 7 + y * 3) % 11 < 3 { 80 } else { 920 }
        });
        let seq = encoded_sequence(text.clone(), lossy, &[]);
        assert!(seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 2);
        let seq = encoded_sequence(text.clone(), lossy, &[("fsc", "0"), ("intrabc_drl", "0")]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(text.clone(), lossy, &[("screen_detect", "0")]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(text, lossless, &[]);
        assert!(seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 2);
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        let seq = encoded_sequence(noise.clone(), lossy, &[]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise.clone(), lossless, &[]);
        assert!(!seq.transform_quant_entropy.enable_fsc);
        assert_eq!(seq.inter.seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise, lossy, &[("fsc", "1")]);
        assert!(seq.transform_quant_entropy.enable_fsc);
    }

    /// At p0, auto-detected screen content clears `enable_extended_sdp` in the
    /// sequence header while natural content keeps it enabled.
    #[test]
    fn p0_screen_detection_clears_extended_sdp() {
        let lossy = RateControlMode::ConstantQp { qp: 120 };
        let text = frame(BitDepth::Eight, |x, y| {
            if (x * 7 + y * 3) % 11 < 3 { 20 } else { 230 }
        });
        let seq = encoded_sequence_at(text, 0, lossy, &[]);
        assert!(!seq.partition.enable_extended_sdp);
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        let seq = encoded_sequence_at(noise, 0, lossy, &[]);
        assert!(seq.partition.enable_extended_sdp);
    }

    #[test]
    fn coarse_8x8_packs_4bit_quadrants_without_overlap() {
        let p = Plane::build(16, 16, 0, |y, row| {
            for (x, dst) in row.iter_mut().enumerate() {
                *dst = match (x < 4, y < 4) {
                    (true, true) => 255,
                    (false, true) => 200,
                    _ => 0,
                };
            }
        });
        let h = compute_coarse_8x8(&p, 9).get(0, 0).unwrap();
        assert_ne!(h & (1 << 20), 0);
        assert_eq!(h & 0xF, 8);
        assert_eq!((h >> 4) & 0xF, 6);
        assert_eq!((h >> 8) & 0xF, 0);
    }
}
