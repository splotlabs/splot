// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.29 intra mode variant mask and § 7.13.3.30 interintra blend.

use super::{CurrentFramePlane, CurrentFrameWorkspace, checked_sample_block_rect};
#[cfg(target_arch = "x86_64")]
use crate::intra_smooth::publish_rows;
use crate::{IntraRectBlockSize, PlaneId, ReconError, ReconSample, Result};
use fearless_simd::{Simd, i32x4, i32x8, prelude::*, u8x16, u16x8, u32x8};
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum BawpByteRows {
    Four,
    Eight,
    Wide,
}

#[derive(Clone, Copy)]
enum BawpKernel {
    Generic(SimdBackend),
    #[cfg(target_arch = "x86_64")]
    Avx2(fearless_simd::Avx2, BawpByteRows),
}

macro_rules! with_bawp_kernel {
    ($kernel:expr, $apply:ident => $body:expr) => {
        match $kernel {
            BawpKernel::Generic(backend) => splot_core::with_simd!(backend, simd => {
                let $apply = |rows: &mut [_], geometry, model| -> $crate::Result<()> {
                    apply_bawp_simd(simd, rows, geometry, model);
                    Ok(())
                };
                $body
            }),
            #[cfg(target_arch = "x86_64")]
            BawpKernel::Avx2(token, kind) => {
                let $apply = |rows: &mut [_], (stride, width), (alpha, beta, _)| {
                    apply_bawp_avx2(token, kind, rows, (stride, width), (alpha, beta))
                };
                $body
            }
        }
    };
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn apply_bawp_avx2<T: ReconSample>(
    token: fearless_simd::Avx2,
    kind: BawpByteRows,
    rows: &mut [T],
    (stride, width): (usize, usize),
    (alpha, beta): (i16, i32),
) -> Result<()> {
    let bytes = T::u8_slice_mut(rows).ok_or(ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth: crate::BitDepth::Eight,
    })?;
    bawp_u8_avx2(token, bytes, stride, (width, kind), alpha, beta);
    Ok(())
}

