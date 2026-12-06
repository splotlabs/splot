// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Padded byte windows for the bytes-only luma segment.

use super::*;

pub(super) const LUMA_BYTE_STRIDE: usize = 16;
pub(super) const LUMA_BYTE_BLOCK: usize = 12 * LUMA_BYTE_STRIDE;
pub(super) const LUMA_BYTE_SPAN: usize = 6 * LUMA_BYTE_STRIDE + 32;
pub(super) const LUMA_PADDED_BYTES: usize = u8::MAX as usize + LUMA_BYTE_SPAN;
pub(super) const LUMA_BYTES_AREA: usize =
    (CDEF_SEGMENT_BLOCKS - 1) * LUMA_BYTE_BLOCK + LUMA_PADDED_BYTES;
pub(super) const LUMA_BYTE_STARTS: CdefTapStarts = cdef_tap_starts(
    &cdef_tap_offsets(LUMA_BYTE_STRIDE as isize, 1),
    2 * LUMA_BYTE_STRIDE + TAP_REACH,
);

pub(super) struct LumaBytesGather<'a> {
    pub(super) samples: &'a [u8],
    pub(super) width: usize,
    pub(super) stride: usize,
    pub(super) bytes: &'a mut [u8; LUMA_BYTES_AREA],
    pub(super) origin: (usize, usize),
}

impl SegmentGather<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> for LumaBytesGather<'_> {
    #[inline]
    fn run<S: SimdToken, R: LaneBounds<S>>(
        self,
        simd: S,
        reduce: R,
    ) -> Option<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> {
        gather_luma_bytes_with(
            simd,
            reduce,
            self.samples,
            self.width,
            self.stride,
            self.bytes,
            self.origin,
        )
    }
}

#[expect(clippy::inline_always, reason = "measured CDEF gather hot path")]
#[inline(always)]
fn gather_luma_bytes_with<S: SimdToken, R: LaneBounds<S>>(
    simd: S,
    reduce: R,
    samples: &[u8],
    width: usize,
    stride: usize,
    bytes: &mut [u8; LUMA_BYTES_AREA],
    origin: (usize, usize),
) -> Option<[[u16; 2]; CDEF_SEGMENT_BLOCKS]> {
    const { assert!(CDEF_SEGMENT_BLOCKS == 4 && CDEF_SEGMENT_STRIDE == 36) };
    let rows = reach_rows(samples, width, stride, origin, (CDEF_SEGMENT_STRIDE, 12))?;
    let bias = u8x32::splat(simd, 0x80);
    let mut min = [u8x32::splat(simd, u8::MAX); 2];
    let mut max = [u8x32::splat(simd, 0); 2];
    for row in 0..12 {
        let src = rows
            .get(row * stride..)?
            .first_chunk::<CDEF_SEGMENT_STRIDE>()?;
        let lanes = [
            u8x32::from_slice(simd, &src[..32]),
            u8x32::from_slice(simd, &src[4..36]),
        ];
        let (a, c) = simd.split_u8x32(lanes[0] ^ bias);
        let (_, tail) = simd.split_u8x32(lanes[1] ^ bias);
        let b = simd.slide_u8x16::<8>(a, c);
        let d = simd.slide_u8x16::<4>(tail, tail);
        for (block, window) in [a, b, c, d].into_iter().enumerate() {
            let at = block * LUMA_BYTE_BLOCK + row * LUMA_BYTE_STRIDE;
            window.store_slice(&mut bytes[at..at + LUMA_BYTE_STRIDE]);
        }
        for half in 0..2 {
            min[half] = min[half].min(lanes[half]);
            max[half] = max[half].max(lanes[half]);
        }
    }
    let chunks = |[head, tail]: [u8x32<S>; 2]| byte_eighths(simd, head, tail);
    Some(segment_bounds(simd, reduce, chunks(min), chunks(max)))
}

/// The § 7.18.2 luma direction inputs from bytes already offset by 128.
#[expect(clippy::inline_always, reason = "measured CDEF direction hot path")]
#[inline(always)]
pub(super) fn direction_byte_rows<S: SimdToken>(
    simd: S,
    bytes: &[u8; LUMA_PADDED_BYTES],
) -> [i16x8<S>; 8] {
    core::array::from_fn(|i| {
        let start = (i + TAP_REACH) * LUMA_BYTE_STRIDE + TAP_REACH;
        let lanes = u8x16::from_slice(simd, &bytes[start..start + 16]).bitcast::<i8x16<S>>();
        simd.widen_i8x16(lanes).0
    })
}

/// Copies the unfiltered 8x8 luma interior of a bytes-only segment block into `rows`.
#[inline(never)]
pub(super) fn copy_unfiltered_luma_bytes(
    bytes: &[u8; LUMA_PADDED_BYTES],
    rows: &mut [u8],
    stride: usize,
) -> bool {
    for row in 0..8 {
        let start = (row + TAP_REACH) * LUMA_BYTE_STRIDE + TAP_REACH;
        let (Some(src), Some(dst)) = (
            bytes.get(start..).and_then(<[u8]>::first_chunk::<8>),
            rows.get_mut(row * stride..)
                .and_then(<[u8]>::first_chunk_mut::<8>),
        ) else {
            return false;
        };
        *dst = (u64::from_ne_bytes(*src) ^ 0x8080_8080_8080_8080).to_ne_bytes();
    }
    true
}

