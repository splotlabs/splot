// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Vectorized film-grain scaling evaluation (256-byte swizzle lookup for 8-bit and 10-bit planes, constant-scale splat, and fused luma grain application per AV2 § 7.21.7.5).

use fearless_simd::{Simd, i8x64, i16x16, prelude::*, u8x64, u16x16};

use crate::{ReconSample, Result};

use super::{
    GrainLanes, NoiseParams, PackedScaleLut, ScaleLut, ScaleTable, add_noise_vector, last_group,
    store_last_group, validate_noise_max,
};

#[expect(clippy::inline_always)]
#[inline(always)]
fn load_four<S: Simd, T, V, const N: usize, const M: usize>(simd: S, src: &[T; M]) -> [V; 4]
where
    V: fearless_simd::SimdBase<S, Element = T, Array = [T; N]>,
{
    let parts = src.as_chunks::<N>().0;
    core::array::from_fn(|k| V::load_array_ref(simd, &parts[k]))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn load_byte_tables<S: Simd>(simd: S, table: &[u8; 256]) -> [u8x64<S>; 4] {
    load_four(simd, table)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn lookup_256<S: Simd>(simd: S, [a, b, c, d]: &[u8x64<S>; 4], index: u8x64<S>) -> u8x64<S> {
    let in_half = index & u8x64::splat(simd, 127);
    index
        .bitcast::<i8x64<S>>()
        .simd_lt(i8x64::splat(simd, 0))
        .select(
            simd.concat_swizzle_dyn_u8x64(*c, *d, in_half),
            simd.concat_swizzle_dyn_u8x64(*a, *b, in_half),
        )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn widen_u8_64<S: Simd>(simd: S, values: u8x64<S>) -> [i16x16<S>; 4] {
    let (lo, hi) = simd.split_u8x64(values);
    let (v0, v1) = lo.widen();
    let (v2, v3) = hi.widen();
    [v0.bitcast(), v1.bitcast(), v2.bitcast(), v3.bitcast()]
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn load_u16_64<S: Simd>(simd: S, src: &[u16; 64]) -> [u16x16<S>; 4] {
    load_four(simd, src)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn clamp_u16_indices_64<S: Simd>(simd: S, indices: [u16x16<S>; 4], shift: u32) -> u8x64<S> {
    let max_x = u16x16::splat(simd, 255);
    let clamp = |v: u16x16<S>| (v >> shift).min(max_x);
    simd.combine_u8x32(
        clamp(indices[0]).narrow(clamp(indices[1])),
        clamp(indices[2]).narrow(clamp(indices[3])),
    )
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn lookup_scale_u16_64<S: Simd>(
    simd: S,
    tables: &[u8x64<S>; 4],
    packed: Option<&PackedScaleLut>,
    indices: [u16x16<S>; 4],
    extra_bits: u8,
) -> [i16x16<S>; 4] {
    let shift = u32::from(extra_bits);
    let idx = clamp_u16_indices_64(simd, indices, shift);
    let entry = widen_u8_64(simd, lookup_256(simd, tables, idx));
    if extra_bits == 0 {
        return entry;
    }
    let (start, delta): ([i16x16<S>; 4], [i16x16<S>; 4]) = if let Some(packed) = packed {
        let s_mask = i16x16::splat(simd, (1 << packed.s_bits) - 1);
        (
            core::array::from_fn(|k| (entry[k] & s_mask) + packed.min_s),
            core::array::from_fn(|k| (entry[k] >> u32::from(packed.s_bits)) + packed.min_d),
        )
    } else {
        let next_idx = simd.saturating_add_u8x64(idx, u8x64::splat(simd, 1));
        let next = widen_u8_64(simd, lookup_256(simd, tables, next_idx));
        (entry, core::array::from_fn(|k| next[k] - entry[k]))
    };
    let mask = i16x16::splat(simd, (1 << shift) - 1);
    let round = i16x16::splat(simd, 1 << (shift - 1));
    core::array::from_fn(|k| {
        let rem = indices[k].bitcast::<i16x16<S>>() & mask;
        start[k] + ((delta[k] * rem + round) >> shift)
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn apply_noise_u16_64<S: Simd>(
    simd: S,
    orig: [u16x16<S>; 4],
    scale: [i16x16<S>; 4],
    noise: &[i16; 64],
    row: &mut [u16; 64],
    params: NoiseParams,
) {
    let out = row.as_chunks_mut::<16>().0;
    let noise = noise.as_chunks::<16>().0;
    for k in 0..4 {
        let res = add_noise_vector(
            simd,
            orig[k].bitcast(),
            scale[k],
            i16x16::load_array_ref(simd, &noise[k]),
            params,
        );
        res.bitcast::<u16x16<S>>().store_array(&mut out[k]);
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn store_i16_blocks<S: Simd, const K: usize, const N: usize>(
    values: [i16x16<S>; K],
    out: &mut [i16; N],
) {
    let halves = out.as_chunks_mut::<16>().0;
    for k in 0..K {
        values[k].store_array(&mut halves[k]);
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn map_row_to_i16<T: Copy + Default, const N: usize>(
    dst: &mut [i16],
    src: &[T],
    mut apply: impl FnMut(&[T; N], &mut [i16; N]),
) {
    let len = dst.len().min(src.len());
    if len == 0 {
        return;
    }
    let (dst, src) = (&mut dst[..len], &src[..len]);
    for (output, input) in dst
        .as_chunks_mut::<N>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<N>().0)
    {
        apply(input, output);
    }
    if !len.is_multiple_of(N) {
        let tail = last_group::<T, N>(src);
        store_last_group(dst, |slot| apply(&tail, slot));
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn map_row_with_noise<T: Copy + Default, const N: usize>(
    dst: &mut [T],
    src: &[T],
    noise: &[i16],
    mut apply: impl FnMut(&mut [T; N], &[T; N], &[i16; N]),
) {
    let len = dst.len().min(src.len()).min(noise.len());
    if len == 0 {
        return;
    }
    let (dst, src, noise) = (&mut dst[..len], &src[..len], &noise[..len]);
    for ((out, samples), grain) in dst
        .as_chunks_mut::<N>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<N>().0)
        .zip(noise.as_chunks::<N>().0)
    {
        apply(out, samples, grain);
    }
    if !len.is_multiple_of(N) {
        let samples = last_group::<T, N>(src);
        let grain = last_group::<i16, N>(noise);
        store_last_group(dst, |out| apply(out, &samples, &grain));
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn scale_index_row<S: Simd>(
    simd: S,
    kernels: crate::KernelSelection,
    scale: &mut [i16],
    index: &[i16],
    lut: &ScaleLut,
) {
    let extra_bits = lut.bit_depth - 8;
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && let ScaleTable::Bytes { table, .. } = &lut.table
        && scale.len().min(index.len()) >= 32
    {
        crate::avx512_v4::film_grain_scale_index(v4, scale, index, table, extra_bits);
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    splot_core::in_scope!(simd, {
        let zero = i16x16::splat(simd, 0);
        let load_clamped = |src: &[i16; 64]| {
            let parts = src.as_chunks::<16>().0;
            core::array::from_fn(|k| i16x16::load_array_ref(simd, &parts[k]).max(zero).bitcast())
        };
        match &lut.table {
            ScaleTable::Flat(flat) => {
                let len = scale.len().min(index.len());
                scale[..len].fill(i16::from(*flat));
            }
            ScaleTable::Bytes { table, packed } => {
                let packed = packed.as_ref();
                let tables = load_byte_tables(simd, packed.map_or(table, |p| &p.bytes));
                map_row_to_i16::<i16, 64>(scale, index, |src, dst| {
                    splot_core::in_scope!(simd, {
                        let idx = load_clamped(src);
                        let vals = lookup_scale_u16_64(simd, &tables, packed, idx, extra_bits);
                        store_i16_blocks(vals, dst);
                    });
                });
            }
        }
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_flat_noise_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    dst: &mut [L],
    src: &[L],
    flat: u8,
    noise: &[i16],
    params: NoiseParams,
) {
    let scale = i16x16::splat(simd, i16::from(flat));
    map_row_with_noise::<L, 32>(dst, src, noise, |out, samples, grain| {
        splot_core::in_scope!(simd, {
            let (o0, o1) = L::load32(simd, samples);
            let g = grain.as_chunks::<16>().0;
            let r0 = add_noise_vector(simd, o0, scale, i16x16::load_array_ref(simd, &g[0]), params);
            let r1 = add_noise_vector(simd, o1, scale, i16x16::load_array_ref(simd, &g[1]), params);
            L::store32(r0, r1, out);
        });
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn add_luma_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    kernels: crate::KernelSelection,
    dst: &mut [T],
    src: &[T],
    lut: &ScaleLut,
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4() {
        let len = dst.len().min(src.len()).min(noise.len());
        if len >= 32 {
            validate_noise_max::<T>(params.max)?;
            if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
                crate::avx512_v4::film_grain_add_luma_u8(v4, dst, src, lut, noise, params);
                return Ok(());
            } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
                crate::avx512_v4::film_grain_add_luma_u16(v4, dst, src, lut, noise, params);
                return Ok(());
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    splot_core::in_scope!(simd, {
        match &lut.table {
            ScaleTable::Flat(flat) => {
                validate_noise_max::<T>(params.max)?;
                if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
                    let params = NoiseParams {
                        extra_bits: 0,
                        ..params
                    };
                    add_flat_noise_lanes(simd, dst, src, *flat, noise, params);
                } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
                    add_flat_noise_lanes(simd, dst, src, *flat, noise, params);
                }
                Ok(())
            }
            ScaleTable::Bytes { table, packed } => {
                if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
                    add_luma_noise_u8(simd, dst, src, table, noise, params)
                } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
                    let packed = packed.as_ref();
                    add_luma_noise_u16(simd, dst, src, table, packed, noise, params)
                } else {
                    Ok(())
                }
            }
        }
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_luma_noise_u8<S: Simd>(
    simd: S,
    dst: &mut [u8],
    src: &[u8],
    table: &[u8; 256],
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<u8>(params.max)?;
        let params = NoiseParams {
            extra_bits: 0,
            ..params
        };
        let tables = load_byte_tables(simd, table);
        map_row_with_noise::<u8, 64>(dst, src, noise, |out, samples, grain| {
            splot_core::in_scope!(simd, {
                let samples = u8x64::load_array_ref(simd, samples);
                let scale = widen_u8_64(simd, lookup_256(simd, &tables, samples));
                let orig = widen_u8_64(simd, samples);
                let grain = grain.as_chunks::<16>().0;
                let sums: [u16x16<S>; 4] = core::array::from_fn(|k| {
                    let grain = i16x16::load_array_ref(simd, &grain[k]);
                    add_noise_vector(simd, orig[k], scale[k], grain, params).bitcast()
                });
                simd.combine_u8x32(sums[0].narrow(sums[1]), sums[2].narrow(sums[3]))
                    .store_array(out);
            });
        });
        Ok(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn add_luma_noise_u16<S: Simd>(
    simd: S,
    dst: &mut [u16],
    src: &[u16],
    table: &[u8; 256],
    packed: Option<&PackedScaleLut>,
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<u16>(params.max)?;
        let tables = load_byte_tables(simd, packed.map_or(table, |p| &p.bytes));
        map_row_with_noise::<u16, 64>(dst, src, noise, |out, samples, grain| {
            splot_core::in_scope!(simd, {
                let orig = load_u16_64(simd, samples);
                let scale = lookup_scale_u16_64(simd, &tables, packed, orig, params.extra_bits);
                apply_noise_u16_64(simd, orig, scale, grain, out, params);
            });
        });
        Ok(())
    })
}
