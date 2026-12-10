// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

struct Predictors {
    wide: [Vec<i32>; 2],
    narrow: [Vec<i16>; 2],
    mask: Vec<u8>,
}

impl Predictors {
    fn new<T: ReconSample>(input: &[T], len: usize) -> Self {
        let wide = [&input[..len], &input[7..7 + len]]
            .map(|plane| words(plane).map(|p| p * 16).collect::<Vec<_>>());
        let narrow = wide
            .each_ref()
            .map(|plane| plane.iter().map(|&p| p as i16).collect());
        let mask = words(&input[..len]).map(|v| (v & 63) as u8).collect();
        Self { wide, narrow, mask }
    }

    fn inputs(&self) -> impl Iterator<Item = i32> {
        self.wide.iter().flatten().copied()
    }

    fn weight(&self, depth: BitDepth, i: usize, invert: bool) -> i32 {
        let shift = depth.bits() - 8 + 4;
        let delta = (self.wide[0][i] - self.wide[1][i]).abs();
        let mask = (38 + ((delta + (1 << (shift - 1))) >> (shift + 4))).min(64);
        if invert { 64 - mask } else { mask }
    }

    fn blend(&self, depth: BitDepth, i: usize, mask: i32) -> u16 {
        let a = self.wide[0][i];
        let b = self.wide[1][i];
        ((a * mask + b * (64 - mask) + 512) >> 10).clamp(0, i32::from(depth.max_sample())) as u16
    }
}

fn mask_case<T: ReconSample>(
    bench: Bench,
    (w, h): (usize, usize),
    stride: usize,
    preds: &Predictors,
    narrow: bool,
) {
    let name = if narrow { "mask_u8" } else { "mask_wide" };
    let width_route = match w {
        4 => "packed-rows",
        12 => "overlapping-tail",
        _ => "rows",
    };
    let route = if narrow { "mask.i16" } else { "mask.i32" };
    let route = bench.generic(&format!("{route}.{width_route}"));
    bench.shape(name, (w, h)).block(
        &route,
        stride,
        r#"{"predictor_stride":"width","mask_stride":"width","fractional_bits":4}"#,
        preds
            .inputs()
            .chain(preds.mask.iter().copied().map(i32::from)),
        |out: &mut [T]| {
            if narrow {
                blend_mask_u8_with(
                    bench.host.backend(),
                    T::u8_slice_mut(out).unwrap(),
                    stride,
                    preds.narrow.each_ref().map(Vec::as_slice),
                    &preds.mask,
                    (w, h),
                );
            } else {
                blend_mask_wide_with(
                    bench.host.backend(),
                    out,
                    stride,
                    preds.wide.each_ref().map(Vec::as_slice),
                    &preds.mask,
                    (w, h),
                    bench.depth,
                );
            }
        },
        || {
            (
                (0..w * h)
                    .map(|i| preds.blend(bench.depth, i, i32::from(preds.mask[i])))
                    .collect(),
                (),
            )
        },
    );
}

