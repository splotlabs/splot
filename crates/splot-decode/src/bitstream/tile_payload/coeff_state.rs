// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-local coefficient context state.

use core::cell::Cell;
use core::ops::Range;
use std::collections::TryReserveError;

use splot_core::headers::sequence::ChromaFormatIdc;
use splot_recon::PlaneId;

use crate::tile::block_context::plane_subsampling;

const PLANE_COUNT: usize = 3;
const MAX_ADJUSTED_TX_EXTENT: usize = 32;
pub(crate) const LEVEL_GRID_PAD: usize = 4;
pub(crate) const LEVEL_STRIDE: usize = MAX_ADJUSTED_TX_EXTENT + LEVEL_GRID_PAD;
const MAX_PADDED_COEFF_LEN: usize = LEVEL_STRIDE * (MAX_ADJUSTED_TX_EXTENT + LEVEL_GRID_PAD);
pub(crate) const LEVEL_INDEX_MASK: usize = MAX_PADDED_COEFF_LEN.next_power_of_two() - 1;
pub(crate) const LEVEL_GRID_LEN: usize = 2 * (LEVEL_INDEX_MASK + 1);
/// A block's level grid; entries past its padded extent are zero.
pub type LevelGrid = [u8; LEVEL_GRID_LEN];
static ZERO_LEVEL_GRID: LevelGrid = [0; LEVEL_GRID_LEN];
static ZERO_QUANT_SIGN: [i8; MAX_PADDED_COEFF_LEN] = [0; MAX_PADDED_COEFF_LEN];
pub(crate) const LEVEL_WORDS_MASK: usize = 2047;
pub(crate) type CoeffLevelWords = [u32; LEVEL_WORDS_MASK + 1 + 256];
pub(crate) type CoeffNonzeroList = [u32; 1024];
const LEVEL_WORDS: usize = core::mem::size_of::<CoeffLevelWords>() / 4;
const PLANES: [PlaneId; PLANE_COUNT] = [PlaneId::Y, PlaneId::U, PlaneId::V];
pub(crate) const DC_CATEGORY_SHIFT: u32 = 3;
pub(crate) const CUL_LEVEL_MASK: u8 = (1 << DC_CATEGORY_SHIFT) - 1;

type Res<T> = Result<T, TileCoeffStateError>;
use TileCoeffStateError as E;

type CoeffBlockBuffers = (Vec<u8>, usize, Vec<i8>, usize);

std::thread_local! {
    static COEFF_BLOCK_BUFFERS: Cell<Option<CoeffBlockBuffers>> = const { Cell::new(None) };
}

