// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Loop-restoration unit symbol reads for the partition walk.

use core::ops::Range;

use super::cdf::{TileCdfSelector as S, TileCdfSubset};
use super::lr_records::{
    LrSourceBlockDerivation, LrUnitRestorationType as R, WienerNsLrUnitActivity,
    WienerNsLrUnitFilter, ceil_unit_index, count_units_in_frame,
    record_active_wiener_ns_source_blocks_for_unit,
};
use super::{
    DecodeLimits, SymbolDecoder, TilePartitionBounds, TilePartitionCall, TilePartitionFrameFacts,
    TilePartitionLoopRestorationPlaneTool as LrTool, TilePartitionLoopRestorationState,
    TilePartitionTraversalError as ErrKind, checked_add as cadd, checked_mul as cmul,
    checked_mul_shifted as cmul_sh, checked_shl as cshl, checked_sub as csub,
    plane_range_for_tree_type,
};
use crate::tile::block_context::plane_subsampling_idx;

pub(super) const MI_SIZE: usize = 4;
const LR_BANK_SIZE: usize = 4;
const WIENER_NS_LUMA_COEFFS: usize = 16;
pub(super) const WIENER_NS_CHROMA_COEFFS: usize = 18;
const WIENER_NS_SHORT_COEFFS: usize = 6;
const WIENER_NS_LUMA_SUBSETS: usize = 4;
const WIENER_NS_CHROMA_SUBSETS: usize = 3;
type Res<T> = Result<T, ErrKind>;
type LrUnitSlot = (usize, usize, usize, LrTool);

#[rustfmt::skip]
const WIENER_NS_TAPS_K: [[u8; WIENER_NS_CHROMA_COEFFS]; 2] = [
    [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4],
    [6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4],
];
#[rustfmt::skip]
const WIENER_NS_TAPS_MIN: [[i16; WIENER_NS_CHROMA_COEFFS]; 2] = [
    [-24, -24, -14, -14, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8],
    [-24, -24, -14, -14, -16, -16, -16, -16, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8],
];
const WIENER_NS_TAPS_MASK: [[u32; WIENER_NS_LUMA_SUBSETS]; 2] = [
    [0x0003F, 0x00FC3, 0x00FFF, 0x0FFFF],
    [0x0003F, 0x003FF, 0x3FFFF, 0],
];

