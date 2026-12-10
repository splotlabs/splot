// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex D.5 alpha blending within the intersection of texture and alpha rows.

use fearless_simd::{Simd, prelude::*, u8x16, u16x8, u32x4, u32x8};
use splot_core::simd::SimdBackend;

use crate::{ReconError, ReconSample, Result, intra_dc_math::IntraLaneSample};

/// Samples from the visible part of an alpha plane row.
#[derive(Clone, Copy, Debug)]
pub enum AtlasAlphaRow<'a> {
    /// Eight-bit samples.
    Eight(&'a [u8]),
    /// Ten-bit samples in the low ten bits of each word.
    Ten(&'a [u16]),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NearestRoute {
    Copy,
    Unzip,
    Shuffle,
    Gather,
}

#[inline]
fn nearest_route(source: u32, width: u32, step: u32) -> NearestRoute {
    if width == source {
        return if step == 1 {
            NearestRoute::Copy
        } else {
            NearestRoute::Unzip
        };
    }
    if u64::from(step) * u64::from(source) <= u64::from(width) {
        NearestRoute::Shuffle
    } else {
        NearestRoute::Gather
    }
}

#[cfg(feature = "test-oracle")]
/// Reports the nearest-row body selected by the production geometry.
pub fn atlas_nearest_route(source: u32, width: u32, step: u32) -> &'static str {
    match nearest_route(source, width, step) {
        NearestRoute::Copy => "atlas.nearest.native-copy",
        NearestRoute::Unzip => "atlas.nearest.unzip",
        NearestRoute::Shuffle => {
            if (8 * u64::from(step) * u64::from(source)).is_multiple_of(u64::from(width)) {
                "atlas.nearest.fixed-shuffle"
            } else {
                "atlas.nearest.phase-shuffle"
            }
        }
        NearestRoute::Gather => "atlas.nearest.gather-shuffle",
    }
}

/// Decoded samples that support atlas composition.
pub trait AtlasSample: ReconSample {
    /// Blends aligned texture and alpha rows into the destination with Annex D.5 rounding.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    fn blend_atlas_row(
        backend: SimdBackend,
        canvas: &mut [Self],
        texture: &[Self],
        alpha: AtlasAlphaRow<'_>,
    ) -> Result<()>;

    /// Resamples one clipped run by selecting the sample at floor(x * source width / target width).
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    fn nearest_atlas_row(
        backend: SimdBackend,
        out: &mut [Self],
        source: &[Self],
        width: u32,
        first: u32,
        subsampled_x: bool,
    ) -> Result<()>;
}

impl<T: IntraLaneSample> AtlasSample for T {
    fn blend_atlas_row(
        backend: SimdBackend,
        canvas: &mut [T],
        texture: &[T],
        alpha: AtlasAlphaRow<'_>,
    ) -> Result<()> {
        for len in [
            texture.len(),
            match alpha {
                AtlasAlphaRow::Eight(row) => row.len(),
                AtlasAlphaRow::Ten(row) => row.len(),
            },
        ] {
            if len != canvas.len() {
                return Err(ReconError::BufferLengthMismatch {
                    expected: canvas.len(),
                    actual: len,
                });
            }
        }
        splot_core::with_simd!(backend, simd => match alpha {
            AtlasAlphaRow::Eight(row) => blend(simd, canvas, texture, row, 8),
            AtlasAlphaRow::Ten(row) => blend(simd, canvas, texture, row, 10),
        });
        Ok(())
    }

