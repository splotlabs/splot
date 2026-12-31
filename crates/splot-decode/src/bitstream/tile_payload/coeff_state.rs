// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 tile-local coefficient context state.

use core::ops::Range;
use std::collections::TryReserveError;

use splot_core::headers::sequence::ChromaFormatIdc;
use splot_recon::PlaneId;

use crate::tile::block_context::plane_subsampling;

const PLANE_COUNT: usize = 3;
const MAX_ADJUSTED_TX_EXTENT: usize = 32;
/// Padding rows and columns around a coefficient level grid.
pub const LEVEL_GRID_PAD: usize = 4;
/// Row stride of the padded coefficient level grid.
pub const LEVEL_STRIDE: usize = MAX_ADJUSTED_TX_EXTENT + LEVEL_GRID_PAD;
const MAX_PADDED_COEFF_LEN: usize = LEVEL_STRIDE * (MAX_ADJUSTED_TX_EXTENT + LEVEL_GRID_PAD);
pub(crate) const LEVEL_INDEX_MASK: usize = MAX_PADDED_COEFF_LEN.next_power_of_two() - 1;
/// Total length of a padded [`LevelGrid`].
pub const LEVEL_GRID_LEN: usize = 2 * (LEVEL_INDEX_MASK + 1);
/// A block's level grid; entries past its padded extent are zero.
pub type LevelGrid = [u8; LEVEL_GRID_LEN];
pub(crate) const LEVEL_WORDS_MASK: usize = 2047;
pub(crate) type CoeffLevelWords = [u32; LEVEL_WORDS_MASK + 1 + 256];
pub(crate) type CoeffNonzeroList = [u32; 1024];
const LEVEL_WORDS: usize = core::mem::size_of::<CoeffLevelWords>() / 4;
const PLANES: [PlaneId; PLANE_COUNT] = [PlaneId::Y, PlaneId::U, PlaneId::V];
pub(crate) const DC_CATEGORY_SHIFT: u32 = 3;
pub(crate) const CUL_LEVEL_MASK: u8 = (1 << DC_CATEGORY_SHIFT) - 1;

