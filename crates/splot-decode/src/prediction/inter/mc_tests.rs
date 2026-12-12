// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::prediction::inter::mv_scaling::derive_plane_scaling;
use splot_recon::{
    DecodedFrame, DecodedFrameInfo, FramePlanes, IDENTITY_WARP_PARAMS, OutputIndex, PixelFormat,
    Plane, PlaneSize, wedge_mask_into_with,
};

fn reset_mc_tls() {
    COMPOUND_PREDICTION_BUFFERS.with(|slot| slot.set(None));
    MC_SAMPLES_RECYCLER.with(|slot| *slot.borrow_mut() = [None, None]);
}

fn dispatch<T: ReconSample + Send>(
    workspace: &mut CurrentFrameWorkspace<T>,
    params: InterBlockParams<'_, T>,
) {
    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(workspace),
            params,
            ByteOffset::new(0),
        )
    })
    .expect("inter block dispatch");
}

fn shifted_references(width: usize, height: usize) -> [DecodedFrame<u8>; 2] {
    let pat = |x: usize, y: usize| ((x * 19 + y * 37 + x * y * 3) % 251) as u8;
    let y0: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).map(move |x| pat(x, y)))
        .collect();
    let y1: Vec<u8> = (0..height)
        .flat_map(|y| (0..width).map(move |x| pat((x + 2).min(width - 1), y)))
        .collect();
    let chroma = vec![128; width.div_ceil(2) * height.div_ceil(2)];
    [
        frame(width, height, y0, chroma.clone(), chroma.clone()),
        frame(width, height, y1, chroma.clone(), chroma),
    ]
}

#[test]
fn motion_compensation_planes_and_chroma_geometry() {
    assert_eq!(
        mc_planes(PixelFormat::Yuv420),
        [(PlaneId::Y, 0, 0), (PlaneId::U, 1, 1), (PlaneId::V, 1, 1)]
    );
    assert_eq!(
        mc_planes(PixelFormat::Yuv422),
        [(PlaneId::Y, 0, 0), (PlaneId::U, 1, 0), (PlaneId::V, 1, 0)]
    );
    assert_eq!(
        mc_planes(PixelFormat::Yuv444),
        [(PlaneId::Y, 0, 0), (PlaneId::U, 0, 0), (PlaneId::V, 0, 0)]
    );
    assert_eq!(
        McBlockRect::from_luma_rect(0, 0, 17, 19).plane_rect(PlaneId::U, 1, 1),
        (0, 0, 9, 10)
    );
    assert_eq!(
        McBlockRect::from_luma_rect(1, 1, 8, 8).plane_rect(PlaneId::V, 1, 1),
        (0, 0, 5, 5)
    );
}

#[test]
fn intrabc_integer_copy_clips_bottom_edge_to_coded_storage() {
    let mut workspace = workspace(8, 6);
    let source = PlaneRect::new(0, 0, 4, 4).expect("source rect");
    let target = PlaneRect::new(0, 4, 4, 4).expect("nominal target rect");
    let samples = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    workspace
        .write_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            source,
            &samples,
            4,
        )
        .expect("source samples");
    intrabc_copy_plane_into(&mut workspace, PlaneId::Y, source, target)
        .expect("edge-clipped IntraBC copy");
    let stride = workspace.plane(PlaneId::Y).expect("luma").stride_samples();
    let y = workspace.samples(PlaneId::Y).expect("luma samples");
    assert_eq!(&y[4 * stride..4 * stride + 4], [1, 2, 3, 4]);
    assert_eq!(&y[5 * stride..5 * stride + 4], [5, 6, 7, 8]);
}

#[test]
fn mc_worker_scratch_reuses_nests_and_restores_on_panic() {
    reset_mc_tls();
    let mut scratch = McScratch::default();
    let use_buffers = || {
        let compound = COMPOUND_PREDICTION_BUFFERS.with(|slot| {
            let mut buffers = slot.take().unwrap_or_default();
            buffers[0].resize(64, 0);
            let ptr = buffers[0].as_ptr() as usize;
            slot.set(Some(buffers));
            ptr
        });
        let output_ptr = {
            let mut output = RecycledMcSamples::<u16>::take();
            output.resize(64, 0);
            output.as_ptr() as usize
        };
        [compound, output_ptr]
    };
    assert_eq!(
        scratch.with_installed(use_buffers),
        scratch.with_installed(use_buffers)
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
    assert_eq!(first, primary.with_installed(|| predict(16)));
    assert_eq!(primary.compound_predictions[0].as_ptr(), first);
    assert_eq!(primary.compound_predictions[1].capacity(), 0);

    reset_mc_tls();
    let mut outer = McScratch::default();
    outer.compound_predictions[0].push(7);
    let mut nested = McScratch::default();
    let ptr_of = || {
        COMPOUND_PREDICTION_BUFFERS.with(|slot| {
            let b = slot.take().expect("compound buffers");
            let p = b[0].as_ptr();
            slot.set(Some(b));
            p
        })
    };
    let (p0, p1) = outer.with_installed(|| (ptr_of(), nested.with_installed(ptr_of)));
    assert_eq!(p0, p1);
    assert_eq!(outer.compound_predictions[0], [7]);
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));

    outer.compound_predictions[0] = vec![37];
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        outer.with_installed(|| panic!("installed MC panic"));
    }));
    assert!(res.is_err());
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
    assert!(outer.with_installed(|| {
        COMPOUND_PREDICTION_BUFFERS.with(|slot| {
            let b = slot.take().expect("restored");
            let ok = b[0].as_slice() == [37];
            slot.set(Some(b));
            ok
        })
    }));
    MC_INSTALL_DEPTH.with(|d| assert_eq!(d.get(), 0));
    reset_mc_tls();
}

