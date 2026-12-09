// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20.4 pixel-classified Wiener filtering.

use fearless_simd::{Simd, SimdBase, i16x16, i32x4, i32x8, i64x2, prelude::*, u16x16};
use splot_tables::tables::loop_restoration::{
    PC_WIENER_FILTERS, PC_WIENER_LUT_TO_CLASS, PC_WIENER_SUB_CLASSIFY, PC_WIENER_SUB_CLASSIFY2,
};

use crate::PlaneId;
use crate::dequant::quantizer_value;
use crate::intra_dc_math::validate_sample_type;
use crate::loop_restoration::{row_slice, rows_cover};
use crate::math::{round2_i32, round2_signed_i32};
use crate::sample_range::{CheckedRows, u16_samples_exceed_with};
use crate::wienerns_filter::eight_bit::ByteLaneOutput;
use crate::wienerns_filter::{FlatChunks, LumaSimdOutput, LumaSimdSource};
use crate::{BitDepth, ReconError, ReconSample, Result};
use splot_core::simd::SimdBackend;

/// AV2 § 3 `PC_WIENER_NUM_FEATURES`.
pub const PC_WIENER_NUM_FEATURES: usize = 4;
/// Feature points per side of § 7.20.4 `get_box_features`.
pub const PC_WIENER_FEATURE_WINDOW_SIDE: usize = 6;
const PC_WIENER_WINDOW_POINTS: usize =
    PC_WIENER_FEATURE_WINDOW_SIDE * PC_WIENER_FEATURE_WINDOW_SIDE;
/// Entries in § 9.8 `Pc_Wiener_Lut_To_Class`.
pub const PC_WIENER_LUT_INPUTS: usize = 4096;
/// Number of § 9.8 PC-Wiener LUT classes.
pub const PC_WIENER_LUT_CLASSES: usize = 256;
/// Number of § 9.8 PC-Wiener filter classes.
pub const PC_WIENER_FULL_CLASSES: usize = 64;
const PC_WIENER_BLOCK_SIZE: usize = 4;
/// Maximum absolute § 7.20.4 PC-Wiener filter-tap offset.
pub const PC_WIENER_FILTER_TAP_RADIUS: usize = 3;
/// Maximum § 7.20.4 classification read radius.
pub const PC_WIENER_CLASSIFY_READ_RADIUS: usize = 5;
const PC_WIENER_PREC_FEATURE: u32 = 14;
const QUANT_TABLE_BITS: u32 = 3;
const PC_WIENER_LEAD: isize = 1;
const PC_WIENER_NORMALIZER: [i32; PC_WIENER_NUM_FEATURES + 1] = [0, 3739, 3273, 3074, 7];
const PC_WIENER_PREC_BITS: u32 = 7;
const PC_WIENER_CONFIG: [(isize, isize); 12] = [
    (1, 0),
    (0, 1),
    (2, 0),
    (0, 2),
    (1, 1),
    (-1, 1),
    (2, 1),
    (2, -1),
    (1, 2),
    (1, -2),
    (3, 0),
    (0, 3),
];
const MODE_WEIGHTS: [[i32; 3]; PC_WIENER_NUM_FEATURES] = [
    [-527, 15325, 321],
    [26436, -17705, 17905],
    [366, -147, -194],
    [202, -267, -179],
];
const MODE_OFFSETS: [i32; PC_WIENER_NUM_FEATURES] = [-547, -21565, -573, -680];

/// Caller-resolved parameters for AV2 § 7.20.4 skip-filter classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PcWienerClassifyParams {
    pub x: isize,
    pub y: isize,
    pub bit_depth: BitDepth,
    pub base_q_idx: u32,
    pub block_start_x: usize,
    pub block_end_x: usize,
    pub luma_stripe_start_y: usize,
    pub luma_stripe_end_y: usize,
    pub tile_start_y: usize,
    pub tile_end_y: usize,
}

/// Clipped AV2 § 7.20.4 `LrTxSkip` lookup run: grid row `row`, columns `col..col + len`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PcWienerTxSkipRun {
    pub x: usize,
    pub y: usize,
    pub row: usize,
    pub col: usize,
    pub len: usize,
}

/// Reusable working storage for padded PC-Wiener grid classification.
#[derive(Debug)]
pub struct PcWienerClassifyScratch {
    feature_rows: Vec<u16>,
    skip_sums: Vec<u8>,
    qval_cache_key: Option<(u32, BitDepth)>,
    qval_offsets: QvalOffsetsCache,
    luts: [SubclassLut; 2],
    recent_lut: bool,
}

impl Default for PcWienerClassifyScratch {
    fn default() -> Self {
        Self {
            feature_rows: Vec::new(),
            skip_sums: Vec::new(),
            qval_cache_key: None,
            qval_offsets: [[0; PC_WIENER_NUM_FEATURES]; QVAL_CACHE_LEN],
            luts: [(None, [0; PC_WIENER_LUT_INPUTS]); 2],
            recent_lut: false,
        }
    }
}

/// Caller-resolved parameters for AV2 § 7.20.4 PC-Wiener block filtering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[allow(missing_docs)]
pub struct PcWienerFilter<'a> {
    pub width: usize,
    pub height: usize,
    pub output_stride: usize,
    pub bit_depth: BitDepth,
    pub filter_set_index: usize,
    pub subclasses: &'a [u8],
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
#[inline]
pub(crate) fn pc_wiener_classify_grid_padded_classes_into<'a, 'g, T, FT>(
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    source: (&[&[T]], usize, isize, isize),
    tx_skip: FT,
    subclasses: &'static [u8; PC_WIENER_LUT_CLASSES],
    scratch: &mut PcWienerClassifyScratch,
    output: &'a mut Vec<u8>,
) -> Result<&'a [u8]>
where
    T: ReconSample,
    FT: FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
{
    pc_wiener_classify_grid_padded_classes_into_with(
        crate::test_backend(),
        params,
        cell_cols,
        cell_rows,
        source,
        tx_skip,
        subclasses,
        scratch,
        output,
    )
}

/// Executes padded PC-Wiener classification using startup-selected `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
#[inline]
pub fn pc_wiener_classify_grid_padded_classes_into_with<'a, 'g, T, FT>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    source: (&[&[T]], usize, isize, isize),
    tx_skip: FT,
    subclasses: &'static [u8; PC_WIENER_LUT_CLASSES],
    scratch: &mut PcWienerClassifyScratch,
    output: &'a mut Vec<u8>,
) -> Result<&'a [u8]>
where
    T: ReconSample,
    FT: FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
{
    pc_wiener_classify_grid_padded_classes_impl::<true, _, _>(
        backend, params, cell_cols, cell_rows, source, tx_skip, subclasses, scratch, output,
    )
}

