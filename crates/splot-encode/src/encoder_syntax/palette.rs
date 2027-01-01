// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma palette syntax and color maps of the encoder facade: § 5.20.8.1
//! `palette_mode_info` and § 5.20.8.4 `palette_tokens`.

use crate::rd::coeff_rate::RateSink;
use crate::rd::{Bits, symbol_cost};
use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::ceil_log2;
use splot_core::symbol::Symbol;

use super::{EncoderSyntaxError, IntraMode, IntraModes, IntraTileSyntax, LeafBlock, Result, rule};
use splot_decode::codec_shared::residual::pipeline::palette_color_index_context;
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::general_intra_block::palette_y_mode_allowed;
use splot_decode::codec_shared::tile_payload::intra_joint_modes::{LumaPalette, PALETTE_MAX_SIZE};

/// `PALETTE_COLORS` (§ 3): the most colors of a luma palette.
pub const PALETTE_COLORS: usize = PALETTE_MAX_SIZE;

/// The luma palette of a `DC_PRED` leaf (§ 5.20.8.1).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Palette {
    /// `PaletteSizeY`, `2..=PALETTE_COLORS`.
    pub size: u8,
    /// `palette_colors_y`: the first `size` entries, strictly ascending.
    pub colors: [u16; PALETTE_COLORS],
}

impl Palette {
    /// The colors of the palette.
    #[must_use]
    pub fn colors(&self) -> &[u16] {
        &self.colors[..usize::from(self.size).min(PALETTE_COLORS)]
    }

    /// The decoder's palette, for samples of at most `bits` bits.
    pub(super) fn luma(self, bits: u32) -> Result<LumaPalette> {
        let colors = self.colors();
        if !(2..=PALETTE_COLORS).contains(&usize::from(self.size))
            || colors.windows(2).any(|pair| pair[0] >= pair[1])
            || colors.iter().any(|&color| u32::from(color) >> bits != 0)
        {
            return Err(EncoderSyntaxError::Unsupported("palette colors"));
        }
        Ok(LumaPalette::from_size_symbol(
            Symbol::new(self.size - 2),
            self.colors,
        ))
    }
}

/// The palette and geometry of the planned palette leaf.
#[derive(Clone, Copy)]
pub(super) struct PlannedPalette {
    pub(super) palette: LumaPalette,
    /// Luma `(x, y, width, height)` of the leaf.
    pub(super) rect: (usize, usize, usize, usize),
    /// `(onscreenWidth, onscreenHeight)` of § 5.20.8.4.
    pub(super) onscreen: (usize, usize),
}

impl IntraTileSyntax {
    /// Whether `leaf` codes `has_palette_y` under a `DC_PRED` luma mode
    /// (§ 5.20.5.3, § 5.20.7.5).
    #[must_use]
    pub fn palette_allowed(&self, leaf: &LeafBlock) -> bool {
        let size = leaf.frontier.b_size;
        !leaf.is_chroma_part()
            && palette_y_mode_allowed(
                self.tools.chroma,
                IntraMode::Dc,
                size.index(),
                size.num_4x4_wide(),
                size.num_4x4_high(),
            )
    }

    /// Sets the row-major color map, one index per luma sample of the leaf,
    /// of the next palette leaf [`Self::plan_leaf`] plans. Samples past the
    /// frame take the decoder's copies of the last coded row and column.
    pub fn set_palette_map(&mut self, map: &[u8]) {
        self.palette_map.clear();
        self.palette_map.extend_from_slice(map);
    }

    pub(crate) fn palette_onscreen(&self, leaf: &LeafBlock) -> Result<(usize, usize)> {
        let (w, h) = leaf.dimensions()?;
        let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
        let (mi_rows, mi_cols) = self.mi_dimensions();
        Ok((
            w.min((mi_cols * 4).saturating_sub(x)),
            h.min((mi_rows * 4).saturating_sub(y)),
        ))
    }

