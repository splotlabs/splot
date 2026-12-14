// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::prediction::inter::mv_scaling::derive_plane_scaling;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, FramePlanes, IDENTITY_WARP_PARAMS, OutputIndex, PixelFormat,
    Plane, PlaneSize, wedge_mask_into_with,
};
use std::hint::black_box;

const PLANES: [PlaneId; 3] = [PlaneId::Y, PlaneId::U, PlaneId::V];

fn rect(x: usize, y: usize, w: usize, h: usize) -> McBlockRect {
    McBlockRect::from_luma_rect(x, y, w, h)
}

fn single<T: ReconSample>(
    r: &DecodedFrame<T>,
    rc: McBlockRect,
    mv: MotionVector,
    interp: InterpolationFilter,
) -> InterBlockParams<'_, T> {
    InterBlockParams::single(ReferenceSamples::settled(r), rc, mv, interp)
}

fn compound<T: ReconSample>(
    refs: [&DecodedFrame<T>; 2],
    rc: McBlockRect,
    mvs: [MotionVector; 2],
    interp: InterpolationFilter,
    blend: CompoundBlend,
) -> InterBlockParams<'_, T> {
    InterBlockParams::compound_average(
        ReferenceSamples::settled(refs[0]),
        ReferenceSamples::settled(refs[1]),
        rc,
        mvs[0],
        mvs[1],
        interp,
        blend,
    )
}

fn dispatch<T: ReconSample + Send>(
    ws: &mut CurrentFrameWorkspace<T>,
    params: InterBlockParams<'_, T>,
) {
    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(backend, &mut CurrentFrameSurface::Frame(ws), params, ByteOffset::new(0))
    })
    .expect("inter block dispatch");
}

fn dispatch_freeze<T: ReconSample + Send>(
    mut ws: CurrentFrameWorkspace<T>,
    params: InterBlockParams<'_, T>,
) -> DecodedFrame<T> {
    dispatch(&mut ws, params);
    ws.freeze().expect("freeze")
}

fn assert_planes_eq<T: ReconSample + PartialEq + std::fmt::Debug>(
    a: &DecodedFrame<T>,
    b: &DecodedFrame<T>,
    ctx: &str,
) {
    for plane in PLANES {
        assert_eq!(
            visible_samples(a, plane),
            visible_samples(b, plane),
            "{ctx} {plane:?}"
        );
    }
}

fn with_compound_buf<R>(f: impl FnOnce(&mut [Vec<i32>; 2]) -> R) -> R {
    COMPOUND_PREDICTION_BUFFERS.with(|slot| {
        let mut buffers = slot.take().unwrap_or_default();
        let out = f(&mut buffers);
        slot.set(Some(buffers));
        out
    })
}

fn reset_mc_tls() {
    COMPOUND_PREDICTION_BUFFERS.with(|slot| slot.set(None));
    MC_SAMPLES_RECYCLER.with(|slot| slot.borrow_mut().clear());
}

fn shifted_references(w: usize, h: usize) -> [DecodedFrame<u8>; 2] {
    let pat = |x: usize, y: usize| ((x * 19 + y * 37 + x * y * 3) % 251) as u8;
    let y0 = (0..h)
        .flat_map(|y| (0..w).map(move |x| pat(x, y)))
        .collect();
    let y1 = (0..h)
        .flat_map(|y| (0..w).map(move |x| pat((x + 2).min(w - 1), y)))
        .collect();
    let chroma = vec![128; w.div_ceil(2) * h.div_ceil(2)];
    [
        frame_for(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            w,
            h,
            y0,
            chroma.clone(),
            chroma.clone(),
        ),
        frame_for(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            w,
            h,
            y1,
            chroma.clone(),
            chroma,
        ),
    ]
}

fn refined_units<T: ReconSample>(
    sink: &CurrentFrameSurface<'_, '_, T>,
    block: InterBlockParams<'_, T>,
) -> RefinedUnits {
    let compound = block.into_compound().expect("compound block");
    let mut units = RefinedUnits::default();
    crate::test_support::with_auto_backend!(b => refine_block_units(b, sink, &compound, &mut units, ByteOffset::new(0)))
        .expect("refined units");
    units
}

#[test]
fn motion_compensation_planes_and_chroma_geometry() {
    for (fmt, expected) in [
        (
            PixelFormat::Yuv420,
            [(PlaneId::Y, 0, 0), (PlaneId::U, 1, 1), (PlaneId::V, 1, 1)],
        ),
        (
            PixelFormat::Yuv422,
            [(PlaneId::Y, 0, 0), (PlaneId::U, 1, 0), (PlaneId::V, 1, 0)],
        ),
        (
            PixelFormat::Yuv444,
            [(PlaneId::Y, 0, 0), (PlaneId::U, 0, 0), (PlaneId::V, 0, 0)],
        ),
    ] {
        assert_eq!(mc_planes(fmt), expected);
    }
    assert_eq!(
        rect(0, 0, 17, 19).plane_rect(PlaneId::U, 1, 1),
        (0, 0, 9, 10)
    );
    assert_eq!(rect(1, 1, 8, 8).plane_rect(PlaneId::V, 1, 1), (0, 0, 5, 5));
}

