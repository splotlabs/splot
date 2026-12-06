// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::headers::{EncoderStreamParams, EncoderToolFlags};
use crate::headers::{
    FrameFilterParams, FrameTiles, FrameWienerNs, KeyFrameTxParams, build_encoder_sequence_header,
    build_key_frame_header,
};
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, CdefStrengthSet, CdefStrengthSets, CoreSeqView, WienerNsCoeffs,
    WienerNsFrameFilterBank, WienerNsFrameFilterClass,
};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_recon::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize};

use super::*;
use splot_decode::codec_shared::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord;

const QINDEX: u32 = 120;

/// A luma texture of regions with different activity: flat, row and column
/// stripes, and noise of several strengths.
fn sample(x: usize, y: usize) -> u16 {
    let hash = (x * 7919 + y * 104_729 + (x * y) % 97) % 251;
    let value = match (x / 16 + y / 16 * 3) % 6 {
        0 => 120,
        1 => 60 + (y % 2) * 120,
        2 => 70 + (x % 3) * 50,
        3 => 100 + hash % 16,
        4 => 40 + hash % 160,
        _ => 30 + (x * 9 + y * 4) % 190,
    };
    value as u16
}

/// The publication check of the class map: with a 16-class bank whose class
/// `s` weighs only the vertical tap pair with `s - 8`, every luma sample of
/// the decoder's restoration is the one `SubclassLookup` of its
/// [`pc_wiener_cell_classes`] class predicts, at 8 and 10 bits, with CDEF and
/// CCSO off and on.
#[test]
fn cell_classes_are_the_classes_the_restoration_applies() {
    for (bit_depth, other) in [
        (BitDepthIdc::Eight, false),
        (BitDepthIdc::Ten, false),
        (BitDepthIdc::Eight, true),
        (BitDepthIdc::Ten, true),
    ] {
        check_cell_classes(bit_depth, other);
    }
}

