// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distinct sample values and the range of a block, the statistics that
//! tell screen content from camera content, and the nearest palette color of
//! each sample.

use fearless_simd::{
    Bytes as _, Select as _, Simd, SimdBase as _, SimdMask as _, SimdNarrow as _, SimdSplit as _,
    i8x32, mask8x32, mask16x16, u8x16, u16x16,
};
use splot_recon::ReconSample;

use super::{fresh_lanes, load_last_u16x16, load_last16, store_last};

/// The most distinct values [`colours_simd`] tracks.
pub(crate) const MAX_COLOURS: usize = 16;

/// `(min(distinct values, limit + 1), max - min)` of `block`, with `limit`
/// clamped to [`MAX_COLOURS`] - 1; `(0, 0)` for an empty block.
#[cfg(test)]
pub(crate) fn colours_scalar<T: ReconSample>(block: &[T], limit: usize) -> (usize, u16) {
    let limit = limit.min(MAX_COLOURS - 1);
    let mut seen = Vec::new();
    let samples = || block.iter().map(|sample| sample.to_u16());
    for sample in samples() {
        if seen.len() <= limit && !seen.contains(&sample) {
            seen.push(sample);
        }
    }
    let range = match (samples().min(), samples().max()) {
        (Some(low), Some(high)) => high - low,
        _ => 0,
    };
    (seen.len(), range)
}

/// [`colours_scalar`] in a single 16-lane pass for both range and distinct
/// values.
pub(crate) fn colours_simd<T: ReconSample>(block: &[T], limit: usize) -> (usize, u16) {
    super::encode_simd!(simd => colours_kernel(simd, block, limit))
}

/// Bit `2 * i` and `2 * i + 1` mirror lane `i` of a 16-lane mask so a byte
/// movemask extracts every lane in one vector instruction.
#[expect(
    clippy::inline_always,
    reason = "single-instruction movemask helper inside the colour-discovery loop"
)]
#[inline(always)]
fn lane_byte_mask<S: Simd>(mask: mask16x16<S>) -> u32 {
    mask8x32::from_vector(mask.to_vector().bitcast::<i8x32<S>>()).to_bitmask() as u32
}

#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn extract_missing<S: Simd, T: ReconSample>(
    v: u16x16<S>,
    lanes: &[T; 16],
    mut missing: u32,
    palette: &mut [u16; MAX_COLOURS],
    count: &mut usize,
    limit: usize,
) {
    while missing != 0 && *count <= limit {
        let next = lanes[(missing.trailing_zeros() >> 1) as usize].to_u16();
        palette[*count] = next;
        *count += 1;
        if *count <= limit {
            missing &= !lane_byte_mask(v.simd_eq(next));
        }
    }
}

#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn record_colours<S: Simd, T: ReconSample>(
    v: u16x16<S>,
    lanes: &[T; 16],
    palette: &mut [u16; MAX_COLOURS],
    count: &mut usize,
    limit: usize,
) {
    let mut known = v.simd_eq(palette[0]);
    for &color in &palette[1..*count] {
        known |= v.simd_eq(color);
    }
    extract_missing(v, lanes, !lane_byte_mask(known), palette, count, limit);
}

#[inline]
fn colours_kernel<S: Simd, T: ReconSample>(simd: S, block: &[T], limit: usize) -> (usize, u16) {
    let Some(first) = block.first().map(|first| first.to_u16()) else {
        return (0, 0);
    };
    let limit = limit.min(MAX_COLOURS - 1);
    let mut palette = [first; MAX_COLOURS];
    let mut count = 1;
    let (chunks, _) = block.as_chunks::<16>();
    let Some((first_chunk, rest)) = chunks.split_first() else {
        let keep = u16x16::load_array(simd, fresh_lanes(block.len()));
        let v = (load_last16(simd, block) & keep) | (u16x16::splat(simd, first) & !keep);
        if count <= limit {
            let lanes: [u16; 16] = *v;
            extract_missing(
                v,
                &lanes,
                !lane_byte_mask(v.simd_eq(first)),
                &mut palette,
                &mut count,
                limit,
            );
        }
        return (count, v.reduce_max() - v.reduce_min());
    };
    let v = T::lanes(simd, first_chunk);
    let (mut low, mut high) = (v, v);
    if count <= limit {
        extract_missing(
            v,
            first_chunk,
            !lane_byte_mask(v.simd_eq(first)),
            &mut palette,
            &mut count,
            limit,
        );
    }
    let mut idx = 0;
    while idx < rest.len() && count <= limit {
        let chunk = &rest[idx];
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
        record_colours(v, chunk, &mut palette, &mut count, limit);
        idx += 1;
    }
    for chunk in &rest[idx..] {
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
    }
    if !block.len().is_multiple_of(16)
        && let Some(chunk) = block.last_chunk::<16>()
    {
        let v = T::lanes(simd, chunk);
        low = low.min(v);
        high = high.max(v);
        if count <= limit {
            record_colours(v, chunk, &mut palette, &mut count, limit);
        }
    }
    (count, high.reduce_max() - low.reduce_min())
}