#[test]
fn dispatcher_copies_reference_planes_across_formats_extents_and_modes() {
    for fmt in [PixelFormat::Yuv422, PixelFormat::Yuv444] {
        let r = flat_frame_with_format(fmt, 8, 8, 40, 90, 120);
        let rc = rect(0, 0, 8, 8);
        for params in [
            single(&r, rc, MotionVector::ZERO, InterpolationFilter::EightTap),
            compound(
                [&r, &r],
                rc,
                [MotionVector::ZERO; 2],
                InterpolationFilter::EightTap,
                CompoundBlend::default(),
            ),
            InterBlockParams::single_warp(
                ReferenceSamples::settled(&r),
                rc,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                IDENTITY_WARP_PARAMS,
            ),
        ] {
            let dec = dispatch_freeze(workspace_with_format(fmt, 8, 8), params);
            assert_planes_eq(&dec, &r, &format!("{fmt:?}"));
        }
    }
    for (w, h) in [(8, 8), (9, 11)] {
        let r = patterned_frame(w, h);
        let dec = dispatch_freeze(
            workspace(w, h),
            single(
                &r,
                rect(0, 0, w, h),
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
            ),
        );
        assert_planes_eq(&dec, &r, "extent");
    }
    let r = patterned_frame(8, 8);
    let dec = dispatch_freeze(
        workspace(8, 8),
        single(
            &r,
            rect(4, 4, 8, 8),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
        ),
    );
    for (plane, width, start) in [(PlaneId::Y, 8, 4), (PlaneId::U, 4, 2), (PlaneId::V, 4, 2)] {
        let ref_s = visible_samples(&r, plane);
        let mut expected = vec![0; ref_s.len()];
        for y in start..width {
            expected[y * width + start..(y + 1) * width]
                .copy_from_slice(&ref_s[y * width + start..(y + 1) * width]);
        }
        assert_eq!(visible_samples(&dec, plane), expected);
    }
}

#[test]
fn dispatcher_blends_compound_modes_and_sub8x8_chroma() {
    let (r0, r1) = (
        flat_frame(8, 8, 40, 90, 120),
        flat_frame(8, 8, 80, 110, 140),
    );
    let (d0, d1) = (flat_frame(8, 8, 100, 0, 0), flat_frame(8, 8, 100, 200, 200));
    for (refs, blend, sub8x8, expected) in [
        ([&r0, &r1], CompoundBlend::default(), false, (60, 100, 130)),
        (
            [&r0, &r1],
            CompoundBlend::default().average_with_cwp_weight(12),
            false,
            (50, 95, 125),
        ),
        ([&r0, &r1], CompoundBlend::default(), true, (60, 90, 120)),
        (
            [&d0, &d1],
            CompoundBlend::DiffWeighted { inverse: false },
            false,
            (100, 81, 81),
        ),
    ] {
        let dec = dispatch_freeze(
            workspace(8, 8),
            compound(
                refs,
                rect(0, 0, 8, 8),
                [MotionVector::ZERO; 2],
                InterpolationFilter::EightTap,
                blend,
            )
            .with_sub8x8_chroma(sub8x8),
        );
        assert_eq!(visible_samples(&dec, PlaneId::Y), vec![expected.0; 64]);
        assert_eq!(visible_samples(&dec, PlaneId::U), vec![expected.1; 16]);
        assert_eq!(visible_samples(&dec, PlaneId::V), vec![expected.2; 16]);
    }

    let (o0, o1) = (
        flat_frame(9, 11, 40, 90, 120),
        flat_frame(9, 11, 80, 110, 140),
    );
    let odd = dispatch_freeze(
        workspace(9, 11),
        compound(
            [&o0, &o1],
            rect(0, 0, 9, 11),
            [MotionVector::ZERO; 2],
            InterpolationFilter::EightTap,
            CompoundBlend::default(),
        ),
    );
    assert_eq!(visible_samples(&odd, PlaneId::Y), vec![60; 9 * 11]);
    assert_eq!(visible_samples(&odd, PlaneId::U), vec![100; 5 * 6]);
    assert_eq!(visible_samples(&odd, PlaneId::V), vec![130; 5 * 6]);

    let pat = patterned_frame(16, 16);
    let warped = dispatch_freeze(
        workspace(16, 16),
        InterBlockParams::single_warp(
            ReferenceSamples::settled(&pat),
            rect(0, 0, 8, 8),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            [1 << 16, 0, 1 << 16, 0, 0, 1 << 16],
        )
        .with_sub8x8_chroma(true),
    );
    let trans = dispatch_freeze(
        workspace(16, 16),
        single(
            &pat,
            rect(0, 0, 8, 8),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
        ),
    );
    assert_ne!(
        visible_samples(&warped, PlaneId::Y),
        visible_samples(&trans, PlaneId::Y)
    );
    for plane in [PlaneId::U, PlaneId::V] {
        assert_eq!(
            visible_samples(&warped, plane),
            visible_samples(&trans, plane)
        );
    }

    let (w0, w1) = (flat_frame(8, 8, 64, 64, 64), flat_frame(8, 8, 0, 0, 0));
    let mask = |sign, sub| {
        let mut m = [0; 16];
        crate::test_support::with_auto_backend!(b => wedge_mask_into_with(b, &mut m, (4, 4), (8, 8), (0, sign), sub))
            .expect("wedge mask");
        m[0]
    };
    let wedge = dispatch_freeze(
        workspace(8, 8),
        compound(
            [&w0, &w1],
            rect(0, 0, 8, 8),
            [MotionVector::ZERO; 2],
            InterpolationFilter::EightTap,
            CompoundBlend::Wedge {
                index: 0,
                sign: false,
            },
        ),
    );
    assert_eq!(
        (
            visible_samples(&wedge, PlaneId::Y)[0],
            visible_samples(&wedge, PlaneId::U)[0]
        ),
        (mask(false, (0, 0)), mask(false, (1, 1)))
    );
    let inv = dispatch_freeze(
        workspace(8, 8),
        compound(
            [&w0, &w1],
            rect(0, 0, 8, 8),
            [MotionVector::ZERO; 2],
            InterpolationFilter::EightTap,
            CompoundBlend::Wedge {
                index: 0,
                sign: true,
            },
        ),
    );
    assert_eq!(visible_samples(&inv, PlaneId::Y)[0], mask(true, (0, 0)));

    let r_imp = patterned_frame(32, 8);
    let imp = dispatch_freeze(
        workspace(32, 8),
        compound(
            [&r_imp, &r_imp],
            rect(0, 0, 32, 4),
            [
                MotionVector { row: 0, col: 32 },
                MotionVector { row: 0, col: -128 },
            ],
            InterpolationFilter::EightTap,
            CompoundBlend::average_with_implicit_mask(true),
        ),
    );
    let y = visible_samples(&imp, PlaneId::Y);
    assert_eq!((y[0], y[20], y[28]), (4, 14, 12));
}

