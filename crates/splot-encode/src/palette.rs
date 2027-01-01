// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma palette search: the most frequent values of a leaf, refined by one
//! k-means step, and the color map of a palette leaf.

use crate::encoder_syntax::{
    IntraTileSyntax, LeafBlock, LumaRect, PALETTE_COLORS, Palette, Samples,
};
use crate::kernels::kernels;
use crate::mode_decision::leaf_rect;
use crate::rd::{Bits, Lambda, RdCost};
use crate::tile_writer::Result;
use splot_decode::codec_shared::residual::pipeline::palette_color_index_context;
use splot_recon::BitDepth;

/// Buffers reused across palette leaves.
#[derive(Default)]
pub(crate) struct PaletteSearch {
    block: Vec<u16>,
    /// How often each value of `runs` occurs in `block`, by value.
    counts: Vec<u32>,
    runs: Vec<(u32, u16)>,
    map: Vec<u8>,
    ranked: bool,
}

impl PaletteSearch {
    /// Palette sizes worth RD-testing for a leaf with `distinct` unique
    /// source luma values.
    pub(crate) fn trial_sizes(distinct: usize) -> &'static [usize] {
        const SMALL: [usize; 7] = [8, 7, 6, 5, 4, 3, 2];
        const MED: [usize; 4] = [8, 6, 4, 2];
        if !(2..=64).contains(&distinct) {
            return &[];
        }
        if distinct <= 16 {
            return &SMALL;
        }
        &MED
    }

    /// All AV2 § 5.20.8.1 palette sizes `2..=8` for leaves up to 128 distinct
    /// source luma values when `palette_rdo` is enabled.
    pub(crate) fn trial_sizes_rdo(distinct: usize) -> &'static [usize] {
        const ALL: [usize; 7] = [8, 7, 6, 5, 4, 3, 2];
        if (2..=128).contains(&distinct) {
            &ALL
        } else {
            &[]
        }
    }

    /// Snaps each color of `base` within `tol` to the nearest color in the
    /// § 5.20.8.1 neighbor `PaletteCache` (`cache`), preserving strictly
    /// ascending distinct order; returns `None` when unchanged or fewer than 2
    /// distinct colors remain.
    #[cfg(test)]
    pub(crate) fn cache_snapped(base: &Palette, cache: &[u16], tol: u16) -> Option<Palette> {
        if cache.is_empty() || tol == 0 {
            return None;
        }
        let mut colors = [0u16; PALETTE_COLORS];
        let mut len = 0usize;
        for &value in base.colors() {
            let best = cache
                .iter()
                .copied()
                .map(|cached| (value.abs_diff(cached), cached))
                .min();
            colors[len] = match best {
                Some((dist, cached)) if dist <= tol => cached,
                _ => value,
            };
            len += 1;
        }
        let snapped = unique_sorted_palette(colors, len)?;
        (snapped != *base).then_some(snapped)
    }

    /// Reads the luma source of `leaf` and counts its values; returns the
    /// number of distinct values (falling back to 8-MSB distinct count when
    /// high-bit-depth anti-aliasing exceeds 64 exact levels).
    pub(crate) fn count_for_depth(
        &mut self,
        samples: &Samples,
        leaf: &LeafBlock,
        bit_depth: BitDepth,
    ) -> Result<usize> {
        self.count_for_depth_limit(samples, leaf, bit_depth, 64)
    }

    /// [`Self::count_for_depth`] with a custom distinct-value cap `limit`.
    pub(crate) fn count_for_depth_limit(
        &mut self,
        samples: &Samples,
        leaf: &LeafBlock,
        bit_depth: BitDepth,
        limit: usize,
    ) -> Result<usize> {
        let coarse_limit = (bit_depth == BitDepth::Ten).then_some(limit);
        self.count_luma(samples, leaf_rect(leaf)?, coarse_limit)
    }

    /// [`Self::count_for_depth`] of the luma rectangle `rect`.
    pub(crate) fn count_rect(&mut self, samples: &Samples, rect: LumaRect) -> Result<usize> {
        self.count_luma(samples, rect, None)
    }

    fn count_luma(
        &mut self,
        samples: &Samples,
        rect: LumaRect,
        coarse_limit: Option<usize>,
    ) -> Result<usize> {
        samples.luma_values(rect, &mut self.block)?;
        for (_, value) in self.runs.drain(..) {
            self.counts[usize::from(value)] = 0;
        }
        self.counts
            .resize(usize::from(BitDepth::Ten.max_sample()) + 1, 0);
        self.ranked = false;
        Ok(
            crate::kernels::encode_simd!(Some(samples.backend()), simd => {
                crate::kernels::colour_runs(simd, &self.block, &mut self.counts, &mut self.runs, coarse_limit)
            }),
        )
    }

    /// The palette of at most `size` colors of the leaf [`Self::count`]
    /// read: its `size` most frequent values, each moved to the mean of the
    /// samples nearest it unless it holds at least half of them; `None` for
    /// fewer than two colors.
    pub(crate) fn palette(&mut self, size: usize) -> Option<Palette> {
        let size = size.min(PALETTE_COLORS).min(self.runs.len());
        if size < 2 {
            return None;
        }
        let runs = self.values();
        let mut colors = [0u16; PALETTE_COLORS];
        let values = || runs.iter().map(|&(_, value)| value);
        let (min_v, max_v) = (values().min()?, values().max()?);
        let min_gap = ((max_v - min_v) / (size as u16 * 3)).max(2);
        let mut picked = 0usize;
        for &(_, value) in runs {
            if colors[..picked]
                .iter()
                .all(|&c| c.abs_diff(value) >= min_gap)
            {
                colors[picked] = value;
                picked += 1;
                if picked == size {
                    break;
                }
            }
        }
        if picked < size {
            for &(_, value) in runs {
                if !colors[..picked].contains(&value) {
                    colors[picked] = value;
                    picked += 1;
                    if picked == size {
                        break;
                    }
                }
            }
        }
        crate::sort_small(&mut colors[..size]);
        if runs.len() == size {
            return Some(palette(colors, size));
        }
        kmeans_refine(runs, colors, size)
    }

    /// Generates pure-MSE and greedy `PaletteCache`-snapped palette candidates
    /// using bit-depth-scaled deterministic k-means++ seeding and weighted
    /// cache reuse (`Delta_D < lambda * Delta_R_cache`).
    #[inline(never)]
    pub(crate) fn palette_with_cache(
        &mut self,
        size: usize,
        cache: &[u16],
        lambda: Lambda,
        bd: BitDepth,
    ) -> Vec<Palette> {
        let peak = self.palette(size);
        let size = size.min(PALETTE_COLORS).min(self.runs.len());
        if size < 2 {
            return peak.into_iter().collect();
        }
        let runs = self.values();
        let mut bases = Vec::with_capacity(4);
        if let Some(p) = peak {
            bases.push(p);
        }
        if runs.len() > size {
            let mut centers = [0u16; PALETTE_COLORS];
            centers[0] = runs[0].1;
            for k in 1..size {
                let next = runs
                    .iter()
                    .max_by_key(|&&(count, val)| {
                        let dist = u128::from(nearest(&centers[..k], val).1);
                        u128::from(count) * dist * dist
                    })
                    .map_or(runs[0].1, |&(_, v)| v);
                centers[k] = next;
            }
            crate::sort_small(&mut centers[..size]);
            if let Some(kmpp) = kmeans_refine(runs, centers, size)
                && !bases.contains(&kmpp)
            {
                bases.push(kmpp);
            }
        }
        if !cache.is_empty() && !bases.is_empty() {
            let saved_bits = u32::from(bd.bits()).saturating_sub(1);
            let rate_q24 =
                i128::from(lambda.sse_per_bit_q16()) * i128::from(Bits::whole(saved_bits).0);
            let base_count = bases.len();
            for b_idx in 0..base_count {
                let base = bases[b_idx];
                let colors = base.colors();
                let mut snapped = base.colors;
                let mut taken = [false; PALETTE_COLORS * 2];
                for (k, &orig) in colors.iter().enumerate() {
                    let mut best: Option<(i128, usize, u16)> = None;
                    for (m, &cached) in cache.iter().take(taken.len()).enumerate() {
                        if taken[m] {
                            continue;
                        }
                        if cached == orig {
                            best = Some((i128::MIN / 2, m, cached));
                            break;
                        }
                        let mut delta_d = 0i128;
                        for &(count, sample) in runs {
                            if nearest(colors, sample).0 == k {
                                let d_new = i128::from(sample) - i128::from(cached);
                                let d_old = i128::from(sample) - i128::from(orig);
                                delta_d += i128::from(count) * (d_new * d_new - d_old * d_old);
                            }
                        }
                        if (delta_d << (16 + Bits::FRAC_BITS)) < rate_q24
                            && best.is_none_or(|(bd, ..)| delta_d < bd)
                        {
                            best = Some((delta_d, m, cached));
                        }
                    }
                    if let Some((_, m, cached)) = best {
                        taken[m] = true;
                        snapped[k] = cached;
                    }
                }
                if let Some(unique) = unique_sorted_palette(snapped, colors.len())
                    && !bases.contains(&unique)
                {
                    bases.push(unique);
                }
            }
        }
        bases
    }

    /// 2-pass RD index-map optimization over allowed `palette_direction` scans
    /// (sample-level context snap then `identity_row_y in {1, 2}` line snap),
    /// clamping outside `onscreen` (§ 5.20.8.4) into `self.map`.
    #[cfg(test)]
    pub(crate) fn map_rd(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
    ) -> Result<(Vec<u8>, Bits)> {
        let (map, rate) = self.map_rd_into(leaf, palette, syntax, lambda)?;
        Ok((map.to_vec(), rate))
    }

    /// 2-pass RD index-map optimization stored into `self.map`.
    #[inline(never)]
    pub(crate) fn map_rd_into(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
        syntax: &mut IntraTileSyntax,
        lambda: Lambda,
    ) -> Result<(&[u8], Bits)> {
        let rect = leaf_rect(leaf)?;
        let (_, _, w, h) = rect;
        let (cols, rows) = syntax.palette_onscreen(leaf)?;
        syntax.samples.luma_values(rect, &mut self.block)?;
        self.map_counted(syntax.samples.backend(), palette);
        let size = palette.colors().len();
        let colors = palette.colors();
        let idx_costs = syntax.palette_index_costs(size)?;
        let row_costs = syntax.palette_row_flag_costs()?;
        let sse_q16 = i128::from(lambda.sse_per_bit_q16());
        let orientations: &[bool] = if w < 64 && h < 64 {
            &[false, true]
        } else {
            &[false]
        };
        let mut score_map = |work: &mut [u8]| -> Result<(u128, Bits)> {
            for row in work.chunks_exact_mut(w).take(rows) {
                let last = row[cols - 1];
                row[cols..].fill(last);
            }
            let (coded, past) = work.split_at_mut(rows * w);
            for row in past.chunks_exact_mut(w) {
                row.copy_from_slice(&coded[(rows - 1) * w..]);
            }
            let mut dist = 0u64;
            for r in 0..rows {
                for c in 0..cols {
                    let s = self.block[r * w + c];
                    let rec = colors[usize::from(work[r * w + c])];
                    dist += u64::from(s.abs_diff(rec)).pow(2);
                }
            }
            let rate = syntax.palette_rate_cached(
                (leaf.row4(), leaf.col4()),
                palette,
                work,
                (w, h),
                (cols, rows),
            )?;
            let cost = RdCost {
                distortion: dist,
                rate,
            }
            .cost(lambda);
            Ok((cost, rate))
        };
        let mut base_work = self.map[..w * h].to_vec();
        let (base_cost, base_rate) = score_map(&mut base_work)?;
        let mut best = (base_cost, base_work, base_rate);
        for &transposed in orientations {
            let mut work = vec![0u8; w * h];
            work.copy_from_slice(&self.map);
            let (outer, inner) = if transposed {
                (cols, rows)
            } else {
                (rows, cols)
            };
            let coord =
                |i: usize, j: usize| -> (usize, usize) { if transposed { (j, i) } else { (i, j) } };
            for i in 0..outer {
                for j in 0..inner {
                    let (r, c) = coord(i, j);
                    if r == 0 && c == 0 {
                        continue;
                    }
                    let Ok((ctx, order)) = palette_color_index_context(&work, w, r, c) else {
                        continue;
                    };
                    let idx0 = work[r * w + c];
                    let Some(sym0) = order[..size].iter().position(|&v| v == idx0) else {
                        continue;
                    };
                    let src = i128::from(self.block[r * w + c]);
                    let d0 = {
                        let diff = src - i128::from(colors[usize::from(idx0)]);
                        diff * diff
                    };
                    let c0 = idx_costs[ctx][sym0];
                    let mut alts = [order[0]; 3];
                    let mut n_alt = 1usize;
                    if r > 0 {
                        alts[n_alt] = work[(r - 1) * w + c];
                        n_alt += 1;
                    }
                    if c > 0 {
                        alts[n_alt] = work[r * w + c - 1];
                        n_alt += 1;
                    }
                    let mut best_alt: Option<(i128, u8)> = None;
                    for &alt in &alts[..n_alt] {
                        if alt == idx0 || usize::from(alt) >= size {
                            continue;
                        }
                        let Some(sym1) = order[..size].iter().position(|&v| v == alt) else {
                            continue;
                        };
                        let d1 = {
                            let diff = src - i128::from(colors[usize::from(alt)]);
                            diff * diff
                        };
                        let delta_r = i128::from(idx_costs[ctx][sym1].0) - i128::from(c0.0);
                        let delta_j = ((d1 - d0) << (16 + Bits::FRAC_BITS)) + sse_q16 * delta_r;
                        if delta_j < 0 && best_alt.is_none_or(|(bj, _)| delta_j < bj) {
                            best_alt = Some((delta_j, alt));
                        }
                    }
                    if let Some((_, alt)) = best_alt {
                        work[r * w + c] = alt;
                    }
                }
            }

            let mut prev_flag = 3usize;
            for i in 0..outer {
                let mut cur_d = 0i128;
                let mut cur_bits = 0i128;
                for j in 0..inner {
                    let (r, c) = coord(i, j);
                    let src = i128::from(self.block[r * w + c]);
                    let idx = usize::from(work[r * w + c]);
                    let diff = src - i128::from(colors[idx]);
                    cur_d += diff * diff;
                    if r == 0 && c == 0 {
                        cur_bits += i128::from(Bits::whole(size.ilog2().max(1)).0);
                    } else if let Ok((ctx, order)) = palette_color_index_context(&work, w, r, c)
                        && let Some(sym) = order[..size].iter().position(|&v| usize::from(v) == idx)
                    {
                        cur_bits += i128::from(idx_costs[ctx][sym].0);
                    }
                }
                let mut cur_flag = 0usize;
                let mut best_line_j = (cur_d << (16 + Bits::FRAC_BITS))
                    + sse_q16 * (cur_bits + i128::from(row_costs[prev_flag][0].0));
                if i > 0 {
                    let mut copy_d = 0i128;
                    for j in 0..inner {
                        let (r, c) = coord(i, j);
                        let (pr, pc) = coord(i - 1, j);
                        let src = i128::from(self.block[r * w + c]);
                        let diff = src - i128::from(colors[usize::from(work[pr * w + pc])]);
                        copy_d += diff * diff;
                    }
                    let copy_j = (copy_d << (16 + Bits::FRAC_BITS))
                        + sse_q16 * i128::from(row_costs[prev_flag][2].0);
                    if copy_j < best_line_j {
                        best_line_j = copy_j;
                        cur_flag = 2;
                    }
                }
                let mut best_fill = None;
                if inner > 1 {
                    let (r0, c0) = coord(i, 0);
                    for m in 0..size {
                        let mut fill_d = 0i128;
                        for j in 0..inner {
                            let (r, c) = coord(i, j);
                            let src = i128::from(self.block[r * w + c]);
                            let diff = src - i128::from(colors[m]);
                            fill_d += diff * diff;
                        }
                        let sym_bits = if r0 == 0 && c0 == 0 {
                            i128::from(Bits::whole(size.ilog2().max(1)).0)
                        } else if let Ok((ctx, order)) =
                            palette_color_index_context(&work, w, r0, c0)
                            && let Some(sym) =
                                order[..size].iter().position(|&v| usize::from(v) == m)
                        {
                            i128::from(idx_costs[ctx][sym].0)
                        } else {
                            continue;
                        };
                        let fill_j = (fill_d << (16 + Bits::FRAC_BITS))
                            + sse_q16 * (sym_bits + i128::from(row_costs[prev_flag][1].0));
                        if fill_j < best_line_j {
                            best_line_j = fill_j;
                            best_fill = Some(m as u8);
                        }
                    }
                }
                if let Some(fill_idx) = best_fill {
                    cur_flag = 1;
                    for j in 0..inner {
                        let (r, c) = coord(i, j);
                        work[r * w + c] = fill_idx;
                    }
                } else if cur_flag == 2 {
                    for j in 0..inner {
                        let (r, c) = coord(i, j);
                        let (pr, pc) = coord(i - 1, j);
                        work[r * w + c] = work[pr * w + pc];
                    }
                }
                prev_flag = cur_flag;
            }

            let (cost, rate) = score_map(&mut work)?;
            if cost < best.0 {
                best = (cost, work, rate);
            }
        }
        let (_, win_map, win_rate) = best;
        self.map.clear();
        self.map.extend_from_slice(&win_map);
        Ok((&self.map, win_rate))
    }

    /// The color map of `palette` over the luma source of `leaf`: the
    /// nearest color of each sample.
    pub(crate) fn map(
        &mut self,
        samples: &Samples,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> Result<&[u8]> {
        samples.luma_values(leaf_rect(leaf)?, &mut self.block)?;
        Ok(self.map_counted(samples.backend(), palette))
    }

    /// The color map of `palette` over the block that [`Self::count`] read.
    pub(crate) fn map_counted(
        &mut self,
        backend: splot_core::simd::SimdBackend,
        palette: &Palette,
    ) -> &[u8] {
        self.map.resize(self.block.len(), 0);
        kernels().nearest_colours(backend, &self.block, palette.colors(), &mut self.map);
        &self.map
    }

    /// Color frequencies in descending order. Skip ranking when there
    /// are too many colors to try a palette.
    pub(crate) fn values(&mut self) -> &[(u32, u16)] {
        if !self.ranked {
            for (count, value) in &mut self.runs {
                *count = self.counts[usize::from(*value)];
            }
            self.runs
                .sort_unstable_by_key(|&(count, value)| (core::cmp::Reverse(count), value));
            self.ranked = true;
        }
        &self.runs
    }

    /// The sum of absolute differences between the block that [`Self::count`]
    /// read and the colors of `palette` nearest its samples.
    pub(crate) fn sad(&mut self, palette: &Palette) -> u64 {
        let distance = |value| u64::from(nearest(palette.colors(), value).1);
        let values = self.values().iter();
        values
            .map(|&(count, value)| u64::from(count) * distance(value))
            .sum()
    }
}

