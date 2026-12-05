// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Vectorized film-grain scaling evaluation (256-byte swizzle lookup for
//! 8-bit and 10-bit planes, constant-scale splat, fused luma grain
//! application, and 32-bit out-of-range scaling per AV2 § 7.21.7.5).

use fearless_simd::{
    Simd, i8x64, i16x16, i16x32, i32x4, i32x8, prelude::*, u8x16, u8x64, u16x8, u16x16, u16x32,
    u32x8,
};

use crate::{ReconSample, Result};

use super::{
    GrainLanes, NoiseParams, PackedScaleLut, ScaleLut, ScaleTable, add_noise_vector, last_group,
    store_last_group, validate_noise_max,
};

/// Loads four `N`-lane SIMD vectors from a `4 * N`-element array.
#[expect(clippy::inline_always, reason = "keep 4-vector load in the SIMD scope")]
#[inline(always)]
fn load_four<S: Simd, T, V, const N: usize, const M: usize>(simd: S, src: &[T; M]) -> [V; 4]
where
    V: fearless_simd::SimdBase<S, Element = T, Array = [T; N]>,
{
    let parts = src.as_chunks::<N>().0;
    [
        V::load_array_ref(simd, &parts[0]),
        V::load_array_ref(simd, &parts[1]),
        V::load_array_ref(simd, &parts[2]),
        V::load_array_ref(simd, &parts[3]),
    ]
}

/// Loads a 256-byte lookup table into four 64-byte SIMD vectors.
#[expect(clippy::inline_always, reason = "keep table load in the SIMD scope")]
#[inline(always)]
fn load_byte_tables<S: Simd>(simd: S, table: &[u8; 256]) -> [u8x64<S>; 4] {
    load_four(simd, table)
}

/// Looks up 64 byte indices in a 256-byte table loaded by [`load_byte_tables`].
#[expect(
    clippy::inline_always,
    reason = "keep 256-entry swizzle in the SIMD scope"
)]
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

/// Widens 64 unsigned bytes into four `i16x16` vectors.
#[expect(
    clippy::inline_always,
    reason = "keep 64-byte widening in the SIMD scope"
)]
#[inline(always)]
fn widen_u8_64<S: Simd>(simd: S, values: u8x64<S>) -> [i16x16<S>; 4] {
    let (lo, hi) = simd.split_u8x64(values);
    let (v0, v1) = lo.widen();
    let (v2, v3) = hi.widen();
    [v0.bitcast(), v1.bitcast(), v2.bitcast(), v3.bitcast()]
}

/// Widens 64 signed 16-bit values into eight `i32x8` vectors.
#[expect(
    clippy::inline_always,
    reason = "keep 64-lane widening in the SIMD scope"
)]
#[inline(always)]
fn widen_i16_64<S: Simd>(simd: S, values: &[i16; 64]) -> [i32x8<S>; 8] {
    let parts = values.as_chunks::<16>().0;
    let (v0, v1) = i16x16::load_array_ref(simd, &parts[0]).widen();
    let (v2, v3) = i16x16::load_array_ref(simd, &parts[1]).widen();
    let (v4, v5) = i16x16::load_array_ref(simd, &parts[2]).widen();
    let (v6, v7) = i16x16::load_array_ref(simd, &parts[3]).widen();
    [v0, v1, v2, v3, v4, v5, v6, v7]
}

/// Loads 64 unsigned 16-bit values into four `u16x16` vectors.
#[expect(clippy::inline_always, reason = "keep 64-lane load in the SIMD scope")]
#[inline(always)]
fn load_u16_64<S: Simd>(simd: S, src: &[u16; 64]) -> [u16x16<S>; 4] {
    load_four(simd, src)
}

/// Shifts and clamps 64 `u16` indices to `0..=255` and packs them into `u8x64`.
#[expect(
    clippy::inline_always,
    reason = "keep 64-lane index narrowing in the SIMD scope"
)]
#[inline(always)]
fn clamp_u16_indices_64<S: Simd>(simd: S, indices: [u16x16<S>; 4], shift: u32) -> u8x64<S> {
    let max_x = u16x16::splat(simd, 255);
    let clamp = |v: u16x16<S>| (v >> shift).min(max_x);
    simd.combine_u8x32(
        clamp(indices[0]).narrow(clamp(indices[1])),
        clamp(indices[2]).narrow(clamp(indices[3])),
    )
}