#[test]
fn dispatcher_copies_reference_planes_across_formats_extents_and_modes() {
    for format in [PixelFormat::Yuv422, PixelFormat::Yuv444] {
        let reference = flat_frame_with_format(format, 8, 8, 40, 90, 120);
        let settled = ReferenceSamples::settled(&reference);
        let rect = McBlockRect::from_luma_rect(0, 0, 8, 8);
        for params in [
            InterBlockParams::single(
                settled,
                rect,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
            ),
            InterBlockParams::compound_average(
                settled,
                settled,
                rect,
                MotionVector::ZERO,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                CompoundBlend::default(),
            ),
            InterBlockParams::single_warp(
                settled,
                rect,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                IDENTITY_WARP_PARAMS,
            ),
        ] {
            let mut ws = workspace_with_format(format, 8, 8);
            dispatch(&mut ws, params);
            let decoded = ws.freeze().expect("freeze");
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                assert_eq!(
                    visible_samples(&decoded, plane),
                    visible_samples(&reference, plane),
                    "{format:?} {plane:?}"
                );
            }
        }
    }
    for (w, h) in [(8, 8), (9, 11)] {
        let reference = patterned_frame(w, h);
        let mut ws = workspace(w, h);
        dispatch(
            &mut ws,
            InterBlockParams::single(
                ReferenceSamples::settled(&reference),
                McBlockRect::from_luma_rect(0, 0, w, h),
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
            ),
        );
        let decoded = ws.freeze().expect("freeze");
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(
                visible_samples(&decoded, plane),
                visible_samples(&reference, plane)
            );
        }
    }
    let reference = patterned_frame(8, 8);
    let mut ws = workspace(8, 8);
    dispatch(
        &mut ws,
        InterBlockParams::single(
            ReferenceSamples::settled(&reference),
            McBlockRect::from_luma_rect(4, 4, 8, 8),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
        ),
    );
    let decoded = ws.freeze().expect("freeze");
    for (plane, width, start) in [(PlaneId::Y, 8, 4), (PlaneId::U, 4, 2), (PlaneId::V, 4, 2)] {
        let ref_s = visible_samples(&reference, plane);
        let mut expected = vec![0; ref_s.len()];
        for y in start..width {
            for x in start..width {
                expected[y * width + x] = ref_s[y * width + x];
            }
        }
        assert_eq!(visible_samples(&decoded, plane), expected);
    }
}

#[test]
fn converted_prediction_write_is_fail_atomic() {
    let rect = PlaneRect::new(0, 0, 8, 8).expect("full plane");
    let mut ws8 = workspace(8, 8);
    let mut s8 = vec![7; 64];
    s8[63] = 256;
    let err = CurrentFrameSurface::Frame(&mut ws8)
        .write_u16_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            rect,
            &s8,
            8,
        )
        .expect_err("reject u8 overflow");
    assert!(matches!(
        err,
        ReconError::SampleValueUnsupportedStorage { value: 256, .. }
    ));
    assert!(
        ws8.rect_rows(PlaneId::Y, rect)
            .unwrap()
            .flatten()
            .all(|&s| s == 0)
    );

    let mut ws10 = workspace_for::<u16>(BitDepth::Ten, PixelFormat::Yuv420, 8, 8);
    let mut s10 = vec![900; 64];
    s10[63] = 1024;
    let err = CurrentFrameSurface::Frame(&mut ws10)
        .write_u16_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            rect,
            &s10,
            8,
        )
        .expect_err("reject 10-bit overflow");
    assert!(matches!(
        err,
        ReconError::SampleOutOfRange {
            sample_index: 63,
            value: 1024,
            max: 1023,
            ..
        }
    ));
    assert!(
        ws10.rect_rows(PlaneId::Y, rect)
            .unwrap()
            .flatten()
            .all(|&s| s == 0)
    );
}

