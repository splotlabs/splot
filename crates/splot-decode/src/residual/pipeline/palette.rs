// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Palette color-map symbol decoding.

use core::num::NonZeroU32;

use splot_core::symbol::SymbolDecoder;

use crate::bitstream::tile_payload::{
    DecodeTileWorkUnit, GeneralIntraResidualError, PALETTE_MAX_SIZE, TileCdfSelector,
};

use super::{LumaPalette, ResidualPlaneArena, ResidualPlanePlan};
use crate::tile::block_context::{BlockRect, FrameTileCtx};

#[cfg(test)]
const PALETTE_COLOR_CONTEXTS: usize = 5;
const PALETTE_ROW_COPY_PREVIOUS: u8 = 2;
const PALETTE_ROW_COPY_LAST: u8 = 1;
type ColorOrder = [u8; PALETTE_MAX_SIZE];

macro_rules! pal_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } pal_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $(<$($lt:lifetime),+>)? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($lt),+>)? ($($a)*) -> $t { $b } pal_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) $b pal_fns! { $($r)* } };
}

impl ResidualPlanePlan {
    pal_fns! {
        pub(super) fn palette_color_map<'a>(&self, maps: &'a [u8], offset: NonZeroU32) -> Result<&'a [u8], GeneralIntraResidualError> => {
            let (start, samples) = (offset.get() as usize - 1, 1 << (self.tx.width_log2() + self.tx.height_log2()));
            maps.get(start..start.saturating_add(samples)).ok_or(bad_state("palette color map extent"))
        };
        pub(super) fn palette_unit_origin(&self, unit: &Self) -> Result<(usize, usize), GeneralIntraResidualError> => {
            let (pw, ph) = (1usize << self.tx.width_log2(), 1usize << self.tx.height_log2());
            let lx = (unit.x as usize).checked_sub(self.x as usize).ok_or(bad_state("palette transform X origin"))?;
            let ly = (unit.y as usize).checked_sub(self.y as usize).ok_or(bad_state("palette transform Y origin"))?;
            if lx + unit.tx.width4() * 4 > pw || ly + unit.tx.height4() * 4 > ph { return Err(bad_state("palette transform extent")); }
            Ok((ly * pw + lx, pw))
        };
    }
}

impl ResidualPlaneArena {
    pal_fns! {
        #[cold] #[inline(never)]
        pub(crate) fn read_palette_color_map(&mut self, block: BlockRect, palette: LumaPalette, work_unit: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>) -> core::result::Result<NonZeroU32, GeneralIntraResidualError> => {
            let (pw, ph) = (block.width4() * 4, block.height4() * 4);
            let (start, offset) = (self.palette_maps.len(), palette_offset(self.palette_maps.len())?);
            let end = start + pw * ph;
            crate::bitstream::tile_payload::general_intra_residual::resize_zero_arena(&mut self.palette_maps, end, 512, "palette color map")?;
            read_palette_colors(self.frame, (block.col4() * 4, block.row4() * 4), (pw, ph), palette, work_unit, symbols, &mut self.palette_maps[start..end])?;
            Ok(offset)
        };
    }
}

