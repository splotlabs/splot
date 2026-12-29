// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::headers::{EncoderStreamParams, EncoderToolFlags};
use crate::headers::{
    FrameFilterParams, FrameGdf, FrameTiles, FrameWienerNs, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, CdefStrengthSet, CdefStrengthSets, WienerNsCoeffs,
    WienerNsFrameFilterBank, WienerNsFrameFilterClass,
};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_parallel::{ThreadCount, WorkerPool};
use splot_recon::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize};

use super::super::{EncoderReferences, GdfGrid, Ist, Partition, TxType, gdf_errors};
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

/// A key frame with filters: its headers, the records of its transform
/// blocks, and tile syntax that turns every unit of every filter on.
struct Case {
    seq: SequenceHeader,
    core: FrameHeaderCore,
    recorder: FilterRecorder,
    cdef: Vec<Option<usize>>,
    ccso: Vec<Vec<u8>>,
    lr_on: Vec<(LrUnit, LrUnitType)>,
}

impl Case {
    fn new(
        (bit_depth, chroma): (BitDepthIdc, ChromaFormatIdc),
        (width, height): (usize, usize),
        filters: &FrameFilterParams,
        tiles: &FrameTiles,
    ) -> Self {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: width as u32,
            height: height as u32,
            bit_depth,
            chroma,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                loop_restoration: true,
                cdef: true,
                ccso: true,
                gdf: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let tx = KeyFrameTxParams::default();
        let core = build_key_frame_header(&seq, QINDEX, 0, filters, tx, tiles).unwrap();
        let mut recorder = FilterRecorder::new(&seq, &core).unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        let leaf = syntax.leaf(syntax.superblock_root(0, 0)).unwrap();
        let (sub_x, sub_y) = seq.general.chroma_format_idc.subsampling();
        let chroma = (width >> u32::from(sub_x), height >> u32::from(sub_y));
        let mut transforms = Vec::new();
        for (plane, (width, height), side) in [(0, (width, height), 8), (1, chroma, 4)] {
            for y in (0..height).step_by(side) {
                transforms.extend((0..width).step_by(side).map(|x| TransformBlock {
                    tx_type: TxType::DctDct,
                    plane,
                    x,
                    y,
                    tx_size: side / 8,
                    fills_block: true,
                    ist: Ist::OFF,
                    cctx: 0,
                }));
            }
        }
        let eobs = vec![1; transforms.len()];
        recorder
            .record_leaf(&syntax, &leaf, &transforms, &eobs)
            .unwrap();
        recorder.tx_skip.clear();
        for row in 0..height / 4 {
            for col in 0..width / 4 {
                recorder.tx_skip.push(WienerNsLrTxSkipTransformRecord {
                    row: row as u16,
                    col: col as u16,
                    rows: 1,
                    cols: 1,
                    skip_flag: (row * 3 + col) % 5 == 0,
                    empty: (row + col).is_multiple_of(3),
                });
            }
        }
        let (rows, cols) = cdef_unit_grid((height / 4, width / 4));
        let ccso = CcsoGrid::new(&seq, &core).unwrap();
        let mut lr_on = Vec::new();
        for layout in LrLayout::tiles(&seq, &core).unwrap() {
            let units = layout.all_units().unwrap().into_iter();
            lr_on.extend(units.map(|unit| (unit, LrUnitType::WienerNs)));
        }
        Self {
            seq,
            core,
            recorder,
            cdef: vec![Some(0); rows * cols],
            ccso: vec![vec![1; ccso.rows * ccso.cols]; 3],
            lr_on,
        }
    }
}

/// The textured frame of `(width, height)` luma samples, whose 10-bit samples
/// also use the two low bits.
fn textured<T: ReconSample>(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    (width, height): (usize, usize),
) -> DecodedFrame<T> {
    let shift = bit_depth.bits() - 8;
    let planes = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|id| {
        let (sub_x, sub_y) = chroma.plane_subsampling(id);
        (0..height >> sub_y)
            .flat_map(|y| (0..width >> sub_x).map(move |x| (x, y)))
            .map(|(x, y)| {
                let value = sample(x + 16 * id.index(), y) << shift;
                T::try_from_u16(value | (x as u16 & ((1 << shift) - 1))).unwrap()
            })
            .collect()
    });
    crate::test_support::decoded_frame(bit_depth, chroma, width, planes)
}