/// Writes the nearest color index over the common length of samples and output.
/// Ties take the lower index, and an empty palette yields index zero.
#[cfg(test)]
pub(crate) fn nearest_scalar(samples: &[u16], colors: &[u16], out: &mut [u8]) {
    for (&sample, out) in samples.iter().zip(out) {
        let mut best = (u16::MAX, 0);
        for (index, &color) in colors.iter().enumerate() {
            let distance = sample.abs_diff(color);
            if index == 0 || distance < best.0 {
                best = (distance, index as u8);
            }
        }
        *out = best.1;
    }
}

/// [`nearest_scalar`] over sixteen samples per step. A sorted two-colour
/// palette passes its one midpoint as a one-element array, which fixes the
/// comparison count of each vector group.
pub(crate) fn nearest_simd(samples: &[u16], colors: &[u16], out: &mut [u8]) {
    super::encode_simd!(simd => nearest_kernel(simd, samples, colors, out));
}

#[inline]
fn nearest_kernel<S: Simd>(simd: S, samples: &[u16], colors: &[u16], out: &mut [u8]) {
    let len = samples.len().min(out.len());
    let samples = &samples[..len];
    let out = &mut out[..len];
    if len == 0 {
        return;
    }
    if colors.len() < 2 {
        out.fill(0);
        return;
    }
    let first = colors[0];
    let mids = if use_palette_midpoints(len) {
        palette_midpoints(colors)
    } else {
        None
    };
    match mids {
        Some(PaletteMidpoints::Pair(mid)) => {
            if !splot_recon::encode_v4::misc::colours_nearest_sorted_v4(
                crate::simd_backend(),
                samples,
                &[mid],
                out,
            ) {
                map_sorted_palette(simd, samples, out, [mid]);
            }
        }
        Some(PaletteMidpoints::Sorted { mids, count }) => {
            if !splot_recon::encode_v4::misc::colours_nearest_sorted_v4(
                crate::simd_backend(),
                samples,
                &mids[..count],
                out,
            ) {
                map_sorted_palette(simd, samples, out, &mids[..count]);
            }
        }
        None => nearest_distances(simd, samples, first, &colors[1..], out),
    }
}

#[cfg(test)]
pub(super) fn register_nearest(
    case: &super::timings::registration::Workload<impl FnOnce() -> u64>,
    values: &[u16],
    palette: &[u16],
    initial: impl Fn() -> Vec<u8>,
) {
    use super::{EncoderKernels as _, ScalarKernels, kernels};
    use std::hint::black_box;

    const PAIR: (&str, &str) = ("midpoints", "encoder-palette-midpoint");
    const SORTED: (&str, &str) = ("midpoints", "encoder-palette-midpoints");
    const DISTANCE: (&str, &str) = ("distance", "encoder-palette-distance");
    let n = values.len();
    let mids = palette_midpoints(palette);
    let route = match mids {
        Some(PaletteMidpoints::Pair(_)) => PAIR,
        Some(PaletteMidpoints::Sorted { .. }) => SORTED,
        None => DISTANCE,
    };
    let entry = if use_palette_midpoints(n) {
        route.1
    } else {
        DISTANCE.1
    };
    let scalar = |dst: &mut Vec<u8>| ScalarKernels.nearest_colours(values, palette, &mut dst[..n]);
    case.entry(entry, &initial, scalar, |dst| {
        kernels().nearest_colours(black_box(values), black_box(palette), &mut dst[..n]);
    });
    if let Some(mids) = mids {
        super::encode_simd!(token => {
            match mids {
                PaletteMidpoints::Pair(mid) => case.prepared(PAIR, &initial,
                    |dst| map_sorted_palette(token, black_box(values), &mut dst[..n], black_box([mid])), scalar),
                PaletteMidpoints::Sorted { mids, count } => case.prepared(SORTED, &initial,
                    |dst| map_sorted_palette(token, black_box(values), &mut dst[..n], black_box(&mids[..count])), scalar),
            }
            case.bound(DISTANCE, initial,
                |dst| nearest_distances(token, black_box(values), black_box(palette[0]), black_box(&palette[1..]), &mut dst[..n]), scalar);
        });
    }
}

