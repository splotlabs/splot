// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

mod registered_atlas;
mod source_map;
use crate::{AtlasResamplingFilter as F, DataProps, Decoder, DecoderSettings, SendStatus};
use splot_core::headers::atlas_segment::AtlasMultistreamSegment;
use splot_core::simd::{SimdPolicy, resolve_backend};
use splot_core::stream_reader::TemporalUnitReader;
use splot_parallel::ThreadCount;
use splot_recon::{AtlasSample, ReconSample};

const ATLAS_ALPHA_8: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
);
const ATLAS_SIDE_BY_SIDE_10: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-atlas-multistream-side-by-side-10bit.obu"
);

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    fn view<T: ReconSample>(s: &[T], w: usize, h: usize) -> PlaneRef<'_, T> { PlaneRef::new(s, w, PlaneRect::new(0, 0, w, h).unwrap()).unwrap() }
    fn seg(id: u8, x: u32, y: u32, w: u32, h: u32) -> AtlasMultistreamSegment {
        AtlasMultistreamSegment { input_stream_id: id, top_left_pos_x: x, top_left_pos_y: y, width: w, height: h, alpha_segment_flag: false }
    }
    fn geom(size: [u32; 2], chroma: [u32; 2], depth: BitDepth, format: PixelFormat) -> Geometry {
        Geometry { size, chroma, depth, format, samples: (size[0] * size[1] + 2 * chroma[0] * chroma[1]) as usize }
    }
    fn pkey(filter: F, depth: BitDepth, (src_w, src_h): (u32, u32), (dst_w, dst_h): (u32, u32)) -> resample::PlanKey {
        resample::PlanKey { filter, depth, src_w, src_h, dst_w, dst_h }
    }
    fn global_layout(pic: &Picture) -> &AtlasLayout { pic.atlas_associations().iter().find(|a| a.scope.is_global()).and_then(|a| a.layout.as_ref()).unwrap() }
    fn comp_call<'a>(c: &'a mut AtlasCompositor, lay: &AtlasLayout, p: &[Picture]) -> Result<AtlasComposite<'a>> {
        c.compose(lay, p[0].props().pts, &[&p[0], &p[1]])
    }
    fn compose_raw(comp: &mut AtlasCompositor, lay: &AtlasLayout, pics: &[Picture]) -> Vec<u8> {
        let mut raw = Vec::new();
        comp_call(comp, lay, pics).unwrap().write_raw(pics[0].simd_backend(), &mut raw).unwrap();
        raw
    }
    fn decode_atlas_fixture(bytes: &[u8], policy: SimdPolicy) -> Vec<Picture> {
        let mut dec = Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1usize)).with_simd_policy(policy)).unwrap();
        let (mut units, mut pics, mut pts) = (TemporalUnitReader::new(bytes), Vec::new(), 0i64);
        while let Some(u) = units.next_temporal_unit().unwrap() {
            let p = DataProps::default().with_pts(pts);
            pts += 1;
            while dec.send_data(u.bytes, p).unwrap() == SendStatus::Full { pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap())); }
            pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
        }
        dec.drain();
        pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
        pics
    }
    fn sinc_f64(v: f64) -> f64 { if v == 0.0 { 1.0 } else { (std::f64::consts::PI * v).sin() / (std::f64::consts::PI * v) } }
    fn lanczos3_f32(x: f32) -> f32 {
        let sinc = |v: f32| if v == 0.0 { 1.0 } else { let p = std::f32::consts::PI * v; p.sin() / p };
        let ax = x.abs();
        if ax < 3.0 { sinc(ax) * sinc(ax * (1.0f32 / 3.0f32)) } else { 0.0 }
    }
    fn spline36_f32(x: f32) -> f32 {
        let x = x.abs();
        if x >= 3.0 { 0.0 }
        else if x < 1.0 { ((13.0 / 11.0 * x - 453.0 / 209.0) * x - 3.0 / 209.0) * x + 1.0 }
        else if x < 2.0 { let t = x - 1.0; ((-6.0 / 11.0 * t + 270.0 / 209.0) * t - 156.0 / 209.0) * t }
        else { let t = x - 2.0; ((1.0 / 11.0 * t - 45.0 / 209.0) * t + 26.0 / 209.0) * t }
    }
    fn oracle_q15(weights: &[f32]) -> Vec<i16> {
        let mut qs: Vec<f64> = weights.iter().map(|&w| (f64::from(w) * 32768.0).round().clamp(-32768.0, 32767.0)).collect();
        let mut res = 32768.0 - qs.iter().sum::<f64>();
        if res != 0.0 && !qs.is_empty() {
            let mut ord: Vec<usize> = (0..qs.len()).collect();
            ord.sort_unstable_by(|&a, &b| qs[b].abs().total_cmp(&qs[a].abs()));
            for i in ord {
                let d = if res > 0.0 { res.min(32767.0 - qs[i]) } else { res.max(-32768.0 - qs[i]) };
                (qs[i], res) = (qs[i] + d, res - d);
                if res == 0.0 { break; }
            }
        }
        qs.into_iter().map(|v| v as i16).collect()
    }
    fn oracle_weights_q15(in_n: usize, out_n: usize, filter: F) -> Vec<(usize, Vec<i16>)> {
        let func = filter.function();
        if func == ResamplingFunction::Nearest { return Vec::new(); }
        if func == ResamplingFunction::Bilinear && in_n < out_n {
            let (scale, last) = (in_n as f64 / out_n as f64, in_n - 1);
            return (0..out_n).map(|i| {
                let c = ((i as f64 + 0.5) * scale - 0.5).clamp(0.0, last as f64);
                let (l, fr) = (c.floor() as usize, c - c.floor());
                if l == last || fr == 0.0 { (l, oracle_q15(&[1.0])) } else { (l, oracle_q15(&[(1.0 - fr) as f32, fr as f32])) }
            }).collect();
        }
        let denom = 2 * out_n as i128;
        let sup = match func {
            ResamplingFunction::Bilinear => 2 * in_n as i128,
            ResamplingFunction::Lanczos3 | ResamplingFunction::Spline36 => 6 * in_n.max(out_n) as i128,
            other => unreachable!("{other:?}"),
        };
        let fscale = (1.0f64 / (in_n as f64 / out_n as f64).max(1.0)) as f32;
        (0..out_n).map(|i| {
            let cn = (2 * i as i128 + 1) * in_n as i128 - out_n as i128;
            let (lo, end) = (cn - sup, ((cn + sup + denom - 1) / denom).min(in_n as i128) as usize);
            let start = if lo < 0 { 0 } else { (lo / denom + 1) as usize };
            let vals: Vec<f64> = (start..end).map(|k| {
                let dist = (((k as i128 * denom - cn) as f64 / denom as f64) as f32).abs() * fscale;
                match func {
                    ResamplingFunction::Bilinear => (sup - (cn - k as i128 * denom).abs()) as f64,
                    ResamplingFunction::Lanczos3 => f64::from(lanczos3_f32(dist)),
                    ResamplingFunction::Spline36 => f64::from(spline36_f32(dist)),
                    _ => unreachable!(),
                }
            }).collect();
            let inv = vals.iter().sum::<f64>().recip();
            let ws: Vec<f32> = vals.iter().map(|&v| (v * inv) as f32).collect();
            match (ws.iter().position(|&w| w != 0.0), ws.iter().rposition(|&w| w != 0.0)) {
                (Some(a), Some(b)) => (start + a, oracle_q15(&ws[a..=b])),
                _ => (start, oracle_q15(&ws)),
            }
        }).collect()
    }
    fn oracle_resample(src: &[u16], (sw, sh): (usize, usize), (dw, dh): (usize, usize), f: F, bits: u8) -> Vec<u16> {
        if (sw, sh) == (dw, dh) { return src.to_vec(); }
        let max_v = (1i32 << bits) - 1;
        let conv = |cur: &[u16], base: usize, step: usize, qs: &[i16]| -> u16 {
            let acc = qs.iter().enumerate().fold(16_384i32, |a, (j, &q)| a + i32::from(cur[base + j * step]) * i32::from(q));
            (acc >> 15).clamp(0, max_v) as u16
        };
        let (mut cur, mut cw, mut ch) = (src.to_vec(), sw, sh);
        let rows_first = dw < sw && dh > sh;
        for rows in [rows_first, !rows_first] {
            if rows && cw != dw {
                let hw = oracle_weights_q15(cw, dw, f);
                cur = (0..ch).flat_map(|y| hw.iter().map(move |(st, qs)| (y * cw + st, qs))).map(|(base, qs)| conv(&cur, base, 1, qs)).collect();
                cw = dw;
            } else if !rows && ch != dh {
                let vw = oracle_weights_q15(ch, dh, f);
                cur = vw.iter().flat_map(|(st, qs)| (0..cw).map(move |x| (st * cw + x, qs))).map(|(base, qs)| conv(&cur, base, cw, qs)).collect();
                ch = dh;
            }
        }
        cur
    }
    fn run_filter<T: resample::ResampleSample + Into<u16>>(f: F, src: PlaneRef<'_, T>, dw: u32, dh: u32) -> Vec<u16> {
        let r = src.visible_rect();
        let (mut cache, mut scratch) = (resample::PlanCache::default(), Storage::default());
        let mut out = vec![T::default(); dw as usize * dh as usize];
        if (r.width(), r.height()) == (dw as usize, dh as usize) {
            for y in 0..dh as usize {
                out[y * dw as usize..][..dw as usize].copy_from_slice(&src.samples()[(r.y() + y) * src.stride_samples() + r.x()..][..r.width()]);
            }
            return out.into_iter().map(Into::into).collect();
        }
        let key = pkey(f, T::DEPTH, (r.width() as u32, r.height() as u32), (dw, dh));
        let _ = resample::estimate_plan(key).unwrap();
        cache.ensure_for_test(key).unwrap();
        resample::resample_plane(&cache, f, src, &mut out, 0, 0, dw, dh, dw as usize, &mut scratch).unwrap();
        out.into_iter().map(Into::into).collect()
    }
    fn all_eq(v: &[u16], x: u16) -> bool { v.iter().all(|&s| s == x) }
    fn check_padded<T: resample::ResampleSample + Into<u16>>(tight: &[T], lo: &[T], hi: &[T], (vw, vh): (usize, usize), st: usize, rect: PlaneRect) {
        for f in [F::BILINEAR, F::LANCZOS3] {
            for (dw, dh) in [(11u32, 9u32), (5, 3)] {
                let base = run_filter(f, view(tight, vw, vh), dw, dh);
                assert_eq!(run_filter(f, PlaneRef::new(lo, st, rect).unwrap(), dw, dh), base);
                assert_eq!(run_filter(f, PlaneRef::new(hi, st, rect).unwrap(), dw, dh), base);
            }
        }
    }
}