#[test]
fn single_reference_u8_frame_and_band_surfaces_match_across_chroma_formats_and_edges() {
    let (w, h) = (17, 15);
    for fmt in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let r = patterned_frame_with_format(fmt, w, h, 23);
        for (rc, mv, interp) in [
            (
                rect(0, 0, w, h),
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
            ),
            (
                rect(0, 1, w, h - 1),
                MotionVector { row: 5, col: -3 },
                InterpolationFilter::EightTapSharp,
            ),
        ] {
            let block = single(&r, rc, mv, interp);
            let (mut direct, mut staged) = (
                workspace_with_format(fmt, w, h),
                workspace_with_format(fmt, w, h),
            );
            let luma_rect = PlaneRect::new(rc.luma_x, rc.luma_y, rc.luma_w, rc.luma_h).unwrap();
            {
                let mut surface = band_surface(&mut staged, luma_rect);
                for mut sink in [
                    CurrentFrameSurface::Frame(&mut direct),
                    CurrentFrameSurface::Rect(&mut surface),
                ] {
                    crate::test_support::with_auto_backend!(b => motion_compensate_inter_block_into(b, &mut sink, block, ByteOffset::new(0)))
                        .expect("u8 single-reference prediction");
                }
            }
            assert_planes_eq(
                &direct.freeze().unwrap(),
                &staged.freeze().unwrap(),
                &format!("{fmt:?}"),
            );
        }
    }
}

