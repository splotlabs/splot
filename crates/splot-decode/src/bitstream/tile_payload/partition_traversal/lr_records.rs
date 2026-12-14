// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Loop-restoration selection and source-block records.

use super::lr_syntax::{MI_SIZE, WIENER_NS_CHROMA_COEFFS, WienerNsUnitFilterState};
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
        pub restoration_type: LrUnitRestorationType, pub(crate) plane: usize,
        pub(crate) unit_row: usize, pub(crate) unit_col: usize,
        pub(crate) unit_filter_index: Option<usize>, pub(crate) tile_mi_row_start: usize,
        pub(crate) tile_mi_row_end: usize, pub(crate) tile_mi_col_end: usize,
        pub x: usize, pub y: usize, pub width: usize, pub height: usize,
        pub(crate) luma_start_x: usize, pub(crate) luma_end_x: usize,
        pub(crate) luma_start_y: usize, pub(crate) luma_end_y: usize,
        pub(crate) luma_stripe_start_y: usize, pub(crate) luma_stripe_end_y: usize,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct WienerNsLrUnitFilter {
        pub(crate) plane: usize, pub(crate) unit_row: usize, pub(crate) unit_col: usize,
        pub(crate) coeff_count: usize, pub(crate) coeffs: [i16; WIENER_NS_CHROMA_COEFFS],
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

impl WienerNsLrSourceBlock {
    fn merged_axis(&self, next: &Self, horiz: bool) -> Option<usize> {
        let (same_ortho, span, nspan) = if horiz {
            (
                self.y == next.y && self.height == next.height,
                (self.x, self.width),
                (next.x, next.width),
            )
        } else {
            (
                self.x == next.x && self.width == next.width,
                (self.y, self.height),
                (next.y, next.height),
            )
        };
        (self.domain_key() == next.domain_key()
            && same_ortho
            && span.0.checked_add(span.1) == Some(nspan.0))
        .then(|| span.1.checked_add(nspan.1))
        .flatten()
    }
    crate_getters! {
        pub(crate) fn merged_width_with(&self, next: &Self) -> Option<usize> => self.merged_axis(next, true);
        pub(crate) fn merged_height_with(&self, next: &Self) -> Option<usize> => self.merged_axis(next, false);
        fn domain_key(&self) -> (LrUnitRestorationType, [usize; 13]) => (self.restoration_type, [
            self.unit_col, self.unit_row, self.plane, self.unit_filter_index.unwrap_or(usize::MAX),
            self.tile_mi_row_start, self.tile_mi_row_end, self.tile_mi_col_end,
            self.luma_start_x, self.luma_end_x, self.luma_start_y, self.luma_end_y,
            self.luma_stripe_start_y, self.luma_stripe_end_y,
        ]);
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
        if let Some(last) = self.active_source_blocks.last_mut() {
            if let Some(width) = last.merged_width_with(&block) {
                last.width = width;
                return Ok(());
            }
            if let Some(height) = last.merged_height_with(&block) {
                last.height = height;
                return Ok(());
            }
        }
        push_limited(
            &mut self.active_source_blocks,
            block,
            "lr_active_source_blocks",
            limits,
        )
    }
    crate_getters! {
        pub(super) fn record_unit_filter(&mut self, filter: WienerNsLrUnitFilter, limits: DecodeLimits) -> Res<()> => push_limited(&mut self.unit_filters, filter, "lr_unit_filters", limits);
    }
}

#[inline]
pub(super) fn record_active_wiener_ns_source_blocks_for_unit(
    input: LrSourceBlockDerivation,
    limits: DecodeLimits,
    lr_activity: &mut WienerNsLrUnitActivity,
) -> Res<()> {
    let geom = lr_unit_geometry(input)?;
    let row_axis = UnitMiAxis {
        offset: geom.lr_row_offset,
        units: geom.unit_rows,
        unit_size: input.unit_size,
        sub: input.sub_y,
        bias: 8,
        mi_count: geom.mi_rows,
    };
    let col_axis = UnitMiAxis {
        offset: geom.lr_col_offset,
        units: geom.unit_cols,
        unit_size: input.unit_size,
        sub: input.sub_x,
        bias: 0,
        mi_count: geom.mi_cols,
    };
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
    #[derive(Clone, Copy)]
    struct LrUnitGeometry { unit_rows: usize, unit_cols: usize, lr_row_offset: usize, lr_col_offset: usize, mi_rows: usize, mi_cols: usize }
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

fn lr_unit_geometry(inp: LrSourceBlockDerivation) -> Res<LrUnitGeometry> {
    let tb = inp.tile_bounds;
    let mi_cols = csub("lr_source_mi_cols", tb.mi_col_end, tb.mi_col_start)?;
    let mi_rows = csub("lr_source_mi_rows", tb.mi_row_end, tb.mi_row_start)?;
    let frame_cols = cmul_sh("lr_source_frame_cols", mi_cols, MI_SIZE, inp.sub_x)?;
    let frame_rows = cmul_sh("lr_source_frame_rows", mi_rows, MI_SIZE, inp.sub_y)?;
    Ok(LrUnitGeometry {
        unit_rows: count_units_in_frame(inp.unit_size, frame_rows)?,
        unit_cols: count_units_in_frame(inp.unit_size, frame_cols)?,
        lr_row_offset: cmul_sh("lr_source_row_offset", tb.mi_row_start, MI_SIZE, inp.sub_y)?
            / inp.unit_size,
        lr_col_offset: cmul_sh("lr_source_col_offset", tb.mi_col_start, MI_SIZE, inp.sub_x)?
            / inp.unit_size,
        mi_rows,
        mi_cols,
    })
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
        plane: inp.plane,
        unit_row: inp.unit_row,
        unit_col: inp.unit_col,
        unit_filter_index: inp.unit_filter_index,
        tile_mi_row_start: tb.mi_row_start,
        tile_mi_row_end: tb.mi_row_end,
        tile_mi_col_end: tb.mi_col_end,
        x,
        y,
        width: MI_SIZE >> inp.sub_x,
        height: MI_SIZE >> inp.sub_y,
        luma_start_x,
        luma_end_x,
        luma_start_y,
        luma_end_y,
        luma_stripe_start_y,
        luma_stripe_end_y,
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
    fn stripe_runs_match_merged_per_row_blocks() {
        let lr = super::super::TilePartitionLoopRestorationState::NoSyntax;
        let features = super::super::PartitionFeatureFlags::new(true, true);
        for (rows, cols, across) in [(270, 480, false), (135, 240, true), (37, 21, false)] {
            let frame = TilePartitionFrameFacts::new(
                rows, cols, 12, 3, true, true, false, false, false, across, lr, features, 4,
            )
            .unwrap();
            for tile_bounds in [
                TilePartitionBounds::new(0..rows, 0..cols),
                TilePartitionBounds::new(rows / 3..rows, cols / 2..cols),
            ] {
                for (unit_size, sub) in [(64, 0), (128, 0), (32, 1), (64, 1), (256, 0)] {
                    for unit in 0..12 {
                        let input = LrSourceBlockDerivation {
                            restoration_type: LrUnitRestorationType::PcWiener,
                            plane: sub,
                            unit_size,
                            unit_row: unit,
                            unit_col: unit / 2,
                            unit_filter_index: None,
                            frame,
                            tile_bounds,
                            sub_x: sub,
                            sub_y: sub,
                        };
                        let mut runs = WienerNsLrUnitActivity::default();
                        record_active_wiener_ns_source_blocks_for_unit(
                            input,
                            DecodeLimits::default(),
                            &mut runs,
                        )
                        .unwrap();
                        let mut per_row = WienerNsLrUnitActivity::default();
                        let g = lr_unit_geometry(input).unwrap();
                        let axis = |offset, units, s, bias, mi_count| UnitMiAxis {
                            offset,
                            units,
                            unit_size,
                            sub: s,
                            bias,
                            mi_count,
                        };
                        let rows = axis(g.lr_row_offset, g.unit_rows, sub, 8, g.mi_rows).span(unit);
                        let cols =
                            axis(g.lr_col_offset, g.unit_cols, sub, 0, g.mi_cols).span(unit / 2);
                        if let (Some((r0, r1)), Some((c0, c1))) = (rows.unwrap(), cols.unwrap()) {
                            for row in tile_bounds.mi_row_start + r0..tile_bounds.mi_row_start + r1
                            {
                                let mut block =
                                    lr_source_block_for(input, row, tile_bounds.mi_col_start + c0)
                                        .unwrap();
                                block.width *= c1 - c0;
                                per_row
                                    .record_source_block(block, DecodeLimits::default())
                                    .unwrap();
                            }
                        }
                        assert_eq!(runs.active_source_blocks, per_row.active_source_blocks);
                    }
                }
            }
        }
    }

    #[test]
    fn unit_mi_span_inverts_the_mi_to_unit_map() {
        for unit_size in [16, 18, 32, 64, 128, 256, 512] {
            for (sub, bias, offset) in [(0, 0, 0), (1, 0, 3), (0, 8, 2), (1, 8, 0)] {
                for mi_count in (1..80).chain([270, 480]) {
                    let samples = (MI_SIZE * mi_count) >> sub;
                    let units = ((samples + (unit_size >> 1)) / unit_size).max(1);
                    let axis = UnitMiAxis {
                        offset,
                        units,
                        unit_size,
                        sub,
                        bias,
                        mi_count,
                    };
                    for unit in 0..offset + units + 2 {
                        let mapped: Vec<usize> = (0..mi_count)
                            .filter(|&mi| {
                                let local = ((MI_SIZE * mi + bias) >> sub) / unit_size;
                                offset + local.min(units - 1) == unit
                            })
                            .collect();
                        let expected = mapped.first().zip(mapped.last()).map(|(&s, &e)| (s, e + 1));
                        assert_eq!(axis.span(unit).ok().flatten(), expected);
                    }
                }
            }
        }
    }
}