impl BawpKernel {
    #[inline]
    fn select<T: ReconSample>(backend: SimdBackend, width: usize, height: usize, max: i32) -> Self {
        #[cfg(target_arch = "x86_64")]
        if T::MAX_VALUE == 255
            && max == 255
            && let Some(token) = backend.avx2_token()
        {
            let rows = match width {
                4 if height.is_multiple_of(4) => Some(BawpByteRows::Four),
                8 if height.is_multiple_of(2) => Some(BawpByteRows::Eight),
                _ if width.is_multiple_of(16) => Some(BawpByteRows::Wide),
                _ => None,
            };
            if let Some(rows) = rows {
                return Self::Avx2(token, rows);
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = (width, height, max, T::MAX_VALUE);
        Self::Generic(backend)
    }
}

#[inline]
fn apply_bawp_simd<S: Simd, T: ReconSample>(
    simd: S,
    rows: &mut [T],
    (stride, width): (usize, usize),
    (alpha, beta, max_sample): (i16, i32, i32),
) {
    let alpha = i32::from(alpha);
    let scale4 = |v: i32x4<S>| ((v * alpha + beta) >> 8).max(0).min(max_sample);
    let scale8 = |v: u16x8<S>| -> u16x8<S> {
        let (lo, hi) = v.widen();
        let wide: i32x8<S> = simd.combine_u32x4(lo, hi).bitcast();
        let scaled: u32x8<S> = ((wide * alpha + beta) >> 8)
            .max(0)
            .min(max_sample)
            .bitcast();
        let (lo, hi) = simd.split_u32x8(scaled);
        lo.narrow(hi)
    };
    if let Some(rows) = T::u8_slice_mut(rows) {
        for row in rows.chunks_mut(stride) {
            let row = row.get_mut(..width).unwrap_or_default();
            match width % 16 {
                0 => {
                    for chunk in row.as_chunks_mut::<16>().0 {
                        let (lo, hi) = u8x16::load_array_ref(simd, chunk).widen();
                        scale8(lo).narrow(scale8(hi)).store_array(chunk);
                    }
                }
                8 => {
                    for chunk in row.as_chunks_mut::<8>().0 {
                        let mut padded = [0u8; 16];
                        padded[..8].copy_from_slice(chunk); // splot-copy-ok: pad 8-sample BAWP row chunk
                        let (lo, _) = u8x16::load_array(simd, padded).widen();
                        let scaled = scale8(lo);
                        let packed: [u8; 16] = scaled.narrow(scaled).into();
                        chunk.copy_from_slice(&packed[..8]); // splot-copy-ok: write 8-sample BAWP row chunk
                    }
                }
                _ => {
                    for chunk in row.as_chunks_mut::<4>().0 {
                        let orig = i32x4::load_array(simd, chunk.map(i32::from));
                        *chunk = scale4(orig).to_array().map(|v| v as u8);
                    }
                }
            }
        }
    } else if let Some(rows) = T::u16_slice_mut(rows) {
        for row in rows.chunks_mut(stride) {
            let row = row.get_mut(..width).unwrap_or_default();
            if width.is_multiple_of(8) {
                for chunk in row.as_chunks_mut::<8>().0 {
                    scale8(u16x8::load_array_ref(simd, chunk)).store_array(chunk);
                }
            } else {
                for chunk in row.as_chunks_mut::<4>().0 {
                    let orig = i32x4::load_array(simd, chunk.map(i32::from));
                    *chunk = scale4(orig).to_array().map(|v| v as u16);
                }
            }
        }
    }
}

const II_WEIGHTS_1D: [u8; 128] = [
    60, 58, 56, 54, 52, 50, 48, 47, 45, 44, 42, 41, 39, 38, 37, 35, 34, 33, 32, 31, 30, 29, 28, 27,
    26, 25, 24, 23, 22, 22, 21, 20, 19, 19, 18, 18, 17, 16, 16, 15, 15, 14, 14, 13, 13, 12, 12, 12,
    11, 11, 10, 10, 10, 9, 9, 9, 8, 8, 8, 8, 7, 7, 7, 7, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 4, 4, 4, 4,
    4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];

const II_SCALED_WEIGHTS: [[u8; 64]; 5] = {
    let mut rows = [[0; 64]; 5];
    let mut k = 0;
    while k < 5 {
        let mut j = 0;
        while j < 64 {
            let index = j << (k + 1);
            rows[k][j] = II_WEIGHTS_1D[if index < 127 { index } else { 127 }];
            j += 1;
        }
        k += 1;
    }
    rows
};
const MASK_MASTER_SIZE: usize = 128;
const SHARP_MASK_ROWS: usize = 32;
const SHARP_MASK_FIRST_ROW: usize = (MASK_MASTER_SIZE - SHARP_MASK_ROWS) / 2;
const MAX_WEDGE_TYPES: usize = 68;
const WEDGE_ANGLES: usize = 20;
const WEDGE_BOUNDARY_SHARP: usize = 0;
const WEDGE_BOUNDARY_SMOOTH: usize = 1;
const WEDGE_COS_LUT_ALL: [[i32; WEDGE_ANGLES]; 2] = [
    [
        32, 32, 32, 16, 16, 0, -16, -16, -32, -32, -32, -32, -32, -16, -16, 0, 16, 16, 32, 32,
    ],
    [
        16, 16, 16, 8, 8, 0, -8, -8, -16, -16, -16, -16, -16, -8, -8, 0, 8, 8, 16, 16,
    ],
];
const WEDGE_SIN_LUT_ALL: [[i32; WEDGE_ANGLES]; 2] = [
    [
        0, -8, -16, -16, -32, -32, -32, -16, -16, -8, 0, 8, 16, 16, 32, 32, 32, 16, 16, 8,
    ],
    [
        0, -4, -8, -8, -16, -16, -16, -8, -8, -4, 0, 4, 8, 8, 16, 16, 16, 8, 8, 4,
    ],
];
const POS_DIST_2_BLD_WEIGHT: [u16; 128] = [
    8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10, 10, 10, 10, 11, 11, 11, 11, 11, 11,
    11, 11, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 13, 13, 13, 13, 13, 13, 13, 13, 13, 13,
    13, 13, 13, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 16,
    16, 16, 16, 16, 16,
];
const WEDGE_CODEBOOK: [u16; MAX_WEDGE_TYPES] = [
    0o054, 0o064, 0o074, 0o144, 0o154, 0o164, 0o174, 0o244, 0o254, 0o264, 0o274, 0o344, 0o354,
    0o364, 0o374, 0o444, 0o443, 0o442, 0o441, 0o543, 0o542, 0o541, 0o644, 0o643, 0o642, 0o641,
    0o744, 0o734, 0o724, 0o714, 0o1044, 0o1034, 0o1024, 0o1014, 0o1144, 0o1134, 0o1124, 0o1114,
    0o1234, 0o1224, 0o1214, 0o1334, 0o1324, 0o1314, 0o1434, 0o1424, 0o1414, 0o1534, 0o1524, 0o1514,
    0o1645, 0o1646, 0o1647, 0o1745, 0o1746, 0o1747, 0o2045, 0o2046, 0o2047, 0o2154, 0o2164, 0o2174,
    0o2254, 0o2264, 0o2274, 0o2354, 0o2364, 0o2374,
];

#[inline]
const fn decode_wedge_entry(packed: u16) -> (usize, usize, usize) {
    (
        (packed >> 6) as usize,
        ((packed >> 3) & 7) as usize,
        (packed & 7) as usize,
    )
}

/// The § 5.20.7.15 `interintra_mode` selecting the § 7.13.3.29 mask variant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterIntraMode {
    /// `II_DC_PRED`: constant weight 32.
    Dc,
    /// `II_V_PRED`: weights decay downward from the above edge.
    Vertical,
    /// `II_H_PRED`: weights decay rightward from the left edge.
    Horizontal,
    /// `II_SMOOTH_PRED`: weights decay along `Min(i, j)`.
    Smooth,
}

#[cfg(test)]
fn intra_mode_variant_weight(mode: InterIntraMode, i: usize, j: usize, size_scale: usize) -> u16 {
    let index = match mode {
        InterIntraMode::Dc => return 32,
        InterIntraMode::Vertical => i * size_scale,
        InterIntraMode::Horizontal => j * size_scale,
        InterIntraMode::Smooth => i.min(j) * size_scale,
    };
    u16::from(II_WEIGHTS_1D[index.min(II_WEIGHTS_1D.len() - 1)])
}

fn wedge_boundary_index(luma_width: usize, luma_height: usize) -> usize {
    if luma_width <= 16 && luma_height <= 16 {
        WEDGE_BOUNDARY_SHARP
    } else {
        WEDGE_BOUNDARY_SMOOTH
    }
}

const fn master_weight(boundary: usize, direction: usize, column: usize, row: usize) -> u16 {
    let x = 2 * column as i32 + 1 - MASK_MASTER_SIZE as i32;
    let y = 2 * row as i32 + 1 - MASK_MASTER_SIZE as i32;
    let d = x * WEDGE_COS_LUT_ALL[boundary][direction] + y * WEDGE_SIN_LUT_ALL[boundary][direction];
    let weight = if d >= 0 {
        POS_DIST_2_BLD_WEIGHT[if d < 127 { d as usize } else { 127 }]
    } else {
        16 - POS_DIST_2_BLD_WEIGHT[if d > -127 { (-d) as usize } else { 127 }]
    };
    weight << 2
}

const fn master_masks<const LEN: usize>(
    boundary: usize,
    first_row: usize,
) -> [[u8; LEN]; WEDGE_ANGLES] {
    let mut masks = [[0; LEN]; WEDGE_ANGLES];
    let mut angle = 0;
    while angle < WEDGE_ANGLES {
        let mut i = 0;
        while i < LEN {
            let (column, row) = (i % MASK_MASTER_SIZE, first_row + i / MASK_MASTER_SIZE);
            masks[angle][i] = master_weight(boundary, angle, column, row) as u8;
            i += 1;
        }
        angle += 1;
    }
    masks
}

static SHARP_MASKS: [[u8; SHARP_MASK_ROWS * MASK_MASTER_SIZE]; WEDGE_ANGLES] =
    master_masks(WEDGE_BOUNDARY_SHARP, SHARP_MASK_FIRST_ROW);
static SMOOTH_MASKS: [[u8; MASK_MASTER_SIZE * MASK_MASTER_SIZE]; WEDGE_ANGLES] =
    master_masks(WEDGE_BOUNDARY_SMOOTH, 0);

fn wedge_mask_window(
    luma_width: usize,
    luma_height: usize,
    wedge_index: usize,
    sign: bool,
) -> Result<&'static [u8]> {
    let overflow = |context| ReconError::ArithmeticOverflow { context };
    let (direction, x_offset, y_offset) = decode_wedge_entry(
        *WEDGE_CODEBOOK
            .get(wedge_index)
            .ok_or(overflow("interintra wedge index"))?,
    );
    let direction = direction + usize::from(sign) * WEDGE_ANGLES / 2;
    let direction = direction.checked_sub(WEDGE_ANGLES).unwrap_or(direction);
    let start = |offset: usize, size: usize| {
        (MASK_MASTER_SIZE / 2)
            .checked_sub((offset * size) >> 3)
            .filter(|&start| start + size <= MASK_MASTER_SIZE)
            .ok_or(overflow("wedge mask block size"))
    };
    let (row, column) = (start(y_offset, luma_height)?, start(x_offset, luma_width)?);
    let sharp = wedge_boundary_index(luma_width, luma_height) == WEDGE_BOUNDARY_SHARP;
    let (master, row): (&[u8], _) = if sharp {
        let row = row.checked_sub(SHARP_MASK_FIRST_ROW);
        (
            &SHARP_MASKS[direction],
            row.ok_or(overflow("sharp wedge mask row"))?,
        )
    } else {
        (&SMOOTH_MASKS[direction], row)
    };
    let start = row * MASK_MASTER_SIZE + column;
    let len = luma_height.saturating_sub(1) * MASK_MASTER_SIZE + luma_width;
    Ok(master.get(start..start + len).unwrap_or_default())
}