/// Looks up and interpolates 64 unsigned sample indices in a 256-byte table
/// for `bit_depth = 8 + extra_bits` (`extra_bits <= 2`).
#[expect(
    clippy::inline_always,
    reason = "keep 64-lane scale interpolation in the SIMD scope"
)]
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
    [
        interp(indices[0], s[0], n[0]),
        interp(indices[1], s[1], n[1]),
        interp(indices[2], s[2], n[2]),
        interp(indices[3], s[3], n[3]),
    ]
}

/// Evaluates 64 9/10-bit sample indices with one 256-byte swizzle over a
/// packed `(scale - min_s, delta - min_d)` table.
#[expect(
    clippy::inline_always,
    reason = "keep single-lookup 10-bit scale interpolation in the SIMD scope"
)]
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
    [
        unpack(indices[0], p[0]),
        unpack(indices[1], p[1]),
        unpack(indices[2], p[2]),
        unpack(indices[3], p[3]),
    ]
}

/// Applies four `i16x16` scale vectors and 64 noise values to a `u16` block.
#[expect(
    clippy::inline_always,
    reason = "keep 64-sample u16 noise application in the SIMD scope"
)]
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

/// Stores `K` `i16x16` vectors into a `16 * K`-element output block.
#[expect(clippy::inline_always, reason = "keep lane store in the SIMD scope")]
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

/// Runs an `N`-lane block mapper from `src` into `dst`, finishing any partial
/// tail with one overlapping (or zero-padded) final block.
#[expect(
    clippy::inline_always,
    reason = "keep N-lane row mapping in the SIMD scope"
)]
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

/// Runs an `N`-lane in-place row transform with a pre-copied final tail so
/// overlapping tail writes never read already-mutated samples.
#[expect(
    clippy::inline_always,
    reason = "keep N-lane in-place row loop in the SIMD scope"
)]
#[inline(always)]
fn map_row_in_place<T: Copy + Default, const N: usize>(
    row: &mut [T],
    noise: &[i16],
    mut apply: impl FnMut(&mut [T; N], &[i16; N]),
) {
    let len = row.len().min(noise.len());
    if len == 0 {
        return;
    }
    let (row, noise) = (&mut row[..len], &noise[..len]);
    let tail =
        (!len.is_multiple_of(N)).then(|| (last_group::<T, N>(row), last_group::<i16, N>(noise)));
    for chunk in 0..len / N {
        let base = chunk * N;
        let (Some(samples), Some(grain)) = (
            row.get_mut(base..).and_then(<[T]>::first_chunk_mut::<N>),
            noise.get(base..).and_then(<[i16]>::first_chunk::<N>),
        ) else {
            break;
        };
        apply(samples, grain);
    }
    if let Some((mut samples, grain)) = tail {
        apply(&mut samples, &grain);
        store_last_group(row, |slot| *slot = samples);
    }
}

/// Vectorized `scale_lut` lookup for a luma row into `scale`.
#[cfg(test)]
#[expect(
    clippy::inline_always,
    reason = "keep luma scale lookup in the selected SIMD scope"
)]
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

/// Vectorized `scale_lut` lookup for a row of non-negative `i16` scaling
/// indices (such as [`super::chroma_index_row`] output).
#[expect(
    clippy::inline_always,
    reason = "keep chroma scale lookup in the selected SIMD scope"
)]
#[inline(always)]
pub(super) fn scale_index_row<S: Simd>(simd: S, scale: &mut [i16], index: &[i16], lut: &ScaleLut) {
    splot_core::in_scope!(simd, {
        let extra_bits = lut.bit_depth - 8;
        let zero = i16x16::splat(simd, 0);
        let load_clamped = |src: &[i16; 64]| {
            let parts = src.as_chunks::<16>().0;
            let clamp = |p: &[i16; 16]| i16x16::load_array_ref(simd, p).max(zero).bitcast();
            [
                clamp(&parts[0]),
                clamp(&parts[1]),
                clamp(&parts[2]),
                clamp(&parts[3]),
            ]
        };
        match &lut.table {
            ScaleTable::Flat(flat) => {
                let len = scale.len().min(index.len());
                scale[..len].fill(i16::from(*flat));
            }
            ScaleTable::Bytes {
                packed: Some(packed),
                ..
            } => {
                let tables = load_byte_tables(simd, &packed.bytes);
                map_row_to_i16::<i16, 64>(scale, index, |src, dst| {
                    let idx = load_clamped(src);
                    store_i16_blocks(
                        lookup_packed_u16_64(simd, &tables, packed, idx, extra_bits),
                        dst,
                    );
                });
            }
            ScaleTable::Bytes {
                table,
                packed: None,
            } => {
                let tables = load_byte_tables(simd, table);
                map_row_to_i16::<i16, 64>(scale, index, |src, dst| {
                    let idx = load_clamped(src);
                    store_i16_blocks(lookup_u16_64(simd, &tables, idx, extra_bits), dst);
                });
            }
            ScaleTable::Wide { .. } => {}
        }
    });
}

