// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The x86_64 form of the § 7.13.3.9 sums of an 8x8 optical-flow unit: rows in pairs, row `2k` in the low 128-bit block of pair `k` and row `2k + 1` in the high block, so that one 256-bit operation and one `pmaddwd` serve two rows and the sums need no recombination.

use fearless_simd::{i16x8, i16x16, i32x8, prelude::*, u8x32, u64x4};

use super::{edge_round, gradient_16, solve_sums, whole_8x8};
use crate::Result;

const REVERSE: [u8; 32] = {
    let mut out = [0; 32];
    let mut byte = 0;
    while byte < 32 {
        out[byte] = ((byte / 16) * 16 + 14 - (byte % 16) / 2 * 2 + byte % 2) as u8;
        byte += 1;
    }
    out
};

#[inline]
pub(super) fn unit_8x8<S: Simd>(
    simd: S,
    rows: &[[u64; 8]; 2],
    distances: [i32; 2],
    sad_threshold: u32,
) -> Result<Option<[[i32; 2]; 2]>> {
    let avx2 = simd.level().as_avx2();
    if let Some(avx2) = avx2 {
        if sad_8x8(avx2, rows) < sad_threshold {
            return Ok(None);
        }
        if distances == [0; 2] {
            return Ok(Some([[0; 2]; 2]));
        }
    }
    let [first, second] = rows.each_ref().map(|rows| byte_rows(simd, rows));
    let difference: [i16x16<S>; 4] = core::array::from_fn(|pair| first[pair] - second[pair]);
    if avx2.is_none() {
        let lanes = difference
            .iter()
            .fold(i16x16::splat(simd, 0), |sum, pair| sum + pair.abs());
        if u32::from(lanes.reduce_sum().unsigned_abs()) < sad_threshold {
            return Ok(None);
        }
        if distances == [0; 2] {
            return Ok(Some([[0; 2]; 2]));
        }
    }
    let [near, far] = distances.map(|distance| distance as i16);
    let weighted = core::array::from_fn(|pair| first[pair] * near - second[pair] * far);
    solve_sums(whole_8x8(sums(simd, weighted, difference)), distances).map(Some)
}

fearless_simd::kernel!(
    #[inline]
    fn sad_8x8(simd: Avx2, rows: &[[u64; 8]; 2]) -> u32 {
        use core::arch::x86_64::{
            _mm_add_epi64, _mm_cvtsi128_si64, _mm_unpackhi_epi64, _mm256_add_epi64,
            _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_sad_epu8,
        };

        let [first, second] = rows;
        let ([first0, first1], [second0, second1]) =
            (first.as_chunks::<4>().0, second.as_chunks::<4>().0)
        else {
            return 0;
        };
        let sad = |first: &[u64; 4], second: &[u64; 4]| {
            let [first, second] =
                [first, second].map(|samples| u64x4::load_array_ref(simd, samples).into());
            _mm256_sad_epu8(first, second)
        };
        let sum = _mm256_add_epi64(sad(first0, second0), sad(first1, second1));
        let halves = _mm_add_epi64(
            _mm256_castsi256_si128(sum),
            _mm256_extracti128_si256::<1>(sum),
        );
        _mm_cvtsi128_si64(_mm_add_epi64(halves, _mm_unpackhi_epi64(halves, halves))) as u32
    }
);

#[expect(clippy::inline_always, reason = "per-unit optical-flow hot path")]
#[inline(always)]
pub(super) fn rows_8x8_sums<S: Simd>(
    simd: S,
    weighted: &[i16x8<S>; 8],
    difference: &[i16x8<S>; 8],
) -> [[i32x8<S>; 5]; 2] {
    let pairs = |rows: &[i16x8<S>; 8]| -> [i16x16<S>; 4] {
        core::array::from_fn(|pair| rows[2 * pair].combine(rows[2 * pair + 1]))
    };
    sums(simd, pairs(weighted), pairs(difference))
}

