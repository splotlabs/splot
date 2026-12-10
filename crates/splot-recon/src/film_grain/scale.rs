// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Vectorized film-grain scaling evaluation (256-byte swizzle lookup for 8-bit and 10-bit planes, constant-scale splat, fused luma grain application, and 32-bit out-of-range scaling per AV2 § 7.21.7.5).

use fearless_simd::{
    Simd, i8x64, i16x16, i16x32, i32x4, i32x8, prelude::*, u8x16, u8x64, u16x8, u16x16, u16x32,
    u32x8,
};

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
fn widen_i16_64<S: Simd>(simd: S, values: &[i16; 64]) -> [i32x8<S>; 8] {
    let parts = values.as_chunks::<16>().0;
    let p: [(i32x8<S>, i32x8<S>); 4] =
        core::array::from_fn(|k| i16x16::load_array_ref(simd, &parts[k]).widen());
    core::array::from_fn(|k| if k % 2 == 0 { p[k / 2].0 } else { p[k / 2].1 })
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
fn lookup_u16_64<S: Simd>(
    simd: S,
    tables: &[u8x64<S>; 4],
    indices: [u16x16<S>; 4],
    extra_bits: u8,
) -> [i16x16<S>; 4] {
    let shift = u32::from(extra_bits);
    let idx = clamp_u16_indices_64(simd, indices, shift);
    let s_u8 = lookup_256(simd, tables, idx);
    if extra_bits == 0 {
        return widen_u8_64(simd, s_u8);
    }
    let next_idx = simd.saturating_add_u8x64(idx, u8x64::splat(simd, 1));
    let n_u8 = lookup_256(simd, tables, next_idx);
    let s = widen_u8_64(simd, s_u8);
    let n = widen_u8_64(simd, n_u8);
    let mask = i16x16::splat(simd, (1 << shift) - 1);
    let round = i16x16::splat(simd, 1 << (shift - 1));
    let interp = |i: u16x16<S>, s: i16x16<S>, n: i16x16<S>| {
        let rem = i.bitcast::<i16x16<S>>() & mask;
        s + (((n - s) * rem + round) >> shift)
    };
    core::array::from_fn(|k| interp(indices[k], s[k], n[k]))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn lookup_packed_u16_64<S: Simd>(
    simd: S,
    tables: &[u8x64<S>; 4],
    packed: &PackedScaleLut,
    indices: [u16x16<S>; 4],
    extra_bits: u8,
) -> [i16x16<S>; 4] {
    let shift = u32::from(extra_bits);
    let idx = clamp_u16_indices_64(simd, indices, shift);
    let p = widen_u8_64(simd, lookup_256(simd, tables, idx));
    let s_shift = u32::from(packed.s_bits);
    let s_mask = i16x16::splat(simd, (1 << s_shift) - 1);
    let min_s = i16x16::splat(simd, packed.min_s);
    let min_d = i16x16::splat(simd, packed.min_d);
    let rem_mask = i16x16::splat(simd, (1 << shift) - 1);
    let round = i16x16::splat(simd, 1 << (shift - 1));
    let unpack = |i: u16x16<S>, pk: i16x16<S>| {
        let s = (pk & s_mask) + min_s;
        let d = (pk >> s_shift) + min_d;
        let rem = i.bitcast::<i16x16<S>>() & rem_mask;
        s + ((d * rem + round) >> shift)
    };
    core::array::from_fn(|k| unpack(indices[k], p[k]))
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
    for chunk in 0..len / N {
        let base = chunk * N;
        let (Some(input), Some(output)) = (
            src.get(base..).and_then(<[T]>::first_chunk::<N>),
            dst.get_mut(base..).and_then(<[i16]>::first_chunk_mut::<N>),
        ) else {
            break;
        };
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

#[cfg(test)]
#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn luma_scale_row<S: Simd, T: ReconSample>(
    simd: S,
    scale: &mut [i16],
    row: &[T],
    lut: &ScaleLut,
) {
    splot_core::in_scope!(simd, {
        let extra_bits = lut.bit_depth - 8;
        match &lut.table {
            ScaleTable::Flat(flat) => {
                let len = scale.len().min(row.len());
                scale[..len].fill(i16::from(*flat));
            }
            ScaleTable::Bytes { table, packed } => {
                if let Some(row) = T::u8_slice(row) {
                    let tables = load_byte_tables(simd, table);
                    map_row_to_i16::<u8, 64>(scale, row, |src, dst| {
                        let vals = lookup_256(simd, &tables, u8x64::load_array_ref(simd, src));
                        store_i16_blocks(widen_u8_64(simd, vals), dst);
                    });
                } else if let Some(row) = T::u16_slice(row) {
                    if let Some(packed) = packed.as_ref() {
                        let tables = load_byte_tables(simd, &packed.bytes);
                        map_row_to_i16::<u16, 64>(scale, row, |src, dst| {
                            let idx = load_u16_64(simd, src);
                            store_i16_blocks(
                                lookup_packed_u16_64(simd, &tables, packed, idx, extra_bits),
                                dst,
                            );
                        });
                    } else {
                        let tables = load_byte_tables(simd, table);
                        map_row_to_i16::<u16, 64>(scale, row, |src, dst| {
                            let idx = load_u16_64(simd, src);
                            store_i16_blocks(lookup_u16_64(simd, &tables, idx, extra_bits), dst);
                        });
                    }
                }
            }
            ScaleTable::Wide { .. } => {}
        }
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn scale_index_row<S: Simd>(simd: S, scale: &mut [i16], index: &[i16], lut: &ScaleLut) {
    splot_core::in_scope!(simd, {
        let extra_bits = lut.bit_depth - 8;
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
                let tables = load_byte_tables(simd, packed.as_ref().map_or(table, |p| &p.bytes));
                map_row_to_i16::<i16, 64>(scale, index, |src, dst| {
                    let idx = load_clamped(src);
                    let vals = match packed {
                        Some(p) => lookup_packed_u16_64(simd, &tables, p, idx, extra_bits),
                        None => lookup_u16_64(simd, &tables, idx, extra_bits),
                    };
                    store_i16_blocks(vals, dst);
                });
            }
            ScaleTable::Wide { .. } => {}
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
        let (o0, o1) = L::load32(simd, samples);
        let g = grain.as_chunks::<16>().0;
        let r0 = add_noise_vector(simd, o0, scale, i16x16::load_array_ref(simd, &g[0]), params);
        let r1 = add_noise_vector(simd, o1, scale, i16x16::load_array_ref(simd, &g[1]), params);
        L::store32(r0, r1, out);
    });
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(super) fn add_luma_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    dst: &mut [T],
    src: &[T],
    lut: &ScaleLut,
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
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
                    add_luma_noise_u8::<_, false>(simd, dst, src, table, noise, params)
                } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
                    if let Some(packed) = packed.as_ref() {
                        validate_noise_max::<u16>(params.max)?;
                        let tables = load_byte_tables(simd, &packed.bytes);
                        map_row_with_noise::<u16, 64>(dst, src, noise, |out, samples, grain| {
                            let orig = load_u16_64(simd, samples);
                            let scale = lookup_packed_u16_64(
                                simd,
                                &tables,
                                packed,
                                orig,
                                params.extra_bits,
                            );
                            apply_noise_u16_64(simd, orig, scale, grain, out, params);
                        });
                        Ok(())
                    } else {
                        add_luma_noise_u16::<_, false>(simd, dst, src, table, noise, params)
                    }
                } else {
                    Ok(())
                }
            }
            ScaleTable::Wide { planes, tail } => add_wide_scale_noise_row(
                simd,
                dst,
                src,
                None,
                noise,
                planes,
                *tail,
                lut.bit_depth,
                params,
            ),
        }
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn add_luma_noise_u8<S: Simd, const WIDE: bool>(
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
            apply_luma_u8_block::<S, WIDE>(simd, out, samples, grain, &tables, params);
        });
        Ok(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn apply_luma_u8_block<S: Simd, const WIDE: bool>(
    simd: S,
    dst: &mut [u8; 64],
    src: &[u8; 64],
    noise: &[i16; 64],
    tables: &[u8x64<S>; 4],
    params: NoiseParams,
) {
    let samples = u8x64::load_array_ref(simd, src);
    let scale = lookup_256(simd, tables, samples);
    if WIDE {
        let (lo, hi) = samples.widen();
        let (scale_lo, scale_hi) = scale.widen();
        let noise = noise.as_chunks::<32>().0;
        let lo = add_noise_vector(
            simd,
            lo.bitcast(),
            scale_lo.bitcast(),
            i16x32::load_array_ref(simd, &noise[0]),
            params,
        );
        let hi = add_noise_vector(
            simd,
            hi.bitcast(),
            scale_hi.bitcast(),
            i16x32::load_array_ref(simd, &noise[1]),
            params,
        );
        lo.bitcast::<u16x32<S>>()
            .narrow(hi.bitcast::<u16x32<S>>())
            .store_array(dst);
    } else {
        let orig = widen_u8_64(simd, samples);
        let scales = widen_u8_64(simd, scale);
        let noise = noise.as_chunks::<16>().0;
        let out: [u16x16<S>; 4] = core::array::from_fn(|k| {
            add_noise_vector(
                simd,
                orig[k],
                scales[k],
                i16x16::load_array_ref(simd, &noise[k]),
                params,
            )
            .bitcast()
        });
        simd.combine_u8x32(out[0].narrow(out[1]), out[2].narrow(out[3]))
            .store_array(dst);
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn add_luma_noise_u16<S: Simd, const WIDE: bool>(
    simd: S,
    dst: &mut [u16],
    src: &[u16],
    table: &[u8; 256],
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<u16>(params.max)?;
        let tables = load_byte_tables(simd, table);
        map_row_with_noise::<u16, 64>(dst, src, noise, |out, samples, grain| {
            apply_luma_u16_block::<S, WIDE>(simd, out, samples, grain, &tables, params);
        });
        Ok(())
    })
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn apply_luma_u16_block<S: Simd, const WIDE: bool>(
    simd: S,
    dst: &mut [u16; 64],
    src: &[u16; 64],
    noise: &[i16; 64],
    tables: &[u8x64<S>; 4],
    params: NoiseParams,
) {
    let orig = load_u16_64(simd, src);
    let scale = lookup_u16_64(simd, tables, orig, params.extra_bits);
    if WIDE {
        let out = dst.as_chunks_mut::<16>().0;
        let noise = noise.as_chunks::<32>().0;
        for half in 0..2 {
            let res = add_noise_vector(
                simd,
                simd.combine_i16x16(orig[2 * half].bitcast(), orig[2 * half + 1].bitcast()),
                simd.combine_i16x16(scale[2 * half], scale[2 * half + 1]),
                i16x32::load_array_ref(simd, &noise[half]),
                params,
            );
            let (r0, r1) = simd.split_i16x32(res);
            r0.bitcast::<u16x16<S>>().store_array(&mut out[2 * half]);
            r1.bitcast::<u16x16<S>>()
                .store_array(&mut out[2 * half + 1]);
        }
    } else {
        apply_noise_u16_64(simd, orig, scale, noise, dst, params);
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn zip_i32_16<S: Simd>(
    simd: S,
    b0: u8x16<S>,
    b1: u8x16<S>,
    b2: u8x16<S>,
    b3: u8x16<S>,
) -> (i32x8<S>, i32x8<S>) {
    let lo01: u16x8<S> = simd.zip_low_u8x16(b0, b1).bitcast();
    let hi01: u16x8<S> = simd.zip_high_u8x16(b0, b1).bitcast();
    let lo23: u16x8<S> = simd.zip_low_u8x16(b2, b3).bitcast();
    let hi23: u16x8<S> = simd.zip_high_u8x16(b2, b3).bitcast();
    let v0: i32x4<S> = simd.zip_low_u16x8(lo01, lo23).bitcast();
    let v1: i32x4<S> = simd.zip_high_u16x8(lo01, lo23).bitcast();
    let v2: i32x4<S> = simd.zip_low_u16x8(hi01, hi23).bitcast();
    let v3: i32x4<S> = simd.zip_high_u16x8(hi01, hi23).bitcast();
    (simd.combine_i32x4(v0, v1), simd.combine_i32x4(v2, v3))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn lookup_i32_64<S: Simd>(simd: S, planes: &[[u8x64<S>; 4]; 4], index: u8x64<S>) -> [i32x8<S>; 8] {
    let qs = planes.each_ref().map(|plane| {
        let (lo, hi) = simd.split_u8x64(lookup_256(simd, plane, index));
        let ((q0, q1), (q2, q3)) = (simd.split_u8x32(lo), simd.split_u8x32(hi));
        [q0, q1, q2, q3]
    });
    let p: [(i32x8<S>, i32x8<S>); 4] =
        core::array::from_fn(|k| zip_i32_16(simd, qs[0][k], qs[1][k], qs[2][k], qs[3][k]));
    core::array::from_fn(|k| if k % 2 == 0 { p[k / 2].0 } else { p[k / 2].1 })
}

#[expect(clippy::inline_always, clippy::too_many_arguments)]
#[inline(always)]
pub(super) fn add_wide_scale_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    dst: &mut [T],
    src: &[T],
    index: Option<&[i16]>,
    noise: &[i16],
    raw_planes: &[[u8; 256]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<T>(params.max)?;
        if let (Some(dst), Some(src)) = (T::u8_slice_mut(dst), T::u8_slice(src)) {
            add_wide_scale_noise_lanes(
                simd, dst, src, index, noise, raw_planes, tail, bit_depth, params,
            );
        } else if let (Some(dst), Some(src)) = (T::u16_slice_mut(dst), T::u16_slice(src)) {
            add_wide_scale_noise_lanes(
                simd, dst, src, index, noise, raw_planes, tail, bit_depth, params,
            );
        }
        Ok(())
    })
}

#[expect(clippy::inline_always, clippy::too_many_arguments)]
#[inline(always)]
fn add_wide_scale_noise_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    dst: &mut [L],
    src: &[L],
    index: Option<&[i16]>,
    noise: &[i16],
    raw_planes: &[[u8; 256]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) {
    let mut len = dst.len().min(src.len()).min(noise.len());
    if let Some(index) = index {
        len = len.min(index.len());
    }
    if len == 0 {
        return;
    }
    let planes = raw_planes.each_ref().map(|p| load_byte_tables(simd, p));
    let (dst, src, noise) = (&mut dst[..len], &src[..len], &noise[..len]);
    let index = index.map(|index| &index[..len]);
    let tail_idx = (!len.is_multiple_of(64))
        .then(|| index.map(last_group::<i16, 64>))
        .flatten();
    let mut base = 0usize;
    map_row_with_noise::<L, 64>(dst, src, noise, |out, samples, grain| {
        let idx = if base + 64 <= len {
            let slice = index.and_then(|i| i.get(base..).and_then(<[i16]>::first_chunk::<64>));
            base += 64;
            slice
        } else {
            tail_idx.as_ref()
        };
        apply_wide_scale_block(
            simd, out, samples, idx, grain, &planes, tail, bit_depth, params,
        );
    });
}

#[expect(clippy::inline_always, clippy::too_many_arguments)]
#[inline(always)]
fn apply_wide_scale_block<S: Simd, L: GrainLanes>(
    simd: S,
    dst: &mut [L; 64],
    src: &[L; 64],
    index: Option<&[i16; 64]>,
    noise: &[i16; 64],
    planes: &[[u8x64<S>; 4]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) {
    let halves = src.as_chunks::<32>().0;
    let ((o0, o1), (o2, o3)) = (L::load32(simd, &halves[0]), L::load32(simd, &halves[1]));
    let orig_pairs = [o0, o1, o2, o3].map(|v| {
        let (a, b) = v.bitcast::<u16x16<S>>().widen();
        (a.bitcast::<i32x8<S>>(), b.bitcast::<i32x8<S>>())
    });
    let orig: [i32x8<S>; 8] = core::array::from_fn(|k| {
        if k % 2 == 0 {
            orig_pairs[k / 2].0
        } else {
            orig_pairs[k / 2].1
        }
    });
    let idx_i32 = index.map_or(orig, |index| widen_i16_64(simd, index));

    let shift = u32::from(bit_depth - 8);
    let (zero, max_x) = (i32x8::splat(simd, 0), i32x8::splat(simd, 255));
    let x_i32 = idx_i32.map(|v| (v >> shift).clamp(zero, max_x));
    let x_u16: [u16x16<S>; 4] =
        core::array::from_fn(|k| x_i32[2 * k].narrow(x_i32[2 * k + 1]).bitcast());
    let x_u8 = simd.combine_u8x32(x_u16[0].narrow(x_u16[1]), x_u16[2].narrow(x_u16[3]));
    let start = lookup_i32_64(simd, planes, x_u8);
    let scale = if shift == 0 {
        start
    } else {
        let next = lookup_i32_64(
            simd,
            planes,
            simd.saturating_add_u8x64(x_u8, u8x64::splat(simd, 1)),
        );
        let (c256, round) = (
            i32x8::splat(simd, tail),
            i32x8::splat(simd, 1 << (shift - 1)),
        );
        core::array::from_fn(|k| {
            let rem = idx_i32[k] - (x_i32[k] << shift);
            let hi = x_i32[k].simd_eq(max_x).select(c256, next[k]);
            start[k] + (((hi - start[k]) * rem + round) >> shift)
        })
    };

    let grain = widen_i16_64(simd, noise);
    let (min_v, max_v, p_shift) = (
        i32x8::splat(simd, params.min),
        i32x8::splat(simd, params.max),
        u32::from(params.shift),
    );
    let p_round = if p_shift == 0 {
        zero
    } else {
        i32x8::splat(simd, 1 << (p_shift - 1))
    };
    let out_u32: [u32x8<S>; 8] = core::array::from_fn(|k| {
        let prod = scale[k] * grain[k];
        let delta = if p_shift == 0 {
            prod
        } else {
            (prod + p_round) >> p_shift
        };
        (orig[k] + delta).clamp(min_v, max_v).bitcast()
    });
    let dst = dst.as_chunks_mut::<32>().0;
    for half in 0..2 {
        let k = 4 * half;
        L::store32(
            out_u32[k].narrow(out_u32[k + 1]).bitcast(),
            out_u32[k + 2].narrow(out_u32[k + 3]).bitcast(),
            &mut dst[half],
        );
    }
}