/// [`pc_wiener_classify_grid_padded_classes_into_with`] on rows [`CheckedRows`] already range-checked, skipping the source scan.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage, or when `source` was checked against another bit depth.
#[expect(clippy::too_many_arguments)]
#[inline]
pub fn pc_wiener_classify_grid_padded_classes_checked_into_with<'a, 'g, T, FT>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    (source, col, origin_x, origin_y): (CheckedRows<'_, T>, usize, isize, isize),
    tx_skip: FT,
    subclasses: &'static [u8; PC_WIENER_LUT_CLASSES],
    scratch: &mut PcWienerClassifyScratch,
    output: &'a mut Vec<u8>,
) -> Result<&'a [u8]>
where
    T: ReconSample,
    FT: FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
{
    let rows = source.for_depth(params.bit_depth)?;
    pc_wiener_classify_grid_padded_classes_impl::<false, _, _>(
        backend,
        params,
        cell_cols,
        cell_rows,
        (rows, col, origin_x, origin_y),
        tx_skip,
        subclasses,
        scratch,
        output,
    )
}

#[expect(clippy::too_many_arguments)]
fn pc_wiener_classify_grid_padded_classes_impl<'a, 'g, const VALIDATE: bool, T, FT>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    source: (&[&[T]], usize, isize, isize),
    mut tx_skip: FT,
    subclasses: &'static [u8; PC_WIENER_LUT_CLASSES],
    scratch: &mut PcWienerClassifyScratch,
    output: &'a mut Vec<u8>,
) -> Result<&'a [u8]>
where
    T: ReconSample,
    FT: FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
{
    let cached = |lut: &SubclassLut| lut.0.is_some_and(|key| core::ptr::eq(key, subclasses));
    if !cached(&scratch.luts[usize::from(scratch.recent_lut)]) {
        scratch.recent_lut = !scratch.recent_lut;
        let slot = &mut scratch.luts[usize::from(scratch.recent_lut)];
        if !cached(slot) {
            let (key, lut) = slot;
            for (entry, &class) in lut.iter_mut().zip(&PC_WIENER_LUT_TO_CLASS) {
                *entry = subclasses[usize::from(class)];
            }
            *key = Some(subclasses);
        }
    }
    let lut = &scratch.luts[usize::from(scratch.recent_lut)].1;
    output.clear();
    validate_sample_type::<T>(params.bit_depth)?;
    validate_params(params)?;
    if cell_cols == 0 || cell_rows == 0 {
        return Ok(output);
    }
    let geo = classify_grid_geometry(params, cell_cols, cell_rows)?;
    let region = padded_source_region(source, &geo)?;
    if VALIDATE {
        validate_padded_u16_source(backend, region, &geo, params.bit_depth)?;
    }
    let key = (params.base_q_idx, params.bit_depth);
    if scratch.qval_cache_key != Some(key) {
        prepare_qval_offsets_cache(
            params.base_q_idx,
            params.bit_depth,
            &mut scratch.qval_offsets,
        )?;
        scratch.qval_cache_key = Some(key);
    }
    macro_rules! classify_rows {
        ($cast:expr) => {
            classify_grid_from_cache(
                backend,
                params,
                cell_cols,
                cell_rows,
                &geo,
                |row| {
                    row_slice(region.0, region.1, row, geo.source_width)
                        .and_then($cast)
                        .ok_or(ReconError::BufferLengthMismatch {
                            expected: geo.source_width,
                            actual: 0,
                        })
                },
                &mut scratch.feature_rows,
                &mut scratch.skip_sums,
                &scratch.qval_offsets,
                lut,
                output,
                &mut tx_skip,
            )
        };
    }
    let result = if T::u8_slice(&[]).is_some() {
        classify_rows!(T::u8_slice)
    } else {
        classify_rows!(T::u16_slice)
    };
    if let Err(error) = result {
        output.clear();
        return Err(error);
    }
    Ok(output)
}

struct ClassifyGridGeometry {
    feature_width: usize,
    feature_start_x: isize,
    block_end_plus_two: isize,
    source_start_x: isize,
    source_start_y: isize,
    source_width: usize,
    source_height: usize,
}

fn overflow(context: &'static str) -> ReconError {
    ReconError::ArithmeticOverflow { context }
}

fn classify_grid_geometry(
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
) -> Result<ClassifyGridGeometry> {
    let feature_span = |cells: usize, ctx: &'static str| {
        (cells - 1)
            .checked_mul(PC_WIENER_BLOCK_SIZE)
            .and_then(|s| s.checked_add(PC_WIENER_FEATURE_WINDOW_SIDE))
            .ok_or(overflow(ctx))
    };
    let feature_width = feature_span(cell_cols, "PC-Wiener feature-grid width")?;
    let feature_height = feature_span(cell_rows, "PC-Wiener feature-grid height")?;
    let feature_start_x = coordinate_add(params.x, -PC_WIENER_LEAD, "PC-Wiener grid x")?;
    let feature_start_y = coordinate_add(params.y, -PC_WIENER_LEAD, "PC-Wiener grid y")?;
    let feature_last_x = coordinate_add(
        feature_start_x,
        usize_to_isize(feature_width - 1, "PC-Wiener feature-grid last column")?,
        "PC-Wiener feature-grid last x",
    )?;
    let block_end_plus_two = usize_to_isize(
        params
            .block_end_x
            .checked_add(2)
            .ok_or(overflow("PC-Wiener block end plus two"))?,
        "PC-Wiener block end plus two",
    )?;
    let source_start_x = coordinate_add(
        feature_start_x.min(block_end_plus_two),
        -1,
        "PC-Wiener source-grid start x",
    )?;
    let source_last_x = coordinate_add(
        feature_last_x.min(block_end_plus_two),
        1,
        "PC-Wiener source-grid last x",
    )?;
    let source_width = source_last_x
        .checked_sub(source_start_x)
        .and_then(|s| usize::try_from(s).ok())
        .and_then(|s| s.checked_add(1))
        .ok_or(overflow("PC-Wiener source-grid width"))?;
    Ok(ClassifyGridGeometry {
        feature_width,
        feature_start_x,
        block_end_plus_two,
        source_start_x,
        source_start_y: coordinate_add(feature_start_y, -1, "PC-Wiener source-grid start y")?,
        source_width,
        source_height: feature_height
            .checked_add(2)
            .ok_or(overflow("PC-Wiener source-grid height"))?,
    })
}