pal_fns! {
    fn bad_state(context: &'static str) -> GeneralIntraResidualError => GeneralIntraResidualError::invalid_state(context);
    fn palette_offset(start: usize) -> Result<NonZeroU32, GeneralIntraResidualError> => u32::try_from(start).ok().and_then(|s| NonZeroU32::MIN.checked_add(s)).ok_or_else(|| bad_state("palette color map offset"));
    fn read_palette_colors(frame: FrameTileCtx, (ox, oy): (usize, usize), (pw, ph): (usize, usize), palette: LumaPalette, work_unit: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>, color_map: &mut [u8]) -> Result<(), GeneralIntraResidualError> => {
        let cols = pw.min(frame.frame_mi_cols().saturating_mul(4).saturating_sub(ox));
        let rows = ph.min(frame.frame_mi_rows().saturating_mul(4).saturating_sub(oy));
        let dir = pw < 64 && ph < 64 && read_palette_literal(symbols, 1, "palette_direction")? != 0;
        let (ax1_lim, ax2_lim) = if dir { (rows, cols) } else { (cols, rows) };
        let (mut prev_flag, size) = (0usize, palette.size());
        let sym_err = |source| GeneralIntraResidualError::from(crate::bitstream::tile_payload::GeneralIntraResidualErrorKind::PaletteSymbolRead { source });
        for ax2 in 0..ax2_lim {
            let ctx = if ax2 == 0 { 3 } else { prev_flag };
            let flag = work_unit.cdf_mut().tile_cdfs_mut().read_block_symbol_trace(TileCdfSelector::IdentityRowY { ctx }, symbols).map(splot_core::symbol::Symbol::get).map_err(sym_err)?;
            if flag == PALETTE_ROW_COPY_PREVIOUS && ax2 == 0 { return Err(crate::bitstream::tile_payload::GeneralIntraResidualErrorKind::PaletteInvalidIdentityRow.into()); }
            let line = ax2 * pw;
            if flag == PALETTE_ROW_COPY_PREVIOUS {
                if dir { for at in (ax2..).step_by(pw).take(rows) { color_map[at] = color_map[at - 1]; } }
                else { color_map.copy_within(line - pw..line - pw + cols, line); }
            } else {
                let coded = if flag == PALETTE_ROW_COPY_LAST { ax1_lim.min(1) } else { ax1_lim };
                let start = if ax2 == 0 && coded > 0 { color_map[0] = read_palette_uniform(symbols, size)? as u8; 1 } else { 0 };
                if start < coded {
                    let r = work_unit.cdf_mut().tile_cdfs_mut().block_rows_mut();
                    match size {
                        2 => decode_palette_line(r.palette_size_2_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        3 => decode_palette_line(r.palette_size_3_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        4 => decode_palette_line(r.palette_size_4_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        5 => decode_palette_line(r.palette_size_5_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        6 => decode_palette_line(r.palette_size_6_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        7 => decode_palette_line(r.palette_size_7_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        8 => decode_palette_line(r.palette_size_8_y_color(), symbols, color_map, (pw, dir), (ax2, start, coded)),
                        _ => return Err(crate::bitstream::tile_payload::GeneralIntraResidualErrorKind::PaletteColorIndex { color_index: 0, palette_size: size }.into()),
                    }
                }
                if coded < ax1_lim {
                    if dir { let first = color_map[ax2]; for at in (ax2..).step_by(pw).take(rows).skip(1) { color_map[at] = first; } }
                    else { let first = color_map[line]; color_map[line + 1..line + cols].fill(first); }
                }
            }
            prev_flag = usize::from(flag);
        }
        extend_palette_map(color_map, pw, cols, rows);
        Ok(())
    };
    fn extend_palette_map(map: &mut [u8], width: usize, cols: usize, rows: usize) => {
        if cols == 0 || rows == 0 { return; }
        let (visible, below) = map.split_at_mut(rows * width);
        if cols < width { for row in visible.chunks_exact_mut(width) { let (seen, hidden) = row.split_at_mut(cols); hidden.fill(seen[cols - 1]); } }
        let last = &visible[(rows - 1) * width..];
        for row in below.chunks_exact_mut(width) { row.copy_from_slice(last); }
    };
    fn read_palette_uniform(symbols: &mut SymbolDecoder<'_>, num_values: usize) -> core::result::Result<usize, GeneralIntraResidualError> => {
        let bits = usize::BITS - num_values.leading_zeros();
        if bits == 0 { return Ok(0); }
        let thresh = (1usize << bits) - num_values;
        let val = read_palette_literal(symbols, bits - 1, "palette_color_idx_uniform")? as usize;
        Ok(if val < thresh { val } else { (val << 1) - thresh + read_palette_literal(symbols, 1, "palette_color_idx_uniform")? as usize })
    };
    fn read_palette_literal(symbols: &mut SymbolDecoder<'_>, bits: u32, reason: &'static str) -> core::result::Result<u32, GeneralIntraResidualError> => {
        symbols.read_literal(bits).map_err(|source| crate::bitstream::tile_payload::GeneralIntraResidualErrorKind::PaletteLiteral { reason, source }.into())
    };
}

fn decode_palette_line<const L: usize>(
    color_rows: &mut [[u16; L]; 5],
    symbols: &mut SymbolDecoder<'_>,
    color_map: &mut [u8],
    (pw, dir): (usize, bool),
    (ax2, start, coded): (usize, usize, usize),
) {
    let (origin, step) = if dir { (ax2, pw) } else { (ax2 * pw, 1) };
    let edge_off = if dir == (ax2 == 0) { pw } else { 1 };
    let mut at = origin + start * step;
    let edge_count = if ax2 == 0 {
        coded - start
    } else {
        usize::from(start == 0)
    };
    for _ in 0..edge_count {
        let p = usize::from(color_map[at - edge_off] & 7);
        color_map[at] =
            COLOR_CONTEXTS[p][p][p].1[symbols.read_trusted(&mut color_rows[0]) as usize & 7];
        at += step;
    }
    for _ in (start + edge_count)..coded {
        let (cctx, order) = &COLOR_CONTEXTS[usize::from(color_map[at - 1] & 7)]
            [usize::from(color_map[at - pw] & 7)][usize::from(color_map[at - pw - 1] & 7)];
        color_map[at] =
            order[symbols.read_trusted(&mut color_rows[usize::from(*cctx)]) as usize & 7];
        at += step;
    }
}

static COLOR_CONTEXTS: [[[(u8, ColorOrder); PALETTE_MAX_SIZE]; PALETTE_MAX_SIZE];
    PALETTE_MAX_SIZE] = {
    let mut ctxs =
        [[[(0, [0; PALETTE_MAX_SIZE]); PALETTE_MAX_SIZE]; PALETTE_MAX_SIZE]; PALETTE_MAX_SIZE];
    let mut idx = 0;
    while idx < PALETTE_MAX_SIZE.pow(3) {
        let (left, top, diag) = (
            idx / PALETTE_MAX_SIZE.pow(2),
            idx / PALETTE_MAX_SIZE % PALETTE_MAX_SIZE,
            idx % PALETTE_MAX_SIZE,
        );
        let (ctx, first, second, count) = match (left == top, left == diag, top == diag) {
            (true, true, _) => (4, left, left, 1),
            (true, false, _) => (3, left, diag, 2),
            (false, _, true) => (2, top, left, 2),
            (false, true, _) => (2, left, top, 2),
            _ => (1, left, top, 3),
        };
        let mut order = [0; PALETTE_MAX_SIZE];
        (order[0], order[1], order[2]) = (first as u8, second as u8, diag as u8);
        let (mut dst, mut col) = (count, 0);
        while col < PALETTE_MAX_SIZE {
            if col != left && col != top && col != diag {
                order[dst] = col as u8;
                dst += 1;
            }
            col += 1;
        }
        ctxs[left][top][diag] = (ctx, order);
        idx += 1;
    }
    ctxs
};

pub_getters! {
    "Computes palette color-index CDF context and color order from left/top/diagonal neighbors."
    fn palette_color_index_context(color_map: &[u8], stride: usize, row: usize, col: usize) -> Result<(usize, &'static ColorOrder), u8> => {
        let at = row * stride + col;
        let [left, top, diag] = match (row, col) {
            (0, 0) => [0; 3],
            (0, _) => [color_map[at - 1]; 3],
            (_, 0) => [color_map[at - stride]; 3],
            _ => [color_map[at - 1], color_map[at - stride], color_map[at - stride - 1]],
        };
        let (ctx, order) = COLOR_CONTEXTS.get(usize::from(left)).ok_or(left)?.get(usize::from(top)).ok_or(top)?.get(usize::from(diag)).ok_or(diag)?;
        Ok((if row == 0 || col == 0 { 0 } else { usize::from(*ctx) }, order))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitstream::tile_payload::FrameCdfSubset;

    macro_rules! t_items { ($($i:item)*) => { $($i)* }; }
    t_items! {
    #[test]
    fn palette_map_extension_matches_the_per_sample_oracle() {
        for (width, height) in [(4, 4), (8, 4), (4, 16), (16, 8), (32, 64), (64, 64)] {
            for rows in 1..=height {
                for cols in 1..=width {
                    let color = |x: usize, y: usize| ((x * 3 + y * 5) % 8) as u8;
                    let mut map: Vec<_> = (0..width * height).map(|i| if i % width < cols && i / width < rows { color(i % width, i / width) } else { 0xff }).collect();
                    let expected: Vec<_> = (0..width * height).map(|i| color((i % width).min(cols - 1), (i / width).min(rows - 1))).collect();
                    extend_palette_map(&mut map, width, cols, rows);
                    assert_eq!(map, expected, "{width}x{height} visible {cols}x{rows}");
                }
            }
        }
        for (cols, rows) in [(0, 2), (2, 0)] {
            let mut map = [7_u8; 16];
            extend_palette_map(&mut map, 4, cols, rows);
            assert_eq!(map, [7; 16], "visible {cols}x{rows}");
        }
    }

    #[test]
    fn palette_cdf_alphabets_and_color_order_stay_inside_palette_size() {
        let mut tile = FrameCdfSubset::from_defaults().tile_copy();
        assert_eq!(tile.with_row_mut(TileCdfSelector::PaletteYSize, |row| row.to_vec()).expect("palette-size selector").len() - 1, PALETTE_MAX_SIZE - 1);

        for palette_size in 2..=PALETTE_MAX_SIZE {
            for ctx in 0..PALETTE_COLOR_CONTEXTS {
                let row = tile.with_row_mut(TileCdfSelector::PaletteYColorIndex { palette_size, ctx }, |row| row.to_vec()).expect("palette color-index selector");
                assert_eq!(row.len() - 1, palette_size);
            }
            let natural: Vec<_> = (0..palette_size as u8).collect();
            let (ctx, origin) = palette_color_index_context(&[0], 1, 0, 0).unwrap();
            assert!(ctx == 0 && origin[..palette_size] == natural[..]);
            for &neighbour in &natural {
                let mut expected = natural.clone();
                expected[..=usize::from(neighbour)].rotate_right(1);
                for (stride, row, col) in [(1, 1, 0), (2, 0, 1)] {
                    let (ctx, order) = palette_color_index_context(&[neighbour, 0], stride, row, col).unwrap();
                    assert!(ctx == 0 && order[..palette_size] == expected[..]);
                }
            }
            for top_left in 0..palette_size {
                for top in 0..palette_size {
                    for left in 0..palette_size {
                        let (ctx, order) = palette_color_index_context(&[top_left as u8, top as u8, left as u8, 0], 2, 1, 1).unwrap();
                        let score = |color: usize| 2 * usize::from(color == left) + 2 * usize::from(color == top) + usize::from(color == top_left);
                        let mut expected: Vec<_> = (0..palette_size as u8).collect();
                        expected.sort_by_key(|&c| core::cmp::Reverse((score(usize::from(c)), usize::from(c) == left)));
                        assert_eq!(&order[..palette_size], expected);
                        let hash: usize = expected.iter().zip(splot_core::tables::conversion::PALETTE_COLOR_HASH_MULTIPLIERS).map(|(&c, w)| score(usize::from(c)) * w as usize).sum();
                        assert_eq!(ctx as i32, splot_core::tables::conversion::PALETTE_COLOR_CONTEXT[hash]);
                    }
                }
            }
        }
    }
    }
}