/// Applies constant-scale grain across a row without a table lookup.
#[expect(
    clippy::inline_always,
    reason = "keep constant-scale noise loop in the SIMD scope"
)]
#[inline(always)]
fn add_flat_noise_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    row: &mut [L],
    flat: u8,
    noise: &[i16],
    params: NoiseParams,
) {
    let scale = i16x16::splat(simd, i16::from(flat));
    map_row_in_place::<L, 32>(row, noise, |samples, grain| {
        let (o0, o1) = L::load32(simd, samples);
        let g = grain.as_chunks::<16>().0;
        let r0 = add_noise_vector(simd, o0, scale, i16x16::load_array_ref(simd, &g[0]), params);
        let r1 = add_noise_vector(simd, o1, scale, i16x16::load_array_ref(simd, &g[1]), params);
        L::store32(r0, r1, samples);
    });
}

/// Fused luma `scale_lut` evaluation and noise addition on a row.
#[expect(
    clippy::inline_always,
    reason = "keep fused luma row in the selected SIMD scope"
)]
#[inline(always)]
pub(super) fn add_luma_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    row: &mut [T],
    lut: &ScaleLut,
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        match &lut.table {
            ScaleTable::Flat(flat) => {
                validate_noise_max::<T>(params.max)?;
                if let Some(row) = T::u8_slice_mut(row) {
                    let params = NoiseParams {
                        extra_bits: 0,
                        ..params
                    };
                    add_flat_noise_lanes(simd, row, *flat, noise, params);
                } else if let Some(row) = T::u16_slice_mut(row) {
                    add_flat_noise_lanes(simd, row, *flat, noise, params);
                }
                Ok(())
            }
            ScaleTable::Bytes { table, packed } => {
                if let Some(row) = T::u8_slice_mut(row) {
                    add_luma_noise_u8::<_, false>(simd, row, table, noise, params)
                } else if let Some(row) = T::u16_slice_mut(row) {
                    if let Some(packed) = packed.as_ref() {
                        validate_noise_max::<u16>(params.max)?;
                        let tables = load_byte_tables(simd, &packed.bytes);
                        map_row_in_place::<u16, 64>(row, noise, |samples, grain| {
                            let orig = load_u16_64(simd, samples);
                            let scale = lookup_packed_u16_64(
                                simd,
                                &tables,
                                packed,
                                orig,
                                params.extra_bits,
                            );
                            apply_noise_u16_64(simd, orig, scale, grain, samples, params);
                        });
                        Ok(())
                    } else {
                        add_luma_noise_u16::<_, false>(simd, row, table, noise, params)
                    }
                } else {
                    Ok(())
                }
            }
            ScaleTable::Wide { planes, tail } => add_wide_scale_noise_row(
                simd,
                row,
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

/// Fused luma `scale_lut` lookup and noise addition on an 8-bit `u8` row via
/// a 256-byte table (`WIDE = true` uses 512-bit AVX-512 lanes).
#[expect(
    clippy::inline_always,
    reason = "keep the complete luma row in its SIMD scope"
)]
#[inline(always)]
pub(crate) fn add_luma_noise_u8<S: Simd, const WIDE: bool>(
    simd: S,
    row: &mut [u8],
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
        map_row_in_place::<u8, 64>(row, noise, |samples, grain| {
            apply_luma_u8_block::<S, WIDE>(simd, samples, grain, &tables, params);
        });
        Ok(())
    })
}

