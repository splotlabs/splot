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

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
pub(super) fn gather_pair_bytes_with<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    [u_samples, v_samples]: [&[u8]; 2],
    width: usize,
    stride: usize,
    bytes: &mut [u8; PAIR_BYTES_AREA],
    origin: (usize, usize),
) -> Option<[u16; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && PAIR_SPAN == 20) };
    let u_rows = reach_rows(u_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let v_rows = reach_rows(v_samples, width, stride, origin, (PAIR_SPAN, PAIR_ROWS))?;
    let bias = u8x16::splat(simd, 0x80);
    let mut min = [[u8x16::splat(simd, u8::MAX); 2]; 2];
    let mut max = [[u8x16::splat(simd, 0); 2]; 2];
    for row in 0..PAIR_ROWS {
        let u_row = u_rows.get(row * stride..)?.first_chunk::<PAIR_SPAN>()?;
        let v_row = v_rows.get(row * stride..)?.first_chunk::<PAIR_SPAN>()?;
        for (half, start) in [0, PAIR_SPAN - 16].into_iter().enumerate() {
            let planes = [
                u8x16::from_slice(simd, &u_row[start..start + 16]),
                u8x16::from_slice(simd, &v_row[start..start + 16]),
            ];
            for plane in 0..2 {
                min[plane][half] = min[plane][half].min(planes[plane]);
                max[plane][half] = max[plane][half].max(planes[plane]);
            }
            let pairs = [
                simd.zip_low_u8x16(planes[0], planes[1]),
                simd.zip_high_u8x16(planes[0], planes[1]),
            ];
            for (index, pair) in pairs.into_iter().enumerate() {
                let at = (2 * index + half) * PAIR_BYTE_BLOCK + row * LUMA_BYTE_STRIDE;
                (pair ^ bias).store_slice(&mut bytes[at..at + 16]);
            }
        }
    }
    let chunks = |[head, tail]: [u8x16<S>; 2]| {
        let (first, second) = simd.split_u16x16(widen_u8(simd, head));
        [first, second, simd.split_u16x16(widen_u8(simd, tail)).1]
    };
    Some(pair_ranges(simd, reduce, min.map(chunks), max.map(chunks)))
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