/// The 32-lane kernel of [`luma_segment_with`] alone, for a block of a
/// bytes-only segment; `false` when the filter does not fit it.
#[inline(always)]
pub(super) fn luma_wide8_with<S: SimdToken, Q: QuadLanes<S>, T: crate::ReconSample>(
    simd: S,
    quads: Q,
    bytes: Option<&[u8; LUMA_PADDED_BYTES]>,
    range: i32,
    plan: &CdefFilterPlan,
    out: (&mut [T], usize),
) -> bool {
    const STRIDE: usize = LUMA_BYTE_STRIDE;
    const SPAN8: usize = LUMA_BYTE_SPAN;
    const AREA8: usize = LUMA_PADDED_BYTES;
    let (Some(bytes), true) = (bytes, plan.wide8) else {
        return false;
    };
    let filter = &plan.filter;
    let inputs = (bytes, plan, &LUMA_BYTE_STARTS);
    macro_rules! run {
        ($mode:ident) => {
            cdef_by_families!(
                filter,
                cdef_filter_rows_wide8::<S, Q, _, STRIDE, 2, 8, SPAN8, AREA8, $mode>(
                    simd, quads, inputs, out
                ),
                Some(())
            )
        };
    }
    match plan.mode(range) {
        CDEF_LINEAR => run!(CDEF_LINEAR),
        CDEF_CLAMPED => run!(CDEF_CLAMPED),
        _ => run!(CDEF_GENERAL),
    }
    .is_some()
}

#[inline(never)]
pub(super) fn cdef_filter_segment_bytes_u8_portable(
    backend: SimdBackend,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    output: CdefSegmentOutput<'_, u8>,
) -> bool {
    splot_core::with_simd!(backend, simd => segment_bytes_u8(
        simd, Ordered, segment, unit, blocks, fill_flat, output,
    ))
}

#[expect(clippy::inline_always, reason = "measured CDEF hot path")]
#[inline(always)]
pub(super) fn segment_bytes_u8<S: SimdToken, Q: QuadLanes<S>>(
    simd: S,
    quads: Q,
    segment: &CdefLumaSegment,
    unit: &CdefUnitFilters,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
    fill_flat: [bool; 3],
    ((luma_out, luma_stride), mut chroma): CdefSegmentOutput<'_, u8>,
) -> bool {
    let chroma_dims = chroma
        .as_ref()
        .map(|(_, [(u, us), (v, vs)])| [(u.len(), *us), (v.len(), *vs)]);
    if !segment_output_fits(luma_out.len(), luma_stride, chroma_dims) {
        return false;
    }
    for (block, filters) in blocks.into_iter().enumerate() {
        let chroma_block = chroma.as_mut().filter(|_| filters.chroma);
        if !filters.luma && chroma_block.is_none() {
            continue;
        }
        let (Some(packed), Some([least, greatest])) =
            (segment.padded_block_bytes(block), segment.range(block))
        else {
            return false;
        };
        let use_range = filters.luma && unit.luma_active;
        let luma_flat = use_range && least == greatest;
        let (y_dir, var) = if !unit.directions || luma_flat {
            (0, 0)
        } else {
            quads.direction(simd, direction_byte_rows(simd, packed))
        };
        let [y_plan, uv_plan] = unit.block(y_dir, var);
        if use_range {
            let Some(out) = luma_out.get_mut(8 * block..) else {
                return false;
            };
            let written = if luma_flat {
                !fill_flat[0] || fill_rows(out, luma_stride, 8, least).is_some()
            } else if y_plan.filter.pri_str == 0 && y_plan.filter.sec_str == 0 {
                !fill_flat[0] || copy_unfiltered_luma_bytes(packed, out, luma_stride)
            } else {
                let range = i32::from(greatest) - i32::from(least);
                luma_wide8_with(
                    simd,
                    quads,
                    Some(packed),
                    range,
                    &y_plan,
                    (out, luma_stride),
                )
            };
            if !written {
                return false;
            }
        }
        let Some((pair, planes)) = chroma_block else {
            continue;
        };
        if uv_plan.filter.pri_str == 0 && uv_plan.filter.sec_str == 0 {
            continue;
        }
        let (Some(range), Some(bytes)) = (pair.range(block), pair.padded_block_bytes(block)) else {
            return false;
        };
        let [(u, u_stride), (v, v_stride)] = planes;
        let (Some(u), Some(v)) = (u.get_mut(4 * block..), v.get_mut(4 * block..)) else {
            return false;
        };
        if !filter_byte_pair(
            simd,
            quads,
            bytes,
            range,
            &uv_plan,
            fill_flat,
            [(u, *u_stride), (v, *v_stride)],
        ) {
            return false;
        }
    }
    true
}
