// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Loop-restoration selection and source-block records.

use splot_recon::{WIENER_NS_CHROMA_COEFFS, WIENER_NS_LUMA_COEFFS};

use super::lr_syntax::{MI_SIZE, WienerNsUnitFilterState};
use super::{
    DecodeLimitName, DecodeLimits, TilePartitionBounds, TilePartitionFrameFacts,
    TilePartitionTraversalError, checked_add as cadd, checked_mul as cmul,
    checked_mul_shifted as cmul_sh, checked_shl as cshl, checked_sub as csub,
};

type Res<T> = Result<T, TilePartitionTraversalError>;

pub_enums! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum LrUnitRestorationType { None, PcWiener, WienerNonsep }
}
impl LrUnitRestorationType {
    crate_getters! { pub(super) const fn is_active(self) -> bool => !matches!(self, Self::None); }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct WienerNsLrSourceBlock {
        pub restoration_type: LrUnitRestorationType, pub(crate) plane: u8,
        pub(crate) unit_row: u16, pub(crate) unit_col: u16,
        pub(crate) unit_filter_index: Option<u32>, pub(crate) tile_mi_row_start: u16,
        pub(crate) tile_mi_row_end: u16, pub(crate) tile_mi_col_end: u16,
        pub x: usize, pub y: usize, pub width: usize, pub height: usize,
        pub(crate) luma_start_x: u16, pub(crate) luma_end_x: u16,
        pub(crate) luma_start_y: u16, pub(crate) luma_end_y: u16,
        pub(crate) luma_stripe_start_y: u16, pub(crate) luma_stripe_end_y: u16,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct WienerNsLrUnitFilter {
        pub(crate) plane: u8, pub(crate) unit_row: u16, pub(crate) unit_col: u16,
        pub(crate) coeffs: [i16; WIENER_NS_CHROMA_COEFFS],
    }
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(super) struct WienerNsLrUnitActivity {
        pub(super) active_source_blocks: Vec<WienerNsLrSourceBlock>,
        pub(super) unit_filters: Vec<WienerNsLrUnitFilter>,
        pub(super) unit_filter_state: WienerNsUnitFilterState,
    }
    #[derive(Clone, Copy)]
    pub(super) struct LrSourceBlockDerivation {
        pub(super) restoration_type: LrUnitRestorationType, pub(super) plane: usize,
        pub(super) unit_size: usize, pub(super) unit_row: usize, pub(super) unit_col: usize,
        pub(super) unit_filter_index: Option<usize>, pub(super) frame: TilePartitionFrameFacts,
        pub(super) tile_bounds: TilePartitionBounds, pub(super) sub_x: usize, pub(super) sub_y: usize,
    }
}

impl WienerNsLrUnitFilter {
    crate_getters! {
        pub(crate) const fn coeff_count(plane: usize) -> usize => if plane > 0 { WIENER_NS_CHROMA_COEFFS } else { WIENER_NS_LUMA_COEFFS };
    }
}

impl WienerNsLrSourceBlock {
    fn merge(&mut self, next: Self) -> bool {
        let (x, y, width, height) = (next.x, next.y, next.width, next.height);
        if self.x.checked_add(self.width) == Some(x)
            && next == (Self { x, width, ..*self })
            && let Some(w) = self.width.checked_add(width)
        {
            self.width = w;
        } else if self.y.checked_add(self.height) == Some(y)
            && next == (Self { y, height, ..*self })
            && let Some(h) = self.height.checked_add(height)
        {
            self.height = h;
        } else {
            return false;
        }
        true
    }
}

fn push_limited<T>(vec: &mut Vec<T>, item: T, name: &'static str, limits: DecodeLimits) -> Res<()> {
    let next_len = cadd(name, vec.len(), 1)?;
    limits.ensure_allocation_len(DecodeLimitName::MaxLumaSamplesPerFrame, next_len as u64)?;
    vec.try_reserve(1)?;
    vec.push(item);
    Ok(())
}

impl WienerNsLrUnitActivity {
    #[inline]
    fn record_source_block(
        &mut self,
        block: WienerNsLrSourceBlock,
        limits: DecodeLimits,
    ) -> Res<()> {
        if self
            .active_source_blocks
            .last_mut()
            .is_some_and(|last| last.merge(block))
        {
            return Ok(());
        }
        push_limited(
            &mut self.active_source_blocks,
            block,
            "lr_active_source_blocks",
            limits,
        )
    }
    crate_getters! {
        pub(super) fn record_unit_filter(&mut self, plane: usize, row: usize, col: usize, coeffs: [i16; WIENER_NS_CHROMA_COEFFS], limits: DecodeLimits) -> Res<usize> => {
            let index = self.unit_filters.len();
            let filter = WienerNsLrUnitFilter { plane: plane.try_into()?, unit_row: row.try_into()?, unit_col: col.try_into()?, coeffs };
            push_limited(&mut self.unit_filters, filter, "lr_unit_filters", limits)?;
            Ok(index)
        };
    }
}

#[inline]
pub(super) fn record_active_wiener_ns_source_blocks_for_unit(
    input: LrSourceBlockDerivation,
    limits: DecodeLimits,
    lr_activity: &mut WienerNsLrUnitActivity,
) -> Res<()> {
    let (row_axis, col_axis) = lr_unit_axes(input)?;
    let (Some((row_start, row_end)), Some((col_start, col_end))) = (
        row_axis.span(input.unit_row)?,
        col_axis.span(input.unit_col)?,
    ) else {
        return Ok(());
    };
    let (cols, mut row) = (col_end - col_start, row_start);
    while row < row_end {
        let run_end = row_end.min(((row + 2) / 16 + 1) * 16 - 2);
        let mut block = lr_source_block_for(
            input,
            input.tile_bounds.mi_row_start + row,
            input.tile_bounds.mi_col_start + col_start,
        )?;
        block.width = cmul("lr_source_run_width", block.width, cols)?;
        block.height = cmul("lr_source_run_height", block.height, run_end - row)?;
        lr_activity.record_source_block(block, limits)?;
        row = run_end;
    }
    Ok(())
}

pub_structs! {
    struct UnitMiAxis { offset: usize, units: usize, unit_size: usize, sub: usize, bias: usize, mi_count: usize }
}
impl UnitMiAxis {
    fn span(&self, unit: usize) -> Res<Option<(usize, usize)>> {
        let Some(local) = unit.checked_sub(self.offset).filter(|&u| u < self.units) else {
            return Ok(None);
        };
        let first_mi = |idx: usize| -> Res<usize> {
            let sample = cshl(
                "lr_source_unit_sample",
                cmul("lr_source_unit_sample", idx, self.unit_size)?,
                self.sub,
            )?;
            Ok(sample
                .saturating_sub(self.bias)
                .div_ceil(MI_SIZE)
                .min(self.mi_count))
        };
        let start = first_mi(local)?;
        let end = if local + 1 == self.units {
            self.mi_count
        } else {
            first_mi(local + 1)?
        };
        Ok((start < end).then_some((start, end)))
    }
}

fn lr_unit_axes(inp: LrSourceBlockDerivation) -> Res<(UnitMiAxis, UnitMiAxis)> {
    let tb = inp.tile_bounds;
    let mi_cols = csub("lr_source_mi_cols", tb.mi_col_end, tb.mi_col_start)?;
    let mi_rows = csub("lr_source_mi_rows", tb.mi_row_end, tb.mi_row_start)?;
    let frame_cols = cmul_sh("lr_source_frame_cols", mi_cols, MI_SIZE, inp.sub_x)?;
    let frame_rows = cmul_sh("lr_source_frame_rows", mi_rows, MI_SIZE, inp.sub_y)?;
    let unit_size = inp.unit_size;
    let rows = UnitMiAxis {
        offset: cmul_sh("lr_source_row_offset", tb.mi_row_start, MI_SIZE, inp.sub_y)? / unit_size,
        units: count_units_in_frame(unit_size, frame_rows)?,
        unit_size,
        sub: inp.sub_y,
        bias: 8,
        mi_count: mi_rows,
    };
    let cols = UnitMiAxis {
        offset: cmul_sh("lr_source_col_offset", tb.mi_col_start, MI_SIZE, inp.sub_x)? / unit_size,
        units: count_units_in_frame(unit_size, frame_cols)?,
        unit_size,
        sub: inp.sub_x,
        bias: 0,
        mi_count: mi_cols,
    };
    Ok((rows, cols))
}

fn lr_source_block_for(
    inp: LrSourceBlockDerivation,
    row: usize,
    col: usize,
) -> Res<WienerNsLrSourceBlock> {
    let tb = inp.tile_bounds;
    let x = cmul_sh("lr_source_x", col, MI_SIZE, inp.sub_x)?;
    let y = cmul_sh("lr_source_y", row, MI_SIZE, inp.sub_y)?;
    let (sx_mi, ex_mi, sy_mi, ey_mi) = if inp.frame.disable_loopfilters_across_tiles {
        (
            tb.mi_col_start,
            tb.mi_col_end,
            tb.mi_row_start,
            tb.mi_row_end,
        )
    } else {
        (0, inp.frame.mi_cols, 0, inp.frame.mi_rows)
    };
    let luma_start_x = cmul("lr_luma_start_x", sx_mi, MI_SIZE)?;
    let luma_start_y = cmul("lr_luma_start_y", sy_mi, MI_SIZE)?;
    let luma_end_x = csub("lr_luma_end_x", cmul("lr_luma_end_x", ex_mi, MI_SIZE)?, 1)?;
    let luma_end_y = csub("lr_luma_end_y", cmul("lr_luma_end_y", ey_mi, MI_SIZE)?, 1)?;
    let luma_y = cmul(
        "lr_source_luma_y",
        csub("lr_source_local_row", row, tb.mi_row_start)?,
        MI_SIZE,
    )?;
    let stripe_num = cadd("lr_source_stripe_num", luma_y, 8)? / 64;
    let stripe_base = cadd(
        "lr_source_stripe_base",
        cmul("lr_source_stripe_base", tb.mi_row_start, MI_SIZE)?,
        cmul("lr_source_stripe_base", stripe_num, 64)?,
    )?;
    let luma_stripe_start_y = stripe_base
        .checked_sub(8)
        .map_or(luma_start_y, |s| luma_start_y.max(s));
    let luma_stripe_end_y = luma_end_y.min(cadd("lr_source_stripe_end_y", stripe_base, 55)?);
    Ok(WienerNsLrSourceBlock {
        restoration_type: inp.restoration_type,
        plane: inp.plane.try_into()?,
        unit_row: inp.unit_row.try_into()?,
        unit_col: inp.unit_col.try_into()?,
        unit_filter_index: inp.unit_filter_index.map(u32::try_from).transpose()?,
        tile_mi_row_start: tb.mi_row_start.try_into()?,
        tile_mi_row_end: tb.mi_row_end.try_into()?,
        tile_mi_col_end: tb.mi_col_end.try_into()?,
        x,
        y,
        width: MI_SIZE >> inp.sub_x,
        height: MI_SIZE >> inp.sub_y,
        luma_start_x: luma_start_x.try_into()?,
        luma_end_x: luma_end_x.try_into()?,
        luma_start_y: luma_start_y.try_into()?,
        luma_end_y: luma_end_y.try_into()?,
        luma_stripe_start_y: luma_stripe_start_y.try_into()?,
        luma_stripe_end_y: luma_stripe_end_y.try_into()?,
    })
}

crate_getters! {
    pub(super) fn count_units_in_frame(unit_size: usize, frame_size: usize) -> Res<usize> => Ok((cadd("lr_count_units", frame_size, unit_size >> 1)? / unit_size).max(1));
    pub(super) fn ceil_unit_index(value: usize, unit_size: usize) -> Res<usize> => Ok(cadd("lr_unit_ceil", value, unit_size.saturating_sub(1))? / unit_size);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stripe_runs_and_unit_mi_span_invariants() {
        assert!(size_of::<WienerNsLrSourceBlock>() <= 64);
        let lr = super::super::TilePartitionLoopRestorationState::NoSyntax;
        let feats = super::super::PartitionFeatureFlags::new(true, true);
        let cases = [
            (270, 480, false),
            (135, 240, true),
            (37, 21, false),
            (16_384, 16, false),
        ];
        for (rows, cols, across) in cases {
            let frame = TilePartitionFrameFacts::new(
                rows, cols, 12, 3, true, true, false, false, false, across, lr, feats, 4,
            )
            .unwrap();
            let tbs = [
                TilePartitionBounds::new(0..rows, 0..cols),
                TilePartitionBounds::new(rows / 3..rows, cols / 2..cols),
            ];
            for tile_bounds in tbs {
                for (unit_size, sub) in [(64, 0), (128, 0), (32, 1), (64, 1), (256, 0)] {
                    for u in 0..12 {
                        let inp = LrSourceBlockDerivation {
                            restoration_type: LrUnitRestorationType::PcWiener,
                            plane: sub,
                            unit_size,
                            unit_row: u,
                            unit_col: u / 2,
                            unit_filter_index: None,
                            frame,
                            tile_bounds,
                            sub_x: sub,
                            sub_y: sub,
                        };
                        if rows == 16_384 && u == 0 && sub == 0 {
                            let last = lr_source_block_for(inp, rows - 1, tile_bounds.mi_col_start)
                                .unwrap();
                            assert_eq!(last.luma_end_y, u16::MAX);
                            assert_eq!(last.luma_stripe_end_y, u16::MAX);
                        }
                        let mut runs = WienerNsLrUnitActivity::default();
                        let mut per_row = WienerNsLrUnitActivity::default();
                        let lim = DecodeLimits::default();
                        record_active_wiener_ns_source_blocks_for_unit(inp, lim, &mut runs)
                            .unwrap();
                        let (ra, ca) = lr_unit_axes(inp).unwrap();
                        let (rs, cs) = (ra.span(u).unwrap(), ca.span(u / 2).unwrap());
                        if let (Some((r0, r1)), Some((c0, c1))) = (rs, cs) {
                            let c = tile_bounds.mi_col_start + c0;
                            for row in tile_bounds.mi_row_start + r0..tile_bounds.mi_row_start + r1
                            {
                                let mut blk = lr_source_block_for(inp, row, c).unwrap();
                                blk.width *= c1 - c0;
                                per_row.record_source_block(blk, lim).unwrap();
                            }
                        }
                        assert_eq!(runs.active_source_blocks, per_row.active_source_blocks);
                    }
                }
            }
        }
        for unit_size in [16, 18, 32, 64, 128, 256, 512] {
            for (sub, bias, offset) in [(0, 0, 0), (1, 0, 3), (0, 8, 2), (1, 8, 0)] {
                for mi_count in (1..80).chain([270, 480]) {
                    let units =
                        ((((MI_SIZE * mi_count) >> sub) + (unit_size >> 1)) / unit_size).max(1);
                    let ax = UnitMiAxis {
                        offset,
                        units,
                        unit_size,
                        sub,
                        bias,
                        mi_count,
                    };
                    for u in 0..offset + units + 2 {
                        let mapped: Vec<_> = (0..mi_count)
                            .filter(|&mi| {
                                offset + (((MI_SIZE * mi + bias) >> sub) / unit_size).min(units - 1)
                                    == u
                            })
                            .collect();
                        let exp = mapped.first().zip(mapped.last()).map(|(&s, &e)| (s, e + 1));
                        assert_eq!(ax.span(u).ok().flatten(), exp);
                    }
                }
            }
        }
    }
}