#[test]
fn dispatcher_blends_compound_modes_and_sub8x8_chroma() {
    let r0 = flat_frame(8, 8, 40, 90, 120);
    let r1 = flat_frame(8, 8, 80, 110, 140);
    let s = dispatch_compound_samples(
        ReferenceSamples::settled(&r0),
        ReferenceSamples::settled(&r1),
        CompoundBlend::default(),
    );
    assert_eq!(
        (s.0, s.1, s.2),
        (vec![60; 64], vec![100; 16], vec![130; 16])
    );
    let cwp = dispatch_compound_samples(
        ReferenceSamples::settled(&r0),
        ReferenceSamples::settled(&r1),
        CompoundBlend::default().average_with_cwp_weight(12),
    );
    assert_eq!(
        (cwp.0, cwp.1, cwp.2),
        (vec![50; 64], vec![95; 16], vec![125; 16])
    );

    let o0 = flat_frame(9, 11, 40, 90, 120);
    let o1 = flat_frame(9, 11, 80, 110, 140);
    let mut odd = workspace(9, 11);
    dispatch(
        &mut odd,
        InterBlockParams::compound_average(
            ReferenceSamples::settled(&o0),
            ReferenceSamples::settled(&o1),
            McBlockRect::from_luma_rect(0, 0, 9, 11),
            MotionVector::ZERO,
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            CompoundBlend::default(),
        ),
    );
    let dec = odd.freeze().expect("freeze");
    assert_eq!(visible_samples(&dec, PlaneId::Y), vec![60; 9 * 11]);
    assert_eq!(visible_samples(&dec, PlaneId::U), vec![100; 5 * 6]);
    assert_eq!(visible_samples(&dec, PlaneId::V), vec![130; 5 * 6]);

    let mut sub = workspace(8, 8);
    dispatch(
        &mut sub,
        InterBlockParams::compound_average(
            ReferenceSamples::settled(&r0),
            ReferenceSamples::settled(&r1),
            McBlockRect::from_luma_rect(0, 0, 8, 8),
            MotionVector::ZERO,
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            CompoundBlend::default(),
        )
        .with_sub8x8_chroma(true),
    );
    let sub = sub.freeze().expect("freeze");
    assert_eq!(visible_samples(&sub, PlaneId::Y), vec![60; 64]);
    assert_eq!(visible_samples(&sub, PlaneId::U), vec![90; 16]);
    assert_eq!(visible_samples(&sub, PlaneId::V), vec![120; 16]);

    let pat = patterned_frame(16, 16);
    let (mut warped, mut trans) = (workspace(16, 16), workspace(16, 16));
    let rect = McBlockRect::from_luma_rect(0, 0, 8, 8);
    dispatch(
        &mut warped,
        InterBlockParams::single_warp(
            ReferenceSamples::settled(&pat),
            rect,
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            [1 << 16, 0, 1 << 16, 0, 0, 1 << 16],
        )
        .with_sub8x8_chroma(true),
    );
    dispatch(
        &mut trans,
        InterBlockParams::single(
            ReferenceSamples::settled(&pat),
            rect,
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
        ),
    );
    let (warped, trans) = (warped.freeze().unwrap(), trans.freeze().unwrap());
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

    let d0 = flat_frame(8, 8, 100, 0, 0);
    let d1 = flat_frame(8, 8, 100, 200, 200);
    let diff = dispatch_compound_samples(
        ReferenceSamples::settled(&d0),
        ReferenceSamples::settled(&d1),
        CompoundBlend::DiffWeighted { inverse: false },
    );
    assert_eq!(
        (diff.0, diff.1, diff.2),
        (vec![100; 64], vec![81; 16], vec![81; 16])
    );

    let w0 = flat_frame(8, 8, 64, 64, 64);
    let w1 = flat_frame(8, 8, 0, 0, 0);
    let mask = |sign, sub| {
        let mut mask = [0; 16];
        crate::test_support::with_auto_backend!(backend => {
            wedge_mask_into_with(backend, &mut mask, (4, 4), (8, 8), (0, sign), sub)
        })
        .expect("wedge mask");
        mask[0]
    };
    let wedge = dispatch_compound_samples(
        ReferenceSamples::settled(&w0),
        ReferenceSamples::settled(&w1),
        CompoundBlend::Wedge {
            index: 0,
            sign: false,
        },
    );
    assert_eq!(wedge.0[0], mask(false, (0, 0)));
    assert_eq!(wedge.1[0], mask(false, (1, 1)));
    let inv = dispatch_compound_samples(
        ReferenceSamples::settled(&w0),
        ReferenceSamples::settled(&w1),
        CompoundBlend::Wedge {
            index: 0,
            sign: true,
        },
    );
    assert_eq!(inv.0[0], mask(true, (0, 0)));

    let r_imp = patterned_frame(32, 8);
    let mut imp = workspace(32, 8);
    dispatch(
        &mut imp,
        InterBlockParams::compound_average(
            ReferenceSamples::settled(&r_imp),
            ReferenceSamples::settled(&r_imp),
            McBlockRect::from_luma_rect(0, 0, 32, 4),
            MotionVector { row: 0, col: 32 },
            MotionVector { row: 0, col: -128 },
            InterpolationFilter::EightTap,
            CompoundBlend::average_with_implicit_mask(true),
        ),
    );
    let y = visible_samples(&imp.freeze().unwrap(), PlaneId::Y);
    assert_eq!((y[0], y[20], y[28]), (4, 14, 12));
}

