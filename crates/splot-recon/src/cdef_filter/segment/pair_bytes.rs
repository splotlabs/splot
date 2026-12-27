// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Byte windows of the 8-bit chroma pair segment.

use super::*;

pub(super) const PAIR_BYTE_BLOCK: usize = PAIR_ROWS * LUMA_BYTE_STRIDE;
const PAIR_BYTE_SPAN: usize = 2 * LUMA_BYTE_STRIDE + 32;
pub(super) const PAIR_PADDED_BYTES: usize = u8::MAX as usize + PAIR_BYTE_SPAN;
pub(super) const PAIR_BYTES_AREA: usize =
    (CDEF_SEGMENT_BLOCKS - 1) * PAIR_BYTE_BLOCK + PAIR_PADDED_BYTES;
const PAIR_BYTE_STARTS: CdefTapStarts = cdef_tap_starts(
    &cdef_tap_offsets(LUMA_BYTE_STRIDE as isize, 2),
    2 * LUMA_BYTE_STRIDE + 2 * TAP_REACH,
);

/// Zip the two planes into groups of four windows in the order 0, 2, 1, 3.
#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
pub(super) fn gather_pair_bytes_with<S: SimdToken>(
    simd: S,
    [u_samples, v_samples]: [&[u8]; 2],
    width: usize,
    stride: usize,
    bytes: &mut [u8; PAIR_BYTES_AREA],
    origin: (usize, usize),
) -> Option<[u16; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && PAIR_SPAN == 20) };
    let u_rows = reach_rows(u_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let v_rows = reach_rows(v_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let mut min = [u8x32::splat(simd, u8::MAX); 2];
    let mut max = [u8x32::splat(simd, 0); 2];
    let windows = |r: &[u8]| {
        let at = |i| u8x16::from_slice(simd, &r[i..i + 16]);
        simd.combine_u8x16(at(0), at(PAIR_SPAN - 16))
    };
    for row in 0..PAIR_ROWS {
        let start = row * stride;
        let (u_row, v_row) = (windows(&u_rows[start..]), windows(&v_rows[start..]));
        min = [min[0].min(u_row), min[1].min(v_row)];
        max = [max[0].max(u_row), max[1].max(v_row)];
        let ((a, b), (c, d)) = (simd.split_u8x32(u_row), simd.split_u8x32(v_row));
        let pairs = [a.zip_low(c), b.zip_low(d), a.zip_high(c), b.zip_high(d)];
        for (index, pair) in pairs.into_iter().enumerate() {
            let at = index * PAIR_BYTE_BLOCK + row * LUMA_BYTE_STRIDE;
            (pair ^ 0x80).store_slice(&mut bytes[at..at + 16]);
        }
    }
    let fold = {
        #[inline(always)]
        |u: u8x32<S>, v: u8x32<S>| {
            let (even, odd) = (u.zip_low(v), u.zip_high(v));
            let (first, last) = (even.zip_low(odd), even.zip_high(odd));
            let (lo, hi) = simd.split_u8x32(first.zip_low(last).max(first.zip_high(last)));
            let merged = lo.max(hi);
            merged.max(simd.slide_u8x16::<8>(merged, merged))
        }
    };
    let span = fold(max[0], max[1]) - !fold(!min[0], !min[1]);
    let [a, c, b, d, ..] = span.max(simd.slide_u8x16::<4>(span, span)).to_array();
    Some([a, b, c, d].map(u16::from))
}

#[inline(always)]
pub(super) fn filter_byte_pair<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    bytes: &[u8; PAIR_PADDED_BYTES],
    range: u16,
    plan: &CdefFilterPlan,
    fill_flat: [bool; 3],
    planes: [(&mut [u8], usize); 2],
) -> bool {
    const SPAN: usize = PAIR_BYTE_SPAN;
    const AREA: usize = PAIR_PADDED_BYTES;
    let [(u, u_stride), (v, v_stride)] = planes;
    if range == 0 {
        let value = |plane| u16::from(bytes[plane] ^ 0x80_u8);
        return (!fill_flat[1] || fill_rows(u, u_stride, 4, value(0)).is_some())
            && (!fill_flat[2] || fill_rows(v, v_stride, 4, value(1)).is_some());
    }
    if !plan.wide8 {
        return false;
    }
    let mut output = [0; CDEF_PAIR_OUTPUT];
    let inputs = (bytes, plan, &PAIR_BYTE_STARTS);
    macro_rules! run {
        ($mode:ident) => {
            cdef_by_families!(
                plan.filter,
                cdef_filter_rows_wide8::<S, Q, 4, 4, SPAN, AREA, $mode>(
                    simd,
                    quads,
                    inputs,
                    (&mut output, 8)
                ),
                None
            )
        };
    }
    let filtered = match plan.mode(i32::from(range)) {
        CDEF_LINEAR => run!(CDEF_LINEAR),
        CDEF_CLAMPED => run!(CDEF_CLAMPED),
        _ => run!(CDEF_GENERAL),
    };
    if filtered.is_none() {
        return false;
    }
    let (a, b) = simd.split_u8x32(u8x32::from_slice(simd, &output));
    let u_lanes = simd.unzip_low_u8x16(a, b).to_array();
    let v_lanes = simd.unzip_high_u8x16(a, b).to_array();
    store_quad(u_lanes, u, u_stride, Q::ROWS).is_some()
        && store_quad(v_lanes, v, v_stride, Q::ROWS).is_some()
}