#[expect(
    clippy::inline_always,
    reason = "keep each 64-byte luma block in the SIMD scope"
)]
#[inline(always)]
fn apply_luma_u8_block<S: Simd, const WIDE: bool>(
    simd: S,
    row: &mut [u8; 64],
    noise: &[i16; 64],
    tables: &[u8x64<S>; 4],
    params: NoiseParams,
) {
    let samples = u8x64::load_array_ref(simd, row);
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
            .store_array(row);
    } else {
        let orig = widen_u8_64(simd, samples);
        let scales = widen_u8_64(simd, scale);
        let noise = noise.as_chunks::<16>().0;
        let step = |o: i16x16<S>, s: i16x16<S>, g: &[i16; 16]| {
            add_noise_vector(simd, o, s, i16x16::load_array_ref(simd, g), params)
                .bitcast::<u16x16<S>>()
        };
        let o0 = step(orig[0], scales[0], &noise[0]);
        let o1 = step(orig[1], scales[1], &noise[1]);
        let o2 = step(orig[2], scales[2], &noise[2]);
        let o3 = step(orig[3], scales[3], &noise[3]);
        simd.combine_u8x32(o0.narrow(o1), o2.narrow(o3))
            .store_array(row);
    }
}

/// Fused luma `scale_lut` lookup and noise addition on a `u16` row (`bit_depth <= 10`)
/// via a 256-byte table (`WIDE = true` uses 512-bit AVX-512 lanes).
#[expect(
    clippy::inline_always,
    reason = "keep the complete luma row in its SIMD scope"
)]
#[inline(always)]
pub(crate) fn add_luma_noise_u16<S: Simd, const WIDE: bool>(
    simd: S,
    row: &mut [u16],
    table: &[u8; 256],
    noise: &[i16],
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<u16>(params.max)?;
        let tables = load_byte_tables(simd, table);
        map_row_in_place::<u16, 64>(row, noise, |samples, grain| {
            apply_luma_u16_block::<S, WIDE>(simd, samples, grain, &tables, params);
        });
        Ok(())
    })
}

#[expect(
    clippy::inline_always,
    reason = "keep each 64-sample luma block in the SIMD scope"
)]
#[inline(always)]
fn apply_luma_u16_block<S: Simd, const WIDE: bool>(
    simd: S,
    row: &mut [u16; 64],
    noise: &[i16; 64],
    tables: &[u8x64<S>; 4],
    params: NoiseParams,
) {
    let orig = load_u16_64(simd, row);
    let scale = lookup_u16_64(simd, tables, orig, params.extra_bits);
    if WIDE {
        let out = row.as_chunks_mut::<16>().0;
        let noise = noise.as_chunks::<32>().0;
        let orig_lo = simd.combine_i16x16(orig[0].bitcast(), orig[1].bitcast());
        let orig_hi = simd.combine_i16x16(orig[2].bitcast(), orig[3].bitcast());
        let scale_lo = simd.combine_i16x16(scale[0], scale[1]);
        let scale_hi = simd.combine_i16x16(scale[2], scale[3]);
        let res_lo = add_noise_vector(
            simd,
            orig_lo,
            scale_lo,
            i16x32::load_array_ref(simd, &noise[0]),
            params,
        );
        let res_hi = add_noise_vector(
            simd,
            orig_hi,
            scale_hi,
            i16x32::load_array_ref(simd, &noise[1]),
            params,
        );
        let (r0, r1) = simd.split_i16x32(res_lo);
        let (r2, r3) = simd.split_i16x32(res_hi);
        r0.bitcast::<u16x16<S>>().store_array(&mut out[0]);
        r1.bitcast::<u16x16<S>>().store_array(&mut out[1]);
        r2.bitcast::<u16x16<S>>().store_array(&mut out[2]);
        r3.bitcast::<u16x16<S>>().store_array(&mut out[3]);
    } else {
        apply_noise_u16_64(simd, orig, scale, noise, row, params);
    }
}

/// Reassembles 16 32-bit integers from four native-endian byte planes.
#[expect(
    clippy::inline_always,
    reason = "keep byte-plane reassembly in the SIMD scope"
)]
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

