// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::prediction::inter::mv_scaling::derive_plane_scaling;
use crate::prediction::inter::reference::ReferencePlanes;
use BitDepth as BD;
use InterpolationFilter as IF;
use MotionVector as MV;
use PixelFormat as PF;
use PlaneId as P;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, FramePlanes, IDENTITY_WARP_PARAMS as ID_WARP, OutputIndex,
    Plane, PlaneSize, wedge_mask_into_with,
};
use std::hint::black_box;

const PLANES: [P; 3] = [P::Y, P::U, P::V];
const Z: MV = MV::ZERO;

macro_rules! test_fns {
    ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* };
}

macro_rules! helpers {
    ($($item:item)*) => { $($item)* };
}

helpers! {
    const fn mv(row: i32, col: i32) -> MV { MV { row, col } }
    fn rc(x: usize, y: usize, w: usize, h: usize) -> McBlockRect { McBlockRect::from_luma_rect(x, y, w, h) }
    fn sgl<T: ReconSample>(r: &DecodedFrame<T>, b: McBlockRect, m: MV, i: IF) -> CompoundMcBlock<'_, T> { comp([r; 2], b, [m; 2], i, CompoundBlend::default()) }
    fn sgl0<T: ReconSample>(r: &DecodedFrame<T>, b: McBlockRect) -> CompoundMcBlock<'_, T> { sgl(r, b, Z, IF::EightTap) }
    fn warp0<T: ReconSample>(r: &DecodedFrame<T>, b: McBlockRect, p: [i32; 6]) -> CompoundMcBlock<'_, T> { sgl0(r, b).with_warp(Box::leak(Box::new([Some(p), None]))) }
    fn comp<T: ReconSample>(rs: [&DecodedFrame<T>; 2], b: McBlockRect, ms: [MV; 2], i: IF, bl: CompoundBlend) -> CompoundMcBlock<'_, T> {
        CompoundMcBlock::new(rs.map(ReferencePlanes::settled), b, ms, i, bl)
    }
    fn comp0<T: ReconSample>(rs: [&DecodedFrame<T>; 2], b: McBlockRect, bl: CompoundBlend) -> CompoundMcBlock<'_, T> {
        comp(rs, b, [Z; 2], IF::EightTap, bl)
    }
    fn dispatch<T: ReconSample>(sink: &mut CurrentFrameSurface<'_, '_, T>, p: &CompoundMcBlock<'_, T>, single: bool) {
        let (reference, mv, offset) = (p.references[0], p.mvs[0], ByteOffset::new(0));
        crate::test_support::with_auto_backend!(b => match p.warp_params[0] {
            _ if !single => predict_compound_block(b, sink, p, offset),
            Some(model) => motion_compensate_single_warp_block_into(b, sink, reference, p.rect, (mv, model), p.interp, (p.has_chroma, p.sub8x8_chroma), offset),
            None => motion_compensate_single_block_into(b, sink, reference, p.rect, mv, p.interp, p.has_chroma, offset),
        }).expect("dispatch");
    }
    fn run<T: ReconSample>(mut ws: CurrentFrameWorkspace<T>, p: CompoundMcBlock<'_, T>) -> DecodedFrame<T> {
        dispatch(&mut CurrentFrameSurface::Frame(&mut ws), &p, false);
        ws.freeze().expect("freeze")
    }
    fn run1<T: ReconSample>(mut ws: CurrentFrameWorkspace<T>, p: CompoundMcBlock<'_, T>) -> DecodedFrame<T> {
        dispatch(&mut CurrentFrameSurface::Frame(&mut ws), &p, true);
        ws.freeze().expect("freeze")
    }
    fn vis<T: ReconSample>(f: &DecodedFrame<T>, p: P) -> Vec<T> {
        f.plane(p).unwrap().visible_rows().flat_map(|r| r.iter().copied()).collect()
    }
    fn eq_planes<T: ReconSample + PartialEq + std::fmt::Debug>(a: &DecodedFrame<T>, b: &DecodedFrame<T>) {
        for p in PLANES { assert_eq!(vis(a, p), vis(b, p), "{p:?}"); }
    }
    fn eq_flat<T: ReconSample + PartialEq + std::fmt::Debug>(f: &DecodedFrame<T>, (y, u, v): (T, T, T)) {
        for (p, val) in [(P::Y, y), (P::U, u), (P::V, v)] { assert!(vis(f, p).iter().all(|&x| x == val), "{p:?}"); }
    }
    fn with_cbuf<R>(f: impl FnOnce(&mut [Vec<i32>; 2]) -> R) -> R {
        COMPOUND_PREDICTION_BUFFERS.with(|s| { let mut b = s.take().unwrap_or_default(); let out = f(&mut b); s.set(Some(b)); out })
    }
    fn reset_tls() {
        COMPOUND_PREDICTION_BUFFERS.with(|s| s.set(None));
        MC_SAMPLES_RECYCLER.with(|s| s.borrow_mut().clear());
    }
    fn shifted_refs(w: usize, h: usize) -> [DecodedFrame<u8>; 2] {
        let pat = |x, y| ((x * 19 + y * 37 + x * y * 3) % 251) as u8;
        let y0 = (0..h).flat_map(|y| (0..w).map(move |x| pat(x, y))).collect();
        let y1 = (0..h).flat_map(|y| (0..w).map(move |x| pat((x + 2).min(w - 1), y))).collect();
        let c = vec![128; w.div_ceil(2) * h.div_ceil(2)];
        [frame_for(BD::Eight, PF::Yuv420, w, h, y0, c.clone(), c.clone()), frame_for(BD::Eight, PF::Yuv420, w, h, y1, c.clone(), c)]
    }
    fn refined<T: ReconSample>(sink: &CurrentFrameSurface<'_, '_, T>, c: CompoundMcBlock<'_, T>) -> RefinedUnits {
        let mut u = RefinedUnits::default();
        crate::test_support::with_auto_backend!(b => refine_block_units(b, sink, &c, &mut u, ByteOffset::new(0))).expect("refined");
        u
    }
    fn ws(w: usize, h: usize) -> CurrentFrameWorkspace<u8> { workspace_for(BD::Eight, PF::Yuv420, w, h) }
    fn ws_fmt(fmt: PF, w: usize, h: usize) -> CurrentFrameWorkspace<u8> { workspace_for(BD::Eight, fmt, w, h) }
    pub(super) fn workspace_for<T: ReconSample>(bd: BD, fmt: PF, w: usize, h: usize) -> CurrentFrameWorkspace<T> {
        let info = DecodedFrameInfo::new(OutputIndex::new(0), bd, fmt, PlaneSize::new(w, h).unwrap(), PlaneRect::new(0, 0, w, h).unwrap()).unwrap();
        CurrentFrameWorkspace::new(info, T::default()).unwrap()
    }
    fn pat_frame(w: usize, h: usize) -> DecodedFrame<u8> {
        let cw = w.div_ceil(2) * h.div_ceil(2);
        frame_for(BD::Eight, PF::Yuv420, w, h, (0..w * h).map(|s| s as u8).collect(), (0..cw).map(|s| 100 + s as u8).collect(), (0..cw).map(|s| 150 + s as u8).collect())
    }
    fn pat_fmt(fmt: PF, w: usize, h: usize, seed: usize) -> DecodedFrame<u8> {
        let s = |n, off| (0..n).map(|i| ((i * 29 + seed + off) % 251) as u8).collect();
        let cl = w.div_ceil(1 << fmt.subsampling_x()) * h.div_ceil(1 << fmt.subsampling_y());
        frame_for(BD::Eight, fmt, w, h, s(w * h, 0), s(cl, 37), s(cl, 83))
    }
    fn flat_fmt(fmt: PF, width: usize, height: usize, (vy, vu, vv): (u8, u8, u8)) -> DecodedFrame<u8> {
        let cl = width.div_ceil(1 << fmt.subsampling_x()) * height.div_ceil(1 << fmt.subsampling_y());
        frame_for(BD::Eight, fmt, width, height, vec![vy; width * height], vec![vu; cl], vec![vv; cl])
    }
    fn flat(w: usize, h: usize, yuv: (u8, u8, u8)) -> DecodedFrame<u8> { flat_fmt(PF::Yuv420, w, h, yuv) }
    pub(super) fn frame_for<T: ReconSample>(bd: BD, fmt: PF, width: usize, height: usize, py: Vec<T>, pu: Vec<T>, pv: Vec<T>) -> DecodedFrame<T> {
        let (lsz, lrc) = (PlaneSize::new(width, height).unwrap(), PlaneRect::new(0, 0, width, height).unwrap());
        let (cw, ch) = (width.div_ceil(1 << fmt.subsampling_x()), height.div_ceil(1 << fmt.subsampling_y()));
        let (csz, crc) = (PlaneSize::new(cw, ch).unwrap(), PlaneRect::new(0, 0, cw, ch).unwrap());
        let info = DecodedFrameInfo::new(OutputIndex::new(0), bd, fmt, lsz, lrc).unwrap();
        let mk = |sz, st, vr, s| Plane::from_vec(sz, st, vr, s).unwrap();
        let planes = if fmt == PF::Monochrome {
            FramePlanes::new(mk(lsz, width, lrc, py), None, None)
        } else {
            FramePlanes::new(mk(lsz, width, lrc, py), Some(mk(csz, cw, crc, pu)), Some(mk(csz, cw, crc, pv)))
        };
        DecodedFrame::try_new(info, planes).unwrap()
    }
    fn slice_band(plane: splot_recon::PlaneMut<'_, u8>, (top, bot): (usize, usize), sh: u8) -> (&mut [u8], usize) {
        let st = plane.stride_samples();
        (&mut plane.into_samples()[(top >> sh) * st..bot.div_ceil(1 << sh) * st], st)
    }
    fn band_surface(ws: &mut CurrentFrameWorkspace<u8>, luma: PlaneRect) -> splot_recon::CurrentFrameRect<'_, u8> {
        let (info, rows) = (ws.info(), (luma.y(), luma.y() + luma.height()));
        let sh = info.pixel_format().subsampling_y();
        let [py, pu, pv] = ws.planes_mut().unwrap();
        let ps = [Some(slice_band(py.unwrap(), rows, 0)), pu.map(|p| slice_band(p, rows, sh)), pv.map(|p| slice_band(p, rows, sh))];
        splot_recon::CurrentFrameRect::from_bands(info, splot_recon::KernelSelection::default(), luma, ps).unwrap()
    }
    fn check_weighted_row<T: ReconSample>(bd: BD) {
        for width in [1usize, 3, 4, 6, 8, 17, 24] {
            let p0: Vec<i32> = (0..width as i32).map(|idx| (idx * 7919 % 4500) * 16 - 3000).collect();
            let p1: Vec<i32> = (0..width as i32).map(|idx| (idx * 104_729 % 5000) * 16 - 9000).collect();
            for cwp in [2, 8, 12, 14] {
                let mut out = vec![T::default(); width];
                crate::test_support::with_auto_backend!(bk => blend::weighted_row(bk, &p0, &p1, bd, cwp, &mut out)).unwrap();
                let wt = i32::from(cwp);
                for (col, sample) in out.iter().enumerate() {
                    let want = round2_i32(wt * p0[col] + (16 - wt) * p1[col], 8).clamp(0, i32::from(bd.max_sample())) as u16;
                    assert_eq!(sample.to_u16(), want);
                }
            }
        }
    }
}

