// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::headers::film_grain::FilmGrainModel;
use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;

use super::template::tests::scalar_templates;
use super::{
    ActiveFilmGrain, GrainBlock, GrainGeometry, SCALING_LUT_LEN, Stripe, apply_film_grain,
    apply_film_grain_into_with, init_scaling_lut, output_ranges, plane_axis_lengths, round2,
    scale_lut, scaling_points_for_plane, stripe_count, stripe_row_slice,
};
use crate::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, Plane,
    PlaneRect, PlaneSize, ReconSample,
};

mod registered;
#[cfg(target_arch = "x86_64")]
mod registered_wide;

pub(super) fn build_model(
    rng: &mut TestRng,
    lag: u8,
    pts: [bool; 3],
    from_luma: bool,
    fill: u8,
) -> FilmGrainModel {
    let mut m = film_grain_model();
    (m.ar_coeff_lag, m.chroma_scaling_from_luma) = (lag, from_luma);
    (m.num_y_points, m.num_cb_points, m.num_cr_points) =
        (pts[0].into(), pts[1].into(), pts[2].into());
    m.grain_scale_shift = (rng.next() % 4) as u8;
    let ytaps = 2 * usize::from(lag) * (usize::from(lag) + 1);
    let mut coeffs = |active: bool, count: usize| -> Vec<i32> {
        (0..if active { count } else { 0 })
            .map(|i| match fill {
                0 => (rng.next() % 256) as i32 - 128,
                1 => {
                    if i & 1 == 0 {
                        -128
                    } else {
                        127
                    }
                }
                2 => 127,
                _ => -128,
            })
            .collect()
    };
    let ctaps = ytaps + usize::from(pts[0]);
    m.ar_coeffs_y = coeffs(pts[0], ytaps);
    m.ar_coeffs_cb = coeffs(pts[1] || from_luma, ctaps);
    m.ar_coeffs_cr = coeffs(pts[2] || from_luma, ctaps);
    m
}

pub(super) struct TestRng(pub(super) u64);

impl TestRng {
    pub(super) fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }
}

pub(super) fn film_grain_model() -> FilmGrainModel {
    let bytes =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");
    let ParsedBitstream::Ivf(stream) = parse_bitstream_partial(bytes) else {
        panic!("film-grain fixture must be IVF");
    };
    let obu = stream.frames[0]
        .obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::FilmGrain)
        .unwrap();
    let PayloadStatus::Parsed(ParsedObu::FilmGrain(grain)) = obu.payload_status().unwrap() else {
        panic!("film-grain fixture must contain a parsed model");
    };
    grain.models[0].model.clone()
}

fn plane<T: ReconSample>(w: usize, h: usize, samples: Vec<T>) -> Plane<T> {
    Plane::from_vec(
        PlaneSize::new(w, h).unwrap(),
        w,
        PlaneRect::new(0, 0, w, h).unwrap(),
        samples,
    )
    .unwrap()
}

#[expect(clippy::many_single_char_names)]
fn frame_at_depth<T: ReconSample>(
    w: usize,
    h: usize,
    fmt: PixelFormat,
    bd: BitDepth,
    samples: &[u16],
) -> DecodedFrame<T> {
    let conv = |s: &[u16]| {
        s.iter()
            .copied()
            .map(T::try_from_u16)
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
    };
    let luma_size = PlaneSize::new(w, h).unwrap();
    let y = plane(w, h, conv(&samples[..w * h]));
    let (u, v) = if let Some(cs) = fmt.chroma_size(luma_size).unwrap() {
        let len = cs.width() * cs.height();
        (
            Some(plane(
                cs.width(),
                cs.height(),
                conv(&samples[w * h..w * h + len]),
            )),
            Some(plane(
                cs.width(),
                cs.height(),
                conv(&samples[w * h + len..w * h + 2 * len]),
            )),
        )
    } else {
        (None, None)
    };
    let info = DecodedFrameInfo::new(
        OutputIndex::new(7),
        bd,
        fmt,
        luma_size,
        PlaneRect::new(0, 0, w, h).unwrap(),
    )
    .unwrap();
    DecodedFrame::try_new(info, FramePlanes::new(y, u, v)).unwrap()
}

fn sample_count(w: usize, h: usize, fmt: PixelFormat) -> usize {
    fmt.chroma_size(PlaneSize::new(w, h).unwrap())
        .unwrap()
        .map_or(w * h, |c| w * h + 2 * c.width() * c.height())
}

