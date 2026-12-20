// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 5.20.7.23 inter residual reads: transform partitioning, coefficient decode, and skipped-block coefficient-context resets.

use super::*;
use crate::bitstream::tile_payload::LumaTxPartition;
use crate::filters::wienerns_lr::tx_records::{
    inter_luma_transforms, read_tx_partition_symbols, selectable_transform_partition_error,
};

const INTER_UV_MODE_DC: usize = 0;
const DCT_DCT: usize = 0;
const IDTX: usize = 9;
const TX_4X4: usize = 0;
const SPEC_RESIDUAL: &str = "5.20.7.23";
const SPEC_TX_SIZE: &str = "5.20.6.1";
const SPEC_TRANSFORM_TYPE: &str = "5.20.8.2";
#[cfg(test)]
const V_DCT: usize = 10;
const TX_TYPE_MAP_UNIT_4X4: usize = 4;

pub(crate) type ResidualUnit = (usize, usize, usize, usize, bool);

inter_structs! {
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct InterLumaTxTypeMap { row: usize, col: usize, rows: usize, cols: usize, values: Vec<u8> }
    /// The state one inter leaf needs while its residual is read.
    pub(crate) struct InterResidualReader['a, 's] {
        pub(crate) work_unit: &'a mut DecodeTileWorkUnit, pub(crate) symbols: &'a mut SymbolDecoder<'s>,
        pub(crate) coeff_ctx: &'a mut TileCoeffContextState, pub(crate) luma_tx_types: &'a mut InterLumaTxTypeMap,
        pub(crate) blocks: &'a mut Vec<InterResidualBlock>, pub(crate) arena: &'a mut Vec<i32>,
        pub(crate) core: &'a FrameHeaderCore, pub(crate) frontier: &'a DecodeBlockFrontier,
        pub(crate) frame_mi: (usize, usize), pub(crate) chroma: ChromaFormatIdc,
        pub(crate) segment_lossless: Option<bool>, pub(crate) tile_offset: ByteOffset,
    }
    pub(super) struct InterChromaGroup {
        tx_size: usize, cctx_allowed: bool, tx_fills_block: bool,
        base: (usize, usize), start: (usize, usize), extent: (usize, usize), step: (usize, usize),
    }
}

impl InterLumaTxTypeMap {
    #[cfg(test)]
    fn new(row: usize, col: usize, rows: usize, cols: usize) -> Result<Self> {
        let mut map = Self::default();
        map.reset(row, col, rows, cols)?;
        Ok(map)
    }

    inter_fns! {
        pub fn reset(&mut self, row: usize, col: usize, rows: usize, cols: usize) -> Result<()> => {
            let len = rows.checked_mul(cols).ok_or_else(residual_geometry_error)?;
            self.values.try_reserve_exact(len.saturating_sub(self.values.len())).map_err(|_| inter_allocation!("inter residual luma transform-type map"))?;
            self.values.clear();
            (self.row, self.col, self.rows, self.cols) = (row, col, rows, cols);
            Ok(())
        };
        pub fn update(&mut self, row: usize, col: usize, tx_size: usize, tx_type: usize) -> Result<()> => {
            let tx_type = u8::try_from(tx_type).map_err(|_| residual_geometry_error())?;
            if self.values.is_empty() {
                if tx_type == DCT_DCT as u8 { return Ok(()); }
                self.values.resize(self.rows * self.cols, DCT_DCT as u8);
            }
            let tx = tx_shape(tx_size)?;
            for dy in (0..tx.height4()).step_by(TX_TYPE_MAP_UNIT_4X4) {
                for dx in (0..tx.width4()).step_by(TX_TYPE_MAP_UNIT_4X4) {
                    let r = row.checked_add(dy).ok_or_else(residual_geometry_error)?;
                    let c = col.checked_add(dx).ok_or_else(residual_geometry_error)?;
                    if let Some(i) = self.index(r, c) { self.values[i] = tx_type; }
                }
            }
            Ok(())
        };
        pub fn chroma_inter_tx_type(&self, mi_row: usize, mi_col: usize, chroma_row: usize, chroma_col: usize, (sx, sy): (bool, bool), lossless_uses_current_block: bool) -> usize => {
            if self.values.is_empty() { return DCT_DCT; }
            let (r, c) = if lossless_uses_current_block { (mi_row, mi_col) } else { (mi_row.max(chroma_row << usize::from(sy)), mi_col.max(chroma_col << usize::from(sx))) };
            self.index(r, c).map_or(DCT_DCT, |i| usize::from(self.values[i]))
        };
        fn index(&self, row: usize, col: usize) -> Option<usize> =>
            crate::tile::local_grid_index(row, col, self.row, self.col, self.rows, self.cols);
    }
}