fn check_cell_classes(bit_depth: BitDepthIdc, cdef_and_ccso: bool) {
    let (width, height) = (128usize, 128usize);
    let shift = if bit_depth == BitDepthIdc::Ten { 2 } else { 0 };
    let max = (255i32 << shift) | ((1 << shift) - 1);
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: width as u32,
        height: height as u32,
        bit_depth,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            loop_restoration: true,
            cdef: true,
            ccso: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let class = |s: i16| {
        let mut coeffs = [0i16; 16];
        coeffs[0] = s - 8;
        WienerNsFrameFilterClass {
            match_index: 0,
            merged: false,
            ref_bank: 0,
            subset: Some(0),
            wiener_ns_uv_sym: false,
            coeffs: WienerNsCoeffs::from_iter_checked(coeffs).unwrap(),
        }
    };
    let bank = WienerNsFrameFilterBank {
        classes: splot_core::tile::InlineVec::from_iter_checked((0..16).map(class)).unwrap(),
    };
    let mut filters = FrameFilterParams {
        lr_luma_unit_size: Some(64),
        lr_luma_wiener_ns: Some(FrameWienerNs {
            switchable: false,
            rst_ref_pic_idx: None,
            bank,
        }),
        ..FrameFilterParams::default()
    };
    if cdef_and_ccso {
        filters.cdef_damping = 4;
        filters.cdef_strengths = CdefStrengthSets::from_slice(&[CdefStrengthSet {
            y_pri_strength: 6,
            y_sec_strength: 2,
            uv_pri_strength: 0,
            uv_sec_strength: 0,
        }])
        .unwrap();
        filters.ccso[0] = CcsoPlaneParams {
            ccso_planes: true,
            ccso_bo_only: Some(false),
            ccso_scale_idx: Some(1),
            ccso_quant_idx: Some(0),
            ccso_ext_filter: Some(2),
            ccso_edge_clf: Some(false),
            ccso_max_band_log2: Some(3),
            ccso_offset_idx: CcsoOffsets::from_iter_checked(
                (0..72).map(|k| ((k * 5 + 3) % 8) as u8),
            )
            .unwrap(),
            ..CcsoPlaneParams::default()
        };
    }
    let view = CoreSeqView::from_sequence(&seq).unwrap();
    let core = build_key_frame_header(
        &view,
        QINDEX,
        0,
        &filters,
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        if shift == 0 {
            BitDepth::Eight
        } else {
            BitDepth::Ten
        },
        PixelFormat::Yuv420,
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    let mut workspace = CurrentFrameWorkspace::new(info, 0).unwrap();
    let luma: Vec<u16> = (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| (sample(x, y) << shift) | (x as u16 & ((1 << shift) - 1)))
        })
        .collect();
    workspace
        .write_rect_with(
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
                .unwrap()
                .backend(),
            PlaneId::Y,
            PlaneRect::new(0, 0, width, height).unwrap(),
            &luma,
            width,
        )
        .unwrap();
    let chroma = vec![128u16 << shift; width * height / 4];
    for id in [PlaneId::U, PlaneId::V] {
        let rect = PlaneRect::new(0, 0, width / 2, height / 2).unwrap();
        workspace
            .write_rect_with(
                splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
                    .unwrap()
                    .backend(),
                id,
                rect,
                &chroma,
                width / 2,
            )
            .unwrap();
    }
    let frame = workspace.freeze().unwrap();
    let mut tx_skip = Vec::new();
    for row in 0..height / 4 {
        for col in 0..width / 4 {
            tx_skip.push(WienerNsLrTxSkipTransformRecord {
                row: row as u16,
                col: col as u16,
                rows: 1,
                cols: 1,
                skip_flag: (row * 3 + col) % 5 == 0,
                empty: (row + col).is_multiple_of(3),
            });
        }
    }
    let recorder = FilterRecorder {
        qindex: QINDEX,
        subsampling: (1, 1),
        deblock_blocks: Vec::new(),
        chroma_blocks: Vec::new(),
        tx_skip,
        bru_modes: Vec::new(),
    };
    let (rows, cols) = cdef_unit_grid((height / 4, width / 4));
    let cdef = vec![Some(0); rows * cols];
    let grid = CcsoGrid::new(&seq, &core).unwrap();
    let ccso = vec![vec![1u8; grid.rows * grid.cols]];
    let (cdef, ccso): (&[Option<usize>], &[Vec<u8>]) = if cdef_and_ccso {
        (&cdef, &ccso)
    } else {
        (&[], &[])
    };
    let mut lr_on = Vec::new();
    for layout in LrLayout::tiles(&seq, &core).unwrap() {
        lr_on.extend(
            layout
                .all_units()
                .unwrap()
                .into_iter()
                .map(|unit| (unit, LrUnitType::WienerNs)),
        );
    }
    let plane = |frame: &DecodedFrame<u16>, x: usize, y: usize| {
        let plane = frame.plane(PlaneId::Y).unwrap();
        i32::from(plane.samples()[y * plane.stride_samples() + x])
    };
    let filtered =
        apply_loop_filters(&seq, &core, &recorder, &frame, (cdef, ccso, None), &[]).unwrap();
    let out =
        apply_loop_filters(&seq, &core, &recorder, &frame, (cdef, ccso, None), &lr_on).unwrap();
    let restored = apply_loop_restoration(
        &seq,
        &core,
        &recorder,
        RestorationSources {
            deblocked: &frame,
            filtered: &filtered,
        },
        &lr_on,
    )
    .unwrap();
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        assert_eq!(
            restored.plane(id).unwrap().samples(),
            out.plane(id).unwrap().samples(),
            "{bit_depth:?} cdef+ccso {cdef_and_ccso}: {id:?}"
        );
    }
    let changed =
        (0..height).any(|y| (0..width).any(|x| plane(&filtered, x, y) != plane(&frame, x, y)));
    assert_eq!(changed, cdef_and_ccso, "{bit_depth:?}");
    if cdef_and_ccso {
        let same_border = apply_loop_restoration(
            &seq,
            &core,
            &recorder,
            RestorationSources {
                deblocked: &filtered,
                filtered: &filtered,
            },
            &lr_on,
        )
        .unwrap();
        assert_ne!(
            same_border.plane(PlaneId::Y).unwrap().samples(),
            out.plane(PlaneId::Y).unwrap().samples(),
            "{bit_depth:?}: stripe-border samples must come from the deblocked frame"
        );
    }
    let classes = pc_wiener_cell_classes(&seq, &core, &recorder, (&frame, &filtered)).unwrap();
    let table =
        splot_recon::pc_wiener_subclass_table(16, splot_recon::pc_wiener_filter_set_index(QINDEX))
            .unwrap();
    let mut used = [false; 16];
    for y in 0..height {
        let stripe = (y + 8) / 64;
        let (start, end) = (
            (stripe * 64).saturating_sub(8),
            (stripe * 64 + 55).min(height - 1),
        );
        let source = |x: usize, row: isize| {
            let row = row.clamp(0, height as isize - 1) as usize;
            if (start..=end).contains(&row) {
                plane(&filtered, x, row)
            } else {
                plane(&frame, x, row)
            }
        };
        for x in 0..width {
            let subclass = table[usize::from(classes.class(x, y).unwrap())];
            used[usize::from(subclass)] = true;
            let m = source(x, y as isize);
            let coeff = i32::from(subclass) - 8;
            let s = m * 128
                + coeff * (source(x, y as isize + 1) - m)
                + coeff * (source(x, y as isize - 1) - m);
            let expected = ((s + 64) >> 7).clamp(0, max);
            assert_eq!(
                plane(&out, x, y),
                expected,
                "{bit_depth:?} cdef+ccso {cdef_and_ccso}: sample ({x}, {y}) subclass {subclass}"
            );
        }
    }
    assert!(used.iter().filter(|&&u| u).count() >= 4, "{used:?}");
}