fn output_samples<T: ReconSample>(f: &DecodedFrame<T>) -> Vec<u16> {
    [Some(f.y()), f.u(), f.v()]
        .into_iter()
        .flatten()
        .flat_map(Plane::visible_rows)
        .flatten()
        .copied()
        .map(ReconSample::to_u16)
        .collect()
}

fn reference_stripe(
    stripe: &mut Stripe,
    line: usize,
    geometry: &GrainGeometry,
    active: [bool; 3],
    grain: &ActiveFilmGrain<'_>,
    templates: &super::GrainTemplates,
) {
    let large = usize::from(grain.model.film_grain_block_size);
    let width = 16 << large;
    let line_seed = line * (width / 16);
    let seed = (((line_seed * 37 + 178) & 255) << 8) | ((line_seed * 173 + 105) & 255);
    let mut register = grain.grain_seed ^ seed as u16;
    let mut clock = || {
        let bit = ((register & 0x100b).count_ones() & 1) as u16;
        register = (register >> 1) | (bit << 15);
        usize::from(register >> 7)
    };
    let mut offset = || {
        let value = clock();
        for _ in 0..3 {
            clock();
        }
        (value * (3 - large)) >> 6
    };
    let bound = 1 << (geometry.bit_depth - 1);
    for left in (0..geometry.widths[0]).step_by(width) {
        let (y, x) = (offset(), offset());
        for (p, &enabled) in active[..stripe.plane_count].iter().enumerate() {
            if !enabled {
                continue;
            }
            let sx = if p == 0 { 0 } else { geometry.sub_x };
            let sy = if p == 0 { 0 } else { geometry.sub_y };
            let (src, pitch) = match p {
                0 => (&templates.y, super::LUMA_GRAIN_WIDTH),
                1 => (&templates.cb, templates.chroma_width),
                _ => (&templates.cr, templates.chroma_width),
            };
            let top = if sy == 0 { 9 + 2 * y } else { 6 + y };
            let start = if sx == 0 { 9 + 2 * x } else { 6 + x };
            let stride = stripe.widths[p];
            let dst = stripe.plane_mut(p);
            for row in 0..(width + 2) >> sy {
                for col in 0..(width + 2) >> sx {
                    let slot = &mut dst[row * stride + (left >> sx) + col];
                    let sample = src[(top + row) * pitch + start + col];
                    *slot = if grain.model.overlap_flag && left > 0 && col < 2 >> sx {
                        let (old, new) = match (sx, col) {
                            (1, _) => (23, 22),
                            (0, 0) => (27, 17),
                            _ => (17, 27),
                        };
                        round2(i32::from(*slot) * old + i32::from(sample) * new, 5)
                            .clamp(-bound, bound - 1) as i16
                    } else {
                        sample
                    };
                }
            }
        }
    }
}