/// The rows of the § 7.13.3.27 wedge mask of a `luma_width x luma_height` block, `luma_width` weights each.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn wedge_mask_rows(
    luma_width: usize,
    luma_height: usize,
    wedge_index: usize,
    sign: bool,
) -> Result<impl Iterator<Item = &'static [u8]>> {
    let window = wedge_mask_window(luma_width, luma_height, wedge_index, sign)?;
    let rows = window.chunks(MASK_MASTER_SIZE).take(luma_height);
    Ok(rows.map(move |row| row.get(..luma_width).unwrap_or_default()))
}

/// The 8x8 unit at luma `(x, y)` of the § 7.13.3.27 wedge mask of a `luma_width x luma_height` block, row by row.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn wedge_mask_unit(
    luma_width: usize,
    luma_height: usize,
    (wedge_index, sign): (usize, bool),
    (x, y): (usize, usize),
) -> Result<[u8; 64]> {
    let window = wedge_mask_window(luma_width, luma_height, wedge_index, sign)?;
    let outside = || ReconError::ArithmeticOverflow {
        context: "wedge mask unit position",
    };
    if x + 8 > luma_width || y + 8 > luma_height {
        return Err(outside());
    }
    let mut unit = [0; 64];
    for (row, lanes) in unit.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let start = (y + row) * MASK_MASTER_SIZE + x;
        *lanes = *window
            .get(start..)
            .and_then(<[u8]>::first_chunk)
            .ok_or_else(outside)?;
    }
    Ok(unit)
}