/// Looks up 64 32-bit table entries from four byte-plane 256-byte tables.
#[expect(clippy::inline_always, reason = "keep 32-bit lookup in the SIMD scope")]
#[inline(always)]
fn lookup_i32_64<S: Simd>(simd: S, planes: &[[u8x64<S>; 4]; 4], index: u8x64<S>) -> [i32x8<S>; 8] {
    let split4 = |plane: &[u8x64<S>; 4]| {
        let (lo, hi) = simd.split_u8x64(lookup_256(simd, plane, index));
        let (q0, q1) = simd.split_u8x32(lo);
        let (q2, q3) = simd.split_u8x32(hi);
        [q0, q1, q2, q3]
    };
    let q0 = split4(&planes[0]);
    let q1 = split4(&planes[1]);
    let q2 = split4(&planes[2]);
    let q3 = split4(&planes[3]);
    let (a0, a1) = zip_i32_16(simd, q0[0], q1[0], q2[0], q3[0]);
    let (a2, a3) = zip_i32_16(simd, q0[1], q1[1], q2[1], q3[1]);
    let (a4, a5) = zip_i32_16(simd, q0[2], q1[2], q2[2], q3[2]);
    let (a6, a7) = zip_i32_16(simd, q0[3], q1[3], q2[3], q3[3]);
    [a0, a1, a2, a3, a4, a5, a6, a7]
}