crate_getters! {
    const fn ovf(coordinate: &'static str, base: usize, offset: usize) -> ErrKind => ErrKind::CoordinateOverflow { coordinate, base, offset };
    const fn coeff_count(plane: usize) -> usize => if plane > 0 { WIENER_NS_CHROMA_COEFFS } else { WIENER_NS_LUMA_COEFFS };
    fn read_lr_sym(cdfs: &mut TileCdfSubset, sel: S, symbols: &mut SymbolDecoder<'_>) -> Res<u8> => symbols.read_symbol_u16(cdfs.row_mut(sel)?).map(splot_core::symbol::Symbol::get).map_err(ErrKind::LoopRestorationSymbol);
    fn read_switchable_lr_unit(plane: usize, cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>) -> Res<R> {
        for (tool, rtype) in [R::None, R::PcWiener].into_iter().enumerate() {
            if read_lr_sym(cdfs, S::FlexRestorationType { tool, plane }, symbols)? != 0 { return Ok(rtype); }
        }
        Ok(R::WienerNonsep)
    }
    fn inverse_recenter_finite_nonneg(n: usize, r: usize, v: usize) -> Res<usize> {
        if n == 0 || r >= n || v >= n { return Err(ovf("wiener_ns_recenter", r, v)); }
        if cmul("wiener_ns_recenter", r, 2)? <= n {
            inverse_recenter_nonneg(r, v)
        } else {
            csub("wiener_ns_recenter", n - 1, inverse_recenter_nonneg(csub("wiener_ns_recenter", n - 1, r)?, v)?)
        }
    }
    fn inverse_recenter_nonneg(r: usize, v: usize) -> Res<usize> => if v > cmul("wiener_ns_recenter", r, 2)? { Ok(v) } else if v & 1 == 0 { cadd("wiener_ns_recenter", v >> 1, r) } else { csub("wiener_ns_recenter", r, cadd("wiener_ns_recenter", v, 1)? >> 1) };
}

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(super) struct WienerNsUnitFilterState {
        pub(super) bank_size: [usize; 3], bank_ptr: [usize; 3],
        bank: [[[i16; WIENER_NS_CHROMA_COEFFS]; LR_BANK_SIZE]; 3],
    }
}
impl Default for WienerNsUnitFilterState {
    fn default() -> Self {
        let mut bank = [[[0i16; WIENER_NS_CHROMA_COEFFS]; LR_BANK_SIZE]; 3];
        for (plane, plane_bank) in bank.iter_mut().enumerate() {
            let pi = usize::from(plane > 0);
            for slot in plane_bank {
                for (j, tap) in slot.iter_mut().enumerate() {
                    *tap = WIENER_NS_TAPS_MIN[pi][j] + ((1i16 << WIENER_NS_TAPS_K[pi][j]) >> 1);
                }
            }
        }
        Self {
            bank_size: [0; 3],
            bank_ptr: [0; 3],
            bank,
        }
    }
}

fn for_each_sb_lr_plane(
    frame: TilePartitionFrameFacts,
    call: TilePartitionCall,
    tb: TilePartitionBounds,
    mut visit: impl FnMut(usize, LrTool, usize, bool, Range<usize>, Range<usize>) -> Res<()>,
) -> Res<()> {
    let TilePartitionLoopRestorationState::Frame(lr) = frame.loop_restoration else {
        return Ok(());
    };
    if call.b_size != frame.sb_size {
        return Ok(());
    }
    let (w, h) = (call.b_size.num_4x4_wide(), call.b_size.num_4x4_high());
    let (ps, pe) = plane_range_for_tree_type(call.tree_type, frame.num_planes);
    for plane in ps..pe.min(3) {
        let tool = lr.plane_tool[plane];
        if tool == LrTool::None {
            continue;
        }
        let unit_size = lr.unit_size[plane];
        let (rows, cols) = lr_unit_ranges(plane, unit_size, frame, call, tb, w, h)?;
        visit(
            plane,
            tool,
            unit_size,
            lr.frame_filters_on[plane],
            rows,
            cols,
        )?;
    }
    Ok(())
}

pub(super) fn read_loop_restoration_for_call(
    frame: TilePartitionFrameFacts,
    call: TilePartitionCall,
    tb: TilePartitionBounds,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    act: &mut WienerNsLrUnitActivity,
    limits: DecodeLimits,
) -> Res<()> {
    for_each_sb_lr_plane(
        frame,
        call,
        tb,
        |plane, tool, unit_size, filters_on, rows, cols| {
            let (sub_x, sub_y) = plane_subsampling_idx(
                plane,
                frame.subsampling_x.into(),
                frame.subsampling_y.into(),
            );
            for unit_row in rows {
                for unit_col in cols.clone() {
                    let rtype = match tool {
                        LrTool::None => R::None,
                        LrTool::WienerNs => {
                            if read_lr_sym(cdfs, S::UseWienerNs, symbols)? != 0 {
                                R::WienerNonsep
                            } else {
                                R::None
                            }
                        }
                        LrTool::PcWiener => {
                            if read_lr_sym(cdfs, S::UsePcWiener, symbols)? != 0 {
                                R::PcWiener
                            } else {
                                R::None
                            }
                        }
                        LrTool::Switchable => read_switchable_lr_unit(plane, cdfs, symbols)?,
                    };
                    if matches!(tool, LrTool::WienerNs | LrTool::Switchable)
                        && rtype == R::WienerNonsep
                        && !filters_on
                    {
                        let coeffs = read_wiener_ns_unit_filter(
                            plane,
                            cdfs,
                            symbols,
                            &mut act.unit_filter_state,
                        )?;
                        act.record_unit_filter(
                            WienerNsLrUnitFilter {
                                plane,
                                unit_row,
                                unit_col,
                                coeff_count: coeff_count(plane),
                                coeffs,
                            },
                            limits,
                        )?;
                    }
                    if rtype.is_active() {
                        let unit_filter_index = act
                            .unit_filters
                            .last()
                            .filter(|f| {
                                f.plane == plane && f.unit_row == unit_row && f.unit_col == unit_col
                            })
                            .map(|_| act.unit_filters.len() - 1);
                        record_active_wiener_ns_source_blocks_for_unit(
                            LrSourceBlockDerivation {
                                restoration_type: rtype,
                                plane,
                                unit_size,
                                unit_row,
                                unit_col,
                                unit_filter_index,
                                frame,
                                tile_bounds: tb,
                                sub_x,
                                sub_y,
                            },
                            limits,
                            act,
                        )?;
                    }
                }
            }
            Ok(())
        },
    )
    .map_err(|e| match e {
        ErrKind::Symbol(s) => ErrKind::LoopRestorationSymbol(s),
        e => e,
    })
}

#[inline]
fn lr_unit_ranges(
    plane: usize,
    unit_size: usize,
    frame: TilePartitionFrameFacts,
    call: TilePartitionCall,
    tb: TilePartitionBounds,
    w: usize,
    h: usize,
) -> Res<(Range<usize>, Range<usize>)> {
    if unit_size == 0 {
        return Err(ErrKind::InvalidLoopRestorationUnitSize { plane, unit_size });
    }
    let (sx, sy) = plane_subsampling_idx(
        plane,
        frame.subsampling_x.into(),
        frame.subsampling_y.into(),
    );
    let (step_x, step_y) = (MI_SIZE >> sx, MI_SIZE >> sy);
    let fcols = cmul_sh(
        "lr_frame_cols",
        csub("lr_mi_cols", tb.mi_col_end, tb.mi_col_start)?,
        MI_SIZE,
        sx,
    )?;
    let frows = cmul_sh(
        "lr_frame_rows",
        csub("lr_mi_rows", tb.mi_row_end, tb.mi_row_start)?,
        MI_SIZE,
        sy,
    )?;
    let row_off = cmul_sh("lr_row_offset", tb.mi_row_start, MI_SIZE, sy)? / unit_size;
    let col_off = cmul_sh("lr_col_offset", tb.mi_col_start, MI_SIZE, sx)? / unit_size;
    let (col, row) = (
        csub("lr_c", call.c(), tb.mi_col_start)?,
        csub("lr_r", call.r(), tb.mi_row_start)?,
    );
    let (urows, ucols) = (
        count_units_in_frame(unit_size, frows)?,
        count_units_in_frame(unit_size, fcols)?,
    );
    let r0 = ceil_unit_index(cmul("lr_unit_row_start", row, step_y)?, unit_size)?;
    let c0 = ceil_unit_index(cmul("lr_unit_col_start", col, step_x)?, unit_size)?;
    let r1 = urows.min(ceil_unit_index(
        cmul("lr_unit_row_end", cadd("lr_r_end", row, h)?, step_y)?,
        unit_size,
    )?);
    let c1 = ucols.min(ceil_unit_index(
        cmul("lr_unit_col_end", cadd("lr_c_end", col, w)?, step_x)?,
        unit_size,
    )?);
    Ok((
        cadd("lr_unit_row", r0, row_off)?..cadd("lr_unit_row", r1.max(r0), row_off)?,
        cadd("lr_unit_col", c0, col_off)?..cadd("lr_unit_col", c1.max(c0), col_off)?,
    ))
}

/// The restoration units `read_lr` codes at superblock root `call` (§ 5.20.10.4).
pub fn superblock_lr_units(
    frame: TilePartitionFrameFacts,
    call: TilePartitionCall,
    tb: TilePartitionBounds,
) -> Res<Vec<LrUnitSlot>> {
    let mut units = Vec::new();
    for_each_sb_lr_plane(frame, call, tb, |plane, tool, _, _, rows, cols| {
        for row in rows {
            units.extend(cols.clone().map(|col| (plane, row, col, tool)));
        }
        Ok(())
    })?;
    Ok(units)
}

/// Source blocks recorded for an active `RESTORE_PC_WIENER` unit.
#[inline]
pub fn pc_wiener_unit_source_blocks(
    frame: TilePartitionFrameFacts,
    tile_bounds: TilePartitionBounds,
    plane: usize,
    unit_row: usize,
    unit_col: usize,
) -> Res<Vec<super::WienerNsLrSourceBlock>> {
    let TilePartitionLoopRestorationState::Frame(lr) = frame.loop_restoration else {
        return Ok(Vec::new());
    };
    let (sub_x, sub_y) = plane_subsampling_idx(
        plane,
        frame.subsampling_x.into(),
        frame.subsampling_y.into(),
    );
    let mut act = WienerNsLrUnitActivity::default();
    record_active_wiener_ns_source_blocks_for_unit(
        LrSourceBlockDerivation {
            restoration_type: R::PcWiener,
            plane,
            unit_size: lr.unit_size[plane.min(2)],
            unit_row,
            unit_col,
            unit_filter_index: None,
            frame,
            tile_bounds,
            sub_x,
            sub_y,
        },
        DecodeLimits::default(),
        &mut act,
    )?;
    Ok(act.active_source_blocks)
}

pub(super) fn read_wiener_ns_unit_filter(
    plane: usize,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    state: &mut WienerNsUnitFilterState,
) -> Res<[i16; WIENER_NS_CHROMA_COEFFS]> {
    let (merged, mut ref_last) = (symbols.read_literal(1)? != 0, 0usize);
    while ref_last < state.bank_size[plane].saturating_sub(1) && symbols.read_literal(1)? == 0 {
        ref_last = cadd("wiener_ns_bank_ref", ref_last, 1)?;
    }
    if merged {
        if state.bank_size[plane] == 0 {
            let coeffs = state.bank[plane][0];
            add_filter_to_bank(state, plane, coeffs)?;
            return Ok(coeffs);
        }
        return Ok(state.bank[plane][bank_ref_index(state, plane, ref_last)?]);
    }
    let ref_coeffs = state.bank[plane][bank_ref_index(state, plane, ref_last)?];
    let limit = if plane > 0 {
        WIENER_NS_CHROMA_SUBSETS
    } else {
        WIENER_NS_LUMA_SUBSETS
    } - 1;
    let mut subset = 0usize;
    while subset < limit
        && read_lr_sym(
            cdfs,
            S::WienerNsLength {
                plane_ctx: plane.min(1),
            },
            symbols,
        )? != 0
    {
        subset = cadd("wiener_ns_subset", subset, 1)?;
    }
    let uv_sym = plane > 0 && subset > 0 && read_lr_sym(cdfs, S::WienerNsUvSym, symbols)? != 0;
    let (pi, n_coeffs) = (usize::from(plane > 0), coeff_count(plane));
    let (mut coeffs, mut j) = ([0i16; WIENER_NS_CHROMA_COEFFS], 0usize);
    while j < n_coeffs {
        if (WIENER_NS_TAPS_MASK[pi][subset] >> j) & 1 != 0 {
            let min = WIENER_NS_TAPS_MIN[pi][j];
            let ref_s = ref_coeffs[j]
                .checked_sub(min)
                .ok_or(ErrKind::CoordinateUnderflow {
                    coordinate: "wiener_ns_ref_symb",
                    base: ref_coeffs[j] as usize,
                    offset: min.unsigned_abs() as usize,
                })?;
            let ref_u =
                usize::try_from(ref_s).map_err(|_| ovf("wiener_ns_ref_symb", ref_s as usize, 0))?;
            let dec = read_wiener_ns_4part_wref(WIENER_NS_TAPS_K[pi][j], ref_u, cdfs, symbols)?;
            let val =
                i32::try_from(dec).map_err(|_| ovf("wiener_ns_coeff", dec, 0))? + i32::from(min);
            coeffs[j] = i16::try_from(val)
                .map_err(|_| ovf("wiener_ns_coeff", dec, min.unsigned_abs() as usize))?;
        }
        if plane > 0 && j >= WIENER_NS_SHORT_COEFFS && uv_sym {
            let nj = cadd("wiener_ns_coeff_index", j, 1)?;
            if nj < n_coeffs {
                coeffs[nj] = coeffs[j];
            }
            j = cadd("wiener_ns_coeff_index", j, 2)?;
        } else {
            j = cadd("wiener_ns_coeff_index", j, 1)?;
        }
    }
    add_filter_to_bank(state, plane, coeffs)?;
    Ok(coeffs)
}

fn bank_ref_index(state: &WienerNsUnitFilterState, plane: usize, ref_last: usize) -> Res<usize> {
    let sz = state.bank_size[plane];
    if sz == 0 {
        return Ok(0);
    }
    if ref_last >= sz {
        return Err(ovf("wiener_ns_bank_ref", ref_last, sz));
    }
    let ptr = state.bank_ptr[plane];
    if ptr < ref_last {
        csub(
            "wiener_ns_bank_ref_index",
            cadd("wiener_ns_bank_ref_index", ptr, LR_BANK_SIZE)?,
            ref_last,
        )
    } else {
        csub("wiener_ns_bank_ref_index", ptr, ref_last)
    }
}

fn add_filter_to_bank(
    state: &mut WienerNsUnitFilterState,
    plane: usize,
    coeffs: [i16; WIENER_NS_CHROMA_COEFFS],
) -> Res<()> {
    if state.bank_size[plane] < LR_BANK_SIZE {
        state.bank_ptr[plane] = state.bank_size[plane];
        state.bank_size[plane] = cadd("wiener_ns_bank_size", state.bank_size[plane], 1)?;
    } else {
        state.bank_ptr[plane] =
            cadd("wiener_ns_bank_ptr", state.bank_ptr[plane], 1)? % LR_BANK_SIZE;
    }
    state.bank[plane][state.bank_ptr[plane]] = coeffs;
    Ok(())
}

fn read_wiener_ns_4part_wref(
    k: u8,
    ref_symb: usize,
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
) -> Res<usize> {
    let (base, nbits) = (
        usize::from(read_lr_sym(cdfs, S::WienerNsBase, symbols)?),
        usize::from(k),
    );
    let b0 = csub("wiener_ns_4part_bits", nbits, 3)?;
    let (bits, off) = match base {
        0 => (b0, 0),
        1 => (b0, cshl("wiener_ns_4part_offset", 1, b0)?),
        2 => (nbits - 2, cshl("wiener_ns_4part_offset", 1, nbits - 2)?),
        3 => (nbits - 1, cshl("wiener_ns_4part_offset", 1, nbits - 1)?),
        _ => return Err(ovf("wiener_ns_4part_part", base, 0)),
    };
    let bits = u32::try_from(bits).map_err(|_| ovf("wiener_ns_4part_bits", nbits, 0))?;
    let lit = usize::try_from(symbols.read_literal(bits)?)
        .map_err(|_| ovf("wiener_ns_4part_literal", nbits, 0))?;
    inverse_recenter_finite_nonneg(
        cshl("wiener_ns_4part_range", 1, nbits)?,
        ref_symb,
        cadd("wiener_ns_4part_symbol", lit, off)?,
    )
}