    /// Plans the palette of `modes` for `leaf`: checks the map and copies its
    /// samples past the frame as the decoder does.
    pub(super) fn plan_palette(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
    ) -> Result<Option<PlannedPalette>> {
        let Some(palette) = modes.palette else {
            return Ok(None);
        };
        if modes.y_mode != IntraMode::Dc || !self.palette_allowed(leaf) {
            return Err(EncoderSyntaxError::Unsupported("palette in this block"));
        }
        let palette = palette.luma(u32::from(self.tools.bit_depth.bits()))?;
        let (w, h) = leaf.dimensions()?;
        let (x, y) = (leaf.col4() * 4, leaf.row4() * 4);
        let onscreen = self.palette_onscreen(leaf)?;
        let map = &mut self.palette_map;
        if onscreen.0 == 0
            || onscreen.1 == 0
            || map.len() != w * h
            || map
                .iter()
                .any(|&index| usize::from(index) >= palette.size())
        {
            return Err(EncoderSyntaxError::Unsupported("palette color map"));
        }
        let (cols, rows) = onscreen;
        for row in map.chunks_exact_mut(w).take(rows) {
            let last = row[cols - 1];
            row[cols..].fill(last);
        }
        let (coded, past) = map.split_at_mut(rows * w);
        for row in past.chunks_exact_mut(w) {
            row.copy_from_slice(&coded[(rows - 1) * w..]);
        }
        Ok(Some(PlannedPalette {
            palette,
            rect: (x, y, w, h),
            onscreen,
        }))
    }

    /// Writes § 5.20.8.1 `palette_mode_info` of `leaf` under `modes`.
    pub(super) fn write_palette_mode_info(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        if modes.y_mode != IntraMode::Dc || !self.palette_allowed(leaf) {
            return match modes.palette {
                Some(_) => Err(EncoderSyntaxError::Unsupported("palette in this block")),
                None => Ok(()),
            };
        }
        let selector = TileCdfSelector::PaletteYMode;
        self.put(symbols, selector, usize::from(modes.palette.is_some()))?;
        let Some(palette) = modes.palette else {
            return Ok(());
        };
        let bits = u32::from(self.tools.bit_depth.bits());
        palette.luma(bits)?;
        let colors = palette.colors();
        self.put(symbols, TileCdfSelector::PaletteYSize, colors.len() - 2)?;
        let (cache, cache_len) = self.mi_sizes.palette_cache(leaf.row4(), leaf.col4());
        write_palette_colors_with_cache(symbols, &cache[..cache_len], colors, bits)
    }

    /// Writes § 5.20.8.4 `palette_tokens` of the planned leaf: nothing for a
    /// leaf without a palette. The scan direction is the one whose lines
    /// more often repeat the previous line or one index.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned leaf or for a symbol
    /// write failure.
    pub fn write_palette_tokens(&mut self, symbols: &mut dyn SymbolSink) -> Result<()> {
        let Some(planned) = self.planned_palette()? else {
            return Ok(());
        };
        let (.., w, h) = planned.rect;
        let size = planned.palette.size();
        let map = core::mem::take(&mut self.palette_map);
        let result = self.write_color_map(symbols, &map, (w, h), planned.onscreen, size);
        self.palette_map = map;
        result
    }

    /// The § 5.20.8.1 `get_palette_cache` luma colors from the above and left
    /// neighbours of `leaf`.
    pub(crate) fn palette_cache(&self, leaf: &LeafBlock) -> ([u16; PALETTE_COLORS * 2], usize) {
        self.mi_sizes.palette_cache(leaf.row4(), leaf.col4())
    }

    /// The rate of `palette` with the `w x h` color `map`, clamping coded
    /// indices to `onscreen` (§ 5.20.8.4) and accounting for the neighbor
    /// palette cache at `pos4 = (row4, col4)`.
    pub(crate) fn palette_rate_cached(
        &mut self,
        pos4: (usize, usize),
        palette: &Palette,
        map: &[u8],
        (w, h): (usize, usize),
        onscreen: (usize, usize),
    ) -> Result<Bits> {
        let (cache, cache_len) = self.mi_sizes.palette_cache(pos4.0, pos4.1);
        self.palette_rate_with_cache(palette, map, (w, h), onscreen, &cache[..cache_len])
    }

