// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The spatial and temporal activity of the luma of a source frame, summed
//! over square blocks.
//!
//! A sum over 512² pixels, or four rows of 65536, fits `u32` at 12 × 1023 per pixel.

use fearless_simd::{Simd, SimdBase as _, SimdInt as _, SimdWiden as _, u16x16, u32x4, u32x8};
use splot_core::simd::SimdBackend;
use splot_recon::{PlaneSlice, ReconSample};
use std::borrow::Cow;

/// What [`activity_sums`] measures.
#[derive(Clone, Copy)]
pub(crate) struct ActivityFilter {
    /// The side of a block, a multiple of 4.
    pub(crate) block: usize,
    /// Filters the sums of 2x2 samples, one for each such square.
    pub(crate) coarse: bool,
    /// Measures the change of the change between frames, not the change.
    pub(crate) second_order: bool,
}

/// The sums of the absolute high-pass output and of the absolute temporal
/// difference over each block of `frame`, in raster order. The high-pass filter
/// is `12` times a sample less its neighbours, `2` for a side and `1` for a
/// corner; it has no output where it reads outside the frame. `history` has the
/// frame before and the one before that; a missing one is black.
pub(crate) fn activity_sums<T: ReconSample>(
    backend: Option<SimdBackend>,
    frame: PlaneSlice<'_, T>,
    history: [Option<PlaneSlice<'_, T>>; 2],
    filter: ActivityFilter,
) -> Vec<[u64; 2]> {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = filter.strip_token(backend, frame.width()) {
        return token.vectorize(
            #[inline(always)]
            || fine(token, frame, history, filter),
        );
    }
    super::encode_simd!(backend, simd => sums(simd, frame, history, filter))
}

#[cfg(target_arch = "x86_64")]
const STRIP: usize = 96;

#[cfg(target_arch = "x86_64")]
impl ActivityFilter {
    pub(super) fn strip_token(
        self,
        backend: Option<SimdBackend>,
        width: usize,
    ) -> Option<fearless_simd::Avx512> {
        if self.coarse || width < STRIP + 2 || self.block > 512 {
            return None;
        }
        backend?.avx512_token()
    }
}

/// Reuse horizontal binomial sums over three rows. The last strip overlaps
/// its predecessor, overwriting the same columns before the block reduction.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn fine<S: Simd, T: ReconSample>(
    simd: S,
    frame: PlaneSlice<'_, T>,
    history: [Option<PlaneSlice<'_, T>>; 2],
    filter: ActivityFilter,
) -> Vec<[u64; 2]> {
    use fearless_simd::{u16x32, u32x16};
    const ROWS: usize = 12;
    let (width, height, block) = (frame.width(), frame.height(), filter.block);
    let columns = width.div_ceil(block);
    let mut dst = vec![[0u64; 2]; columns * height.div_ceil(block)];
    let mut lines = [(); 2].map(|()| vec![0u32; width.next_multiple_of(4)]);
    let take = {
        #[inline(always)]
        |s: &[T]| {
            let chunks = s.as_chunks::<16>().0;
            simd.combine_u16x16(T::lanes(simd, &chunks[0]), T::lanes(simd, &chunks[1]))
        }
    };
    let add = {
        #[inline(always)]
        |v: u16x32<S>, sums: &mut [u32x16<S>; 2]| {
            let (lo, hi) = v.cast_signed().abs().cast_unsigned().widen();
            sums[0] += lo;
            sums[1] += hi;
        }
    };
    for (stripe, blocks) in dst.chunks_exact_mut(columns).enumerate() {
        let upper = stripe * block;
        let lower = (upper + block).min(height);
        for y0 in (upper..lower).step_by(ROWS) {
            let y1 = (y0 + ROWS).min(lower);
            for x in (0..width).step_by(STRIP) {
                let left = x.min(width - STRIP - 2);
                let start = x.min(width - STRIP);
                let fold = {
                    #[inline(always)]
                    |r: usize| {
                        let data = &frame.row(r)[left..][..STRIP + 2];
                        let group = {
                            #[inline(always)]
                            |k: usize| {
                                let data = &data[k * 32..];
                                let mid = take(&data[1..]);
                                let sides = take(data) + take(&data[2..]);
                                (sides + mid + mid, mid)
                            }
                        };
                        [group(0), group(1), group(2)]
                    }
                };
                let top = fold(y0.saturating_sub(1));
                let mut top = [top[0].0, top[1].0, top[2].0];
                let mut center = fold(y0);
                let mut sums = [[[u32x16::splat(simd, 0); 2]; 2]; 3];
                for y in y0..y1 {
                    let bottom = fold((y + 1).min(height - 1));
                    let prev = |i: usize| history[i].map(|p| &p.row(y)[start..][..STRIP]);
                    let past = [prev(0), prev(1)];
                    let samples = &frame.row(y)[start..][..STRIP];
                    for k in 0..3 {
                        if y != 0 && y + 1 < height {
                            let spatial = (center[k].1 << 4)
                                - (top[k] + bottom[k].0 + center[k].0 + center[k].0);
                            add(spatial, &mut sums[k][0]);
                        }
                        let last = {
                            #[inline(always)]
                            |i: usize| match past[i] {
                                Some(h) => take(&h[k * 32..]),
                                None => u16x32::splat(simd, 0),
                            }
                        };
                        let recent = last(0);
                        let mut temporal = take(&samples[k * 32..]) - recent;
                        if filter.second_order {
                            temporal = temporal + last(1) - recent;
                        }
                        add(temporal, &mut sums[k][1]);
                        top[k] = center[k].0;
                    }
                    center = bottom;
                }
                for (k, sum) in sums.into_iter().enumerate() {
                    for ((line, sum), at) in lines.iter_mut().zip(sum).zip([left + 1, start]) {
                        let out = line[at + k * 32..][..32].as_chunks_mut().0;
                        sum[0].store_array(&mut out[0]);
                        sum[1].store_array(&mut out[1]);
                    }
                }
            }
            reduce_lines(simd, &lines, blocks, block, u32x4::splat(simd, u32::MAX));
        }
    }
    dst
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn reduce_lines<S: Simd>(
    simd: S,
    lines: &[Vec<u32>; 2],
    blocks: &mut [[u64; 2]],
    block: usize,
    mask: u32x4<S>,
) {
    for (kind, line) in lines.iter().enumerate() {
        for (sums, line) in blocks.iter_mut().zip(line.chunks(block)) {
            let mut sum = u32x4::splat(simd, 0);
            for group in line.as_chunks().0 {
                sum += u32x4::load_array_ref(simd, group);
            }
            sums[kind] += u64::from((sum & mask).reduce_sum());
        }
    }
}

/// Fold one row at a time for the fine filter and two for the coarse filter.
/// The sums use groups of 16 columns, with the padded lanes cleared before reduction.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn sums<S: Simd, T: ReconSample>(
    simd: S,
    frame: PlaneSlice<'_, T>,
    history: [Option<PlaneSlice<'_, T>>; 2],
    ActivityFilter {
        block,
        coarse,
        second_order,
    }: ActivityFilter,
) -> Vec<[u64; 2]> {
    let (width, height) = (frame.width(), frame.height());
    let columns = width.div_ceil(block);
    let mut sums = vec![[0; 2]; columns * height.div_ceil(block)];
    let flush = if block <= 512 { block } else { 4 };
    let (step, before, after, odd) = if coarse {
        (2, 2, 3, 0)
    } else {
        (1, 1, 1, u32::MAX)
    };
    let mask = u32x4::load_array(simd, [u32::MAX, odd, u32::MAX, odd]);
    let padded = width.next_multiple_of(16);
    let zero = vec![T::default(); padded];
    let mut current = [(); 6].map(|()| Cow::Borrowed(zero.as_slice()));
    let mut past = [(); 2].map(|()| [(); 2].map(|()| Cow::Borrowed(zero.as_slice())));
    let mut lines = [(); 2].map(|()| vec![0; padded]);
    let mut folded = [(); 3].map(|()| vec![0; padded + 5]);
    for y in 0..=after - step {
        load(frame, y, &mut current[y]);
    }
    for y in (0..height / step * step).step_by(step) {
        for y in y..y + step {
            let ahead = y + after + 1 - step;
            load(frame, ahead, &mut current[ahead % 6]);
            for (frame, rows) in history.iter().zip(&mut past) {
                if let Some(frame) = frame {
                    load(*frame, y, &mut rows[y % step]);
                }
            }
        }
        let [spatial, temporal] = &mut lines;
        let row = |y: usize| groups(&current[y % 6], padded);
        let filtered = y >= before && y + after < height && width > before + after;
        if filtered && coarse {
            for (at, line) in folded.iter_mut().enumerate() {
                let (upper, lower) = (row(y - 2 + at), row(y + 3 - at));
                fill(&mut line[2..2 + padded], |group| {
                    T::lanes(simd, &upper[group]) + T::lanes(simd, &lower[group])
                });
            }
            accumulate(simd, spatial, high_pass_pairs(simd, &folded, padded));
        } else if filtered {
            let (above, middle, below) = (row(y - 1), row(y), row(y + 1));
            let line = &mut folded[0];
            fill(&mut line[1..=padded], |group| {
                let middle = T::lanes(simd, &middle[group]);
                T::lanes(simd, &above[group]) + T::lanes(simd, &below[group]) + middle + middle
            });
            let at = |first: usize| groups(&line[first..], padded);
            let (left, center, right) = (at(0), at(1), at(2));
            accumulate(simd, spatial, |group| {
                let center = u16x16::load_array_ref(simd, &center[group]);
                let sides = u16x16::load_array_ref(simd, &left[group])
                    + u16x16::load_array_ref(simd, &right[group]);
                magnitude((T::lanes(simd, &middle[group]) << 4) - (sides + center + center))
            });
        }
        let change = {
            #[inline(always)]
            |at: usize| {
                let current = row(y + at);
                let (last, older) = (groups(&past[0][at], padded), groups(&past[1][at], padded));
                #[inline(always)]
                move |group: usize| {
                    let last = T::lanes(simd, &last[group]);
                    let change = T::lanes(simd, &current[group]) - last;
                    if second_order {
                        change + T::lanes(simd, &older[group]) - last
                    } else {
                        change
                    }
                }
            }
        };
        if coarse {
            let (upper, lower) = (change(0), change(1));
            let line = &mut folded[0];
            fill(&mut line[..padded], |group| upper(group) + lower(group));
            let (left, right) = (groups(line, padded), groups(&line[1..], padded));
            accumulate(simd, temporal, |group| {
                let left = u16x16::load_array_ref(simd, &left[group]);
                magnitude(left + u16x16::load_array_ref(simd, &right[group]))
            });
        } else {
            let change = change(0);
            accumulate(simd, temporal, |group| magnitude(change(group)));
        }
        if (y + step).is_multiple_of(flush) || y + 2 * step > height {
            spatial[..before].fill(0);
            spatial[width.saturating_sub(after)..].fill(0);
            temporal[width / step * step..].fill(0);
            let blocks = &mut sums[y / block * columns..][..columns];
            reduce_lines(simd, &lines, blocks, block, mask);
            for line in &mut lines {
                line.fill(0);
            }
        }
    }
    sums
}

fn load<'a, T: ReconSample>(frame: PlaneSlice<'a, T>, y: usize, row: &mut Cow<'a, [T]>) {
    if y < frame.height() {
        let src = frame.row(y);
        if src.len() == row.len() {
            *row = Cow::Borrowed(src);
        } else {
            row.to_mut()[..src.len()].copy_from_slice(src);
        }
    }
}

/// The groups of the first `len` values of `line`.
#[expect(clippy::inline_always, reason = "keeps the length known to the loops")]
#[inline(always)]
fn groups<T>(line: &[T], len: usize) -> &[[T; 16]] {
    line[..len].as_chunks().0
}

/// Stores `values` of each group of 16 in `line`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn fill<S: Simd>(line: &mut [u16], values: impl Fn(usize) -> u16x16<S>) {
    for (group, out) in line.as_chunks_mut().0.iter_mut().enumerate() {
        values(group).store_array(out);
    }
}

