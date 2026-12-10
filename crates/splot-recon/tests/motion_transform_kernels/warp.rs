// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};

#[path = "../support/warp_oracle.rs"]
mod oracle;

const GUARD: u16 = 165;
const WARP_GUARD: i32 = i32::MIN;
const SHEAR: [i32; 6] = [20480, 12288, 65_536 + 700, -900, 1100, 65_536 - 600];

struct WarpFixture<'a, T: ReconSample> {
    backend: SimdBackend,
    view: PlaneSlice<'a, T>,
    selection: (SimdPolicy, ResolvedBackend),
    input: u64,
}

fn descriptor(
    p: &WarpPredictBlockParams,
    shape: [usize; 2],
    stride: usize,
    layout: &str,
) -> String {
    format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"shape":{shape:?},"seed":{},"source_shape":[64,64],"reference_stride":64,"output_stride":{stride},"layout":"{layout}","positions":[{},{}],"model":{:?},"scale_q14":[{},{}],"clip":[{},{},{},{}],"pixels_per_call":{}}}"#,
        p.bit_depth.bits(),
        SAMPLE_SEED,
        p.block_x,
        p.block_y,
        p.warp_params,
        p.reference_scale_x,
        p.reference_scale_y,
        p.first_x,
        p.first_y,
        p.last_x,
        p.last_y,
        shape.iter().product::<usize>(),
    )
}

fn p(depth: BitDepth, model: [i32; 6], pos: i32, scale: i32) -> WarpPredictBlockParams {
    WarpPredictBlockParams {
        warp_params: model,
        block_x: pos,
        block_y: pos,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: scale << 14,
        reference_scale_y: scale << 14,
        first_x: 0,
        first_y: 0,
        last_x: 63,
        last_y: 63,
        bit_depth: depth,
    }
}

pub(super) fn warp<T: ReconSample>(selection: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let pixels = samples::<T>(depth);
    let fixture = WarpFixture {
        backend: selection.1.backend(),
        view: PlaneSlice::from_contiguous(&pixels, 64, 64).unwrap(),
        input: fingerprint(pixels.iter().flat_map(|x| x.to_u16().to_le_bytes())),
        selection,
    };
    let unit = IDENTITY_WARP_PARAMS[2];
    for (name, model, pos) in [
        ("translation", [20480, 12288, unit, 0, 0, unit], 16),
        ("two-tap", [unit + 511, 65_535, unit, 0, 0, unit], 16),
        (
            "row-invariant",
            [unit, -2 * unit, unit + 256, 0, 192, unit],
            16,
        ),
        ("sheared", SHEAR, 16),
        ("border", SHEAR, 0),
    ] {
        let p = p(depth, model, pos, 1);
        let prefix = format!("warp/{}/{name}", depth.bits());
        fixture.section(&prefix, &p);
        fixture.extended_unit(&format!("{prefix}/extended"), &p);
    }
    let scaled = p(depth, IDENTITY_WARP_PARAMS, 0, 2);
    fixture.extended_unit(&format!("warp/{}/scaled/extended", depth.bits()), &scaled);
    fixture.compound_block(
        &format!("warp/{}/border/compound-block", depth.bits()),
        &p(depth, SHEAR, 0, 1),
    );
    for (name, model) in [("border", p(depth, SHEAR, 0, 1)), ("scaled", scaled)] {
        fixture.extended_block(&format!("warp/{}/{name}", depth.bits()), &model);
    }
}

