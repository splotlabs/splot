// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::film_grain::{GrainTemplates, blend_noise_row, fill_stripe, generate_grain};
use crate::kernel_backend::policy_and_backend;
use crate::kernel_timing::{Fixture, checked_case, fingerprint, selected_case};
use fearless_simd::Simd;
use splot_core::simd::{ResolvedBackend, SimdPolicy};
use std::hint::black_box;

mod rows;

const SEED: u16 = 0xa53d;
type Selection = (SimdPolicy, ResolvedBackend);

struct Work {
    id: String,
    descriptor: String,
    input: u64,
    production_dispatch: bool,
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
            production_dispatch: false,
        }
    }

    fn fixture<'a>(&'a self, selection: Selection, route: &'a str) -> Fixture<'a> {
        Fixture {
            workload_id: &self.id,
            descriptor: &self.descriptor,
            input_fingerprint: self.input,
            requested_policy: selection.0.as_str(),
            resolved_backend: selection.1.name(),
            implementation: route,
            production_dispatch: self.production_dispatch,
        }
    }
}

fn model_fingerprint(model: &FilmGrainModel) -> u64 {
    let mut bytes = Vec::new();
    bytes.extend(SEED.to_le_bytes());
    bytes.extend([
        model.chroma_scaling_from_luma.into(),
        model.num_y_points,
        model.num_cb_points,
        model.num_cr_points,
        model.grain_scaling_minus_8,
        model.ar_coeff_lag,
        model.ar_coeff_shift_minus_6,
        model.grain_scale_shift,
        model.overlap_flag.into(),
        model.clip_to_restricted_range.into(),
        model.mc_identity.into(),
        model.film_grain_block_size.into(),
    ]);
    for points in [&model.point_y, &model.point_cb, &model.point_cr] {
        bytes.extend((points.len() as u64).to_le_bytes());
        for p in points {
            bytes.extend(p.value.to_le_bytes());
            bytes.extend(p.scaling.to_le_bytes());
        }
    }
    for coeffs in [&model.ar_coeffs_y, &model.ar_coeffs_cb, &model.ar_coeffs_cr] {
        bytes.extend((coeffs.len() as u64).to_le_bytes());
        bytes.extend(coeffs.iter().flat_map(|x| x.to_le_bytes()));
    }
    for v in [
        model.cb_mult.map(u16::from),
        model.cb_luma_mult.map(u16::from),
        model.cb_offset,
        model.cr_mult.map(u16::from),
        model.cr_luma_mult.map(u16::from),
        model.cr_offset,
    ] {
        bytes.push(v.is_some().into());
        bytes.extend(v.unwrap_or_default().to_le_bytes());
    }
    fingerprint(bytes)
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
            let allocation = if cold { "cold" } else { "warm" };
            let planes = if mask[1] { "yuv" } else { "y" };
            let label =
                format!("film-grain/template/{depth}bit/lag{lag}/sub{sub}/{planes}/{allocation}");
            if !selected_case(&label) {
                continue;
            }
            let cw = if sub == 1 { 44 } else { 82 };
            let ch = if sub == 1 { 38 } else { 73 };
            let layout = format!(
                r#""luma_shape":[82,73],"chroma_shape":[{cw},{ch}],"strides_samples":[82,{cw},{cw}],"subsampling":[{sub},{sub}],"lag":{lag},"planes":"{planes}","scratch":"{allocation}","mutable_state":"replace three complete planes","samples_per_call":{}"#,
                82 * 73 + 2 * cw * ch
            );
            let mut out = GrainTemplates::default();
            if !cold {
                out.y = vec![i16::MIN; 82 * 73];
                out.cb = vec![i16::MIN; cw * ch];
                out.cr = vec![i16::MIN; cw * ch];
            }
            let input = fingerprint(
                model_fingerprint(&model).to_le_bytes().into_iter().chain(
                    out.y
                        .iter()
                        .chain(&out.cb)
                        .chain(&out.cr)
                        .flat_map(|x| x.to_le_bytes()),
                ),
            );
            let work = Work::new(label.clone(), depth, &layout, input);
            let route = format!("film-grain.template.{}", selection.1.backend().kind());
            checked_case(
                &label,
                &work.fixture(selection, &route),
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
        model.film_grain_block_size = width == 32;
        model.overlap_flag = overlap;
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
                    .flat_map(|x| x.to_le_bytes()),
            ),
        );
        let work = Work::new(label.clone(), depth, &layout, input);
        let route = format!("film-grain.stripe.{}", selection.1.backend().kind());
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
            &work.fixture(selection, &route),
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
        let input = fingerprint(old.iter().chain(&new).flat_map(|x| x.to_le_bytes()));
        let work = Work::new(
            label.clone(),
            depth,
            r#""shape":[65,1],"weights":[27,17],"output_offset":1,"guard":-32768,"mutable_state":"overwrite","samples_per_call":65"#,
            input,
        );
        let route = format!("film-grain.blend.{}", selection.1.backend().kind());
        rows::guarded(&work, selection, &label, &route, &want, i16::MIN, |dst| {
            blend_noise_row(
                simd,
                dst,
                black_box(&old),
                black_box(&new),
                [27, 17],
                range(depth),
            );
            Ok(())
        });
    }
}