/// The index of the color of `colors` nearest `value`, the lower one of two,
/// and its distance.
pub(crate) fn nearest(colors: &[u16], value: u16) -> (usize, u16) {
    let mut best = (0, u16::MAX);
    for (index, color) in colors.iter().enumerate() {
        let distance = color.abs_diff(value);
        if distance < best.1 {
            best = (index, distance);
        }
    }
    best
}

fn kmeans_refine(
    runs: &[(u32, u16)],
    mut colors: [u16; PALETTE_COLORS],
    size: usize,
) -> Option<Palette> {
    for _ in 0..4 {
        let prev = colors;
        let mut sums = [(0u64, 0u64, 0u64); PALETTE_COLORS];
        for &(count, value) in runs {
            let (index, distance) = nearest(&colors[..size], value);
            let count = u64::from(count);
            let sum = &mut sums[index];
            *sum = (
                sum.0 + count * u64::from(value),
                sum.1 + count,
                sum.2 + if distance == 0 { count } else { 0 },
            );
        }
        for (color, (sum, count, exact)) in colors.iter_mut().zip(sums) {
            if count > 0 && exact * 2 < count {
                *color = ((sum + count / 2) / count) as u16;
            }
        }
        crate::sort_small(&mut colors[..size]);
        if colors[..size] == prev[..size] {
            break;
        }
    }
    let mut used = [false; PALETTE_COLORS];
    for &(_, value) in runs {
        used[nearest(&colors[..size], value).0] = true;
    }
    let mut kept = 0;
    for index in 0..size {
        if used[index] && (kept == 0 || colors[index] != colors[kept - 1]) {
            colors[kept] = colors[index];
            kept += 1;
        }
    }
    colors[kept..].fill(0);
    (kept >= 2).then(|| palette(colors, kept))
}