#[test]
fn compound_warp_blends_both_lists_at_luma_and_chroma_sizes() {
    let (depth, format) = (BitDepth::Ten, PixelFormat::Yuv420);
    let frame = |y, u, v| frame_for(depth, format, 8, 8, vec![y; 64], vec![u; 16], vec![v; 16]);
    let first = frame(40u16, 300, 900);
    let second = frame(760, 600, 300);
    let block = InterBlockParams::compound_average(
        ReferenceSamples::settled(&first),
        ReferenceSamples::settled(&second),
        McBlockRect::from_luma_rect(0, 0, 8, 8),
        MotionVector::ZERO,
        MotionVector::ZERO,
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    );
    let warp = Some(IDENTITY_WARP_PARAMS);
    for models in [[warp, None], [None, warp], [warp, warp]] {
        let mut ws = workspace_for(depth, format, 8, 8);
        dispatch(&mut ws, block.with_compound_warp(models));
        let decoded = ws.freeze().unwrap();
        assert_eq!(visible_samples(&decoded, PlaneId::Y), [400; 64]);
        assert_eq!(visible_samples(&decoded, PlaneId::U), [450; 16]);
        assert_eq!(visible_samples(&decoded, PlaneId::V), [600; 16]);
    }
}

#[test]
fn single_reference_u8_frame_and_band_surfaces_match_across_chroma_formats_and_edges() {
    for format in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let (width, height) = (17, 15);
        let reference = patterned_frame_with_format(format, width, height, 23);
        for (block_rect, mv, interp) in [
            (
                McBlockRect::from_luma_rect(0, 0, width, height),
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
            ),
            (
                McBlockRect::from_luma_rect(0, 1, width, height - 1),
                MotionVector { row: 5, col: -3 },
                InterpolationFilter::EightTapSharp,
            ),
        ] {
            let block = InterBlockParams::single(
                ReferenceSamples::settled(&reference),
                block_rect,
                mv,
                interp,
            );
            let mut direct = workspace_with_format(format, width, height);
            let mut staged = workspace_with_format(format, width, height);
            let luma_rect = PlaneRect::new(
                block_rect.luma_x,
                block_rect.luma_y,
                block_rect.luma_w,
                block_rect.luma_h,
            )
            .unwrap();
            {
                let mut surface = band_surface(&mut staged, luma_rect);
                for mut sink in [
                    CurrentFrameSurface::Frame(&mut direct),
                    CurrentFrameSurface::Rect(&mut surface),
                ] {
                    crate::test_support::with_auto_backend!(backend => {
                        motion_compensate_inter_block_into(backend, &mut sink, block, ByteOffset::new(0))
                    })
                    .expect("u8 single-reference prediction");
                }
            }
            let (direct, staged) = (direct.freeze().unwrap(), staged.freeze().unwrap());
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                assert_eq!(
                    visible_samples(&direct, plane),
                    visible_samples(&staged, plane),
                    "{format:?} {plane:?}"
                );
            }
        }
    }
}