#[derive(Clone, Copy)]
enum PaletteMidpoints {
    Pair(u16),
    Sorted { mids: [u16; 7], count: usize },
}

#[inline]
const fn use_palette_midpoints(len: usize) -> bool {
    len > 2
}

#[inline]
fn palette_midpoints(colors: &[u16]) -> Option<PaletteMidpoints> {
    if colors.len() < 2 {
        return None;
    }
    let (&first, rest) = colors.split_first()?;
    if let [second] = rest
        && first < *second
    {
        return Some(PaletteMidpoints::Pair(first.midpoint(*second)));
    }
    let mut mids = [0; 7];
    let dst = mids.get_mut(..rest.len())?;
    colors
        .windows(2)
        .zip(dst)
        .all(|(pair, mid)| {
            *mid = pair[0].midpoint(pair[1]);
            pair[0] < pair[1]
        })
        .then_some(PaletteMidpoints::Sorted {
            mids,
            count: rest.len(),
        })
}

#[inline]
fn nearest_distances<S: Simd>(simd: S, samples: &[u16], first: u16, rest: &[u16], out: &mut [u8]) {
    let mut outs = out.chunks_exact_mut(16);
    for (chunk, out) in samples.chunks_exact(16).zip(&mut outs) {
        nearest_group(simd, u16x16::from_slice(simd, chunk), first, rest).store_slice(out);
    }
    if !samples.len().is_multiple_of(16) {
        let v = load_last_u16x16(simd, samples);
        store_last(out, &nearest_group(simd, v, first, rest).into());
    }
}

/// The index of the color of `first` and `rest` nearest each lane of `v`;
/// the first of equally near colors.
#[expect(
    clippy::inline_always,
    reason = "the loop and the final group call it; out of line it loses the target features"
)]
#[inline(always)]
fn nearest_group<S: Simd>(simd: S, v: u16x16<S>, first: u16, rest: &[u16]) -> u8x16<S> {
    let distance = |color: u16| v.max(color) - v.min(color);
    let mut best = distance(first);
    let mut index = u16x16::splat(simd, 0);
    for (i, &color) in rest.iter().enumerate() {
        let d = distance(color);
        let closer = d.simd_lt(best);
        best = closer.select(d, best);
        index = closer.select(u16x16::splat(simd, u16::from((i + 1) as u8)), index);
    }
    let (lo, hi) = index.split();
    lo.narrow(hi)
}

