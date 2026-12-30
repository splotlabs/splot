// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The AVX2 4x4 and 8x8 register compound cells of `super`: both passes of each reference in registers, the window read in place or by clamped row offsets and a column gather, so a border cell needs no copy; and the program kernel that runs a grid of cells from their placements.

use super::super::super::CellPlacement;
use super::super::super::block::{Block, Geometry, Taps, Window};
use super::super::super::cell::{
    Cell as ProgramCell, Plane, Shape, Written, alone, cover, fullpel_simd,
};
use super::super::super::rows::{self, by_taps};
use super::{
    average, interleave, load8, madds, pair, pairs_of, round, store_u16, sums_of, weights,
};
use crate::PlaneSlice;
use core::arch::x86_64::*;
use fearless_simd::{Avx2, i32x8};

#[derive(Clone, Copy)]
pub(in crate::subpel_mc::sixteen_bit) struct Reads {
    pub(in crate::subpel_mc::sixteen_bit) base: usize,
    pub(in crate::subpel_mc::sixteen_bit) stride: usize,
    pub(in crate::subpel_mc::sixteen_bit) top: i32,
    pub(in crate::subpel_mc::sixteen_bit) first: i32,
    pub(in crate::subpel_mc::sixteen_bit) last: i32,
    pub(in crate::subpel_mc::sixteen_bit) start: i16,
    pub(in crate::subpel_mc::sixteen_bit) high: i16,
}

impl Reads {
    pub(in crate::subpel_mc::sixteen_bit) const fn in_place(base: usize, stride: usize) -> Self {
        Self {
            base,
            stride,
            top: 0,
            first: 0,
            last: 0,
            start: 0,
            high: 15,
        }
    }
}

pub(in crate::subpel_mc::sixteen_bit) type Placed =
    (Reads, bool, Option<&'static Taps>, Option<&'static Taps>);

#[inline]
pub(in crate::subpel_mc::sixteen_bit) fn place<const W: usize>(
    window: &Window,
    geometry: Geometry,
    bounds: [i32; 4],
) -> Option<Placed> {
    let small = |taps: Option<&Taps>| W == 8 || taps.is_none_or(|taps| taps.count <= 2);
    if usize::from(window.w) != W || !small(window.horizontal) || !small(window.vertical) {
        return None;
    }
    let (taps, [stride, width, rows, len]) = ((window.horizontal, window.vertical), geometry);
    if let Some(base) = window.origin(geometry, bounds) {
        return Some((Reads::in_place(base, stride), false, taps.0, taps.1));
    }
    let bound = |value: i32, size: usize| value.max(0).min(size as i32 - 1);
    let (first_x, last_x) = (bound(bounds[0], width), bound(bounds[2], width));
    let (first, last) = (bound(bounds[1], rows), bound(bounds[3], rows));
    if first_x > last_x || first > last {
        return None;
    }
    let column = window.column.max(first_x).min(last_x);
    if (last as usize)
        .checked_mul(stride)?
        .checked_add(column as usize + 16)?
        > len
    {
        return None;
    }
    let reads = Reads {
        base: column as usize,
        stride,
        top: window.row,
        first,
        last,
        start: (window.column.max(first_x - 16).min(last_x + 16) - column) as i16,
        high: (last_x - column).min(15) as i16,
    };
    Some((reads, true, taps.0, taps.1))
}