fn frame<T: ReconSample>(selection: Selection, depth: BitDepth) {
    let (w, h) = (65, 49);
    let bits = depth.bits();
    let label = format!("film-grain/frame/{bits}bit/{}/420/65x49", T::TYPE_NAME);
    if !selected_case(&label) {
        return;
    }
    let mut model = film_grain_model();
    model.overlap_flag = true;
    let format = PixelFormat::Yuv420;
    let mut rng = TestRng(u64::from(SEED));
    let samples: Vec<_> = (0..sample_count(w, h, format))
        .map(|_| rng.next() as u16 & depth.max_sample())
        .collect();
    let src = frame_at_depth::<T>(w, h, format, depth, &samples);
    let input = fingerprint(
        model_fingerprint(&model)
            .to_le_bytes()
            .into_iter()
            .chain(samples.iter().flat_map(|x| x.to_le_bytes())),
    );
    let layout = format!(
        r#""shape":[65,49],"sample_type":"{}","input_strides_samples":[65,33,33],"subsampling":[1,1],"output_strides_samples":[{},{},{}],"mutable_state":"new destination and scratch per call","overlap":true,"samples_per_call":{}"#,
        T::TYPE_NAME,
        crate::plane_buf::plane_stride::<T>(w).unwrap(),
        crate::plane_buf::plane_stride::<T>(33).unwrap(),
        crate::plane_buf::plane_stride::<T>(33).unwrap(),
        samples.len()
    );
    let mut work = Work::new(label.clone(), bits, &layout, input);
    work.production_dispatch = true;
    let kernels = crate::KernelSelection::of(selection.1);
    let kind = selection.1.backend().kind();
    #[cfg(target_arch = "x86_64")]
    let wide = kernels.wide().is_some() && bits <= 10;
    #[cfg(not(target_arch = "x86_64"))]
    let wide = false;
    let grain = ActiveFilmGrain {
        model: &model,
        grain_seed: SEED,
    };
    let (_, y_max, c_max) = output_ranges(&grain, bits);
    let paths = [0, 1, 2].map(|p| {
        use crate::film_grain::{ScaleTable, plane_noise};
        let Some(noise) = plane_noise(&model, p, bits, y_max, c_max) else {
            return String::from("copy");
        };
        let (table, avx512) = match noise.lut.table {
            ScaleTable::Flat(_) => ("flat", wide && p != 0),
            ScaleTable::Bytes { packed, .. } => (
                if packed.is_some() && (p != 0 || !wide) {
                    "packed"
                } else {
                    "bytes"
                },
                wide,
            ),
            ScaleTable::Wide { .. } => ("wide-table", false),
        };
        let apply = if avx512 { "avx512" } else { kind.as_str() };
        if p > 0 && table != "wide-table" {
            format!("scale-{table}-{kind}+noise-{apply}")
        } else {
            format!("{table}-{apply}")
        }
    });
    let route = format!(
        "film-grain.frame.{kind}.{}.y-{}.cb-{}.cr-{}",
        T::TYPE_NAME,
        paths[0],
        paths[1],
        paths[2]
    );
    checked_case(
        &label,
        &work.fixture(selection, &route),
        &mut (),
        |()| {
            apply_film_grain_into_with(
                selection.1.backend(),
                kernels,
                black_box(&src),
                &model,
                SEED,
                crate::FramePlaneSamples::default(),
            )
        },
        |(), result| {
            let out = result.unwrap();
            assert_eq!(
                output_samples(&out),
                reference_output(&src, &model, SEED),
                "{label}"
            );
            for plane in [Some(out.y()), out.u(), out.v()].into_iter().flatten() {
                let width = plane.visible_size().width();
                for row in plane.samples().chunks_exact(plane.stride_samples()) {
                    assert!(
                        row[width..].iter().all(|v| v.to_u16() == 0),
                        "{label}: row padding"
                    );
                }
            }
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_film_grain() {
    let selection = policy_and_backend();
    frame::<u8>(selection, BitDepth::Eight);
    frame::<u16>(selection, BitDepth::Ten);
    splot_core::with_simd!(selection.1.backend(), simd => {
        for depth in [8,10] {
            templates(simd,selection,depth);
            stripes(simd,selection,depth);
        }
        for len in [7, 65] {
            rows::scaling::<_, u8>(simd, selection, 8, len);
            rows::scaling::<_, u16>(simd, selection, 10, len);
        }
    });
}