#[inline]
fn zero_buffer<T: Default + Copy>(mut buf: Vec<T>, len: usize) -> Result<Vec<T>, TryReserveError> {
    buf.clear();
    if buf.capacity() < len {
        buf.try_reserve_exact(len)?;
    }
    buf.resize(len, T::default());
    Ok(buf)
}

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TransformCoeffBlockState {
        width: usize, height: usize, level_len: usize,
        level: Vec<u8>, quant_sign: Vec<i8>, sign_end: usize,
    }
    #[derive(Clone, Debug, Eq, PartialEq, Default)]
    pub struct TileCoeffContextState {
        plane_row_origins: [usize; PLANE_COUNT], plane_col_origins: [usize; PLANE_COUNT],
        plane_rows: [usize; PLANE_COUNT], plane_cols: [usize; PLANE_COUNT],
        above: [Vec<u8>; PLANE_COUNT], left: [Vec<u8>; PLANE_COUNT], levels: Vec<u32>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffBlockLines {
        pub(crate) plane: usize, pub(crate) x4: usize, pub(crate) y4: usize,
        above_end: usize, left_end: usize, pub(crate) w4: usize, pub(crate) h4: usize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffContextUpdate {
        pub plane: usize, pub x4: usize, pub y4: usize, pub w4: usize,
        pub h4: usize, pub cul_level: u8, pub dc_category: u8,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct CoeffContextReset {
        pub(crate) plane: usize, pub(crate) c: usize, pub(crate) r: usize,
        pub(crate) w4: usize, pub(crate) h4: usize, pub(crate) sub_x: u32, pub(crate) sub_y: u32,
    }
}

error_enums! {
    #[derive(Debug, thiserror::Error)]
    pub enum TileCoeffStateError {
        #[error("coefficient context state dimensions must be nonzero, got {mi_rows}x{mi_cols}")]
        EmptyTileDimensions { mi_rows: usize, mi_cols: usize },
        #[error("invalid adjusted transform {axis} {value}; expected 1..={MAX_ADJUSTED_TX_EXTENT}")]
        InvalidAdjustedTransformExtent { axis: &'static str, value: usize },
        #[error("{operation} overflow: left {left}, right {right}")]
        ArithmeticOverflow { operation: &'static str, left: usize, right: usize },
        #[error("coefficient state allocation failed: {0}")]
        Allocation(#[from] TryReserveError),
        #[error("invalid coefficient context plane {plane}")]
        InvalidPlane { plane: usize },
        #[error("invalid coefficient DC category {dc_category}")]
        InvalidDcCategory { dc_category: u8 },
        #[error("empty coefficient context {axis} range")]
        EmptyContextRange { axis: &'static str },
        #[error("{coordinate} coordinate overflow: {base} + {offset}")]
        CoordinateOverflow { coordinate: &'static str, base: usize, offset: usize },
        #[error("{context} range {start}..{end} exceeds coefficient context line length {len}")]
        ContextRangeOutOfBounds { context: &'static str, start: usize, end: usize, len: usize },
        #[error("coefficient transform coordinate ({row},{col}) exceeds adjusted block {height}x{width}")]
        TransformCoordinateOutOfBounds { row: usize, col: usize, height: usize, width: usize },
        #[error("invalid coefficient context subsampling {axis} shift {value}")]
        InvalidSubsampling { axis: &'static str, value: u32 },
    }
}

impl Drop for TransformCoeffBlockState {
    fn drop(&mut self) {
        if self.level.len() != LEVEL_GRID_LEN {
            return;
        }
        let _ = COEFF_BLOCK_BUFFERS.try_with(|slot| {
            slot.set(Some((
                core::mem::take(&mut self.level),
                self.level_len,
                core::mem::take(&mut self.quant_sign),
                self.sign_end,
            )));
        });
    }
}

impl TransformCoeffBlockState {
    #[expect(
        clippy::inline_always,
        reason = "measured: an out-of-line return spills the state through memory"
    )]
    #[inline(always)]
    pub fn new(width: usize, height: usize) -> Res<Self> {
        Self::allocation(width, height)?;
        let level_len = LEVEL_STRIDE * (height + LEVEL_GRID_PAD);
        let (mut level, used_len, mut quant_sign, sign_end) =
            COEFF_BLOCK_BUFFERS.with(Cell::take).unwrap_or_default();
        if level.len() == LEVEL_GRID_LEN {
            if let Some(used) = level.get_mut(..used_len) {
                used.fill(0);
            }
        } else {
            level = zero_buffer(level, LEVEL_GRID_LEN)?;
        }
        quant_sign.clear();
        Ok(Self {
            width,
            height,
            level_len,
            level,
            quant_sign,
            sign_end,
        })
    }

    pub_getters! {
        "Adjusted transform block width." #[must_use] const fn width(&self) -> usize => self.width;
        "Adjusted transform block height." #[must_use] const fn height(&self) -> usize => self.height;
        "Padded level grid." #[must_use] fn level(&self) -> &LevelGrid => self.level.first_chunk().unwrap_or(&ZERO_LEVEL_GRID);
        "Mutable level grid." fn level_mut(&mut self) -> &mut [u8] => &mut self.level;
        "Row stride of the padded level and sign grids." #[must_use] const fn level_stride(&self) -> usize => LEVEL_STRIDE;
        "Quantized sign grid." #[must_use] fn quant_sign(&self) -> &[i8] => if self.quant_sign.is_empty() { &ZERO_QUANT_SIGN[..self.level_len] } else { &self.quant_sign };
    }

    crate_getters! {
        pub(crate) fn allocation(width: usize, height: usize) -> Res<usize> {
            if !(1..=MAX_ADJUSTED_TX_EXTENT).contains(&width) { return Err(E::InvalidAdjustedTransformExtent { axis: "width", value: width }); }
            if !(1..=MAX_ADJUSTED_TX_EXTENT).contains(&height) { return Err(E::InvalidAdjustedTransformExtent { axis: "height", value: height }); }
            checked_mul("width * height", width, height)
        }
        pub fn ensure_quant_sign(&mut self) {
            if self.quant_sign.is_empty() {
                let mut buf = core::mem::take(&mut self.quant_sign);
                buf.truncate(self.level_len);
                let dirty = self.sign_end.min(buf.len());
                buf[..dirty].fill(0);
                if buf.len() < self.level_len { buf.resize(self.level_len, 0); }
                (self.quant_sign, self.sign_end) = (buf, 0);
            }
        }
        pub fn set_level(&mut self, row: usize, col: usize, value: u32) -> Res<()> { let idx = self.index(row, col)?; debug_assert!(u8::try_from(value).is_ok()); self.level[idx] = value as u8; Ok(()) }
        pub fn set_quant_sign(&mut self, row: usize, col: usize, value: i8) -> Res<()> { let idx = self.index(row, col)?; self.ensure_quant_sign(); self.quant_sign[idx] = value; self.sign_end = self.sign_end.max(idx + 1); Ok(()) }
        #[cfg(test)] pub(crate) fn level_at(&self, row: usize, col: usize) -> Res<u32> => Ok(u32::from(self.level[self.index(row, col)?]));
        #[cfg(test)] pub(crate) fn quant_sign_at(&self, row: usize, col: usize) -> Res<i8> => Ok(self.quant_sign()[self.index(row, col)?]);
        fn index(&self, row: usize, col: usize) -> Res<usize> => if row >= self.height || col >= self.width { Err(E::TransformCoordinateOutOfBounds { row, col, height: self.height, width: self.width }) } else { Ok(row * LEVEL_STRIDE + col) };
    }
}

impl TileCoeffContextState {
    crate_getters! {
        pub(crate) fn allocation(mi_rows: usize, mi_cols: usize) -> Res<()> {
            if mi_rows == 0 || mi_cols == 0 { return Err(E::EmptyTileDimensions { mi_rows, mi_cols }); }
            let plane_entries = checked_mul("line_entries * planes", checked_add("mi_rows + mi_cols", mi_rows, mi_cols)?, PLANE_COUNT)?;
            checked_add("level_entries + dc_entries", plane_entries, plane_entries)?;
            Ok(())
        }
        fn ensure_levels(&mut self) -> Res<()> {
            const LEN: usize = LEVEL_WORDS + core::mem::size_of::<CoeffNonzeroList>() / 4;
            if self.levels.len() != LEN { self.levels = zero_buffer(core::mem::take(&mut self.levels), LEN)?; }
            Ok(())
        }
        pub fn update_after_coeffs(&mut self, input: CoeffContextUpdate) -> Res<()> {
            if input.dc_category > 2 { return Err(E::InvalidDcCategory { dc_category: input.dc_category }); }
            let lines = self.block_lines(input.plane, [input.x4, input.y4, input.w4, input.h4])?;
            self.commit_block(&lines, input.cul_level, input.dc_category);
            Ok(())
        }
        pub(crate) fn reset_block_context_plane(&mut self, input: CoeffContextReset) -> Res<()> {
            let (plane, above, left) = self.reset_spans(input)?;
            zero_span(&mut self.above[plane], above)?;
            zero_span(&mut self.left[plane], left)
        }
        pub(crate) fn reset_chroma_block_context(&mut self, input: CoeffContextReset) -> Res<()> {
            let (_, above, left) = self.reset_spans(input)?;
            for plane in 1..PLANE_COUNT { zero_span(&mut self.above[plane], above.clone())?; zero_span(&mut self.left[plane], left.clone())?; }
            Ok(())
        }
        #[cfg(test)] pub(crate) fn new_for_tile_chroma(r: Range<usize>, c: Range<usize>, ch: ChromaFormatIdc) -> Res<Self> { let mut s = Self::default(); s.reset_for_tile_chroma(r, c, ch)?; Ok(s) }
        #[cfg(test)] pub(crate) fn above_level(&self, p: usize) -> Res<Vec<u8>> => Ok(self.above[validate_plane(p)?].iter().map(|&b| b & CUL_LEVEL_MASK).collect());
        #[cfg(test)] pub(crate) fn left_level(&self, p: usize) -> Res<Vec<u8>> => Ok(self.left[validate_plane(p)?].iter().map(|&b| b & CUL_LEVEL_MASK).collect());
        #[cfg(test)] pub(crate) fn above_dc(&self, p: usize) -> Res<Vec<u8>> => Ok(self.above[validate_plane(p)?].iter().map(|&b| b >> DC_CATEGORY_SHIFT).collect());
        #[cfg(test)] pub(crate) fn left_dc(&self, p: usize) -> Res<Vec<u8>> => Ok(self.left[validate_plane(p)?].iter().map(|&b| b >> DC_CATEGORY_SHIFT).collect());
    }

    pub fn reset_for_tile_chroma(
        &mut self,
        mi_rows: Range<usize>,
        mi_cols: Range<usize>,
        chroma: ChromaFormatIdc,
    ) -> Res<()> {
        Self::allocation(
            mi_rows.end.saturating_sub(mi_rows.start),
            mi_cols.end.saturating_sub(mi_cols.start),
        )?;
        let (mut ro, mut co, mut pr, mut pc) = (
            [0; PLANE_COUNT],
            [0; PLANE_COUNT],
            [0; PLANE_COUNT],
            [0; PLANE_COUNT],
        );
        for (i, plane) in PLANES.iter().copied().enumerate() {
            let (sx, sy) = plane_subsampling(chroma, plane);
            ro[i] = mi_rows.start >> sy;
            co[i] = mi_cols.start >> sx;
            pr[i] = subsampled_context_len(mi_rows.end, sy)?.saturating_sub(ro[i]);
            pc[i] = subsampled_context_len(mi_cols.end, sx)?.saturating_sub(co[i]);
        }
        (
            self.plane_row_origins,
            self.plane_col_origins,
            self.plane_rows,
            self.plane_cols,
        ) = (ro, co, pr, pc);
        for (line, len) in self
            .above
            .iter_mut()
            .zip(pc)
            .chain(self.left.iter_mut().zip(pr))
        {
            line.clear();
            if line.capacity() < len {
                line.try_reserve_exact(len)?;
            }
            line.resize(len, 0);
        }
        self.ensure_levels()
    }

    pub_getters! {
        "Above context line of `plane`." fn above_line(&self, plane: usize) -> Res<&[u8]> => Ok(&self.above[validate_plane(plane)?]);
        "Left context line of `plane`." fn left_line(&self, plane: usize) -> Res<&[u8]> => Ok(&self.left[validate_plane(plane)?]);
        "Tile-local 4x4 column for `plane`." fn local_x4(&self, plane: usize, x4: usize) -> Res<usize> => validate_plane(plane).and_then(|p| local_coord("above", x4, self.plane_col_origins[p], self.plane_cols[p]));
        "Tile-local 4x4 row for `plane`." fn local_y4(&self, plane: usize, y4: usize) -> Res<usize> => validate_plane(plane).and_then(|p| local_coord("left", y4, self.plane_row_origins[p], self.plane_rows[p]));
    }

    pub(crate) fn dc_lines_and_levels(
        &mut self,
        plane: usize,
    ) -> Res<(&[u8], &[u8], &mut CoeffLevelWords, &mut CoeffNonzeroList)> {
        let plane = validate_plane(plane)?;
        self.ensure_levels()?;
        let (levels, nonzero) = self.levels.split_at_mut(LEVEL_WORDS);
        let (Some(levels), Some(nonzero)) = (levels.first_chunk_mut(), nonzero.first_chunk_mut())
        else {
            return Err(E::InvalidPlane { plane });
        };
        Ok((&self.above[plane], &self.left[plane], levels, nonzero))
    }

    pub fn visit_region(
        &mut self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        (sub_x, sub_y): (usize, usize),
        mut visit: impl FnMut(&mut [u8]),
    ) {
        let local = |r: &Range<usize>, shift: usize, origin: usize, len: usize| {
            (r.start >> shift).saturating_sub(origin).min(len)
                ..r.end.div_ceil(1 << shift).saturating_sub(origin).min(len)
        };
        for p in 0..PLANE_COUNT {
            let (sx, sy) = if p == 0 { (0, 0) } else { (sub_x, sub_y) };
            let r = local(rows, sy, self.plane_row_origins[p], self.plane_rows[p]);
            let c = local(cols, sx, self.plane_col_origins[p], self.plane_cols[p]);
            for (line, span) in [(&mut self.above[p], &c), (&mut self.left[p], &r)] {
                if let Some(cells) = line.get_mut(span.clone()) {
                    visit(cells);
                }
            }
        }
    }

    #[inline]
    pub(crate) fn block_lines(
        &self,
        plane: usize,
        [x4, y4, w4, h4]: [usize; 4],
    ) -> Res<CoeffBlockLines> {
        let plane = validate_plane(plane)?;
        if w4 == 0 {
            return Err(E::EmptyContextRange { axis: "columns" });
        }
        if h4 == 0 {
            return Err(E::EmptyContextRange { axis: "rows" });
        }
        let (cols, rows) = (self.plane_cols[plane], self.plane_rows[plane]);
        let x4 = local_coord("above", x4, self.plane_col_origins[plane], cols)?;
        let y4 = local_coord("left", y4, self.plane_row_origins[plane], rows)?;
        let above = edge_range("above", x4, coord_add("above", x4, w4)?, cols)?;
        let left = edge_range("left", y4, coord_add("left", y4, h4)?, rows)?;
        Ok(CoeffBlockLines {
            x4,
            y4,
            above_end: above.end,
            left_end: left.end,
            w4,
            h4,
            plane,
        })
    }

    #[expect(clippy::inline_always, reason = "measured: per-block context read")]
    #[inline(always)]
    pub(crate) fn line_or(&self, lines: &CoeffBlockLines) -> [u8; 2] {
        let plane = lines.plane.min(PLANE_COUNT - 1);
        [
            self.above[plane]
                .get(lines.x4..lines.above_end)
                .map_or(0, crate::support::or_mi_run),
            self.left[plane]
                .get(lines.y4..lines.left_end)
                .map_or(0, crate::support::or_mi_run),
        ]
    }

    #[expect(clippy::inline_always, reason = "measured: per-block context commit")]
    #[inline(always)]
    pub(crate) fn commit_block(&mut self, lines: &CoeffBlockLines, level: u8, dc_category: u8) {
        let plane = lines.plane.min(PLANE_COUNT - 1);
        let value = level | dc_category << DC_CATEGORY_SHIFT;
        for (line, range) in [
            (&mut self.above[plane], lines.x4..lines.above_end),
            (&mut self.left[plane], lines.y4..lines.left_end),
        ] {
            if let Some(run) = line.get_mut(range) {
                crate::support::fill_mi_run(run, value);
            }
        }
    }

    fn reset_spans(&self, input: CoeffContextReset) -> Res<(usize, Range<usize>, Range<usize>)> {
        let plane = validate_plane(input.plane)?;
        validate_subsampling("x", input.sub_x)?;
        validate_subsampling("y", input.sub_y)?;
        let (co, ro) = (self.plane_col_origins[plane], self.plane_row_origins[plane]);
        let (cols, rows) = (self.plane_cols[plane], self.plane_rows[plane]);
        let a_start = local_coord("above reset", shifted(input.c, input.sub_x)?, co, cols)?;
        let l_start = local_coord("left reset", shifted(input.r, input.sub_y)?, ro, rows)?;
        let a_end =
            shifted(coord_add("column", input.c, input.w4)?, input.sub_x)?.saturating_sub(co);
        let l_end = shifted(coord_add("row", input.r, input.h4)?, input.sub_y)?.saturating_sub(ro);
        Ok((
            plane,
            edge_range("above reset", a_start, a_end, cols)?,
            edge_range("left reset", l_start, l_end, rows)?,
        ))
    }
}

crate_getters! {
    fn validate_plane(plane: usize) -> Res<usize> => if plane < PLANE_COUNT { Ok(plane) } else { Err(E::InvalidPlane { plane }) };
    fn validate_subsampling(axis: &'static str, value: u32) -> Res<()> => if value <= 1 { Ok(()) } else { Err(E::InvalidSubsampling { axis, value }) };
    fn subsampled_context_len(value: usize, shift: u32) -> Res<usize> {
        validate_subsampling("context", shift)?;
        let round = 1usize.checked_shl(shift).and_then(|s| s.checked_sub(1)).ok_or(E::ArithmeticOverflow { operation: "1 << chroma shift - 1", left: 1, right: shift as usize })?;
        Ok(checked_add("context length + chroma round", value, round)? >> shift)
    }
    fn checked_add(operation: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_add(right).ok_or(E::ArithmeticOverflow { operation, left, right });
    fn checked_mul(operation: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_mul(right).ok_or(E::ArithmeticOverflow { operation, left, right });
    fn coord_add(coordinate: &'static str, base: usize, offset: usize) -> Res<usize> => base.checked_add(offset).ok_or(E::CoordinateOverflow { coordinate, base, offset });
    fn local_coord(context: &'static str, c: usize, origin: usize, len: usize) -> Res<usize> => c.checked_sub(origin).ok_or(E::ContextRangeOutOfBounds { context, start: c, end: c, len });
    fn edge_range(context: &'static str, start: usize, end: usize, len: usize) -> Res<Range<usize>> => if start > end || start >= len { Err(E::ContextRangeOutOfBounds { context, start, end, len }) } else { Ok(start..end.min(len)) };
    fn shifted(value: usize, shift: u32) -> Res<usize> => value.checked_shr(shift).ok_or(E::InvalidSubsampling { axis: "shift", value: shift });
    fn zero_span(line: &mut [u8], range: Range<usize>) -> Res<()> {
        let len = line.len();
        let Some(span) = line.get_mut(range.clone()) else { return Err(E::ContextRangeOutOfBounds { context: "context line", start: range.start, end: range.end, len }); };
        crate::support::fill_mi_run(span, 0);
        Ok(())
    }
}

#[cfg(test)]
#[path = "coeff_state_tests.rs"]
mod tests;
