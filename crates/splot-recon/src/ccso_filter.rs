// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.19 CCSO (Cross-Component Sample Offset) SIMD row filter primitives.

use fearless_simd::{Simd, SimdBase, i8x32, i16x16, prelude::*, u8x16, u8x32, u16x16};
use splot_core::simd::SimdBackend;

use crate::ReconSample;

/// Maximum LUT entry count across all AV2 CCSO edge/band configurations (`3 * 3 * 8 <= 80`).
pub const CCSO_LUT_LEN: usize = 80;

/// AV2 § 7.19 base CCSO sample offset table.
pub const CCSO_OFFSET: [i32; 8] = [0, 1, -1, 3, -3, 7, -7, -10];

const CCSO_LANES: usize = 16;
const GROUP: usize = 2 * CCSO_LANES;

/// Per-plane CCSO row filter parameters unpacked from the frame header.
#[derive(Clone, Copy, Debug)]
pub struct CcsoRowConfig {
    /// Horizontal luma-to-plane subsampling shift (`0` or `1`).
    pub sub_x: usize,
    /// Two-interval edge classification mode (`ccso_edge_clf`).
    pub edge_clf: bool,
    /// Quantization step for luma tap differences.
    pub quant_step: i32,
    /// Number of edge intervals (`1`, `2`, or `3`).
    pub max_edge_interval: usize,
    /// Number of luma intensity bands.
    pub max_band: usize,
    /// Horizontal/vertical luma tap offsets `(dx, dy)` for the two edge taps.
    pub sample_offsets: [(isize, isize); 2],
    /// Maximum output sample value (`(1 << bit_depth) - 1`).
    pub max_sample: i32,
    /// Right shift converting a luma sample to its band index.
    pub band_shift: u8,
    /// Pre-scaled signed `i8` offset LUT stored as raw bytes for SIMD swizzles.
    pub offset_lut: [u8; CCSO_LUT_LEN],
    /// Active 16-entry LUT blocks (`1..=5`).
    pub lut_blocks: usize,
}

/// Applies AV2 § 7.19 CCSO in place to `destination[span.0..span.1]` using deblocked luma rows
/// clamped to `tile_clamp` (`(min_luma_x, max_luma_x)`). Returns `false` if slices are short.
#[inline]
pub fn ccso_filter_row_with<D: ReconSample, L: ReconSample>(
    backend: SimdBackend,
    destination: &mut [D],
    center_row: &[L],
    offset_rows: Option<(&[L], &[L])>,
    (x_start, x_end): (usize, usize),
    tile_clamp: (usize, usize),
    config: &CcsoRowConfig,
) -> bool {
    let args = (destination, center_row, offset_rows, x_start, x_end);
    splot_core::with_simd!(backend, simd => match config.sub_x {
        0 => ccso_lanes_span::<_, D, L, 0>(simd, args, tile_clamp, config),
        1 => ccso_lanes_span::<_, D, L, 1>(simd, args, tile_clamp, config),
        _ => None,
    })
    .is_some()
}

type CcsoRowArgs<'a, D, L> = (
    &'a mut [D],
    &'a [L],
    Option<(&'a [L], &'a [L])>,
    usize,
    usize,
);