/// Adds `values` of each group of 16 to `line`.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn accumulate<S: Simd>(simd: S, line: &mut [u32], values: impl Fn(usize) -> u16x16<S>) {
    for (group, out) in line.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let (lo, hi) = values(group).widen();
        for (sum, add) in out.as_chunks_mut().0.iter_mut().zip([lo, hi]) {
            (u32x8::load_array_ref(simd, sum) + add).store_array(sum);
        }
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn magnitude<S: Simd>(signed: u16x16<S>) -> u16x16<S> {
    signed.cast_signed().abs().cast_unsigned()
}

/// The absolute output of the filter of 2x2 squares for the squares that start
/// at each column: 12 times the square, less 3, 2 and 1 times the samples around
/// it by their distance. `folded` has the sums of the outer, the next and the
/// inner two rows, each from its third value on; `pair` adds the two of them at
/// one distance from the middle of the square.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn high_pass_pairs<S: Simd>(
    simd: S,
    folded: &[Vec<u16>; 3],
    len: usize,
) -> impl Fn(usize) -> u16x16<S> {
    let windows = folded
        .each_ref()
        .map(|line| core::array::from_fn::<_, 6, _>(|first| groups(&line[first..], len)));
    #[inline(always)]
    move |group| {
        let pair = {
            #[inline(always)]
            |row: usize, first: usize| {
                let [left, right] = [first, 5 - first]
                    .map(|at| u16x16::load_array_ref(simd, &windows[row][at][group]));
                left + right
            }
        };
        let three = pair(1, 2) + pair(2, 1);
        let two = pair(1, 1);
        let one = pair(0, 1) + pair(0, 2) + pair(1, 0) + pair(2, 0);
        let around = three + three + three + two + two + one;
        let square = pair(2, 2) * 12;
        square.max(around) - square.min(around)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// [`activity_sums`] from the weights of the two filters.
    pub(in crate::kernels) fn scalar<T: ReconSample>(
        size: (usize, usize),
        frames: [Option<&[T]>; 3],
        filter: ActivityFilter,
    ) -> Vec<[u64; 2]> {
        const FINE: [[i32; 3]; 3] = [[-1, -2, -1], [-2, 12, -2], [-1, -2, -1]];
        const COARSE: [[i32; 6]; 6] = [
            [0, -1, -1, -1, -1, 0],
            [-1, -2, -3, -3, -2, -1],
            [-1, -3, 12, 12, -3, -1],
            [-1, -3, 12, 12, -3, -1],
            [-1, -2, -3, -3, -2, -1],
            [0, -1, -1, -1, -1, 0],
        ];
        let (width, height) = size;
        let at = |age: usize, x: usize, y: usize| {
            frames[age].map_or(0, |frame| i32::from(frame[y * width + x].to_u16()))
        };
        let weights: Vec<&[i32]> = if filter.coarse {
            COARSE.iter().map(|row| &row[..]).collect()
        } else {
            FINE.iter().map(|row| &row[..]).collect()
        };
        let (step, reach) = if filter.coarse { (2, 2) } else { (1, 1) };
        let columns = width.div_ceil(filter.block);
        let mut sums = vec![[0; 2]; columns * height.div_ceil(filter.block)];
        for y in (0..height).step_by(step) {
            for x in (0..width).step_by(step) {
                let sum = &mut sums[y / filter.block * columns + x / filter.block];
                let taps = weights.len();
                if x >= reach
                    && y >= reach
                    && x - reach + taps <= width
                    && y - reach + taps <= height
                {
                    let taps = (0..taps).flat_map(|v| (0..taps).map(move |h| (h, v)));
                    let output =
                        taps.map(|(h, v)| weights[v][h] * at(0, x - reach + h, y - reach + v));
                    sum[0] += u64::from(output.sum::<i32>().unsigned_abs());
                }
                if x + step <= width && y + step <= height {
                    let square = (0..step).flat_map(|v| (0..step).map(move |h| (x + h, y + v)));
                    let change = square.map(|(x, y)| {
                        if filter.second_order {
                            at(0, x, y) - 2 * at(1, x, y) + at(2, x, y)
                        } else {
                            at(0, x, y) - at(1, x, y)
                        }
                    });
                    sum[1] += u64::from(change.sum::<i32>().unsigned_abs());
                }
            }
        }
        sums
    }

    fn check<T: ReconSample>(max: u32) {
        let sizes = [
            (1, 5),
            (2, 9),
            (3, 3),
            (7, 40),
            (16, 12),
            (17, 21),
            (18, 6),
            (19, 33),
            (35, 18),
            (64, 9),
            (83, 26),
            (90, 31),
            (96, 129),
            (97, 9),
            (98, 1),
            (98, 13),
            (191, 24),
            (193, 26),
            (194, 2),
            (288, 29),
            (527, 7),
        ];
        for (seed, &(width, height)) in sizes.iter().enumerate() {
            let frame = |age: u32| -> Vec<T> {
                let value = |i: u32| match seed % 3 {
                    0 => i.wrapping_mul(2_654_435_761).rotate_left(age * 7 + 3) % (max + 1),
                    1 => max * ((i + i / width as u32 + age) % 2),
                    _ => max * ((i / 3 + age) % 2),
                };
                let samples = (0..(width * height) as u32).map(value);
                samples
                    .map(|v| T::try_from_u16(v as u16).unwrap())
                    .collect()
            };
            let frames = [0, 1, 2].map(frame);
            let stride = width + seed % 5;
            let padded = frames.each_ref().map(|frame| {
                let mut data = vec![T::default(); stride * height];
                for (line, src) in data.chunks_exact_mut(stride).zip(frame.chunks_exact(width)) {
                    line[..width].copy_from_slice(src);
                }
                data
            });
            for known in 1..=3 {
                let frames: [Option<&[T]>; 3] =
                    core::array::from_fn(|age| (age < known).then_some(&frames[age][..]));
                let [current, past @ ..] = [0, 1, 2].map(|age| {
                    frames[age].map(|_| {
                        PlaneSlice::from_strided(&padded[age], stride, width, height).unwrap()
                    })
                });
                for (coarse, second_order) in
                    [(false, false), (false, true), (true, false), (true, true)]
                {
                    for block in [4, 12, 44, 64, 512, 516] {
                        let filter = ActivityFilter {
                            block,
                            coarse,
                            second_order,
                        };
                        let backend = Some(crate::test_simd_backend());
                        let found = activity_sums(backend, current.unwrap(), past, filter);
                        let expected = scalar((width, height), frames, filter);
                        assert_eq!(
                            found, expected,
                            "{width}x{height} block {block} coarse {coarse} second {second_order}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn activity_sums_match_scalar() {
        check::<u8>(255);
        check::<u16>(1023);
    }
}