/// Vectorized § 7.21.7.5 scaling and noise addition for planes whose scaling
/// entries leave `0..=255` or whose bit depth exceeds 10.
#[expect(
    clippy::inline_always,
    clippy::too_many_arguments,
    reason = "keep 32-bit scaling row in the selected SIMD scope"
)]
#[inline(always)]
pub(super) fn add_wide_scale_noise_row<S: Simd, T: ReconSample>(
    simd: S,
    row: &mut [T],
    index: Option<&[i16]>,
    noise: &[i16],
    raw_planes: &[[u8; 256]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) -> Result<()> {
    splot_core::in_scope!(simd, {
        validate_noise_max::<T>(params.max)?;
        if let Some(row) = T::u8_slice_mut(row) {
            add_wide_scale_noise_lanes(
                simd, row, index, noise, raw_planes, tail, bit_depth, params,
            );
        } else if let Some(row) = T::u16_slice_mut(row) {
            add_wide_scale_noise_lanes(
                simd, row, index, noise, raw_planes, tail, bit_depth, params,
            );
        }
        Ok(())
    })
}

#[expect(
    clippy::inline_always,
    clippy::too_many_arguments,
    reason = "keep 32-bit scaling loop in the SIMD scope"
)]
#[inline(always)]
fn add_wide_scale_noise_lanes<S: Simd, L: GrainLanes>(
    simd: S,
    row: &mut [L],
    index: Option<&[i16]>,
    noise: &[i16],
    raw_planes: &[[u8; 256]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) {
    let mut len = row.len().min(noise.len());
    if let Some(index) = index {
        len = len.min(index.len());
    }
    if len == 0 {
        return;
    }
    let planes = [
        load_byte_tables(simd, &raw_planes[0]),
        load_byte_tables(simd, &raw_planes[1]),
        load_byte_tables(simd, &raw_planes[2]),
        load_byte_tables(simd, &raw_planes[3]),
    ];
    let (row, noise) = (&mut row[..len], &noise[..len]);
    let index = index.map(|index| &index[..len]);
    let tail_idx = (!len.is_multiple_of(64))
        .then(|| index.map(last_group::<i16, 64>))
        .flatten();
    let mut base = 0usize;
    map_row_in_place::<L, 64>(row, noise, |samples, grain| {
        let idx = if base + 64 <= len {
            let slice = index.and_then(|i| i.get(base..).and_then(<[i16]>::first_chunk::<64>));
            base += 64;
            slice
        } else {
            tail_idx.as_ref()
        };
        apply_wide_scale_block(simd, samples, idx, grain, &planes, tail, bit_depth, params);
    });
}

#[expect(
    clippy::inline_always,
    clippy::too_many_arguments,
    reason = "keep 32-bit scaling block in the SIMD scope"
)]
#[inline(always)]
fn apply_wide_scale_block<S: Simd, L: GrainLanes>(
    simd: S,
    row: &mut [L; 64],
    index: Option<&[i16; 64]>,
    noise: &[i16; 64],
    planes: &[[u8x64<S>; 4]; 4],
    tail: i32,
    bit_depth: u8,
    params: NoiseParams,
) {
    let halves = row.as_chunks::<32>().0;
    let (o0, o1) = L::load32(simd, &halves[0]);
    let (o2, o3) = L::load32(simd, &halves[1]);
    let widen_u16 = |v: i16x16<S>| {
        let (a, b) = v.bitcast::<u16x16<S>>().widen();
        (a.bitcast::<i32x8<S>>(), b.bitcast::<i32x8<S>>())
    };
    let (orig0, orig1) = widen_u16(o0);
    let (orig2, orig3) = widen_u16(o1);
    let (orig4, orig5) = widen_u16(o2);
    let (orig6, orig7) = widen_u16(o3);
    let orig = [orig0, orig1, orig2, orig3, orig4, orig5, orig6, orig7];
    let idx_i32 = index.map_or(orig, |index| widen_i16_64(simd, index));

    let shift = u32::from(bit_depth - 8);
    let zero = i32x8::splat(simd, 0);
    let max_x = i32x8::splat(simd, 255);
    let clamp_x = |v: i32x8<S>| (v >> shift).clamp(zero, max_x);
    let x_i32 = [
        clamp_x(idx_i32[0]),
        clamp_x(idx_i32[1]),
        clamp_x(idx_i32[2]),
        clamp_x(idx_i32[3]),
        clamp_x(idx_i32[4]),
        clamp_x(idx_i32[5]),
        clamp_x(idx_i32[6]),
        clamp_x(idx_i32[7]),
    ];
    let x_u16: [u16x16<S>; 4] = [
        x_i32[0].narrow(x_i32[1]).bitcast(),
        x_i32[2].narrow(x_i32[3]).bitcast(),
        x_i32[4].narrow(x_i32[5]).bitcast(),
        x_i32[6].narrow(x_i32[7]).bitcast(),
    ];
    let x_u8 = simd.combine_u8x32(x_u16[0].narrow(x_u16[1]), x_u16[2].narrow(x_u16[3]));
    let start = lookup_i32_64(simd, planes, x_u8);
    let scale = if shift == 0 {
        start
    } else {
        let next_x = simd.saturating_add_u8x64(x_u8, u8x64::splat(simd, 1));
        let next = lookup_i32_64(simd, planes, next_x);
        let c256 = i32x8::splat(simd, tail);
        let round = i32x8::splat(simd, 1 << (shift - 1));
        let interp = |k: usize| {
            let rem = idx_i32[k] - (x_i32[k] << shift);
            let hi = x_i32[k].simd_eq(max_x).select(c256, next[k]);
            start[k] + (((hi - start[k]) * rem + round) >> shift)
        };
        [
            interp(0),
            interp(1),
            interp(2),
            interp(3),
            interp(4),
            interp(5),
            interp(6),
            interp(7),
        ]
    };

    let grain = widen_i16_64(simd, noise);
    let min_v = i32x8::splat(simd, params.min);
    let max_v = i32x8::splat(simd, params.max);
    let p_shift = u32::from(params.shift);
    let p_round = if p_shift == 0 {
        zero
    } else {
        i32x8::splat(simd, 1 << (p_shift - 1))
    };
    let apply = |k: usize| -> u32x8<S> {
        let prod = scale[k] * grain[k];
        let delta = if p_shift == 0 {
            prod
        } else {
            (prod + p_round) >> p_shift
        };
        (orig[k] + delta).clamp(min_v, max_v).bitcast()
    };
    let out_u32 = [
        apply(0),
        apply(1),
        apply(2),
        apply(3),
        apply(4),
        apply(5),
        apply(6),
        apply(7),
    ];
    let dst = row.as_chunks_mut::<32>().0;
    L::store32(
        out_u32[0].narrow(out_u32[1]).bitcast(),
        out_u32[2].narrow(out_u32[3]).bitcast(),
        &mut dst[0],
    );
    L::store32(
        out_u32[4].narrow(out_u32[5]).bitcast(),
        out_u32[6].narrow(out_u32[7]).bitcast(),
        &mut dst[1],
    );
}