#[test]
fn dispatcher_optflow_and_refinemv_grids() {
    for fmt in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let (r0, r1) = (
            flat_frame_with_format(fmt, 8, 8, 40, 90, 120),
            flat_frame_with_format(fmt, 8, 8, 80, 110, 140),
        );
        let mut ws = workspace_with_format(fmt, 8, 8);
        let params = compound(
            [&r0, &r1],
            rect(0, 0, 8, 8),
            [MotionVector::ZERO; 2],
            InterpolationFilter::EightTapSharp,
            CompoundBlend::default(),
        )
        .with_optflow_distances(Some([1, -1]));
        assert_eq!(
            refined_units(&CurrentFrameSurface::Frame(&mut ws), params)
                .temporal_mvs_at_luma_offset(0, 0)
                .unwrap(),
            [MotionVector::ZERO; 2]
        );
        let dec = dispatch_freeze(ws, params);
        let chroma_len = 64 >> (fmt.subsampling_x() + fmt.subsampling_y());
        assert_eq!(visible_samples(&dec, PlaneId::Y), vec![60; 64]);
        assert_eq!(visible_samples(&dec, PlaneId::U), vec![100; chroma_len]);
        assert_eq!(visible_samples(&dec, PlaneId::V), vec![130; chroma_len]);
    }

    let [r0, r1] = shifted_references(32, 32);
    let derive = |interp| {
        let mut ws = workspace(32, 32);
        refined_units(
            &CurrentFrameSurface::Frame(&mut ws),
            compound(
                [&r0, &r1],
                rect(8, 8, 8, 8),
                [
                    MotionVector { row: 3, col: 5 },
                    MotionVector { row: -5, col: -3 },
                ],
                interp,
                CompoundBlend::default(),
            )
            .with_optflow_distances(Some([1, -1])),
        )
        .cell_mvs(0)
        .expect("optical-flow motion cell")
    };
    assert_eq!(
        derive(InterpolationFilter::EightTapSharp),
        derive(InterpolationFilter::Bilinear)
    );

    let mut ws = workspace(32, 32);
    let flat = flat_frame(32, 32, 80, 128, 128);
    let mk_refine = |a, b| {
        compound(
            [a, b],
            rect(8, 8, 16, 16),
            [MotionVector::ZERO; 2],
            InterpolationFilter::EightTapSharp,
            CompoundBlend::default(),
        )
        .with_refinemv(true)
    };
    for (params, expected) in [
        (
            mk_refine(&r0, &r1),
            [
                MotionVector { row: 0, col: 8 },
                MotionVector { row: 0, col: -8 },
            ],
        ),
        (
            mk_refine(&r0, &r1).with_refinemv_search(false),
            [MotionVector::ZERO; 2],
        ),
        (
            mk_refine(&flat, &flat).with_switchable_refinemv(true),
            [
                MotionVector { row: -16, col: -16 },
                MotionVector { row: 16, col: 16 },
            ],
        ),
    ] {
        assert_eq!(
            refined_units(&CurrentFrameSurface::Frame(&mut ws), params)
                .temporal_mvs_at_luma_offset(0, 0)
                .unwrap(),
            expected
        );
    }
}

fn check_weighted_row<T: ReconSample>(bit_depth: BitDepth) {
    for w in [1usize, 3, 4, 6, 8, 17, 24] {
        let pred0: Vec<i32> = (0..w as i32)
            .map(|i| (i * 7919 % 4500) * 16 - 3000)
            .collect();
        let pred1: Vec<i32> = (0..w as i32)
            .map(|i| (i * 104_729 % 5000) * 16 - 9000)
            .collect();
        for cwp in [2, 8, 12, 14] {
            let mut out = vec![T::default(); w];
            crate::test_support::with_auto_backend!(b => blend::weighted_row(b, &pred0, &pred1, bit_depth, cwp, &mut out)).unwrap();
            for (col, sample) in out.iter().enumerate() {
                let f = i32::from(cwp);
                let want = round2_i32(f * pred0[col] + (16 - f) * pred1[col], 8)
                    .clamp(0, i32::from(bit_depth.max_sample())) as u16;
                assert_eq!(sample.to_u16(), want, "{bit_depth:?} w={w} cwp={cwp} {col}");
            }
        }
    }
}

#[test]
fn compound_blend_weighted_rows_and_scaled_implicit_mask() {
    check_weighted_row::<u8>(BitDepth::Eight);
    check_weighted_row::<u16>(BitDepth::Eight);
    check_weighted_row::<u16>(BitDepth::Ten);

    let (pred0, pred1) = (
        [20 * 16, 60 * 16, 100 * 16, 140 * 16],
        [44 * 16, 120 * 16, 80 * 16, 180 * 16],
    );
    let scaling = derive_plane_scaling(4, 4, 0, 0, 0, 0, 64, 64, 32, 32);
    let (mut got, mut expected) = (vec![0u16; 4], vec![0u16; 4]);
    crate::test_support::with_auto_backend!(b => {
        blend_compound_average::<u16>(b, &pred0, &pred1, BitDepth::Eight, 2, 2, CompoundBlend::average_with_implicit_mask(true), scaling, scaling, 32, 32, &mut got, 2).unwrap();
        blend::weighted_row::<u16>(b, &pred0, &pred1, BitDepth::Eight, CWP_EQUAL, &mut expected).unwrap();
    });
    assert_eq!(got, expected);
}

