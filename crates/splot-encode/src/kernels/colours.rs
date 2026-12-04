// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The distinct sample values and the range of a block, the statistics that
//! tell screen content from camera content, and the nearest palette color of
//! each sample.

use fearless_simd::{
    Bytes as _, Level, Select as _, Simd, SimdBase as _, SimdMask as _, SimdNarrow as _,
    SimdSplit as _, dispatch, u8x16, u16x8, u16x16,
};

use super::{last_group, store_last};

/// The most distinct values [`colours_simd`] tracks.
pub(crate) const MAX_COLOURS: usize = 16;
const LANES: usize = 8;

/// `(min(distinct values, limit + 1), max - min)` of `block`, with `limit`
/// clamped to [`MAX_COLOURS`] - 1; `(0, 0)` for an empty block.
#[cfg(test)]
pub(crate) fn colours_scalar(block: &[u16], limit: usize) -> (usize, u16) {
    let limit = limit.min(MAX_COLOURS - 1);
    let mut seen = Vec::new();
    for &sample in block {
        if seen.len() <= limit && !seen.contains(&sample) {
            seen.push(sample);
        }
    }
    let range = match (block.iter().min(), block.iter().max()) {
        (Some(&low), Some(&high)) => high - low,
        _ => 0,
    };
    (seen.len(), range)
}

/// [`colours_scalar`] with the range in eight lanes and the distinct values
/// in one vector compare per sample.
pub(crate) fn colours_simd(block: &[u16], limit: usize) -> (usize, u16) {
    dispatch!(Level::baseline(), simd => colours_kernel(simd, block, limit))
}

#[inline]
fn colours_kernel<S: Simd>(simd: S, block: &[u16], limit: usize) -> (usize, u16) {
    let Some(&first) = block.first() else {
        return (0, 0);
    };
    let limit = limit.min(MAX_COLOURS - 1);
    let (mut low, mut high) = (u16x8::splat(simd, first), u16x8::splat(simd, first));
    for chunk in block.as_chunks::<LANES>().0 {
        let v = u16x8::load_array_ref(simd, chunk);
        low = low.min(v);
        high = high.max(v);
    }
    if !block.len().is_multiple_of(LANES) {
        let v = u16x8::load_array_ref(simd, last_group(block, &mut [first; LANES]));
        low = low.min(v);
        high = high.max(v);
    }
    let (low, high) = (low.reduce_min(), high.reduce_max());
    let mut palette = u16x16::splat(simd, first);
    let mut count = 1;
    for &sample in &block[1..] {
        if count > limit {
            break;
        }
        if !palette.simd_eq(sample).any_true() {
            palette[count] = sample;
            count += 1;
        }
    }
    (count, high - low)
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
/// An unsorted palette ends in a final group of its own dispatch, which
/// leaves the loop as it is.
pub(crate) fn nearest_simd(samples: &[u16], colors: &[u16], out: &mut [u8]) {
    let len = samples.len().min(out.len());
    let (samples, out) = (&samples[..len], &mut out[..len]);
    if len == 0 {
        return;
    }
    if colors.len() < 2 {
        out.fill(0);
        return;
    }
    let unsorted = dispatch!(Level::baseline(), simd => nearest_kernel(simd, samples, colors, out));
    if unsorted && !len.is_multiple_of(16) {
        dispatch!(Level::baseline(), simd => {
            let v = u16x16::load_array_ref(simd, last_group(samples, &mut [0; 16]));
            store_last(out, &nearest_group(simd, v, colors[0], &colors[1..]).into());
        });
    }
}

/// Maps the whole groups of an unsorted palette, and returns `true` for it,
/// or every sample of a sorted one.
#[inline]
fn nearest_kernel<S: Simd>(simd: S, samples: &[u16], colors: &[u16], out: &mut [u8]) -> bool {
    let len = samples.len();
    let first = colors[0];
    let rest = &colors[1..];
    if len > 2
        && let [second] = rest
        && first < *second
    {
        map_sorted_palette(simd, samples, out, [first.midpoint(*second)]);
        return false;
    }
    let mut mids = [0; 7];
    if len > 2
        && let Some(mids) = mids.get_mut(..rest.len())
        && colors.windows(2).zip(mids.iter_mut()).all(|(pair, mid)| {
            *mid = pair[0].midpoint(pair[1]);
            pair[0] < pair[1]
        })
    {
        map_sorted_palette(simd, samples, out, mids);
        return false;
    }
    let mut outs = out.chunks_exact_mut(16);
    for (chunk, out) in samples.chunks_exact(16).zip(&mut outs) {
        nearest_group(simd, u16x16::from_slice(simd, chunk), first, rest).store_slice(out);
    }
    true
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
    let indices = |chunk: &[u16; 16]| {
        let v = u16x16::load_array_ref(simd, chunk);
        let mut index = u16x16::splat(simd, 0);
        for &mid in midpoints.as_ref() {
            index -= v.simd_gt(mid).to_vector().bitcast::<u16x16<S>>();
        }
        let (lo, hi) = index.split();
        *lo.narrow(hi)
    };
    let len = samples.len();
    if len < 16 {
        let mut padded = [0; 16];
        padded[..len].copy_from_slice(samples); // splot-copy-ok: load a short palette row without reading past it
        out.copy_from_slice(&indices(&padded)[..len]); // splot-copy-ok: publish the valid lanes
        return;
    }
    for (input, output) in samples
        .as_chunks::<16>()
        .0
        .iter()
        .zip(out.as_chunks_mut::<16>().0)
    {
        *output = indices(input);
    }
    if !len.is_multiple_of(16)
        && let (Some(input), Some(output)) = (samples.last_chunk(), out.last_chunk_mut())
    {
        *output = indices(input);
    }
}

#[cfg(test)]
mod tests {
    use crate::kernels::{GUARDS, tail_lengths, test_samples};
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
                    assert_eq!(
                        colours_simd(&samples, limit),
                        colours_scalar(&samples, limit)
                    );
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
}