fn diff_case<T: ReconSample>(
    bench: Bench,
    size: IntraRectBlockSize,
    stride: usize,
    preds: &Predictors,
    narrow: bool,
    sub: Option<(u32, u32)>,
) {
    let (w, h) = (size.width(), size.height());
    let inv = sub.is_some();
    let name = match (narrow, sub) {
        (true, None) => "diff_u8",
        (false, None) => "diff_wide",
        (true, Some((0, 0))) => "diff_u8_inverse_mask",
        (false, Some((0, 0))) => "diff_wide_inverse_mask",
        (true, Some((1, 0))) => "diff_u8_inverse_mask422",
        (false, Some((1, 0))) => "diff_wide_inverse_mask422",
        (true, Some(_)) => "diff_u8_inverse_mask420",
        (false, Some(_)) => "diff_wide_inverse_mask420",
    };
    let (sx, sy) = sub.unwrap_or_default();
    let (mask_w, mask_h) = (w >> sx, h >> sy);
    let mask_stride = mask_w + 3;
    let layout = format!(
        r#"{{"sample_bytes":{},"destination_stride":{stride},"mask_stride":{mask_stride},"mask_subsampling":[{sx},{sy}],"emits_mask":{inv},"invert":{inv},"fractional_bits":4,"offset":{OFFSET},"guard":{GUARD}}}"#,
        size_of::<T>(),
    );
    let storage = if narrow { "i16" } else { "i32" };
    let mask_loop = match sub {
        None => "no-mask",
        Some((0, 0)) => "mask444",
        Some((1, 0)) => "mask422",
        Some(_) => "mask420",
    };
    let route = bench.generic(&format!("diff.{storage}.{mask_loop}"));
    let case = bench.case(name, size);
    let mut state = (
        guarded::<T>(stride * h),
        guarded::<u8>(mask_stride * mask_h),
    );
    let weight = |i| preds.weight(bench.depth, i, inv);
    let expected = case.verifying().then(|| {
        (0..w * h)
            .map(|i| preds.blend(bench.depth, i, weight(i)))
            .collect::<Vec<_>>()
    });
    if let Some(want) = &expected {
        prime_block(&mut state.0, w, stride, want);
    }
    case.run(
        &route,
        &layout,
        preds.inputs(),
        state,
        |(out, mask)| {
            let mask = sub.map(|sub| (payload(mask), mask_stride, sub));
            if narrow {
                blend_diff_weighted_u8_with(
                    bench.host.backend(),
                    T::u8_slice_mut(payload(out)).unwrap(),
                    stride,
                    preds.narrow.each_ref().map(Vec::as_slice),
                    (w, h),
                    inv,
                    mask,
                );
            } else {
                blend_diff_weighted_wide_with(
                    bench.host.backend(),
                    payload(out),
                    stride,
                    preds.wide.each_ref().map(Vec::as_slice),
                    (w, h),
                    (inv, bench.depth),
                    mask,
                );
            }
        },
        |(out, mask), ()| {
            check_block(out, w, stride, &expected.unwrap());
            let mut expected = vec![GUARD; mask_w * mask_h];
            if inv {
                for (i, dst) in expected.iter_mut().enumerate() {
                    let top = (i / mask_w) << sy;
                    let left = (i % mask_w) << sx;
                    let mut sum = 0;
                    for y in top..top + (1 << sy) {
                        for x in left..left + (1 << sx) {
                            sum += weight(y * w + x);
                        }
                    }
                    let n = 1 << (sx + sy);
                    *dst = ((sum + n / 2) / n) as u16;
                }
            }
            check_block(mask, mask_w, mask_stride, &expected);
        },
    );
}

pub(super) fn blocks<T: ReconSample>(bench: Bench, size: IntraRectBlockSize, input: &[T]) {
    let preds = Predictors::new(input, size.sample_count());
    let stride = size.width();
    mask_case::<T>(bench, (size.width(), size.height()), stride, &preds, false);
    diff_case::<T>(bench, size, stride, &preds, false, None);
    if T::MAX_VALUE == 255 {
        mask_case::<T>(bench, (size.width(), size.height()), stride, &preds, true);
        diff_case::<T>(bench, size, stride, &preds, true, None);
    }
}

pub(super) fn additional<T: ReconSample>(bench: Bench) {
    for (w, h) in [(4, 8), (12, 8)] {
        let input = samples::<T>(w * h + 16, bench.depth);
        let preds = Predictors::new(&input, w * h);
        mask_case::<T>(bench, (w, h), w + 5, &preds, false);
        if T::MAX_VALUE == 255 {
            mask_case::<T>(bench, (w, h), w + 5, &preds, true);
        }
    }
    let size = rect(4, 3);
    let input = samples::<T>(size.sample_count() + 16, bench.depth);
    let preds = Predictors::new(&input, size.sample_count());
    for sub in [(0, 0), (1, 0), (1, 1)] {
        diff_case::<T>(bench, size, 19, &preds, false, Some(sub));
        if T::MAX_VALUE == 255 {
            diff_case::<T>(bench, size, 19, &preds, true, Some(sub));
        }
    }
}