impl InterChromaGroup {
    inter_fns! {
        fn new(frontier: &DecodeBlockFrontier, mi_size_chunk: BlockSize, (sx, sy): (bool, bool), (cx, cy): (usize, usize), lossless: bool) -> Result<Self> => {
            let dims = |s: BlockSize| (s.num_4x4_wide(), s.num_4x4_high());
            let res_sz = |s: BlockSize| get_plane_residual_size(s, 1, sx, sy).ok_or_else(residual_geometry_error);
            let chroma_ref = frontier.chroma_ref_geometry();
            let chroma_mi = chroma_ref.size();
            let chroma_ref_sz = res_sz(chroma_mi)?;
            let tx_size = fixed_inter_residual_tx_size(chroma_ref_sz.index(), lossless)?;
            let (ref_w4, ref_h4) = dims(chroma_ref_sz);
            let cctx_allowed = is_cctx_geometry_allowed(sx && sy, ref_w4 * MI_SIZE, ref_h4 * MI_SIZE);
            let (mut w4, mut h4) = if chroma_mi != frontier.b_size || mi_size_chunk == chroma_mi { (ref_w4, ref_h4) } else { dims(res_sz(mi_size_chunk)?) };
            let (bw4, bh4) = dims(frontier.b_size);
            if sx && cx + 1 < (bw4 >> 4).max(1) && !lossless { w4 <<= 1; }
            if sy && cy + 1 < (bh4 >> 4).max(1) && !lossless { h4 <<= 1; }
            let tx = tx_shape(tx_size)?;
            let (tw4, th4) = (tx.width4(), tx.height4());
            Ok(Self {
                tx_size, cctx_allowed, tx_fills_block: tw4 == ref_w4 && th4 == ref_h4,
                base: (chroma_ref.col() >> usize::from(sx), chroma_ref.row() >> usize::from(sy)),
                start: ((cx << 4) >> usize::from(sx), (cy << 4) >> usize::from(sy)),
                extent: (w4, h4), step: (tw4, th4),
            })
        };
        fn clip_to_frame(&mut self, (mi_rows, mi_cols): (usize, usize), (sx, sy): (bool, bool)) => {
            let ex = plane_end4(mi_cols, sx).saturating_sub(self.base.0);
            let ey = plane_end4(mi_rows, sy).saturating_sub(self.base.1);
            self.extent.0 = self.extent.0.min(ex.saturating_sub(self.start.0));
            self.extent.1 = self.extent.1.min(ey.saturating_sub(self.start.1));
        };
        fn units(&self) -> impl Iterator<Item = (usize, usize)> + '_ => {
            let ((x0, y0), (w4, h4), (sx, sy)) = (self.start, self.extent, self.step);
            core::iter::successors((w4 > 0 && h4 > 0).then_some((x0, y0)), move |&(x, y)| if x + sx < x0 + w4 { Some((x + sx, y)) } else { (y + sy < y0 + h4).then_some((x0, y + sy)) })
        };
    }
}