#[test]
fn mc_surfaces_scratch_and_storage_edges() {
    let mut ws = workspace(8, 6);
    let (src_rc, dst_rc) = (
        PlaneRect::new(0, 0, 4, 4).unwrap(),
        PlaneRect::new(0, 4, 4, 4).unwrap(),
    );
    let samples = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    ws.write_rect_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        src_rc,
        &samples,
        4,
    )
    .unwrap();
    intrabc_copy_plane_into(&mut ws, PlaneId::Y, src_rc, dst_rc).unwrap();
    let (stride, y) = (
        ws.plane(PlaneId::Y).unwrap().stride_samples(),
        ws.samples(PlaneId::Y).unwrap(),
    );
    assert_eq!(
        (
            &y[4 * stride..4 * stride + 4],
            &y[5 * stride..5 * stride + 4]
        ),
        (&[1, 2, 3, 4][..], &[5, 6, 7, 8][..])
    );

    reset_mc_tls();
    let mut scratch = McScratch::default();
    let use_bufs = || {
        let comp_ptr = with_compound_buf(|b| {
            b[0].resize(64, 0);
            b[0].as_ptr() as usize
        });
        let out_ptr = {
            let mut out = RecycledMcSamples::<u16>::take();
            out.resize(64, 0);
            out.as_ptr() as usize
        };
        [comp_ptr, out_ptr]
    };
    assert_eq!(
        scratch.with_installed(use_bufs),
        scratch.with_installed(use_bufs)
    );
    let predict = |len| {
        with_compound_primary_prediction(len, |buf| {
            assert_eq!(buf.len(), len);
            Ok(buf.as_ptr())
        })
        .unwrap()
    };
    let mut primary = McScratch::default();
    let first = primary.with_installed(|| predict(64));
    assert_eq!(
        (
            first,
            primary.compound_predictions[0].as_ptr(),
            primary.compound_predictions[1].capacity()
        ),
        (primary.with_installed(|| predict(16)), first, 0)
    );

    reset_mc_tls();
    let (mut outer, mut nested) = (McScratch::default(), McScratch::default());
    outer.compound_predictions[0].push(7);
    let ptr_of = || with_compound_buf(|b| b[0].as_ptr());
    let (p0, p1) = outer.with_installed(|| (ptr_of(), nested.with_installed(ptr_of)));
    assert_eq!(
        (p0, outer.compound_predictions[0].as_slice()),
        (p1, &[7][..])
    );
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
    outer.compound_predictions[0] = vec![37];
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            outer.with_installed(|| panic!("installed MC panic"));
        }))
        .is_err()
    );
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
    assert!(outer.with_installed(|| with_compound_buf(|b| b[0].as_slice() == [37])));
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
    reset_mc_tls();

    let full = PlaneRect::new(0, 0, 8, 8).unwrap();
    let (mut ws8, mut s8) = (workspace(8, 8), vec![7u16; 64]);
    s8[63] = 256;
    let err8 = CurrentFrameSurface::Frame(&mut ws8)
        .write_u16_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            full,
            &s8,
            8,
        )
        .unwrap_err();
    assert!(matches!(
        err8,
        ReconError::SampleValueUnsupportedStorage { value: 256, .. }
    ));
    assert!(
        ws8.rect_rows(PlaneId::Y, full)
            .unwrap()
            .flatten()
            .all(|&s| s == 0)
    );

    let (mut ws10, mut s10) = (
        workspace_for::<u16>(BitDepth::Ten, PixelFormat::Yuv420, 8, 8),
        vec![900u16; 64],
    );
    s10[63] = 1024;
    let err10 = CurrentFrameSurface::Frame(&mut ws10)
        .write_u16_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            full,
            &s10,
            8,
        )
        .unwrap_err();
    assert!(matches!(
        err10,
        ReconError::SampleOutOfRange {
            sample_index: 63,
            value: 1024,
            max: 1023,
            ..
        }
    ));
    assert!(
        ws10.rect_rows(PlaneId::Y, full)
            .unwrap()
            .flatten()
            .all(|&s| s == 0)
    );

    let (r0, r1) = (
        patterned_frame_with_format(PixelFormat::Yuv420, 17, 15, 11),
        patterned_frame_with_format(PixelFormat::Yuv420, 17, 15, 71),
    );
    let mut cblock = compound(
        [&r0, &r1],
        rect(0, 0, 8, 8),
        [MotionVector::ZERO; 2],
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    )
    .into_compound()
    .unwrap();
    cblock.rect.chroma_luma_x = 16;
    let (mut direct, mut general) = (workspace(17, 15), workspace(17, 15));
    assert!(!crate::test_support::with_auto_backend!(b => compound_average::predict_translational_direct(b, &mut CurrentFrameSurface::Frame(&mut direct), &cblock, ByteOffset::new(0))).unwrap());
    for ws in [&mut direct, &mut general] {
        crate::test_support::with_auto_backend!(b => predict_compound_into(b, &mut CurrentFrameSurface::Frame(ws), &cblock, ByteOffset::new(0))).unwrap();
    }
    for plane in PLANES {
        assert_eq!(
            direct.samples(plane).unwrap(),
            general.samples(plane).unwrap(),
            "{plane:?}"
        );
    }

    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        PlaneSize::new(10, 10).unwrap(),
        PlaneRect::new(0, 0, 10, 10).unwrap(),
    )
    .unwrap()
    .with_storage_luma_size(PlaneSize::new(16, 16).unwrap())
    .unwrap();
    let mut pad_ref = CurrentFrameWorkspace::new(info, 20u8).unwrap();
    pad_ref
        .write_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            PlaneRect::new(12, 12, 4, 4).unwrap(),
            &[100; 16],
            4,
        )
        .unwrap();
    let pad_ref = pad_ref.freeze().unwrap();
    for (is_comp, expected) in [(false, 100u8), (true, 60)] {
        let mut out = CurrentFrameWorkspace::new(info, 0u8).unwrap();
        let blk = if is_comp {
            compound(
                [&pad_ref, &pad_ref],
                rect(0, 0, 4, 4),
                [MotionVector { row: 96, col: 96 }, MotionVector::ZERO],
                InterpolationFilter::EightTap,
                CompoundBlend::average_with_implicit_mask(true),
            )
        } else {
            single(
                &pad_ref,
                rect(0, 0, 4, 4),
                MotionVector { row: 96, col: 96 },
                InterpolationFilter::EightTap,
            )
        }
        .with_chroma(false);
        dispatch(&mut out, blk);
        let st = out.plane(PlaneId::Y).unwrap().stride_samples();
        for row in 0..4 {
            assert_eq!(
                &out.samples(PlaneId::Y).unwrap()[row * st..row * st + 4],
                &[expected; 4]
            );
        }
    }
}