#[test]
fn dispatcher_optflow_and_refinemv_grids() {
    for format in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let r0 = flat_frame_with_format(format, 8, 8, 40, 90, 120);
        let r1 = flat_frame_with_format(format, 8, 8, 80, 110, 140);
        let mut ws = workspace_with_format(format, 8, 8);
        let params = InterBlockParams::compound_average(
            ReferenceSamples::settled(&r0),
            ReferenceSamples::settled(&r1),
            McBlockRect::from_luma_rect(0, 0, 8, 8),
            MotionVector::ZERO,
            MotionVector::ZERO,
            InterpolationFilter::EightTapSharp,
            CompoundBlend::default(),
        )
        .with_optflow_distances(Some([1, -1]));
        let grid = refined_units(&CurrentFrameSurface::Frame(&mut ws), params);
        assert_eq!(
            grid.temporal_mvs_at_luma_offset(0, 0).unwrap(),
            [MotionVector::ZERO; 2]
        );
        dispatch(&mut ws, params);
        let decoded = ws.freeze().unwrap();
        assert_eq!(visible_samples(&decoded, PlaneId::Y), vec![60; 64]);
        let chroma_len = 64 >> (format.subsampling_x() + format.subsampling_y());
        assert_eq!(visible_samples(&decoded, PlaneId::U), vec![100; chroma_len]);
        assert_eq!(visible_samples(&decoded, PlaneId::V), vec![130; chroma_len]);
    }

    let [r0, r1] = shifted_references(32, 32);
    let derive = |interp| {
        let mut ws = workspace(32, 32);
        refined_units(
            &CurrentFrameSurface::Frame(&mut ws),
            InterBlockParams::compound_average(
                ReferenceSamples::settled(&r0),
                ReferenceSamples::settled(&r1),
                McBlockRect::from_luma_rect(8, 8, 8, 8),
                MotionVector { row: 3, col: 5 },
                MotionVector { row: -5, col: -3 },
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
    let grid = refined_units(
        &CurrentFrameSurface::Frame(&mut ws),
        make_refinemv(&r0, &r1),
    );
    assert_eq!(
        grid.temporal_mvs_at_luma_offset(0, 0).unwrap(),
        [
            MotionVector { row: 0, col: 8 },
            MotionVector { row: 0, col: -8 }
        ]
    );
    let no_search = refined_units(
        &CurrentFrameSurface::Frame(&mut ws),
        make_refinemv(&r0, &r1).with_refinemv_search(false),
    );
    assert_eq!(
        no_search.temporal_mvs_at_luma_offset(0, 0).unwrap(),
        [MotionVector::ZERO; 2]
    );

    let flat = flat_frame(32, 32, 80, 128, 128);
    let sw = refined_units(
        &CurrentFrameSurface::Frame(&mut ws),
        make_refinemv(&flat, &flat).with_switchable_refinemv(true),
    );
    assert_eq!(
        sw.temporal_mvs_at_luma_offset(0, 0).unwrap(),
        [
            MotionVector { row: -16, col: -16 },
            MotionVector { row: 16, col: 16 }
        ]
    );
}

fn refined_units<T: ReconSample>(
    sink: &CurrentFrameSurface<'_, '_, T>,
    block: InterBlockParams<'_, T>,
) -> RefinedUnits {
    let compound = block.into_compound().expect("compound block");
    let mut units = RefinedUnits::default();
    crate::test_support::with_auto_backend!(backend => {
        refine_block_units(backend, sink, &compound, &mut units, ByteOffset::new(0))
    })
    .expect("refined units");
    units
}

#[test]
fn u8_translational_compound_direct_fallback_matches_the_general_path() {
    let (width, height) = (17, 15);
    let r0 = patterned_frame_with_format(PixelFormat::Yuv420, width, height, 11);
    let r1 = patterned_frame_with_format(PixelFormat::Yuv420, width, height, 71);
    let mut block = InterBlockParams::compound_average(
        ReferenceSamples::settled(&r0),
        ReferenceSamples::settled(&r1),
        McBlockRect::from_luma_rect(0, 0, 8, 8),
        MotionVector::ZERO,
        MotionVector::ZERO,
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    )
    .into_compound()
    .unwrap();
    block.rect.chroma_luma_x = 16;

    let mut direct = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, width, height);
    let fell_back = !crate::test_support::with_auto_backend!(backend => {
        compound_average::predict_translational_direct(backend, &mut CurrentFrameSurface::Frame(&mut direct), &block, ByteOffset::new(0))
    })
    .unwrap();
    assert!(fell_back);
    let mut general = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, width, height);
    for ws in [&mut direct, &mut general] {
        crate::test_support::with_auto_backend!(backend => {
            predict_compound_into(backend, &mut CurrentFrameSurface::Frame(ws), &block, ByteOffset::new(0))
        })
        .unwrap();
    }
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            direct.samples(plane).unwrap(),
            general.samples(plane).unwrap(),
            "{plane:?}"
        );
    }
}