#[expect(clippy::inline_always, reason = "per-unit optical-flow hot path")]
#[inline(always)]
pub(super) fn sums<S: Simd>(
    simd: S,
    weighted: [i16x16<S>; 4],
    difference: [i16x16<S>; 4],
) -> [[i32x8<S>; 5]; 2] {
    let blocks = weighted.map(SimdSplit::split);
    let join = |low: i16x8<S>, high: i16x8<S>| low.combine(high);
    let first = join(blocks[0].0, blocks[0].0);
    let shifted = [
        join(blocks[0].1, blocks[1].0),
        join(blocks[1].1, blocks[2].0),
        join(blocks[2].1, blocks[3].0),
        join(blocks[3].1, blocks[3].1),
    ];
    let near = [
        [shifted[0], first],
        [shifted[1], shifted[0]],
        [shifted[2], shifted[1]],
        [shifted[3], shifted[2]],
    ];
    let far = [
        [weighted[1], first],
        [weighted[2], weighted[0]],
        [weighted[3], weighted[1]],
        [shifted[3], weighted[2]],
    ];
    let reverse = u8x32::load_array(simd, REVERSE);
    let mut halves = [[i32x8::splat(simd, 0); 5]; 2];
    for pair in 0..4 {
        let rows = weighted[pair];
        let reversed = rows.swizzle_dyn_within_blocks(reverse);
        let next = rows.slide_within_blocks::<1>(reversed);
        let prev = reversed.slide_within_blocks::<7>(rows);
        let u = gradient_16(
            [next, prev],
            [
                next.slide_within_blocks::<1>(reversed),
                reversed.slide_within_blocks::<7>(prev),
            ],
            |magnitude| edge_round(magnitude, 0x8181),
        );
        let v = match pair {
            0 => gradient_16(near[0], far[0], |magnitude| edge_round(magnitude, 0x00ff)),
            3 => gradient_16(near[3], far[3], |magnitude| edge_round(magnitude, 0xff00)),
            _ => gradient_16(near[pair], far[pair], |magnitude| (magnitude + 64) >> 7),
        };
        let w = difference[pair];
        let sums = &mut halves[pair / 2];
        sums[0] += u.pairwise_dot_product(u);
        sums[1] += v.pairwise_dot_product(v);
        sums[2] += u.pairwise_dot_product(v);
        sums[3] += u.pairwise_dot_product(w);
        sums[4] += v.pairwise_dot_product(w);
    }
    halves
}

#[expect(clippy::inline_always, reason = "per-unit optical-flow hot path")]
#[inline(always)]
fn byte_rows<S: Simd>(simd: S, rows: &[u64; 8]) -> [i16x16<S>; 4] {
    let (quads, _) = rows.as_chunks::<4>();
    let [(first, second), (third, fourth)] = [0, 1].map(|quad| {
        u64x4::load_array_ref(simd, &quads[quad])
            .bitcast::<u8x32<S>>()
            .widen()
    });
    [first, second, third, fourth].map(fearless_simd::Bytes::bitcast)
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_packed_optflow_sad_avx2() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    const LABEL: &str = "optflow/8/packed8-sad/direct-avx2";
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let Some(avx2) = resolved.backend().avx2_token() else {
        return;
    };
    let samples: [[[u8; 8]; 8]; 2] = core::array::from_fn(|plane| {
        core::array::from_fn(|y| {
            core::array::from_fn(|x| (93 * x + 47 * y + plane * (11 * x + 17 * y + 3)) as u8)
        })
    });
    let rows = samples.map(|plane| plane.map(u64::from_le_bytes));
    let fixture = Fixture {
        workload_id: LABEL,
        descriptor: r#"{"version":1,"parity":true,"bit_depth":8,"shape":[8,8],"packed":true,"operation":"sad","pixels_per_call":64}"#,
        input_fingerprint: fingerprint(samples.into_iter().flatten().flatten()),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "optflow.packed8.byte-sad.avx2",
        source: KernelSource::NativeSimd("avx2"),
        production_dispatch: false,
    };
    checked_case(
        LABEL,
        &fixture,
        &mut (),
        |()| sad_8x8(avx2, black_box(&rows)),
        |(), actual| {
            let expected = samples[0]
                .as_flattened()
                .iter()
                .zip(samples[1].as_flattened())
                .map(|(&a, &b)| u32::from(a.abs_diff(b)))
                .sum();
            assert_eq!(actual, expected);
        },
    );
}