/// Writes the wedge mask of a `luma` block for a `w x h` plane block, as § 7.13.3.30 subsamples it by `(sub_x, sub_y)`, into the packed `mask` using caller-selected `backend`.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn wedge_mask_into_with(
    backend: SimdBackend,
    mask: &mut [u8],
    (w, h): (usize, usize),
    (luma_width, luma_height): (usize, usize),
    (wedge_index, sign): (usize, bool),
    (sub_x, sub_y): (u32, u32),
) -> Result<()> {
    let window = wedge_mask_window(luma_width, luma_height, wedge_index, sign)?;
    let sub_y = if sub_x == 0 { 0 } else { sub_y };
    let fits = (w << sub_x) <= luma_width
        && (h << sub_y) <= luma_height
        && (sub_x == 0 || w.is_multiple_of(4));
    let mask =
        mask.get_mut(..w * h)
            .filter(|_| fits && w > 0)
            .ok_or(ReconError::ArithmeticOverflow {
                context: "wedge plane mask size",
            })?;
    if sub_x == 0 {
        for (row, source) in mask
            .chunks_exact_mut(w)
            .zip(window.chunks(MASK_MASTER_SIZE))
        {
            row.copy_from_slice(&source[..w]); // splot-copy-ok: wedge mask row from the master mask
        }
        return Ok(());
    }
    crate::blend_mask::subsample_mask_with(backend, window, MASK_MASTER_SIZE, mask, w, sub_y);
    Ok(())
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// Blends caller-supplied intra prediction samples over the in-storage inter prediction with the AV2 § 7.13.3.29 smooth-interintra mask using caller-selected `backend`.
    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn blend_smooth_interintra_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        mode: InterIntraMode,
        intra: &[T],
    ) -> Result<()> {
        let (rect, target) = self.interintra_target_rect(plane, x, y, size, intra.len())?;
        target.blend_smooth_interintra_rect(backend, rect, size, mode, intra)
    }

    /// Blends caller-supplied intra prediction samples over the in-storage inter prediction with the AV2 § 7.13.3.27 wedge mask and § 7.13.3.30 interintra blend using caller-selected `backend`.
    #[expect(clippy::too_many_arguments)]
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn blend_wedge_interintra_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        luma_width: usize,
        luma_height: usize,
        wedge_index: usize,
        sub_x: u32,
        sub_y: u32,
        intra: &[T],
    ) -> Result<()> {
        let (rect, target) = self.interintra_target_rect(plane, x, y, size, intra.len())?;
        target.blend_wedge_interintra_rect(
            backend,
            rect,
            size,
            (luma_width, luma_height, wedge_index),
            (sub_x, sub_y),
            intra,
        )
    }

    fn interintra_target_rect(
        &mut self,
        plane: PlaneId,
        x: usize,
        y: usize,
        size: IntraRectBlockSize,
        intra_len: usize,
    ) -> Result<(crate::PlaneRect, &mut CurrentFramePlane<T>)> {
        let rect = checked_sample_block_rect(x, y, size, intra_len)?;
        let target = self.plane_mut(plane)?;
        let rect = target.clamp_rect_to_storage(rect)?;
        Ok((rect, target))
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn blend_smooth_interintra_rect(
        &mut self,
        backend: SimdBackend,
        rect: crate::PlaneRect,
        size: IntraRectBlockSize,
        mode: InterIntraMode,
        intra: &[T],
    ) -> Result<()> {
        let log2_max = size.log2_width().max(size.log2_height());
        let weights = II_SCALED_WEIGHTS
            .get(usize::from(6u8.saturating_sub(log2_max)))
            .ok_or(ReconError::ArithmeticOverflow {
                context: "interintra mask block size",
            })?;
        let (base, column): (&[u8; 64], bool) = match mode {
            InterIntraMode::Dc => (&[32; 64], false),
            InterIntraMode::Vertical => (&[0; 64], true),
            InterIntraMode::Horizontal => (weights, false),
            InterIntraMode::Smooth => (weights, true),
        };
        let masks = weights
            .iter()
            .map(move |&weight| (&base[..], if column { weight } else { 0 }));
        self.blend_interintra(backend, rect, size.width(), intra, masks)
    }

    fn blend_wedge_interintra_rect(
        &mut self,
        backend: SimdBackend,
        rect: crate::PlaneRect,
        size: IntraRectBlockSize,
        (luma_width, luma_height, wedge_index): (usize, usize, usize),
        (sub_x, sub_y): (u32, u32),
        intra: &[T],
    ) -> Result<()> {
        let short = || ReconError::ArithmeticOverflow {
            context: "interintra wedge mask size",
        };
        let (w, h) = (size.width(), size.height());
        let wedge = (wedge_index, false);
        if sub_x == 0 {
            if w > luma_width || h > luma_height {
                return Err(short());
            }
            let rows = wedge_mask_rows(luma_width, luma_height, wedge_index, false)?;
            return self.blend_interintra(backend, rect, w, intra, rows.map(|row| (row, 0)));
        }
        let area = w * h;
        let mut run = |mask: &mut [u8]| -> Result<()> {
            wedge_mask_into_with(
                backend,
                mask,
                (w, h),
                (luma_width, luma_height),
                wedge,
                (sub_x, sub_y),
            )?;
            self.blend_interintra(
                backend,
                rect,
                w,
                intra,
                mask.chunks_exact(w).map(|row| (row, 0)),
            )
        };
        if area <= 256 {
            let mut small = [0; 256];
            run(&mut small[..area])
        } else {
            let mut mask = [0; 32 * 64];
            let mask = mask.get_mut(..area).ok_or_else(short)?;
            run(mask)
        }
    }

    fn blend_interintra<'m>(
        &mut self,
        backend: SimdBackend,
        rect: crate::PlaneRect,
        intra_stride: usize,
        intra: &[T],
        masks: impl Iterator<Item = (&'m [u8], u8)>,
    ) -> Result<()> {
        let short = || ReconError::ArithmeticOverflow {
            context: "interintra blend rows",
        };
        let (stride, width, height) = (self.stride_samples(), rect.width(), rect.height());
        let first = self.band_row(rect.y(), height)? * stride + rect.x();
        let rows = self
            .samples
            .get_mut(first..first + (height - 1) * stride + width)
            .ok_or_else(short)?;
        let intra = intra
            .get(..(height - 1) * intra_stride + width)
            .filter(|_| intra_stride >= width)
            .ok_or_else(short)?;
        if let (Some(rows), Some(intra)) = (T::u8_slice_mut(rows), T::u8_slice(intra)) {
            splot_core::with_simd!(backend, simd => {
                blend_interintra_rows::<_, 16>(
                    (rows, stride),
                    (intra, intra_stride),
                    width,
                    masks,
                    |row, intra, mask| blend_interintra_u8(simd, row, intra, mask),
                );
            });
        } else if let (Some(rows), Some(intra)) = (T::u16_slice_mut(rows), T::u16_slice(intra)) {
            splot_core::with_simd!(backend, simd => {
                blend_interintra_rows::<_, 8>(
                    (rows, stride),
                    (intra, intra_stride),
                    width,
                    masks,
                    |row, intra, mask| blend_interintra_u16(simd, row, intra, mask),
                );
            });
        }
        Ok(())
    }
}