#[test]
fn compound_blend_weighted_rows_and_scaled_implicit_mask() {
    fn check<T: ReconSample>(bit_depth: BitDepth) {
        for w in [1usize, 3, 4, 6, 8, 17, 24] {
            let pred0: Vec<i32> = (0..w as i32)
                .map(|i| (i * 7919 % 4500) * 16 - 3000)
                .collect();
            let pred1: Vec<i32> = (0..w as i32)
                .map(|i| (i * 104_729 % 5000) * 16 - 9000)
                .collect();
            for cwp_weight in [2, 8, 12, 14] {
                let mut output = vec![T::default(); w];
                crate::test_support::with_auto_backend!(backend => {
                    blend::weighted_row(backend, &pred0, &pred1, bit_depth, cwp_weight, &mut output)
                })
                .unwrap();
                for (col, sample) in output.iter().enumerate() {
                    let f = i32::from(cwp_weight);
                    let want = round2_i32(f * pred0[col] + (16 - f) * pred1[col], 8)
                        .clamp(0, i32::from(bit_depth.max_sample()))
                        as u16;
                    assert_eq!(
                        sample.to_u16(),
                        want,
                        "{bit_depth:?} w={w} cwp={cwp_weight} {col}"
                    );
                }
            }
        }
    }
    check::<u8>(BitDepth::Eight);
    check::<u16>(BitDepth::Eight);
    check::<u16>(BitDepth::Ten);

    let pred0 = [20 * 16, 60 * 16, 100 * 16, 140 * 16];
    let pred1 = [44 * 16, 120 * 16, 80 * 16, 180 * 16];
    let scaling = derive_plane_scaling(4, 4, 0, 0, 0, 0, 64, 64, 32, 32);
    let (mut got, mut expected) = (vec![0u16; 4], vec![0u16; 4]);
    crate::test_support::with_auto_backend!(backend => {
        blend_compound_average::<u16>(
            backend, &pred0, &pred1, BitDepth::Eight, 2, 2,
            CompoundBlend::average_with_implicit_mask(true), scaling, scaling, 32, 32, &mut got, 2,
        )
    })
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        blend::weighted_row::<u16>(backend, &pred0, &pred1, BitDepth::Eight, CWP_EQUAL, &mut expected)
    })
    .unwrap();
    assert_eq!(got, expected);
}

#[test]
fn warp_and_extended_warp_clip_units_beyond_frame() {
    let reference = patterned_frame(16, 8);
    let reference_y = visible_samples(&reference, PlaneId::Y);
    for (rect, rows, split) in [
        (McBlockRect::from_luma_rect(8, 0, 16, 8), 8usize, 8usize),
        (McBlockRect::from_luma_rect(12, 0, 8, 4), 4, 12),
    ] {
        let mut ws = workspace(16, 8);
        dispatch(
            &mut ws,
            InterBlockParams::single_warp(
                ReferenceSamples::settled(&reference),
                rect,
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                IDENTITY_WARP_PARAMS,
            )
            .with_chroma(false),
        );
        let y = visible_samples(&ws.freeze().unwrap(), PlaneId::Y);
        for row in 0..rows {
            assert_eq!(&y[row * 16..row * 16 + split], vec![0; split].as_slice());
            assert_eq!(
                &y[row * 16 + split..row * 16 + 16],
                &reference_y[row * 16 + split..row * 16 + 16]
            );
        }
        assert!(y[rows * 16..].iter().all(|&s| s == 0));
    }
}

#[test]
fn edge_clipped_sheared_warp_writes_its_visible_sections() {
    let (width, height) = (40usize, 24usize);
    let reference = patterned_frame_with_format(PixelFormat::Yuv420, width, height, 7);
    let mut ws = workspace(width, height);
    let warp_params = [
        3 << 15,
        -(1 << 15),
        (1 << 16) + 448,
        -320,
        256,
        (1 << 16) - 192,
    ];
    dispatch(
        &mut ws,
        InterBlockParams::single_warp(
            ReferenceSamples::settled(&reference),
            McBlockRect::from_luma_rect(24, 8, 32, 32),
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            warp_params,
        )
        .with_chroma(false),
    );
    let y = visible_samples(&ws.freeze().unwrap(), PlaneId::Y);
    let reference_y = visible_samples(&reference, PlaneId::Y);
    let view = PlaneSlice::from_contiguous(&reference_y, width, height).unwrap();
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
            last_x: width as i32 - 1,
            last_y: height as i32 - 1,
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
        for (row, values) in section.chunks_exact(8).enumerate() {
            let want = values.iter().map(|&v| v.clamp(0, 255) as u8);
            assert!(
                y[(y0 + row) * width + x..][..8].iter().copied().eq(want),
                "({x}, {y0})"
            );
        }
    }
}