#[test]
fn apply_loop_restoration_rejects_mismatched_frame_geometry() {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            loop_restoration: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let view = CoreSeqView::from_sequence(&seq).unwrap();
    let core = build_key_frame_header(
        &view,
        QINDEX,
        0,
        &FrameFilterParams {
            lr_luma_unit_size: Some(64),
            ..FrameFilterParams::default()
        },
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let recorder = FilterRecorder::new(&seq, &core).unwrap();
    let make_frame = |output_index, width, height, bit_depth| {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(output_index),
            bit_depth,
            PixelFormat::Yuv420,
            PlaneSize::new(width, height).unwrap(),
            PlaneRect::new(0, 0, width, height).unwrap(),
        )
        .unwrap();
        CurrentFrameWorkspace::new(info, 0)
            .unwrap()
            .freeze()
            .unwrap()
    };
    let full = make_frame(0, 128, 128, BitDepth::Eight);
    let same_geom_other_index = make_frame(1, 128, 128, BitDepth::Eight);
    let smaller = make_frame(0, 64, 64, BitDepth::Eight);
    let ten_bit = make_frame(0, 128, 128, BitDepth::Ten);
    apply_loop_restoration(
        &seq,
        &core,
        &recorder,
        RestorationSources {
            deblocked: &same_geom_other_index,
            filtered: &full,
        },
        &[],
    )
    .expect("matching sample geometry with different output index must succeed");
    for other in [&smaller, &ten_bit] {
        let error = apply_loop_restoration(
            &seq,
            &core,
            &recorder,
            RestorationSources {
                deblocked: other,
                filtered: &full,
            },
            &[],
        )
        .expect_err("mismatched geometry must be rejected");
        assert!(
            matches!(error, EncoderSyntaxError::Unsupported(_)),
            "unexpected error: {error:?}"
        );
    }
}