    fn nearest_atlas_row(
        backend: SimdBackend,
        out: &mut [T],
        source: &[T],
        width: u32,
        first: u32,
        subsampled_x: bool,
    ) -> Result<()> {
        if out.is_empty() {
            return Ok(());
        }
        if source.is_empty() {
            return Err(ReconError::ZeroDimension {
                field: "atlas source width",
            });
        }
        let source_width =
            u32::try_from(source.len()).map_err(|_| ReconError::ArithmeticOverflow {
                context: "atlas source width",
            })?;
        let step = 1 + u32::from(subsampled_x);
        let available = width.saturating_sub(first).div_ceil(step) as usize;
        if out.len() > available {
            return Err(ReconError::BufferLengthMismatch {
                expected: out.len(),
                actual: available,
            });
        }
        let route = nearest_route(source_width, width, step);
        if route == NearestRoute::Copy {
            out.copy_from_slice(&source[first as usize..][..out.len()]); // splot-copy-ok: place a native row in the presentation canvas
            return Ok(());
        }
        splot_core::with_simd!(backend, simd => splot_core::in_scope!(simd, {
            if route == NearestRoute::Unzip {
                for (group, out) in out.chunks_mut(8).enumerate() {
                    let start = first as usize + group * 16;
                    let lo = load(simd, &source[start..]);
                    let hi = load(simd, source.get(start + 8..).unwrap_or(&[]));
                    store(simd, simd.unzip_low_u16x8(lo, hi), out);
                }
            } else if route == NearestRoute::Shuffle {
                let width = u64::from(width);
                let delta = u64::from(step) * u64::from(source_width);
                let mut offsets = [0u32; 8];
                let mut thresholds = [0u32; 8];
                let (mut advance, mut fraction) = (0u64, 0u64);
                for (offset, threshold) in offsets.iter_mut().zip(&mut thresholds) {
                    *offset = advance as u32;
                    *threshold = (width - fraction) as u32;
                    fraction += delta;
                    if fraction >= width {
                        fraction -= width;
                        advance += 1;
                    }
                }
                let offsets = u32x8::load_array(simd, offsets);
                let thresholds = u32x8::load_array(simd, thresholds);
                let first = u64::from(first) * u64::from(source_width);
                let mut index = first / width;
                let mut phase = first % width;
                let shuffle_mask = |phase: u64| {
                    let crosses = u32x8::splat(simd, phase as u32).simd_ge(thresholds);
                    let indices = offsets + crosses.select(u32x8::splat(simd, 1), u32x8::splat(simd, 0));
                    let (lo, hi) = simd.split_u32x8(indices);
                    let mask = simd.narrow_u32x4(lo, hi) * 0x0202 + u16::from_ne_bytes([0, 1]);
                    mask.bitcast::<u8x16<_>>()
                };
                let write_group = |out: &mut [T], index: u64, mask| {
                    let samples = load(simd, &source[index as usize..]).bitcast::<u8x16<_>>();
                    store(simd, samples.swizzle_dyn_precise(mask).bitcast(), out);
                };
                if fraction == 0 {
                    let mask = shuffle_mask(phase);
                    for out in out.chunks_mut(8) {
                        write_group(out, index, mask);
                        index += advance;
                    }
                } else {
                    for out in out.chunks_mut(8) {
                        write_group(out, index, shuffle_mask(phase));
                        index += advance;
                        phase += fraction;
                        if phase >= width {
                            phase -= width;
                            index += 1;
                        }
                    }
                }
            } else {
                for (group, out) in out.chunks_mut(8).enumerate() {
                    let mut indices = [0; 8];
                    for (lane, index) in indices.iter_mut().take(out.len()).enumerate() {
                        let x = first + (group * 8 + lane) as u32 * step;
                        *index = (u64::from(x) * u64::from(source_width) / u64::from(width)) as usize;
                    }
                    let mut value = u8x16::splat(simd, 0);
                    let mut lane = 0;
                    while lane < out.len() {
                        let start = indices[lane];
                        let mut select = [0x80; 16];
                        while lane < out.len() && indices[lane] - start < 8 {
                            let byte = 2 * (indices[lane] - start) as u8;
                            select[2 * lane] = byte;
                            select[2 * lane + 1] = byte + 1;
                            lane += 1;
                        }
                        let samples = load(simd, &source[start..]).bitcast::<u8x16<_>>();
                        value |= samples.swizzle_dyn_precise(u8x16::load_array(simd, select));
                    }
                    store(simd, value.bitcast(), out);
                }
            }
        }));
        Ok(())
    }
}

fn load<S: Simd, T: IntraLaneSample>(simd: S, source: &[T]) -> u16x8<S> {
    if let Some(full) = source.first_chunk::<8>() {
        return T::load8(simd, full);
    }
    let mut padded = [T::default(); 8];
    padded[..source.len()].copy_from_slice(source); // splot-copy-ok: pad a partial SIMD load
    T::load8(simd, &padded)
}

fn blend<S: Simd, T: IntraLaneSample, A: IntraLaneSample>(
    simd: S,
    canvas: &mut [T],
    texture: &[T],
    alpha: &[A],
    depth: u32,
) {
    splot_core::in_scope!(simd, {
        let alpha_max = 1 << depth;
        let bias = u32x4::splat(simd, alpha_max / 2);
        for ((out, foreground), mask) in canvas
            .chunks_mut(8)
            .zip(texture.chunks(8))
            .zip(alpha.chunks(8))
        {
            let weights = load(simd, mask);
            let background = load(simd, out);
            let front = load(simd, foreground);
            let result = if T::MAX_VALUE == 255 && A::MAX_VALUE == 255 {
                ((background << 8) + (front - background) * weights + u16x8::splat(simd, 128)) >> 8
            } else {
                let inverse = u16x8::splat(simd, alpha_max as u16) - weights;
                let (back_lo, back_hi) = background.widening_mul(inverse);
                let (front_lo, front_hi) = front.widening_mul(weights);
                let low = (back_lo + front_lo + bias) >> depth;
                let high = (back_hi + front_hi + bias) >> depth;
                low.narrow(high)
            };
            store(simd, result, out);
        }
    });
}