#[test]
fn extended_warp_units_share_only_their_own_reference_box() {
    let frame = PlaneSize::new(48, 32).unwrap();
    let rect = McBlockRect::from_luma_rect(8, 8, 24, 16);
    for (plane, sub_x, sub_y) in mc_planes(PixelFormat::Yuv420) {
        let (x, y, w, h) = rect.plane_rect(plane, sub_x, sub_y);
        let scaling = derive_plane_scaling(x as i32, y as i32, 0, 0, sub_x, sub_y, 48, 32, 48, 32);
        let params = WarpPredictBlockParams {
            warp_params: [154_344, -132_240, 50_000, 22_000, -16_000, 78_000],
            block_x: x as i32,
            block_y: y as i32,
            subsampling_x: sub_x as u8,
            subsampling_y: sub_y as u8,
            reference_scale_x: scaling.scale_x,
            reference_scale_y: scaling.scale_y,
            first_x: 0,
            first_y: 0,
            last_x: scaling.last_x,
            last_y: scaling.last_y,
            bit_depth: BitDepth::Eight,
        };
        let bounds = ext_warp_bounds(&params, rect, plane, [w, h], frame, scaling);
        let plane_ref = splot_recon::Plane::from_vec(
            splot_recon::PlaneSize::new(32, 32).unwrap(),
            32,
            PlaneRect::new(0, 0, 32, 32).unwrap(),
            (0..32 * 32).map(|i| ((i * 37) % 256) as u8).collect(),
        )
        .unwrap();
        let view = plane_ref.as_plane_ref();
        let mut got = vec![0i32; w * h];
        let mut want = vec![0i32; w * h];
        crate::test_support::with_auto_backend!(backend => {
            ext_warp_predict_block_with(
                backend,
                &view,
                &params,
                [w, h],
                &bounds,
                ExtWarpOutput::Compound(&mut got),
            )
            .unwrap();
            for i4 in 0..h / 4 {
                for j4 in 0..w / 4 {
                    let [first_x, first_y, last_x, last_y] = bounds((j4 & !1) * 4, (i4 & !1) * 4);
                    let bounded = WarpPredictBlockParams {
                        first_x,
                        first_y,
                        last_x,
                        last_y,
                        ..params
                    };
                    let unit = splot_recon::ext_warp_predict_unit_with(
                        backend, &view, &bounded, i4, j4, true,
                    )
                    .unwrap();
                    for r in 0..4 {
                        want[(i4 * 4 + r) * w + j4 * 4..][..4].copy_from_slice(&unit[r * 4..][..4]);
                    }
                }
            }
        });
        assert_eq!(got, want);
    }
}

#[test]
fn prediction_reads_padded_reference_samples_and_masks_at_storage_edges() {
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
    let mut reference = CurrentFrameWorkspace::new(info, 20u8).unwrap();
    reference
        .write_rect_with(
            crate::test_support::test_backend(),
            PlaneId::Y,
            PlaneRect::new(12, 12, 4, 4).unwrap(),
            &[100; 16],
            4,
        )
        .unwrap();
    let reference = reference.freeze().unwrap();
    let samples = ReferenceSamples::settled(&reference);
    let rect = McBlockRect::from_luma_rect(0, 0, 4, 4);
    for compound in [false, true] {
        let mut output = CurrentFrameWorkspace::new(info, 0u8).unwrap();
        let block = if compound {
            InterBlockParams::compound_average(
                samples,
                samples,
                rect,
                MotionVector { row: 96, col: 96 },
                MotionVector::ZERO,
                InterpolationFilter::EightTap,
                CompoundBlend::average_with_implicit_mask(true),
            )
        } else {
            InterBlockParams::single(
                samples,
                rect,
                MotionVector { row: 96, col: 96 },
                InterpolationFilter::EightTap,
            )
        }
        .with_chroma(false);
        dispatch(&mut output, block);
        let expected = if compound { 60 } else { 100 };
        let stride = output.plane(PlaneId::Y).unwrap().stride_samples();
        for row in 0..4 {
            assert_eq!(
                &output.samples(PlaneId::Y).unwrap()[row * stride..row * stride + 4],
                &[expected; 4]
            );
        }
    }
}

fn workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u8> {
    workspace_with_format(PixelFormat::Yuv420, width, height)
}