fn unique_sorted_palette(mut colors: [u16; PALETTE_COLORS], len: usize) -> Option<Palette> {
    let len = len.min(PALETTE_COLORS);
    crate::sort_small(&mut colors[..len]);
    let mut unique = [0u16; PALETTE_COLORS];
    let mut ulen = 0usize;
    for &c in &colors[..len] {
        if ulen == 0 || c != unique[ulen - 1] {
            unique[ulen] = c;
            ulen += 1;
        }
    }
    (ulen >= 2).then(|| palette(unique, ulen))
}

fn palette(colors: [u16; PALETTE_COLORS], size: usize) -> Palette {
    Palette {
        size: size as u8,
        colors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn histogram(groups: &[(u32, u16)]) -> PaletteSearch {
        let mut luma = Vec::new();
        for &(count, value) in groups {
            luma.extend(core::iter::repeat_n(value, count as usize));
        }
        let n = luma.len();
        luma.resize(640 * 16, 0);
        let samples = Samples::with_luma(&luma, 640, BitDepth::Ten);
        let mut search = PaletteSearch::default();
        assert_eq!(
            search.count_rect(&samples, (0, 0, n, 1)).unwrap(),
            groups.len()
        );
        assert_eq!(search.values(), groups);
        search
    }

    #[test]
    fn palette_separates_anti_aliased_shades() {
        let mut search = histogram(&[(500, 240), (40, 239), (30, 40), (20, 120)]);
        let pal = search.palette(3).unwrap();
        let colors = pal.colors();
        assert_eq!(colors.len(), 3);
        assert!(
            colors.iter().any(|&c| c < 80),
            "missing dark shade: {colors:?}"
        );
        assert!(
            colors.iter().any(|&c| (80..=160).contains(&c)),
            "missing mid shade: {colors:?}"
        );
        assert!(
            colors.iter().any(|&c| c > 200),
            "missing bright shade: {colors:?}"
        );
    }

    #[test]
    fn palette_prunes_empty_clusters() {
        let mut search = histogram(&[
            (4, 63),
            (3, 59),
            (2, 20),
            (2, 38),
            (2, 41),
            (2, 60),
            (1, 24),
        ]);
        let pal = search.palette(3).unwrap();
        assert_eq!(pal.colors(), &[32, 61], "54 has no nearest sample");
    }

    #[test]
    fn cache_snapped_snaps_within_tolerance_and_deduplicates() {
        let base = palette([22, 102, 238, 0, 0, 0, 0, 0], 3);
        let cache = [20u16, 100, 240];
        let snapped = PaletteSearch::cache_snapped(&base, &cache, 4).unwrap();
        assert_eq!(snapped.colors(), &[20, 100, 240]);
        assert_eq!(PaletteSearch::cache_snapped(&snapped, &cache, 4), None);
        assert_eq!(PaletteSearch::cache_snapped(&base, &[200], 4), None);
        let collapsed = palette([99, 101, 0, 0, 0, 0, 0, 0], 2);
        assert_eq!(PaletteSearch::cache_snapped(&collapsed, &[100], 4), None);
    }

    #[test]
    fn trial_sizes_rdo_covers_all_sizes_up_to_128() {
        assert_eq!(PaletteSearch::trial_sizes_rdo(1), &[]);
        assert_eq!(PaletteSearch::trial_sizes_rdo(25), &[8, 7, 6, 5, 4, 3, 2]);
        assert_eq!(PaletteSearch::trial_sizes_rdo(128), &[8, 7, 6, 5, 4, 3, 2]);
        assert_eq!(PaletteSearch::trial_sizes_rdo(129), &[]);
    }

    fn palette_rdo_packet(bit_depth: BitDepth, threads: usize) -> Vec<u8> {
        use crate::{Config, Encoder, PixelFormat, Preset, RateControlMode, SourceFrame};
        let (width, height, scale) = (128usize, 64usize, bit_depth.max_sample() / 255);
        let mut luma = vec![240 * scale; width * height];
        for row in 0..height {
            for col in 0..width {
                let jitter = u16::from(col >= 64) * 2;
                let shade = match (row % 8, col % 8) {
                    (0 | 7, _) | (_, 0 | 7) => 32 + jitter,
                    (2..=5, 2..=5) => 118 + jitter,
                    (1, _) => 176 + jitter,
                    _ => 240 - jitter,
                };
                luma[row * width + col] = shade * scale;
            }
        }
        let uv = vec![128 * scale; (width / 2) * (height / 2)];
        let mut config = Config::new(width as u32, height as u32);
        config.bit_depth = bit_depth;
        config.chroma = PixelFormat::Yuv420;
        config.preset = Preset::new(6).unwrap();
        config.threads = threads.into();
        config.rate_control = RateControlMode::ConstantQp { qp: 80 };
        config.content_class = crate::ContentClass::Natural;
        config.preset_overrides = [("palette", "1"), ("palette_rdo", "1")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let frame = SourceFrame::new(&config, 0, [luma, uv.clone(), uv]).unwrap();
        let mut enc = Encoder::new(config).unwrap();
        enc.send_frame(frame).unwrap();
        enc.flush().unwrap();
        enc.receive_packet().unwrap().unwrap().data
    }

    #[test]
    fn palette_rdo_round_trip() {
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let one = palette_rdo_packet(bd, 1);
            assert_eq!(one, palette_rdo_packet(bd, 2), "{bd:?} thread determinism");
            let dec = crate::test_support::decode(&one);
            let bps = if bd == BitDepth::Eight { 1 } else { 2 };
            assert_eq!(dec.len(), 128 * 64 * 3 / 2 * bps, "{bd:?}");
        }
    }

    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_palette_rdo_frames_like_splot() {
        let avmdec = crate::test_support::required_avm_decoder();
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let units = palette_rdo_packet(bd, 1);
            let splot = crate::test_support::decode(&units);
            let avm =
                crate::test_support::avm_decode(&avmdec, &[units], (128, 64), bd, "palette-rdo");
            crate::test_support::assert_same_samples(&avm, &splot, "palette-rdo");
        }
    }

    #[test]
    fn palette_with_cache_snaps_within_rd_budget() {
        let mut search = histogram(&[(200, 22), (200, 102), (200, 238)]);
        let lambda = Lambda::from_qindex(180, BitDepth::Eight).unwrap();
        let cands = search.palette_with_cache(3, &[20, 100, 240], lambda, BitDepth::Eight);
        assert!(
            cands.iter().any(|p| p.colors() == [20, 100, 240]),
            "expected RD cache-snapped candidate in {cands:?}"
        );
    }

    fn syntax_64x64(luma: Vec<u16>, qindex: u32) -> crate::encoder_syntax::IntraTileSyntax {
        use crate::encoder_syntax::IntraTileSyntax;
        use crate::headers::{
            EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
            build_encoder_sequence_header, build_key_frame_header,
        };
        use crate::padded_source::Source;
        use crate::test_support::refs_for;
        use crate::{Config, PixelFormat, SourceFrame};
        use splot_core::headers::frame::TxMode;
        use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags::default(),
        })
        .unwrap();
        let refs = refs_for(&seq);
        let frame = build_key_frame_header(
            &seq,
            qindex,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: TxMode::Select,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &frame, &refs, 0).unwrap();
        let mut cfg = Config::new(64, 64);
        cfg.chroma = PixelFormat::Yuv420;
        let src =
            SourceFrame::new(&cfg, 0, [luma, vec![128; 32 * 32], vec![128; 32 * 32]]).unwrap();
        let padded = Source::new(&src, PixelFormat::Yuv420, 64, 64);
        syntax.samples.set_source(&padded).unwrap();
        syntax
    }

    #[test]
    fn map_rd_reduces_rate_or_rd_cost_over_nearest_map() {
        let mut luma = vec![200u16; 64 * 64];
        for r in 0..64 {
            luma[r * 64 + 7] = 196;
        }
        let mut syntax = syntax_64x64(luma, 140);
        let root = syntax.superblock_root(0, 0);
        let leaf = syntax.leaf(root).unwrap();
        let pal = palette([190, 200, 0, 0, 0, 0, 0, 0], 2);
        let mut search = PaletteSearch::default();
        let lambda = Lambda::from_qindex(140, BitDepth::Eight).unwrap();
        let naive = search.map(&syntax.samples, &leaf, &pal).unwrap().to_vec();
        let naive_rate = syntax
            .palette_rate_cached((0, 0), &pal, &naive, (64, 64), (64, 64))
            .unwrap();
        let (rd_map, rd_rate) = search.map_rd(&leaf, &pal, &mut syntax, lambda).unwrap();
        assert!(rd_rate <= naive_rate, "{rd_rate:?} vs {naive_rate:?}");
        assert!(
            rd_map.iter().all(|&x| x == 1),
            "constant line should collapse"
        );
    }

    fn palette_rdo_400_packet(threads: usize) -> Vec<u8> {
        use crate::{Config, Encoder, PixelFormat, Preset, RateControlMode, SourceFrame};
        let (width, height) = (76usize, 70usize);
        let mut luma = vec![240u16; width * height];
        for row in 0..height {
            for col in 0..width {
                let jitter = u16::from(col >= 38);
                luma[row * width + col] = if (row + col) % 5 == 0 {
                    32 + jitter
                } else {
                    240 - jitter
                };
            }
        }
        let mut config = Config::new(width as u32, height as u32);
        config.bit_depth = BitDepth::Eight;
        config.chroma = PixelFormat::Monochrome;
        config.preset = Preset::new(6).unwrap();
        config.threads = threads.into();
        config.rate_control = RateControlMode::ConstantQp { qp: 140 };
        config.content_class = crate::ContentClass::Natural;
        config.preset_overrides = [("palette", "1"), ("palette_rdo", "1")]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        let frame = SourceFrame::new(&config, 0, [luma, Vec::new(), Vec::new()]).unwrap();
        let mut enc = Encoder::new(config).unwrap();
        enc.send_frame(frame).unwrap();
        enc.flush().unwrap();
        enc.receive_packet().unwrap().unwrap().data
    }

    #[test]
    fn palette_rdo_400_and_edge_crop_round_trips() {
        let pkt = palette_rdo_400_packet(2);
        assert_eq!(pkt, palette_rdo_400_packet(1), "4:0:0 determinism");
        let dec = crate::test_support::decode(&pkt);
        assert_eq!(dec.len(), 76 * 70);
    }

    #[test]
    fn map_rd_preserves_unsmoothed_baseline_on_alternating_stripes() {
        let pal = palette([100, 101, 0, 0, 0, 0, 0, 0], 2);
        let mut luma = vec![100u16; 64 * 64];
        for r in 0..64 {
            for c in 0..64 {
                luma[r * 64 + c] = if ((r ^ c) & 1) == 0 { 100 } else { 101 };
            }
        }
        let mut syntax = syntax_64x64(luma, 1);
        let root = syntax.superblock_root(0, 0);
        let leaf = syntax.leaf(root).unwrap();
        let mut search = PaletteSearch::default();
        let lambda = Lambda::from_qindex(1, BitDepth::Eight).unwrap();
        let expected = search.map(&syntax.samples, &leaf, &pal).unwrap().to_vec();
        let (map, _) = search.map_rd(&leaf, &pal, &mut syntax, lambda).unwrap();
        assert_eq!(map, expected.as_slice());
    }

    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_palette_rdo_400_and_edge_crop_like_splot() {
        let avmdec = crate::test_support::required_avm_decoder();
        let pkt = palette_rdo_400_packet(1);
        let splot = crate::test_support::decode(&pkt);
        let avm = crate::test_support::avm_decode(
            &avmdec,
            &[pkt],
            (76, 70),
            BitDepth::Eight,
            "palette-400",
        );
        crate::test_support::assert_same_samples(&avm, &splot, "palette-400");
    }
}