/// Borrows a complete luma span or replicates the nearest sample at each tile edge.
#[inline]
fn ccso_taps<'a, L: ReconSample>(
    row: &'a [L],
    start: isize,
    (min, max): (usize, usize),
    staged: &'a mut [L],
) -> Option<&'a [L]> {
    if start >= min as isize && start + staged.len() as isize <= max as isize + 1 {
        return row.get(start as usize..start as usize + staged.len());
    }
    let left = (min as isize - start).clamp(0, staged.len() as isize) as usize;
    let first = (start.max(min as isize) as usize).min(max + 1);
    let len = (max + 1 - first).min(staged.len() - left);
    let inside = row.get(first..first + len)?;
    staged[..left].fill(*row.get(min)?);
    staged[left..left + len].copy_from_slice(inside); // splot-copy-ok: one clipped CCSO group
    staged[left + len..].fill(*row.get(max)?);
    Some(staged)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_luma<S: Simd, V: SimdBase<S>, const SUB_X: usize>(
    simd: S,
    row: &[V::Element],
) -> Option<V> {
    let low = V::from_slice(simd, row.get(..V::LEN)?);
    if SUB_X == 0 {
        return Some(low);
    }
    Some(low.unzip_low(V::from_slice(simd, row.get(V::LEN..2 * V::LEN)?)))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn ccso_lanes_span<S: Simd, D: ReconSample, L: ReconSample, const SUB_X: usize>(
    simd: S,
    (destination, center_row, offset_rows, x_start, x_end): CcsoRowArgs<'_, D, L>,
    tile_clamp: (usize, usize),
    config: &CcsoRowConfig,
) -> Option<()> {
    splot_core::in_scope!(simd, {
        let [dx0, dx1] = if offset_rows.is_some() {
            config.sample_offsets.map(|(dx, _)| dx)
        } else {
            [0; 2]
        };
        let (row0, row1) = offset_rows.unwrap_or((center_row, center_row));
        let step = CCSO_LANES << SUB_X;
        let blocks = config.lut_blocks;
        let (class_weight0, class_weight1) =
            (config.max_edge_interval * config.max_band, config.max_band);
        macro_rules! edge_offset {
            ($vec:ident, $elem:ty, $r0:expr, $r1:expr, $centers:expr, $q:expr) => {{
                let (r0, r1, centers, q, zero) = ($r0, $r1, $centers, $q, $vec::splat(simd, 0));
                let (w0, w1) = (
                    $vec::splat(simd, class_weight0 as $elem),
                    $vec::splat(simd, class_weight1 as $elem),
                );
                let mut offset = r0.saturating_add(q).simd_ge(centers).select(w0, zero)
                    + r1.saturating_add(q).simd_ge(centers).select(w1, zero);
                if !config.edge_clf {
                    let threshold = centers.saturating_add(q);
                    offset += r0.simd_gt(threshold).select(w0, zero)
                        + r1.simd_gt(threshold).select(w1, zero);
                }
                offset
            }};
        }
        let quant_step_u16 = u16x16::splat(simd, config.quant_step as u16);
        let index_u16 = {
            #[inline(always)]
            |rows: [&[L]; 3]| -> Option<u8x16<S>> {
                let [center, row0, row1] = rows;
                let load = {
                    #[inline(always)]
                    |row| ccso_luma::<S, u16x16<S>, SUB_X>(simd, L::u16_slice(row)?)
                };
                let centers = load(center)?;
                let mut index = centers >> u32::from(config.band_shift);
                if offset_rows.is_some() {
                    index += edge_offset!(
                        u16x16,
                        u16,
                        load(row0)?,
                        load(row1)?,
                        centers,
                        quant_step_u16
                    );
                }
                let (low, high) = simd.split_u16x16(index);
                Some(simd.narrow_u16x8(low, high))
            }
        };
        let max_sample = i16x16::splat(simd, config.max_sample as i16);
        let quant_step = u8x32::splat(simd, config.quant_step.clamp(0, 255) as u8);
        let band_shift = u32::from(config.band_shift.min(8));
        let band_mask = u8x32::splat(simd, (0xffu16 >> band_shift) as u8);
        let bias = u8x32::splat(simd, 0x80);
        let luma = {
            #[inline(always)]
            |row: &[L]| ccso_luma::<S, u8x32<S>, SUB_X>(simd, L::u8_slice(row)?)
        };
        let wide_index = {
            #[inline(always)]
            |centers: &[L], taps0: &[L], taps1: &[L]| -> Option<u8x32<S>> {
                if L::u8_slice(centers).is_none() {
                    let half = {
                        #[inline(always)]
                        |at: usize| {
                            index_u16([centers.get(at..)?, taps0.get(at..)?, taps1.get(at..)?])
                        }
                    };
                    return Some(simd.combine_u8x16(half(0)?, half(step)?));
                }
                let centers = luma(centers)?;
                let mut index = (centers.bitcast::<u16x16<S>>() >> band_shift)
                    .bitcast::<u8x32<S>>()
                    & band_mask;
                if offset_rows.is_some() {
                    let (row0, row1) = (luma(taps0)?, luma(taps1)?);
                    index += edge_offset!(u8x32, u8, row0, row1, centers, quant_step);
                }
                Some(index)
            }
        };
        let add = {
            #[inline(always)]
            |offset: u8x32<S>, output: &mut [D; GROUP]| {
                let offset = offset.bitcast::<i8x32<S>>();
                if let Some(bytes) = D::u8_slice_mut(output) {
                    let samples = (u8x32::from_slice(simd, bytes) ^ bias).bitcast::<i8x32<S>>();
                    (samples.saturating_add(offset).bitcast::<u8x32<S>>() ^ bias)
                        .store_slice(bytes);
                    return Some(());
                }
                let (low, high) = simd.widen_i8x32(offset);
                let words = D::u16_slice_mut(output)?;
                for (output, offset) in words
                    .as_chunks_mut::<CCSO_LANES>()
                    .0
                    .iter_mut()
                    .zip([low, high])
                {
                    let lanes = u16x16::from_slice(simd, output);
                    let lanes = (lanes.bitcast::<i16x16<S>>() + offset)
                        .max(i16x16::splat(simd, 0))
                        .min(max_sample);
                    lanes.bitcast::<u16x16<S>>().store_slice(output);
                }
                Some(())
            }
        };
        let table = |at: usize| {
            let t = u8x16::from_slice(simd, &config.offset_lut[at * 16..at * 16 + 16]);
            simd.combine_u8x16(t, t)
        };
        let first_table = table(0);
        let lookup = |index: u8x32<S>| {
            let low = index & 15;
            let mut offset = first_table.swizzle_dyn_within_blocks(low);
            for block in 1..blocks {
                let entries = table(block).swizzle_dyn_within_blocks(low);
                offset = index
                    .simd_gt((16 * block - 1) as u8)
                    .select(entries, offset);
            }
            offset
        };

        let (min, max) = tile_clamp;
        let radius = dx0.unsigned_abs().max(dx1.unsigned_abs());
        let safe_start = (min + radius).div_ceil(1 << SUB_X);
        let first = if x_start < safe_start {
            (x_start + GROUP).max(safe_start).min(x_end)
        } else {
            x_start
        };
        let reach = (max + 1)
            .min(center_row.len())
            .min(row0.len())
            .min(row1.len());
        let last = x_end.min(reach.saturating_sub(radius) >> SUB_X);
        let end = first + (last.saturating_sub(first) / GROUP) * GROUP;
        if first < end {
            let range = |dx: isize| {
                Some(
                    (first << SUB_X).checked_add_signed(dx)?
                        ..(end << SUB_X).checked_add_signed(dx)?,
                )
            };
            let wide_lanes = center_row
                .get(range(0)?)?
                .chunks_exact(2 * step)
                .zip(row0.get(range(dx0)?)?.chunks_exact(2 * step))
                .zip(row1.get(range(dx1)?)?.chunks_exact(2 * step))
                .zip(destination.get_mut(first..end)?.as_chunks_mut::<GROUP>().0);
            for (((centers, tap0), tap1), output) in wide_lanes {
                add(lookup(wide_index(centers, tap0, tap1)?), output)?;
            }
        }
        if first == x_start && end == x_end {
            return Some(());
        }
        let [a, b, c] = &mut [[L::default(); 2 * GROUP]; 3];
        for (start, stop) in [(x_start, first), (end, x_end)] {
            for (i, samples) in destination
                .get_mut(start..stop)?
                .chunks_mut(GROUP)
                .enumerate()
            {
                let at = ((start + i * GROUP) << SUB_X) as isize;
                let center = ccso_taps(center_row, at, tile_clamp, &mut a[..2 * step])?;
                let tap0 = ccso_taps(row0, at + dx0, tile_clamp, &mut b[..2 * step])?;
                let tap1 = ccso_taps(row1, at + dx1, tile_clamp, &mut c[..2 * step])?;
                let offset = lookup(wide_index(center, tap0, tap1)?);
                if let Some(output) = samples.first_chunk_mut::<GROUP>() {
                    add(offset, output)?;
                } else {
                    let mut group = [D::default(); GROUP];
                    group[..samples.len()].copy_from_slice(samples); // splot-copy-ok: one partial CCSO group
                    add(offset, &mut group)?;
                    samples.copy_from_slice(&group[..samples.len()]); // splot-copy-ok: one partial CCSO group
                }
            }
        }
        Some(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_row(
        dst: &mut [u16],
        center_row: &[u16],
        offset_rows: Option<(&[u16], &[u16])>,
        (x_start, x_end): (usize, usize),
        (min_x, max_x): (usize, usize),
        cfg: &CcsoRowConfig,
    ) {
        let score = |diff: i32| {
            if diff > cfg.quant_step && !cfg.edge_clf {
                2
            } else {
                usize::from(diff >= -cfg.quant_step)
            }
        };
        let clamp = |x: isize| x.clamp(min_x as isize, max_x as isize) as usize;
        for (x, out) in dst.iter_mut().enumerate().take(x_end).skip(x_start) {
            let xl = (x << cfg.sub_x) as isize;
            let c = i32::from(center_row[clamp(xl)]);
            let band = (c as usize) >> cfg.band_shift;
            let idx = if let Some((r0, r1)) = offset_rows {
                let s0 = score(i32::from(r0[clamp(xl + cfg.sample_offsets[0].0)]) - c);
                let s1 = score(i32::from(r1[clamp(xl + cfg.sample_offsets[1].0)]) - c);
                (s0 * cfg.max_edge_interval + s1) * cfg.max_band + band
            } else {
                band
            };
            let delta = i32::from(cfg.offset_lut[idx] as i8);
            *out = (i32::from(*out) + delta).clamp(0, cfg.max_sample) as u16;
        }
    }

    #[test]
    fn ccso_simd_matches_scalar_oracle_across_lane_boundaries() {
        let mut seed = 0x51a7_c0de_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            seed >> 16
        };
        let offsets = [
            [(0, -1), (0, 1)],
            [(-1, 0), (1, 0)],
            [(-2, -1), (2, 1)],
            [(2, 0), (-2, 0)],
        ];
        for (bits, max_s) in [(8u8, 255u16), (10, 1023)] {
            for sub_x in [0usize, 1] {
                for (bo_only, edge_clf, band_log2) in
                    [(true, false, 4u8), (false, true, 3), (false, false, 3)]
                {
                    let max_edge = if bo_only {
                        1
                    } else if edge_clf {
                        2
                    } else {
                        3
                    };
                    let max_band = 1usize << band_log2;
                    let total = max_edge * max_edge * max_band;
                    let mut lut = [0u8; CCSO_LUT_LEN];
                    for entry in &mut lut[..total] {
                        let base = CCSO_OFFSET[(next() as usize) % CCSO_OFFSET.len()];
                        *entry = (base * 3) as i8 as u8;
                    }
                    for &sample_offsets in &offsets {
                        let cfg = CcsoRowConfig {
                            sub_x,
                            edge_clf,
                            quant_step: 16,
                            max_edge_interval: max_edge,
                            max_band,
                            sample_offsets,
                            max_sample: i32::from(max_s),
                            band_shift: bits - band_log2,
                            offset_lut: lut,
                            lut_blocks: total.div_ceil(16),
                        };
                        for width in [1usize, 3, 15, 16, 17, 31, 32, 33, 49, 65] {
                            let luma_w = (width << sub_x) + 4;
                            for pat in 0..4u32 {
                                let make = |n: usize, next: &mut dyn FnMut() -> u32| -> Vec<u16> {
                                    (0..n)
                                        .map(|i| match pat {
                                            0 => 0,
                                            1 => max_s,
                                            2 => {
                                                if i & 1 == 0 {
                                                    0
                                                } else {
                                                    max_s
                                                }
                                            }
                                            _ => (next() % (u32::from(max_s) + 1)) as u16,
                                        })
                                        .collect()
                                };
                                let c = make(luma_w, &mut next);
                                let t0 = make(luma_w, &mut next);
                                let t1 = make(luma_w, &mut next);
                                let base = make(width, &mut next);
                                let span = (width.min(1) & 1, width);
                                let clamp = (0, luma_w - 1);
                                let mut want = base.clone();
                                scalar_row(
                                    &mut want,
                                    &c,
                                    (!bo_only).then_some((&t0[..], &t1[..])),
                                    span,
                                    clamp,
                                    &cfg,
                                );
                                let mut got16 = base.clone();
                                assert!(ccso_filter_row_with(
                                    crate::test_backend(),
                                    &mut got16,
                                    &c,
                                    (!bo_only).then_some((&t0[..], &t1[..])),
                                    span,
                                    clamp,
                                    &cfg,
                                ));
                                assert_eq!(got16, want, "u16 bits={bits} sub_x={sub_x} w={width}");
                                if bits == 8 {
                                    let c8: Vec<u8> = c.iter().map(|&v| v as u8).collect();
                                    let t08: Vec<u8> = t0.iter().map(|&v| v as u8).collect();
                                    let t18: Vec<u8> = t1.iter().map(|&v| v as u8).collect();
                                    let mut got8: Vec<u8> = base.iter().map(|&v| v as u8).collect();
                                    assert!(ccso_filter_row_with(
                                        crate::test_backend(),
                                        &mut got8,
                                        &c8,
                                        (!bo_only).then_some((&t08[..], &t18[..])),
                                        span,
                                        clamp,
                                        &cfg,
                                    ));
                                    assert!(got8.iter().map(|&v| u16::from(v)).eq(want));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