fn reference_output<T: ReconSample>(
    frame: &DecodedFrame<T>,
    model: &FilmGrainModel,
    seed: u16,
) -> Vec<u16> {
    let grain = ActiveFilmGrain {
        model,
        grain_seed: seed,
    };
    let bd = frame.bit_depth().bits();
    let fmt = frame.pixel_format();
    let (w, h) = (
        frame.y().visible_size().width(),
        frame.y().visible_size().height(),
    );
    let (sub_x, sub_y) = (
        usize::from(fmt.subsampling_x()),
        usize::from(fmt.subsampling_y()),
    );
    let geom = GrainGeometry {
        widths: plane_axis_lengths(w, sub_x),
        heights: plane_axis_lengths(h, sub_y),
        sub_x,
        sub_y,
        bit_depth: bd,
    };
    let np = fmt.num_planes();
    let range = (-(1 << (bd - 1)), (1 << (bd - 1)) - 1);
    let templates = scalar_templates(&grain, sub_x, sub_y, bd, range);
    let luma_size = if model.film_grain_block_size { 32 } else { 16 };
    let mut stripes = [0, 1].map(|_| Stripe::new(&geom.widths[..np], luma_size, sub_x, sub_y));
    let mut noise: Vec<Vec<Vec<i32>>> = (0..np).map(|_| Vec::new()).collect();
    for ln in 0..stripe_count(h, luma_size) {
        let cur = ln & 1;
        reference_stripe(&mut stripes[cur], ln, &geom, [true; 3], &grain, &templates);
        for (p, n) in noise.iter_mut().enumerate() {
            let sy = if p > 0 { sub_y } else { 0 };
            let shift = 4 + usize::from(model.film_grain_block_size) - sy;
            let sw = stripes[cur].widths[p];
            for i in 0..1 << shift {
                if (ln << shift) + i >= geom.heights[p] {
                    break;
                }
                let row = stripe_row_slice(stripes[cur].plane(p), sw, i, geom.widths[p]);
                let old_row = i + (luma_size >> sy);
                let blend = model.overlap_flag && ln > 0 && i < if sy == 0 { 2 } else { 1 };
                n.push(
                    row.iter()
                        .enumerate()
                        .map(|(x, &g)| {
                            let g = i32::from(g);
                            if !blend {
                                return g;
                            }
                            let old = i32::from(stripes[cur ^ 1].plane(p)[old_row * sw + x]);
                            let (wo, wn) = match (sy, i) {
                                (0, 0) => (27, 17),
                                (0, _) => (17, 27),
                                _ => (23, 22),
                            };
                            round2(old * wo + g * wn, 5).clamp(range.0, range.1)
                        })
                        .collect(),
                );
            }
        }
    }
    let (min_v, max_y, max_c) = output_ranges(&grain, bd);
    let sc_shift = model.grain_scaling_minus_8 + 8;
    let luts: Vec<[i32; SCALING_LUT_LEN]> = (0..np)
        .map(|p| {
            let mut lut = [0; SCALING_LUT_LEN];
            init_scaling_lut(scaling_points_for_plane(model, p), &mut lut);
            lut
        })
        .collect();
    let rows = |p: &Plane<T>| -> Vec<Vec<i32>> {
        p.visible_rows()
            .map(|r| r.iter().map(|s| i32::from(s.to_u16())).collect())
            .collect()
    };
    let luma = rows(frame.y());
    let mut planes = vec![luma.clone()];
    let mults = [
        (
            model.cb_luma_mult,
            model.cb_mult,
            model.cb_offset,
            model.num_cb_points,
        ),
        (
            model.cr_luma_mult,
            model.cr_mult,
            model.cr_offset,
            model.num_cr_points,
        ),
    ];
    for (idx, ch) in [frame.u(), frame.v()]
        .into_iter()
        .flatten()
        .enumerate()
        .take(np - 1)
    {
        let p = idx + 1;
        let (lm, m, off, pts) = mults[idx];
        let mut out = rows(ch);
        if pts > 0 || model.chroma_scaling_from_luma {
            for (y, row) in out.iter_mut().enumerate() {
                for (x, s) in row.iter_mut().enumerate() {
                    let (lx, ly) = (x << sub_x, y << sub_y);
                    let avg = if sub_x == 1 {
                        round2(luma[ly][lx] + luma[ly][(lx + 1).min(w - 1)], 1)
                    } else {
                        luma[ly][lx]
                    };
                    let orig = *s;
                    let merged = if model.chroma_scaling_from_luma {
                        avg
                    } else {
                        (((avg * (i32::from(lm.unwrap_or(128)) - 128)
                            + orig * (i32::from(m.unwrap_or(128)) - 128))
                            >> 6)
                            + ((i32::from(off.unwrap_or(256)) - 256) << (bd - 8)))
                            .clamp(0, (1 << bd) - 1)
                    };
                    *s = (orig
                        + round2(scale_lut(&luts[p], merged, bd) * noise[p][y][x], sc_shift))
                    .clamp(min_v, max_c);
                }
            }
        }
        planes.push(out);
    }
    if model.num_y_points > 0 {
        for (y, row) in planes[0].iter_mut().enumerate() {
            for (x, s) in row.iter_mut().enumerate() {
                *s = (*s + round2(scale_lut(&luts[0], *s, bd) * noise[0][y][x], sc_shift))
                    .clamp(min_v, max_y);
            }
        }
    }
    planes
        .into_iter()
        .flatten()
        .flatten()
        .map(|s| s as u16)
        .collect()
}

