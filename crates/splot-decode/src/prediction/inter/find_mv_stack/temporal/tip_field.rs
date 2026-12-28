// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 §§ 7.10.2–7.10.5 project, fill, average and interpolate the TIP field in each TMVP unit.

use fearless_simd::{Simd, f32x8, i32x8, i32x16, prelude::*, u64x8};

use super::{
    DIV_MULT, MAX_FRAME_DISTANCE, PROJECTED_VALID, ProjectedTemporalMotionCell,
    ProjectedTemporalMotionField, REFMVS_LIMIT, TipReferencePair,
};

const MAX_TIP_UNIT8: usize = 16;
const TIP_GRID: usize = MAX_TIP_UNIT8 + 2;
type TipRow<S, const C: usize> = [i32x8<S>; C];
type TipPlanes = [[i32; TIP_GRID * TIP_GRID]; 3];
pub(super) const TIP_AVERAGE_WEIGHTS: [i32; 6] = [0, 65_536, 32_768, 21_845, 16_384, 13_107];

fms_fns! {
    /// Interpolates non-TIP fields whose anchors can carry different reference offsets.
    pub(super) fn fill_temporal_sampling_gaps(
        backend: splot_core::simd::SimdBackend, field: &mut ProjectedTemporalMotionField, step: usize, unit_size8: usize,
    ) => {
        if step != 2 || field.width8 == 0 || field.height8 == 0 { return; }
        let unit = unit_size8.max(1);
        debug_assert!(unit.is_power_of_two());
        #[cfg(target_arch = "x86_64")]
        if let Some(wide) = backend.avx512_token() {
            return wide.vectorize(#[inline(always)] || interpolate_sample_pairs(wide, field, unit));
        }
        splot_core::with_simd!(backend, simd => interpolate_sample_pairs(simd, field, unit));
    };

    /// Retains each lower row and its Q14 reciprocals for the next pair of output rows.
    /// A valid cell has bit 16 set above its low signed offset. The reciprocal fits below that bit.
    #[inline(always)]
    fn interpolate_sample_pairs[S: Simd](simd: S, field: &mut ProjectedTemporalMotionField, unit: usize) => {
        use fearless_simd::i16x16;
        let (width, height) = (field.width8, field.height8);
        let Some(cells) = field.cells.get_mut(..width * height) else { return; };
        let within = |a: usize| (a ^ (a + 2)) < unit;
        let splat = |n| i32x8::splat(simd, n);
        let x = i32x8::load_array(simd, [0, 2, 4, 6, 8, 10, 12, 14]);
        let across = (x ^ (x + 2)).simd_lt(splat(unit.min(32) as i32));
        let slide = { #[inline(always)] |a: u64x8<S>, b: u64x8<S>, n: usize| {
            macro_rules! shifts {
                ($($n:literal),*) => { match n {
                    0 => a, $($n => a.slide::<$n>(b),)* _ => b,
                }};
            }
            shifts!(1, 2, 3, 4, 5, 6, 7)
        }};
        let read = {
            #[inline(always)]
            |cells: &[ProjectedTemporalMotionCell]| {
                let read8 = { #[inline(always)] |q: &[[i32; 2]; 8]| i32x16::from_slice(simd, q.as_flattened()).bitcast::<u64x8<S>>() };
                let z = u64x8::splat(simd, 0);
                if let Some((a, rest)) = cells.split_first_chunk::<8>() {
                    let b = if let Some(full) = rest.first_chunk::<8>() { read8(full) }
                        else if rest.is_empty() { z }
                        else {
                            let last = &cells[cells.len() - 8..];
                            slide(i32x16::from_slice(simd, last.as_flattened()).bitcast(), z, 8 - rest.len())
                        };
                    read8(a).deinterleave(b)
                } else {
                    let mut padded = [[0; 2]; 8];
                    copy_partial_cells(&mut padded, cells);
                    read8(&padded).deinterleave(z)
                }
            }
        };
        let write = {
            #[inline(always)]
            |cells: &mut [ProjectedTemporalMotionCell], even: u64x8<S>, odd: u64x8<S>| {
                let (a, b) = even.interleave(odd);
                let n = cells.len();
                if let Some(first) = cells.first_chunk_mut::<8>() {
                    a.bitcast::<i32x16<S>>().store_slice(first.as_flattened_mut());
                    if n > 8 {
                        let last = if n == 16 { b } else { slide(a, b, n - 8) };
                        last.bitcast::<i32x16<S>>().store_slice(cells[n - 8..].as_flattened_mut());
                    }
                } else {
                    let mut padded = [[0; 2]; 8];
                    a.bitcast::<i32x16<S>>().store_slice(padded.as_flattened_mut());
                    copy_partial_cells(cells, &padded[..n]);
                }
            }
        };
        let unpack = { #[inline(always)] |p: u64x8<S>| {
            let (a, b) = p.bitcast::<i32x16<S>>().split();
            a.deinterleave(b)
        }};
        let pack = { #[inline(always)] |mv: i32x8<S>, h: i32x8<S>| {
            let (a, b) = mv.interleave(h);
            simd.combine_i32x8(a, b).bitcast::<u64x8<S>>()
        }};
        let signed_low = { #[inline(always)] |v: i32x8<S>| (v << 16) >> 16 };
        let limit = i16x16::splat(simd, REFMVS_LIMIT as i16);
        let inverse = { #[inline(always)] |h: i32x8<S>| {
            let den = signed_low(h).max(splat(0)).min(splat(MAX_FRAME_DISTANCE));
            let div = (f32x8::splat(simd, 16_384.0) / den.max(splat(1)).to_float::<f32x8<S>>()).to_int::<i32x8<S>>();
            ((h & PROJECTED_VALID) | den.simd_eq(splat(0)).select(splat(0), div)) & -((h >> 16) & 1)
        }};

        let occupied = { #[inline(always)] |row: &[ProjectedTemporalMotionCell]| {
            use fearless_simd::i32x4;
            let bit = PROJECTED_VALID;
            let flags = i32x16::load_array(simd, [0, bit, 0, 0, 0, bit, 0, 0, 0, bit, 0, 0, 0, bit, 0, 0]);
            let (full, tail) = row.as_chunks::<8>();
            let mut occ = i32x16::splat(simd, 0);
            for group in full { occ |= i32x16::from_slice(simd, group.as_flattened()); }
            if (occ & flags).simd_ne(i32x16::splat(simd, 0)).any_true() { return true; }
            let (small, end) = tail.as_chunks::<2>();
            let mut small_flags = i32x4::splat(simd, 0);
            for pair in small { small_flags |= i32x4::from_slice(simd, pair.as_flattened()); }
            (small_flags[1] | end.first().map_or(0, |p| p[1])) & bit != 0
        }};
        if !cells.chunks(2 * width).any(|p| occupied(&p[..width])) { return; }
        for col in (0..width).step_by(16) {
            if height == 1 && width - col <= 2 {
                if let Some(pair) = cells[col..].first_chunk_mut::<2>() {
                    use fearless_simd::i32x4;
                    let v = i32x4::from_slice(simd, pair.as_flattened());
                    let select = -((pair[0][1] >> 16) & 1);
                    let mask = i32x4::load_array(simd, [0, 0, select, select]);
                    let copied = v.slide::<2>(v) & i32x4::load_array(simd, [-1, -1, -1, PROJECTED_VALID | 0xffff]);
                    (v ^ ((v ^ copied) & mask)).store_slice(pair.as_flattened_mut());
                }
                break;
            }
            let load_anchors = { #[inline(always)] |row: &[ProjectedTemporalMotionCell]| {
                if row.is_empty() {
                    let z = u64x8::splat(simd, 0);
                    return (z, z, splat(0), splat(0), 0, splat(0));
                }
                let (anchors, right) = read(&row[col..]);
                let (mv, head) = unpack(anchors);
                let scale = if (head & PROJECTED_VALID).simd_ne(splat(0)).any_true() { inverse(head) } else { splat(0) };
                let mask = (scale << 15).simd_lt(splat(0)).to_bitmask();
                (anchors, right, mv, head, mask, scale)
            }};
            let mut last = load_anchors(&cells[..width]);
            let mut rest = &mut cells[..];
            for y in (0..height).step_by(2) {
                let split = (2 * width).min(rest.len());
                let (pair, below) = core::mem::take(&mut rest).split_at_mut(split);
                let (row, next_row) = pair.split_at_mut(width);
                let (anchors, right, mv, head, bits, scale) = last;
                let down = below.get(..width).unwrap_or_default();
                last = load_anchors(down);
                rest = below;
                if bits == 0 { continue; }
                let active = scale >> 16;
                let (_, _, dm, _, lower_bits, dh) = last;
                let down = if within(y) { rest.get(..width).unwrap_or_default() } else { &[] };
                let local = if down.is_empty() { 0 } else { lower_bits };
                let right_edge = unit > 16 || bits & (bits >> 1) != 0;
                let down_edge = bits & local != 0;
                let diag_edge = !down.is_empty() && (unit > 16 || bits & (local >> 1) != 0);
                if !(right_edge || down_edge || diag_edge) {
                    use fearless_simd::i32x4;
                    let mut pending = bits;
                    while pending != 0 {
                        let x = col + 2 * pending.trailing_zeros() as usize;
                        pending &= pending - 1;
                        let [v, h] = row[x];
                        let valid = h & (PROJECTED_VALID | 0xffff);
                        if let Some(pair) = row[x..].first_chunk_mut::<2>() {
                            i32x4::load_array(simd, [v, h, v, valid]).store_slice(pair.as_flattened_mut());
                        }
                        if !next_row.is_empty() {
                            let dst = &mut next_row[x..];
                            if let Some(pair) = dst.first_chunk_mut::<2>() {
                                i32x4::load_array(simd, [v, valid, v, valid]).store_slice(pair.as_flattened_mut());
                            } else {
                                dst[0] = [v, valid];
                            }
                        }
                    }
                    continue;
                }
                let num = signed_low(head).max(splat(-MAX_FRAME_DISTANCE)).min(splat(MAX_FRAME_DISTANCE));
                let shift = { #[inline(always)] |m: i32x8<S>, h: i32x8<S>, row: &[ProjectedTemporalMotionCell]| {
                    let [v, r] = if unit > 16 && within(col + 14) {
                        row.get(col + 16).copied().unwrap_or_default()
                    } else { [0; 2] };
                    let r = if r & PROJECTED_VALID == 0 { 0 } else {
                        let d = i32::from(r as i16).clamp(0, MAX_FRAME_DISTANCE);
                        PROJECTED_VALID | DIV_MULT[d as usize]
                    };
                    (m.slide::<1>(splat(v)), across.select(h.slide::<1>(splat(r)), splat(0)))
                }};
                let project = { #[inline(always)] |(m, h): (i32x8<S>, i32x8<S>)| {
                    let valid = h >> 16;
                    let factor = num * (h & 0xffff);
                    let sc = { #[inline(always)] |v: i32x8<S>| round2_signed(v * factor, 14) };
                    let projected = simd.saturating_narrow_i32x8(sc(signed_low(m)), sc(m >> 16)).max(-limit).min(limit);
                    let (a, b) = projected.split();
                    let (x, y) = a.interleave(b);
                    (simd.combine_i16x8(x, y), valid)
                }};
                let zero = (i16x16::splat(simd, 0), splat(0));
                let (right_mv, rn) = if right_edge { project(shift(mv, scale, row)) } else { zero };
                let mask = pack(-active, -active);
                let merge = { #[inline(always)] |old: u64x8<S>, value: u64x8<S>| old ^ ((old ^ value) & mask) };
                let pair = { #[inline(always)] |delta: i16x16<S>, n: i32x8<S>| {
                    let sum = mv.bitcast::<i16x16<S>>() + delta;
                    let rounded = (sum + (sum >> 15) + 1) >> 1;
                    let v = n.simd_eq(splat(0)).select(mv, rounded.bitcast::<i32x8<S>>());
                    pack(v, head & (PROJECTED_VALID | 0xffff))
                }};
                let end = (col + 16).min(width);
                let horizontal = pair(right_mv, rn);
                write(&mut row[col..end], anchors, merge(right, horizontal));
                if next_row.is_empty() { continue; }
                let (old_down, old_diag) = read(&next_row[col..end]);
                if !(down_edge || diag_edge) {
                    let center = pack(mv, head & (PROJECTED_VALID | 0xffff));
                    write(&mut next_row[col..end], merge(old_down, center), merge(old_diag, horizontal));
                    continue;
                }
                let (down_mv, dn) = if down_edge { project((dm, dh)) } else { zero };
                let (diag_mv, cn) = if diag_edge { project(shift(dm, dh, down)) } else { zero };
                let fill = { #[inline(always)] |w: i32x8<S>, old: u64x8<S>| {
                    let sum = mv.bitcast::<i16x16<S>>() + right_mv + down_mv + diag_mv;
                    let (x, y) = w.interleave(w);
                    let weights = simd.saturating_narrow_i32x8(x, y);
                    let (a, b) = simd.widening_mul_i16x16(sum, weights);
                    let result = simd.saturating_narrow_i32x8(round2_signed(a, 8), round2_signed(b, 8));
                    let value = pack(result.bitcast::<i32x8<S>>(), head & (PROJECTED_VALID | 0xffff));
                    merge(old, value)
                }};
                let n = rn + dn + cn;
                let w = n.simd_eq(splat(3)).select(splat(64), n.simd_eq(splat(2)).select(splat(85), splat(256) - (n << 7)));
                write(&mut next_row[col..end], merge(old_down, pair(down_mv, dn)), fill(w, old_diag));
            }
        }
    };


    pub(super) fn prepare_tip_field(backend: splot_core::simd::SimdBackend, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, step: usize, unit: usize, holes: bool) -> crate::Result<()> => {
        #[cfg(target_arch = "x86_64")]
        if use_tip_rows(step, unit, field.width8) && let Some(wide) = backend.avx512_token() {
            return prepare_tip_rows(wide, field, references, unit, holes);
        }

        #[cfg(target_arch = "x86_64")]
        if step == 2 && let Some(wide) = backend.avx512_token() {
            return prepare_tip_units::<_, 1, 2>(wide, backend, field, references, unit, holes);
        }
        splot_core::with_simd!(backend, simd => match step {
            1 if unit <= 8 => prepare_tip_units::<_, 1, 1>(simd, backend, field, references, unit, holes),
            1 => prepare_tip_units::<_, 2, 1>(simd, backend, field, references, unit, holes),
            2 => prepare_tip_units::<_, 1, 2>(simd, backend, field, references, unit, holes),
            _ => Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()),
        })
    };

    #[inline(always)]
    fn copy_partial_cells(dst: &mut [ProjectedTemporalMotionCell], src: &[ProjectedTemporalMotionCell]) => {
        macro_rules! copy_lengths {
            ($($n:literal),*) => { match src.len() {
                $($n => dst[..$n].copy_from_slice(&src[..$n]),)* // splot-copy-ok: partial SIMD motion rows
                _ => {}
            }};
        }
        copy_lengths!(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
    };

    #[cfg(target_arch = "x86_64")]
    fn use_tip_rows(step: usize, unit: usize, width: usize) -> bool =>
        step == 1 && (unit == 16 || (unit == 8 && width > 8));

    /// Processes one 16-cell unit or two independent 8-cell units per vector.
    /// The next swept row resolves the holes above it. A second delayed row
    /// provides the lower neighbor for the five-point average in § 7.10.4.
    #[cfg(target_arch = "x86_64")]
    #[inline(never)]
    fn prepare_tip_rows[S: Simd](simd: S, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, unit: usize, holes: bool) -> crate::Result<()> => simd.vectorize(#[inline(always)] || {
        use fearless_simd::f32x16;
        let (width, height) = (field.width8, field.height8);
        if width.checked_mul(height) != Some(field.cells.len()) { return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into()); }
        let splat = |v| i32x16::splat(simd, v);
        let zero = splat(0);
        let limit = splat(REFMVS_LIMIT);
        let cap = splat((REFMVS_LIMIT + 1) << 14);
        let num = splat(references.ref_offset.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE));
        let held = splat(references.ref_offset & 0xffff);
        let index = i32x16::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]);
        let lane = index & (unit as i32 - 1);
        let start = lane.simd_eq(zero);
        let end = lane.simd_eq(splat(unit as i32 - 1));
        let left = { #[inline(always)] |p: i32x16<S>| start.select(zero, zero.slide::<15>(p)) };
        let right = { #[inline(always)] |p: i32x16<S>| end.select(zero, p.slide::<1>(zero)) };
        let pick = { #[inline(always)] |v: i32x16<S>, b: i32x16<S>| v.simd_ne(zero).select(v, b) };
        let round = { #[inline(always)] |v: i32x16<S>, n: u32| (v + (1 << (n - 1)) + (v >> 31)) >> n };
        let empty = if holes { zero } else { held };
        let project = { #[inline(always)] |cells: &[ProjectedTemporalMotionCell]| {
            let mut padded = [[0; 2]; 16];
            let row = if let Some(full) = cells.first_chunk::<16>() { full } else {
                copy_partial_cells(&mut padded, cells);
                &padded
            };
            let a = row.as_flattened();
            let (mv, head) = i32x16::from_slice(simd, &a[..16]).deinterleave(i32x16::from_slice(simd, &a[16..]));
            let valid = head >> 16;
            let den = ((head << 16) >> 16).max(zero).min(splat(MAX_FRAME_DISTANCE));
            let div = den.simd_eq(zero).select(zero, (f32x16::splat(simd, 16_384.0) / den.to_float::<f32x16<S>>()).to_int::<i32x16<S>>());
            let scale = { #[inline(always)] |v: i32x16<S>| {
                let q = (v * div).max(-cap).min(cap);
                round(q * num, 14).max(-limit).min(limit) & -valid
            }};
            [valid, scale((mv << 16) >> 16), scale(mv >> 16)]
        }};
        let write = { #[inline(always)] |dst: &mut [ProjectedTemporalMotionCell], [v, r, c]: [i32x16<S>; 3]| {
            let head = v.simd_eq(zero).select(empty, held | PROJECTED_VALID);
            let (a, b) = ((r & 0xffff) | (c << 16)).interleave(head);
            let mut partial = [[0; 2]; 16];
            let row = if dst.len() == 16 { dst.as_flattened_mut() } else { partial.as_flattened_mut() };
            a.store_slice(&mut row[..16]);
            b.store_slice(&mut row[16..]);
            if dst.len() != 16 {
                let n = dst.len();
                copy_partial_cells(dst, &partial[..n]);
            }
        }};
        for by in (0..height).step_by(unit) {
            let rows = (height - by).min(unit);
            for bx in (0..width).step_by(16) {
                let cols = (width - bx).min(16);
                let inside = index.simd_lt(splat(cols as i32));
                let (mut swept_above, mut held_above) = (zero, zero);
                let (mut above, mut here) = ([zero; 3], [zero; 3]);
                for y in 0..rows + 2 * usize::from(holes) {
                    let swept = if y < rows {
                        let at = (by + y) * width + bx;
                        let cells = &mut field.cells[at..at + cols];
                        let [valid, row, col] = project(cells);
                        if !holes { write(cells, [valid, row, col]); continue; }
                        let input = (row << 20) | ((col & 0xfff) << 8) | valid;
                        if valid.simd_ne(zero).all_true() { (input, input) } else {
                            let own = pick(input, swept_above);
                            let mut swept = own;
                            if (own.simd_eq(zero) & inside).any_true() {
                                swept = pick(swept, left(swept));
                                swept = pick(swept, lane.simd_lt(splat(2)).select(zero, zero.slide::<14>(swept)));
                                swept = pick(swept, lane.simd_lt(splat(4)).select(zero, zero.slide::<12>(swept)));
                                if unit == 16 { swept = pick(swept, zero.slide::<8>(swept)); }
                                swept = inside.select(swept, zero);
                            }
                            (swept, pick(swept, right(own)))
                        }
                    } else { (zero, zero) };
                    let complete = if y == 0 { zero } else { pick(held_above, swept.0) };
                    (swept_above, held_above) = swept;
                    let below = [complete & 1, complete >> 20, (complete << 12) >> 20];
                    if y >= 2 {
                        let cross = { #[inline(always)] |i: usize| above[i] + here[i] + below[i] + left(here[i]) + right(here[i]) };
                        let count = cross(0);
                        let mut weight = splat(TIP_AVERAGE_WEIGHTS[5]);
                        for (i, &v) in TIP_AVERAGE_WEIGHTS.iter().enumerate().take(5).skip(1) {
                            weight = count.simd_eq(splat(i as i32)).select(splat(v), weight);
                        }
                        let at = (by + y - 2) * width + bx;
                        write(&mut field.cells[at..at + cols], [count, round(cross(1) * weight, 16), round(cross(2) * weight, 16)]);
                    }
                    (above, here) = (here, below);
                }
            }
        }
        Ok(())
    });

    #[inline(never)]
    fn prepare_tip_units[S: Simd, const C: usize, const STEP: usize](simd: S, backend: splot_core::simd::SimdBackend, field: &mut ProjectedTemporalMotionField, references: TipReferencePair, unit: usize, fill_holes: bool) -> crate::Result<()> => simd.vectorize(#[inline(always)] || {
        let (width8, height8) = (field.width8, field.height8);
        if unit == 0 || !unit.is_multiple_of(STEP) || unit > 8 * C * STEP || 8 * C > MAX_TIP_UNIT8 || width8.checked_mul(height8) != Some(field.cells.len()) {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let (num, held, splat) = (references.ref_offset.clamp(-MAX_FRAME_DISTANCE, MAX_FRAME_DISTANCE), references.ref_offset & 0xffff, |v: i32| i32x8::splat(simd, v));
        let limit = splat(REFMVS_LIMIT);
        let cap = splat((REFMVS_LIMIT + 1) << 14);
        let offset = i32::from(held as i16);
        let pair = (super::clamped_tmvp_factor(offset, offset), held, fill_holes);
        let get = { #[inline(always)] |words: &[i32], at: usize| words.get(at..).and_then(<[i32]>::first_chunk::<8>).map_or(splat(0), |l| i32x8::from_slice(simd, l)) };
        let put = { #[inline(always)] |words: &mut [i32], at: usize, v: i32x8<S>| if let Some(s) = words.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<8>) { v.store_array(s); } };
        let load = |plane: &[i32], at: usize| -> TipRow<S, C> { splot_core::simd::lanes_from_fn(#[inline(always)] |c| get(plane, at + 8 * c)) };
        let mut padded = [ProjectedTemporalMotionCell::default(); MAX_TIP_UNIT8];
        let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
        for by in (0..height8).step_by(unit) {
            let urows = (height8 - by).min(unit);
            for bx in (0..width8).step_by(unit) {
                let ucols = (width8 - bx).min(unit);
                let full = ucols == 8 * C * STEP;
                let (rows, cols, mut counts) = (urows.div_ceil(STEP), ucols.div_ceil(STEP), [splat(0); C]);
                for y in 0..rows {
                    let start = (by + y * STEP) * width8 + bx;
                    let mut cells = &field.cells[start..start + ucols];
                    if !full {
                        padded.fill([0; 2]);
                        padded[..ucols].copy_from_slice(cells); // splot-copy-ok: stage the partial TIP row for SIMD loads
                        cells = &padded;
                    }
                    let (words, at) = (cells.as_flattened(), (y + 1) * TIP_GRID + 1);
                    for (c, count) in counts.iter_mut().enumerate() {
                        let (lo, hi) = if STEP == 2 {
                            let load8 = { #[inline(always)] |at: usize| i32x16::from_slice(simd, &words[at..at + 16]).bitcast::<u64x8<S>>() };
                            load8(0).deinterleave(load8(16)).0.bitcast::<i32x16<S>>().split()
                        } else { (get(words, 16 * c), get(words, 16 * c + 8)) };
                        let (mv, head) = lo.deinterleave(hi);
                        let valid = head >> 16;
                        let den = ((head << 16) >> 16).max(splat(0)).min(splat(MAX_FRAME_DISTANCE));
                        let div = den.simd_eq(splat(0)).select(splat(0), (f32x8::splat(simd, 16_384.0) / den.to_float::<f32x8<S>>()).to_int::<i32x8<S>>());
                        let scale = {
                            #[inline(always)]
                            |mv: i32x8<S>| {
                                let q14 = (mv * div).max(-cap).min(cap);
                                round2_signed(q14 * splat(num), 14).max(-limit).min(limit) & -valid
                            }
                        };
                        *count += valid;
                        for (p, v) in planes.iter_mut().zip([valid, scale((mv << 16) >> 16), scale(mv >> 16)]) { put(p, at + 8 * c, v); }
                    }
                }
                let below = (rows + 1) * TIP_GRID + 1;
                for p in &mut planes { p[below..below + 8 * C].fill(0); }
                let valid_count = counts.into_iter().fold(splat(0), |a, b| a + b).reduce_sum();
                if valid_count == 0 {
                    let empty = if fill_holes { [0; 2] } else { [0, held] };
                    for y in 0..urows {
                        let cells = &mut field.cells[(by + y) * width8 + bx..(by + y) * width8 + bx + ucols];
                        if STEP == 2 && !fill_holes && y.is_multiple_of(STEP) {
                            let (pairs, last) = cells.as_chunks_mut::<2>();
                            pairs.fill([empty, [0; 2]]);
                            last.fill(empty);
                        } else { cells.fill(if STEP == 1 { empty } else { [0; 2] }); }
                    }
                    continue;
                }
                if fill_holes && valid_count != (rows * cols) as i32 && !splot_recon::tip_v4::fill_tip_holes_v4(backend, &mut planes, rows, cols) { fill_tip_holes(simd, &mut planes, rows, cols); }
                let mut previous = [splat(0); 3];
                let lane = i32x8::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7]);
                for y in 0..rows + usize::from(STEP == 2) {
                    let at = (y + 1) * TIP_GRID + 1;
                    let [valid, mv_row, mv_col] = if y == rows {
                        [[splat(0); C]; 3]
                    } else if fill_holes {
                        let cross = {
                            #[inline(always)]
                            |p: &[i32]| -> TipRow<S, C> {
                                splot_core::simd::lanes_from_fn(#[inline(always)] |c| {
                                    let x = at + 8 * c;
                                    get(p, x) + get(p, x - TIP_GRID) + get(p, x - 1) + get(p, x + TIP_GRID) + get(p, x + 1)
                                })
                            }
                        };
                        let count = cross(&planes[0]);
                        let weight: TipRow<S, C> = splot_core::simd::lanes_from_fn(#[inline(always)] |c| {
                            let mut w = splat(0);
                            for (i, &v) in TIP_AVERAGE_WEIGHTS.iter().enumerate().skip(1) {
                                w = count[c].simd_eq(splat(i as i32)).select(splat(v), w);
                            }
                            w
                        });
                        let avg = |p: &[i32]| -> TipRow<S, C> {
                            let s = cross(p);
                            splot_core::simd::lanes_from_fn(#[inline(always)] |i| round2_signed(s[i] * weight[i], 16))
                        };
                        [count, avg(&planes[1]), avg(&planes[2])]
                    } else { [load(&planes[0], at), load(&planes[1], at), load(&planes[2], at)] };
                    if STEP == 2 {
                        let m = valid[0].simd_ne(splat(0)) & lane.simd_lt(splat(cols as i32));
                        let current = [m.select(splat(1), splat(0)), m.select(mv_row[0], splat(0)), m.select(mv_col[0], splat(0))];
                        if y > 0 {
                            let out = (by + 2 * y - 2) * width8 + bx;
                            let len = if 2 * y <= urows { width8 + ucols } else { ucols };
                            store_tip_pair(simd, &mut field.cells[out..out + len], (width8, ucols), previous, current, pair);
                        }
                        previous = current;
                        continue;
                    }
                    let start = (by + y) * width8 + bx;
                    let cells = &mut field.cells[start..start + ucols];
                    let words = if full { cells.as_flattened_mut() } else { padded.as_flattened_mut() };
                    for c in 0..C {
                        let head = valid[c].simd_eq(splat(0)).select(splat(if fill_holes { 0 } else { held }), splat(held | PROJECTED_VALID));
                        let (low, high) = ((mv_row[c] & 0xffff) | (mv_col[c] << 16)).interleave(head);
                        put(words, 16 * c, low);
                        put(words, 16 * c + 8, high);
                    }
                    if !full {
                        cells.copy_from_slice(&padded[..ucols]); // splot-copy-ok: publish a partial SIMD motion row
                    }
                }
            }
        }
        Ok(())
    });

    /// § 7.10.5 keeps the previous sampled row until its lower neighbors are known.
    /// Both offsets equal the TIP pair offset. The projection factor is in 0..=16384,
    /// so reprojecting a clipped component cannot increase its magnitude.
    #[inline(always)]
    fn store_tip_pair[S: Simd](
        simd: S, cells: &mut [ProjectedTemporalMotionCell], (width, cols): (usize, usize),
        [valid, row, col]: [i32x8<S>; 3], [below, below_row, below_col]: [i32x8<S>; 3], (factor, held, holes): (i32, i32, bool),
    ) => {
        let splat = |value| i32x8::splat(simd, value);
        let zero = splat(0);
        let project = { #[inline(always)] |v: i32x8<S>| if factor == 16_384 { v } else { round2_signed(v * splat(factor), 14) } };
        let shift = { #[inline(always)] |v: i32x8<S>| v.slide::<1>(zero) };
        let (rr, rc, rn) = (shift(project(row)), shift(project(col)), shift(valid));
        let (dr, dc, dn) = (project(below_row), project(below_col), below);
        let neighbors = rn + dn + shift(dn);
        let weight = neighbors.simd_eq(splat(3)).select(splat(64), neighbors.simd_eq(splat(2)).select(splat(85), splat(256) - (neighbors << 7)));
        let head = splat(held | PROJECTED_VALID);
        let pack = { #[inline(always)] |r: i32x8<S>, c: i32x8<S>, h: i32x8<S>| {
            let (lo, hi) = ((r & 0xffff) | (c << 16)).interleave(h);
            simd.combine_i32x8(lo, hi).bitcast::<u64x8<S>>()
        } };
        let gap = { #[inline(always)] |a: i32x8<S>, b: i32x8<S>, w: i32x8<S>| {
            let mask = -valid;
            pack(round2_signed((row + a) * w, 8) & mask, round2_signed((col + b) * w, 8) & mask, head & mask)
        } };
        let store = { #[inline(always)] |out: &mut [ProjectedTemporalMotionCell], even: u64x8<S>, odd: u64x8<S>| {
            let (first, last) = even.interleave(odd);
            let mut padded = [[0; 2]; MAX_TIP_UNIT8];
            let dst = if cols == MAX_TIP_UNIT8 { out.as_flattened_mut() } else { padded.as_flattened_mut() };
            first.bitcast::<i32x16<S>>().store_slice(&mut dst[..16]);
            last.bitcast::<i32x16<S>>().store_slice(&mut dst[16..]);
            if cols != MAX_TIP_UNIT8 {
                out.copy_from_slice(&padded[..cols]); // splot-copy-ok: publish a short TIP pair row
            }
        } };
        let anchor_head = valid.simd_ne(zero).select(head, splat(if holes { 0 } else { held }));
        store(&mut cells[..cols], pack(row, col, anchor_head), gap(rr, rc, splat(256) - (rn << 7)));
        if cells.len() > width {
            store(&mut cells[width..], gap(dr, dc, splat(256) - (dn << 7)), gap(rr + dr + shift(dr), rc + dc + shift(dc), weight));
        }
    };

    #[inline(always)]
    fn round2_signed[S: Simd](value: i32x8<S>, shift: u32) -> i32x8<S> => (value + (1 << (shift - 1)) + (value >> 31)) >> shift;

    fn fill_tip_holes[S: Simd](simd: S, planes: &mut TipPlanes, rows: usize, cols: usize) => splot_core::in_scope!(simd, {
        let zero = i32x16::splat(simd, 0);
        let inside = i32x16::load_array(simd, core::array::from_fn(|l| l as i32)).simd_lt(i32x16::splat(simd, cols as i32));
        let pick = { #[inline(always)] |a: i32x16<S>, b: i32x16<S>| a.simd_ne(zero).select(a, b) };
        let load = {
            #[inline(always)]
            |planes: &TipPlanes, at: usize| {
                let lanes = { #[inline(always)] |p: &[i32; TIP_GRID * TIP_GRID]| p.get(at..).and_then(<[i32]>::first_chunk::<MAX_TIP_UNIT8>).map_or(zero, |l| i32x16::from_slice(simd, l)) };
                let [v, r, c] = [lanes(&planes[0]), lanes(&planes[1]), lanes(&planes[2])];
                (r << 20) | ((c & 0xfff) << 8) | v
            }
        };
        let (mut swept_above, mut held_above) = (zero, zero);
        for row in 1..=rows {
            let at = row * TIP_GRID + 1;
            let own = pick(load(planes, at), swept_above);
            let mut swept = own;
            if (own.simd_eq(zero) & inside).any_true() {
                swept = pick(swept, zero.slide::<15>(swept));
                swept = pick(swept, zero.slide::<14>(swept));
                swept = pick(swept, zero.slide::<12>(swept));
                swept = inside.select(pick(swept, zero.slide::<8>(swept)), zero);
            }
            let held = pick(swept, own.slide::<1>(zero));
            if row > 1 { store_tip_lanes(planes, at - TIP_GRID, pick(held_above, swept)); }
            (swept_above, held_above) = (swept, held);
        }
        store_tip_lanes(planes, rows * TIP_GRID + 1, held_above);
    });

    #[inline(always)]
    fn store_tip_lanes[S: Simd](planes: &mut TipPlanes, at: usize, packed: i32x16<S>) => {
        for (p, v) in planes.iter_mut().zip([packed & 1, packed >> 20, (packed << 12) >> 20]) {
            if let Some(s) = p.get_mut(at..).and_then(<[i32]>::first_chunk_mut::<MAX_TIP_UNIT8>) { v.store_array(s); }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::super::{MotionVector, tests::projected_cell};
    use super::*;

    /// The raster pass of § 7.10.3 as written, one sample at a time.
    pub(super) fn fill_tip_holes_scalar(planes: &mut TipPlanes, rows: usize, cols: usize) {
        for row in 1..=rows {
            for col in 1..=cols {
                let index = row * TIP_GRID + col;
                let source = planes.each_ref().map(|plane| plane[index]);
                let mut fill = |destination: usize| {
                    if planes[0][destination] == 0 {
                        for (plane, value) in planes.iter_mut().zip(source) {
                            plane[destination] = value;
                        }
                    }
                };
                if row > 1 {
                    fill(index - TIP_GRID);
                }
                if col > 1 {
                    fill(index - 1);
                }
                if row < rows {
                    fill(index + TIP_GRID);
                }
                if col < cols {
                    fill(index + 1);
                }
            }
        }
    }

    #[test]
    fn vector_hole_fill_matches_the_raster_pass_on_random_masks() {
        let mut state = 0x9e37_79b9u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state >> 8
        };
        for case in 0..4000 {
            let rows = 1 + next() as usize % MAX_TIP_UNIT8;
            let cols = 1 + next() as usize % MAX_TIP_UNIT8;
            let density = [1, 2, 8, 30, 60][case % 5];
            let mut planes: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
            for row in 1..=rows {
                for col in 1..=cols {
                    if (next() % 64) < density {
                        let at = row * TIP_GRID + col;
                        planes[0][at] = 1;
                        planes[1][at] = next() as i32 % 4095 - 2047;
                        planes[2][at] = [-2047, 2047, 0, 5][case % 4];
                    }
                }
            }
            let mut want = planes;
            fill_tip_holes_scalar(&mut want, rows, cols);
            crate::baseline_simd!(simd => fill_tip_holes(simd, &mut planes, rows, cols));
            assert!(planes == want, "case {case}: {rows}x{cols}");
        }
    }
    /// Lane scaling of every `i16` vector against the scalar § 7.9.2
    /// projection, clamped to `REFMVS_LIMIT`.
    #[test]
    fn tip_scaling_matches_the_scalar_projection_for_every_vector() {
        let mut state = 0x2545_f491u32;
        let next = |state: &mut u32| {
            *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *state >> 8
        };
        let extremes = [i16::MIN, i16::MAX, -2048, 2048, 2047, -2047, 0, 1, -1];
        let component = |state: &mut u32| match next(state) % 3 {
            0 => extremes[next(state) as usize % extremes.len()],
            1 => (next(state) % 65_536) as u16 as i16,
            _ => (next(state) % 4097) as i16 - 2048,
        };
        for case in 0..400 {
            let ref_offset = next(&mut state) as i32 % 81 - 40;
            let references = TipReferencePair {
                past_ref: 0,
                future_ref: 1,
                past_offset: 0,
                future_offset: 0,
                ref_offset,
            };
            let (cells, packed): (Vec<_>, Vec<_>) = (0..64)
                .map(|_| {
                    let valid = next(&mut state) % 4 != 0;
                    let offset = (next(&mut state) % 40) as i32 - 4;
                    let [row, col] = [(); 2].map(|()| i32::from(component(&mut state)));
                    let mv = MotionVector { row, col };
                    ((valid, mv, offset), projected_cell(valid, mv, offset))
                })
                .unzip();
            let mut field = ProjectedTemporalMotionField {
                width8: 8,
                height8: 8,
                cells: packed,
            };
            let prepared = crate::baseline_simd!(simd => prepare_tip_units::<_, 1, 1>(
                simd, crate::test_support::test_backend(), &mut field, references, 8, false,
            ));
            assert!(prepared.is_ok(), "case {case}: {prepared:?}");
            for (i, (&got, &(valid, mv, offset))) in field.cells.iter().zip(&cells).enumerate() {
                let [row, col] = if valid {
                    let mv = super::super::project_tmvp_mv(mv, ref_offset, offset);
                    [mv.row, mv.col].map(|value| value.clamp(-REFMVS_LIMIT, REFMVS_LIMIT))
                } else {
                    [0, 0]
                };
                let want = projected_cell(valid, MotionVector { row, col }, ref_offset);
                assert_eq!(got, want, "case {case} cell {i} {mv:?} {offset}");
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_holes() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let mut seed: TipPlanes = [[0; TIP_GRID * TIP_GRID]; 3];
    for y in 1..=MAX_TIP_UNIT8 {
        for x in 1..=MAX_TIP_UNIT8 {
            let at = y * TIP_GRID + x;
            if at.is_multiple_of(5) {
                seed[0][at] = 1;
                seed[1][at] = 23;
                seed[2][at] = -77;
            }
        }
    }
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let id = format!("tip.fill-holes.{}", backend.kind());
    for reset in [false, true] {
        let label = if reset {
            "tip/hole-fill-reset-only"
        } else {
            "tip/hole-fill-with-reset"
        };
        let descriptor = format!(
            r#"{{"version":1,"operation":"tip.fill-holes","reset_only":{reset},"shape":[16,16],"stride":{TIP_GRID},"sample_type":"i32","samples_per_call":256,"parity":true}}"#
        );
        let fixture = Fixture {
            workload_id: label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(seed.iter().flatten().flat_map(|x| x.to_le_bytes())),
            implementation: if reset { "copy-only" } else { &id },
            source: if reset {
                KernelSource::Control
            } else {
                KernelSource::Composite
            },
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: false,
        };
        let mut field = [[i32::MIN; TIP_GRID * TIP_GRID]; 3];
        let check = |got: &TipPlanes, ()| {
            let mut expected = seed;
            if !reset {
                tests::fill_tip_holes_scalar(&mut expected, MAX_TIP_UNIT8, MAX_TIP_UNIT8);
            }
            assert_eq!(got, &expected, "{label}");
        };
        splot_core::with_simd!(backend, simd => {
            checked_case(label, &fixture, &mut field, |field| {
                *field = *black_box(&seed);
                if !reset {
                    fill_tip_holes(simd, field, MAX_TIP_UNIT8, MAX_TIP_UNIT8);
                }
            }, check);
        });
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_prepare() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let (policy, backend) = crate::kernel_backend::policy_and_backend();
    let references = TipReferencePair {
        past_ref: 0,
        future_ref: 1,
        past_offset: -2,
        future_offset: 2,
        ref_offset: 4,
    };
    for (width, height, suffix) in [(16, 16, ""), (13, 9, "/partial")] {
        let cells = (0..(width * height) as i16).map(|i| {
            let mv = [13, 19].map(|scale| (i * scale) % 512 - 256);
            (i % 5 != 0, 1 + i % 12, mv)
        });
        let digest = fingerprint(cells.clone().flat_map(|(valid, offset, mv)| {
            [u8::from(valid)]
                .into_iter()
                .chain(offset.to_le_bytes())
                .chain(mv.into_iter().flat_map(i16::to_le_bytes))
        }));
        let seed = ProjectedTemporalMotionField {
            width8: width,
            height8: height,
            cells: cells
                .map(|(valid, offset, mv)| {
                    let [row, col] = mv.map(i32::from);
                    let mv = super::MotionVector { row, col };
                    super::tests::projected_cell(valid, mv, offset.into())
                })
                .collect(),
        };
        for (step, unit) in [(1, 8), (1, 16), (2, 16)] {
            for holes in [false, true] {
                for reset in [false, true] {
                    if reset && (holes || step != 1 || unit != 8) {
                        continue;
                    }
                    let label = if reset {
                        format!("tip/prepare-reset-only/{width}x{height}")
                    } else {
                        format!(
                            "tip/prepare-with-reset/step{step}/unit{unit}/holes={holes}{suffix}"
                        )
                    };
                    #[cfg(target_arch = "x86_64")]
                    let wide_rows = (step == 2 || use_tip_rows(step, unit, width))
                        && backend.avx512_token().is_some();
                    #[cfg(not(target_arch = "x86_64"))]
                    let wide_rows = false;
                    let ran = if holes || wide_rows {
                        backend
                    } else {
                        backend.without_avx512()
                    };
                    let route = format!("tip.prepare.step{step}.unit{unit}.{}", ran.kind());
                    let descriptor = format!(
                        r#"{{"version":1,"operation":"tip.prepare","shape":[{width},{height}],"step":{step},"unit":{unit},"holes":{holes},"reset_only":{reset},"ref_offset":4,"samples_per_call":{},"parity":true}}"#,
                        width * height
                    );
                    let fixture = Fixture {
                        workload_id: &label,
                        descriptor: &descriptor,
                        input_fingerprint: digest,
                        implementation: if reset { "copy-only" } else { &route },
                        source: if reset {
                            KernelSource::Control
                        } else {
                            KernelSource::Composite
                        },
                        requested_policy: policy.as_str(),
                        resolved_backend: backend.name(),
                        production_dispatch: !reset,
                    };
                    let mut field = seed.clone();
                    field.cells.fill(ProjectedTemporalMotionCell::default());
                    checked_case(
                        &label,
                        &fixture,
                        &mut field,
                        |f| {
                            f.cells.copy_from_slice(black_box(&seed.cells));
                            if !reset {
                                prepare_tip_field(backend, f, references, step, unit, holes)
                                    .unwrap();
                            }
                        },
                        |got, ()| {
                            let mut expected = seed.clone();
                            if !reset {
                                super::tests::reference_prepare_tip_field(
                                    &mut expected,
                                    references,
                                    step,
                                    unit,
                                    holes,
                                );
                            }
                            assert_eq!(got, &expected, "{label}");
                        },
                    );
                }
            }
        }
    }
}