    /// The rate of `palette` with the `w x h` color `map`, with the rows of the
    /// tile as they stand and no color in the palette cache.
    #[cfg(test)]
    pub(crate) fn palette_rate(
        &mut self,
        palette: &Palette,
        map: &[u8],
        (w, h): (usize, usize),
    ) -> Result<Bits> {
        self.palette_rate_with_cache(palette, map, (w, h), (w, h), &[])
    }

    fn palette_rate_with_cache(
        &mut self,
        palette: &Palette,
        map: &[u8],
        (w, h): (usize, usize),
        onscreen: (usize, usize),
        cache: &[u16],
    ) -> Result<Bits> {
        let bits = u32::from(self.tools.bit_depth.bits());
        palette.luma(bits)?;
        let colors = palette.colors();
        let cols = onscreen.0.min(w);
        let rows = onscreen.1.min(h);
        if cols == 0
            || rows == 0
            || map.len() < w * h
            || map
                .iter()
                .take(w * h)
                .any(|&idx| usize::from(idx) >= colors.len())
        {
            return Err(EncoderSyntaxError::Unsupported("palette color map"));
        }
        let sink = &mut RateSink::frozen();
        self.without_cdf_journal(|syntax| {
            syntax.put(sink, TileCdfSelector::PaletteYMode, 1)?;
            syntax.put(sink, TileCdfSelector::PaletteYSize, colors.len() - 2)?;
            write_palette_colors_with_cache(sink, cache, colors, bits)?;
            syntax.write_color_map(sink, map, (w, h), (cols, rows), colors.len())
        })?;
        Ok(sink.bits)
    }

    /// Per-context bit costs `[ctx 0..5][sym 0..size]` of `PaletteYColorIndex`.
    pub(crate) fn palette_index_costs(
        &mut self,
        size: usize,
    ) -> Result<[[Bits; PALETTE_COLORS]; 5]> {
        let mut costs = [[Bits::IMPOSSIBLE; PALETTE_COLORS]; 5];
        for (ctx, row_costs) in costs.iter_mut().enumerate() {
            let cdf = self.tile_row(TileCdfSelector::PaletteYColorIndex {
                palette_size: size,
                ctx,
            })?;
            for (sym, cell) in row_costs[..size].iter_mut().enumerate() {
                *cell = symbol_cost(cdf, sym);
            }
        }
        Ok(costs)
    }

    /// Per-context bit costs `[prev 0..4][flag 0..3]` of `IdentityRowY`.
    pub(crate) fn palette_row_flag_costs(&mut self) -> Result<[[Bits; 3]; 4]> {
        let mut costs = [[Bits::IMPOSSIBLE; 3]; 4];
        for (ctx, row_costs) in costs.iter_mut().enumerate() {
            let cdf = self.tile_row(TileCdfSelector::IdentityRowY { ctx })?;
            for (sym, cell) in row_costs.iter_mut().enumerate() {
                *cell = symbol_cost(cdf, sym);
            }
        }
        Ok(costs)
    }

