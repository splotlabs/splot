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