fearless_simd::kernel!(
    pub(in crate::subpel_mc::sixteen_bit) fn compound_cell(
        t: Avx2,
        blocks: [&Block<'_, u16>; 2],
        clip: (i32, u16),
        output: &mut [u16],
        stride: usize,
    ) {
        let [a, b] = blocks.map(|b| {
            (
                Reads::in_place(b.origin, b.stride),
                false,
                b.horizontal,
                b.vertical,
            )
        });
        let sources = [blocks[0].source, blocks[1].source];
        if blocks[0].w == 4 {
            store_cell::<4>(t, sources, ([&a, &b], [0; 2]), clip, output, stride);
        } else {
            store_cell::<8>(t, sources, ([&a, &b], [0; 2]), clip, output, stride);
        }
    }
);

fearless_simd::kernel!(
    pub(in crate::subpel_mc::sixteen_bit) fn compound_windows(
        t: Avx2,
        views: [&PlaneSlice<'_, u16>; 2],
        windows: &[Window; 2],
        bounds: [[i32; 4]; 2],
        clip: (i32, u16),
        output: &mut [u16],
        stride: usize,
    ) -> bool {
        let sources = [views[0].samples(), views[1].samples()];
        macro_rules! cell {
            ($w:literal) => {{
                let (Some(a), Some(b)) = (
                    place::<$w>(&windows[0], views[0].geometry(), bounds[0]),
                    place::<$w>(&windows[1], views[1].geometry(), bounds[1]),
                ) else {
                    return false;
                };
                store_cell::<$w>(t, sources, ([&a, &b], [0; 2]), clip, output, stride)
            }};
        }
        if windows[0].w == 4 {
            cell!(4)
        } else {
            cell!(8)
        }
    }
);

fearless_simd::kernel!(
    pub(in crate::subpel_mc::sixteen_bit) fn program(
        t: Avx2,
        planes: &mut [Option<Plane<'_, '_, u16>>; 2],
        shape: &Shape,
        cells: &[ProgramCell],
        clip: (i32, u16),
    ) -> Written {
        let &(filter, size, frame) = shape;
        match size {
            4 => run_program::<4>(t, planes, (filter, frame), cells, clip),
            8 => run_program::<8>(t, planes, (filter, frame), cells, clip),
            _ => [[0; 4]; 2],
        }
    }
);

#[inline(never)]
#[target_feature(enable = "avx2")]
fn run_program<const W: usize>(
    t: Avx2,
    planes: &mut [Option<Plane<'_, '_, u16>>; 2],
    (filter, frame): (usize, Option<(usize, usize)>),
    cells: &[ProgramCell],
    clip: (i32, u16),
) -> Written {
    let mut written = [[0u64; 4]; 2];
    let Some((views, ..)) = &planes[0] else {
        return written;
    };
    let geometry = [views[0].geometry(), views[1].geometry()];
    for (index, &([row, col], ref placements)) in cells.iter().enumerate() {
        let alone = alone(placements, W, frame);
        let win = |(s, b): CellPlacement, g: Geometry| {
            place::<W>(&Window::of_filters([filter; 2], W, W, s), g, b)
        };
        let (Some(a), Some(b)) = (
            win(placements[0], geometry[0]),
            win(placements[1], geometry[1]),
        ) else {
            continue;
        };
        for (plane, written) in planes.iter_mut().zip(&mut written) {
            let Some((views, output, stride)) = plane else {
                continue;
            };
            let Some(output) = output.get_mut(row as usize * *stride + col as usize..) else {
                continue;
            };
            if store_cell::<W>(
                t,
                [views[0].samples(), views[1].samples()],
                ([&a, &b], alone),
                clip,
                output,
                *stride,
            ) {
                written[index / 64 % 4] |= 1 << (index % 64);
            }
        }
    }
    written
}

fearless_simd::kernel!(
    fn store_cell<const W: usize>(
        t: Avx2,
        sources: [&[u16]; 2],
        inputs: ([&Placed; 2], [u64; 2]),
        clip: (i32, u16),
        output: &mut [u16],
        stride: usize,
    ) -> bool {
        let (([a, b], alone), (forward, max)) = (inputs, clip);
        if stride < W
            || (W - 1)
                .checked_mul(stride)
                .is_none_or(|s| output.len().checked_sub(W).is_none_or(|r| s > r))
        {
            return false;
        }
        let still = |p: &Placed| !p.1 && p.2.is_none() && p.3.is_none();
        if still(a) && still(b) && alone == [0; 2] && (0..=16).contains(&forward) {
            fullpel_simd(
                t,
                [(sources[0], a.0.stride), (sources[1], b.0.stride)],
                [a.0.base, b.0.base],
                W,
                (forward, max),
                output,
                stride,
            );
            return true;
        }
        let (Some(first), Some(second)) = (
            cell_of::<W>(t, sources[0], a),
            cell_of::<W>(t, sources[1], b),
        ) else {
            return false;
        };
        let [first, second] = cover::<_, i32x8<_>, _, 8>(t, [first, second], alone);
        let Some((rows, last)) = rows::rows_mut(output, 0, stride, W, W) else {
            return false;
        };
        let mut rows = rows.chain(core::iter::once(last));
        let max = _mm_set1_epi16(max as i16);
        let blend = |a, b| {
            let x = average(a, b, forward);
            _mm_min_epu16(
                _mm_packus_epi32(_mm256_castsi256_si128(x), _mm256_extracti128_si256::<1>(x)),
                max,
            )
        };
        for (&a, &b) in first.iter().zip(&second).take(if W == 4 { 2 } else { 8 }) {
            let Some(row) = rows.next() else { return false };
            store_u16(t, row, if W == 4 { rows.next() } else { None }, blend(a, b));
        }
        true
    }
);

#[inline]
#[target_feature(enable = "avx2")]
fn cell_common<const W: usize>(
    t: Avx2,
    source: &[u16],
    reads: &Reads,
    (horizontal, vertical): (&Taps, &Taps),
) -> Option<[__m256i; 8]> {
    let (hw, vw, zero) = (
        weights(horizontal),
        weights(vertical),
        _mm256_setzero_si256(),
    );
    let stride = u32::try_from(reads.stride).ok()? as usize;
    let rows = if W == 8 { 15 } else { 7 };
    let window = source.get(reads.base..)?.get(..(rows - 1) * stride + 16)?;
    let (mut groups, mut lines) = ([zero; 8], [zero; 16]);
    if W == 8 {
        macro_rules! step8 { ($($r:literal)*) => { $(
            let row = window.get($r * stride..)?.first_chunk::<16>()?;
            let line = round::<3>(sums_of(4, (load8(t, row, 0)?, load8(t, row, 1)?, load8(t, row, 8)?), &hw));
            lines[$r + 1] = line;
            lines[$r] = pair(lines[$r], line);
            if $r + 1 >= 8 {
                let y = $r - 7;
                groups[y] = round::<7>(interleave(madds!(4, &vw, |p| lines[y + 2 * p + 1])));
            }
        )* }; }
        step8!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14);
        return Some(groups);
    }
    macro_rules! step4 { ($($m:literal)*) => { $(
        let r0 = load8(t, window.get((2 * $m) * stride..)?, 0)?;
        let r1 = load8(t, window.get((2 * $m + 1).min(6) * stride..)?, 0)?;
        let pair_r = _mm256_set_m128i(r1, r0);
        let line = round::<3>(pairs_of(t, 2, (pair_r, pair_r), &hw));
        if $m > 0 {
            lines[$m - 1] = pair(lines[$m - 1], _mm256_permute2x128_si256::<0x21>(lines[$m - 1], line));
        }
        lines[$m] = line;
        if $m >= 2 {
            let g = $m - 2;
            groups[g] = round::<7>(madds!(2, &vw, |p| lines[g + p]));
        }
    )* }; }
    step4!(0 1 2 3);
    Some(groups)
}

#[inline]
#[target_feature(enable = "avx2")]
fn cell_of<const W: usize>(t: Avx2, source: &[u16], placed: &Placed) -> Option<[__m256i; 8]> {
    let &(ref reads, clamped, horizontal, vertical) = placed;
    let common = W / 2;
    if !clamped
        && let (Some(ht), Some(vt)) = (horizontal, vertical)
        && ht.count == common
        && vt.count == common
    {
        return cell_common::<W>(t, source, reads, (ht, vt));
    }
    if clamped {
        cell_core::<W, true>(t, source, reads, (horizontal, vertical))
    } else {
        cell_core::<W, false>(t, source, reads, (horizontal, vertical))
    }
}

#[inline]
#[target_feature(enable = "avx2")]
fn fill_pairs(dst: &mut [__m256i], mut f: impl FnMut(usize) -> Option<__m256i>) -> Option<()> {
    let mut prev = f(0)?;
    for (r, slot) in dst.iter_mut().enumerate() {
        let cur = f(r + 1)?;
        *slot = pair(prev, cur);
        prev = cur;
    }
    Some(())
}

#[inline(never)]
#[target_feature(enable = "avx2")]
fn cell_core<const W: usize, const C: bool>(
    t: Avx2,
    source: &[u16],
    reads: &Reads,
    (horizontal, vertical): (Option<&Taps>, Option<&Taps>),
) -> Option<[__m256i; 8]> {
    let lim = if W == 4 { 2 } else { 4 };
    let (h, v) = (
        horizontal.map_or(0, |x| x.count.min(lim)),
        vertical.map_or(0, |x| x.count.min(lim)),
    );
    let rows = if v > 0 { W + 2 * v - 1 } else { W };
    let (window, stride) = if C {
        (source, reads.stride)
    } else {
        let s = u32::try_from(reads.stride).ok()? as usize;
        (source.get(reads.base..)?.get(..(rows - 1) * s + 16)?, s)
    };
    let zero = _mm256_setzero_si256();
    let (pattern, upper) = if C { gather(reads) } else { (zero, zero) };
    let at = |r: usize| {
        if C {
            reads.base
                + reads
                    .top
                    .saturating_add(r as i32)
                    .clamp(reads.first, reads.last) as usize
                    * stride
        } else {
            r.min(rows - 1) * stride
        }
    };
    let raw8 = |r: usize| {
        let x = load8(t, window.get(at(r)..)?, 0)?;
        Some(if C {
            _mm_shuffle_epi8(x, _mm256_castsi256_si128(pattern))
        } else {
            x
        })
    };
    let mut groups = [zero; 8];
    if W == 8 {
        let w8 = |r: usize| Some(_mm256_cvtepu16_epi32(raw8(r)?));
        let w16 = |r: usize| {
            let row = window.get(at(r)..)?.first_chunk::<16>()?;
            if !C {
                return Some((load8(t, row, 0)?, load8(t, row, 1)?, load8(t, row, 8)?));
            }
            let row = _mm256_set_m128i(load8(t, row, 8)?, load8(t, row, 0)?);
            let row = _mm256_blendv_epi8(
                _mm256_shuffle_epi8(_mm256_permute2x128_si256::<0x00>(row, row), pattern),
                _mm256_shuffle_epi8(_mm256_permute2x128_si256::<0x11>(row, row), pattern),
                upper,
            );
            let (lo, hi) = (
                _mm256_castsi256_si128(row),
                _mm256_extracti128_si256::<1>(row),
            );
            Some((lo, _mm_alignr_epi8::<2>(hi, lo), hi))
        };
        if v == 0 {
            if h == 0 {
                for y in 0..8 {
                    groups[y] = _mm256_slli_epi32::<4>(w8(y)?);
                }
            } else {
                let hw = weights(horizontal?);
                by_taps!(h, |H| for y in 0..8 {
                    groups[y] = round::<3>(interleave(sums_of(H, w16(y)?, &hw)));
                });
            }
            return Some(groups);
        }
        let (vw, mut lines) = (weights(vertical?), [zero; 15]);
        if h == 0 {
            fill_pairs(&mut lines[..rows - 1], w8)?;
            by_taps!(v, |V| for y in 0..8 {
                groups[y] = round::<3>(madds!(V, &vw, |p| lines[y + 2 * p]));
            });
        } else {
            let hw = weights(horizontal?);
            by_taps!(h, |H| fill_pairs(&mut lines[..rows - 1], |r| Some(
                round::<3>(sums_of(H, w16(r)?, &hw))
            )))?;
            by_taps!(v, |V| for y in 0..8 {
                groups[y] = round::<7>(interleave(madds!(V, &vw, |p| lines[y + 2 * p])));
            });
        }
        return Some(groups);
    }
    let pair_rows = |m: usize| Some(_mm256_set_m128i(raw8(2 * m + 1)?, raw8(2 * m)?));
    let w4 = |r: __m256i| {
        _mm256_cvtepu16_epi32(_mm_unpacklo_epi64(
            _mm256_castsi256_si128(r),
            _mm256_extracti128_si256::<1>(r),
        ))
    };
    if v == 0 {
        if h == 0 {
            for m in 0..2 {
                groups[m] = _mm256_slli_epi32::<4>(w4(pair_rows(m)?));
            }
        } else {
            let hw = weights(horizontal?);
            for m in 0..2 {
                let r = pair_rows(m)?;
                groups[m] = round::<3>(pairs_of(t, h, (r, r), &hw));
            }
        }
        return Some(groups);
    }
    let (vw, count, mut lines) = (weights(vertical?), v + 2, [zero; 4]);
    macro_rules! pair4 {
        ($eval:expr) => {{
            let mut prev = $eval(0)?;
            for m in 1..count {
                let cur = $eval(m)?;
                lines[m - 1] = pair(prev, _mm256_permute2x128_si256::<0x21>(prev, cur));
                prev = cur;
            }
        }};
    }
    macro_rules! v4 {
        ($sh:literal) => {
            for g in 0..2 {
                let y = if v == 1 {
                    madds!(1, &vw, |p| lines[g + p])
                } else {
                    madds!(2, &vw, |p| lines[g + p])
                };
                groups[g] = round::<$sh>(y);
            }
        };
    }
    if h == 0 {
        pair4!(|m| Some(w4(pair_rows(m)?)));
        v4!(3);
    } else {
        let hw = weights(horizontal?);
        macro_rules! h4 {
            ($p:literal) => {
                pair4!(|m| {
                    let row = pair_rows(m)?;
                    Some(round::<3>(pairs_of(t, $p, (row, row), &hw)))
                })
            };
        }
        if h == 1 {
            h4!(1);
        } else {
            h4!(2);
        }
        v4!(7);
    }
    Some(groups)
}

#[inline]
#[target_feature(enable = "avx2")]
fn gather(reads: &Reads) -> (__m256i, __m256i) {
    let lanes = _mm256_setr_epi16(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    let words = _mm256_min_epi16(
        _mm256_max_epi16(
            _mm256_add_epi16(lanes, _mm256_set1_epi16(reads.start)),
            _mm256_setzero_si256(),
        ),
        _mm256_set1_epi16(reads.high),
    );
    let upper = _mm256_cmpgt_epi16(words, _mm256_set1_epi16(7));
    let low = _mm256_add_epi16(
        _mm256_and_si256(words, _mm256_set1_epi16(7)),
        _mm256_and_si256(words, _mm256_set1_epi16(7)),
    );
    (
        _mm256_or_si256(
            low,
            _mm256_slli_epi16::<8>(_mm256_add_epi16(low, _mm256_set1_epi16(1))),
        ),
        upper,
    )
}