fn workspace_with_format(
    pixel_format: PixelFormat,
    width: usize,
    height: usize,
) -> CurrentFrameWorkspace<u8> {
    workspace_for(BitDepth::Eight, pixel_format, width, height)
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

fn dispatch_compound_samples(
    r0: ReferenceSamples<'_, u8>,
    r1: ReferenceSamples<'_, u8>,
    blend: CompoundBlend,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut ws = workspace(8, 8);
    dispatch(
        &mut ws,
        InterBlockParams::compound_average(
            r0,
            r1,
            McBlockRect::from_luma_rect(0, 0, 8, 8),
            MotionVector::ZERO,
            MotionVector::ZERO,
            InterpolationFilter::EightTap,
            blend,
        ),
    );
    let dec = ws.freeze().unwrap();
    (
        visible_samples(&dec, PlaneId::Y),
        visible_samples(&dec, PlaneId::U),
        visible_samples(&dec, PlaneId::V),
    )
}

fn patterned_frame(width: usize, height: usize) -> DecodedFrame<u8> {
    let cw = width.div_ceil(2) * height.div_ceil(2);
    frame(
        width,
        height,
        (0..width * height).map(|s| s as u8).collect(),
        (0..cw).map(|s| 100 + s as u8).collect(),
        (0..cw).map(|s| 150 + s as u8).collect(),
    )
}

fn patterned_frame_with_format(
    pixel_format: PixelFormat,
    width: usize,
    height: usize,
    seed: usize,
) -> DecodedFrame<u8> {
    let samples = |len, offset| {
        (0..len)
            .map(|i| ((i * 29 + seed + offset) % 251) as u8)
            .collect()
    };
    let chroma_len = width.div_ceil(1 << pixel_format.subsampling_x())
        * height.div_ceil(1 << pixel_format.subsampling_y());
    frame_for(
        BitDepth::Eight,
        pixel_format,
        width,
        height,
        samples(width * height, 0),
        samples(chroma_len, 37),
        samples(chroma_len, 83),
    )
}

fn flat_frame(width: usize, height: usize, y: u8, u: u8, v: u8) -> DecodedFrame<u8> {
    flat_frame_with_format(PixelFormat::Yuv420, width, height, y, u, v)
}

fn flat_frame_with_format(
    pixel_format: PixelFormat,
    width: usize,
    height: usize,
    y: u8,
    u: u8,
    v: u8,
) -> DecodedFrame<u8> {
    let chroma_len = width.div_ceil(1 << pixel_format.subsampling_x())
        * height.div_ceil(1 << pixel_format.subsampling_y());
    frame_for(
        BitDepth::Eight,
        pixel_format,
        width,
        height,
        vec![y; width * height],
        vec![u; chroma_len],
        vec![v; chroma_len],
    )
}

fn frame(width: usize, height: usize, y: Vec<u8>, u: Vec<u8>, v: Vec<u8>) -> DecodedFrame<u8> {
    frame_for(BitDepth::Eight, PixelFormat::Yuv420, width, height, y, u, v)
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
    let luma_size = PlaneSize::new(width, height).unwrap();
    let luma_rect = PlaneRect::new(0, 0, width, height).unwrap();
    let (cw, ch) = (
        width.div_ceil(1 << pixel_format.subsampling_x()),
        height.div_ceil(1 << pixel_format.subsampling_y()),
    );
    let (chroma_size, chroma_rect) = (
        PlaneSize::new(cw, ch).unwrap(),
        PlaneRect::new(0, 0, cw, ch).unwrap(),
    );
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        pixel_format,
        luma_size,
        luma_rect,
    )
    .unwrap();
    let mk = |sz, st, vr, s| Plane::from_vec(sz, st, vr, s).unwrap();
    let planes = if pixel_format == PixelFormat::Monochrome {
        FramePlanes::new(mk(luma_size, width, luma_rect, y), None, None)
    } else {
        FramePlanes::new(
            mk(luma_size, width, luma_rect, y),
            Some(mk(chroma_size, cw, chroma_rect, u)),
            Some(mk(chroma_size, cw, chroma_rect, v)),
        )
    };
    DecodedFrame::try_new(info, planes).unwrap()
}

fn make_refinemv<'a>(
    r0: &'a DecodedFrame<u8>,
    r1: &'a DecodedFrame<u8>,
) -> InterBlockParams<'a, u8> {
    InterBlockParams::compound_average(
        ReferenceSamples::settled(r0),
        ReferenceSamples::settled(r1),
        McBlockRect::from_luma_rect(8, 8, 16, 16),
        MotionVector::ZERO,
        MotionVector::ZERO,
        InterpolationFilter::EightTapSharp,
        CompoundBlend::default(),
    )
    .with_refinemv(true)
}

fn band_surface(
    workspace: &mut CurrentFrameWorkspace<u8>,
    luma: PlaneRect,
) -> splot_recon::CurrentFrameRect<'_, u8> {
    fn band(
        plane: splot_recon::PlaneMut<'_, u8>,
        (top, bottom): (usize, usize),
        shift: u8,
    ) -> (&mut [u8], usize) {
        let stride = plane.stride_samples();
        let rows = (top >> shift) * stride..bottom.div_ceil(1 << shift) * stride;
        (&mut plane.into_samples()[rows], stride)
    }
    let (info, rows) = (workspace.info(), (luma.y(), luma.y() + luma.height()));
    let shift = info.pixel_format().subsampling_y();
    let [y, u, v] = workspace.planes_mut().unwrap();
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

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_compound_blend() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    fn cases<T: ReconSample>(depth: BitDepth) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        for (width, shape) in [
            (3, "padded4"),
            (4, "lanes4"),
            (8, "lanes8"),
            (11, "overlap4"),
        ] {
            let frame = 32;
            let source = |bias: i32| {
                (0..width as i32)
                    .map(|i| ((i * 179 + bias) % 1200 - 35) * 16 + 3)
                    .collect::<Vec<_>>()
            };
            let (left, right) = (source(157), source(379));
            for (pattern, origin, weight) in
                [("uniform", 0, 12), ("outside", -16, 8), ("crossing", -2, 8)]
            {
                let scaling = derive_plane_scaling(0, 0, 0, 0, 0, 0, frame, frame, frame, frame);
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
                let guard = T::try_from_u16(107).unwrap();
                let mut out = vec![guard; width + 2];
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
    cases::<u8>(BitDepth::Eight);
    cases::<u16>(BitDepth::Ten);
}