test_fns! {
    fn motion_compensation_planes_and_chroma_geometry() {
        for (fmt, exp) in [
            (PF::Yuv420, [(P::Y, 0, 0), (P::U, 1, 1), (P::V, 1, 1)]),
            (PF::Yuv422, [(P::Y, 0, 0), (P::U, 1, 0), (P::V, 1, 0)]),
            (PF::Yuv444, [(P::Y, 0, 0), (P::U, 0, 0), (P::V, 0, 0)]),
        ] { assert_eq!(mc_planes(fmt), exp); }
        assert_eq!(rc(0, 0, 17, 19).plane_rect(P::U, 1, 1), (0, 0, 9, 10));
        assert_eq!(rc(1, 1, 8, 8).plane_rect(P::V, 1, 1), (0, 0, 5, 5));
    }

    fn dispatcher_copies_reference_planes_across_formats_extents_and_modes() {
        for fmt in [PF::Yuv422, PF::Yuv444] {
            let r = flat_fmt(fmt, 8, 8, (40, 90, 120));
            let b = rc(0, 0, 8, 8);
            for p in [sgl0(&r, b), warp0(&r, b, ID_WARP)] { eq_planes(&run1(ws_fmt(fmt, 8, 8), p), &r); }
            eq_planes(&run(ws_fmt(fmt, 8, 8), sgl0(&r, b)), &r);
        }
        for (w, h) in [(8, 8), (9, 11)] {
            let r = pat_frame(w, h);
            eq_planes(&run1(ws(w, h), sgl0(&r, rc(0, 0, w, h))), &r);
        }
        let r = pat_frame(8, 8);
        let dec = run1(ws(8, 8), sgl0(&r, rc(4, 4, 8, 8)));
        for (p, w, st) in [(P::Y, 8, 4), (P::U, 4, 2), (P::V, 4, 2)] {
            let rs = vis(&r, p);
            let mut exp = vec![0; rs.len()];
            for y in st..w { exp[y * w + st..(y + 1) * w].copy_from_slice(&rs[y * w + st..(y + 1) * w]); }
            assert_eq!(vis(&dec, p), exp);
        }
    }

    fn dispatcher_blends_compound_modes_and_sub8x8_chroma() {
        let (r0, r1) = (flat(8, 8, (40, 90, 120)), flat(8, 8, (80, 110, 140)));
        let (d0, d1) = (flat(8, 8, (100, 0, 0)), flat(8, 8, (100, 200, 200)));
        let (b8, def) = (rc(0, 0, 8, 8), CompoundBlend::default());
        for (rs, bl, sub, exp) in [
            ([&r0, &r1], def, false, (60, 100, 130)),
            ([&r0, &r1], def.average_with_cwp_weight(12), false, (50, 95, 125)),
            ([&r0, &r1], def, true, (60, 90, 120)),
            ([&d0, &d1], CompoundBlend::DiffWeighted { inverse: false }, false, (100, 81, 81)),
        ] { eq_flat(&run(ws(8, 8), comp0(rs, b8, bl).with_sub8x8_chroma(sub)), exp); }
        let (o0, o1) = (flat(9, 11, (40, 90, 120)), flat(9, 11, (80, 110, 140)));
        eq_flat(&run(ws(9, 11), comp0([&o0, &o1], rc(0, 0, 9, 11), def)), (60, 100, 130));

        let pat = pat_frame(16, 16);
        let warped = run1(ws(16, 16), warp0(&pat, b8, [1 << 16, 0, 1 << 16, 0, 0, 1 << 16]).with_sub8x8_chroma(true));
        let trans = run1(ws(16, 16), sgl0(&pat, b8));
        assert_ne!(vis(&warped, P::Y), vis(&trans, P::Y));
        assert_eq!((vis(&warped, P::U), vis(&warped, P::V)), (vis(&trans, P::U), vis(&trans, P::V)));

        let (w0, w1) = (flat(8, 8, (64, 64, 64)), flat(8, 8, (0, 0, 0)));
        let mask = |sign, sub| {
            let mut m = [0; 16];
            crate::test_support::with_auto_backend!(b => wedge_mask_into_with(b, &mut m, (4, 4), (8, 8), (0, sign), sub)).unwrap();
            m[0]
        };
        let wg = run(ws(8, 8), comp0([&w0, &w1], b8, CompoundBlend::Wedge { index: 0, sign: false }));
        let wi = run(ws(8, 8), comp0([&w0, &w1], b8, CompoundBlend::Wedge { index: 0, sign: true }));
        assert_eq!((vis(&wg, P::Y)[0], vis(&wg, P::U)[0], vis(&wi, P::Y)[0]), (mask(false, (0, 0)), mask(false, (1, 1)), mask(true, (0, 0))));

        let ri = pat_frame(32, 8);
        let imp = run(ws(32, 8), comp([&ri, &ri], rc(0, 0, 32, 4), [mv(0, 32), mv(0, -128)], IF::EightTap, CompoundBlend::average_with_implicit_mask(true)));
        let y = vis(&imp, P::Y);
        assert_eq!((y[0], y[20], y[28]), (4, 14, 12));
    }

    fn single_reference_u8_frame_and_band_surfaces_match_across_chroma_formats_and_edges() {
        let (width, height) = (17, 15);
        for fmt in [PF::Yuv420, PF::Yuv422, PF::Yuv444] {
            let rf = pat_fmt(fmt, width, height, 23);
            for (rect, motion, interp) in [(rc(0, 0, width, height), Z, IF::EightTap), (rc(0, 1, width, height - 1), mv(5, -3), IF::EightTapSharp)] {
                let blk = sgl(&rf, rect, motion, interp);
                let (mut direct, mut staged) = (ws_fmt(fmt, width, height), ws_fmt(fmt, width, height));
                let lr = PlaneRect::new(rect.luma_x, rect.luma_y, rect.luma_w, rect.luma_h).unwrap();
                {
                    let mut surf = band_surface(&mut staged, lr);
                    for mut sink in [CurrentFrameSurface::Frame(&mut direct), CurrentFrameSurface::Rect(&mut surf)] {
                        dispatch(&mut sink, &blk, true);
                    }
                }
                eq_planes(&direct.freeze().unwrap(), &staged.freeze().unwrap());
            }
        }
    }

    fn dispatcher_optflow_and_refinemv_grids() {
        let def = CompoundBlend::default();
        for fmt in [PF::Yuv420, PF::Yuv422, PF::Yuv444] {
            let (r0, r1) = (flat_fmt(fmt, 8, 8, (40, 90, 120)), flat_fmt(fmt, 8, 8, (80, 110, 140)));
            let mut work = ws_fmt(fmt, 8, 8);
            let params = comp([&r0, &r1], rc(0, 0, 8, 8), [Z; 2], IF::EightTapSharp, def).with_optflow(Some([1, -1]), None);
            assert_eq!(refined(&CurrentFrameSurface::Frame(&mut work), params).temporal_mvs_at_luma_offset(0, 0), Ok([Z; 2]));
            eq_flat(&run(work, params), (60, 100, 130));
        }
        let [r0, r1] = shifted_refs(32, 32);
        let derive = |interp| {
            let mut work = ws(32, 32);
            let params = comp([&r0, &r1], rc(8, 8, 8, 8), [mv(3, 5), mv(-5, -3)], interp, def).with_optflow(Some([1, -1]), None);
            refined(&CurrentFrameSurface::Frame(&mut work), params).cell_mvs(0).unwrap()
        };
        assert_eq!(derive(IF::EightTapSharp), derive(IF::Bilinear));
        let mut work = ws(32, 32);
        let fl = flat(32, 32, (80, 128, 128));
        let mkr = |a, b| comp([a, b], rc(8, 8, 16, 16), [Z; 2], IF::EightTapSharp, def).with_refinemv(true);
        for (params, exp) in [
            (mkr(&r0, &r1), [mv(0, 8), mv(0, -8)]),
            (mkr(&r0, &r1).with_refinemv_search(false), [Z; 2]),
            (mkr(&fl, &fl).with_switchable_refinemv(true), [mv(-16, -16), mv(16, 16)]),
        ] {
            assert_eq!(refined(&CurrentFrameSurface::Frame(&mut work), params).temporal_mvs_at_luma_offset(0, 0), Ok(exp));
        }
    }

    fn compound_blend_weighted_rows_and_scaled_implicit_mask() {
        check_weighted_row::<u8>(BD::Eight);
        check_weighted_row::<u16>(BD::Eight);
        check_weighted_row::<u16>(BD::Ten);
        let (p0, p1) = ([320, 960, 1600, 2240], [704, 1920, 1280, 2880]);
        let sc = derive_plane_scaling(4, 4, 0, 0, 0, 0, 64, 64, 32, 32);
        let (mut got, mut exp) = (vec![0u16; 4], vec![0u16; 4]);
        crate::test_support::with_auto_backend!(b => {
            blend_compound_average::<u16>(b, &p0, &p1, BD::Eight, 2, 2, CompoundBlend::average_with_implicit_mask(true), sc, sc, 32, 32, &mut got, 2).unwrap();
            blend::weighted_row::<u16>(b, &p0, &p1, BD::Eight, CWP_EQUAL, &mut exp).unwrap();
        });
        assert_eq!(got, exp);
    }

    fn mc_surfaces_scratch_and_storage_edges() {
        let tb = crate::test_support::test_backend();
        let mut w = ws(8, 6);
        let (sr, dr) = (PlaneRect::new(0, 0, 4, 4).unwrap(), PlaneRect::new(0, 4, 4, 4).unwrap());
        let samp: [u8; 16] = core::array::from_fn(|i| i as u8 + 1);
        w.write_rect_with(tb, P::Y, sr, &samp, 4).unwrap();
        intrabc_copy_plane_into(&mut w, P::Y, sr, dr).unwrap();
        let (st, y) = (w.plane(P::Y).unwrap().stride_samples(), w.samples(P::Y).unwrap());
        assert_eq!((&y[4 * st..4 * st + 4], &y[5 * st..5 * st + 4]), (&[1, 2, 3, 4][..], &[5, 6, 7, 8][..]));

        reset_tls();
        let mut sc = McScratch::default();
        let use_bufs = || {
            let cp = with_cbuf(|b| { b[0].resize(64, 0); b[0].as_ptr() as usize });
            let op = { let mut o = RecycledMcSamples::<u16>::take(); o.resize(64, 0); o.as_ptr() as usize };
            [cp, op]
        };
        assert_eq!(sc.with_installed(use_bufs), sc.with_installed(use_bufs));
        let pred = |n| with_compound_primary_prediction(n, |b| { assert_eq!(b.len(), n); Ok(b.as_ptr()) }).unwrap();
        let mut pri = McScratch::default();
        let p1 = pri.with_installed(|| pred(64));
        assert_eq!((p1, pri.compound_predictions[0].as_ptr(), pri.compound_predictions[1].capacity()), (pri.with_installed(|| pred(16)), p1, 0));

        reset_tls();
        let (mut outer, mut nested) = (McScratch::default(), McScratch::default());
        outer.compound_predictions[0].push(7);
        let pof = || with_cbuf(|b| b[0].as_ptr());
        let (a, b) = outer.with_installed(|| (pof(), nested.with_installed(pof)));
        assert_eq!((a, outer.compound_predictions[0].as_slice()), (b, &[7][..]));
        MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
        outer.compound_predictions[0] = vec![37];
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| outer.with_installed(|| panic!("mc panic")))).is_err());
        MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
        assert!(outer.with_installed(|| with_cbuf(|b| b[0].as_slice() == [37])));
        MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
        reset_tls();

        let full = PlaneRect::new(0, 0, 8, 8).unwrap();
        let (mut w8, mut s8) = (ws(8, 8), vec![7u16; 64]);
        s8[63] = 256;
        let e8 = CurrentFrameSurface::Frame(&mut w8).write_u16_rect_with(tb, P::Y, full, &s8, 8).unwrap_err();
        assert!(matches!(e8, ReconError::SampleValueUnsupportedStorage { value: 256, .. }));
        assert!(w8.rect_rows(P::Y, full).unwrap().flatten().all(|&s| s == 0));

        let (mut w10, mut s10) = (workspace_for::<u16>(BD::Ten, PF::Yuv420, 8, 8), vec![900u16; 64]);
        s10[63] = 1024;
        let e10 = CurrentFrameSurface::Frame(&mut w10).write_u16_rect_with(tb, P::Y, full, &s10, 8).unwrap_err();
        assert!(matches!(e10, ReconError::SampleOutOfRange { sample_index: 63, value: 1024, max: 1023, .. }));
        assert!(w10.rect_rows(P::Y, full).unwrap().flatten().all(|&s| s == 0));

        let (r0, r1) = (pat_fmt(PF::Yuv420, 17, 15, 11), pat_fmt(PF::Yuv420, 17, 15, 71));
        let mut cb = comp0([&r0, &r1], rc(0, 0, 8, 8), CompoundBlend::default());
        cb.rect.chroma_luma_x = 16;
        let (mut dir, mut gen_ws) = (ws(17, 15), ws(17, 15));
        assert!(!crate::test_support::with_auto_backend!(bk => compound_average::predict_translational_direct(bk, &mut CurrentFrameSurface::Frame(&mut dir), &cb, ByteOffset::new(0))).unwrap());
        for w in [&mut dir, &mut gen_ws] {
            crate::test_support::with_auto_backend!(bk => predict_compound_into(bk, &mut CurrentFrameSurface::Frame(w), &cb, ByteOffset::new(0))).unwrap();
        }
        for p in PLANES { assert_eq!(dir.samples(p).unwrap(), gen_ws.samples(p).unwrap()); }

        let info = DecodedFrameInfo::new(OutputIndex::new(0), BD::Eight, PF::Monochrome, PlaneSize::new(10, 10).unwrap(), PlaneRect::new(0, 0, 10, 10).unwrap()).unwrap().with_storage_luma_size(PlaneSize::new(16, 16).unwrap()).unwrap();
        let mut pad = CurrentFrameWorkspace::new(info, 20u8).unwrap();
        pad.write_rect_with(tb, P::Y, PlaneRect::new(12, 12, 4, 4).unwrap(), &[100; 16], 4).unwrap();
        let pad = pad.freeze().unwrap();
        for (is_c, exp) in [(false, 100u8), (true, 60)] {
            let mut out = CurrentFrameWorkspace::new(info, 0u8).unwrap();
            let blk = if is_c {
                comp([&pad, &pad], rc(0, 0, 4, 4), [mv(96, 96), Z], IF::EightTap, CompoundBlend::average_with_implicit_mask(true))
            } else {
                sgl(&pad, rc(0, 0, 4, 4), mv(96, 96), IF::EightTap)
            }.with_chroma(false);
            dispatch(&mut CurrentFrameSurface::Frame(&mut out), &blk, !is_c);
            let st = out.plane(P::Y).unwrap().stride_samples();
            for row in 0..4 { assert_eq!(&out.samples(P::Y).unwrap()[row * st..row * st + 4], &[exp; 4]); }
        }
    }

    fn mc_warp_clipping_and_compound_paths() {
        let mk10 = |y, u, v| frame_for(BD::Ten, PF::Yuv420, 8, 8, vec![y; 64], vec![u; 16], vec![v; 16]);
        let (f0, f1) = (mk10(40u16, 300, 900), mk10(760, 600, 300));
        let blk = comp0([&f0, &f1], rc(0, 0, 8, 8), CompoundBlend::default());
        let wp = Some(ID_WARP);
        for models in [[wp, None], [None, wp], [wp, wp]] {
            eq_flat(&run(workspace_for(BD::Ten, PF::Yuv420, 8, 8), blk.with_warp(&models)), (400, 450, 600));
        }

        let r16 = pat_frame(16, 8);
        let r16y = vis(&r16, P::Y);
        for (b, rows, sp) in [(rc(8, 0, 16, 8), 8usize, 8usize), (rc(12, 0, 8, 4), 4, 12)] {
            let y = vis(&run1(ws(16, 8), warp0(&r16, b, ID_WARP).with_chroma(false)), P::Y);
            for row in 0..rows {
                assert_eq!(&y[row * 16..row * 16 + sp], vec![0; sp].as_slice());
                assert_eq!(&y[row * 16 + sp..row * 16 + 16], &r16y[row * 16 + sp..row * 16 + 16]);
            }
            assert!(y[rows * 16..].iter().all(|&s| s == 0));
        }

        let (width, height) = (40usize, 24usize);
        let r40 = pat_fmt(PF::Yuv420, width, height, 7);
        let wparams = [3 << 15, -(1 << 15), (1 << 16) + 448, -320, 256, (1 << 16) - 192];
        let dec = run1(ws(width, height), warp0(&r40, rc(24, 8, 32, 32), wparams).with_chroma(false));
        let (luma, ref_luma) = (vis(&dec, P::Y), vis(&r40, P::Y));
        let view = PlaneSlice::from_contiguous(&ref_luma, width, height).unwrap();
        for (bx, by) in [(24, 8), (32, 8), (24, 16), (32, 16)] {
            let params = WarpPredictBlockParams {
                warp_params: wparams, block_x: bx as i32, block_y: by as i32, subsampling_x: 0, subsampling_y: 0,
                reference_scale_x: 1 << 14, reference_scale_y: 1 << 14, first_x: 0, first_y: 0, last_x: width as i32 - 1, last_y: height as i32 - 1, bit_depth: BD::Eight,
            };
            let mut sec = [0i32; 64];
            splot_recon::warp_predict_block_into_with(crate::test_support::test_backend(), &view, &params, false, &mut sec).unwrap();
            for (row, vals) in sec.chunks_exact(8).enumerate() {
                assert!(luma[(by + row) * width + bx..][..8].iter().copied().eq(vals.iter().map(|&val| val.clamp(0, 255) as u8)));
            }
        }

        let fsz = PlaneSize::new(48, 32).unwrap();
        let b24 = rc(8, 8, 24, 16);
        let pref = Plane::from_vec(PlaneSize::new(32, 32).unwrap(), 32, PlaneRect::new(0, 0, 32, 32).unwrap(), (0..1024).map(|idx| ((idx * 37) % 256) as u8).collect()).unwrap();
        let view = pref.as_plane_ref();
        for (plane, sx, sy) in mc_planes(PF::Yuv420) {
            let (px, py, pw, ph) = b24.plane_rect(plane, sx, sy);
            let sc = derive_plane_scaling(px as i32, py as i32, 0, 0, sx, sy, 48, 32, 48, 32);
            let params = WarpPredictBlockParams {
                warp_params: [154_344, -132_240, 50_000, 22_000, -16_000, 78_000], block_x: px as i32, block_y: py as i32,
                subsampling_x: sx as u8, subsampling_y: sy as u8, reference_scale_x: sc.scale_x, reference_scale_y: sc.scale_y,
                first_x: 0, first_y: 0, last_x: sc.last_x, last_y: sc.last_y, bit_depth: BD::Eight,
            };
            let bnd = ext_warp_bounds(&params, b24, plane, [pw, ph], fsz, sc);
            let (mut got, mut want) = (vec![0i32; pw * ph], vec![0i32; pw * ph]);
            crate::test_support::with_auto_backend!(bk => {
                ext_warp_predict_block_with(bk, &mut [(&view, ExtWarpOutput::Compound(&mut got))], &params, [pw, ph], &bnd).unwrap();
                for i4 in 0..ph / 4 {
                    for j4 in 0..pw / 4 {
                        let (mut unit, limits) = ([0i32; 16], bnd((j4 & !1) * 4, (i4 & !1) * 4));
                        let at = WarpPredictBlockParams { block_x: params.block_x + 4 * j4 as i32, block_y: params.block_y + 4 * i4 as i32, ..params };
                        ext_warp_predict_block_with(bk, &mut [(&view, ExtWarpOutput::Compound(&mut unit))], &at, [4, 4], |_, _| limits).unwrap();
                        for row in 0..4 { want[(i4 * 4 + row) * pw + j4 * 4..][..4].copy_from_slice(&unit[row * 4..][..4]); }
                    }
                }
            });
            assert_eq!(got, want);
        }
    }
}