fn padded_source_region<'a, T: ReconSample>(
    (rows, col, origin_x, origin_y): (&'a [&'a [T]], usize, isize, isize),
    geo: &ClassifyGridGeometry,
) -> Result<(&'a [&'a [T]], usize)> {
    let region_col = geo
        .source_start_x
        .checked_sub(origin_x)
        .and_then(|c| usize::try_from(c).ok())
        .and_then(|c| col.checked_add(c))
        .ok_or(ReconError::InvalidBounds {
            context: "PC-Wiener padded source column",
        })?;
    let region_row = geo
        .source_start_y
        .checked_sub(origin_y)
        .and_then(|r| usize::try_from(r).ok())
        .ok_or(ReconError::InvalidBounds {
            context: "PC-Wiener padded source row",
        })?;
    let sliced = rows
        .get(region_row..)
        .filter(|s| rows_cover(s, region_col, geo.source_height, geo.source_width))
        .ok_or(ReconError::InvalidBounds {
            context: "PC-Wiener padded source rows",
        })?;
    Ok((sliced, region_col))
}

fn validate_padded_u16_source<T: ReconSample>(
    backend: SimdBackend,
    (rows, col): (&[&[T]], usize),
    geo: &ClassifyGridGeometry,
    bit_depth: BitDepth,
) -> Result<()> {
    let max_sample = bit_depth.max_sample();
    for row in 0..geo.source_height {
        let Some(row_samples) = row_slice(rows, col, row, geo.source_width).and_then(T::u16_slice)
        else {
            continue;
        };
        if u16_samples_exceed_with(backend, row_samples, max_sample)
            && let Some(c) = row_samples.iter().position(|&value| value > max_sample)
        {
            return Err(ReconError::SampleOutOfRange {
                plane: crate::PlaneId::Y,
                sample_index: row * geo.source_width + c,
                value: row_samples[c],
                max: max_sample,
            });
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn classify_grid_from_cache<'s, 'g, T, FR, FT>(
    backend: SimdBackend,
    params: &PcWienerClassifyParams,
    cell_cols: usize,
    cell_rows: usize,
    geo: &ClassifyGridGeometry,
    source_row: FR,
    feature_rows: &mut Vec<u16>,
    skip_sums: &mut Vec<u8>,
    offsets_cache: &QvalOffsetsCache,
    lut: &[u8; PC_WIENER_LUT_INPUTS],
    output: &mut Vec<u8>,
    tx_skip: &mut FT,
) -> Result<()>
where
    T: LumaSimdSource + 's,
    FR: Fn(usize) -> Result<&'s [T]>,
    FT: FnMut(PcWienerTxSkipRun) -> Result<&'g [u8]>,
{
    let cell_count = checked_area(
        cell_cols,
        cell_rows,
        "PC-Wiener classification-grid cell count",
    )?;
    output
        .try_reserve_exact(cell_count)
        .map_err(|_| ReconError::WorkspaceAllocationFailed {
            plane: PlaneId::Y,
            context: "PC-Wiener classification-grid",
        })?;
    output.resize(cell_count, 0);
    let first_x = usize::try_from(params.x)
        .ok()
        .filter(|x| x.is_multiple_of(4));
    if first_x.is_none_or(|x| {
        (x >> 6) << 6 != params.block_start_x
            || params.block_end_x < ((x + 4 * (cell_cols - 1)) >> 6) << 6
    }) {
        return Err(ReconError::InvalidBounds {
            context: "PC-Wiener block span",
        });
    }
    let skip_sums = tx_skip::window_sums(
        backend, params, cell_cols, cell_rows, true, tx_skip, skip_sums,
    )?;
    let skip_stride = tx_skip::sums_stride(cell_cols);
    let plan = PooledPlan::new(geo.feature_width / 2, pooled_feature_columns(geo)?);
    let plane_width = 16 * (cell_cols.div_ceil(8) + 1);
    let row_count = 9 * plane_width;
    feature_rows
        .try_reserve_exact(row_count.saturating_sub(feature_rows.len()))
        .map_err(|_| ReconError::WorkspaceAllocationFailed {
            plane: PlaneId::Y,
            context: "PC-Wiener feature rows",
        })?;
    feature_rows.resize(row_count, 0);
    let feature_buf = &mut feature_rows[..row_count];
    let out_buf = &mut output[..cell_count];
    let tables = (offsets_cache, lut);
    let rows_missing = || ReconError::BufferLengthMismatch {
        expected: row_count,
        actual: 0,
    };
    splot_core::with_simd!(backend, simd => {
        let build_row = |buf: &mut [u16], slot: usize, pooled_row: usize| -> Result<()> {
            let rows = [
                source_row(2 * pooled_row)?,
                source_row(2 * pooled_row + 1)?,
                source_row(2 * pooled_row + 2)?,
                source_row(2 * pooled_row + 3)?,
            ];
            let planes = buf
                .get_mut(3 * slot * plane_width..(3 * slot + 3) * plane_width)
                .ok_or_else(rows_missing)?;
            let (vertical, rest) = planes.split_at_mut(plane_width);
            let (anti_diag, diag) = rest.split_at_mut(plane_width);
            pooled_feature_row(simd, rows, [vertical, anti_diag, diag], &plan)
                .ok_or_else(rows_missing)
        };
        build_row(feature_buf, 0, 0)?;
        for (cell_row, (cells, row_sums)) in out_buf
            .chunks_mut(cell_cols)
            .zip(skip_sums.chunks(skip_stride))
            .enumerate()
        {
            build_row(feature_buf, 2, 2 * cell_row + 1)?;
            build_row(feature_buf, (cell_row + 1) & 1, 2 * cell_row + 2)?;
            let (outer, window) = feature_buf.split_at_mut(6 * plane_width);
            window_rows(simd, outer, window);
            classify_cells(simd, window, row_sums, tables, params.bit_depth, cells)
                .ok_or_else(rows_missing)?;
        }
        Ok(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn window_rows<S: Simd>(simd: S, outer: &[u16], window: &mut [u16]) {
    let (a, b) = outer.split_at(outer.len() / 2);
    for ((out, a), b) in window
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .zip(a.as_chunks::<16>().0)
        .zip(b.as_chunks::<16>().0)
    {
        let sum = u16x16::from_slice(simd, a) + u16x16::from_slice(simd, b);
        (sum + u16x16::from_slice(simd, out)).store_array(out);
    }
}

#[inline(always)]
fn classify_cells<S: Simd>(
    simd: S,
    window: &[u16],
    skips: &[u8],
    tables: (&QvalOffsetsCache, &[u8; PC_WIENER_LUT_INPUTS]),
    bit_depth: BitDepth,
    cells: &mut [u8],
) -> Option<()> {
    const EVENS: [i16; 16] = [1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0];
    let weights: [_; 3] = core::array::from_fn(|feature| {
        let scale = PC_WIENER_NORMALIZER[feature + 1] as i16;
        let evens = EVENS.map(|even| even * scale);
        (i16x16::splat(simd, scale), i16x16::from_slice(simd, &evens))
    });
    let width = window.len() / 3;
    let groups = |feature: usize| {
        window
            .get(feature * width..(feature + 1) * width)
            .map(|row| row.as_chunks::<16>().0.windows(2))
    };
    let (Some(vertical), Some(anti_diag), Some(diag)) = (groups(0), groups(1), groups(2)) else {
        return None;
    };
    for ((cells, skips), ((vertical, anti_diag), diag)) in cells
        .chunks_mut(8)
        .zip(skips.as_chunks::<8>().0)
        .zip(vertical.zip(anti_diag).zip(diag))
    {
        let mut sums = [i32x8::splat(simd, 0); 3];
        for ((sum, lanes), (pair_weight, even_weight)) in sums
            .iter_mut()
            .zip([vertical, anti_diag, diag])
            .zip(weights)
        {
            let lanes = lanes.as_flattened().first_chunk::<18>()?;
            let pairs = u16x16::from_slice(simd, &lanes[..16]);
            let next = u16x16::from_slice(simd, &lanes[2..]);
            *sum = simd.pairwise_dot_product_i16x16(pairs.bitcast(), pair_weight)
                + simd.pairwise_dot_product_i16x16(next.bitcast(), even_weight);
        }
        finish_class_lanes(simd, sums, *skips, tables, bit_depth, cells);
    }
    Some(())
}

type SubclassLut = (
    Option<&'static [u8; PC_WIENER_LUT_CLASSES]>,
    [u8; PC_WIENER_LUT_INPUTS],
);

pub(super) fn check_tx_skip_cells(_run: PcWienerTxSkipRun, cells: &[u8]) -> Result<()> {
    match cells.iter().position(|&value| value > 1) {
        Some(_) => Err(ReconError::InvalidParameter {
            context: "PC-Wiener tx_skip",
        }),
        None => Ok(()),
    }
}

fn pooled_feature_columns(geo: &ClassifyGridGeometry) -> Result<[usize; 2]> {
    let linear_cols = if geo.feature_start_x > geo.block_end_plus_two {
        0
    } else {
        geo.block_end_plus_two
            .checked_sub(geo.feature_start_x)
            .and_then(|span| usize::try_from(span).ok())
            .and_then(|span| span.checked_add(1))
            .map_or(geo.feature_width, |cols| cols.min(geo.feature_width))
    };
    let clamped_center = geo
        .block_end_plus_two
        .checked_sub(geo.source_start_x)
        .and_then(|col| usize::try_from(col).ok())
        .ok_or(ReconError::ArithmeticOverflow {
            context: "PC-Wiener source-grid center column",
        })?;
    Ok([linear_cols, clamped_center])
}

struct PooledPlan {
    reach: usize,
    tails: [Option<(usize, bool)>; 2],
    linear: usize,
    width: usize,
    center: usize,
}

impl PooledPlan {
    fn new(width: usize, [linear_cols, center]: [usize; 2]) -> Self {
        let linear = linear_cols.clamp(1, 2 * width) / 2;
        let mut covered = linear / 16 * 16;
        let mut tails = [None; 2];
        for tail in &mut tails {
            if covered >= linear {
                break;
            }
            let wide = linear >= 16 && linear - covered > 8;
            let start = covered.min(linear.saturating_sub(if wide { 16 } else { 8 }));
            *tail = Some((start, wide));
            covered = start + if wide { 16 } else { 8 };
        }
        Self {
            reach: 2 * linear + 2,
            tails,
            linear,
            width,
            center,
        }
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pooled_feature_row<'a, S: Simd, T: LumaSimdSource>(
    simd: S,
    rows: [&'a [T]; 4],
    mut planes: [&mut [u16]; 3],
    plan: &PooledPlan,
) -> Option<()> {
    let linear = rows.map(|row| row.get(..plan.reach));
    let [Some(r0), Some(r1), Some(r2), Some(r3)] = linear else {
        return None;
    };
    let blocks = |row: &'a [T]| row.windows(34).step_by(32);
    let [vertical, anti_diag, diag] = &mut planes;
    let sources = blocks(r0).zip(blocks(r1)).zip(blocks(r2)).zip(blocks(r3));
    let targets = (vertical.as_chunks_mut::<16>().0.iter_mut())
        .zip(anti_diag.as_chunks_mut::<16>().0)
        .zip(diag.as_chunks_mut::<16>().0);
    for ((((r0, r1), r2), r3), ((vertical, anti_diag), diag)) in sources.zip(targets) {
        if let (Some(r0), Some(r1), Some(r2), Some(r3)) = (
            r0.first_chunk::<34>(),
            r1.first_chunk::<34>(),
            r2.first_chunk::<34>(),
            r3.first_chunk::<34>(),
        ) {
            pooled_lanes(simd, [r0, r1, r2, r3], [vertical, anti_diag, diag]);
        }
    }
    for &(start, wide) in plan.tails.iter().flatten() {
        let linear = [r0, r1, r2, r3];
        if wide {
            pooled_chunk::<S, T, 34>(simd, linear, &mut planes, start)?;
        } else {
            pooled_chunk::<S, T, 18>(simd, linear, &mut planes, start)?;
        }
    }
    if plan.linear < plan.width {
        let column = |row: &[T]| {
            row.get(plan.center.checked_sub(1)?..plan.center + 2)
                .map(zero_padded::<T, 18>)
        };
        let [Some(c0), Some(c1), Some(c2), Some(c3)] = rows.map(column) else {
            return None;
        };
        let values = clipped_features(simd, [&c0, &c1, &c2, &c3]);
        for (plane, value) in planes.into_iter().zip(values) {
            plane.get_mut(plan.linear..plan.width)?.fill(value);
        }
    }
    Some(())
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pooled_chunk<'a, S: Simd, T: LumaSimdSource, const REACH: usize>(
    simd: S,
    rows: [&'a [T]; 4],
    planes: &mut [&mut [u16]; 3],
    start: usize,
) -> Option<()> {
    let [vertical, anti_diag, diag] = planes;
    let (Some(vertical), Some(anti_diag), Some(diag)) = (
        vertical.get_mut(start..)?.first_chunk_mut::<16>(),
        anti_diag.get_mut(start..)?.first_chunk_mut::<16>(),
        diag.get_mut(start..)?.first_chunk_mut::<16>(),
    ) else {
        return None;
    };
    let tail = |row: &'a [T]| -> &'a [T] { row.get(2 * start..).unwrap_or_default() };
    let [r0, r1, r2, r3] = rows;
    if let (Some(r0), Some(r1), Some(r2), Some(r3)) = (
        tail(r0).first_chunk::<REACH>(),
        tail(r1).first_chunk::<REACH>(),
        tail(r2).first_chunk::<REACH>(),
        tail(r3).first_chunk::<REACH>(),
    ) {
        pooled_lanes(simd, [r0, r1, r2, r3], [vertical, anti_diag, diag]);
        return Some(());
    }
    let padded = |row: &'a [T]| zero_padded::<T, REACH>(tail(row));
    let (r0, r1, r2, r3) = (padded(r0), padded(r1), padded(r2), padded(r3));
    pooled_lanes(simd, [&r0, &r1, &r2, &r3], [vertical, anti_diag, diag]);
    Some(())
}

#[inline]
fn zero_padded<T: Copy + Default, const N: usize>(samples: &[T]) -> [T; N] {
    samples
        .first_chunk::<N>()
        .copied()
        .unwrap_or_else(|| crate::sample_range::zero_padded_group::<T, N>(samples))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pooled_lanes<S: Simd, T: LumaSimdSource, const REACH: usize>(
    simd: S,
    rows: [&[T; REACH]; 4],
    planes: [&mut [u16; 16]; 3],
) {
    let ones = i16x16::splat(simd, 1);
    let low = pooled_sums(simd, &rows, 0, ones);
    let high = if REACH > 18 {
        pooled_sums(simd, &rows, 16, ones)
    } else {
        low
    };
    let [vertical, anti_diag, diag] = planes;
    let narrow = |feature: usize| -> u16x16<S> {
        simd.saturating_narrow_i32x8(low[feature], high[feature])
            .bitcast()
    };
    narrow(0).store_array(vertical);
    narrow(1).store_array(anti_diag);
    narrow(2).store_array(diag);
}

#[inline(always)]
fn clipped_features<S: Simd, T: LumaSimdSource>(simd: S, rows: [&[T; 18]; 4]) -> [u16; 3] {
    const FIRST: [i16; 16] = [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    pooled_sums(simd, &rows, 0, i16x16::from_slice(simd, &FIRST))
        .map(|sums| <[i32; 8]>::from(sums)[0] as u16)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn pooled_sums<S: Simd, T: LumaSimdSource, const REACH: usize>(
    simd: S,
    rows: &[&[T; REACH]; 4],
    at: usize,
    weights: i16x16<S>,
) -> [i32x8<S>; 3] {
    let cut = |row: usize| rows[row].get(at..).unwrap_or_default();
    let top = second_derivative_lanes(simd, cut(0), cut(1), cut(2));
    let bottom = second_derivative_lanes(simd, cut(1), cut(2), cut(3));
    [
        simd.pairwise_dot_product_i16x16((top[0] + bottom[0]).bitcast(), weights),
        simd.pairwise_dot_product_i16x16((top[1] + bottom[1]).bitcast(), weights),
        simd.pairwise_dot_product_i16x16((top[2] + bottom[2]).bitcast(), weights),
    ]
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn second_derivative_lanes<S: Simd, T: LumaSimdSource>(
    simd: S,
    up: &[T],
    cur: &[T],
    down: &[T],
) -> [u16x16<S>; 3] {
    let load = |row: &[T], start: usize| -> i16x16<S> {
        row.get(start..)
            .and_then(<[T]>::first_chunk::<16>)
            .map_or_else(
                || i16x16::splat(simd, 0),
                |lanes| T::widen16(simd, lanes).bitcast(),
            )
    };
    let center = load(cur, 1);
    let twice_center = center + center;
    [
        (load(up, 1) - twice_center + load(down, 1)).abs().bitcast(),
        (load(up, 2) - twice_center + load(down, 0)).abs().bitcast(),
        (load(up, 0) - twice_center + load(down, 2)).abs().bitcast(),
    ]
}

type QvalOffsetsCache = [[i32; PC_WIENER_NUM_FEATURES]; QVAL_CACHE_LEN];
const QVAL_CACHE_LEN: usize = 256;

fn prepare_qval_offsets_cache(
    base_q_idx: u32,
    bit_depth: BitDepth,
    cache: &mut QvalOffsetsCache,
) -> Result<()> {
    let scale_shift = u32::from(bit_depth.bits() - 8);
    let max_product = PC_WIENER_WINDOW_POINTS as i32
        * 4
        * i32::from(bit_depth.max_sample())
        * PC_WIENER_NORMALIZER[1];
    for (raw_tx_skip_sum, rounding) in cache
        .iter_mut()
        .take(PC_WIENER_WINDOW_POINTS + 1)
        .enumerate()
    {
        let normalized_tx_skip = i32::try_from(raw_tx_skip_sum)
            .ok()
            .and_then(|sum| sum.checked_mul(PC_WIENER_NORMALIZER[PC_WIENER_NUM_FEATURES]))
            .ok_or(ReconError::ArithmeticOverflow {
                context: "PC-Wiener tx-skip normalization",
            })?;
        let offsets = qval_tx_skip_offsets(base_q_idx, normalized_tx_skip, bit_depth)?;
        for (term, offset) in rounding.iter_mut().zip(offsets) {
            *term = offset
                .checked_add(1 << (PC_WIENER_PREC_FEATURE - 1))
                .and_then(|value| value.checked_mul(1 << scale_shift))
                .and_then(|value| value.checked_add((1 << scale_shift) >> 1))
                .filter(|value| value.checked_add(max_product).is_some())
                .ok_or(ReconError::ArithmeticOverflow {
                    context: "PC-Wiener qval rounding term",
                })?;
        }
    }
    Ok(())
}

#[expect(
    clippy::inline_always,
    reason = "measured PC-Wiener classification hot path"
)]
#[inline(always)]
fn finish_class_lanes<S: Simd>(
    simd: S,
    sums: [i32x8<S>; 3],
    skips: [u8; 8],
    (cache, lut): (&QvalOffsetsCache, &[u8; PC_WIENER_LUT_INPUTS]),
    bit_depth: BitDepth,
    cells: &mut [u8],
) {
    let shift = PC_WIENER_PREC_FEATURE + 5 + u32::from(bit_depth.bits() - 8);
    let row = |lane: usize| i32x4::from_slice(simd, &cache[usize::from(skips[lane])]);
    let low = transpose4([row(0), row(1), row(2), row(3)]);
    let high = transpose4([row(4), row(5), row(6), row(7)]);
    let rounding = |feature: usize| low[feature].combine(high[feature]);
    let qval = |value: i32x8<S>| {
        (value >> shift)
            .max(i32x8::splat(simd, 0))
            .min(i32x8::splat(simd, 7))
    };
    let mut input = qval(rounding(0)) << 9;
    for (feature, product) in (1..).zip(sums) {
        input += qval(product + rounding(feature)) << (9 - 3 * feature as u32);
    }
    let inputs: [i32; 8] = input.into();
    let class = |input: i32| lut[input as usize % PC_WIENER_LUT_INPUTS];
    match cells.first_chunk_mut::<8>() {
        Some(full) => {
            for (cell, input) in full.iter_mut().zip(inputs) {
                *cell = class(input);
            }
        }
        None => {
            for (cell, input) in cells.iter_mut().zip(inputs) {
                *cell = class(input);
            }
        }
    }
}

/// The columns of the 4x4 matrix whose rows are `rows`.
#[expect(clippy::inline_always)]
#[inline(always)]
pub fn transpose4<S: Simd>([r0, r1, r2, r3]: [i32x4<S>; 4]) -> [i32x4<S>; 4] {
    let wide = |rows: i32x4<S>| rows.bitcast::<i64x2<S>>();
    let ((ab, ab_high), (cd, cd_high)) = (r0.interleave(r1), r2.interleave(r3));
    let (c0, c1) = wide(ab).interleave(wide(cd));
    let (c2, c3) = wide(ab_high).interleave(wide(cd_high));
    [c0.bitcast(), c1.bitcast(), c2.bitcast(), c3.bitcast()]
}

/// Returns the normative § 7.20.4 PC-Wiener filter-set index for `base_q_idx`.
#[must_use]
#[inline]
pub const fn pc_wiener_filter_set_index(base_q_idx: u32) -> usize {
    if base_q_idx < 130 {
        0
    } else if base_q_idx < 190 {
        1
    } else if base_q_idx < 220 {
        2
    } else {
        3
    }
}

/// Returns the full-class to filter-subclass map for one filter configuration.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn pc_wiener_subclass_table(
    num_classes: usize,
    filter_set_index: usize,
) -> Result<&'static [u8; PC_WIENER_LUT_CLASSES]> {
    if filter_set_index >= PC_WIENER_SUB_CLASSIFY.len() {
        return Err(ReconError::InvalidBounds {
            context: "PC-Wiener subclass table index",
        });
    }
    if num_classes == PC_WIENER_FULL_CLASSES {
        Ok(&PC_WIENER_SUB_CLASSIFY[filter_set_index])
    } else {
        const TARGETS: [usize; 8] = [1, 2, 3, 4, 6, 8, 12, 16];
        let target_index =
            TARGETS
                .iter()
                .position(|&c| c == num_classes)
                .ok_or(ReconError::InvalidBounds {
                    context: "PC-Wiener subclass target count",
                })?;
        Ok(&PC_WIENER_SUB_CLASSIFY2[filter_set_index][target_index])
    }
}

struct PcWienerPaddedFilterSetup {
    classes: &'static [LaneClass; PC_WIENER_FULL_CLASSES],
    max_sample: u16,
}

#[cold]
fn validate_pc_wiener_padded_range<T: ReconSample>(
    params: &PcWienerFilter<'_>,
    (rows, col): (&[&[T]], usize),
) -> Result<()> {
    const R: isize = PC_WIENER_FILTER_TAP_RADIUS as isize;
    let padded_w = params.width + 2 * PC_WIENER_FILTER_TAP_RADIUS;
    let max = params.bit_depth.max_sample();
    let check = |x: isize, y: isize| -> Result<()> {
        let r = usize::try_from(y + R).map_err(|_| overflow("PC-Wiener padded tap offset"))?;
        let c = usize::try_from(x + R).map_err(|_| overflow("PC-Wiener padded tap offset"))?;
        let value = row_slice(rows, col, r, padded_w)
            .and_then(|row| row.get(c))
            .ok_or(ReconError::InvalidBounds {
                context: "PC-Wiener padded source rows",
            })?
            .to_u16();
        if value > max {
            return Err(ReconError::SampleOutOfRange {
                plane: PlaneId::Y,
                sample_index: r * padded_w + c,
                value,
                max,
            });
        }
        Ok(())
    };
    for row in 0..params.height {
        let row = usize_to_isize(row, "PC-Wiener filter row")?;
        for c in 0..params.width {
            let c = usize_to_isize(c, "PC-Wiener filter column")?;
            check(c, row)?;
            for &(dy, dx) in &PC_WIENER_CONFIG {
                check(
                    coordinate_add(c, dx, "PC-Wiener filter x")?,
                    coordinate_add(row, dy, "PC-Wiener filter y")?,
                )?;
                check(
                    coordinate_add(c, -dx, "PC-Wiener filter x")?,
                    coordinate_add(row, -dy, "PC-Wiener filter y")?,
                )?;
            }
        }
    }
    Ok(())
}

fn prepare_pc_wiener_padded_filter<T: ReconSample>(
    backend: SimdBackend,
    output_len: usize,
    params: &PcWienerFilter<'_>,
    source: (&[&[T]], usize),
    validate_samples: bool,
) -> Result<PcWienerPaddedFilterSetup> {
    validate_sample_type::<T>(params.bit_depth)?;
    let _ = validate_pc_wiener_filter(output_len, params)?;
    let classes =
        PC_WIENER_CLASSES
            .get(params.filter_set_index)
            .ok_or(ReconError::InvalidBounds {
                context: "PC-Wiener filter set index",
            })?;
    let padded_width = params
        .width
        .checked_add(2 * PC_WIENER_FILTER_TAP_RADIUS)
        .ok_or(overflow("PC-Wiener padded width"))?;
    let padded_rows = params
        .height
        .checked_add(2 * PC_WIENER_FILTER_TAP_RADIUS)
        .ok_or(overflow("PC-Wiener padded height"))?;
    if !rows_cover(source.0, source.1, padded_rows, padded_width) {
        return Err(ReconError::InvalidBounds {
            context: "PC-Wiener padded source rows",
        });
    }
    let max_sample = params.bit_depth.max_sample();
    if validate_samples
        && T::MAX_VALUE > max_sample
        && (0..padded_rows).any(|row| {
            row_slice(source.0, source.1, row, padded_width)
                .and_then(T::u16_slice)
                .is_none_or(|samples| u16_samples_exceed_with(backend, samples, max_sample))
        })
    {
        validate_pc_wiener_padded_range(params, source)?;
    }
    Ok(PcWienerPaddedFilterSetup {
        classes,
        max_sample,
    })
}

#[cfg(test)]
pub(crate) fn pc_wiener_filter_block_padded<T: ReconSample>(
    output: &mut [T],
    params: &PcWienerFilter<'_>,
    source: (&[&[T]], usize),
) -> Result<()> {
    pc_wiener_filter_block_padded_with(crate::test_backend(), output, params, source)
}

/// Applies the fixed AV2 § 7.20.4 PC-Wiener filter from padded pre-resolved rows `(rows, col)`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn pc_wiener_filter_block_padded_with<T: ReconSample>(
    backend: SimdBackend,
    output: &mut [T],
    params: &PcWienerFilter<'_>,
    source: (&[&[T]], usize),
) -> Result<()> {
    pc_wiener_filter_block_padded_impl(backend, output, params, source, true)
}

/// [`pc_wiener_filter_block_padded_with`] on rows [`CheckedRows`] already range-checked, skipping the source scan.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage, or when `source` was checked against another bit depth.
#[inline]
pub fn pc_wiener_filter_block_padded_checked_with<T: ReconSample>(
    backend: SimdBackend,
    output: &mut [T],
    params: &PcWienerFilter<'_>,
    (source, col): (CheckedRows<'_, T>, usize),
) -> Result<()> {
    let rows = source.for_depth(params.bit_depth)?;
    pc_wiener_filter_block_padded_impl(backend, output, params, (rows, col), false)
}

fn pc_wiener_filter_block_padded_impl<T: ReconSample>(
    backend: SimdBackend,
    output: &mut [T],
    params: &PcWienerFilter<'_>,
    source: (&[&[T]], usize),
    validate_samples: bool,
) -> Result<()> {
    let setup =
        prepare_pc_wiener_padded_filter(backend, output.len(), params, source, validate_samples)?;

    if let Some(destination) = T::u16_slice_mut(output) {
        return filter_pc_wiener_padded(backend, destination, params, source, T::u16_slice, &setup);
    }
    let destination = T::u8_slice_mut(output).ok_or(ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth: params.bit_depth,
    })?;
    filter_pc_wiener_padded(backend, destination, params, source, T::u8_slice, &setup)
}

fn filter_pc_wiener_padded<
    'a,
    S,
    T: ReconSample + LumaSimdSource + 'a,
    O: LumaSimdOutput + ByteLaneOutput,
>(
    backend: SimdBackend,
    destination: &mut [O],
    params: &PcWienerFilter<'_>,
    source: (&'a [&'a [S]], usize),
    cast: impl Fn(&'a [S]) -> Option<&'a [T]>,
    setup: &PcWienerPaddedFilterSetup,
) -> Result<()> {
    const R: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let padded_width = params.width + 2 * R;
    let subclass_cols = params.width.div_ceil(PC_WIENER_BLOCK_SIZE);
    let rows_error = || ReconError::InvalidBounds {
        context: "PC-Wiener padded source rows",
    };
    let mut flat = FlatChunks::<R>::new();
    let mut window = [&[][..]; PC_WIENER_BLOCK_SIZE + 2 * R];
    #[cfg(target_arch = "x86_64")]
    let bytes = backend
        .avx2_token()
        .filter(|_| setup.max_sample == 255 && T::u8_slice(&[]).is_some())
        .zip(bytes::BYTE_CLASSES.get(params.filter_set_index));
    #[cfg(target_arch = "x86_64")]
    let mut byte_window = [&[][..]; PC_WIENER_BLOCK_SIZE + 2 * R];
    let mut row = 0;
    while row < params.height {
        let group = PC_WIENER_BLOCK_SIZE.min(params.height - row);
        if row % PC_WIENER_BLOCK_SIZE == 0 {
            for (dy, slot) in window.iter_mut().enumerate() {
                *slot = row_slice(
                    source.0,
                    source.1,
                    row + dy.min(group + 2 * R - 1),
                    padded_width,
                )
                .and_then(&cast)
                .ok_or_else(rows_error)?;
            }
            #[cfg(target_arch = "x86_64")]
            if bytes.is_some() {
                for (slot, row) in byte_window.iter_mut().zip(&window) {
                    *slot = T::u8_slice(row).ok_or_else(rows_error)?;
                }
            }
            flat.update(backend, &window[..group + 2 * R], row, params.width);
        }
        let group_rows = row..row + group;
        let subclass_row = row / PC_WIENER_BLOCK_SIZE;
        let row_subclasses =
            &params.subclasses[subclass_row * subclass_cols..(subclass_row + 1) * subclass_cols];
        let mut c0 = 0usize;
        let (mut end, mut run) = flat.split(0, params.width);
        while c0 < params.width {
            if c0 == end
                && let Some((value, run_end)) = run
            {
                for row in group_rows.clone() {
                    let output = &mut destination[row * params.output_stride..];
                    output[c0..run_end].fill(O::from_u16(value.min(setup.max_sample)));
                }
                c0 = run_end;
                (end, run) = flat.split(c0, params.width);
                continue;
            }
            #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
            let mut stop = end;
            #[cfg(target_arch = "x86_64")]
            if let Some((t, classes)) = bytes {
                c0 = bytes::filter_groups(
                    t,
                    &byte_window,
                    group,
                    (c0, end),
                    (row_subclasses, classes),
                    (
                        &mut destination[row * params.output_stride..],
                        params.output_stride,
                    ),
                );
                if c0 + bytes::LANES <= end {
                    stop = c0 + bytes::LANES;
                }
            }
            let full = (stop - c0) / 16;
            let tail = full > 0
                && !(stop - c0).is_multiple_of(16)
                && stop.is_multiple_of(PC_WIENER_BLOCK_SIZE);
            let mut groups = (0..full)
                .map(|group| c0 + 16 * group)
                .chain(tail.then(|| stop - 16))
                .peekable();
            let cells_at = |col: usize| {
                row_subclasses
                    .get(col / PC_WIENER_BLOCK_SIZE..)
                    .and_then(<[u8]>::first_chunk::<4>)
                    .copied()
            };
            while let Some(group_col) = groups.next() {
                let cells = cells_at(group_col).ok_or_else(rows_error)?;
                let uniform = cells == [cells[0]; 4];
                let mut run_end = group_col + 16;
                while groups.peek() == Some(&run_end)
                    && cells_at(run_end).is_some_and(|next| {
                        if uniform {
                            next == cells
                        } else {
                            next != [next[0]; 4]
                        }
                    })
                {
                    groups.next();
                    run_end += 16;
                }
                let classes = if uniform {
                    lr_madd::Classes::Uniform(
                        &setup.classes[usize::from(cells[0]) % PC_WIENER_FULL_CLASSES],
                    )
                } else {
                    lr_madd::Classes::Cells {
                        cells: row_subclasses
                            .get(group_col / PC_WIENER_BLOCK_SIZE..run_end / PC_WIENER_BLOCK_SIZE)
                            .ok_or_else(rows_error)?,
                        table: setup.classes,
                    }
                };
                if !lr_madd::filter_run::<PcTaps, T, O, PC_WIENER_WINDOW_ROWS, 22>(
                    backend,
                    &window,
                    group,
                    (group_col, run_end),
                    classes,
                    (
                        &mut destination[row * params.output_stride..],
                        params.output_stride,
                    ),
                    setup.max_sample,
                ) {
                    return Err(rows_error());
                }
            }
            let col = if tail { stop } else { c0 + 16 * full };
            if col < stop {
                let tail_len = stop - col;
                let base_cell = col / PC_WIENER_BLOCK_SIZE;
                let cell_class = |offset: usize| {
                    let id = row_subclasses
                        .get(base_cell + offset)
                        .copied()
                        .unwrap_or_else(|| row_subclasses[base_cell]);
                    &setup.classes[usize::from(id) % PC_WIENER_FULL_CLASSES]
                };
                let weights = lr_madd::run_weights::<PcTaps>(
                    backend,
                    [cell_class(0), cell_class(1), cell_class(2), cell_class(3)],
                );
                let weights = &weights[..=PC_WIENER_CONFIG.len() / 2];
                let mut padded_rows = [[T::default(); 22]; PC_WIENER_WINDOW_ROWS];
                let mut lanes = [O::from_u16(0); 16];
                for row in group_rows.clone() {
                    let output = &mut destination[row * params.output_stride..][..params.width];
                    let rows = window[row % PC_WIENER_BLOCK_SIZE..]
                        .first_chunk::<PC_WIENER_WINDOW_ROWS>()
                        .ok_or_else(rows_error)?;
                    for (src, dst) in rows.iter().zip(&mut padded_rows) {
                        let available = src.get(col..).unwrap_or_default();
                        let copy_len = available.len().min(22);
                        *dst = [T::default(); 22];
                        dst[..copy_len].copy_from_slice(&available[..copy_len]); // splot-copy-ok: zero-padded PC-Wiener SIMD tail window
                    }
                    let tail_window = padded_rows.each_ref();
                    lr_madd::filter16_store::<PcTaps, T, O, PC_WIENER_WINDOW_ROWS, 22>(
                        backend,
                        &tail_window,
                        weights,
                        setup.max_sample,
                        &mut lanes,
                    );
                    output[col..stop].copy_from_slice(&lanes[..tail_len]); // splot-copy-ok: publish PC-Wiener SIMD tail samples
                }
            }
            c0 = stop;
            if stop == end {
                (end, run) = flat.split(c0, params.width);
            }
        }
        row = group_rows.end;
    }
    Ok(())
}

const _: () = {
    let mut index = 0;
    while index < PC_WIENER_FILTERS.len() * PC_WIENER_FULL_CLASSES {
        let taps =
            &PC_WIENER_FILTERS[index / PC_WIENER_FULL_CLASSES][index % PC_WIENER_FULL_CLASSES];
        let mut sum = taps[12];
        let mut tap = 0;
        while tap < 12 {
            sum += 2 * taps[tap];
            tap += 1;
        }
        assert!(sum == 0);
        index += 1;
    }
};

const PC_WIENER_WINDOW_ROWS: usize = 2 * PC_WIENER_FILTER_TAP_RADIUS + 1;

fn validate_pc_wiener_filter(
    output_len: usize,
    params: &PcWienerFilter<'_>,
) -> Result<(usize, &'static [[i32; 13]; PC_WIENER_FULL_CLASSES])> {
    if params.width == 0 || params.height == 0 || params.output_stride < params.width {
        return Err(ReconError::InvalidBounds {
            context: "PC-Wiener filter geometry",
        });
    }
    let sample_count = checked_area(params.width, params.height, "PC-Wiener filter sample count")?;
    let output_expected = (params.height - 1)
        .checked_mul(params.output_stride)
        .and_then(|p| p.checked_add(params.width))
        .ok_or(overflow("PC-Wiener filter output length"))?;
    if output_len < output_expected {
        return Err(ReconError::BufferLengthMismatch {
            expected: output_expected,
            actual: output_len,
        });
    }
    let subclass_count = params
        .width
        .div_ceil(PC_WIENER_BLOCK_SIZE)
        .checked_mul(params.height.div_ceil(PC_WIENER_BLOCK_SIZE))
        .ok_or(overflow("PC-Wiener subclass count"))?;
    if params.subclasses.len() < subclass_count {
        return Err(ReconError::BufferLengthMismatch {
            expected: subclass_count,
            actual: params.subclasses.len(),
        });
    }
    let filters =
        PC_WIENER_FILTERS
            .get(params.filter_set_index)
            .ok_or(ReconError::InvalidBounds {
                context: "PC-Wiener filter set index",
            })?;
    if usize::from(
        params.subclasses[..subclass_count]
            .iter()
            .copied()
            .max()
            .unwrap_or(0),
    ) >= filters.len()
    {
        return Err(ReconError::InvalidBounds {
            context: "PC-Wiener filter index",
        });
    }
    Ok((sample_count, filters))
}

fn qval_tx_skip_offsets(
    qindex: u32,
    tx_skip: i32,
    bit_depth: BitDepth,
) -> Result<[i32; PC_WIENER_NUM_FEATURES]> {
    let qstep_shift = QUANT_TABLE_BITS + 10;
    let qstep = round2_i32(
        i32::try_from(quantizer_value(qindex, 0, bit_depth))
            .map_err(|_| overflow("PC-Wiener quantizer value"))?,
        u32::from(bit_depth.bits() - 8),
    );
    let prod = round2_i32(
        tx_skip
            .checked_mul(qstep)
            .ok_or(overflow("PC-Wiener tx-skip quantizer product"))?,
        8,
    );
    let shifted = tx_skip
        .checked_shl(qstep_shift - 8)
        .ok_or(overflow("PC-Wiener tx-skip shift"))?;
    let mut offsets = [0i32; PC_WIENER_NUM_FEATURES];
    for (i, offset) in offsets.iter_mut().enumerate() {
        let [w0, w1, w2] = MODE_WEIGHTS[i];
        let qval = w0
            .checked_mul(shifted)
            .and_then(|v| v.checked_add(w1.checked_mul(qstep)?))
            .and_then(|v| v.checked_add(w2.checked_mul(prod)?))
            .ok_or(overflow("PC-Wiener tx-skip qval"))?;
        *offset = MODE_OFFSETS[i]
            .checked_add(round2_signed_i32(qval, qstep_shift))
            .and_then(|v| v.checked_mul(255))
            .ok_or(overflow("PC-Wiener tx-skip qval offset"))?;
    }
    Ok(offsets)
}

fn validate_params(params: &PcWienerClassifyParams) -> Result<()> {
    if params.block_start_x > params.block_end_x {
        return Err(ReconError::InvalidBounds {
            context: "block x range",
        });
    }
    if params.luma_stripe_start_y > params.luma_stripe_end_y {
        return Err(ReconError::InvalidBounds {
            context: "stripe y range",
        });
    }
    if params.tile_start_y > params.tile_end_y {
        return Err(ReconError::InvalidBounds {
            context: "tile y range",
        });
    }
    usize_to_isize(params.block_end_x, "PC-Wiener block end x")?;
    Ok(())
}

#[inline]
fn usize_to_isize(value: usize, context: &'static str) -> Result<isize> {
    isize::try_from(value).map_err(|_| overflow(context))
}

#[inline]
fn coordinate_add(value: isize, delta: isize, context: &'static str) -> Result<isize> {
    value.checked_add(delta).ok_or(overflow(context))
}

fn checked_area(width: usize, height: usize, context: &'static str) -> Result<usize> {
    width.checked_mul(height).ok_or(overflow(context))
}

#[cfg(test)]
#[path = "pc_wiener/tests.rs"]
mod tests;

#[cfg(target_arch = "x86_64")]
mod bytes;
mod cells16;
mod tx_skip;
use crate::lr_madd::{self, LaneClass};
use cells16::{PC_WIENER_CLASSES, PcTaps};