impl InterResidualReader<'_, '_> {
    inter_fns! {
        /// Reads the residual of a leaf that is not skipped.
        pub(crate) fn read(mut self) -> Result<Option<InterResidual>> => {
            let (block_start, arena_start) = (self.blocks.len(), self.arena.len());
            if let Err(error) = self.read_chunks() {
                self.blocks.truncate(block_start);
                self.arena.truncate(arena_start);
                return Err(error);
            }
            Ok(Some(InterResidual::new(block_start..self.blocks.len())))
        };
        fn read_chunks(&mut self) -> Result<()> => {
            let (frontier, (mi_rows, mi_cols), lossless) = (self.frontier, self.frame_mi, self.segment_lossless.unwrap_or(false));
            let (n4w, n4h, (sx, sy)) = (frontier.b_size.num_4x4_wide(), frontier.b_size.num_4x4_high(), self.chroma.subsampling());
            let (wc, hc) = ((n4w >> 4).max(1), (n4h >> 4).max(1));
            let multi_chunk = wc > 1 || hc > 1;
            let mi_size_chunk = if multi_chunk { BlockSize::new(BLOCK_64X64).map_err(|_| residual_geometry_error())? } else { frontier.b_size };
            let luma_tx_size = self.read_tx_size(lossless)?;
            let selectable = inter_luma_tx_records_are_selectable(residual_uses_selectable_tx_partitions(self.core), lossless);
            if selectable && (frontier.r >= mi_rows || frontier.c >= mi_cols) {
                return Err(DecodeHeaderStateError::InvalidSelectableTransformRecords.into());
            }
            let partition = if selectable && !multi_chunk && luma_tx_size != TX_4X4 {
                let reduced = self.work_unit.coeff_frame_facts().reduced_tx_part_set();
                read_tx_partition_symbols(self.work_unit, self.symbols, luma_tx_size, frontier.b_size.index(), 0, reduced, self.tile_offset)?
            } else { LumaTxPartition::None };
            if frontier.has_chroma { self.luma_tx_types.reset(frontier.r, frontier.c, n4h, n4w)?; }
            for (cx, cy) in chunk_order(wc, hc) {
                let (lx, ly) = (frontier.c + (cx << 4), frontier.r + (cy << 4));
                if ly >= mi_rows || lx >= mi_cols { continue; }
                self.read_luma_chunk(partition, luma_tx_size, (lx, ly))?;
                if let (true, Some(chunk)) = (frontier.has_chroma, chroma_parse_group_start(cx, cy, wc, hc, sx, sy, lossless)) {
                    self.read_chroma_group(mi_size_chunk, chunk, lossless.then_some(luma_tx_size))?;
                }
            }
            Ok(())
        };
        fn read_tx_size(&mut self, lossless: bool) -> Result<usize> =>
            if !lossless { max_tx_size(self.frontier.b_size.index()) }
            else { read_lossless_tx_size(self.work_unit, self.symbols, self.frontier.b_size, false, true, true).map_err(|e| residual_tx_size_read_error(&e, self.tile_offset)) };
        fn read_luma_chunk(&mut self, partition: LumaTxPartition, tx_size: usize, (chunk_x4, chunk_y4): (usize, usize)) -> Result<()> => {
            let (frontier, (mi_rows, mi_cols)) = (self.frontier, self.frame_mi);
            let (n4w, n4h) = (frontier.b_size.num_4x4_wide(), frontier.b_size.num_4x4_high());
            let (end_x4, end_y4) = (luma_chunk_end(frontier.c + n4w, chunk_x4, mi_cols), luma_chunk_end(frontier.r + n4h, chunk_y4, mi_rows));
            if partition != LumaTxPartition::None {
                let records = inter_luma_transforms((chunk_y4, chunk_x4), (end_y4, end_x4), tx_size, partition)
                    .map_err(|e| selectable_transform_partition_error(e, self.tile_offset))?;
                for r in records { self.read_luma_block(r.row, r.col, r.tx_size, r.cols == n4w && r.rows == n4h)?; }
                return Ok(());
            }
            let tx = tx_shape(tx_size)?;
            let (tw4, th4) = (tx.width4(), tx.height4());
            for y4 in crate::support::step_range(chunk_y4..end_y4, th4) {
                for x4 in crate::support::step_range(chunk_x4..end_x4, tw4) { self.read_luma_block(y4, x4, tx_size, tw4 == n4w && th4 == n4h)?; }
            }
            Ok(())
        };
        fn read_luma_block(&mut self, row: usize, col: usize, tx_size: usize, tx_fills_block: bool) -> Result<()> => {
            let coeffs = self.read_plane(&PlaneCoeffBlock { x: col * MI_SIZE, y: row * MI_SIZE, tx_fills_block, ..self.plane_block(0, tx_size) })?;
            let index = push_inter_residual_block(self.blocks, ReconPlaneId::Y, col, row, tx_size, coeffs)?;
            if self.frontier.has_chroma { self.luma_tx_types.update(row, col, tx_size, self.blocks[index].coeffs.plane_tx_type())?; }
            Ok(())
        };
        fn read_chroma_group(&mut self, mi_size_chunk: BlockSize, chunk: (usize, usize), lossless_luma_tx_size: Option<usize>) -> Result<()> => {
            let (frontier, sub, lossless) = (self.frontier, self.chroma.subsampling(), lossless_luma_tx_size.is_some());
            let mut group = InterChromaGroup::new(frontier, mi_size_chunk, sub, chunk, lossless)?;
            group.clip_to_frame(self.frame_mi, sub);
            let (tx_size, (bx, by), chroma_ref) = (group.tx_size, group.base, frontier.chroma_ref_geometry());
            let lossless_luma_idtx = lossless_luma_tx_size.is_some_and(|t| t != TX_4X4);
            let lossless_cur = lossless && (self.core.frame_is_intra == Some(true) || frontier.r != chroma_ref.row() || frontier.c != chroma_ref.col());
            let u_start = self.blocks.len();
            for plane in [ReconPlaneId::U, ReconPlaneId::V] {
                let is_v = plane == ReconPlaneId::V;
                let eob_u_nonzero = is_v && self.blocks.last().is_some_and(|u| u.coeffs.eob != 0);
                for (u_index, (x4, y4)) in (u_start..).zip(group.units()) {
                    let (x, y) = (bx + x4, by + y4);
                    let chroma_inter_tx_type = if lossless_luma_idtx { IDTX } else { self.luma_tx_types.chroma_inter_tx_type(frontier.r, frontier.c, y, x, sub, lossless_cur) };
                    let coeffs = self.read_plane(&PlaneCoeffBlock {
                        x: x * MI_SIZE, y: y * MI_SIZE, tx_fills_block: group.tx_fills_block, eob_u_nonzero,
                        chroma_inter_tx_type, cctx_allowed: group.cctx_allowed, ..self.plane_block(plane.index(), tx_size)
                    })?;
                    let block_index = push_inter_residual_block(self.blocks, plane, x, y, tx_size, coeffs)?;
                    if is_v && self.blocks[u_index].coeffs.tool.cctx().unwrap_or(0) != 0 {
                        record_inter_residual_chroma_pair(self.blocks, u_index, block_index)?;
                    }
                }
            }
            Ok(())
        };
        #[inline]
        const fn plane_block(&self, plane: usize, tx_size: usize) -> PlaneCoeffBlock => PlaneCoeffBlock {
            plane, tx_size, x: 0, y: 0, tx_fills_block: false, eob_u_nonzero: false,
            uv_mode: INTER_UV_MODE_DC, angle_delta_uv: 0, chroma_inter_tx_type: DCT_DCT, is_inter: true,
            fsc_mode: false, txb_skip_fsc_mode: false, cctx_allowed: false, luma_context: None, segment_lossless: self.segment_lossless,
        };
        fn read_plane(&mut self, block: &PlaneCoeffBlock) -> Result<LumaCoeffBlock> =>
            coeff_block_site(block, self.coeff_ctx)
                .and_then(|site| decode_general_intra_plane_coeffs(self.work_unit, self.symbols, self.coeff_ctx, self.arena, block, &site))
                .map_err(|e| residual_plane_read_error(&e, self.tile_offset));
    }
}