#[test]
fn film_grain_matches_oracle_across_formats_depths_and_tables() {
    let mut rng = TestRng(0x883a_71d2_04ce_b519);
    let base = film_grain_model();
    for case in 0..16usize {
        let w = [1, 15, 31, 32, 33, 63, 64, 65][case % 8];
        let h = [1, 17, 33, 48][case % 4];
        let fmt = [
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
            PixelFormat::Monochrome,
        ][case % 4];
        let mut model = base.clone();
        model.overlap_flag = case & 1 != 0;
        model.chroma_scaling_from_luma = case % 3 == 0;
        model.clip_to_restricted_range = case % 5 == 0;
        if case % 4 == 3 {
            for (i, pt) in model
                .point_y
                .iter_mut()
                .chain(&mut model.point_cb)
                .chain(&mut model.point_cr)
                .enumerate()
            {
                pt.scaling = 256 + (rng.next() % 512) + (i as u32 * 37);
            }
        }
        let seed = rng.next() as u16;
        let count = sample_count(w, h, fmt);
        for bd in [BitDepth::Eight, BitDepth::Ten] {
            let max = bd.max_sample();
            let samples: Vec<u16> = (0..count)
                .map(|i| match case % 4 {
                    0 => 0,
                    1 => max,
                    2 => {
                        if i & 1 == 0 {
                            0
                        } else {
                            max
                        }
                    }
                    _ => (rng.next() % (u32::from(max) + 1)) as u16,
                })
                .collect();
            let wide = frame_at_depth::<u16>(w, h, fmt, bd, &samples);
            let want = reference_output(&wide, &model, seed);
            let got = apply_film_grain(&wide, &model, seed).unwrap();
            assert_eq!(output_samples(&got), want, "case {case} {bd:?}");
            if bd == BitDepth::Eight {
                let narrow = frame_at_depth::<u8>(w, h, fmt, bd, &samples);
                let got8 = apply_film_grain(&narrow, &model, seed).unwrap();
                assert_eq!(output_samples(&got8), want, "case {case} u8");
            }
        }
    }
    let samples: Vec<u16> = (0..sample_count(64, 48, PixelFormat::Yuv420))
        .map(|i| (i * 19 % 256) as u16)
        .collect();
    let f = frame_at_depth::<u8>(64, 48, PixelFormat::Yuv420, BitDepth::Eight, &samples);
    let first = apply_film_grain(&f, &base, 42).unwrap();
    let ptr = first.y().samples().as_ptr();
    let spare = first.into_plane_samples();
    let second = apply_film_grain_into_with(
        crate::test_backend(),
        crate::KernelSelection::default(),
        &f,
        &base,
        42,
        spare,
    )
    .unwrap();
    assert_eq!(second.y().samples().as_ptr(), ptr);
    let mut lut = [0i32; SCALING_LUT_LEN];
    init_scaling_lut(&base.point_y, &mut lut);
    assert_eq!(scale_lut(&lut, 500, 8), lut[255]);
}

#[test]
fn grain_block_copy_matches_scalar_overlap() {
    let mut rng = TestRng(0x4242_1337);
    let template: Vec<i16> = (0..64 * 40)
        .map(|_| (rng.next() % 256) as i16 - 128)
        .collect();
    let blend: &[[i16; 2]] = &[[27, 17], [17, 27]];
    for w in [9usize, 17, 18, 34] {
        let mut got = vec![12i16; 40 * 48];
        let mut want = got.clone();
        let block = GrainBlock {
            template: &template,
            template_width: 48,
            source: 3,
            stripe_width: 40,
            target: 2,
            rows: 18,
            blend,
            range: (-128, 127),
        };
        splot_core::with_simd!(crate::test_backend(), simd => match w {
            34 => block.copy::<_, 34>(simd, &mut got),
            18 => block.copy::<_, 18>(simd, &mut got),
            17 => block.copy::<_, 17>(simd, &mut got),
            _ => block.copy::<_, 9>(simd, &mut got),
        });
        for r in 0..block.rows {
            let src = &block.template[block.source + r * block.template_width..][..w];
            let dst = &mut want[block.target + r * block.stripe_width..][..w];
            for (c, (slot, &new)) in dst.iter_mut().zip(src).enumerate() {
                *slot = match block.blend.get(c) {
                    Some(&[wo, wn]) => round2(
                        i32::from(*slot) * i32::from(wo) + i32::from(new) * i32::from(wn),
                        5,
                    )
                    .clamp(i32::from(block.range.0), i32::from(block.range.1))
                        as i16,
                    None => new,
                };
            }
        }
        assert_eq!(got, want, "width {w}");
    }
}