impl<T: ReconSample> WarpFixture<'_, T> {
    fn checked<O>(
        &self,
        label: &str,
        descriptor: &str,
        body: &str,
        output: &mut O,
        run: impl FnMut(&mut O),
        check: impl FnOnce(&O),
    ) {
        let isa = self.backend.kind().as_str();
        let implementation = format!("warp.{body}.{isa}");
        let fixture = Fixture {
            workload_id: label,
            descriptor,
            input_fingerprint: self.input,
            requested_policy: self.selection.0.as_str(),
            resolved_backend: self.selection.1.name(),
            implementation: &implementation,
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        checked_case(label, &fixture, output, run, |value, ()| check(value));
    }

    fn section(&self, prefix: &str, p: &WarpPredictBlockParams) {
        let label = format!("{prefix}/clipped");
        if selected_case(&label) {
            let prepared = PreparedWarpPrediction::new(p).unwrap();
            let path = "prepared-section-clipped";
            let mut output = [T::try_from_u16(GUARD).unwrap(); 66];
            let descriptor = descriptor(p, [8, 8], 8, "guarded-clipped-1");
            self.checked(
                &label,
                &descriptor,
                path,
                &mut output,
                |dst| {
                    prepared
                        .predict_clipped_into_with(
                            self.backend,
                            black_box(&self.view),
                            [p.block_x as usize, p.block_y as usize, 8, 8],
                            black_box(&mut dst[1..65]),
                            8,
                        )
                        .unwrap();
                },
                |actual| {
                    let mut expected = [GUARD; 66];
                    let max = i32::from(p.bit_depth.max_sample());
                    for (dst, sample) in expected[1..65]
                        .iter_mut()
                        .zip(oracle::section(&self.view, p, 11))
                    {
                        *dst = sample.clamp(0, max) as u16;
                    }
                    check_samples(&label, actual, &expected);
                },
            );
        }
        let label = format!("{prefix}/compound");
        if selected_case(&label) {
            let prepared = PreparedWarpPrediction::new(p).unwrap();
            let path = "prepared-section-compound";
            let mut output = [WARP_GUARD; 66];
            let descriptor = descriptor(p, [8, 8], 8, "guarded-section-i32-1");
            self.checked(
                &label,
                &descriptor,
                path,
                &mut output,
                |dst| {
                    prepared
                        .predict_block_into_with(
                            self.backend,
                            black_box(&self.view),
                            p.block_x,
                            p.block_y,
                            true,
                            black_box(dst[1..].first_chunk_mut::<64>().unwrap()),
                        )
                        .unwrap();
                },
                |actual| {
                    let mut expected = [WARP_GUARD; 66];
                    for (dst, sample) in expected[1..65]
                        .iter_mut()
                        .zip(oracle::section(&self.view, p, 7))
                    {
                        *dst = sample;
                    }
                    assert_eq!(*actual, expected, "{label}");
                },
            );
        }
    }

    fn compound_block(&self, label: &str, p: &WarpPredictBlockParams) {
        const W: usize = 14;
        const H: usize = 13;
        if !selected_case(label) {
            return;
        }
        let prepared = PreparedWarpPrediction::new(p).unwrap();
        let sections: Vec<_> = (0..H)
            .step_by(8)
            .flat_map(|y| {
                (0..W).step_by(8).map(move |x| WarpPredictBlockParams {
                    block_x: x as i32,
                    block_y: y as i32,
                    ..*p
                })
            })
            .collect();
        let implementation = "prepared-block-compound";
        let descriptor = descriptor(p, [W, H], W, "guarded-block-i32-1");
        let mut output = [WARP_GUARD; W * H + 2];
        self.checked(
            label,
            &descriptor,
            implementation,
            &mut output,
            |dst| {
                prepared
                    .predict_compound_into_with(
                        self.backend,
                        black_box(&self.view),
                        [0, 0, W, H],
                        black_box(&mut dst[1..]),
                    )
                    .unwrap();
            },
            |actual| {
                let mut expected = [WARP_GUARD; W * H + 2];
                for section in sections {
                    let (x, y) = (section.block_x as usize, section.block_y as usize);
                    let reference = oracle::section(&self.view, &section, 7);
                    for row in 0..(H - y).min(8) {
                        for col in 0..(W - x).min(8) {
                            expected[1 + (y + row) * W + x + col] = reference[row * 8 + col];
                        }
                    }
                }
                assert_eq!(*actual, expected, "{label}");
            },
        );
    }

    fn extended_unit(&self, label: &str, p: &WarpPredictBlockParams) {
        if !selected_case(label) {
            return;
        }
        let implementation = if p.reference_scale_x == 1 << 14 {
            "extended-unscaled"
        } else {
            "extended-scaled"
        };
        let descriptor = descriptor(p, [4, 4], 4, "unit-i32");
        let mut output = [WARP_GUARD; 16];
        self.checked(
            label,
            &descriptor,
            implementation,
            &mut output,
            |output| {
                *output = black_box(
                    ext_warp_predict_unit_with(
                        self.backend,
                        black_box(&self.view),
                        black_box(p),
                        0,
                        0,
                        false,
                    )
                    .unwrap(),
                );
            },
            |output| {
                assert_eq!(
                    *output,
                    oracle::extended(&self.view, p, 0, 0, 11),
                    "{label}"
                );
            },
        );
    }

    fn extended_block(&self, prefix: &str, p: &WarpPredictBlockParams) {
        const W: usize = 12;
        const H: usize = 12;
        const STRIDE: usize = 15;
        let implementation = if p.reference_scale_x == 1 << 14 {
            "extended-unscaled"
        } else {
            "extended-scaled"
        };
        let bounds = |x: usize, y: usize| [(x / 2) as i32, (y / 2) as i32, 63, 63];
        let reference = |compound| {
            let mut expected = [[0; W]; H];
            for i4 in 0..H / 4 {
                for j4 in 0..W / 4 {
                    let [first_x, first_y, last_x, last_y] = bounds(j4 / 2 * 8, i4 / 2 * 8);
                    let local = WarpPredictBlockParams {
                        first_x,
                        first_y,
                        last_x,
                        last_y,
                        ..*p
                    };
                    let samples =
                        oracle::extended(&self.view, &local, i4, j4, if compound { 7 } else { 11 });
                    for y in 0..4 {
                        for x in 0..4 {
                            expected[i4 * 4 + y][j4 * 4 + x] = samples[4 * y + x];
                        }
                    }
                }
            }
            expected
        };
        let label = format!("{prefix}/extended-block-clipped");
        if selected_case(&label) {
            let mut output = [T::try_from_u16(GUARD).unwrap(); H * STRIDE + 2];
            let descriptor = descriptor(p, [W, H], STRIDE, "guarded-clipped-1-tiled-bounds");
            self.checked(
                &label,
                &descriptor,
                implementation,
                &mut output,
                |dst| {
                    ext_warp_predict_block_with(
                        self.backend,
                        black_box(&self.view),
                        black_box(p),
                        [W, H],
                        bounds,
                        ExtWarpOutput::Clipped {
                            output: black_box(&mut dst[1..]),
                            stride: STRIDE,
                        },
                    )
                    .unwrap();
                },
                |actual| {
                    let mut expected = [GUARD; H * STRIDE + 2];
                    let max = i32::from(p.bit_depth.max_sample());
                    for (y, row) in reference(false).into_iter().enumerate() {
                        for (x, sample) in row.into_iter().enumerate() {
                            expected[1 + y * STRIDE + x] = sample.clamp(0, max) as u16;
                        }
                    }
                    check_samples(&label, actual, &expected);
                },
            );
        }
        let label = format!("{prefix}/extended-block-compound");
        if selected_case(&label) {
            let mut output = [WARP_GUARD; W * H + 2];
            let descriptor = descriptor(p, [W, H], W, "guarded-block-i32-1-tiled-bounds");
            self.checked(
                &label,
                &descriptor,
                implementation,
                &mut output,
                |dst| {
                    ext_warp_predict_block_with(
                        self.backend,
                        black_box(&self.view),
                        black_box(p),
                        [W, H],
                        bounds,
                        ExtWarpOutput::Compound(black_box(&mut dst[1..])),
                    )
                    .unwrap();
                },
                |actual| {
                    let mut expected = [WARP_GUARD; W * H + 2];
                    for (dst, row) in expected[1..=W * H]
                        .as_chunks_mut::<W>()
                        .0
                        .iter_mut()
                        .zip(reference(true))
                    {
                        *dst = row;
                    }
                    assert_eq!(*actual, expected, "{label}");
                },
            );
        }
    }
}