helpers! {
    fn timing_blend_cases<T: ReconSample>(depth: BD) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let sc = derive_plane_scaling(0, 0, 0, 0, 0, 0, 32, 32, 32, 32);
        for (w, shape) in [(3, "padded4"), (4, "lanes4"), (8, "lanes8"), (11, "overlap4")] {
            let src = |bias: i32| (0..w as i32).map(|i| ((i * 179 + bias) % 1200 - 35) * 16 + 3).collect::<Vec<_>>();
            let (left, right) = (src(157), src(379));
            for (pat, org, wt) in [("uniform", 0, 12), ("outside", -16, 8), ("crossing", -2, 8)] {
                let first = PlaneScaling { start_x: org << 10, ..sc };
                let blend = CompoundBlend::Average { implicit_mask: true, cwp_weight: wt };
                let label = format!("compound/blend/{pat}/{depth:?}/{w}x1");
                let route = format!("compound.blend.{pat}.{shape}.{}.{}", T::TYPE_NAME, backend.kind());
                let desc = format!(r#"{{"version":1,"operation":"compound.blend","sample_type":"{}","bit_depth":{},"shape":[{w},1],"frame":[32,32],"first_x":{org},"second_x":0,"cwp_weight":{wt},"pixels_per_call":{w},"parity":true}}"#, T::TYPE_NAME, depth.bits());
                let fp = fingerprint(left.iter().chain(&right).flat_map(|x| x.to_le_bytes()).chain(org.to_le_bytes()).chain(wt.to_le_bytes()));
                let fixture = Fixture {
                    workload_id: &label, descriptor: &desc, input_fingerprint: fp, implementation: &route,
                    source: KernelSource::Composite, requested_policy: policy.as_str(), resolved_backend: resolved.name(), production_dispatch: true,
                };
                let mut out = vec![T::try_from_u16(107).unwrap(); w + 2];
                checked_case(
                    &label, &fixture, out.as_mut_slice(),
                    |dst| blend_compound_average(backend, black_box(&left), black_box(&right), depth, w, 1, blend, first, sc, 32, 32, &mut dst[1..=w], w).unwrap(),
                    |dst, ()| {
                        assert_eq!((dst[0].to_u16(), dst[w + 1].to_u16()), (107, 107));
                        for c in 0..w {
                            let wt_c = if wt != 8 { i32::from(wt) } else if org + c as i32 >= 0 { 8 } else { 0 };
                            let exp = round2_i32(wt_c * left[c] + (16 - wt_c) * right[c], 8).clamp(0, i32::from(depth.max_sample()));
                            assert_eq!(i32::from(dst[c + 1].to_u16()), exp);
                        }
                    },
                );
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_compound_blend() {
    timing_blend_cases::<u8>(BD::Eight);
    timing_blend_cases::<u16>(BD::Ten);
}
