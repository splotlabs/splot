// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::ops::Range;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::span::ByteOffset;

use super::intrabc_records::{
    IntrabcInfo, frame_allows_local_intrabc, intrabc_invalid_block_vector_error,
    tile_interval_for_block,
};
use super::tx_records::selectable_state_error;
use crate::bitstream::tile_payload::DecodeBlockFrontier;
use crate::error::Result;

const MI_SIZE: i64 = 4;
const IBC_BUFFER_SIZE_LOG2: u32 = 6;
const IBC_NUM_BUFFERS: usize = 4;
const INTRABC_DELAY_SB64: i64 = 4;
const UNINITIALIZED_SB_ROW: usize = usize::MAX / 2;

gen_structs! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct IbcBuffers { sb64: bool, cur: (usize, usize), stored: [Option<(usize, usize)>; IBC_NUM_BUFFERS] }
}

impl IbcBuffers {
    #[cfg(test)]
    pub(crate) fn start_sb_row(mi_row: usize, sb64: bool) -> Self {
        Self::start_sb_row_at(mi_row, 0, sb64)
    }

    def_fns! {
        pub(crate) fn start_sb_row_at(mi_row: usize, mi_col: usize, sb64: bool) -> Self => {
            let shift = IBC_BUFFER_SIZE_LOG2 - 2;
            Self { sb64, cur: (mi_row >> shift, mi_col >> shift), stored: [None; IBC_NUM_BUFFERS] }
        };
        #[inline]
        pub(crate) fn update(&mut self, mi_row: usize, mi_col: usize, is_bru_inactive: impl FnOnce(usize, usize) -> bool) -> bool => {
            let shift = IBC_BUFFER_SIZE_LOG2 - 2;
            let at = (mi_row >> shift, mi_col >> shift);
            if at == self.cur { return false; }
            let old = self.cur;
            self.stored[self.index(old)] = Some(old);
            if self.sb64 && is_bru_inactive(old.0 << shift, old.1 << shift) { self.stored = [None; IBC_NUM_BUFFERS]; }
            self.cur = at;
            true
        };
        const fn index(&self, (row, col): (usize, usize)) -> usize => if self.sb64 { col & 3 } else { (col & 1) | ((row & 1) << 1) };
    }

    #[cfg(test)]
    pub(crate) const fn cur(&self) -> (usize, usize) {
        self.cur
    }

    #[cfg(test)]
    pub(crate) const fn stored(&self) -> [Option<(usize, usize)>; IBC_NUM_BUFFERS] {
        self.stored
    }
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct LocalAreaState<'a> {
    pub(crate) sdp_intra: bool,
    pub(crate) buffers: &'a IbcBuffers,
    pub(crate) coded: &'a dyn Fn(usize, usize) -> bool,
}

gen_structs! {
    #[derive(Clone, Debug)]
    pub(crate) struct TileLocalIbcState {
        sb_h4: usize, sb64: bool, sdp_intra: bool, tile_rows: Range<usize>, tile_cols: Range<usize>,
        row_words: usize, cur_sb_row: usize, cur_bru_inactive: bool, buffers: IbcBuffers, coded: Vec<u64>,
    }
}

impl Default for TileLocalIbcState {
    fn default() -> Self {
        Self {
            sb_h4: 1,
            sb64: false,
            sdp_intra: false,
            tile_rows: 0..0,
            tile_cols: 0..0,
            row_words: 1,
            cur_sb_row: UNINITIALIZED_SB_ROW,
            cur_bru_inactive: false,
            buffers: IbcBuffers::start_sb_row_at(0, 0, false),
            coded: Vec::new(),
        }
    }
}

impl TileLocalIbcState {
    #[cfg(test)]
    pub(crate) fn new(
        tile_rows: Range<usize>,
        tile_cols: Range<usize>,
        sb_h4: usize,
        sdp_intra: bool,
    ) -> Result<Self> {
        let mut state = Self::default();
        state.reset_for_tile(tile_rows, tile_cols, sb_h4, sdp_intra)?;
        Ok(state)
    }

