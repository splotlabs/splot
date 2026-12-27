// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma palette search: the most frequent values of a leaf, refined by one
//! k-means step, and the color map of a palette leaf.

use crate::encoder_syntax::{LeafBlock, LumaRect, PALETTE_COLORS, Palette, Samples};
use crate::kernels::kernels;
use crate::mode_decision::leaf_rect;
use crate::tile_writer::Result;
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
        colors[..len].sort_unstable();
        let mut unique = [0u16; PALETTE_COLORS];
        let mut ulen = 0usize;
        for &c in &colors[..len] {
            if ulen == 0 || c != unique[ulen - 1] {
                unique[ulen] = c;
                ulen += 1;
            }
        }
        if ulen < 2 {
            return None;
        }
        let snapped = palette(unique, ulen);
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
        let exact = self.count(samples, leaf)?;
        let shift = u32::from(bit_depth.bits()).saturating_sub(8);
        if shift == 0 || exact <= limit {
            return Ok(exact);
        }
        let mut coarse: Vec<u16> = self.runs.iter().map(|(_, value)| value >> shift).collect();
        coarse.sort_unstable();
        coarse.dedup();
        let distinct = coarse.len();
        if distinct > limit {
            return Ok(exact);
        }
        Ok(distinct.max(2))
    }

    /// Reads the luma source of `leaf` and counts its values; returns the
    /// number of distinct values.
    pub(crate) fn count(&mut self, samples: &Samples, leaf: &LeafBlock) -> Result<usize> {
        self.count_rect(samples, leaf_rect(leaf)?)
    }

    /// [`Self::count`] of the luma rectangle `rect`.
    pub(crate) fn count_rect(&mut self, samples: &Samples, rect: LumaRect) -> Result<usize> {
        samples.luma_values(rect, &mut self.block)?;
        for (_, value) in self.runs.drain(..) {
            self.counts[usize::from(value)] = 0;
        }
        self.counts
            .resize(usize::from(BitDepth::Ten.max_sample()) + 1, 0);
        crate::kernels::encode_simd!(Some(samples.backend()), simd => {
            crate::kernels::colour_runs(simd, &self.block, &mut self.counts, &mut self.runs);
        });
        self.ranked = false;
        Ok(self.runs.len())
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
        colors[..size].sort_unstable();
        if runs.len() == size {
            return Some(palette(colors, size));
        }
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
            colors[..size].sort_unstable();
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
}
