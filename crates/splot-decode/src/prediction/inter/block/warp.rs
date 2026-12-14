// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 5.20.7.13/14 warp motion syntax and the § 7.13.3.23/24 model derivations: is_warp/warp_mv/extend/local reads, the shared DRL+precision+MVD tail, least-squares and extension estimation, and the warp-delta parameter reads.

use super::super::find_mv_stack::reduce_warp_model;
use super::*;

const LS_MV_MAX: i32 = 256;

pub const WEDGE_ANGLE_DIST_TO_INDEX: [[i8; 4]; 20] = [
    [-1, 0, 1, 2],
    [3, 4, 5, 6],
    [7, 8, 9, 10],
    [11, 12, 13, 14],
    [15, 16, 17, 18],
    [-1, 19, 20, 21],
    [22, 23, 24, 25],
    [26, 27, 28, 29],
    [30, 31, 32, 33],
    [34, 35, 36, 37],
    [-1, 38, 39, 40],
    [-1, 41, 42, 43],
    [-1, 44, 45, 46],
    [-1, 47, 48, 49],
    [-1, 50, 51, 52],
    [-1, 53, 54, 55],
    [-1, 56, 57, 58],
    [-1, 59, 60, 61],
    [-1, 62, 63, 64],
    [-1, 65, 66, 67],
];

#[derive(Clone, Copy)]
enum WarpDeltaParam {
    Two,
    Three,
    Four,
    Five,
}

impl WarpDeltaParam {
    inter_fns! {
        const fn index_type(self) -> usize => match self { Self::Two | Self::Five => 0, Self::Three | Self::Four => 1 };
    }
}

inter_structs! {
    pub(super) struct ExtendWarpContext { pub(super) delta: (i32, i32), pub(super) global_warp_params: [i32; 6] }
    pub(super) struct ParsedWarpSyntax {
        pub(super) source: WarpModelSource, pub(super) ref_mv_idx: usize,
        pub(super) ref_warp_idx: usize, pub(super) mvd: Option<MotionVector>, pub(super) precision: BlockPrecisionRecord,
    }
    struct WarpNewmvTail { ref_mv_idx: usize, precision: BlockPrecisionRecord, mvd: MotionVector }
}