#[inline]
fn blend_interintra_rows<'m, P: Copy + Default, const N: usize>(
    (rows, stride): (&mut [P], usize),
    (intra, intra_stride): (&[P], usize),
    width: usize,
    masks: impl Iterator<Item = (&'m [u8], u8)>,
    chunk: impl Fn(&mut [P; N], &[P; N], ([u8; N], u8)),
) {
    let rows = rows.chunks_mut(stride).zip(intra.chunks(intra_stride));
    for ((row, intra), (mask, floor)) in rows.zip(masks) {
        let (Some(row), Some(intra), Some(mask)) =
            (row.get_mut(..width), intra.get(..width), mask.get(..width))
        else {
            return;
        };
        let (rows, row_tail) = row.as_chunks_mut::<N>();
        let (intras, intra_tail) = intra.as_chunks::<N>();
        let (masks, mask_tail) = mask.as_chunks::<N>();
        for ((row, intra), mask) in rows.iter_mut().zip(intras).zip(masks) {
            chunk(row, intra, (*mask, floor));
        }
        let tail = row_tail.len();
        if tail != 0 {
            let (mut row, mut intra, mut mask) = ([P::default(); N], [P::default(); N], [0; N]);
            row[..tail].copy_from_slice(row_tail); // splot-copy-ok: zero-padded last chunk of an interintra row
            intra[..tail].copy_from_slice(intra_tail); // splot-copy-ok: zero-padded last chunk of an interintra row
            mask[..tail].copy_from_slice(mask_tail); // splot-copy-ok: zero-padded last chunk of an interintra mask row
            chunk(&mut row, &intra, (mask, floor));
            row_tail.copy_from_slice(&row[..tail]); // splot-copy-ok: blended last chunk back into the frame row
        }
    }
}

#[inline]
fn blend_interintra_u8<S: Simd>(
    simd: S,
    row: &mut [u8; 16],
    intra: &[u8; 16],
    (mask, floor): ([u8; 16], u8),
) {
    let mask = u8x16::load_array(simd, mask).max(u8x16::splat(simd, floor));
    let (intra_low, intra_high) = mask.widening_mul(u8x16::load_array_ref(simd, intra));
    let inverse = u8x16::splat(simd, 64) - mask;
    let (inter_low, inter_high) = inverse.widening_mul(u8x16::load_array_ref(simd, row));
    let round = |intra: u16x8<S>, inter: u16x8<S>| (intra + inter + 32) >> 6;
    *row = round(intra_low, inter_low)
        .narrow(round(intra_high, inter_high))
        .to_array();
}