fn store<S: Simd, T: IntraLaneSample>(simd: S, value: u16x8<S>, out: &mut [T]) {
    if let Some(chunk) = out.first_chunk_mut::<8>() {
        T::store8(simd, value, chunk);
    } else {
        let mut padded = [T::default(); 8];
        T::store8(simd, value, &mut padded);
        out.copy_from_slice(&padded[..out.len()]); // splot-copy-ok: store only visible SIMD lanes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_rounding_for_eight_and_ten_bit_textures() {
        baseline_simd!(simd => {
            let mut luma = [20u8; 3];
            blend(simd, &mut luma, &[220; 3], &[0u8, 128, 255], 8);
            assert_eq!(luma, [20, 120, 219]);
            let mut chroma = [20u16; 3];
            blend(simd, &mut chroma, &[220; 3], &[0u8, 128, 255], 8);
            assert_eq!(chroma, [20, 120, 219]);
        });
    }

    #[test]
    fn blend_matches_integer_oracle_for_all_tail_lengths() {
        fn check<T: AtlasSample>(depth: u8, alpha_depth: u8) {
            let backend = crate::test_backend();
            let mask = (1_u16 << depth) - 1;
            let alpha_max = 1_u32 << alpha_depth;
            let mut random = 0x75ed_c04au32;
            let mut next = || {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (random >> 16) as u16
            };
            let mut pixels = || {
                (0..65)
                    .map(|i| {
                        let sample = match i % 8 {
                            0 => 0,
                            1 => mask,
                            _ => next() & mask,
                        };
                        T::try_from_u16(sample).unwrap()
                    })
                    .collect::<Vec<_>>()
            };
            let initial = pixels();
            let texture = pixels();
            let alpha: Vec<_> = (0..65)
                .map(|i| match i % 8 {
                    2 => 0,
                    3 => alpha_max as u16 - 1,
                    _ => next() & (alpha_max as u16 - 1),
                })
                .collect();
            let bytes: Vec<_> = alpha.iter().map(|&v| v as u8).collect();
            for len in 0..=initial.len() {
                let mut out = initial.clone();
                let row = if alpha_depth == 8 {
                    AtlasAlphaRow::Eight(&bytes[..len])
                } else {
                    AtlasAlphaRow::Ten(&alpha[..len])
                };
                T::blend_atlas_row(backend, &mut out[..len], &texture[..len], row).unwrap();
                for (i, &sample) in out.iter().enumerate() {
                    let bg = u32::from(initial[i].to_u16());
                    let fg = u32::from(texture[i].to_u16());
                    let a = u32::from(alpha[i]);
                    let want = if i < len {
                        ((alpha_max - a) * bg + a * fg + alpha_max / 2) >> alpha_depth
                    } else {
                        bg
                    };
                    assert_eq!(u32::from(sample.to_u16()), want);
                }
            }
        }
        for alpha_depth in [8, 10] {
            check::<u8>(8, alpha_depth);
            check::<u16>(10, alpha_depth);
        }
    }

    #[test]
    fn nearest_atlas_rows_match_scalar_coordinates_across_backends() {
        use splot_core::simd::{SimdPolicy, resolve_backend};

        fn check<T: AtlasSample>(backend: SimdBackend, mask: u16) {
            let source: Vec<_> = (0..80u16)
                .map(|i| T::try_from_u16((i * 193 + 37) & mask).unwrap())
                .collect();
            let guard = T::try_from_u16(251).unwrap();
            for width in [17u32, 80, 129, 160, 177, u32::MAX] {
                for step in [1u32, 2] {
                    for first in [0u32, 1, 2, 7, 15, width - 9, width - 1] {
                        for len in 0..=(width - first).div_ceil(step).min(33) as usize {
                            let mut out = vec![guard; len + 2];
                            T::nearest_atlas_row(
                                backend,
                                &mut out[1..=len],
                                &source,
                                width,
                                first,
                                step == 2,
                            )
                            .unwrap();
                            assert_eq!(out[0].to_u16(), guard.to_u16());
                            assert_eq!(out[len + 1].to_u16(), guard.to_u16());
                            for (i, &got) in out[1..=len].iter().enumerate() {
                                let x = u64::from(first) + i as u64 * u64::from(step);
                                assert_eq!(
                                    got.to_u16(),
                                    source[(x * source.len() as u64 / u64::from(width)) as usize]
                                        .to_u16()
                                );
                            }
                        }
                    }
                }
            }
        }

        for policy in [SimdPolicy::Auto, SimdPolicy::Sse2, SimdPolicy::Avx2] {
            if let Ok(backend) = resolve_backend(policy) {
                check::<u8>(backend.backend(), 255);
                check::<u16>(backend.backend(), 1023);
            }
        }
    }
}
