// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    KernelSource, ResolvedBackend, check_output, prime_output, qualify, sample_bytes, samples,
};
use splot_recon::{
    BitDepth, ReconSample, blend_diff_weighted_u8_with, blend_diff_weighted_wide_with,
    blend_mask_u8_with, blend_mask_wide_with,
};

#[derive(Clone, Copy)]
enum Weight {
    Mask,
    Diff(Option<(u32, u32)>),
}

pub(super) fn run<T: ReconSample>(
    host: ResolvedBackend,
    depth: BitDepth,
    (w, h, stride): (usize, usize, usize),
    input: &[T],
    extra: bool,
) {
    let n = w * h;
    let backend = host.backend();
    let source = KernelSource::generic(backend.kind().as_str());
    let pred = [&input[..n], &input[7..7 + n]].map(|input| {
        input
            .iter()
            .map(|sample| i32::from(sample.to_u16()) * 16)
            .collect::<Vec<_>>()
    });
    let preds = pred.each_ref().map(Vec::as_slice);
    let bytes = pred
        .each_ref()
        .map(|plane| plane.iter().map(|&x| x as i16).collect::<Vec<_>>());
    let byte_preds = bytes.each_ref().map(Vec::as_slice);
    let supplied: Vec<_> = input[..n].iter().map(|x| (x.to_u16() & 63) as u8).collect();
    let ops: &[Weight] = if !extra {
        &[Weight::Mask, Weight::Diff(None)]
    } else if (w, h) == (16, 8) {
        &[
            Weight::Diff(Some((0, 0))),
            Weight::Diff(Some((1, 0))),
            Weight::Diff(Some((1, 1))),
        ]
    } else {
        &[Weight::Mask]
    };
    let guard = 165;
    let shift = depth.bits() - 8 + 4;
    for narrow in [false, true] {
        if narrow && T::MAX_VALUE > 255 {
            continue;
        }
        let storage = if narrow { "u8" } else { "wide" };
        for &op in ops {
            let (operation, sub) = match op {
                Weight::Mask => (format!("mask_{storage}"), None),
                Weight::Diff(sub) => {
                    let suffix = match sub {
                        None => "",
                        Some((0, 0)) => "_inverse_mask",
                        Some((1, 0)) => "_inverse_mask422",
                        Some(_) => "_inverse_mask420",
                    };
                    (format!("diff_{storage}{suffix}"), sub)
                }
            };
            let invert = sub.is_some();
            let weights: Vec<_> = match op {
                Weight::Mask => supplied.iter().copied().map(i32::from).collect(),
                Weight::Diff(_) => (0..n)
                    .map(|i| {
                        let delta = (pred[0][i] - pred[1][i]).abs();
                        let weight = (38 + ((delta + (1 << (shift - 1))) >> (shift + 4))).min(64);
                        if invert { 64 - weight } else { weight }
                    })
                    .collect(),
            };
            let (sx, sy) = sub.unwrap_or_default();
            let (mw, mh) = (w >> sx, h >> sy);
            let ms = mw + 3;
            let mut reference = vec![guard; stride * h + 2];
            let mut output = vec![T::try_from_u16(guard).unwrap(); reference.len()];
            let mut mask = vec![guard as u8; ms * mh + 2];
            let mut mask_reference = vec![guard; mask.len()];
            for y in 0..h {
                let active = 1 + y * stride..1 + y * stride + w;
                for (x, dst) in reference[active.clone()].iter_mut().enumerate() {
                    let i = y * w + x;
                    let weight = weights[i];
                    let sum = pred[0][i] * weight + pred[1][i] * (64 - weight);
                    *dst = ((sum + 512) >> 10).clamp(0, i32::from(depth.max_sample())) as u16;
                }
                prime_output(&mut output[active.clone()], &reference[active]);
            }
            if invert {
                for y in 0..mh {
                    for x in 0..mw {
                        let top = y << sy;
                        let left = x << sx;
                        let sum: i32 = (top..top + (1 << sy))
                            .flat_map(|row| &weights[row * w + left..][..1 << sx])
                            .sum();
                        let count = 1 << (sx + sy);
                        mask_reference[1 + y * ms + x] = ((sum + count / 2) / count) as u16;
                    }
                }
            }
            let label = format!("recon/{operation}/{}bit/{w}x{h}", depth.bits());
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"sample_bytes":{},"shape":[{w},{h}],"predictor_fractional_bits":4,"destination_stride":{stride},"mask_stride":{ms},"mask_subsampling":[{sx},{sy}],"emits_mask":{invert},"invert":{invert},"offset":1,"guard":{guard},"initial":"reference-xor-1"}}"#,
                depth.bits(),
                size_of::<T>(),
            );
            let initial: Vec<_> = sample_bytes(&output).chain(mask.iter().copied()).collect();
            macro_rules! check {
                ($entry:literal, |$out:ident, $mask:ident| $run:expr) => {
                    qualify(
                        host,
                        &label,
                        &descriptor,
                        pred.iter()
                            .flatten()
                            .copied()
                            .flat_map(i32::to_le_bytes)
                            .chain(
                                supplied
                                    .iter()
                                    .copied()
                                    .filter(|_| matches!(op, Weight::Mask)),
                            )
                            .chain(initial),
                        ($entry, source, true),
                        &mut (&mut output, &mut mask),
                        |(out, mask)| {
                            let $out = &mut out[1..=stride * h];
                            let $mask = sub.map(|sub| (&mut mask[1..=ms * mh], ms, sub));
                            $run
                        },
                        |(out, mask)| {
                            check_output(out, &reference);
                            check_output(mask, &mask_reference);
                        },
                    )
                };
            }
            match (narrow, op) {
                (true, Weight::Mask) => {
                    check!("blend_mask_u8_with", |out, _mask| blend_mask_u8_with(
                        backend,
                        T::u8_slice_mut(out).unwrap(),
                        stride,
                        byte_preds,
                        &supplied,
                        (w, h),
                    ));
                }
                (false, Weight::Mask) => {
                    check!("blend_mask_wide_with", |out, _mask| blend_mask_wide_with(
                        backend,
                        out,
                        stride,
                        preds,
                        &supplied,
                        (w, h),
                        depth,
                    ));
                }
                (true, Weight::Diff(_)) => check!("blend_diff_weighted_u8_with", |out, mask| {
                    blend_diff_weighted_u8_with(
                        backend,
                        T::u8_slice_mut(out).unwrap(),
                        stride,
                        byte_preds,
                        (w, h),
                        invert,
                        mask,
                    );
                }),
                (false, Weight::Diff(_)) => check!("blend_diff_weighted_wide_with", |out, mask| {
                    blend_diff_weighted_wide_with(
                        backend,
                        out,
                        stride,
                        preds,
                        (w, h),
                        (invert, depth),
                        mask,
                    );
                }),
            }
        }
    }
}

pub(super) fn extra<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    for w in [4, 12, 16] {
        run(
            host,
            depth,
            (w, 8, w + 3),
            &samples::<T>(w * 8 + 16, depth),
            true,
        );
    }
}