#[inline]
/// Counts crossed palette midpoints, retaining the lower index on ties.
fn map_sorted_palette<S: Simd>(
    simd: S,
    samples: &[u16],
    out: &mut [u8],
    midpoints: impl AsRef<[u16]>,
) {
    let indices = |v: u16x16<S>| {
        let mut index = u16x16::splat(simd, 0);
        for &mid in midpoints.as_ref() {
            index -= v.simd_gt(mid).to_vector().bitcast::<u16x16<S>>();
        }
        let (lo, hi) = index.split();
        *lo.narrow(hi)
    };
    let len = samples.len();
    for (input, output) in samples
        .as_chunks::<16>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<16>().0)
    {
        *output = indices(u16x16::load_array_ref(simd, input));
    }
    if !len.is_multiple_of(16) {
        store_last(out, &indices(load_last_u16x16(simd, samples)));
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, bytes, tail_lengths, test_samples};
    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// Blocks of few or many values, skewed toward repeats, of odd
        /// lengths, for every limit.
        #[test]
        fn simd_matches_scalar(
            block in prop::collection::vec(prop_oneof![3 => 40u16..46, 1 => 0u16..1024], 0..80),
            limit in 0..2 * MAX_COLOURS,
        ) {
            prop_assert_eq!(colours_scalar(&block, limit), colours_simd(&block, limit));
            let block = bytes(&block);
            prop_assert_eq!(colours_scalar(&block, limit), colours_simd(&block, limit));
        }

        /// Sorted and arbitrary palettes with ties and independently sized buffers.
        #[test]
        fn nearest_simd_matches_scalar(
            samples in prop::collection::vec(prop_oneof![3 => 90u16..140, 1 => any::<u16>()], 0..80),
            mut colors in prop::collection::vec(prop_oneof![90u16..140, any::<u16>()], 0..11),
            out_len in 0usize..96,
            sorted in any::<bool>(),
        ) {
            if sorted {
                colors.sort_unstable();
                colors.dedup();
            }
            let (mut scalar, mut simd) = (vec![9; out_len], vec![9; out_len]);
            nearest_scalar(&samples, &colors, &mut scalar);
            nearest_simd(&samples, &colors, &mut simd);
            prop_assert_eq!(scalar, simd);
        }
    }

    #[test]
    fn two_colour_midpoints_match_scalar_across_vector_boundaries() {
        for colors in [[0, u16::MAX], [65_530, 65_534]] {
            let mid = colors[0].midpoint(colors[1]);
            let samples = core::array::from_fn::<_, 33, _>(|i| [mid - 1, mid, mid + 1][i % 3]);
            for len in [2, 3, 15, 16, 17, 32, 33] {
                let mut expected = [99; 35];
                let mut actual = expected;
                nearest_scalar(&samples[..len], &colors, &mut expected);
                nearest_simd(&samples[..len], &colors, &mut actual);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn counts_two_colours_of_a_text_edge() {
        let block: Vec<u16> = (0..64).map(|i| if i % 8 < 3 { 16 } else { 235 }).collect();
        assert_eq!(colours_simd(&block, 8), (2, 219));
        let ramp: Vec<u16> = (0..64).collect();
        assert_eq!(colours_simd(&ramp, 8), (9, 63));
    }

    #[test]
    fn simd_matches_scalar_at_every_tail_length() {
        for bits in [8, 10] {
            for len in tail_lengths(16) {
                let samples = test_samples(len, bits, 11);
                let max = (1u16 << bits) - 1;
                for limit in [1, 7, MAX_COLOURS] {
                    let expected = colours_scalar(&samples, limit);
                    assert_eq!(colours_simd(&samples, limit), expected);
                    if bits == 8 {
                        assert_eq!(colours_simd(&bytes(&samples), limit), expected);
                    }
                }
                for colors in [&[max / 2, 3, max, 0][..], &[0, max / 3, max][..]] {
                    let (mut scalar, mut simd) = (vec![99; len + GUARDS], vec![99; len + GUARDS]);
                    nearest_scalar(&samples, colors, &mut scalar);
                    nearest_simd(&samples, colors, &mut simd);
                    assert_eq!(simd, scalar, "{bits}-bit, {len}, {colors:?}");
                    assert!(simd[len..].iter().all(|&guard| guard == 99));
                }
            }
        }
    }

    #[test]
    fn handles_zero_and_u16_max_across_lanes_chunks_and_limits() {
        for pos in 0..16 {
            let mut one_chunk = [42u16; 16];
            one_chunk[pos] = u16::MAX;
            for limit in 0..=MAX_COLOURS {
                assert_eq!(
                    colours_simd(&one_chunk, limit),
                    colours_scalar(&one_chunk, limit),
                    "one_chunk pos={pos} limit={limit}"
                );
            }
            let mut with_zero = one_chunk;
            with_zero[(pos + 1) % 16] = 0;
            for limit in 0..=MAX_COLOURS {
                assert_eq!(
                    colours_simd(&with_zero, limit),
                    colours_scalar(&with_zero, limit),
                    "with_zero pos={pos} limit={limit}"
                );
            }
        }
        let mut two_chunks = [10u16; 35];
        two_chunks[5] = u16::MAX;
        two_chunks[21] = u16::MAX;
        two_chunks[33] = 0;
        for first in [10u16, u16::MAX, 0] {
            two_chunks[0] = first;
            for len in 0..=two_chunks.len() {
                for limit in 0..=MAX_COLOURS {
                    assert_eq!(
                        colours_simd(&two_chunks[..len], limit),
                        colours_scalar(&two_chunks[..len], limit),
                        "first={first} len={len} limit={limit}"
                    );
                }
            }
        }
    }
}