type Res<T> = Result<T, TileCoeffStateError>;
use TileCoeffStateErrorKind as E;

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq, Default)]
    pub struct TileCoeffContextState {
        plane_row_origins: [usize; PLANE_COUNT], plane_col_origins: [usize; PLANE_COUNT],
        plane_rows: [usize; PLANE_COUNT], plane_cols: [usize; PLANE_COUNT],
        above: [Vec<u8>; PLANE_COUNT], left: [Vec<u8>; PLANE_COUNT], levels: Vec<u32>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffBlockLines {
        pub(crate) plane: usize, pub(crate) x4: usize, pub(crate) y4: usize,
        above_end: usize, left_end: usize,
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

boxed_error!(pub struct TileCoeffStateError(TileCoeffStateErrorKind) from [TryReserveError];);
error_enums! {
    #[derive(thiserror::Error)]
    pub enum TileCoeffStateErrorKind {
        #[error("coefficient context state dimensions must be nonzero, got {mi_rows}x{mi_cols}")]
        EmptyTileDimensions { mi_rows: usize, mi_cols: usize },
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
        #[error("invalid coefficient context subsampling {axis} shift {value}")]
        InvalidSubsampling { axis: &'static str, value: u32 },
    }
}

impl TileCoeffContextState {
    crate_getters! {
        pub(crate) fn allocation(mi_rows: usize, mi_cols: usize) -> Res<()> {
            if mi_rows == 0 || mi_cols == 0 { return Err(E::EmptyTileDimensions { mi_rows, mi_cols }.into()); }
            let plane_entries = checked_mul("line_entries * planes", checked_add("mi_rows + mi_cols", mi_rows, mi_cols)?, PLANE_COUNT)?;
            checked_add("level_entries + dc_entries", plane_entries, plane_entries)?;
            Ok(())
        }
        fn ensure_levels(&mut self) -> Res<()> {
            const LEN: usize = LEVEL_WORDS + core::mem::size_of::<CoeffNonzeroList>() / 4;
            if self.levels.len() != LEN {
                self.levels.clear();
                self.levels.try_reserve_exact(LEN)?;
                self.levels.resize(LEN, 0);
            }
            Ok(())
        }
        pub fn update_after_coeffs(&mut self, input: CoeffContextUpdate) -> Res<()> {
            if input.dc_category > 2 { return Err(E::InvalidDcCategory { dc_category: input.dc_category }.into()); }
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
            return Err(E::InvalidPlane { plane }.into());
        };
        Ok((&self.above[plane], &self.left[plane], levels, nonzero))
    }

    /// The spans of the above and left lines of `plane` along luma 4x4 `rows` x `cols`.
    fn region(
        &self,
        plane: usize,
        (rows, cols): (&Range<usize>, &Range<usize>),
        (sub_x, sub_y): (usize, usize),
    ) -> [Range<usize>; 2] {
        let local = |r: &Range<usize>, shift: usize, origin: usize, len: usize| {
            (r.start >> shift).saturating_sub(origin).min(len)
                ..r.end.div_ceil(1 << shift).saturating_sub(origin).min(len)
        };
        let (sx, sy) = if plane == 0 { (0, 0) } else { (sub_x, sub_y) };
        [
            local(
                cols,
                sx,
                self.plane_col_origins[plane],
                self.plane_cols[plane],
            ),
            local(
                rows,
                sy,
                self.plane_row_origins[plane],
                self.plane_rows[plane],
            ),
        ]
    }

    pub fn visit_region(
        &mut self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        subsampling: (usize, usize),
        mut visit: impl FnMut(&mut [u8]),
    ) {
        for p in 0..PLANE_COUNT {
            let [c, r] = self.region(p, (rows, cols), subsampling);
            for (line, span) in [(&mut self.above[p], c), (&mut self.left[p], r)] {
                if let Some(cells) = line.get_mut(span) {
                    visit(cells);
                }
            }
        }
    }

    /// Copies the lines along luma 4x4 `rows` x `cols` from `other`, a state of the same tile.
    pub fn copy_region(
        &mut self,
        other: &Self,
        rows: &Range<usize>,
        cols: &Range<usize>,
        subsampling: (usize, usize),
    ) {
        for p in 0..PLANE_COUNT {
            let [c, r] = self.region(p, (rows, cols), subsampling);
            let lines = [
                (&mut self.above[p], &other.above[p], c),
                (&mut self.left[p], &other.left[p], r),
            ];
            for (to, from, span) in lines {
                if let (Some(to), Some(from)) = (to.get_mut(span.clone()), from.get(span)) {
                    to.copy_from_slice(from);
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
            return Err(E::EmptyContextRange { axis: "columns" }.into());
        }
        if h4 == 0 {
            return Err(E::EmptyContextRange { axis: "rows" }.into());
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
    fn validate_plane(plane: usize) -> Res<usize> => if plane < PLANE_COUNT { Ok(plane) } else { Err(E::InvalidPlane { plane }.into()) };
    fn validate_subsampling(axis: &'static str, value: u32) -> Res<()> => if value <= 1 { Ok(()) } else { Err(E::InvalidSubsampling { axis, value }.into()) };
    fn subsampled_context_len(value: usize, shift: u32) -> Res<usize> {
        validate_subsampling("context", shift)?;
        let round = 1usize.checked_shl(shift).and_then(|s| s.checked_sub(1)).ok_or(E::ArithmeticOverflow { operation: "1 << chroma shift - 1", left: 1, right: shift as usize })?;
        Ok(checked_add("context length + chroma round", value, round)? >> shift)
    }
    fn checked_add(operation: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_add(right).ok_or_else(|| E::ArithmeticOverflow { operation, left, right }.into());
    fn checked_mul(operation: &'static str, left: usize, right: usize) -> Res<usize> => left.checked_mul(right).ok_or_else(|| E::ArithmeticOverflow { operation, left, right }.into());
    fn coord_add(coordinate: &'static str, base: usize, offset: usize) -> Res<usize> => base.checked_add(offset).ok_or_else(|| E::CoordinateOverflow { coordinate, base, offset }.into());
    fn local_coord(context: &'static str, c: usize, origin: usize, len: usize) -> Res<usize> => c.checked_sub(origin).ok_or_else(|| E::ContextRangeOutOfBounds { context, start: c, end: c, len }.into());
    fn edge_range(context: &'static str, start: usize, end: usize, len: usize) -> Res<Range<usize>> => if start > end || start >= len { Err(E::ContextRangeOutOfBounds { context, start, end, len }.into()) } else { Ok(start..end.min(len)) };
    fn shifted(value: usize, shift: u32) -> Res<usize> => value.checked_shr(shift).ok_or_else(|| E::InvalidSubsampling { axis: "shift", value: shift }.into());
    fn zero_span(line: &mut [u8], range: Range<usize>) -> Res<()> {
        let len = line.len();
        let Some(span) = line.get_mut(range.clone()) else { return Err(E::ContextRangeOutOfBounds { context: "context line", start: range.start, end: range.end, len }.into()); };
        crate::support::fill_mi_run(span, 0);
        Ok(())
    }
}

#[cfg(test)]
#[path = "coeff_state_tests.rs"]
mod tests;
