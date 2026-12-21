// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::optflow::LumaReference;
use super::super::tests::{frame_for, workspace_for};
use super::*;
use crate::pipeline::frame_progress::PublishedFrame;
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::prediction::inter::reference::{HeldFrameSamples, ReferencePlanes};
use splot_recon::{BitDepth, DecodedFrame, PixelFormat};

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
        let depth = if T::u8_slice(&[]).is_some() { BitDepth::Eight } else { BitDepth::Ten };
        let mut ws = workspace_for::<T>(depth, PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        let (offset, at, mvs) = (ByteOffset::new(0), [16, y as i32], [c.mv; 2]);
        let block = unit_block(references, McBlockRect::from_luma_rect(16, y, 8, 8), mvs, c);
        let [mut fast_sums, mut full_sums] = [OptflowSums::default(); 2];
        let (fast, full) = crate::test_support::with_auto_backend!(backend => {
            let luma = LumaReference::pair(sink.info(), &block, offset);
            let fast = tip_fullpel_motion_cell(backend, splot_recon::KernelSelection::default(), &block, (at, mvs), &luma, (&mut fast_sums, 0));
            let full = if block.search_refinemv && search_range_allowed(mvs) {
                tip_refinemv_optflow_motion_cell(backend, splot_recon::KernelSelection::default(), &block, (at, mvs), &mut TipSearchScratch::default(), &luma, &mut Default::default(), (&mut full_sums, 0)).unwrap().unwrap()
            } else {
                super::super::optflow::tip_unit_motion_cell(backend, &block, (at, mvs), &luma, (&mut full_sums, 0)).unwrap()
            };
            (fast, full)
        });
        assert_eq!(fast.is_some(), c.fast);
        if let Some(fast) = fast { assert_eq!((fast, fast_sums), (full, full_sums)); }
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
            case(-16, 0, false, false, Some(6), true), case(22 * 8, 38 * 8, true, true, Some(6), true),
            case(22 * 8, 39 * 8, true, true, Some(6), false), case(23 * 8, 38 * 8, true, true, Some(6), false),
            case(-14 * 8, 0, true, true, Some(6), true), case(-15 * 8, 8, true, true, None, false),
            case(0, 40 * 8, false, true, Some(6), true), case(0, 41 * 8, false, false, Some(6), false),
            case(24 * 8, 0, false, true, Some(6), true), case(25 * 8, 0, false, true, Some(6), false),
            case(-16 * 8, 0, false, false, None, true), case(-17 * 8, 0, false, false, None, false),
        ] { chk(&still, c); }
        for d in [5u16, 6] {
            let refs = [reference::<T>(bd, &[]), reference::<T>(bd, &[(19, 17, d << shift)])];
            chk(&refs, case(0, 0, true, true, Some(6), true));
            chk(&refs, case(0, 0, false, true, Some(6), true));
        }
        let refs = [ramp::<T>(bd, 0), ramp::<T>(bd, 1)];
        for t in [Some(6), None] { chk(&refs, case(0, 0, true, true, t, true)); }
        for (ref_, t) in [(true, Some(6)), (false, Some(6)), (false, None)] {
            for row in [0, -16 * 8, 24 * 8] { chk(&refs, case(row, 0, false, ref_, t, true)); }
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
                    super::super::optflow::initial_luma_prediction::<_, 0>(backend, splot_recon::KernelSelection::default(), &luma, block, v, area, &mut whole).unwrap();
                    super::super::optflow::initial_luma_prediction::<_, 2>(backend, splot_recon::KernelSelection::default(), &luma, block, v, area, &mut centre).unwrap();
                });
                for (i, (&w, &c)) in whole.iter().zip(&centre).enumerate() {
                    let inside = (2..22).contains(&(i / 24)) && (2..22).contains(&(i % 24));
                    assert_eq!(c, if inside { w } else { u16::MAX });
                }
            }
        }
    }
}

test_fns! {
    fn tip_fullpel_published_guards() {
        check_fullpel_depth::<u8>(BitDepth::Eight);
        check_fullpel_depth::<u16>(BitDepth::Ten);
        let (slot, _writer) = partly_published(24);
        let published = PublishedFrame::of_slot(&slot).unwrap();
        let r = ReferencePlanes::leaked(HeldFrameSamples::Filtering(published));
        for search in [true, false] { check_at([r; 2], 8, case(0, 0, search, true, Some(6), true)); }
        let mut ws = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        let (past, still) = ([16, 16], [mv(0, 0); 2]);
        let block = unit_block([r; 2], McBlockRect::from_luma_rect(16, 8, 8, 8), still, case(0, 0, false, true, Some(6), true));
        let luma = LumaReference::pair(sink.info(), &block, ByteOffset::new(0));
        for mvs in [[mv(8, 0); 2], [mv(0, 0), mv(8, 0)]] {
            assert_eq!(crate::test_support::with_auto_backend!(b => tip_fullpel_motion_cell(b, splot_recon::KernelSelection::default(), &block, (past, mvs), &luma, (&mut OptflowSums::default(), 0))), None);
        }
        let info = ws.info();
        let predict = |y: i32| {
            let (luma, mut out) = (LumaReference::new(info, r, ByteOffset::new(0)), [0u16; 64]);
            crate::test_support::with_auto_backend!(b => super::super::optflow::initial_luma_prediction::<_, 0>(b, splot_recon::KernelSelection::default(), &luma, ([16, y], [8; 2]), mv(3, 5), None, &mut out))
        };
        assert!(predict(8).is_ok() && predict(24).is_err());
    }
}