inter_fns! {
    fn chunk_order(wc: usize, hc: usize) -> impl Iterator<Item = (usize, usize)> => core::iter::successors(Some((0, 0)), move |&(cx, cy)| {
        let (gx, gy) = (cx & !1, cy & !1);
        if cx + 1 < (gx + 2).min(wc) { Some((cx + 1, cy)) } else if cy + 1 < (gy + 2).min(hc) { Some((gx, cy + 1)) }
        else if gx + 2 < wc { Some((gx + 2, gy)) } else { (gy + 2 < hc).then_some((0, gy + 2)) }
    });
    fn chroma_parse_group_start(cx: usize, cy: usize, wc: usize, hc: usize, sx: bool, sy: bool, lossless: bool) -> Option<(usize, usize)> =>
        ((!(sx && wc > 1 && !lossless) || cx.is_multiple_of(2)) && (!(sy && hc > 1 && !lossless) || cy.is_multiple_of(2))).then_some((cx, cy));
    fn residual_uses_selectable_tx_partitions(core: &FrameHeaderCore) -> bool => {
        let tx_select = match &core.inter_tail {
            Some(t) => t.tx_mode == TxMode::Select,
            None => core.intra_tail.as_ref().is_some_and(|t| t.tx_mode == TxMode::Select),
        };
        tx_select && core.lossless_info.as_ref().is_some_and(|l| !l.lossless_array[0])
    };
    fn inter_luma_tx_records_are_selectable(selectable_tx_partitions: bool, lossless: bool) -> bool => selectable_tx_partitions && !lossless;
    fn luma_chunk_end(block_end4: usize, chunk_start4: usize, mi_limit: usize) -> usize =>
        block_end4.min(chunk_start4 + CHUNK_64_N4).min(mi_limit);
    fn plane_end4(mi_limit: usize, subsampling: bool) -> usize =>
        ((mi_limit * MI_SIZE) >> usize::from(subsampling)).div_ceil(MI_SIZE);
    /// The transform blocks of an inter leaf with its largest luma transforms, in the § 5.20.7.23 order `InterResidualReader` reads them: the luma blocks of each 64x64 chunk, each followed at the first chunk of a chroma group by the U blocks, then the V blocks, of the group; a `lossless` leaf groups no chunks and codes 4x4 chroma blocks.
    pub fn inter_residual_units(frontier: &DecodeBlockFrontier, chroma: ChromaFormatIdc, lossless: bool) -> Result<Vec<ResidualUnit>> => {
        let (n4w, n4h, sub) = (frontier.b_size.num_4x4_wide(), frontier.b_size.num_4x4_high(), chroma.subsampling());
        let (wc, hc) = ((n4w >> 4).max(1), (n4h >> 4).max(1));
        let mi_size_chunk = if wc > 1 || hc > 1 { BlockSize::new(BLOCK_64X64).map_err(|_| residual_geometry_error())? } else { frontier.b_size };
        let tx_size = max_tx_size(frontier.b_size.index())?;
        let tx = tx_shape(tx_size)?;
        let (tw4, th4) = (tx.width4(), tx.height4());
        let (fills, has_chroma) = (tw4 == n4w && th4 == n4h, frontier.has_chroma && chroma != ChromaFormatIdc::Monochrome);
        let mut units = Vec::new();
        for (cx, cy) in chunk_order(wc, hc) {
            let (col, row) = (frontier.c + (cx << 4), frontier.r + (cy << 4));
            let (col_end, row_end) = ((frontier.c + n4w).min(col + CHUNK_64_N4), (frontier.r + n4h).min(row + CHUNK_64_N4));
            for y4 in (row..row_end).step_by(th4) {
                for x4 in (col..col_end).step_by(tw4) {
                    units.push((0, x4 * MI_SIZE, y4 * MI_SIZE, tx_size, fills));
                }
            }
            if let (true, Some(chunk)) = (has_chroma, chroma_parse_group_start(cx, cy, wc, hc, sub.0, sub.1, lossless)) {
                let group = InterChromaGroup::new(frontier, mi_size_chunk, sub, chunk, lossless)?;
                let (bx, by) = group.base;
                for plane in 1..3 {
                    units.extend(group.units().map(|(x4, y4)| (plane, (bx + x4) * MI_SIZE, (by + y4) * MI_SIZE, group.tx_size, group.tx_fills_block)));
                }
            }
        }
        Ok(units)
    };
    fn record_inter_residual_chroma_pair(blocks: &mut [InterResidualBlock], u_index: usize, v_index: usize) -> Result<()> => {
        let delta = v_index.checked_sub(u_index).and_then(|d| i16::try_from(d).ok()).filter(|&d| d > 0).ok_or_else(residual_geometry_error)?;
        let [u, v] = blocks.get_disjoint_mut([u_index, v_index]).map_err(|_| residual_geometry_error())?;
        (u.cctx_pair_delta, v.cctx_pair_delta) = (delta, -delta);
        Ok(())
    };
    pub fn push_inter_residual_block(blocks: &mut Vec<InterResidualBlock>, plane: ReconPlaneId, x4: usize, y4: usize, tx_size: usize, coeffs: LumaCoeffBlock) -> Result<usize> => {
        let coord = |v: usize| v.checked_mul(MI_SIZE).and_then(|v| u16::try_from(v).ok()).ok_or_else(residual_geometry_error);
        let (x, y) = (coord(x4)?, coord(y4)?);
        if tx_size >= TX_WIDTH.len() { return Err(residual_geometry_error()); }
        blocks.try_reserve(1).map_err(|_| residual_allocation_error())?;
        let index = blocks.len();
        blocks.push(InterResidualBlock { plane, x, y, tx_size: tx_size as u8, cctx_pair_delta: 0, coeffs });
        Ok(index)
    };
    fn residual_allocation_error() -> crate::error::DecodeError => inter_allocation!("inter residual transform-block list");
    pub(crate) fn max_tx_size(block_size: usize) -> Result<usize> => table_value_usize(&MAX_TX_SIZE_RECT, block_size);
    pub(crate) fn fixed_inter_residual_tx_size(block_size: usize, lossless: bool) -> Result<usize> =>
        if lossless { Ok(TX_4X4) } else { max_tx_size(block_size) };
    pub(super) fn tx_shape(tx_size: usize) -> Result<crate::tile::block_context::TxShape> =>
        crate::tile::block_context::TxShape::from_tx_size(tx_size).ok_or_else(residual_geometry_error);
    fn table_value_usize(values: &[i32], index: usize) -> Result<usize> =>
        usize::try_from(values.get(index).copied().ok_or_else(residual_geometry_error)?).map_err(|_| residual_geometry_error());
    pub(super) fn residual_geometry_error() -> crate::error::DecodeError => DecodeHeaderStateError::InvalidInterResidualCoefficientState.into();
    /// § 5.20.4 `reset_block_context`.
    pub fn reset_inter_skip_coeff_contexts(coeff_ctx: &mut TileCoeffContextState, frontier: &DecodeBlockFrontier, n4w: usize, n4h: usize, subsampling: (u32, u32)) -> Result<()> => {
        coeff_ctx.reset_block_context_plane(CoeffContextReset { plane: 0, c: frontier.c, r: frontier.r, w4: n4w, h4: n4h, sub_x: 0, sub_y: 0 }).map_err(|_| residual_geometry_error())?;
        if !frontier.has_chroma { return Ok(()); }
        let chroma_ref = frontier.chroma_ref_geometry();
        let sz = chroma_ref.size();
        coeff_ctx.reset_chroma_block_context(CoeffContextReset { plane: 1, c: chroma_ref.col(), r: chroma_ref.row(), w4: sz.num_4x4_wide(), h4: sz.num_4x4_high(), sub_x: subsampling.0, sub_y: subsampling.1 }).map_err(|_| residual_geometry_error())
    };
    fn residual_tx_size_read_error(error: &crate::bitstream::tile_payload::GeneralIntraBlockModeError, tile_offset: ByteOffset) -> crate::error::DecodeError => {
        use crate::bitstream::tile_payload::{BlockSymbolTraceReadError as Bst, GeneralIntraBlockModeError as M};
        match error {
            M::SymbolRead { source: Bst::Symbol(splot_core::Error::UnexpectedEof { .. }), .. } => crate::pipeline::malformed_tile_payload(tile_offset, SPEC_TX_SIZE, error),
            M::SymbolRead { .. } => DecodeHeaderStateError::InvalidInterResidualCoefficientEntropyState.into(),
            _ => DecodeHeaderStateError::InvalidInterResidualCoefficientState.into(),
        }
    };
    fn residual_read_error(error: &crate::bitstream::tile_payload::GeneralIntraResidualError, spec_section: &'static str, tile_offset: ByteOffset) -> crate::error::DecodeError => {
        use crate::bitstream::tile_payload::CoeffParseErrorClass as C;
        match crate::bitstream::tile_payload::classify_coeff_parse_error(error, spec_section) {
            C::Allocation => inter_allocation!("inter residual coefficient parse state"),
            C::Malformed { spec_section } => crate::pipeline::malformed_tile_payload(tile_offset, spec_section, error),
            C::EntropyState => DecodeHeaderStateError::InvalidInterResidualCoefficientEntropyState.into(),
            C::CoefficientState => DecodeHeaderStateError::InvalidInterResidualCoefficientState.into(),
        }
    };
    fn residual_plane_read_error(error: &crate::bitstream::tile_payload::GeneralIntraResidualError, tile_offset: ByteOffset) -> crate::error::DecodeError => {
        use crate::bitstream::tile_payload::GeneralIntraResidualError as E;
        let spec = match error {
            E::TransformPartitionRead { .. } | E::TransformPartitionGeometry { .. } => "5.20.6.3",
            E::TransformTypeRead { .. } => SPEC_TRANSFORM_TYPE,
            _ => SPEC_RESIDUAL,
        };
        residual_read_error(error, spec, tile_offset)
    };
}

#[cfg(test)]
#[path = "residual_tests.rs"]
mod tests;