#[test]
fn mc_warp_clipping_and_compound_paths() {
    let mk10 = |y, u, v| {
        frame_for(
            BitDepth::Ten,
            PixelFormat::Yuv420,
            8,
            8,
            vec![y; 64],
            vec![u; 16],
            vec![v; 16],
        )
    };
    let (f0, f1) = (mk10(40u16, 300, 900), mk10(760, 600, 300));
    let block = compound(
        [&f0, &f1],
        rect(0, 0, 8, 8),
        [MotionVector::ZERO; 2],
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    );
    let warp = Some(IDENTITY_WARP_PARAMS);
    for models in [[warp, None], [None, warp], [warp, warp]] {
        let dec = dispatch_freeze(
            workspace_for(BitDepth::Ten, PixelFormat::Yuv420, 8, 8),
            block.with_compound_warp(models),
        );
        assert_eq!(visible_samples(&dec, PlaneId::Y), [400; 64]);
        assert_eq!(visible_samples(&dec, PlaneId::U), [450; 16]);
        assert_eq!(visible_samples(&dec, PlaneId::V), [600; 16]);
    }

    let r16 = patterned_frame(16, 8);
    let r16_y = visible_samples(&r16, PlaneId::Y);
    for (rc, rows, split) in [
        (rect(8, 0, 16, 8), 8usize, 8usize),
        (rect(12, 0, 8, 4), 4, 12),
    ] {
        let dec = dispatch_freeze(
            workspace(16, 8),
            InterBlockParams::single_warp(
                ReferenceSamples::settled(&r16),
                rc,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                IDENTITY_WARP_PARAMS,
            )
            .with_chroma(false),
        );
        let y = visible_samples(&dec, PlaneId::Y);
        for row in 0..rows {
            assert_eq!(&y[row * 16..row * 16 + split], vec![0; split].as_slice());
            assert_eq!(
                &y[row * 16 + split..row * 16 + 16],
                &r16_y[row * 16 + split..row * 16 + 16]
            );
        }
        assert!(y[rows * 16..].iter().all(|&s| s == 0));
    }

    let (w, h) = (40usize, 24usize);
    let r40 = patterned_frame_with_format(PixelFormat::Yuv420, w, h, 7);
    let warp_params = [
        3 << 15,
        -(1 << 15),
        (1 << 16) + 448,
        -320,
        256,
        (1 << 16) - 192,
    ];
    let dec = dispatch_freeze(
        workspace(w, h),
        InterBlockParams::single_warp(
            ReferenceSamples::settled(&r40),
            rect(24, 8, 32, 32),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            warp_params,
        )
        .with_chroma(false),
    );
    let (y, ref_y) = (
        visible_samples(&dec, PlaneId::Y),
        visible_samples(&r40, PlaneId::Y),
    );
    let view = PlaneSlice::from_contiguous(&ref_y, w, h).unwrap();
    for (x, y0) in [(24, 8), (32, 8), (24, 16), (32, 16)] {
        let params = WarpPredictBlockParams {
            warp_params,
            block_x: x as i32,
            block_y: y0 as i32,
            subsampling_x: 0,
            subsampling_y: 0,
            reference_scale_x: 1 << 14,
            reference_scale_y: 1 << 14,
            first_x: 0,
            first_y: 0,
            last_x: w as i32 - 1,
            last_y: h as i32 - 1,
            bit_depth: BitDepth::Eight,
        };
        let mut section = [0i32; 64];
        splot_recon::warp_predict_block_into_with(
            crate::test_support::test_backend(),
            &view,
            &params,
            false,
            &mut section,
        )
        .unwrap();
        for (row, vals) in section.chunks_exact(8).enumerate() {
            assert!(
                y[(y0 + row) * w + x..][..8]
                    .iter()
                    .copied()
                    .eq(vals.iter().map(|&v| v.clamp(0, 255) as u8)),
                "({x}, {y0})"
            );
        }
    }

    let frame_sz = PlaneSize::new(48, 32).unwrap();
    let rc = rect(8, 8, 24, 16);
    let plane_ref = Plane::from_vec(
        PlaneSize::new(32, 32).unwrap(),
        32,
        PlaneRect::new(0, 0, 32, 32).unwrap(),
        (0..32 * 32).map(|i| ((i * 37) % 256) as u8).collect(),
    )
    .unwrap();
    let view = plane_ref.as_plane_ref();
    for (plane, sub_x, sub_y) in mc_planes(PixelFormat::Yuv420) {
        let (x, y, pw, ph) = rc.plane_rect(plane, sub_x, sub_y);
        let sc = derive_plane_scaling(x as i32, y as i32, 0, 0, sub_x, sub_y, 48, 32, 48, 32);
        let params = WarpPredictBlockParams {
            warp_params: [154_344, -132_240, 50_000, 22_000, -16_000, 78_000],
            block_x: x as i32,
            block_y: y as i32,
            subsampling_x: sub_x as u8,
            subsampling_y: sub_y as u8,
            reference_scale_x: sc.scale_x,
            reference_scale_y: sc.scale_y,
            first_x: 0,
            first_y: 0,
            last_x: sc.last_x,
            last_y: sc.last_y,
            bit_depth: BitDepth::Eight,
        };
        let bounds = ext_warp_bounds(&params, rc, plane, [pw, ph], frame_sz, sc);
        let (mut got, mut want) = (vec![0i32; pw * ph], vec![0i32; pw * ph]);
        crate::test_support::with_auto_backend!(b => {
            ext_warp_predict_block_with(b, &view, &params, [pw, ph], &bounds, ExtWarpOutput::Compound(&mut got)).unwrap();
            for i4 in 0..ph / 4 {
                for j4 in 0..pw / 4 {
                    let [first_x, first_y, last_x, last_y] = bounds((j4 & !1) * 4, (i4 & !1) * 4);
                    let unit = splot_recon::ext_warp_predict_unit_with(b, &view, &WarpPredictBlockParams { first_x, first_y, last_x, last_y, ..params }, i4, j4, true).unwrap();
                    for r in 0..4 {
                        want[(i4 * 4 + r) * pw + j4 * 4..][..4].copy_from_slice(&unit[r * 4..][..4]);
                    }
                }
            }
        });
        assert_eq!(got, want);
    }
}

