// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma palette search: the most frequent values of a leaf, refined by one
//! k-means step, and the color map of a palette leaf.

use crate::encoder_syntax::{LeafBlock, PALETTE_COLORS, Palette};
use crate::intra_frame::PaddedSource;
use crate::kernels::kernels;
use crate::mode_decision::leaf_rect;
use crate::tile_writer::{Result, TileWriterError};
use splot_recon::BitDepth;

/// Buffers reused across palette leaves.
#[derive(Default)]
pub(crate) struct PaletteSearch {
    block: Vec<u16>,
    /// How often each value of `runs` occurs in `block`, by value.
    counts: Vec<u32>,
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
        source: &PaddedSource,
        leaf: &LeafBlock,
        bit_depth: BitDepth,
    ) -> Result<usize> {
        let exact = self.count(source, leaf)?;
        let shift = u32::from(bit_depth.bits()).saturating_sub(8);
        if shift == 0 || exact <= 64 {
            return Ok(exact);
        }
        let mut coarse: Vec<u16> = self.runs.iter().map(|(_, value)| value >> shift).collect();
        coarse.sort_unstable();
        coarse.dedup();
        let distinct = coarse.len();
        if distinct > 64 {
            return Ok(exact);
        }
        Ok(distinct.max(2))
    }

    /// Reads the luma source of `leaf` and counts its values; returns the
    /// number of distinct values.
    pub(crate) fn count(&mut self, source: &PaddedSource, leaf: &LeafBlock) -> Result<usize> {
        self.count_rect(source, leaf_rect(leaf)?)
    }

    /// [`Self::count`] of the luma rectangle `rect`.
    pub(crate) fn count_rect(
        &mut self,
        source: &PaddedSource,
        rect: (usize, usize, usize, usize),
    ) -> Result<usize> {
        self.read(source, rect)?;
        for (_, value) in self.runs.drain(..) {
            self.counts[usize::from(value)] = 0;
        }
        let values = self
            .block
            .iter()
            .max()
            .map_or(0, |&max| usize::from(max) + 1);
        self.counts.resize(values.max(self.counts.len()), 0);
        for &value in &self.block {
            let count = &mut self.counts[usize::from(value)];
            if *count == 0 {
                self.runs.push((0, value));
            }
            *count += 1;
        }
        for (count, value) in &mut self.runs {
            *count = self.counts[usize::from(*value)];
        }
        self.runs
            .sort_unstable_by_key(|&(count, value)| (core::cmp::Reverse(count), value));
        Ok(self.runs.len())
    }

    /// The palette of at most `size` colors of the leaf [`Self::count`]
    /// read: its `size` most frequent values, each moved to the mean of the
    /// samples nearest it unless it holds at least half of them; `None` for
    /// fewer than two colors.
    pub(crate) fn palette(&self, size: usize) -> Option<Palette> {
        let size = size.min(PALETTE_COLORS).min(self.runs.len());
        if size < 2 {
            return None;
        }
        let mut colors = [0u16; PALETTE_COLORS];
        let values = || self.runs.iter().map(|&(_, value)| value);
        let (min_v, max_v) = (values().min()?, values().max()?);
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
        for _ in 0..4 {
            let prev = colors;
            let mut sums = [(0u64, 0u64, 0u64); PALETTE_COLORS];
            for &(count, value) in &self.runs {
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
        for &(_, value) in &self.runs {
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
        source: &PaddedSource,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> Result<&[u8]> {
        self.read(source, leaf_rect(leaf)?)?;
        Ok(self.map_counted(palette))
    }

    /// The color map of `palette` over the block that [`Self::count`] read.
    pub(crate) fn map_counted(&mut self, palette: &Palette) -> &[u8] {
        self.map.resize(self.block.len(), 0);
        kernels().nearest_colours(&self.block, palette.colors(), &mut self.map);
        &self.map
    }

    /// The values of the block that [`Self::count`] read and how often each
    /// occurs, the most frequent first.
    pub(crate) fn values(&self) -> &[(u32, u16)] {
        &self.runs
    }

    /// Copies the luma source of the rectangle into `self.block`.
    fn read(
        &mut self,
        source: &PaddedSource,
        (x, y, w, h): (usize, usize, usize, usize),
    ) -> Result<()> {
        let (luma, stride, ..) = source.luma();
        self.block.clear();
        for row in y..y + h {
            let samples = luma
                .get(row * stride + x..row * stride + x + w)
                .ok_or(TileWriterError::Shape("palette leaf outside the source"))?;
            self.block.extend_from_slice(samples);
        }
        Ok(())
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

    #[test]
    fn palette_separates_anti_aliased_shades() {
        let mut search = PaletteSearch::default();
        search.block.extend(core::iter::repeat_n(40u16, 30));
        search.block.extend(core::iter::repeat_n(120u16, 20));
        search.block.extend(core::iter::repeat_n(239u16, 40));
        search.block.extend(core::iter::repeat_n(240u16, 500));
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
        let pal = search.palette(3).unwrap();
        assert_eq!(pal.colors(), &[32, 61], "54 has no nearest sample");
    }
}
