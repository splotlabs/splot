// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::film_grain::{GrainTemplates, blend_noise_row, fill_stripe, generate_grain};
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use fearless_simd::Simd;
use splot_core::simd::{SimdBackend, SimdPolicy};
use std::hint::black_box;

mod rows;

const SEED: u16 = 0xa53d;
type Selection = (SimdPolicy, SimdBackend);

struct Work {
    id: String,
    descriptor: String,
    input: u64,
}

impl Work {
    fn new(id: String, depth: u8, layout: &str, input: u64) -> Self {
        let descriptor = format!(
            r#"{{"version":1,"operation":"{id}","bit_depth":{depth},"seed":{SEED},"cache_mode":"repeated",{layout},"parity":true}}"#
        );
        Self {
            id,
            descriptor,
            input,
        }
    }

    fn fixture<'a>(
        &'a self,
        selection: Selection,
        (route, source): (&'a str, KernelSource<'a>),
    ) -> Fixture<'a> {
        Fixture {
            workload_id: &self.id,
            descriptor: &self.descriptor,
            input_fingerprint: self.input,
            requested_policy: selection.0.as_str(),
            resolved_backend: selection.1.name(),
            implementation: route,
            source,
            production_dispatch: false,
        }
    }
}

fn model_fingerprint(model: &FilmGrainModel) -> u64 {
    fingerprint(
        SEED.to_le_bytes()
            .into_iter()
            .chain([
                model.chroma_scaling_from_luma.into(),
                model.num_y_points,
                model.num_cb_points,
                model.num_cr_points,
                model.ar_coeff_lag,
                model.ar_coeff_shift_minus_6,
                model.grain_scale_shift,
                model.overlap_flag.into(),
                model.film_grain_block_size.into(),
            ])
            .chain(
                [&model.ar_coeffs_y, &model.ar_coeffs_cb, &model.ar_coeffs_cr]
                    .into_iter()
                    .flat_map(|coeffs| {
                        (coeffs.len() as u64)
                            .to_le_bytes()
                            .into_iter()
                            .chain(coeffs.iter().flat_map(|val| val.to_le_bytes()))
                    }),
            ),
    )
}

fn range(depth: u8) -> (i32, i32) {
    let half = 1 << (depth - 1);
    (-half, half - 1)
}

fn templates<S: Simd>(simd: S, selection: Selection, depth: u8) {
    for (lag, sub, mask) in [
        (0, 0, [true; 3]),
        (2, 1, [true; 3]),
        (3, 1, [true, false, false]),
    ] {
        let model = build_model(&mut TestRng(u64::from(SEED)), lag, mask, false, 0);
        let grain = ActiveFilmGrain {
            model: &model,
            grain_seed: SEED,
        };
        for cold in [false, true] {
            let (allocation, planes) = (
                if cold { "cold" } else { "warm" },
                if mask[1] { "yuv" } else { "y" },
            );
            let label =
                format!("film-grain/template/{depth}bit/lag{lag}/sub{sub}/{planes}/{allocation}");
            if !selected_case(&label) {
                continue;
            }
            let (cw, ch) = if sub == 1 { (44, 38) } else { (82, 73) };
            let layout = format!(
                r#""luma_shape":[82,73],"chroma_shape":[{cw},{ch}],"strides_samples":[82,{cw},{cw}],"subsampling":[{sub},{sub}],"lag":{lag},"planes":"{planes}","scratch":"{allocation}","mutable_state":"replace three complete planes","pixels_per_call":{}"#,
                82 * 73 + 2 * cw * ch
            );
            let mut out = GrainTemplates::default();
            if !cold {
                (out.y, out.cb, out.cr) = (
                    vec![i16::MIN; 82 * 73],
                    vec![i16::MIN; cw * ch],
                    vec![i16::MIN; cw * ch],
                );
            }
            let input = fingerprint(
                model_fingerprint(&model).to_le_bytes().into_iter().chain(
                    out.y
                        .iter()
                        .chain(&out.cb)
                        .chain(&out.cr)
                        .flat_map(|val| val.to_le_bytes()),
                ),
            );
            let work = Work::new(label.clone(), depth, &layout, input);
            let route = format!(
                "film-grain.template.{}",
                selection.1.without_avx512().kind()
            );
            checked_case(
                &label,
                &work.fixture(selection, (&route, KernelSource::Composite)),
                &mut out,
                |out| {
                    if cold {
                        *out = GrainTemplates::default();
                    }
                    generate_grain(
                        simd,
                        black_box(&grain),
                        sub,
                        sub,
                        depth,
                        range(depth),
                        black_box(out),
                    )
                },
                |out, result| {
                    result.unwrap();
                    let want = scalar_templates(&grain, sub, sub, depth, range(depth));
                    assert_eq!(
                        (&out.y, &out.cb, &out.cr, out.chroma_width),
                        (&want.y, &want.cb, &want.cr, want.chroma_width),
                        "{label}"
                    );
                },
            );
        }
    }
}