#[inline]
fn blend_interintra_u16<S: Simd>(
    simd: S,
    row: &mut [u16; 8],
    intra: &[u16; 8],
    (mask, floor): ([u8; 8], u8),
) {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&mask); // splot-copy-ok: eight mask bytes into one vector
    let (mask, _) = u8x16::load_array(simd, bytes)
        .max(u8x16::splat(simd, floor))
        .widen();
    let intra = u16x8::load_array_ref(simd, intra);
    let inter = u16x8::load_array_ref(simd, row);
    let blended = (mask * intra + (u16x8::splat(simd, 64) - mask) * inter + 32) >> 6;
    *row = blended.to_array();
}

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    /// AV2 § 7.13.3.25 block adaptive weighted prediction application using caller-selected `backend`: `CurrFrame = Clip1((orig * alpha + beta) >> 8)` in place over the rect, dropping frame-edge overhang like the reconstruction writes.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn apply_bawp_rect_with(
        &mut self,
        backend: SimdBackend,
        plane: PlaneId,
        rect: crate::PlaneRect,
        alpha: i16,
        beta: i32,
    ) -> Result<()> {
        let max_sample = i32::from(self.info().bit_depth().max_sample());
        let plane = self.plane_mut(plane)?;
        let storage = plane.storage_size();
        if rect.x() >= storage.width() || rect.y() >= storage.height() {
            return Ok(());
        }
        plane.apply_bawp_rect(backend, rect, alpha, beta, max_sample)
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    fn apply_bawp_rect(
        &mut self,
        backend: SimdBackend,
        rect: crate::PlaneRect,
        alpha: i16,
        beta: i32,
        max_sample: i32,
    ) -> Result<()> {
        let rect = self.clamp_rect_to_storage(rect)?;
        let (stride, width, height) = (self.stride_samples(), rect.width(), rect.height());
        let short = || ReconError::ArithmeticOverflow {
            context: "bawp rectangle rows",
        };
        if !width.is_multiple_of(4) {
            return Err(ReconError::ArithmeticOverflow {
                context: "bawp rectangle width",
            });
        }
        let first = self.band_row(rect.y(), height)? * stride + rect.x();
        let rows = self
            .samples
            .get_mut(first..first + (height - 1) * stride + width)
            .ok_or_else(short)?;
        let kernel = BawpKernel::select::<T>(backend, width, height, max_sample);
        with_bawp_kernel!(kernel, apply => apply(rows, (stride, width), (alpha, beta, max_sample)))
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    #[inline]
    fn bawp_u8_avx2(
        token: Avx2,
        rows: &mut [u8],
        stride: usize,
        geometry: (usize, BawpByteRows),
        alpha: i16,
        beta: i32,
    ) {
        use core::arch::x86_64::{
            __m128i, _mm_packus_epi16, _mm_set_epi64x, _mm_setr_epi32, _mm_srli_si128,
            _mm256_add_epi32, _mm256_castsi256_si128, _mm256_cvtepu8_epi32,
            _mm256_extracti128_si256, _mm256_madd_epi16, _mm256_packs_epi32,
            _mm256_permute4x64_epi64, _mm256_set1_epi32, _mm256_srai_epi32,
        };
        use fearless_simd::{SimdFrom, u8x16};
        let (width, kind) = geometry;
        let alpha = _mm256_set1_epi32(i32::from(alpha as u16));
        let beta = _mm256_set1_epi32(beta);
        let scale = |samples: __m128i| -> [u8; 16] {
            let half = |samples: __m128i| {
                let product = _mm256_madd_epi16(_mm256_cvtepu8_epi32(samples), alpha);
                _mm256_srai_epi32::<8>(_mm256_add_epi32(product, beta))
            };
            let words = _mm256_permute4x64_epi64::<0b11_01_10_00>(_mm256_packs_epi32(
                half(samples),
                half(_mm_srli_si128::<8>(samples)),
            ));
            u8x16::simd_from(
                token,
                _mm_packus_epi16(
                    _mm256_castsi256_si128(words),
                    _mm256_extracti128_si256::<1>(words),
                ),
            )
            .into()
        };
        let mut rest = rows;
        match kind {
            BawpByteRows::Four => {
                while !rest.is_empty() {
                    let lane = |k| {
                        rest.get(k * stride..)
                            .and_then(<[u8]>::first_chunk::<4>)
                            .map_or(0, |&samples| i32::from_le_bytes(samples))
                    };
                    let lanes = scale(_mm_setr_epi32(lane(0), lane(1), lane(2), lane(3)));
                    rest = publish_rows::<u8, 4>(&lanes, rest, stride);
                }
            }
            BawpByteRows::Eight => {
                while !rest.is_empty() {
                    let lane = |k| {
                        rest.get(k * stride..)
                            .and_then(<[u8]>::first_chunk::<8>)
                            .map_or(0, |&samples| i64::from_le_bytes(samples))
                    };
                    let lanes = scale(_mm_set_epi64x(lane(1), lane(0)));
                    rest = publish_rows::<u8, 8>(&lanes, rest, stride);
                }
            }
            BawpByteRows::Wide => {
                for line in rest.chunks_mut(stride) {
                    let line = line.get_mut(..width).unwrap_or_default();
                    for lanes in line.as_chunks_mut::<16>().0 {
                        *lanes = scale(u8x16::from_slice(token, lanes).into());
                    }
                }
            }
        }
    }
);

#[cfg(test)]
#[path = "workspace_bawp_tests.rs"]
mod bawp_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneRect, PlaneSize};

    fn wedge_luma(lw: usize, lh: usize, idx: usize, sign: bool, x: usize, y: usize) -> Result<u16> {
        let ov = |context| ReconError::ArithmeticOverflow { context };
        let (dir, xo, yo) = decode_wedge_entry(*WEDGE_CODEBOOK.get(idx).ok_or(ov("wedge index"))?);
        let m = (MASK_MASTER_SIZE / 2 + x)
            .checked_sub((xo * lw) >> 3)
            .ok_or(ov("wedge x"))?;
        let n = (MASK_MASTER_SIZE / 2 + y)
            .checked_sub((yo * lh) >> 3)
            .ok_or(ov("wedge y"))?;
        let base = master_weight(wedge_boundary_index(lw, lh), dir, m, n);
        Ok(if sign { 64 - base } else { base })
    }

    fn wedge_plane(
        lw: usize,
        lh: usize,
        idx: usize,
        sign: bool,
        (sx, sy): (u32, u32),
        x: usize,
        y: usize,
    ) -> Result<u16> {
        let sy = sy.min(sx);
        let mut sum = 0;
        for dy in 0..=sy as usize {
            for dx in 0..=sx as usize {
                sum += i32::from(wedge_luma(
                    lw,
                    lh,
                    idx,
                    sign,
                    (x << sx) + dx,
                    (y << sy) + dy,
                )?);
            }
        }
        Ok(crate::math::round2_i32(sum, sx + sy) as u16)
    }

    fn noisy_ws<T: ReconSample>(
        bd: BitDepth,
        (w, h): (usize, usize),
        seed: u32,
    ) -> (CurrentFrameWorkspace<T>, Vec<u16>) {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bd,
            PixelFormat::Monochrome,
            PlaneSize::new(w, h).unwrap(),
            PlaneRect::new(0, 0, w, h).unwrap(),
        )
        .unwrap();
        let mut ws = CurrentFrameWorkspace::new(info, T::default()).unwrap();
        let max = bd.max_sample();
        let samples: Vec<u16> = (0..(w * h) as u32)
            .map(|i| match (i * 7 + seed) % 11 {
                0 => 0,
                1 => max,
                _ => ((i.wrapping_mul(2_654_435_761) ^ (seed * 40_503)) >> 7) as u16 % (max + 1),
            })
            .collect();
        for (i, &s) in samples.iter().enumerate() {
            ws.set_reconstructed_sample(PlaneId::Y, i % w, i / w, T::try_from_u16(s).unwrap())
                .unwrap();
        }
        (ws, samples)
    }

    fn oracle_blend(
        frame: &mut [u16],
        fw: usize,
        (x, y, w, h): (usize, usize, usize, usize),
        intra: &[u16],
        ist: usize,
        mask: impl Fn(usize, usize) -> u16,
    ) {
        for r in 0..h {
            for c in 0..w {
                let wt = u32::from(mask(r, c));
                let at = (y + r) * fw + x + c;
                frame[at] =
                    ((wt * u32::from(intra[r * ist + c]) + (64 - wt) * u32::from(frame[at]) + 32)
                        >> 6) as u16;
            }
        }
    }

    #[test]
    fn wedge_masks_and_weight_tables_match_oracle() {
        assert_eq!(
            (
                II_WEIGHTS_1D[0],
                II_WEIGHTS_1D[18],
                II_WEIGHTS_1D[127],
                II_WEIGHTS_1D.len()
            ),
            (60, 32, 1, 128)
        );
        assert!(II_WEIGHTS_1D.windows(2).all(|p| p[0] >= p[1]));
        for (i, j) in [(0, 0), (3, 7), (63, 63)] {
            assert_eq!(intra_mode_variant_weight(InterIntraMode::Dc, i, j, 2), 32);
        }
        for (m, i, j) in [
            (InterIntraMode::Vertical, 4, 0),
            (InterIntraMode::Horizontal, 0, 4),
            (InterIntraMode::Smooth, 9, 4),
        ] {
            assert_eq!(
                intra_mode_variant_weight(m, i, j, 2),
                u16::from(II_WEIGHTS_1D[8])
            );
        }
        let mut mask = vec![0; 64 * 64];
        for lw in [8, 16, 32, 64] {
            for lh in [8, 16, 32, 64] {
                for idx in 0..MAX_WEDGE_TYPES {
                    for sign in [false, true] {
                        let rows: Vec<&[u8]> =
                            wedge_mask_rows(lw, lh, idx, sign).unwrap().collect();
                        assert_eq!(rows.len(), lh);
                        for sub @ (sx, sy) in [(0, 0), (1, 0), (1, 1)] {
                            let (w, h) = (lw >> sx, lh >> sy);
                            wedge_mask_into_with(
                                crate::test_backend(),
                                &mut mask,
                                (w, h),
                                (lw, lh),
                                (idx, sign),
                                sub,
                            )
                            .unwrap();
                            for y in 0..h {
                                for x in 0..w {
                                    let want = wedge_plane(lw, lh, idx, sign, sub, x, y).unwrap();
                                    assert_eq!(u16::from(mask[y * w + x]), want);
                                    if sx == 0 {
                                        assert_eq!(rows[y][x], mask[y * w + x]);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(
            wedge_mask_rows(8, 8, MAX_WEDGE_TYPES, false).is_err()
                && wedge_mask_rows(128, 128, 0, false).is_err()
        );
        assert!(
            wedge_mask_into_with(
                crate::test_backend(),
                &mut mask[..63],
                (8, 8),
                (8, 8),
                (0, false),
                (0, 0)
            )
            .is_err()
        );
        assert!(
            wedge_mask_into_with(
                crate::test_backend(),
                &mut mask,
                (8, 8),
                (8, 8),
                (0, false),
                (1, 1)
            )
            .is_err()
        );
    }

    fn check_blends<T: ReconSample>(bd: BitDepth) {
        let max = bd.max_sample();
        let modes = [
            InterIntraMode::Dc,
            InterIntraMode::Vertical,
            InterIntraMode::Horizontal,
            InterIntraMode::Smooth,
        ];
        let wsizes = [8, 16, 32, 64];
        for lw2 in 2..=6 {
            for lh2 in 2..=6 {
                let sz = IntraRectBlockSize::new(lw2, lh2).unwrap();
                let (w, h) = (sz.width(), sz.height());
                let intra: Vec<u16> = (0..w * h)
                    .map(|i| [max, 0, (i as u16).wrapping_mul(37) % (max + 1)][i % 3])
                    .collect();
                let intra_t: Vec<T> = intra.iter().map(|&s| T::try_from_u16(s).unwrap()).collect();
                for (n, blend) in modes
                    .into_iter()
                    .map(Ok)
                    .chain((0..MAX_WEDGE_TYPES).map(Err))
                    .enumerate()
                {
                    let (sx, sy) = [(0, 0), (1, 0), (1, 1)][n % 3];
                    let (lw, lh) = (w << sx, h << sy);
                    if blend.is_err() && !(wsizes.contains(&lw) && wsizes.contains(&lh)) {
                        continue;
                    }
                    for (frame, x, y) in [((w + 5, h + 3), 3, 2), ((w + 2, h - 1), 3, 1)] {
                        let (mut ws, mut want) = noisy_ws::<T>(bd, frame, n as u32);
                        let rect = (x, y, w.min(frame.0 - x), h.min(frame.1 - y));
                        match blend {
                            Ok(mode) => {
                                ws.blend_smooth_interintra_rect_with(
                                    crate::test_backend(),
                                    PlaneId::Y,
                                    x,
                                    y,
                                    sz,
                                    mode,
                                    &intra_t,
                                )
                                .unwrap();
                                oracle_blend(&mut want, frame.0, rect, &intra, w, |i, j| {
                                    intra_mode_variant_weight(mode, i, j, 128 / w.max(h))
                                });
                            }
                            Err(idx) => {
                                ws.blend_wedge_interintra_rect_with(
                                    crate::test_backend(),
                                    PlaneId::Y,
                                    x,
                                    y,
                                    sz,
                                    lw,
                                    lh,
                                    idx,
                                    sx,
                                    sy,
                                    &intra_t,
                                )
                                .unwrap();
                                oracle_blend(&mut want, frame.0, rect, &intra, w, |i, j| {
                                    wedge_plane(lw, lh, idx, false, (sx, sy), j, i).unwrap()
                                });
                            }
                        }
                        for (i, &w_s) in want.iter().enumerate() {
                            assert_eq!(
                                ws.reconstructed_sample(PlaneId::Y, i % frame.0, i / frame.0)
                                    .unwrap()
                                    .to_u16(),
                                w_s
                            );
                        }
                    }
                }
            }
        }
    }

    fn check_bawp<T: ReconSample>(bd: BitDepth) {
        let max = i32::from(bd.max_sample());
        for (w, h) in [
            (2, 4),
            (4, 4),
            (6, 8),
            (8, 4),
            (10, 2),
            (16, 8),
            (18, 3),
            (32, 2),
        ] {
            for (alpha, beta) in [(256, -128), (320, -9000), (-48, 70_000), (511, 3)] {
                let frame = (w + 3, h + 1);
                let (mut ws, mut want) = noisy_ws::<T>(bd, frame, w as u32);
                let ok = ws
                    .apply_bawp_rect_with(
                        crate::test_backend(),
                        PlaneId::Y,
                        PlaneRect::new(3, 1, w + 4, h).unwrap(),
                        alpha,
                        beta,
                    )
                    .is_ok();
                assert_eq!(ok, w % 4 == 0);
                if ok {
                    for (i, s) in want.iter_mut().enumerate() {
                        if i % frame.0 >= 3 && i / frame.0 >= 1 {
                            *s = ((i32::from(*s) * i32::from(alpha) + beta) >> 8).clamp(0, max)
                                as u16;
                        }
                    }
                }
                for (i, &w_s) in want.iter().enumerate() {
                    assert_eq!(
                        ws.reconstructed_sample(PlaneId::Y, i % frame.0, i / frame.0)
                            .unwrap()
                            .to_u16(),
                        w_s
                    );
                }
            }
        }
    }

    #[test]
    fn interintra_blends_extremes_overhang_and_bawp_match_oracle() {
        check_blends::<u8>(BitDepth::Eight);
        check_blends::<u16>(BitDepth::Ten);
        check_bawp::<u8>(BitDepth::Eight);
        check_bawp::<u16>(BitDepth::Ten);

        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Ten,
            PixelFormat::Monochrome,
            PlaneSize::new(32, 32).unwrap(),
            PlaneRect::new(0, 0, 32, 32).unwrap(),
        )
        .unwrap();
        let sz = IntraRectBlockSize::new(5, 5).unwrap();
        let intra: Vec<u16> = (0..1024)
            .map(|i| if i % 3 == 0 { 0 } else { 1023 })
            .collect();
        let modes = [
            InterIntraMode::Dc,
            InterIntraMode::Vertical,
            InterIntraMode::Horizontal,
            InterIntraMode::Smooth,
        ];
        for fill in [0u16, 1023] {
            for b in 0..modes.len() + MAX_WEDGE_TYPES {
                let mut ws = CurrentFrameWorkspace::new(info, fill).unwrap();
                if let Some(&m) = modes.get(b) {
                    ws.blend_smooth_interintra_rect_with(
                        crate::test_backend(),
                        PlaneId::Y,
                        0,
                        0,
                        sz,
                        m,
                        &intra,
                    )
                    .unwrap();
                } else {
                    ws.blend_wedge_interintra_rect_with(
                        crate::test_backend(),
                        PlaneId::Y,
                        0,
                        0,
                        sz,
                        32,
                        32,
                        b - modes.len(),
                        0,
                        0,
                        &intra,
                    )
                    .unwrap();
                }
                assert!((0..32).all(|y| {
                    (0..32).all(|x| ws.reconstructed_sample(PlaneId::Y, x, y).unwrap() <= 1023)
                }));
            }
        }
        let info8 = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Monochrome,
            PlaneSize::new(8, 6).unwrap(),
            PlaneRect::new(0, 0, 8, 6).unwrap(),
        )
        .unwrap();
        let mut ws = CurrentFrameWorkspace::new(info8, 0u8).unwrap();
        ws.blend_smooth_interintra_rect_with(
            crate::test_backend(),
            PlaneId::Y,
            4,
            4,
            IntraRectBlockSize::new(2, 2).unwrap(),
            InterIntraMode::Dc,
            &[100; 16],
        )
        .unwrap();
        for y in 0..6 {
            for x in 0..8 {
                assert_eq!(
                    ws.reconstructed_sample(PlaneId::Y, x, y).unwrap(),
                    if y >= 4 && x >= 4 { 50 } else { 0 }
                );
            }
        }
    }
}
