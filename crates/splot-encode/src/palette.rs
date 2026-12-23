// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma palette search: the most frequent values of a leaf, refined by one
//! k-means step, and the color map of a palette leaf.

use crate::encoder_syntax::{LeafBlock, PALETTE_COLORS, Palette, TileSamples};
use crate::kernels::kernels;
use crate::mode_decision::leaf_rect;
use crate::tile_writer::Result;
use splot_recon::BitDepth;

/// Buffers reused across palette leaves.
#[derive(Default)]
pub(crate) struct PaletteSearch {
    block: Vec<u16>,
    sorted: Vec<u16>,
    runs: Vec<(u32, u16)>,
    map: Vec<u8>,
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

    /// Reads the luma source of `leaf` and counts its values; returns the
    /// number of distinct values (falling back to 8-MSB distinct count when
    /// high-bit-depth anti-aliasing exceeds 64 exact levels).
    pub(crate) fn count_for_depth(
        &mut self,
        samples: &TileSamples,
        leaf: &LeafBlock,
        bit_depth: BitDepth,
    ) -> Result<usize> {
        let exact = self.count(samples, leaf)?;
        let shift = u32::from(bit_depth.bits()).saturating_sub(8);
        if shift == 0 || exact <= 64 {
            return Ok(exact);
        }
        let mut prev = u16::MAX;
        let mut distinct = 0usize;
        for &v in &self.sorted {
            let coarse = v >> shift;
            if coarse != prev {
                prev = coarse;
                distinct += 1;
                if distinct > 64 {
                    return Ok(exact);
                }
            }
        }
        Ok(distinct.max(2))
    }

    /// Reads the luma source of `leaf` and counts its values; returns the
    /// number of distinct values.
    pub(crate) fn count(&mut self, samples: &TileSamples, leaf: &LeafBlock) -> Result<usize> {
        samples.luma_values(leaf_rect(leaf)?, &mut self.block)?;
        self.sorted.clone_from(&self.block);
        self.sorted.sort_unstable();
        self.runs.clear();
        for &value in &self.sorted {
            match self.runs.last_mut() {
                Some((count, last)) if *last == value => *count += 1,
                _ => self.runs.push((1, value)),
            }
        }
        self.runs
            .sort_unstable_by_key(|&(count, value)| (core::cmp::Reverse(count), value));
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
        let mut colors = [0u16; PALETTE_COLORS];
        let (min_v, max_v) = (
            self.sorted.first().copied().unwrap_or(0),
            self.sorted.last().copied().unwrap_or(0),
        );
        let min_gap = ((max_v - min_v) / (size as u16 * 3)).max(2);
        let mut picked = 0usize;
        for &(_, value) in &self.runs {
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
            for &(_, value) in &self.runs {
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
        if self.runs.len() == size {
            return Some(palette(colors, size));
        }
        self.map.resize(self.block.len(), 0);
        for _ in 0..4 {
            let prev = colors;
            kernels().nearest_colours(&self.block, &colors[..size], &mut self.map);
            let mut sums = [(0u64, 0u64, 0u64); PALETTE_COLORS];
            for (&sample, &index) in self.block.iter().zip(&self.map) {
                let seed = colors[usize::from(index)];
                let sum = &mut sums[usize::from(index)];
                *sum = (
                    sum.0 + u64::from(sample),
                    sum.1 + 1,
                    sum.2 + u64::from(sample == seed),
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
        kernels().nearest_colours(&self.block, &colors[..size], &mut self.map);
        let mut counts = [0u64; PALETTE_COLORS];
        for &index in &self.map {
            counts[usize::from(index)] += 1;
        }
        let mut kept = 0;
        for index in 0..size {
            if counts[index] > 0 && (kept == 0 || colors[index] != colors[kept - 1]) {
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
        samples: &TileSamples,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> Result<&[u8]> {
        samples.luma_values(leaf_rect(leaf)?, &mut self.block)?;
        self.map.resize(self.block.len(), 0);
        kernels().nearest_colours(&self.block, palette.colors(), &mut self.map);
        Ok(&self.map)
    }

    /// The sum of absolute differences between the leaf [`Self::count`] read
    /// and the colors of `palette` nearest its samples.
    pub(crate) fn sad(&mut self, palette: &Palette) -> u64 {
        let colors = palette.colors();
        self.map.resize(self.block.len(), 0);
        kernels().nearest_colours(&self.block, colors, &mut self.map);
        let nearest = self.map.iter().map(|&index| colors[usize::from(index)]);
        (self.block.iter().zip(nearest))
            .map(|(sample, color)| u64::from(sample.abs_diff(color)))
            .sum()
    }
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

    #[test]
    fn palette_separates_anti_aliased_shades() {
        let mut search = PaletteSearch::default();
        search.sorted.clear();
        search.sorted.extend(core::iter::repeat_n(40u16, 30));
        search.sorted.extend(core::iter::repeat_n(120u16, 20));
        search.sorted.extend(core::iter::repeat_n(239u16, 40));
        search.sorted.extend(core::iter::repeat_n(240u16, 500));
        search.block.clone_from(&search.sorted);
        search.runs = vec![(500, 240), (40, 239), (30, 40), (20, 120)];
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
        let mut search = PaletteSearch {
            runs: vec![
                (4, 63),
                (3, 59),
                (2, 20),
                (2, 38),
                (2, 41),
                (2, 60),
                (1, 24),
            ],
            ..PaletteSearch::default()
        };
        for &(count, value) in &search.runs {
            search
                .block
                .extend(core::iter::repeat_n(value, count as usize));
        }
        search.sorted.clone_from(&search.block);
        search.sorted.sort_unstable();
        let pal = search.palette(3).unwrap();
        assert_eq!(pal.colors(), &[32, 61], "54 has no nearest sample");
    }
}