    def_fns! {
        pub(crate) fn reset_for_tile(&mut self, tile_rows: Range<usize>, tile_cols: Range<usize>, sb_h4: usize, sdp_intra: bool) -> Result<()> => {
            let (sb_h4, tile_col_start) = (sb_h4.max(1), tile_cols.start);
            let cols_aligned = tile_cols.end.saturating_sub(tile_col_start).div_ceil(sb_h4).saturating_mul(sb_h4).max(sb_h4);
            let row_words = cols_aligned.div_ceil(64).max(1);
            let len = sb_h4.saturating_mul(row_words);
            if self.coded.len() == len { self.coded.fill(0); } else {
                self.coded.clear();
                self.coded.try_reserve_exact(len).map_err(|_| crate::error::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "local IBC coded grid" }))?;
                self.coded.resize(len, 0);
            }
            (self.sb_h4, self.sb64, self.sdp_intra, self.tile_rows, self.tile_cols, self.row_words, self.cur_sb_row, self.cur_bru_inactive) =
                (sb_h4, sb_h4 == 16, sdp_intra, tile_rows, tile_cols, row_words, UNINITIALIZED_SB_ROW, false);
            self.buffers = IbcBuffers::start_sb_row_at(0, tile_col_start, sb_h4 == 16);
            Ok(())
        };
        #[inline]
        pub(crate) fn begin_superblock(&mut self, sb_row: usize, bru_inactive: bool) => {
            if sb_row != self.cur_sb_row {
                self.cur_sb_row = sb_row;
                self.coded.fill(0);
                self.buffers = IbcBuffers::start_sb_row_at(sb_row, self.tile_cols.start, self.sb64);
                self.cur_bru_inactive = bru_inactive;
            }
        };
        #[inline]
        pub(crate) fn enter_leaf(&mut self, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize, bru_inactive: bool) => {
            self.update_buffer(mi_row, mi_col, bru_inactive);
            self.mark_coded(mi_row, mi_col, n4w, n4h);
        };
        pub(crate) fn finish_large_leaf(&mut self, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize, bru_inactive: bool) => {
            if n4w <= 16 && n4h <= 16 { return; }
            let (wc, hc) = ((n4w >> 4).max(1), (n4h >> 4).max(1));
            for sy in (0..hc).step_by(2) {
                for sx in (0..wc).step_by(2) {
                    for cy in sy..(sy + 2).min(hc) {
                        for cx in sx..(sx + 2).min(wc) { self.update_buffer(mi_row + (cy << 4), mi_col + (cx << 4), bru_inactive); }
                    }
                }
            }
        };
        #[inline]
        pub(crate) fn record_non_intrabc_sb64(&mut self, sb_row: usize, sb_col: usize, bru_inactive: bool) => {
            debug_assert_eq!(self.sb_h4, 16);
            self.begin_superblock(sb_row, bru_inactive);
            self.enter_leaf(sb_row, sb_col, 16, 16, bru_inactive);
        };
        pub(crate) fn record_out_of_frame(&mut self, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize, bru_inactive: bool) => {
            self.mark_coded(mi_row, mi_col, n4w, n4h);
            for cy in 0..(n4h >> 4).max(1) {
                for cx in 0..(n4w >> 4).max(1) { self.update_buffer(mi_row + (cy << 4), mi_col + (cx << 4), bru_inactive); }
            }
        };
        #[inline]
        pub(crate) fn is_coded(&self, mi_row: usize, mi_col: usize) -> bool => {
            let (row, col) = (mi_row.wrapping_sub(self.cur_sb_row), mi_col.wrapping_sub(self.tile_cols.start));
            let word = col >> 6;
            row < self.sb_h4 && word < self.row_words && self.coded.get(row * self.row_words + word).is_some_and(|&bits| ((bits >> (col & 63)) & 1) == 1)
        };
        #[inline]
        fn update_buffer(&mut self, mi_row: usize, mi_col: usize, bru_inactive: bool) => {
            let old_inactive = self.cur_bru_inactive;
            if self.buffers.update(mi_row, mi_col, |_, _| old_inactive) { self.cur_bru_inactive = bru_inactive; }
        };
        #[inline]
        fn mark_coded(&mut self, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize) => {
            let (Some(row0), Some(col0)) = (mi_row.checked_sub(self.cur_sb_row), mi_col.checked_sub(self.tile_cols.start)) else { return; };
            let (row_end, col_end) = (row0.saturating_add(n4h).min(self.sb_h4), col0.saturating_add(n4w).min(self.row_words.saturating_mul(64)));
            let Some(slice) = (row0 < row_end && col0 < col_end).then(|| self.coded.get_mut(row0 * self.row_words..row_end * self.row_words)).flatten() else { return; };
            let mask_of = |bit: usize, take: usize| if take == 64 { u64::MAX } else { ((1u64 << take) - 1) << bit };
            let (bit, width) = (col0 & 63, col_end - col0);
            if bit + width <= 64 {
                let (mask, mut word) = (mask_of(bit, width), col0 >> 6);
                while let Some(cell) = slice.get_mut(word) { *cell |= mask; word += self.row_words; }
                return;
            }
            for row in slice.chunks_exact_mut(self.row_words) {
                let mut c = col0;
                while c < col_end {
                    let take = (64 - (c & 63)).min(col_end - c);
                    if let Some(cell) = row.get_mut(c >> 6) { *cell |= mask_of(c & 63, take); }
                    c += take;
                }
            }
        };
    }

    #[cfg(test)]
    pub(crate) const fn buffers(&self) -> &IbcBuffers {
        &self.buffers
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum LocalIbcPhase {
    #[default]
    Disabled,
    Pending(Range<usize>, Range<usize>, usize, bool),
    Active,
}

gen_structs! {
    #[derive(Default)]
    pub(crate) struct TileLocalIbcSlot { phase: LocalIbcPhase, state: Option<Box<TileLocalIbcState>> }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct IntrabcMvBlock {
        pub(crate) mi: (usize, usize), pub(crate) size: (usize, usize),
        pub(crate) chroma: Option<((usize, usize), (usize, usize))>, pub(crate) tile: (Range<usize>, Range<usize>),
        pub(crate) sb_size: usize, pub(crate) allow_local_intrabc: bool,
        pub(crate) allow_global_intrabc: bool, pub(crate) allow_extra_ibc_range: bool,
    }
    #[derive(Clone, Copy)]
    struct LocalAreaRef['a, F] { sdp_intra: bool, buffers: &'a IbcBuffers, coded: F }
}

impl TileLocalIbcSlot {
    def_fns! {
        pub(crate) fn reset_for_tile(&mut self, sequence: &splot_core::headers::sequence::SequenceHeader, core: &FrameHeaderCore, tile_rows: Range<usize>, tile_cols: Range<usize>, sb_h4: usize) => {
            self.phase = if frame_allows_local_intrabc(core) {
                LocalIbcPhase::Pending(tile_rows, tile_cols, sb_h4, sequence.partition.is_some_and(|p| p.enable_sdp) && core.frame_is_intra == Some(true))
            } else { LocalIbcPhase::Disabled };
        };
        pub(crate) fn ensure_active(&mut self) -> Result<Option<&mut TileLocalIbcState>> => match &mut self.phase {
            LocalIbcPhase::Disabled => Ok(None),
            LocalIbcPhase::Active => Ok(self.state.as_deref_mut()),
            LocalIbcPhase::Pending(tile_rows, tile_cols, sb_h4, sdp_intra) => {
                let (rows, cols, sb_h4, sdp_intra) = (tile_rows.clone(), tile_cols.clone(), *sb_h4, *sdp_intra);
                self.state.get_or_insert_with(Box::default).reset_for_tile(rows, cols, sb_h4, sdp_intra)?;
                self.phase = LocalIbcPhase::Active;
                Ok(self.state.as_deref_mut())
            }
        };
    }
}

#[cfg(test)]
pub(crate) fn is_offset_mv_valid(
    block: &IntrabcMvBlock,
    local: Option<&LocalAreaState<'_>>,
    mv: [i32; 2],
    (dx, dy): (i32, i32),
) -> bool {
    is_mv_valid_wide(
        block,
        local.map(|s| LocalAreaRef {
            sdp_intra: s.sdp_intra,
            buffers: s.buffers,
            coded: s.coded,
        }),
        [
            i64::from(mv[0]) + i64::from(dy) * 8,
            i64::from(mv[1]) + i64::from(dx) * 8,
        ],
    )
}

#[cfg(test)]
pub(crate) fn is_mv_valid(
    block: &IntrabcMvBlock,
    local: Option<&LocalAreaState<'_>>,
    mv: [i32; 2],
) -> bool {
    is_offset_mv_valid(block, local, mv, (0, 0))
}

def_fns! {
    fn source_edges(mi: (usize, usize), size: (usize, usize), chroma_mi: Option<(usize, usize)>, mv: [i64; 2]) -> [i64; 4] => {
        let ((delta_row, delta_col), (top, left)) = ((mv[0] >> 3, mv[1] >> 3), (mi.0 as i64 * MI_SIZE + (mv[0] >> 3), mi.1 as i64 * MI_SIZE + (mv[1] >> 3)));
        let (bottom, right) = (top + size.1 as i64 + i64::from(mv[0] & 7 != 0), left + size.0 as i64 + i64::from(mv[1] & 7 != 0));
        let (top, left) = chroma_mi.map_or((top, left), |(r, c)| (r as i64 * MI_SIZE + delta_row, c as i64 * MI_SIZE + delta_col));
        [top, left, bottom, right]
    };
    #[inline]
    pub(crate) fn source_within_tile(mi: (usize, usize), size: (usize, usize), chroma_mi: Option<(usize, usize)>, tile: [usize; 4], mv: [i32; 2]) -> bool => {
        let [top, left, bottom, right] = source_edges(mi, size, chroma_mi, mv.map(i64::from));
        top >= tile[0] as i64 && left >= tile[1] as i64 && bottom <= tile[2] as i64 && right <= tile[3] as i64
    };
    #[inline]
    fn is_mv_valid_wide[F: Fn(usize, usize) -> bool + Copy](block: &IntrabcMvBlock, local: Option<LocalAreaRef<'_, F>>, mv: [i64; 2]) -> bool => {
        let ((bottom_border, right_border), (delta_row, delta_col)) = ((i64::from(mv[0] & 7 != 0), i64::from(mv[1] & 7 != 0)), (mv[0] >> 3, mv[1] >> 3));
        let (mi_row, mi_col) = (block.mi.0 as i64, block.mi.1 as i64);
        let [src_top, src_left, src_bottom, src_right] = source_edges(block.mi, block.size, block.chroma.map(|(mi, _)| mi), mv);
        let (rows, cols) = &block.tile;
        if src_top < rows.start as i64 * MI_SIZE || src_left < cols.start as i64 * MI_SIZE || src_bottom > rows.end as i64 * MI_SIZE || src_right > cols.end as i64 * MI_SIZE {
            return false;
        }
        if block.allow_local_intrabc && local.is_some_and(|area| {
            let ((row, col), (w, h)) = block.chroma.filter(|_| !area.sdp_intra).unwrap_or((block.mi, block.size));
            let (top, left) = (row as i64 * MI_SIZE + delta_row, col as i64 * MI_SIZE + delta_col);
            let act = (row as i64, col as i64);
            check_valid_local_ibc(area.buffers, area.coded, act, left, top)
                && check_valid_local_ibc(area.buffers, area.coded, act, left + w as i64 - 1 + right_border, top + h as i64 - 1 + bottom_border)
        }) { return true; }
        if !block.allow_global_intrabc { return false; }
        let sb_h = block.sb_size as i64;
        let (active_sb_row, active_sb64_col, src_sb_row, src_sb64_col) = (mi_row * MI_SIZE / sb_h, (mi_col * MI_SIZE) >> 6, (src_bottom - 1) / sb_h, (src_right - 1) >> 6);
        let sb64_residual = if block.allow_extra_ibc_range && active_sb64_col & 1 == 0 && ((mi_row * MI_SIZE) >> 6) & 1 == 1 { -1 } else { 0 };
        let total_sb64_per_row = ((cols.end as i64 - cols.start as i64 - 1) >> 4) + 1;
        if src_sb_row * total_sb64_per_row + src_sb64_col >= active_sb_row * total_sb64_per_row + active_sb64_col - INTRABC_DELAY_SB64 - sb64_residual {
            return false;
        }
        let wf_offset = (INTRABC_DELAY_SB64 + sb_h / 64) * (active_sb_row - src_sb_row);
        !(src_sb_row > active_sb_row || src_sb64_col >= active_sb64_col - INTRABC_DELAY_SB64 + wf_offset - sb64_residual)
    };
    #[inline]
    fn check_valid_local_ibc[F: Fn(usize, usize) -> bool](buffers: &IbcBuffers, coded: F, act: (i64, i64), x: i64, y: i64) -> bool => {
        if x >= act.1 * MI_SIZE && y >= act.0 * MI_SIZE { return false; }
        let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y)) else { return false; };
        if !coded(y >> 2, x >> 2) { return false; }
        let buf = (y >> IBC_BUFFER_SIZE_LOG2, x >> IBC_BUFFER_SIZE_LOG2);
        let (buf_idx, in_current) = (buffers.index(buf), buf == buffers.cur);
        if !in_current && buffers.stored[buf_idx] != Some(buf) { return false; }
        if buf_idx == buffers.index(buffers.cur) && !in_current {
            let mask = (1 << IBC_BUFFER_SIZE_LOG2) - 1;
            if coded(((y & mask) | (buffers.cur.0 << IBC_BUFFER_SIZE_LOG2)) >> 2, ((x & mask) | (buffers.cur.1 << IBC_BUFFER_SIZE_LOG2)) >> 2) { return false; }
        }
        true
    };
    pub(crate) fn check_intrabc_block_vector(core: &FrameHeaderCore, frontier: &DecodeBlockFrontier, (n4w, n4h): (usize, usize), (sb_h4, allow_extra_ibc_range): (usize, bool), info: IntrabcInfo, local: Option<&TileLocalIbcState>, tile_offset: ByteOffset) -> Result<()> => {
        let tile = if let Some(state) = local { (state.tile_rows.clone(), state.tile_cols.clone()) } else {
            let ti = core.tile_info.as_ref().ok_or_else(selectable_state_error)?;
            let (rows, cols) = (tile_interval_for_block(&ti.mi_row_starts, frontier.r, n4h)?, tile_interval_for_block(&ti.mi_col_starts, frontier.c, n4w)?);
            (rows.0..rows.1, cols.0..cols.1)
        };
        let chroma = frontier.has_chroma.then(|| {
            let g = frontier.chroma_ref_geometry();
            ((g.row(), g.col()), (g.size().width_samples(), g.size().height_samples()))
        });
        let block = IntrabcMvBlock {
            mi: (frontier.r, frontier.c), size: (n4w * 4, n4h * 4), chroma, tile, sb_size: sb_h4 * 4,
            allow_local_intrabc: frame_allows_local_intrabc(core),
            allow_global_intrabc: core.frame_is_intra != Some(false) && core.intrabc.and_then(|p| p.allow_global_intrabc) == Some(true),
            allow_extra_ibc_range,
        };
        let mv = [i64::from(info.block_mv.row), i64::from(info.block_mv.col)];
        let check = |cand| is_mv_valid_wide(&block, local.map(|s| LocalAreaRef { sdp_intra: s.sdp_intra, buffers: &s.buffers, coded: |r, c| s.is_coded(r, c) }), cand);
        if !check(mv) { return Err(intrabc_invalid_block_vector_error(tile_offset)); }
        if info.morph_pred && !check([mv[0] - 8, mv[1] - 8]) {
            return Err(crate::pipeline::malformed_tile_payload(tile_offset, "6.19.5.4", "IntraBC block vector with morph_pred fails the is_offset_mv_valid(-1, -1) conformance check"));
        }
        Ok(())
    };
}

#[cfg(test)]
#[path = "intrabc_mv_valid_tests.rs"]
mod tests;