inter_fns! {
    fn read_sym(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sel: TileCdfSelector, tile_offset: ByteOffset) -> Result<u8> =>
        Ok(cdfs.read_block_symbol_trace(sel, symbols).map_err(|e| symbol_read_error(e, tile_offset))?.get());
    pub(super) fn read_warp_inter_mode_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, force_integer_mv: bool, ctx: usize) -> Option<WarpInterMode> => {
        let rows = cdfs.block_rows_mut();
        if read_row(symbols, row_at(rows.is_warp(), ctx)) == 0 { return None; }
        Some(if force_integer_mv || read_row(symbols, rows.warp_mv()) != 0 { WarpInterMode::Warpmv } else { WarpInterMode::WarpNewmv })
    };
    pub(crate) fn read_warp_newmv_motion_mode_syntax(
        cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, core: &FrameHeaderCore,
        neighbour_ctx: &BlockNeighbourContext, warp_sample_found: bool,
    ) -> MotionMode => {
        let modes = core.inter.as_ref().and_then(|i| i.frame_enabled_motion_modes).unwrap_or([false; splot_core::headers::frame::MOTION_MODES]);
        let rows = cdfs.block_rows_mut();
        if warp_sample_found && modes[splot_core::headers::frame::EXTENDWARP] && read_row(symbols, row_at(rows.use_extend_warp(), neighbour_ctx.use_extend_warp_ctx())) != 0 {
            return MotionMode::ExtendWarp;
        }
        if warp_sample_found && modes[splot_core::headers::frame::LOCALWARP] && read_row(symbols, row_at(rows.use_local_warp(), neighbour_ctx.use_local_warp_ctx())) != 0 {
            return MotionMode::LocalWarp;
        }
        MotionMode::DeltaWarp
    };
    pub(super) fn warp_round2(value: i64, n: u32) -> i32 =>
        splot_recon::math::round2(value, n).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    const fn ls_product(a: i32, b: i32) -> i32 => ((a * b) >> 2) + (a + b);
    pub(super) fn local_warp_estimation(samples: &[[i32; 4]], mv: MotionVector, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize) -> Result<[i32; 6]> => {
        let (suy, sux) = (warp_center(mi_row, n4h)? * 8, warp_center(mi_col, n4w)? * 8);
        let (duy, dux) = (suy + mv.row, sux + mv.col);
        let (mut a, mut bx, mut by) = ([[0i32; 2]; 2], [0i32; 2], [0i32; 2]);
        for s in samples {
            let (sy, sx, dy, dx) = (s[0] - suy, s[1] - sux, s[2] - duy, s[3] - dux);
            if (sx - dx).abs() < LS_MV_MAX && (sy - dy).abs() < LS_MV_MAX {
                a[0][0] += ls_product(sx, sx) + 8; a[0][1] += ls_product(sx, sy) + 4; a[1][1] += ls_product(sy, sy) + 8;
                bx[0] += ls_product(sx, dx) + 8; bx[1] += ls_product(sy, dx) + 4;
                by[0] += ls_product(sx, dy) + 4; by[1] += ls_product(sy, dy) + 8;
            }
        }
        let det = i64::from(a[0][0]) * i64::from(a[1][1]) - i64::from(a[0][1]) * i64::from(a[0][1]);
        let mut params = IDENTITY_WARP_PARAMS;
        if det == 0 { set_warp_translation(&mut params, mv, mi_row, mi_col, n4w, n4h)?; return Ok(params); }
        let (raw_shift, factor) = splot_recon::resolve_divisor(det.unsigned_abs()).map_err(|_| warp_model_state_error())?;
        let mut div_factor = if det < 0 { -i64::from(factor) } else { i64::from(factor) };
        let mut div_shift = i32::from(raw_shift) - WARPEDMODEL_PREC_BITS as i32;
        if div_shift < 0 { div_factor <<= (-div_shift) as u32; div_shift = 0; }
        let shift = div_shift as u32;
        let diag = |v: i64| -> i32 {
            let prod = i128::from(v) * i128::from(div_factor);
            let mag = prod.unsigned_abs();
            let rounded = if shift == 0 { mag } else { (mag + (1u128 << (shift - 1))) >> shift };
            let r = i128::try_from(rounded).unwrap_or(i128::MAX);
            (if prod < 0 { -r } else { r }).clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
        };
        params[2] = diag(i64::from(a[1][1]) * i64::from(bx[0]) - i64::from(a[0][1]) * i64::from(bx[1]));
        params[3] = diag(-i64::from(a[0][1]) * i64::from(bx[0]) + i64::from(a[0][0]) * i64::from(bx[1]));
        params[4] = diag(i64::from(a[1][1]) * i64::from(by[0]) - i64::from(a[0][1]) * i64::from(by[1]));
        params[5] = diag(-i64::from(a[0][1]) * i64::from(by[0]) + i64::from(a[0][0]) * i64::from(by[1]));
        reduce_warp_model(&mut params);
        set_warp_translation(&mut params, mv, mi_row, mi_col, n4w, n4h)?;
        Ok(params)
    };
    pub(super) fn extend_warp_estimation(
        mv_grid: &NeighbourMvGrid, block_ctx: &MvBlockContext, context: &ExtendWarpContext,
        stack: &super::super::find_mv_stack::MvStack, ref_mv_idx: usize, mv: MotionVector,
    ) -> Result<[i32; 6]> => {
        let ExtendWarpContext { delta, global_warp_params } = *context;
        let (mi_row, mi_col, n4w, n4h) = (block_ctx.mi_row, block_ctx.mi_col, block_ctx.bw4, block_ctx.bh4);
        let (dr, dc) = extend_warp_base_position(mv_grid, block_ctx, stack.candidate_offsets(ref_mv_idx), delta);
        let Some(p) = super::super::find_mv_stack::extend_warp_neighbour_params(mv_grid, block_ctx, dr, dc, global_warp_params) else {
            return Err(DecodeHeaderStateError::InvalidExtendWarpNeighbourState.into());
        };
        let (mid_y, mid_x) = (warp_center(mi_row, n4h)?, warp_center(mi_col, n4w)?);
        let proj_mid_x = (i64::from(mid_x) << WARPEDMODEL_PREC_BITS) + (i64::from(mv.col) << (WARPEDMODEL_PREC_BITS - 3));
        let proj_mid_y = (i64::from(mid_y) << WARPEDMODEL_PREC_BITS) + (i64::from(mv.row) << (WARPEDMODEL_PREC_BITS - 3));
        let mut ext = IDENTITY_WARP_PARAMS;
        (ext[0], ext[1]) = (0, 0);
        let proj = |x: i32, y: i32| (
            i64::from(p[2]) * i64::from(x) + i64::from(p[3]) * i64::from(y) + i64::from(p[0]),
            i64::from(p[4]) * i64::from(x) + i64::from(p[5]) * i64::from(y) + i64::from(p[1]),
        );
        if dr == -1 && dc >= 0 {
            (ext[2], ext[4]) = (p[2], p[4]);
            let ay = i32::try_from(mi_row.checked_mul(4).ok_or_else(warp_model_state_error)?).map_err(|_| warp_model_state_error())? - 1;
            let (pax, pay) = proj(mid_x, ay);
            let shift = n4h.trailing_zeros() + MI_SIZE_LOG2 - 1;
            (ext[3], ext[5]) = (warp_round2(proj_mid_x - pax, shift), warp_round2(proj_mid_y - pay, shift));
        } else {
            (ext[3], ext[5]) = (p[3], p[5]);
            let lx = i32::try_from(mi_col.checked_mul(4).ok_or_else(warp_model_state_error)?).map_err(|_| warp_model_state_error())? - 1;
            let (plx, ply) = proj(lx, mid_y);
            let shift = n4w.trailing_zeros() + MI_SIZE_LOG2 - 1;
            (ext[2], ext[4]) = (warp_round2(proj_mid_x - plx, shift), warp_round2(proj_mid_y - ply, shift));
        }
        reduce_warp_model(&mut ext);
        set_warp_translation(&mut ext, mv, mi_row, mi_col, n4w, n4h)?;
        Ok(ext)
    };
    pub(super) fn extend_warp_base_position(grid: &NeighbourMvGrid, block: &MvBlockContext, candidate: (i32, i32), fallback: (i32, i32)) -> (i32, i32) => {
        let (row, col) = candidate;
        if (row == -1 || col == -1) && grid.is_non_tip_at(block.mi_row as i32 + row, block.mi_col as i32 + col) { candidate } else { fallback }
    };
    #[expect(clippy::too_many_arguments)]
    fn read_warp_newmv_tail(
        cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sequence: &SequenceHeader, core: &FrameHeaderCore,
        neighbour_ctx: &BlockNeighbourContext, mv_config: MvReadConfig, new_mv_context: usize,
        max_drl_bits_minus_1: u32, tile_offset: ByteOffset,
    ) -> Result<WarpNewmvTail> => {
        let ref_mv_idx = read_drl_idx(cdfs, symbols, new_mv_context, max_drl_bits_minus_1);
        let precision = read_block_mv_precision_syntax(cdfs, symbols, use_per_block_mv_precision(sequence, core), neighbour_ctx, mv_config.precision(), true, false)?;
        let cfg = MvReadConfig::inter(precision.mv_precision);
        let mag = read_newmv_block_mvd_magnitude(cdfs, symbols, tile_offset, cfg)?;
        let mvd = apply_inter_mvd_signs(mag, symbols, tile_offset, cfg, false, 1)?;
        Ok(WarpNewmvTail { ref_mv_idx, precision, mvd })
    };
    pub fn inter_mv_read_config(core: &FrameHeaderCore) -> Result<MvReadConfig> =>
        Ok(MvReadConfig::inter(core.inter.as_ref().and_then(|i| i.mv_precision).ok_or(DecodeHeaderStateError::MissingInterMotionVectorPrecision)?.av2_code()));
    /// The frame-level AV2 § 5.20.7.13 `is_mvd_sign_derive_allowed` guards.
    pub fn frame_mvd_sign_derivation_allowed(sequence: &SequenceHeader, core: &FrameHeaderCore, frame_config: MvReadConfig) -> bool =>
        sequence.inter.as_ref().is_some_and(|i| i.enable_mvd_sign_derive)
            && !effective_allow_screen_content_tools(core) && frame_config.precision() <= MV_PRECISION_QUARTER_PEL;
    /// AV2 § 5.20.7.13 `is_mvd_sign_derive_allowed` of a block whose frame passes `frame_mvd_sign_derivation_allowed` as `frame_allowed`.
    pub const fn inter_mvd_sign_derivation_allowed(frame_allowed: bool, single_mode: u8, use_amvd: bool, config: MvReadConfig) -> bool =>
        frame_allowed && single_mode == SINGLE_MODE_NEWMV && !use_amvd && config.precision() < MV_PRECISION_QUARTER_PEL;
    /// AV2 § 5.20.7.13 block-scope guards for `is_mvd_sign_derive_allowed`.
    pub fn mvd_sign_derivation_block_scope_allowed(motion_mode: MotionMode, skip_mode: bool, compound_ref_mv_idx: Option<usize>) -> bool =>
        motion_mode == MotionMode::Simple && !skip_mode && compound_ref_mv_idx.is_none_or(|i| i == 0);
    #[expect(clippy::too_many_arguments)]
    pub(super) fn read_warp_extend_syntax(
        cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sequence: &SequenceHeader, core: &FrameHeaderCore,
        neighbour_ctx: &BlockNeighbourContext, mv_config: MvReadConfig, motion_mode: MotionMode,
        new_mv_context: usize, max_drl_bits_minus_1: u32, tile_offset: ByteOffset,
    ) -> Result<ParsedWarpSyntax> => {
        let tail = read_warp_newmv_tail(cdfs, symbols, sequence, core, neighbour_ctx, mv_config, new_mv_context, max_drl_bits_minus_1, tile_offset)?;
        Ok(ParsedWarpSyntax {
            source: if motion_mode == MotionMode::LocalWarp { WarpModelSource::LocalSamples } else { WarpModelSource::Extended },
            ref_mv_idx: tail.ref_mv_idx, ref_warp_idx: 0, mvd: Some(tail.mvd), precision: tail.precision,
        })
    };
    #[expect(clippy::too_many_arguments)]
    pub(super) fn read_warp_newmv_delta_syntax(
        cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sequence: &SequenceHeader, core: &FrameHeaderCore,
        neighbour_ctx: &BlockNeighbourContext, mv_config: MvReadConfig, b_size: usize,
        new_mv_context: usize, max_drl_bits_minus_1: u32, tile_offset: ByteOffset,
    ) -> Result<ParsedWarpSyntax> => {
        let ref_warp_idx = read_warp_ref_idx(cdfs, symbols, MAX_WARP_REF_CANDIDATES, tile_offset)?;
        let tail = read_warp_newmv_tail(cdfs, symbols, sequence, core, neighbour_ctx, mv_config, new_mv_context, max_drl_bits_minus_1, tile_offset)?;
        let delta = read_warp_delta_syntax(cdfs, symbols, sequence, b_size, ref_warp_idx, tile_offset)?;
        Ok(ParsedWarpSyntax { source: WarpModelSource::Delta(delta), ref_mv_idx: tail.ref_mv_idx, ref_warp_idx, mvd: Some(tail.mvd), precision: tail.precision })
    };
    pub(super) fn read_warpmv_delta_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, mv_config: MvReadConfig, tile_offset: ByteOffset) -> Result<ParsedWarpSyntax> => {
        let ref_warp_idx = read_warp_ref_idx(cdfs, symbols, MAX_WARP_REF_CANDIDATES, tile_offset)?;
        let with_mvd = ref_warp_idx < 2 && read_warpmv_with_mvd_flag(cdfs, symbols, tile_offset)?;
        let mvd = if with_mvd {
            let mag = read_newmv_block_mvd_magnitude(cdfs, symbols, tile_offset, mv_config)?;
            Some(apply_inter_mvd_signs(mag, symbols, tile_offset, mv_config, false, 1)?)
        } else { None };
        Ok(ParsedWarpSyntax { source: WarpModelSource::Candidate, ref_mv_idx: 0, ref_warp_idx, mvd, precision: BlockPrecisionRecord::most_probable(mv_config.precision()) })
    };
    fn read_warpmv_with_mvd_flag(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, tile_offset: ByteOffset) -> Result<bool> =>
        Ok(read_sym(cdfs, symbols, TileCdfSelector::WarpWithMvd, tile_offset)? != 0);
    fn read_warp_ref_idx(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, max_num_warp_candidates: usize, tile_offset: ByteOffset) -> Result<usize> => {
        if max_num_warp_candidates <= 1 { return Ok(0); }
        let mut idx = 0usize;
        for bit_idx in 0..max_num_warp_candidates.saturating_sub(1) {
            let v = read_sym(cdfs, symbols, TileCdfSelector::WarpIdx { ctx: bit_idx }, tile_offset)?;
            idx = bit_idx + usize::from(v);
            if v == 0 { break; }
        }
        Ok(idx)
    };
    pub(super) fn read_active_inter_intra_tail(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, bsize_group: usize, b_size: usize, tile_offset: ByteOffset) -> Result<Option<InterIntraPrediction>> => {
        let mode = match read_sym(cdfs, symbols, TileCdfSelector::InterIntraMode { bsize_group }, tile_offset)? {
            0 => InterIntraMode::Dc, 1 => InterIntraMode::Vertical, 2 => InterIntraMode::Horizontal, _ => InterIntraMode::Smooth,
        };
        let use_wedge = WEDGE_USED_BY_BSIZE.get(b_size).copied().unwrap_or(false)
            && read_sym(cdfs, symbols, TileCdfSelector::WedgeInterIntra, tile_offset)? != 0;
        Ok(Some(if use_wedge {
            InterIntraPrediction::WedgeMask { mode, wedge_index: read_wedge_mode_syntax(cdfs, symbols, tile_offset)? }
        } else { InterIntraPrediction::SmoothMask { mode } }))
    };
    pub(crate) fn read_warp_inter_intra_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, b_size: BlockSize, n4w: usize, n4h: usize, tile_offset: ByteOffset) -> Result<Option<InterIntraPrediction>> => {
        if n4w < 2 || n4h < 2 || n4w.max(n4h) > CHUNK_64_N4 { return Ok(None); }
        let b_size = b_size.index();
        let bsize_group = usize::from(SIZE_GROUP_LOOKUP[b_size]);
        if read_sym(cdfs, symbols, TileCdfSelector::WarpInterIntra { bsize_group }, tile_offset)? == 0 { return Ok(None); }
        read_active_inter_intra_tail(cdfs, symbols, bsize_group, b_size, tile_offset)
    };
    pub(crate) fn read_wedge_mode_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, tile_offset: ByteOffset) -> Result<u8> => {
        let quad = read_sym(cdfs, symbols, TileCdfSelector::WedgeQuad, tile_offset)?;
        let angle_in_quad = read_sym(cdfs, symbols, TileCdfSelector::WedgeAngle { quad: usize::from(quad) }, tile_offset)?;
        let angle = quad.checked_mul(QUAD_WEDGE_ANGLES).and_then(|b| b.checked_add(angle_in_quad)).ok_or_else(inter_wedge_state_error)?;
        let dist = if angle >= H_WEDGE_ANGLES || matches!(angle, WEDGE_90 | WEDGE_0) {
            read_sym(cdfs, symbols, TileCdfSelector::WedgeDist2, tile_offset)?.checked_add(1).ok_or_else(inter_wedge_state_error)?
        } else { read_sym(cdfs, symbols, TileCdfSelector::WedgeDist1, tile_offset)? };
        wedge_index(angle, dist)
    };
    pub(super) fn wedge_index(angle: u8, dist: u8) -> Result<u8> =>
        WEDGE_ANGLE_DIST_TO_INDEX.get(usize::from(angle)).and_then(|r| r.get(usize::from(dist))).and_then(|&i| u8::try_from(i).ok()).ok_or_else(inter_wedge_state_error);
    fn read_warp_delta_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, sequence: &SequenceHeader, b_size: usize, ref_warp_idx: usize, tile_offset: ByteOffset) -> Result<WarpDeltaSyntax> => {
        let six_param = sequence.inter.as_ref().is_some_and(|i| i.enable_six_param_warp_delta) && ref_warp_idx == 1;
        if !six_param && ref_warp_idx != 0 { return Ok(WarpDeltaSyntax { deltas: None, six_param }); }
        let high = read_sym(cdfs, symbols, TileCdfSelector::WarpPrecision { block_size: b_size }, tile_offset)? != 0;
        let mut deltas = [0i32; 4];
        deltas[0] = read_warp_delta_param(cdfs, symbols, WarpDeltaParam::Two, high, tile_offset)?;
        deltas[1] = read_warp_delta_param(cdfs, symbols, WarpDeltaParam::Three, high, tile_offset)?;
        if six_param {
            deltas[2] = read_warp_delta_param(cdfs, symbols, WarpDeltaParam::Four, high, tile_offset)?;
            deltas[3] = read_warp_delta_param(cdfs, symbols, WarpDeltaParam::Five, high, tile_offset)?;
        }
        Ok(WarpDeltaSyntax { deltas: Some(deltas), six_param })
    };
    pub(super) fn apply_warp_delta(mut params: [i32; 6], delta: WarpDeltaSyntax, mv: MotionVector, block_ctx: &MvBlockContext) -> Result<[i32; 6]> => {
        if let Some(d) = delta.deltas {
            (params[0], params[1]) = (0, 0);
            params[2] = params[2].checked_add(d[0]).ok_or_else(warp_model_state_error)?;
            params[3] = params[3].checked_add(d[1]).ok_or_else(warp_model_state_error)?;
            if delta.six_param {
                params[4] = params[4].checked_add(d[2]).ok_or_else(warp_model_state_error)?;
                params[5] = params[5].checked_add(d[3]).ok_or_else(warp_model_state_error)?;
            } else {
                params[4] = params[3].checked_neg().ok_or_else(warp_model_state_error)?;
                params[5] = params[2];
            }
        }
        reduce_warp_model(&mut params);
        set_warp_translation(&mut params, mv, block_ctx.mi_row, block_ctx.mi_col, block_ctx.bw4, block_ctx.bh4)?;
        Ok(params)
    };
    fn read_warp_delta_param(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, param: WarpDeltaParam, high_precision: bool, tile_offset: ByteOffset) -> Result<i32> => {
        let index_type = param.index_type();
        let mut value = read_sym(cdfs, symbols, TileCdfSelector::WarpDeltaParamLow { index_type }, tile_offset)?;
        if high_precision && value == WARP_DELTA_NUM_SYMBOLS_LOW - 1 {
            let high = read_sym(cdfs, symbols, TileCdfSelector::WarpDeltaParamHigh { index_type }, tile_offset)?;
            value = value.checked_add(high).ok_or_else(warp_model_state_error)?;
        }
        let neg = value != 0 && read_sym(cdfs, symbols, TileCdfSelector::WarpDeltaParamSign, tile_offset)? != 0;
        Ok(warp_delta_scale(value, neg, high_precision))
    };
    pub const fn warp_delta_scale(value: u8, negative: bool, high_precision: bool) -> i32 => {
        let mag = (value as i32) << (WARP_DELTA_STEP_BITS + 1 - high_precision as u32);
        if negative { -mag } else { mag }
    };
    pub(super) fn set_warp_translation(params: &mut [i32; 6], mv: MotionVector, mi_row: usize, mi_col: usize, n4w: usize, n4h: usize) -> Result<()> => {
        let (cx, cy) = (warp_center(mi_col, n4w)? as i128, warp_center(mi_row, n4h)? as i128);
        let (one, mv_scale) = (1i128 << WARPEDMODEL_PREC_BITS, 1i128 << (WARPEDMODEL_PREC_BITS - 3));
        let wm0 = i128::from(mv.col) * mv_scale - (cx * (i128::from(params[2]) - one) + cy * i128::from(params[3]));
        let wm1 = i128::from(mv.row) * mv_scale - (cx * i128::from(params[4]) + cy * (i128::from(params[5]) - one));
        let high = WARPEDMODEL_TRANS_CLAMP - (1 << WARP_PARAM_REDUCE_BITS);
        params[0] = clamp_i128_to_i32(wm0, -WARPEDMODEL_TRANS_CLAMP, high);
        params[1] = clamp_i128_to_i32(wm1, -WARPEDMODEL_TRANS_CLAMP, high);
        Ok(())
    };
    fn clamp_i128_to_i32(value: i128, low: i32, high: i32) -> i32 => value.clamp(i128::from(low), i128::from(high)) as i32;
    pub(super) fn warp_center(mi: usize, n4: usize) -> Result<i32> => {
        if n4 == 0 { return Err(warp_model_state_error()); }
        let c = mi.checked_mul(MI_SIZE).and_then(|v| v.checked_add(n4.checked_mul(2)?)).and_then(|v| v.checked_sub(1)).ok_or_else(warp_model_state_error)?;
        let c = i32::try_from(c).map_err(|_| warp_model_state_error())?;
        c.checked_mul(8).map(|_| c).ok_or_else(warp_model_state_error)
    };
    fn warp_model_state_error() -> crate::error::DecodeError => DecodeHeaderStateError::InvalidInterWarpModelState.into();
    fn inter_wedge_state_error() -> crate::error::DecodeError => DecodeHeaderStateError::InvalidInterWedgeState.into();
}

#[cfg(test)]
#[path = "warp_tests.rs"]
mod tests;