fn workspace(w: usize, h: usize) -> CurrentFrameWorkspace<u8> {
    workspace_with_format(PixelFormat::Yuv420, w, h)
}

fn workspace_with_format(fmt: PixelFormat, w: usize, h: usize) -> CurrentFrameWorkspace<u8> {
    workspace_for(BitDepth::Eight, fmt, w, h)
}

pub(super) fn workspace_for<T: ReconSample>(
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
    width: usize,
    height: usize,
) -> CurrentFrameWorkspace<T> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        pixel_format,
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    CurrentFrameWorkspace::new(info, T::default()).unwrap()
}

fn patterned_frame(w: usize, h: usize) -> DecodedFrame<u8> {
    let cw = w.div_ceil(2) * h.div_ceil(2);
    frame_for(
        BitDepth::Eight,
        PixelFormat::Yuv420,
        w,
        h,
        (0..w * h).map(|s| s as u8).collect(),
        (0..cw).map(|s| 100 + s as u8).collect(),
        (0..cw).map(|s| 150 + s as u8).collect(),
    )
}

fn patterned_frame_with_format(
    fmt: PixelFormat,
    w: usize,
    h: usize,
    seed: usize,
) -> DecodedFrame<u8> {
    let samples = |len, off| {
        (0..len)
            .map(|i| ((i * 29 + seed + off) % 251) as u8)
            .collect()
    };
    let chroma_len = w.div_ceil(1 << fmt.subsampling_x()) * h.div_ceil(1 << fmt.subsampling_y());
    frame_for(
        BitDepth::Eight,
        fmt,
        w,
        h,
        samples(w * h, 0),
        samples(chroma_len, 37),
        samples(chroma_len, 83),
    )
}

fn flat_frame(width: usize, height: usize, y: u8, u: u8, v: u8) -> DecodedFrame<u8> {
    flat_frame_with_format(PixelFormat::Yuv420, width, height, y, u, v)
}

fn flat_frame_with_format(
    fmt: PixelFormat,
    width: usize,
    height: usize,
    y: u8,
    u: u8,
    v: u8,
) -> DecodedFrame<u8> {
    let chroma_len =
        width.div_ceil(1 << fmt.subsampling_x()) * height.div_ceil(1 << fmt.subsampling_y());
    frame_for(
        BitDepth::Eight,
        fmt,
        width,
        height,
        vec![y; width * height],
        vec![u; chroma_len],
        vec![v; chroma_len],
    )
}

pub(super) fn frame_for<T: ReconSample>(
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
    width: usize,
    height: usize,
    y: Vec<T>,
    u: Vec<T>,
    v: Vec<T>,
) -> DecodedFrame<T> {
    let (lsz, lrc) = (
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    );
    let (cw, ch) = (
        width.div_ceil(1 << pixel_format.subsampling_x()),
        height.div_ceil(1 << pixel_format.subsampling_y()),
    );
    let (csz, crc) = (
        PlaneSize::new(cw, ch).unwrap(),
        PlaneRect::new(0, 0, cw, ch).unwrap(),
    );
    let info =
        DecodedFrameInfo::new(OutputIndex::new(0), bit_depth, pixel_format, lsz, lrc).unwrap();
    let mk = |sz, st, vr, s| Plane::from_vec(sz, st, vr, s).unwrap();
    let planes = if pixel_format == PixelFormat::Monochrome {
        FramePlanes::new(mk(lsz, width, lrc, y), None, None)
    } else {
        FramePlanes::new(
            mk(lsz, width, lrc, y),
            Some(mk(csz, cw, crc, u)),
            Some(mk(csz, cw, crc, v)),
        )
    };
    DecodedFrame::try_new(info, planes).unwrap()
}