fn stripes<S: Simd>(simd: S, selection: Selection, depth: u8) {
    let geom = GrainGeometry {
        widths: [65, 33, 33],
        heights: [49, 25, 25],
        bit_depth: depth,
        sub_x: 1,
        sub_y: 1,
    };
    for (width, overlap, active) in [
        (16, false, [true; 3]),
        (32, true, [true; 3]),
        (16, true, [true, false, true]),
    ] {
        let planes = if active[1] { "yuv" } else { "yv" };
        let label = format!("film-grain/stripe/{depth}bit/{width}/overlap-{overlap}/{planes}");
        if !selected_case(&label) {
            continue;
        }
        let mut model = film_grain_model();
        (model.film_grain_block_size, model.overlap_flag) = (width == 32, overlap);
        let grain = ActiveFilmGrain {
            model: &model,
            grain_seed: SEED,
        };
        let src = scalar_templates(&grain, 1, 1, depth, range(depth));
        let mut out = Stripe::new(&geom.widths, width, 1, 1);
        out.samples.fill(i16::MIN);
        let layout = format!(
            r#""shape":[65,49],"subsampling":[1,1],"line":1,"block_width":{width},"overlap":{overlap},"active":"{planes}","strides_samples":{:?},"plane_offsets":{:?},"guard":{},"mutable_state":"replace active blocks, preserve padding and inactive planes""#,
            out.widths,
            out.offsets,
            i16::MIN
        );
        let input = fingerprint(
            model_fingerprint(&model).to_le_bytes().into_iter().chain(
                src.y
                    .iter()
                    .chain(&src.cb)
                    .chain(&src.cr)
                    .chain(&out.samples)
                    .flat_map(|val| val.to_le_bytes()),
            ),
        );
        let work = Work::new(label.clone(), depth, &layout, input);
        let route = format!("film-grain.stripe.{}", selection.1.without_avx512().kind());
        let run = |out: &mut Stripe| {
            fill_stripe(
                simd,
                black_box(out),
                1,
                &geom,
                active,
                width,
                &grain,
                black_box(&src),
                range(depth),
            );
        };
        checked_case(
            &label,
            &work.fixture(selection, (&route, KernelSource::Composite)),
            &mut out,
            run,
            |out, ()| {
                let mut want = Stripe::new(&geom.widths, width, 1, 1);
                want.samples.fill(i16::MIN);
                reference_stripe(&mut want, 1, &geom, active, &grain, &src);
                assert_eq!(out.samples, want.samples, "{label}");
                run(&mut want);
                assert_eq!(out.samples, want.samples, "{label}: repeated stripe");
                assert_eq!(
                    (out.offsets, out.widths, out.plane_count),
                    (want.offsets, want.widths, want.plane_count)
                );
            },
        );
    }
    let label = format!("film-grain/vertical-overlap/{depth}bit/65");
    if selected_case(&label) {
        let mut rng = TestRng(u64::from(SEED));
        let bound = 1 << (depth - 1);
        let mut noise = || {
            (0..65)
                .map(|_| (rng.next() % (2 * bound) as u32) as i16 - bound)
                .collect::<Vec<_>>()
        };
        let (old, new) = (noise(), noise());
        let want: Vec<_> = old
            .iter()
            .zip(&new)
            .map(|(&a, &b)| {
                round2(27 * i32::from(a) + 17 * i32::from(b), 5)
                    .clamp(range(depth).0, range(depth).1) as i16
            })
            .collect();
        let input = fingerprint(old.iter().chain(&new).flat_map(|val| val.to_le_bytes()));
        let work = Work::new(
            label.clone(),
            depth,
            r#""shape":[65,1],"weights":[27,17],"output_offset":1,"guard":-32768,"mutable_state":"overwrite","pixels_per_call":65"#,
            input,
        );
        let route = format!("film-grain.blend.{}", selection.1.without_avx512().kind());
        rows::guarded(
            true,
            &work,
            selection,
            (
                &route,
                KernelSource::generic(selection.1.without_avx512().kind().as_str()),
            ),
            &want,
            i16::MIN,
            |dst| {
                blend_noise_row(
                    simd,
                    selection.1,
                    dst,
                    black_box(&old),
                    black_box(&new),
                    [27, 17],
                    range(depth),
                );
                Ok(())
            },
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_film_grain() {
    let selection = policy_and_backend();
    splot_core::with_simd!(selection.1, simd => {
        for depth in [8, 10] {
            templates(simd, selection, depth);
            stripes(simd, selection, depth);
        }
        for len in [7, 65] {
            rows::scaling::<_, u8>(true, simd, selection, 8, len);
            rows::scaling::<_, u16>(true, simd, selection, 10, len);
        }
    });
}
