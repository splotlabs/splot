// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::optflow::LumaReference;
use super::super::tests::{frame_for, workspace_for};
use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::pipeline::frame_progress::PublishedFrame;
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::prediction::inter::reference::{HeldFrameSamples, ReferencePlanes};
use splot_recon::{BitDepth, DecodedFrame, PixelFormat};
use std::hint::black_box;

const WIDTH: usize = 64;
const HEIGHT: usize = 48;

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    const fn mv(row: i32, col: i32) -> MotionVector { MotionVector { row, col } }
    fn frame<T: ReconSample>(bit_depth: BitDepth, luma: Vec<u16>) -> DecodedFrame<T> {
        let s = |v: u16| T::try_from_u16(v).unwrap();
        let chroma = vec![s(64); (WIDTH / 2) * (HEIGHT / 2)];
        frame_for(bit_depth, PixelFormat::Yuv420, WIDTH, HEIGHT, luma.into_iter().map(s).collect(), chroma.clone(), chroma)
    }
    fn reference<T: ReconSample>(bit_depth: BitDepth, edits: &[(usize, usize, u16)]) -> DecodedFrame<T> {
        let max = usize::from(bit_depth.max_sample());
        let mut luma: Vec<u16> = (0..WIDTH * HEIGHT).map(|i| ((i * 37 + i / WIDTH * 11) % (max / 2)) as u16).collect();
        for &(x, y, delta) in edits { luma[y * WIDTH + x] += delta; }
        frame(bit_depth, luma)
    }
    fn ramp<T: ReconSample>(bit_depth: BitDepth, dx: usize) -> DecodedFrame<T> {
        frame(bit_depth, (0..WIDTH * HEIGHT).map(|i| (2 * (i % WIDTH + dx) + i / WIDTH) as u16).collect())
    }
    #[derive(Clone, Copy)]
    struct Case { mv: MotionVector, search: bool, refine: bool, threshold: Option<u32>, fast: bool }
    const fn case(row: i32, col: i32, search: bool, refine: bool, threshold: Option<u32>, fast: bool) -> Case {
        Case { mv: mv(row, col), search, refine, threshold, fast }
    }
    fn unit_block<T: ReconSample>(references: [ReferenceSamples<'_, T>; 2], rect: McBlockRect, mvs: [MotionVector; 2], c: Case) -> CompoundMcBlock<'_, T> {
        CompoundMcBlock::new(references, rect, mvs, InterpolationFilter::EightTap, CompoundBlend::default())
            .with_optflow(Some([1, -1]), c.threshold).with_refinemv(c.refine).with_refinemv_search(c.search)
    }
    fn check_at<T: ReconSample>(references: [ReferenceSamples<'_, T>; 2], y: usize, c: Case) {
        let mut ws = workspace_for::<T>(references[0].info().bit_depth(), PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        let (offset, at, mvs) = (ByteOffset::new(0), [16, y as i32], [c.mv; 2]);
        let block = unit_block(references, McBlockRect::from_luma_rect(16, y, 8, 8), mvs, c);
        let (fast, full) = crate::test_support::with_auto_backend!(backend => {
            let fast = TipFullpelViews::new(&sink, &block, (at, mvs), offset).unwrap().motion_cell(backend, &sink, &block, (at, mvs));
            let luma = LumaReference::pair(sink.info(), &block, offset);
            let full = if block.search_refinemv && search_range_allowed(mvs) {
                tip_refinemv_optflow_motion_cell(backend, &block, (at, mvs), &mut TipSearchScratch::default(), &luma, &mut Default::default()).unwrap().unwrap()
            } else {
                super::super::optflow::tip_unit_motion_cell(backend, &block, (at, mvs), &luma).unwrap()
            };
            (fast, full)
        });
        assert_eq!(fast.is_some(), c.fast);
        if let Some(fast) = fast { assert_eq!(fast, full); }
    }
    fn scalar_tip_sad(a: &[u16; 256], b: &[u16; 256]) -> u32 {
        (2..14).step_by(2).flat_map(|y| (2..14).map(move |x| y * 16 + x)).map(|at| u32::from(a[at].abs_diff(b[at]))).sum()
    }
    fn window_params(x0: i32, y0: i32, (hp, vp): (i32, i32), bit_depth: BitDepth) -> SubpelPredictParams {
        SubpelPredictParams { interp: InterpolationFilter::Bilinear, w: 8, h: 8, start_x: (x0 << 10) + (hp << 6), start_y: (y0 << 10) + (vp << 6), step_x: 1024, step_y: 1024, first_x: x0 - 3, last_x: x0 + 11, first_y: y0 - 3, last_y: y0 + 11, bit_depth }
    }
    fn partly_published(rows: usize) -> (RefFrameSlot<u8>, FrameSlotWriter<u8>) {
        let tex = reference::<u8>(BitDepth::Eight, &[]);
        let (slot, writer) = RefFrameSlot::pending(tex.info()).unwrap();
        let progress = writer.progress_handle();
        progress.begin(&[(0, rows), (rows, HEIGHT)]).unwrap();
        let mut lease = progress.direct_stripe(0).unwrap();
        let mut target = lease.take_target().unwrap();
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let (src, mut dst) = (tex.plane(plane).unwrap(), target.take(plane).unwrap());
            let (w, ds) = (dst.width(), dst.stride());
            for (r, d) in dst.u8_samples_mut().unwrap().chunks_exact_mut(ds).enumerate() {
                d[..w].copy_from_slice(&src.samples()[r * src.stride_samples()..r * src.stride_samples() + w]);
            }
        }
        assert!(lease.submit());
        (slot, writer)
    }
    fn check_fullpel_depth<T: ReconSample>(bd: BitDepth) {
        let shift = u16::from(bd.bits() - 8);
        let still = [reference::<T>(bd, &[]), reference::<T>(bd, &[])];
        let chk = |refs: &[DecodedFrame<T>; 2], c: Case| check_at(refs.each_ref().map(ReferencePlanes::settled), 16, c);
        for c in [
            case(0, 0, true, true, Some(6), true), case(0, 0, false, true, Some(6), true), case(0, 0, false, false, Some(6), true),
            case(0, 0, true, true, None, true), case(0, 0, false, true, None, true), case(0, 0, false, false, None, true),
            case(0, 4, true, true, Some(6), false), case(0, 4, false, false, Some(6), false),
            case(-8, -14 * 8, true, true, Some(6), true), case(-8, -15 * 8, true, true, Some(6), false),
            case(8, -16 * 8, false, true, Some(6), true), case(8, -17 * 8, false, true, Some(6), false),
            case(-16, 0, false, false, Some(6), true), case(23 * 8, 38 * 8, true, true, Some(6), true),
            case(23 * 8, 39 * 8, true, true, Some(6), false), case(24 * 8, 38 * 8, true, true, Some(6), true),
            case(-17 * 8, 0, true, true, Some(6), true), case(-40 * 8, 8, true, true, None, true),
            case(0, 40 * 8, false, true, Some(6), true), case(0, 41 * 8, false, false, Some(6), false),
            case(28 * 8, 0, false, true, Some(6), true), case(-19 * 8, 0, false, false, None, true),
        ] { chk(&still, c); }
        for d in [5u16, 6] {
            let refs = [reference::<T>(bd, &[]), reference::<T>(bd, &[(19, 17, d << shift)])];
            chk(&refs, case(0, 0, true, true, Some(6), true));
            chk(&refs, case(0, 0, false, true, Some(6), true));
        }
        let refs = [ramp::<T>(bd, 0), ramp::<T>(bd, 1)];
        for t in [Some(6), None] { chk(&refs, case(0, 0, true, true, t, true)); }
        for (ref_, t) in [(true, Some(6)), (false, Some(6)), (false, None)] {
            for row in [0, -19 * 8, 28 * 8] { chk(&refs, case(row, 0, false, ref_, t, true)); }
        }
        for (tot, fast) in [(328u16, true), (329, false)] {
            let refs = [reference::<T>(bd, &[]), reference::<T>(bd, &[(14, 14, 128 << shift), (16, 14, 128 << shift), (18, 14, (tot - 256) << shift)])];
            chk(&refs, case(0, 0, true, true, Some(6), fast));
        }
        let mut ws = workspace_for::<T>(bd, PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        for r in &[reference::<T>(bd, &[]), ramp::<T>(bd, 3)] {
            for (x, y, v) in [(16, 8, mv(3, 5)), (0, 0, mv(-9, -13)), (40, 24, mv(7, -1)), (8, 16, mv(-44, 60)), (24, 16, mv(0, 0))] {
                let (block, area, mut whole, mut centre) = (([x, y], [24; 2]), Some((v, [16; 2])), [0u16; 576], [u16::MAX; 576]);
                let luma = LumaReference::new(sink.info(), ReferencePlanes::settled(r), ByteOffset::new(0));
                crate::test_support::with_auto_backend!(backend => {
                    super::super::optflow::initial_luma_prediction::<_, 0>(backend, &luma, block, v, area, &mut whole).unwrap();
                    super::super::optflow::initial_luma_prediction::<_, 2>(backend, &luma, block, v, area, &mut centre).unwrap();
                });
                for (i, (&w, &c)) in whole.iter().zip(&centre).enumerate() {
                    let inside = (2..22).contains(&(i / 24)) && (2..22).contains(&(i % 24));
                    assert_eq!(c, if inside { w } else { u16::MAX });
                }
            }
        }
    }
    fn check_unit_prediction<T: ReconSample>(samples: &[T], bd: BitDepth) {
        let view = PlaneSlice::from_contiguous(samples, 40, 36).unwrap();
        crate::test_support::with_auto_backend!(backend => {
            for (x0, y0) in [(0, 0), (9, 4), (31, 27)] {
                for (hp, vp) in (0..16).flat_map(|a| (0..16).map(move |b| (a, b))) {
                    let p = window_params(x0, y0, (hp, vp), bd);
                    let (mut want, mut got) = ([0u16; 64], [0x5a5au16; 64]);
                    splot_recon::subpel_predict_block_strided_into_with(backend, &view, &p, &mut want, 8).unwrap();
                    assert!(predict_bilinear(backend, &view, &p, &mut got));
                    assert_eq!(got, want);
                }
            }
            let mut tight = window_params(9, 4, (3, 5), bd);
            tight.last_x = 16;
            for bad in [tight, window_params(32, 4, (3, 5), bd), window_params(-1, 4, (3, 5), bd)] {
                assert!(!predict_bilinear(backend, &view, &bad, &mut [0; 64]));
            }
        });
    }
    fn timing_window<T: ReconSample>(depth: BitDepth) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let samples: Vec<_> = (0..40 * 36).map(|i| T::try_from_u16((i * 73 + i / 40 * 13) as u16 & depth.max_sample()).unwrap()).collect();
        let view = PlaneSlice::from_contiguous(&samples, 40, 36).unwrap();
        for rejected in [false, true] {
            let (x, y) = (if rejected { -2 } else { 5 }, 3);
            let params = window_params(x, y, (3, 5), depth);
            let op = match (rejected, T::u8_slice(&[]).is_some()) { (true, _) => "border-rejected", (false, true) => "recon-u8", _ => "local-unclamped" };
            let (label, id) = (format!("refinemv/window/{depth:?}/8x8/{op}"), format!("refinemv.window.{op}.{}.{}", T::TYPE_NAME, backend.kind()));
            let descriptor = format!(r#"{{"version":1,"operation":"refinemv.window","shape":[8,8],"source":[40,36],"origin":[{x},{y}],"phase":[3,5],"bounds":[{},{},{},{}],"bit_depth":{},"sample_type":"{}","blocks_per_call":1,"parity":true}}"#, params.first_x, params.first_y, params.last_x, params.last_y, depth.bits(), T::TYPE_NAME);
            let fp = fingerprint(samples.iter().flat_map(|s| s.to_u16().to_le_bytes()).chain([x, y, params.first_x, params.last_x, params.first_y, params.last_y].into_iter().flat_map(i32::to_le_bytes)));
            let fixture = Fixture { workload_id: &label, descriptor: &descriptor, input_fingerprint: fp, implementation: &id, source: KernelSource::Composite, requested_policy: policy.as_str(), resolved_backend: resolved.name(), production_dispatch: true };
            checked_case(
                &label, &fixture, [0xa55a; 66].as_mut_slice(),
                |dst| predict_bilinear(backend, black_box(&view), black_box(&params), &mut dst[1..=64]),
                |dst, accepted| {
                    assert_eq!(accepted, !rejected, "{label}");
                    assert_eq!((dst[0], dst[65]), (0xa55a, 0xa55a));
                    for (i, &sample) in dst[1..=64].iter().enumerate() {
                        let read = |dx: usize, dy: usize| u32::from(samples[(3 + i / 8 + dy) * 40 + 5 + i % 8 + dx].to_u16());
                        let expected = if accepted { ((read(0, 0) * 143 + read(1, 0) * 33 + read(0, 1) * 65 + read(1, 1) * 15 + 128) >> 8) as u16 } else { 0xa55a };
                        assert_eq!(sample, expected, "{label} sample {i}");
                    }
                },
            );
        }
    }
    fn timing_tip_sad<T: ReconSample>(depth: BitDepth) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let pattern = |i: usize| ((i * 73 + i / 16 * 117 + 29) as u16) & depth.max_sample();
        let (a, b): ([u16; 256], [u16; 256]) = (core::array::from_fn(pattern), core::array::from_fn(|i| pattern(i + 2)));
        let typed = [a, b].map(|row| row.map(|x| T::try_from_u16(x).unwrap()));
        let planes = typed.each_ref().map(|p| PlaneSlice::from_contiguous(p, 16, 16).unwrap());
        let views = TipFullpelViews { views: planes.each_ref(), last: [(15, 15); 2], shift: u32::from(depth.bits() - 8), max_sample: depth.max_sample() };
        let spans = views.spans([2; 2], [[2, 4, 6, 8, 10, 12]; 2], 12).unwrap();
        let digest = fingerprint(a.iter().chain(&b).flat_map(|x| x.to_le_bytes()));
        let (label, id) = (format!("tip/search/{depth:?}/center"), format!("tip.search.rows.{}", backend.kind()));
        let descriptor = format!(r#"{{"version":1,"operation":"tip.search.center","bit_depth":{},"shape":[12,6],"source_stride":16,"candidates":1,"center":[2,2],"displacement":[0,0],"storage":"{}","samples_per_call":72,"parity":true}}"#, depth.bits(), T::TYPE_NAME);
        let fixture = Fixture { workload_id: &label, descriptor: &descriptor, input_fingerprint: digest, implementation: &id, source: KernelSource::Composite, requested_policy: policy.as_str(), resolved_backend: resolved.name(), production_dispatch: true };
        checked_case(&label, &fixture, &mut (), |()| center_sad(backend, black_box(&spans), depth.max_sample()), |(), got| assert_eq!(got, scalar_tip_sad(&a, &b), "{label}"));
    }
}

test_fns! {
    fn tip_row_sads_match_scalar_oracle() {
        fn check_rows<T: ReconSample>(backend: splot_core::simd::SimdBackend, a: &[u16; 256], b: &[u16; 256], max: u16) {
            let typed = [a, b].map(|block| block.map(|v| T::try_from_u16(v).unwrap()));
            let rows = typed.each_ref().map(|block| core::array::from_fn(|row| &block[(2 + 2 * row) * 16 + 2..][..12]));
            assert_eq!(center_sad(backend, &rows, max), scalar_tip_sad(a, b));
        }
        crate::test_support::with_auto_backend!(backend => {
            let mut seed = 0xd1b5_4a32u32;
            for max in [255u16, 1023] {
                let mut sample = || { seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (seed >> 16) as u16 & max };
                let check = |a: &[u16; 256], b: &[u16; 256]| {
                    check_rows::<u16>(backend, a, b, max);
                    if max == 255 { check_rows::<u8>(backend, a, b, max); }
                };
                check(&[0; 256], &[max; 256]);
                check(&[max; 256], &[0; 256]);
                for _ in 0..400 { check(&core::array::from_fn(|_| sample()), &core::array::from_fn(|_| sample())); }
            }
        });
    }

    fn tip_fullpel_published_guards_and_bilinear_window() {
        check_fullpel_depth::<u8>(BitDepth::Eight);
        check_fullpel_depth::<u16>(BitDepth::Ten);
        let (slot, _writer) = partly_published(24);
        let published = PublishedFrame::of_slot(&slot).unwrap();
        let r = ReferencePlanes::leaked(HeldFrameSamples::Filtering(published));
        for search in [true, false] { check_at([r; 2], 8, case(0, 0, search, true, Some(6), true)); }
        let mut ws = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        let (first, past, still) = ([16, 8], [16, 16], [mv(0, 0); 2]);
        let block = unit_block([r; 2], McBlockRect::from_luma_rect(16, 8, 8, 8), still, case(0, 0, false, true, Some(6), true));
        let views = TipFullpelViews::new(&sink, &block, (first, still), ByteOffset::new(0)).unwrap();
        for mvs in [[mv(8, 0); 2], [mv(0, 0), mv(8, 0)]] {
            assert_eq!(crate::test_support::with_auto_backend!(b => views.motion_cell(b, &sink, &block, (past, mvs))), None);
        }
        let info = ws.info();
        let predict = |y: i32| {
            let (luma, mut out) = (LumaReference::new(info, r, ByteOffset::new(0)), [0u16; 64]);
            crate::test_support::with_auto_backend!(b => super::super::optflow::initial_luma_prediction::<_, 0>(b, &luma, ([16, y], [8; 2]), mv(3, 5), None, &mut out))
        };
        assert!(predict(8).is_ok() && predict(24).is_err());

        let wide: Vec<u16> = (0..40 * 36).map(|i| ((i * 7919 + i / 40 * 104_729) % 1024) as u16).collect();
        check_unit_prediction(&wide, BitDepth::Ten);
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_search_window() {
    timing_window::<u8>(BitDepth::Eight);
    timing_window::<u16>(BitDepth::Ten);
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_search_sad() {
    timing_tip_sad::<u8>(BitDepth::Eight);
    timing_tip_sad::<u16>(BitDepth::Ten);
}