fn band_surface(
    ws: &mut CurrentFrameWorkspace<u8>,
    luma: PlaneRect,
) -> splot_recon::CurrentFrameRect<'_, u8> {
    fn band(
        plane: splot_recon::PlaneMut<'_, u8>,
        (top, bottom): (usize, usize),
        shift: u8,
    ) -> (&mut [u8], usize) {
        let stride = plane.stride_samples();
        (
            &mut plane.into_samples()
                [(top >> shift) * stride..bottom.div_ceil(1 << shift) * stride],
            stride,
        )
    }
    let (info, rows) = (ws.info(), (luma.y(), luma.y() + luma.height()));
    let shift = info.pixel_format().subsampling_y();
    let [y, u, v] = ws.planes_mut().unwrap();
    let planes = [
        Some(band(y.unwrap(), rows, 0)),
        u.map(|u| band(u, rows, shift)),
        v.map(|v| band(v, rows, shift)),
    ];
    splot_recon::CurrentFrameRect::from_bands(
        info,
        splot_recon::KernelSelection::default(),
        luma,
        planes,
    )
    .unwrap()
}

fn visible_samples<T: ReconSample>(frame: &DecodedFrame<T>, plane: PlaneId) -> Vec<T> {
    frame
        .plane(plane)
        .unwrap()
        .visible_rows()
        .flat_map(|row| row.iter().copied())
        .collect()
}

fn timing_blend_cases<T: ReconSample>(depth: BitDepth) {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let frame = 32;
    let scaling = derive_plane_scaling(0, 0, 0, 0, 0, 0, frame, frame, frame, frame);
    for (width, shape) in [
        (3, "padded4"),
        (4, "lanes4"),
        (8, "lanes8"),
        (11, "overlap4"),
    ] {
        let src = |bias: i32| {
            (0..width as i32)
                .map(|i| ((i * 179 + bias) % 1200 - 35) * 16 + 3)
                .collect::<Vec<_>>()
        };
        let (left, right) = (src(157), src(379));
        for (pattern, origin, weight) in
            [("uniform", 0, 12), ("outside", -16, 8), ("crossing", -2, 8)]
        {
            let first = PlaneScaling {
                start_x: origin << 10,
                ..scaling
            };
            let blend = CompoundBlend::Average {
                implicit_mask: true,
                cwp_weight: weight,
            };
            let label = format!("compound/blend/{pattern}/{depth:?}/{width}x1");
            let route = format!(
                "compound.blend.{pattern}.{shape}.{}.{}",
                T::TYPE_NAME,
                backend.kind()
            );
            let descriptor = format!(
                r#"{{"version":1,"operation":"compound.blend","sample_type":"{}","bit_depth":{},"shape":[{width},1],"frame":[32,32],"first_x":{origin},"second_x":0,"cwp_weight":{weight},"pixels_per_call":{width},"parity":true}}"#,
                T::TYPE_NAME,
                depth.bits()
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    left.iter()
                        .chain(&right)
                        .flat_map(|x| x.to_le_bytes())
                        .chain(origin.to_le_bytes())
                        .chain(weight.to_le_bytes()),
                ),
                implementation: &route,
                source: KernelSource::Composite,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: true,
            };
            let mut out = vec![T::try_from_u16(107).unwrap(); width + 2];
            checked_case(
                &label,
                &fixture,
                out.as_mut_slice(),
                |dst| {
                    blend_compound_average(
                        backend,
                        black_box(&left),
                        black_box(&right),
                        depth,
                        width,
                        1,
                        blend,
                        first,
                        scaling,
                        frame as usize,
                        frame as usize,
                        &mut dst[1..=width],
                        width,
                    )
                    .unwrap();
                },
                |dst, ()| {
                    assert_eq!((dst[0].to_u16(), dst[width + 1].to_u16()), (107, 107));
                    for col in 0..width {
                        let w = if weight != 8 {
                            i32::from(weight)
                        } else if origin + col as i32 >= 0 {
                            8
                        } else {
                            0
                        };
                        let expected = round2_i32(w * left[col] + (16 - w) * right[col], 8)
                            .clamp(0, i32::from(depth.max_sample()));
                        assert_eq!(
                            i32::from(dst[col + 1].to_u16()),
                            expected,
                            "{label} at {col}"
                        );
                    }
                },
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_compound_blend() {
    timing_blend_cases::<u8>(BitDepth::Eight);
    timing_blend_cases::<u16>(BitDepth::Ten);
}