/// Luma Wiener-NS restoration with a 16-class bank whose class `s` weighs only
/// the vertical tap pair with `s - 8`, and CDEF and CCSO of the luma plane.
fn luma_filters(cdef_and_ccso: bool) -> FrameFilterParams {
    let class = |s: i16| {
        let mut coeffs = [0i16; 16];
        coeffs[0] = s - 8;
        WienerNsFrameFilterClass {
            match_index: 0,
            merged: false,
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
    filters
}

fn check_cell_classes(bit_depth: BitDepthIdc, cdef_and_ccso: bool) {
    let (width, height) = (128usize, 128usize);
    let (depth, max) = match bit_depth {
        BitDepthIdc::Ten => (BitDepth::Ten, 1023),
        BitDepthIdc::Eight => (BitDepth::Eight, 255),
    };
    let case = Case::new(
        (bit_depth, ChromaFormatIdc::Yuv420),
        (width, height),
        &luma_filters(cdef_and_ccso),
        &FrameTiles::default(),
    );
    let (seq, core, recorder, lr_on) = (&case.seq, &case.core, &case.recorder, &case.lr_on);
    let (cdef, ccso): (&[Option<usize>], &[Vec<u8>]) = if cdef_and_ccso {
        (&case.cdef, &case.ccso)
    } else {
        (&[], &[])
    };
    let frame = textured::<u16>(depth, PixelFormat::Yuv420, (width, height));
    let plane = |frame: &DecodedFrame<u16>, x: usize, y: usize| {
        let plane = frame.plane(PlaneId::Y).unwrap();
        i32::from(plane.samples()[y * plane.stride_samples() + x])
    };
    let filtered =
        apply_loop_filters(seq, core, recorder, &frame, (cdef, ccso, None), &[], None).unwrap();
    let out =
        apply_loop_filters(seq, core, recorder, &frame, (cdef, ccso, None), lr_on, None).unwrap();
    let restored = apply_loop_restoration(
        seq,
        core,
        recorder,
        RestorationSources {
            deblocked: &frame,
            filtered: &filtered,
        },
        lr_on,
        None,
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
            seq,
            core,
            recorder,
            RestorationSources {
                deblocked: &filtered,
                filtered: &filtered,
            },
            lr_on,
            None,
        )
        .unwrap();
        assert_ne!(
            same_border.plane(PlaneId::Y).unwrap().samples(),
            out.plane(PlaneId::Y).unwrap().samples(),
            "{bit_depth:?}: stripe-border samples must come from the deblocked frame"
        );
    }
    let classes = pc_wiener_cell_classes(seq, core, recorder, (&frame, &filtered)).unwrap();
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

/// The recorder lists the units that code `cdef_idx` in the order in which
/// [`CdefIndexMap`] codes them, and gives every unit the index that it gets
/// there, for the splits of a 128x128 superblock and any skipped leaves.
#[test]
fn recorded_cdef_layout_is_that_of_the_coded_indices() {
    let set = |strength| CdefStrengthSet {
        y_pri_strength: strength,
        ..CdefStrengthSet::default()
    };
    let sets = core::array::from_fn::<_, 8, _>(|at| set(at as u8 + 1));
    let splits = [
        &[][..],
        &[Partition::Horz],
        &[Partition::Vert],
        &[Partition::Split],
        &[Partition::Horz, Partition::Vert],
        &[Partition::Vert, Partition::Horz],
    ];
    let mut shared = 0;
    for (splits, on_skip) in splits.iter().flat_map(|&of| [(of, false), (of, true)]) {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 200,
            height: 128,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block128x128,
            tools: EncoderToolFlags {
                cdef: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let filters = FrameFilterParams {
            cdef_damping: 4,
            cdef_strengths: CdefStrengthSets::from_slice(&sets).unwrap(),
            cdef_on_skip: on_skip,
            ..FrameFilterParams::default()
        };
        let (tx, tiles) = (KeyFrameTxParams::default(), FrameTiles::default());
        let core = build_key_frame_header(&seq, QINDEX, 0, &filters, tx, &tiles).unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        let mut nodes = vec![syntax.superblock_root(0, 0)];
        for &split in splits {
            let split = |node| syntax.children(node, split).unwrap();
            nodes = nodes.into_iter().flat_map(split).collect();
        }
        nodes.push(syntax.superblock_root(0, 32));
        for skipped in 0..1u32 << nodes.len() {
            let mut recorder = FilterRecorder::new(&seq, &core).unwrap();
            let mut map = CdefIndexMap::new(&seq, &core, 0).unwrap();
            let mut order = Vec::new();
            for (at, &node) in nodes.iter().enumerate() {
                let (leaf, skip) = (syntax.leaf(node).unwrap(), skipped >> at & 1 == 1);
                if let Some(slot) = map.slot(&leaf, skip).unwrap() {
                    map.set(&leaf, order.len()).unwrap();
                    order.push(slot.unit_row * map.grid().1 + slot.unit_col);
                }
                recorder.record_cdef(&leaf, skip);
            }
            let layout = recorder.cdef_layout(on_skip);
            let name = format!("{splits:?}, on skip {on_skip}, skipped {skipped:b}");
            assert_eq!(layout.order, order, "{name}");
            let indices = map.into_indices().unwrap();
            let coded: Vec<_> = indices.iter().map(|at| at.map(|at| order[at])).collect();
            assert_eq!(layout.units, coded, "{name}");
            let units = coded.iter().enumerate();
            shared += units
                .filter(|&(at, unit)| unit.is_some_and(|unit| unit != at))
                .count();
        }
    }
    assert!(shared > 0);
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
    let view = seq.clone();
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
        CurrentFrameWorkspace::new(info, 0u16)
            .unwrap()
            .freeze(crate::test_simd_backend())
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
        None,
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
            None,
        )
        .expect_err("mismatched geometry must be rejected");
        assert!(
            matches!(error, EncoderSyntaxError::Unsupported(_)),
            "unexpected error: {error:?}"
        );
    }
}

/// Everything the frame stages give for one coded frame.
#[derive(PartialEq)]
struct StageResults {
    /// The coded, unrestored, restored, fully filtered and merged frames.
    frames: Vec<[Vec<u16>; 3]>,
    classes: PcWienerClassMap,
    gdf_errors: (usize, Vec<i16>),
    sse: [u64; 3],
    hash: Vec<u8>,
}

fn stage_results<T: CodecSample>(
    case: &Case,
    chroma: PixelFormat,
    size: (usize, usize),
    workers: Option<&WorkerPool>,
) -> StageResults {
    let (seq, core, recorder) = (&case.seq, &case.core, &case.recorder);
    let refs = EncoderReferences::new(seq).unwrap();
    let grid = GdfGrid::new(seq, core).unwrap().unwrap();
    let blocks = vec![1; grid.rows * grid.cols];
    let gdf = GdfFlags {
        blocks: &blocks,
        refs: &refs,
    };
    let coded = textured::<T>(BitDepth::Eight, chroma, size);
    let filter = |gdf, lr_on| {
        let syntax = (&*case.cdef, &*case.ccso, gdf);
        apply_loop_filters(seq, core, recorder, &coded, syntax, lr_on, workers).unwrap()
    };
    let (unrestored, full) = (filter(None, &[]), filter(Some(gdf), &case.lr_on));
    let sources = RestorationSources {
        deblocked: &coded,
        filtered: &unrestored,
    };
    let restored =
        apply_loop_restoration(seq, core, recorder, sources, &case.lr_on, workers).unwrap();
    let pair = (&coded, &unrestored);
    let source = [PlaneId::Y, PlaneId::U, PlaneId::V]
        .map(|id| coded.plane(id).map(splot_recon::Plane::as_plane_ref));
    let mut results = StageResults {
        frames: Vec::new(),
        classes: pc_wiener_cell_classes(seq, core, recorder, pair).unwrap(),
        gdf_errors: gdf_errors(seq, core, pair, gdf, None, workers).unwrap(),
        sse: crate::loop_filter::frame_sse(recorder.backend, source, &full).unwrap(),
        hash: crate::FrameHash::PerPlane
            .obu(crate::test_simd_backend(), &full, seq, Default::default())
            .unwrap(),
    };
    let tiles = [&coded, &unrestored].map(|frame| {
        frame_workspace(
            Some(crate::test_simd_backend()),
            frame,
            &std::sync::Arc::default(),
        )
        .unwrap()
        .1
    });
    let merged = merge_tiles(core, tiles.into()).unwrap();
    let frames = [coded, unrestored, restored, full, merged];
    results.frames = (frames.iter().map(crate::frame::visible_planes))
        .map(|planes| planes.map(|plane| plane.into_iter().map(ReconSample::to_u16).collect()))
        .collect();
    results
}

/// Every stage that filters, restores, classifies, compares, hashes or merges
/// whole frames gives the same result for 8-bit samples in `u8` and in `u16`,
/// and on one and on three threads.
#[test]
fn frame_stages_agree_between_sample_types_and_thread_counts() {
    let pool = WorkerPool::new(ThreadCount::from_count_or_auto(3)).unwrap();
    for (idc, chroma, size) in [
        (ChromaFormatIdc::Yuv420, PixelFormat::Yuv420, (200, 136)),
        (ChromaFormatIdc::Yuv444, PixelFormat::Yuv444, (136, 200)),
    ] {
        let mut filters = luma_filters(true);
        filters.deblocking = [true; 4];
        filters.ccso = [filters.ccso[0]; 3];
        filters.gdf = Some(FrameGdf::default());
        let tiles = FrameTiles {
            cols_log2: 1,
            ..FrameTiles::default()
        };
        let case = Case::new((BitDepthIdc::Eight, idc), size, &filters, &tiles);
        let eight = stage_results::<u8>(&case, chroma, size, None);
        for workers in [None, Some(&pool)] {
            assert!(
                eight == stage_results::<u16>(&case, chroma, size, workers),
                "{chroma:?}"
            );
        }
        let pooled = stage_results::<u8>(&case, chroma, size, Some(&pool));
        assert!(eight == pooled, "{chroma:?}");
        for (i, frame) in eight.frames.iter().enumerate() {
            assert!(!eight.frames[..i].contains(frame), "{chroma:?}: frame {i}");
        }
        assert!(eight.gdf_errors.1.iter().any(|&error| error < 0));
        assert!(eight.gdf_errors.1.iter().any(|&error| error > 0));
    }
}