test_fns! {
    fn placement_alpha_background_and_validation() {
        let be = resolve_backend(SimdPolicy::Auto).unwrap();
        let g444 = geom([4, 2], [4, 2], BitDepth::Eight, PixelFormat::Yuv444);
        let mut work = Storage::default();
        let (a, b) = ([10u8, 20, 30, 40], [100u8, 110, 120, 130]);
        for (id, d) in [(PlaneId::Y, 0), (PlaneId::U, 3), (PlaneId::V, 7)] {
            let mut dst = [99u8; 8];
            for (s, data) in [(seg(9, 2, 0, 2, 2), b), (seg(4, 0, 0, 2, 2), a)] {
                render::paint(be, render::CanvasBufMut::Eight(&mut dst), render::CanvasBufMut::Eight(&mut []), &mut work, g444, id, &s, PictureSamples::Eight(view(&data.map(|n| n + d), 2, 2)), None).unwrap();
            }
            assert_eq!(dst, [10, 20, 100, 110, 30, 40, 120, 130].map(|n| n + d));
        }
        let mut dst = [99u8; 8];
        for (s, data) in [(seg(4, 1, 0, 2, 2), a), (seg(9, 2, 1, 4, 2), b)] {
            render::paint(be, render::CanvasBufMut::Eight(&mut dst), render::CanvasBufMut::Eight(&mut []), &mut work, g444, PlaneId::Y, &s, PictureSamples::Eight(view(&data, 2, 2)), None).unwrap();
        }
        assert_eq!(dst, [99, 10, 20, 99, 99, 30, 100, 100]);

        let (mut tmp, mut dst10) = ([0u16; 8], [20u16; 8]);
        let wts = [0u8, 63, 128, 93, 255, 0, 0, 0, 0, 0];
        let g420 = geom([8, 4], [4, 2], BitDepth::Ten, PixelFormat::Yuv420);
        let alpha_in = (seg(9, 2, 0, 5, 2), PictureSamples::Eight(view(&wts, 5, 2)));
        render::paint(be, render::CanvasBufMut::Ten(&mut dst10), render::CanvasBufMut::Ten(&mut tmp), &mut work, g420, PlaneId::U, &seg(4, 0, 0, 8, 4), PictureSamples::Ten(view(&[220u16; 8], 4, 2)), Some((&alpha_in.0, alpha_in.1))).unwrap();
        assert_eq!(dst10, [220, 20, 120, 219, 220, 220, 220, 220]);

        let (mut out, src) = ([0u16; 33], (0..701u16).collect::<Vec<_>>());
        for w in [1, 7, 130, 389, 1024] {
            let len = (w as usize).min(out.len());
            u16::nearest_atlas_row(be, &mut out[..len], &src, w, 0, false).unwrap();
            for (i, &s) in out[..len].iter().enumerate() { assert_eq!(s as usize, i * 701 / w as usize); }
        }

        assert_eq!(render::background(None, BitDepth::Eight), [16, 128, 128]);
        assert_eq!(render::background(None, BitDepth::Ten), [64, 512, 512]);
        assert_eq!(render::background(Some((235, 16, 16)), BitDepth::Eight), [63, 102, 240]);

        let (lim, tex) = (DecodeLimits::default(), seg(3, 0, 0, 4, 4));
        let al = AtlasMultistreamSegment { alpha_segment_flag: true, ..seg(9, 0, 0, 4, 4) };
        let al2 = AtlasMultistreamSegment { input_stream_id: 1, ..al };
        for segs in [&[al][..], &[al, al2, tex], &[tex, tex]] { assert!(matches!(validate_segments(segs, lim), Err(AtlasCompositionError::InvalidLayout))); }
        assert!(matches!(Geometry::new([u32::MAX; 2], PixelFormat::Yuv444, BitDepth::Ten, lim, true), Err(AtlasCompositionError::InvalidLayout)));
        let lim64 = lim.with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(64));
        assert!(matches!(Geometry::new([4; 2], PixelFormat::Yuv444, BitDepth::Ten, lim64, false), Err(AtlasCompositionError::Limit(_))));
        assert!(!compatible_color(DerivedColorInfo { code_points: ColorPrimariesTriple { color_primaries: 9, transfer_characteristics: 16, matrix_coefficients: 9 }, full_range: false }));
    }

    fn resampling_oracles_impulse_padding_and_spline36() {
        for (len, pos, dst, chk) in [(15usize, 12usize, 10u32, Some((5usize, 2u16))), (14, 8, 10, Some((3, 14))), (16, 13, 10, None), (10, 6, 15, Some((5, 3)))] {
            let mut src = vec![0u16; len];
            src[pos] = 1023;
            if len == 15 {
                let (sum, ws) = src.iter().enumerate().fold((0.0, 0.0), |(acc, ws), (idx, &val)| {
                    let ax = (idx as f64 - (5.5 * 1.5 - 0.5)).abs() / 1.5;
                    if ax < 3.0 { let wt = sinc_f64(ax) * sinc_f64(ax / 3.0); (acc + f64::from(val) * wt, ws + wt) } else { (acc, ws) }
                });
                assert!((sum / ws - 2.248_733).abs() < 1e-3);
            }
            let (act, ora) = (run_filter(F::LANCZOS3, view(&src, len, 1), dst, 1), oracle_resample(&src, (len, 1), (dst as usize, 1), F::LANCZOS3, 10));
            assert_eq!(act, ora);
            if let Some((idx, val)) = chk { assert_eq!(act[idx], val); }
            if len == 15 { let av = run_filter(F::LANCZOS3, view(&src, 1, len), 1, dst); assert_eq!((av[5], av), (2, ora)); }
        }
        let mut s2d = vec![0u16; 15 * 15];
        for row in 0..15 { s2d[row * 15 + 12] = 1023; }
        let a2d = run_filter(F::LANCZOS3, view(&s2d, 15, 15), 10, 10);
        assert_eq!((a2d[55], a2d), (2, oracle_resample(&s2d, (15, 15), (10, 10), F::LANCZOS3, 10)));

        let cases = [(1usize, 1usize, 7u32, 5u32), (1, 9, 5, 3), (9, 1, 3, 5), (7, 5, 13, 3), (15, 11, 10, 17), (16, 12, 8, 6), (8, 8, 8, 8)];
        for flt in [F::BILINEAR, F::LANCZOS3] {
            for (sw, sh, dw, dh) in cases {
                assert!(all_eq(&run_filter(flt, view(&vec![173u8; sw * sh], sw, sh), dw, dh), 173));
                assert!(all_eq(&run_filter(flt, view(&vec![777u16; sw * sh], sw, sh), dw, dh), 777));
                let p8: Vec<u8> = (0..sw * sh).map(|i| match i % 5 { 1 | 3 => 255, 2 => ((i * 29) % 256) as u8, _ => 0 }).collect();
                let p8u: Vec<u16> = p8.iter().map(|&v| u16::from(v)).collect();
                assert_eq!(run_filter(flt, view(&p8, sw, sh), dw, dh), oracle_resample(&p8u, (sw, sh), (dw as usize, dh as usize), flt, 8));
                let p10: Vec<u16> = (0..sw * sh).map(|i| match i % 5 { 1 | 3 => 1023, 2 => ((i * 113) % 1024) as u16, _ => 0 }).collect();
                assert_eq!(run_filter(flt, view(&p10, sw, sh), dw, dh), oracle_resample(&p10, (sw, sh), (dw as usize, dh as usize), flt, 10));
            }
        }
        let up8 = run_filter(F::LANCZOS3, view(&[16u8, 16, 16, 16, 235, 235, 235, 235], 8, 1), 16, 1);
        assert!(up8.iter().any(|&v| v < 16) && up8.iter().any(|&v| v > 235) && up8.iter().all(|&v| v <= 255));
        let up10 = run_filter(F::LANCZOS3, view(&[64u16, 64, 64, 64, 940, 940, 940, 940], 8, 1), 16, 1);
        assert!(up10.iter().any(|&v| v < 64) && up10.iter().any(|&v| v > 940) && up10.iter().all(|&v| v <= 1023));

        let ((vw, vh), (ox, oy, st, th)) = ((7usize, 5usize), (3usize, 2usize, 16usize, 10usize));
        let (mut p8l, mut p8h, mut t8) = (vec![0u8; st * th], vec![255u8; st * th], vec![0u8; vw * vh]);
        let (mut p10l, mut p10h, mut t10) = (vec![0u16; st * th], vec![1023u16; st * th], vec![0u16; vw * vh]);
        for row in 0..vh {
            for col in 0..vw {
                let (v8, v10, idx) = (((row * 37 + col * 19 + 41) % 256) as u8, ((row * 131 + col * 73 + 97) % 1024) as u16, (oy + row) * st + ox + col);
                (t8[row * vw + col], t10[row * vw + col], p8l[idx], p8h[idx], p10l[idx], p10h[idx]) = (v8, v10, v8, v8, v10, v10);
            }
        }
        let rect = PlaneRect::new(ox, oy, vw, vh).unwrap();
        check_padded(&t8, &p8l, &p8h, (vw, vh), st, rect);
        check_padded(&t10, &p10l, &p10h, (vw, vh), st, rect);

        let sp = F::from(ResamplingFunction::Spline36);
        let nyq: Vec<u16> = (0..20).map(|i| if i % 2 == 0 { 0 } else { 1000 }).collect();
        let down = run_filter(sp, view(&nyq, 20, 1), 10, 1);
        assert!(down == oracle_resample(&nyq, (20, 1), (10, 1), sp, 10) && down[2..8].iter().all(|s| (450..=550).contains(s)));
        let mut imp = vec![0u16; 15];
        imp[12] = 1023;
        assert_eq!(run_filter(sp, view(&imp, 15, 1), 10, 1), oracle_resample(&imp, (15, 1), (10, 1), sp, 10));
        let p8: Vec<u8> = (0..165).map(|i| ((i * 53 + 17) % 256) as u8).collect();
        let p8u: Vec<u16> = p8.iter().map(|&v| u16::from(v)).collect();
        assert_eq!(run_filter(sp, view(&p8, 15, 11), 10, 17), oracle_resample(&p8u, (15, 11), (10, 17), sp, 8));
    }

    fn filtered_clipping_chroma_shifts_and_cross_depth_alpha_match_full_segment_policy() {
        let be = resolve_backend(SimdPolicy::Auto).unwrap();
        let src: Vec<u16> = (0..63).map(|i| ((i * 53 + 17) % 1024) as u16).collect();
        let (full, bg, cg) = (seg(0, 6, 4, 15, 11), geom([24, 18], [24, 18], BitDepth::Ten, PixelFormat::Yuv444), geom([14, 10], [14, 10], BitDepth::Ten, PixelFormat::Yuv444));
        let (g420, g422) = (geom([14, 10], [7, 5], BitDepth::Ten, PixelFormat::Yuv420), geom([16, 6], [8, 6], BitDepth::Ten, PixelFormat::Yuv422));
        let (mut ar, mut tp, mut sc) = (Storage::default(), Storage::default(), Storage::default());
        for flt in [F::BILINEAR, F::LANCZOS3] {
            macro_rules! pf {
                ($dst:expr, $rs:expr, $g:expr, $id:expr, $seg:expr, $v:expr, $al:expr, $cache:expr) => {
                    render::paint_filtered(be, render::CanvasBufMut::Ten($dst), render::CanvasBufMut::Ten($rs), &mut ar, $g, $id, $seg, PictureSamples::Ten($v), $al, flt, $cache, &mut tp, &mut sc).unwrap();
                };
            }
            let mut cache = resample::PlanCache::default();
            cache.ensure_for_test(pkey(flt, BitDepth::Ten, (9, 7), (15, 11))).unwrap();
            let (mut big, mut clip, mut unt, mut cu) = (vec![64u16; 432], vec![64u16; 140], vec![99u16; 140], vec![512u16; 35]);
            let sv = view(&src, 9, 7);
            pf!(&mut big, &mut [], bg, PlaneId::Y, &full, sv, None, &cache);
            pf!(&mut clip, &mut [], cg, PlaneId::Y, &full, sv, None, &cache);
            for y in 0..10 { assert_eq!(&clip[y * 14..(y + 1) * 14], &big[y * 24..y * 24 + 14]); }
            pf!(&mut unt, &mut [], cg, PlaneId::Y, &seg(0, 14, 0, 15, 11), sv, None, &cache);
            assert!(all_eq(&unt, 99));
            pf!(&mut cu, &mut [], g420, PlaneId::U, &seg(0, 2, 2, 1, 4), view(&[100u16; 4], 2, 2), None, &cache);
            assert!(all_eq(&cu, 512));

            let a8: Vec<u8> = run_filter(flt, view(&[0u8, 0, 0, 255, 255, 255], 6, 1), 10, 4).into_iter().map(|v| v as u8).collect();
            let mut c2 = resample::PlanCache::default();
            c2.ensure_for_test(pkey(flt, BitDepth::Ten, (8, 4), (6, 6))).unwrap();
            let (mut dst, mut rs, ts, asg) = (vec![20u16; 48], vec![0u16; 16], seg(1, 2, 0, 12, 6), seg(0, 4, 1, 10, 4));
            pf!(&mut dst, &mut rs, g422, PlaneId::U, &ts, view(&[220u16; 32], 8, 4), Some((&asg, PictureSamples::Eight(view(&a8, 10, 4)))), &c2);
            for y in 0..6usize {
                for cx in 0..6usize {
                    let gx = 2 + (cx << 1);
                    let exp = if (1..5).contains(&y) && (4..14).contains(&gx) {
                        let a = u32::from(a8[(y - 1) * 10 + (gx - 4)]);
                        ((20 * (256 - a) + 220 * a + 128) / 256) as u16
                    } else { 220 };
                    assert_eq!(dst[y * 8 + 1 + cx], exp);
                }
            }
        }
    }

    fn compositor_filter_changes_limits_passthrough_and_prepare_filtered() {
        let (p8, p10) = (decode_atlas_fixture(ATLAS_ALPHA_8, SimdPolicy::Auto), decode_atlas_fixture(ATLAS_SIDE_BY_SIDE_10, SimdPolicy::Auto));
        let (l8, l10) = (global_layout(&p8[0]), global_layout(&p10[0]));
        let y8 = |p: &Picture| match p.plane(PlaneId::Y).unwrap() { PictureSamples::Eight(v) => v.samples().to_vec(), PictureSamples::Ten(_) => unreachable!() };
        let before_y = y8(&p8[1]);

        let mut comp = AtlasCompositor::new(DecodeLimits::default());
        assert_eq!(comp.resampling_filter(), F::NEAREST);
        let n_raw = compose_raw(&mut comp, l8, &p8);
        assert_eq!(comp.ws.plans.len(), 0);
        comp.set_resampling_filter(F::LANCZOS3);
        assert_eq!(comp.resampling_filter(), F::LANCZOS3);
        comp_call(&mut comp, l10, &p10).unwrap();
        assert_eq!(comp.ws.plans.len(), 0);
        let l_raw = compose_raw(&mut comp, l8, &p8);
        assert!(comp.ws.plans.len() > 0 && l_raw != n_raw);
        comp_call(&mut comp, l10, &p10).unwrap();
        assert_eq!(comp.ws.plans.len(), 0);
        comp_call(&mut comp, l8, &p8).unwrap();
        assert!(comp.ws.plans.len() > 0);
        comp.set_resampling_filter(F::BILINEAR);
        assert_eq!(comp.ws.plans.len(), 0);
        let b_raw = compose_raw(&mut comp, l8, &p8);
        assert!(comp.ws.plans.len() > 0 && b_raw != l_raw);
        comp.set_resampling_filter(F::NEAREST);
        assert_eq!((comp.ws.plans.len(), compose_raw(&mut comp, l8, &p8), comp.ws.plans.len()), (0, n_raw, 0));

        let lim_of = |b| DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(b));
        let mut ct = AtlasCompositor::new(lim_of(16 * 1024));
        comp_call(&mut ct, l8, &p8).unwrap();
        ct.set_resampling_filter(F::LANCZOS3);
        assert!(matches!(comp_call(&mut ct, l8, &p8), Err(AtlasCompositionError::Limit(_))));

        let tr_lim: u64 = 40 * 1024;
        let mut ctr = AtlasCompositor::new(lim_of(tr_lim));
        comp_call(&mut ctr, l10, &p10).unwrap();
        let cap10 = ctr.ws.canvas.capacity_bytes();
        assert!(cap10 >= 27_648);
        ctr.set_resampling_filter(F::BILINEAR);
        comp_call(&mut ctr, l8, &p8).unwrap();
        let ret = ctr.ws.canvas.capacity_bytes() + ctr.ws.alpha.capacity_bytes() + ctr.ws.plane_temp.capacity_bytes() + ctr.ws.alpha_plane.capacity_bytes() + ctr.ws.scale_scratch.capacity_bytes();
        assert!((ret as u64) <= tr_lim && ctr.ws.canvas.capacity_bytes() < cap10 && y8(&p8[1]) == before_y);

        let sup = F::supported();
        assert!(sup.len() >= 53 && sup[0] == F::NEAREST && F::default() == F::NEAREST);
        for (name, exp) in [("lanczos", F::LANCZOS3), ("Spline36", F::SPLINE36), ("spline_36", F::SPLINE36), ("mitchell-netravalli", F::from(ResamplingFunction::MitchellNetravalli))] {
            assert_eq!(name.parse::<F>().unwrap(), exp);
        }
        assert!(F::from(ResamplingFunction::BSpline).to_string() == "b-spline" && "not-a-filter".parse::<F>().is_err() && "".parse::<F>().is_err());
        let (f8, f10, f8s, f10s) = (vec![128u8; 192], vec![512u16; 192], vec![128u8; 80], vec![512u16; 80]);
        for &flt in &sup {
            assert_eq!(flt.to_string().parse::<F>().unwrap(), flt);
            if flt.is_nearest() { continue; }
            assert!(all_eq(&run_filter(flt, view(&f8, 16, 12), 10, 8), 128) && all_eq(&run_filter(flt, view(&f8s, 10, 8), 16, 12), 128));
            assert!(all_eq(&run_filter(flt, view(&f10, 16, 12), 10, 8), 512) && all_eq(&run_filter(flt, view(&f10s, 10, 8), 16, 12), 512));
        }

        let (AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info)) = &l8.atlas.mode_info else { unreachable!() };
        let mut frames: [Option<&Picture>; 31] = [None; 31];
        for pic in [&p8[0], &p8[1]] { frames[usize::from(pic.extended_layer_id().get())] = Some(pic); }
        let (geo, base_b) = Geometry::new_with_bytes([info.width, info.height], p8[1].pixel_format(), p8[1].bit_depth(), DecodeLimits::default(), true).unwrap();
        let (mask_b, flt, mut ret_p, mut max_t, mut sc8) = (2 * geo.size[0] as usize, F::LANCZOS3, 0u64, 0u64, 0u64);
        for (src_sz, dst_sz) in [((64, 64), (64, 48)), ((80, 64), (100, 64)), ((40, 32), (50, 32))] {
            let est = resample::estimate_plan(pkey(flt, BitDepth::Eight, src_sz, dst_sz)).unwrap();
            (ret_p, max_t, sc8) = (ret_p + est.retained_bytes, max_t.max(est.transient_bytes), sc8.max(est.scratch_samples as u64));
        }
        assert!(max_t >= 2);
        let ccap = (base_b + max_t) as usize;
        let lim = ccap as u64 + mask_b as u64 + ret_p + 6400 + 3072 + sc8 + max_t / 2;
        let mut ws = Workspace::default();
        let _ = ws.canvas.eight(ccap).unwrap();
        assert_eq!(ws.canvas.capacity_bytes(), ccap);
        prepare_filtered(&mut ws, mask_b, flt, info, &frames, geo, base_b, lim_of(lim)).unwrap();
        assert_eq!((ws.canvas.capacity_bytes(), ws.plans.len()), (0, 3));
    }
}