    /// Writes the `w x h` color `map` of a palette of `size` colors, of which
    /// `cols x rows` samples are coded.
    fn write_color_map(
        &mut self,
        symbols: &mut dyn SymbolSink,
        map: &[u8],
        (w, h): (usize, usize),
        (cols, rows): (usize, usize),
        size: usize,
    ) -> Result<()> {
        let lines = |transposed: bool| -> (usize, usize) {
            if transposed {
                (cols, rows)
            } else {
                (rows, cols)
            }
        };
        let at = |transposed: bool, i: usize, j: usize| -> u8 {
            if transposed {
                map[j * w + i]
            } else {
                map[i * w + j]
            }
        };
        let identity = |transposed: bool, i: usize| -> u8 {
            let inner = lines(transposed).1;
            if i > 0 && (0..inner).all(|j| at(transposed, i, j) == at(transposed, i - 1, j)) {
                2
            } else {
                u8::from(
                    inner > 1 && (1..inner).all(|j| at(transposed, i, j) == at(transposed, i, 0)),
                )
            }
        };
        let copies = |transposed: bool| {
            (0..lines(transposed).0)
                .filter(|&i| identity(transposed, i) != 0)
                .count()
        };
        let transposed = w < 64 && h < 64 && copies(true) > copies(false);
        if w < 64 && h < 64 {
            literal(symbols, u32::from(transposed), 1)?;
        }
        let (outer, inner) = lines(transposed);
        let mut previous = 3;
        for i in 0..outer {
            let flag = identity(transposed, i);
            self.put(
                symbols,
                TileCdfSelector::IdentityRowY { ctx: previous },
                flag.into(),
            )?;
            previous = usize::from(flag);
            for j in 0..inner {
                if flag == 2 || (flag == 1 && j > 0) {
                    continue;
                }
                let (r, c) = if transposed { (j, i) } else { (i, j) };
                let index = map[r * w + c];
                if r == 0 && c == 0 {
                    write_uniform(symbols, index.into(), size)?;
                    continue;
                }
                let (ctx, order) = palette_color_index_context(map, w, r, c)
                    .map_err(|_| EncoderSyntaxError::Unsupported("palette color index"))?;
                let symbol = order[..size]
                    .iter()
                    .position(|&color| color == index)
                    .ok_or(EncoderSyntaxError::Unsupported("palette color index"))?;
                let selector = TileCdfSelector::PaletteYColorIndex {
                    palette_size: size,
                    ctx,
                };
                self.put(symbols, selector, symbol)?;
            }
        }
        Ok(())
    }
}

/// Writes the greedy `palette_cache` match flags and new ascending colors (§ 5.20.8.1).
fn write_palette_colors_with_cache(
    symbols: &mut dyn SymbolSink,
    cache: &[u16],
    colors: &[u16],
    bits: u32,
) -> Result<()> {
    let mut taken = [false; PALETTE_COLORS];
    let mut count = 0;
    for &cached in cache {
        if count == colors.len() {
            break;
        }
        let hit = colors
            .iter()
            .zip(&mut taken)
            .find(|(color, taken)| **color == cached && !**taken);
        literal(symbols, u32::from(hit.is_some()), 1)?;
        if let Some((_, taken)) = hit {
            *taken = true;
            count += 1;
        }
    }
    let mut rest = [0u32; PALETTE_COLORS];
    let mut len = 0;
    for (&color, _) in colors.iter().zip(taken).filter(|&(_, taken)| !taken) {
        rest[len] = color.into();
        len += 1;
    }
    write_new_colors(symbols, &rest[..len], bits)
}

/// Writes the ascending colors `rest` that are not in the palette cache
/// (§ 5.20.8.1).
fn write_new_colors(symbols: &mut dyn SymbolSink, rest: &[u32], bits: u32) -> Result<()> {
    let Some(&first) = rest.first() else {
        return Ok(());
    };
    literal(symbols, first, bits)?;
    let Some(largest) = rest.windows(2).map(|pair| pair[1] - pair[0] - 1).max() else {
        return Ok(());
    };
    let min_bits = bits - 3;
    let extra = (u32::BITS - largest.leading_zeros()).saturating_sub(min_bits);
    literal(symbols, extra, 2)?;
    let mut delta_bits = min_bits + extra;
    for pair in rest.windows(2) {
        literal(symbols, pair[1] - pair[0] - 1, delta_bits)?;
        delta_bits = delta_bits.min(ceil_log2((1 << bits) - pair[1] - 1));
    }
    Ok(())
}

