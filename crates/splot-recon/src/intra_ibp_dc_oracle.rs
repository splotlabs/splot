// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{BitDepth, IntraDcEdges, IntraRectBlockSize, ReconSample};

const WEIGHTS: [&[u32]; 5] = [
    &[96],
    &[86, 107],
    &[77, 90, 102, 115],
    &[71, 78, 86, 92, 100, 107, 114, 121],
    &[
        68, 72, 76, 79, 83, 87, 90, 94, 98, 102, 106, 109, 113, 117, 121, 124,
    ],
];

pub(crate) fn spec_dc<T: ReconSample>(
    depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    ibp: bool,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let left = edges.left_samples().map(|edge| &edge[..h]);
    let above = edges.above_samples().map(|edge| &edge[..w]);
    let samples = left.into_iter().chain(above).flatten();
    let count = left.map_or(0, <[T]>::len) + above.map_or(0, <[T]>::len);
    let dc = if count == 0 {
        1 << (depth.bits() - 1)
    } else {
        let sum: usize = samples.map(|sample| usize::from(sample.to_u16())).sum();
        let divisor = 512 << count.ilog2();
        let reciprocal = (divisor + count / 2) / count;
        ((sum * reciprocal + divisor / 2) / divisor).min(usize::from(depth.max_sample())) as u16
    };
    if !ibp {
        return vec![dc; w * h];
    }
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let top = above.filter(|_| y < h / 4).map(|edge| (edge[x], y, h));
            let side = left.filter(|_| x < w / 4).map(|edge| (edge[y], x, w));
            let blend = if w >= h { top.or(side) } else { side.or(top) };
            blend.map_or(dc, |(sample, position, len)| {
                let weight = WEIGHTS[len.ilog2() as usize - 2][position];
                ((u32::from(dc) * weight + u32::from(sample.to_u16()) * (128 - weight) + 64) / 128)
                    as u16
            })
        })
        .collect()
}

fn check_frame<T: ReconSample>(depth: BitDepth, timing: bool) {
    use crate::intra_ibp_dc::{DcFrameBlock, predict_dc_in_frame_with};
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    let (policy, be) = crate::kernel_backend::policy_and_backend();
    let bits = depth.bits();
    let sample = |v| T::try_from_u16(v).unwrap();
    for (lw, lh, mask) in [
        (2, 2, 3),
        (2, 3, 7),
        (3, 2, 7),
        (3, 3, 7),
        (3, 4, 7),
        (4, 3, 7),
        (4, 4, 7),
        (4, 5, 7),
        (5, 3, 7),
        (5, 4, 7),
        (5, 5, 7),
        (6, 6, 7),
        (3, 3, 5),
        (4, 3, 6),
        (3, 4, 4),
    ] {
        let size = IntraRectBlockSize::new(lw, lh).unwrap();
        let (w, h) = (size.width(), size.height());
        let (left, above, ibp) = (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
        let stride = if timing { 1984 } else { w + 11 };
        let origin = stride + 5;
        let block = DcFrameBlock {
            size,
            bit_depth: depth,
            origin,
            stride,
            left,
            above,
            ibp,
        };
        let run = |buf: &mut [T]| predict_dc_in_frame_with(be, buf, block).unwrap();
        let mut seed = 0x982c_1441_u32;
        for pattern in if timing { 3..4 } else { 0..4 } {
            let max = depth.max_sample();
            let mut input = vec![sample(165); origin + (h - 1) * stride + w + 3];
            let mut generate = |i: usize| {
                sample(match pattern {
                    0 => 0,
                    1 => max,
                    2 => [max, 0][i % 2],
                    _ => {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (seed >> 16) as u16 & max
                    }
                })
            };
            let side: Vec<_> = (0..h).map(&mut generate).collect();
            for (y, &s) in side.iter().enumerate() {
                input[origin + y * stride - 1] = s;
            }
            let top = &mut input[5..5 + w];
            for (x, t) in top.iter_mut().enumerate() {
                *t = generate(x);
            }
            let edges = IntraDcEdges::new(left.then_some(&side), above.then_some(top));
            let expected = spec_dc(depth, size, edges, ibp);
            let mut whole: Vec<_> = input.iter().map(|x| x.to_u16()).collect();
            for (i, &v) in expected.iter().enumerate() {
                let pos = origin + (i / w) * stride + i % w;
                whole[pos] = v;
                input[pos] = sample(v ^ 1);
            }
            let check = |out: &[T], ()| {
                assert!(out.iter().map(|s| s.to_u16()).eq(whole.iter().copied()));
            };
            if !timing {
                run(&mut input);
                check(&input, ());
                continue;
            }
            let label = format!("recon/frame_dc/{bits}bit/{w}x{h}/mask{mask}");
            let desc = format!(
                r#"{{"version":1,"parity":true,"timed_work":"production-entry","bit_depth":{bits},"shape":[{w},{h}],"stride":{stride},"origin":{origin},"left":{left},"above":{above},"ibp":{ibp},"initial":"reference-xor-1"}}"#
            );
            let fingerprint = fingerprint(
                desc.bytes()
                    .chain(input.iter().flat_map(|x| x.to_u16().to_le_bytes())),
            );
            let implementation = format!("predict_dc_in_frame_with.{}", be.without_avx512().name());
            let fix = Fixture {
                workload_id: &label,
                descriptor: &desc,
                input_fingerprint: fingerprint,
                requested_policy: policy.as_str(),
                resolved_backend: be.name(),
                implementation: &implementation,
                source: KernelSource::Composite,
                production_dispatch: true,
            };
            checked_case(&label, &fix, &mut input[..], run, check);
        }
    }
}

#[test]
fn frame_dc_matches_spec() {
    check_frame::<u8>(BitDepth::Eight, false);
    check_frame::<u16>(BitDepth::Ten, false);
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_frame_dc() {
    check_frame::<u8>(BitDepth::Eight, true);
    check_frame::<u16>(BitDepth::Ten, true);
}