/// The color map of luma block `(x, y, width, height)` of the `planned`
/// palette leaf, whose map is `map`, copied into `unit` when the block does
/// not cover the leaf; `None` for a leaf without a palette.
pub(super) fn unit_map<'a>(
    (map, unit): (&'a [u8], &'a mut Vec<u8>),
    planned: Option<&PlannedPalette>,
    (x, y, width, height): (usize, usize, usize, usize),
) -> Result<Option<&'a [u8]>> {
    let Some(planned) = planned else {
        return Ok(None);
    };
    let (x0, y0, w, h) = planned.rect;
    if (x, y, width, height) == planned.rect {
        return Ok(Some(map));
    }
    if x < x0 || y < y0 || x - x0 + width > w || y - y0 + height > h {
        return Err(EncoderSyntaxError::Unsupported("palette transform block"));
    }
    unit.clear();
    for row in map.chunks_exact(w).skip(y - y0).take(height) {
        unit.extend_from_slice(&row[x - x0..x - x0 + width]);
    }
    Ok(Some(unit))
}

/// § 4.11.13 `NS(n)` of `value`.
fn write_uniform(symbols: &mut dyn SymbolSink, value: u32, n: usize) -> Result<()> {
    let n = n as u32;
    let bits = u32::BITS - n.leading_zeros();
    let m = (1 << bits) - n;
    if value < m {
        literal(symbols, value, bits - 1)
    } else {
        literal(symbols, (value + m) >> 1, bits - 1)?;
        literal(symbols, (value + m) & 1, 1)
    }
}

fn literal(symbols: &mut dyn SymbolSink, value: u32, bits: u32) -> Result<()> {
    symbols.literal(value, bits).map_err(rule("symbol write"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A palette codes 2 to 8 strictly ascending colors that fit the bit
    /// depth; any other is refused, never coded.
    #[test]
    fn palettes_outside_the_syntax_are_refused() {
        let palette = |size: u8, colors: [u16; PALETTE_COLORS]| Palette { size, colors };
        let ascending = [3, 40, 41, 99, 128, 200, 230, 255];
        assert!(palette(8, ascending).luma(8).is_ok());
        assert!(palette(2, ascending).luma(8).is_ok());
        for size in [0, 1, 9, 255] {
            assert!(palette(size, ascending).luma(10).is_err(), "size {size}");
        }
        assert!(palette(3, [3, 3, 40, 0, 0, 0, 0, 0]).luma(8).is_err());
        assert!(palette(3, [40, 3, 99, 0, 0, 0, 0, 0]).luma(8).is_err());
        assert!(palette(2, [3, 256, 0, 0, 0, 0, 0, 0]).luma(8).is_err());
        assert!(palette(2, [3, 1023, 0, 0, 0, 0, 0, 0]).luma(10).is_ok());
    }

    #[test]
    fn palette_rate_cached_clamps_onscreen_and_accounts_for_cache() {
        use crate::headers::{
            EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
            build_encoder_sequence_header, build_key_frame_header,
        };
        use crate::test_support::refs_for;
        use splot_core::headers::frame::TxMode;
        use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

        for chroma in [ChromaFormatIdc::Yuv420, ChromaFormatIdc::Monochrome] {
            let seq = build_encoder_sequence_header(&EncoderStreamParams {
                width: 36,
                height: 36,
                bit_depth: BitDepthIdc::Eight,
                chroma,
                sb_size: SuperblockSize::Block64x64,
                tools: EncoderToolFlags::default(),
            })
            .unwrap();
            let refs = refs_for(&seq);
            let frame = build_key_frame_header(
                &seq,
                100,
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
            let pal = Palette {
                size: 2,
                colors: [20, 220, 0, 0, 0, 0, 0, 0],
            };
            let map = vec![0u8; 16 * 16];
            let full = syntax.palette_rate(&pal, &map, (16, 16)).unwrap();
            let clipped = syntax
                .palette_rate_cached((0, 0), &pal, &map, (16, 16), (12, 10))
                .unwrap();
            assert!(clipped < full, "{chroma:?}: clipped should save bits");
            let cached = syntax
                .palette_rate_with_cache(&pal, &map, (16, 16), (16, 16), &[20, 220])
                .unwrap();
            assert!(cached < full, "{chroma:?}: cache should save bits");
        }
    }
}
