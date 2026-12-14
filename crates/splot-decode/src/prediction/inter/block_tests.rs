// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::interintra::InterIntraScratch;
use super::prediction::sub8x8_chroma_disables_compound;
use super::resolve::effective_intrabc_sb_h4;
use super::warp::{extend_warp_base_position, mvd_sign_derivation_block_scope_allowed};
use super::{
    DecodeBlockFrontier, FrameHeaderCore, TileSegmentIdState, frame_segment_id_map,
    frame_superblock_h4, inter_skip_txfm_ctx, leaf_uses_general_intra, map_inter_multiblock_error,
    predict_interintra_planes, read_inter_intra_syntax_enabled, read_segment_id,
    scheduled_motion_field_inputs, segment_block_qindex, segment_feature_mask, segment_has,
    skip_segment_reference, symbol_read_error, validate_segment_id,
};
use crate::DecodeReferenceStateError as RE;
use crate::bitstream::tile_payload::{
    BlockSize, BlockSymbolTraceReadError, FrameCdfSubset, GeneralIntraMultiblockError,
    GeneralIntraTreeWalkError, PartitionDecisionError, TileBlockDecodedState,
    TileCdfSelector as Sel, TilePartitionTraversalError as PartErr,
    TilePartitionTraversalUnsupported, try_write_symbol as write_symbol,
};
use crate::error::{DecodeError as DE, DecodeHeaderStateError as HE};
use crate::filters::wienerns_lr::intrabc_records::IntrabcRefSelection;
use crate::filters::wienerns_lr::intrabc_ref_mv_stack::{
    IntrabcStackGeometry, SpatialScanGeometry, capture_spatial_intrabc_probes,
    select_intrabc_ref_mv_from_candidates,
};
use crate::pipeline::reconstruct::IntraEdgeAvailability;
use crate::prediction::inter::{
    BawpSyntax, InterBlock, InterIntraPrediction, InterReferenceState, MotionVector,
    PlacedInterBlock,
    find_mv_stack::{
        BlockPrecisionRecord, INTRABC_REF_FRAME, MotionMode, MvBlockContext, NON_INTER_FLAG_SYNTAX,
        NeighbourFlagSyntax, NeighbourMotionValues, NeighbourMvGrid, RefMvBank,
    },
    hold_inter_block_references,
    mc::{CompoundBlend, McBlockRect},
};
use crate::reference::buffer::RefSlots;
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::error::SymbolCdfErrorKind;
use splot_core::headers::frame::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use splot_core::headers::sequence::{DrlReorder, SuperblockSize};
use splot_core::span::{BitOffset, ByteOffset};
use splot_core::symbol::{CdfUpdateMode, SymbolDecoder, SymbolDecoderConfig};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, InterIntraMode as IIM,
    InterpolationFilter as ReconInterpolationFilter, OutputIndex, PixelFormat, PlaneId, PlaneRect,
    PlaneSize,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const SEG_LVL_ALT_Q: usize = 0;

fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

fn assert_hdr_err(err: &DE, expected: &HE) {
    assert!(
        matches!(err, DE::HeaderState { source } if source == expected),
        "got {err}"
    );
}

fn assert_ref_err(err: &DE, expected: &RE) {
    assert!(
        matches!(err, DE::ReferenceState { source } if source == expected),
        "got {err}"
    );
}

fn assert_malformed_spec(err: &DE, offset: ByteOffset, spec: &str) {
    assert!(
        matches!(err, DE::MalformedSource { issue } if issue.offset() == Some(offset) && issue.spec_section() == Some(spec)),
        "got {err}"
    );
}

fn scan_geom(
    (mi_row, mi_col): (usize, usize),
    (n4w, n4h): (usize, usize),
    (mi_rows, mi_cols): (usize, usize),
    sb_size4: usize,
) -> SpatialScanGeometry {
    SpatialScanGeometry {
        mi_row,
        mi_col,
        n4w,
        n4h,
        mi_rows,
        mi_cols,
        sb_size4,
    }
}

fn ws(
    w: usize,
    h: usize,
    pixel_format: PixelFormat,
    fill: u8,
) -> TestResult<CurrentFrameWorkspace<u8>> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        pixel_format,
        PlaneSize::new(w, h)?,
        PlaneRect::new(0, 0, w, h)?,
    )?;
    Ok(CurrentFrameWorkspace::<u8>::new(info, fill)?)
}

fn placed_luma_block(x: usize, y: usize, w: usize, h: usize, mode: IIM) -> PlacedInterBlock {
    PlacedInterBlock {
        luma: [x, y, w, h].map(|v| v as u32),
        chroma_luma: [x, y, w, h].map(|v| v as u32),
        predict_chroma: false,
        sub8x8_chroma: false,
        interintra_chroma: false,
        interintra_edges: [IntraEdgeAvailability::new(true, true); 2],
        block: InterBlock {
            ref_frame0: 0,
            ref_frame1: None,
            mv: MotionVector::ZERO,
            mv1: MotionVector::ZERO,
            interp: ReconInterpolationFilter::EightTap,
            warp_params: [None, None],
            bawp: BawpSyntax::default(),
            interintra: Some(InterIntraPrediction::SmoothMask { mode }),
            compound_blend: CompoundBlend::default(),
            optflow_distances: None,
            residual: None,
        },
    }
}

fn run_interintra(
    scratch: &mut InterIntraScratch<u8>,
    workspace: &CurrentFrameWorkspace<u8>,
    placed: &PlacedInterBlock,
    bd: &TileBlockDecodedState,
    mode: IIM,
    use_edges: bool,
) -> crate::Result<()> {
    crate::test_support::with_auto_backend!(backend => {
        predict_interintra_planes(backend, scratch, workspace, placed, bd, mode, use_edges, BitDepth::Eight)
    })
}

fn eval_interintra(
    workspace: &CurrentFrameWorkspace<u8>,
    placed: &PlacedInterBlock,
    bd: &TileBlockDecodedState,
    mode: IIM,
) -> TestResult<Vec<(PlaneId, Vec<u8>)>> {
    let mut scratch = InterIntraScratch::default();
    run_interintra(&mut scratch, workspace, placed, bd, mode, false)?;
    Ok(scratch
        .planes()
        .map(|(p, s)| (p.plane, s.to_vec()))
        .collect())
}

#[test]
fn frame_superblock_height_follows_sequence_size_and_intra_cap() {
    for (seq_size, frame_is_intra, expected) in [
        (SuperblockSize::Block64x64, true, 16),
        (SuperblockSize::Block64x64, false, 16),
        (SuperblockSize::Block128x128, true, 32),
        (SuperblockSize::Block128x128, false, 32),
        (SuperblockSize::Block256x256, true, 32),
        (SuperblockSize::Block256x256, false, 64),
    ] {
        assert_eq!(frame_superblock_h4(seq_size, frame_is_intra), expected);
    }
}

#[test]
fn mvd_sign_derivation_requires_the_full_block_scope() {
    for (mode, comp, ref1, exp) in [
        (MotionMode::Simple, false, None, true),
        (MotionMode::InterIntra, false, None, false),
        (MotionMode::Simple, true, None, false),
        (MotionMode::Simple, false, Some(1), false),
    ] {
        assert_eq!(
            mvd_sign_derivation_block_scope_allowed(mode, comp, ref1),
            exp
        );
    }
}

#[test]
fn skip_mode_selects_the_upper_skip_txfm_context_bank() {
    assert_eq!(
        [
            inter_skip_txfm_ctx(0, false),
            inter_skip_txfm_ctx(2, false),
            inter_skip_txfm_ctx(0, true),
            inter_skip_txfm_ctx(2, true)
        ],
        [0, 2, 3, 5]
    );
}

#[test]
fn partition_walk_failures_keep_typed_boundaries() {
    let offset = ByteOffset::new(45);
    let map = |e| {
        map_inter_multiblock_error(
            GeneralIntraMultiblockError::<DE>::Walk(GeneralIntraTreeWalkError::Traversal(e)),
            offset,
        )
    };
    assert!(matches!(
        map(PartErr::Unsupported(TilePartitionTraversalUnsupported::ReadLoopRestoration)),
        DE::UnsupportedFeature { unsupported }
            if unsupported.reason() == "inter_partition_loop_restoration"
                && unsupported.byte_offset() == Some(offset)
                && unsupported.spec_section() == "5.20.10.4"
    ));
    let sdp = map(PartErr::MissingSdpLumaModeState { r: 7, c: 11 });
    assert_hdr_err(
        &sdp,
        &HE::MissingSdpLumaModeState {
            mi_row: 7,
            mi_col: 11,
        },
    );
    assert!(crate::diagnostic::DecodeDiagnosticReport::from_decode_error(&sdp).is_none());
    let alloc = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    assert!(matches!(
        map(PartErr::Allocation(alloc)),
        DE::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                context: "inter partition traversal state",
                ..
            }
        }
    ));
    let limit = crate::DecodeLimitError::HostAllocationTooLarge {
        name: crate::DecodeLimitName::MaxTilePartitionSteps,
        actual: u64::MAX,
    };
    assert!(matches!(map(PartErr::Limit(limit)), DE::Limit { source } if source == limit));
    for e in [
        PartErr::CoordinateOverflow {
            coordinate: "partition-test",
            base: usize::MAX,
            offset: 1,
        },
        PartErr::Decision(PartitionDecisionError::EmptyAllowedSet),
        PartErr::LoopRestorationSymbol(splot_core::Error::InvalidSymbolCdf {
            offset: ByteOffset::new(0),
            bit_offset: BitOffset::from_bits(0),
            kind: SymbolCdfErrorKind::UnsupportedLength { len: 0 },
        }),
    ] {
        assert_hdr_err(&map(e), &HE::InvalidInterPartitionState);
    }
    let eof = || splot_core::Error::UnexpectedEof {
        offset: ByteOffset::new(0),
        needed: 1,
    };
    for (e, spec) in [
        (
            PartErr::Decision(PartitionDecisionError::Literal(eof())),
            "5.20.3.2",
        ),
        (PartErr::Symbol(eof()), "5.20.3.1"),
        (PartErr::LoopRestorationSymbol(eof()), "5.20.10.5"),
    ] {
        assert_malformed_spec(&map(e), offset, spec);
    }
}

#[test]
fn intrabc_spatial_probe_waits_for_ordered_motion_publication() -> TestResult {
    let probes = capture_spatial_intrabc_probes(
        scan_geom((4, 4), (2, 2), (16, 16), 16),
        |_, _| true,
        |_, col| Some(col),
    );
    let mut grid = NeighbourMvGrid::new(16, 16).ok_or("grid")?;
    grid.record_flags(
        4,
        2,
        2,
        2,
        NeighbourFlagSyntax {
            is_inter: true,
            ref_frame0: INTRABC_REF_FRAME,
            ..NON_INTER_FLAG_SYNTAX
        },
    );
    assert!(
        probes
            .resolve(|r, c| grid.intrabc_mv_at(r, c))
            .candidates
            .is_empty()
    );
    let bv = mv(0, -128);
    grid.record_motion(
        4,
        2,
        2,
        2,
        NeighbourMotionValues {
            mv: [bv, MotionVector::ZERO],
            cwp_weight: 0,
            stored_warp: None,
            global_mv: [false, false],
            splat_warp: [None, None],
        },
    );
    assert_eq!(
        probes.resolve(|r, c| grid.intrabc_mv_at(r, c)).candidates[0].mv,
        bv
    );
    Ok(())
}

#[test]
fn intrabc_spatial_probe_excludes_future_block_geometry() {
    let future = (18, 8);
    let probes = capture_spatial_intrabc_probes(
        scan_geom((16, 9), (1, 2), (32, 64), 16),
        |r, c| (r, c) != future,
        |_, _| None,
    );
    assert!(
        probes
            .resolve(|r, c| ((r, c) == future).then_some(mv(-64, 64)))
            .candidates
            .is_empty()
    );
}

#[test]
fn intra_frame_intrabc_uses_128_sample_shared_bank_geometry() -> TestResult {
    let sb_h4 = effective_intrabc_sb_h4(64, true);
    assert_eq!((sb_h4, effective_intrabc_sb_h4(64, false)), (32, 64));
    let spatial = capture_spatial_intrabc_probes(
        scan_geom((0, 0), (4, 4), (64, 64), sb_h4),
        |_, _| false,
        |_, _| None,
    )
    .resolve(|_, _| None);
    assert_eq!(
        select_intrabc_ref_mv_from_candidates(
            &[],
            IntrabcStackGeometry {
                mi_row: 0,
                mi_col: 0,
                n4w: 4,
                n4h: 4,
                sb_samples: i32::try_from(sb_h4 * 4)?,
                frame_w: 256,
                frame_h: 256
            },
            &spatial,
            true,
            DrlReorder::Disabled,
            IntrabcRefSelection::new(2, 0).ok_or("sel")?,
        ),
        mv(-1024, 0)
    );
    let grid = NeighbourMvGrid::new(64, 64).ok_or("grid")?;
    let mut bank = RefMvBank::new();
    bank.reset_for_leaf(&grid, 0, 0, sb_h4, false);
    bank.update_count_for_non_inter(0, 0, 4, 4, sb_h4);
    bank.update_for_block(
        INTRABC_REF_FRAME,
        None,
        mv(0, -128),
        None,
        0,
        0,
        4,
        4,
        4,
        sb_h4,
    );
    assert_eq!(bank.intrabc_candidates()[..], [mv(0, -128)]);
    bank.reset_for_leaf(&grid, 32, 0, sb_h4, false);
    assert!(bank.intrabc_candidates().is_empty());
    Ok(())
}

#[test]
fn interintra_chroma_planes_follow_non420_subsampling() -> TestResult {
    for (format, samples, sub) in [
        (PixelFormat::Yuv422, 32, (1, 0)),
        (PixelFormat::Yuv444, 64, (0, 0)),
    ] {
        let workspace = ws(8, 8, format, 128)?;
        let bd = TileBlockDecodedState::new(1, 1, 1, 16, 16, 16)?;
        let mut placed = placed_luma_block(0, 0, 8, 8, IIM::Smooth);
        placed.interintra_chroma = true;
        let mut scratch = InterIntraScratch::default();
        run_interintra(&mut scratch, &workspace, &placed, &bd, IIM::Smooth, false)?;
        let planes: Vec<_> = scratch.planes().collect();
        assert_eq!(planes.len(), 3);
        for (p, s) in &planes[1..] {
            assert_eq!(((p.sub_x, p.sub_y), s.len()), (sub, samples));
        }
    }
    Ok(())
}

#[test]
fn reference_motion_segment_map_warp_and_mode_boundaries() -> TestResult {
    for (refs, exp) in [
        ([4, 6], true),
        ([4, 12], false),
        ([4, u32::MAX], true),
        ([u32::MAX, 12], true),
    ] {
        assert_eq!(super::references_on_one_side(refs.into_iter(), 8), exp);
    }

    let field = crate::prediction::inter::TemporalMotionField::new(2, 2).ok_or("mf")?;
    let settled = crate::prediction::inter::MotionFieldHandle::settled(field);
    let pending =
        crate::prediction::inter::MotionFieldHandle::pending_with_layout(settled.layout());
    let fields = [Some(settled.clone()), None, Some(pending)];
    let mut reference = InterReferenceState::<u8>::empty()?;
    reference.ref_motion_fields =
        RefSlots::from_iter_checked([Some(settled), None]).unwrap_or_default();
    assert_ref_err(
        &reference.resolve_motion_fields(&[1]).err().unwrap(),
        &RE::MissingMotionFieldPublication,
    );
    let resolved = reference.resolve_motion_fields(&[0])?;
    assert!(resolved[0].is_some() && resolved[1].is_none());
    let (meta, layouts) = scheduled_motion_field_inputs(&fields, &[0])?;
    assert!(meta[0].is_some() && layouts[0].is_some() && meta[1].is_none() && layouts[1].is_none());
    for sel in [1, 2, u32::MAX] {
        let err = scheduled_motion_field_inputs(&fields, &[sel]).unwrap_err();
        assert_ref_err(&err, &RE::MissingMotionFieldPublication);
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&err).is_none());
    }

    assert_eq!(frame_segment_id_map(2, 3)?.dimensions(), (2, 3));
    for (r, c) in [(0, 1), (1, 0)] {
        assert_hdr_err(
            &frame_segment_id_map(r, c).err().unwrap(),
            &HE::InvalidSegmentIdMapDimensions {
                mi_rows: r,
                mi_cols: c,
            },
        );
    }
    assert!(matches!(
        frame_segment_id_map(usize::MAX, 2),
        Err(DE::HeaderState {
            source: HE::SegmentIdMapSizeOverflow { .. }
        })
    ));
    assert!(matches!(
        frame_segment_id_map(usize::MAX, 1),
        Err(DE::Reconstruction {
            source: splot_recon::ReconError::WorkspaceAllocationFailed {
                context: "inter frame segment id map",
                ..
            }
        })
    ));

    let make_refs = |ohs: [u32; 3]| {
        let mut r = ReferenceHeaderState::empty(3);
        for (i, oh) in ohs.into_iter().enumerate() {
            r.slots[i] = RefSlotState::Valid(RefSlotFacts::minimal(0, 0, oh));
        }
        r
    };
    let past_refs = make_refs([4, 8, 12]);
    assert_eq!(
        skip_segment_reference(10, &[2, 1, 0], &make_refs([8, 10, 9])),
        1
    );
    assert_eq!(
        (
            skip_segment_reference(10, &[0, 2, 1], &past_refs),
            skip_segment_reference(3, &[1, 2], &past_refs)
        ),
        (2, 0)
    );

    let fixture =
        include_bytes!("../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf");
    let (_, core, _) = super::super::tests::parse_inter_core_for_validation(fixture)?;
    let mut r_empty = InterReferenceState::<u8>::empty()?;
    let facts = super::compound_path::FrameRefFacts::new(&core, &r_empty, &[0], 1);
    for index in [-1, 1] {
        let mut placed = placed_luma_block(0, 0, 4, 4, IIM::Dc);
        (placed.block.ref_frame0, placed.block.bawp.enabled) = (index, true);
        assert_ref_err(
            &hold_inter_block_references((&[0], &facts, &[None; 8]), &r_empty, &placed)
                .err()
                .unwrap(),
            &RE::ReferenceListIndexOutOfRange { index, list_len: 1 },
        );
    }
    assert_ref_err(
        &facts.scaled(0).err().unwrap(),
        &RE::SlotOutOfRange {
            slot: 0,
            slot_count: 0,
        },
    );
    r_empty.header_state.num_ref_frames = 1;
    assert_ref_err(
        &super::compound_path::FrameRefFacts::new(&core, &r_empty, &[0], 1)
            .scaled(0)
            .err()
            .unwrap(),
        &RE::SlotOutOfRange {
            slot: 0,
            slot_count: 1,
        },
    );

    let eof = SymbolDecoder::new(&[])?.finish().unwrap_err();
    assert_malformed_spec(
        &symbol_read_error(BlockSymbolTraceReadError::Symbol(eof), ByteOffset::new(41)),
        ByteOffset::new(41),
        super::super::SPEC_MODE_INFO,
    );
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let bad_sel = tile
        .read_block_symbol_trace(
            Sel::SingleMode { ctx: usize::MAX },
            &mut SymbolDecoder::new(&[0x80])?,
        )
        .unwrap_err();
    assert_hdr_err(
        &symbol_read_error(bad_sel, ByteOffset::new(42)),
        &HE::InvalidInterBlockModeState,
    );
    let sel = Sel::SingleMode { ctx: 0 };
    tile.with_row_mut(sel, |row| row[0] = 0)?;
    let bad_row = tile
        .read_block_symbol_trace(sel, &mut SymbolDecoder::new(&[0x80])?)
        .unwrap_err();
    assert!(matches!(
        &bad_row,
        BlockSymbolTraceReadError::Symbol(splot_core::Error::InvalidSymbolCdf { .. })
    ));
    assert_hdr_err(
        &symbol_read_error(bad_row, ByteOffset::new(43)),
        &HE::InvalidInterBlockModeState,
    );

    let mut grid = NeighbourMvGrid::new(16, 16).ok_or("grid")?;
    grid.record_tip_block(
        8,
        0,
        8,
        8,
        false,
        MotionVector::ZERO,
        false,
        3,
        false,
        false,
        BlockPrecisionRecord::default(),
    );
    let blk = MvBlockContext {
        mi_row: 8,
        mi_col: 8,
        bw4: 8,
        bh4: 8,
        sb_h4: 16,
        ref_frame0: 0,
        ref_frame1: None,
        mi_rows: 16,
        mi_cols: 16,
    };
    assert_eq!(
        extend_warp_base_position(&grid, &blk, (0, -1), (-1, 0)),
        (-1, 0)
    );
    grid.record_block(
        8,
        0,
        8,
        8,
        true,
        0,
        None,
        false,
        mv(8, 16),
        false,
        3,
        false,
        BlockPrecisionRecord::default(),
    );
    assert_eq!(
        extend_warp_base_position(&grid, &blk, (0, -1), (-1, 0)),
        (0, -1)
    );

    for (a, b, exp) in [
        (true, false, true),
        (false, true, true),
        (false, false, false),
    ] {
        assert_eq!(leaf_uses_general_intra(false, a, b), exp);
    }
    assert_eq!(validate_segment_id(7, 7, ByteOffset::new(11))?, 7);
    assert_malformed_spec(
        &validate_segment_id(8, 7, ByteOffset::new(11))
            .err()
            .unwrap(),
        ByteOffset::new(11),
        "6.19.5.8",
    );

    let (b8, b16, b4x16, b16x4, b4x8) = (
        BlockSize::new(3)?,
        BlockSize::new(6)?,
        BlockSize::new(19)?,
        BlockSize::new(20)?,
        BlockSize::new(1)?,
    );
    for (a, b, exp) in [
        (b8, b8, false),
        (b8, b16, true),
        (b4x16, b4x16, true),
        (b16x4, b16x4, true),
        (b4x8, b4x8, false),
    ] {
        assert_eq!(sub8x8_chroma_disables_compound(a, b), exp);
    }
    for (w, h, mode, exp) in [
        (1, 2, super::SINGLE_MODE_GLOBALMV, true),
        (2, 2, super::SINGLE_MODE_GLOBALMV, false),
        (2, 2, super::SINGLE_MODE_NEARMV, true),
    ] {
        assert_eq!(super::single_inter_needs_interp_filter(w, h, mode), exp);
    }

    let mut off = placed_luma_block(16, 4, 8, 4, IIM::Dc);
    (off.chroma_luma, off.predict_chroma) = ([16, 0, 8, 8], true);
    assert_eq!(
        off.motion_compensation_rect(),
        McBlockRect {
            luma_x: 16,
            luma_y: 4,
            luma_w: 8,
            luma_h: 4,
            chroma_luma_x: 16,
            chroma_luma_y: 4,
            chroma_luma_w: 8,
            chroma_luma_h: 4
        }
    );
    Ok(())
}

#[test]
fn interintra_syntax_prediction_edges_and_scratch_reuse() -> TestResult {
    let bg = usize::from(super::SIZE_GROUP_LOOKUP[super::BLOCK_8X8]);
    let roundtrip_ii = |syms: &[(Sel, u8)]| -> TestResult<(Option<InterIntraPrediction>, usize)> {
        let mut tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut enc = SymbolEncoder::with_config(
            SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
        );
        for &(sel, val) in syms {
            write_symbol(&mut tile, &mut enc, sel, val)?;
        }
        let payload = enc.finish()?.into_bytes();
        let mut tile = FrameCdfSubset::from_defaults().tile_copy();
        let mut dec = SymbolDecoder::with_base_and_config(
            &payload,
            ByteOffset::new(0),
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
        )?;
        let ii = read_inter_intra_syntax_enabled(
            &mut tile,
            &mut dec,
            true,
            BlockSize::new(super::BLOCK_8X8)?,
            2,
            2,
            ByteOffset::new(0),
        )?;
        Ok((ii, super::read_drl_idx(&mut tile, &mut dec, 1, 3)))
    };

    for (syms, exp) in [
        (
            &[
                (Sel::InterIntra { bsize_group: bg }, 1),
                (Sel::InterIntraMode { bsize_group: bg }, 3),
                (Sel::WedgeInterIntra, 0),
                (Sel::DrlMode { idx: 0, ctx: 1 }, 0),
            ][..],
            InterIntraPrediction::SmoothMask { mode: IIM::Smooth },
        ),
        (
            &[
                (Sel::InterIntra { bsize_group: bg }, 1),
                (Sel::InterIntraMode { bsize_group: bg }, 2),
                (Sel::WedgeInterIntra, 1),
                (Sel::WedgeQuad, 0),
                (Sel::WedgeAngle { quad: 0 }, 0),
                (Sel::WedgeDist2, 0),
                (Sel::DrlMode { idx: 0, ctx: 1 }, 0),
            ],
            InterIntraPrediction::WedgeMask {
                mode: IIM::Horizontal,
                wedge_index: 0,
            },
        ),
    ] {
        assert_eq!(roundtrip_ii(syms)?, (Some(exp), 0));
    }

    let ws8 = ws(8, 8, PixelFormat::Monochrome, 128)?;
    let bd1 = TileBlockDecodedState::new(1, 1, 1, 16, 16, 16)?;
    let mono_out = eval_interintra(
        &ws8,
        &placed_luma_block(0, 0, 8, 8, IIM::Smooth),
        &bd1,
        IIM::Smooth,
    )?;
    assert_eq!(
        (mono_out.len(), mono_out[0].0, mono_out[0].1.len()),
        (1, PlaneId::Y, 64)
    );
    assert!(mono_out[0].1.iter().all(|s| (127..=129).contains(s)));

    for (x, w) in [(0, 2), (0, 3), (8, 8)] {
        assert_hdr_err(
            &run_interintra(
                &mut InterIntraScratch::default(),
                &ws8,
                &placed_luma_block(x, 0, w, 8, IIM::Smooth),
                &bd1,
                IIM::Smooth,
                false,
            )
            .err()
            .unwrap(),
            &HE::InvalidBlockGeometry,
        );
    }

    let (mut low, mut high) = (
        ws(128, 128, PixelFormat::Monochrome, 128)?,
        ws(128, 128, PixelFormat::Monochrome, 128)?,
    );
    low.set_reconstructed_sample(PlaneId::Y, 72, 63, 0)?;
    high.set_reconstructed_sample(PlaneId::Y, 72, 63, 255)?;
    let mut bd_sb = TileBlockDecodedState::new(1, 1, 1, 16, 32, 32)?;
    bd_sb.clear_superblock(16, 16);
    let p_sb = placed_luma_block(64, 64, 8, 8, IIM::Smooth);
    assert_ne!(
        eval_interintra(&low, &p_sb, &bd_sb, IIM::Smooth)?[0],
        eval_interintra(&high, &p_sb, &bd_sb, IIM::Smooth)?[0]
    );

    let (mut low_c, mut high_c) = (
        ws(144, 144, PixelFormat::Yuv420, 128)?,
        ws(144, 144, PixelFormat::Yuv420, 128)?,
    );
    for p in [PlaneId::U, PlaneId::V] {
        low_c.set_reconstructed_sample(p, 31, 36, 0)?;
        high_c.set_reconstructed_sample(p, 31, 36, 255)?;
    }
    let mut bd_c = TileBlockDecodedState::new(3, 1, 1, 16, 36, 36)?;
    bd_c.clear_superblock(16, 16);
    let mut p_c = placed_luma_block(72, 72, 8, 8, IIM::Smooth);
    (
        p_c.chroma_luma[0],
        p_c.chroma_luma[1],
        p_c.interintra_chroma,
    ) = (64, 64, true);
    let (lc, hc) = (
        eval_interintra(&low_c, &p_c, &bd_c, IIM::Smooth)?,
        eval_interintra(&high_c, &p_c, &bd_c, IIM::Smooth)?,
    );
    assert!(lc[0] == hc[0] && lc[1] != hc[1] && lc[2] != hc[2]);

    let mut ws_fb = ws(8, 16, PixelFormat::Yuv420, 128)?;
    for (p, y, v, w) in [
        (PlaneId::Y, 7, 10, 8),
        (PlaneId::U, 3, 20, 4),
        (PlaneId::V, 3, 30, 4),
    ] {
        ws_fb.fill_rect(p, PlaneRect::new(0, y, w, 1)?, v)?;
    }
    let mut p_fb = placed_luma_block(0, 8, 8, 8, IIM::Horizontal);
    p_fb.interintra_chroma = true;
    let fb_planes = eval_interintra(&ws_fb, &p_fb, &bd1, IIM::Horizontal)?;
    assert_eq!(fb_planes.len(), 3);
    for ((_, samples), exp) in fb_planes.iter().zip([10, 20, 30]) {
        assert!(samples.iter().all(|&s| s == exp));
    }

    for luma_above in [false, true] {
        let mut ws_e = ws(16, 16, PixelFormat::Yuv420, 40)?;
        let mut p_e = placed_luma_block(8, 8, 8, 8, IIM::Dc);
        p_e.interintra_chroma = true;
        p_e.interintra_edges = [
            IntraEdgeAvailability::new(luma_above, !luma_above),
            IntraEdgeAvailability::new(!luma_above, luma_above),
        ];
        for (plane, x, y, side) in [
            (PlaneId::Y, 8, 8, 8),
            (PlaneId::U, 4, 4, 4),
            (PlaneId::V, 4, 4, 4),
        ] {
            let av = p_e.interintra_edges[usize::from(plane != PlaneId::Y)];
            let rect = if av.above {
                PlaneRect::new(x - 1, y, 1, side)?
            } else {
                PlaneRect::new(x, y - 1, side, 1)?
            };
            ws_e.fill_rect(plane, rect, 200)?;
        }
        let (bd_e, mut s_e) = (
            TileBlockDecodedState::new(3, 1, 1, 16, 4, 4)?,
            InterIntraScratch::default(),
        );
        for mode in [IIM::Dc, IIM::Vertical, IIM::Horizontal, IIM::Smooth] {
            run_interintra(&mut s_e, &ws_e, &p_e, &bd_e, mode, true)?;
            assert_eq!(s_e.planes().count(), 3);
            assert!(
                s_e.planes()
                    .all(|(_, samples)| samples.iter().all(|&v| v == 40))
            );
        }
    }

    let (p_v, mut s_reuse) = (
        placed_luma_block(0, 0, 8, 8, IIM::Vertical),
        InterIntraScratch::default(),
    );
    for _ in 0..2 {
        run_interintra(&mut s_reuse, &ws8, &p_v, &bd1, IIM::Vertical, false)?;
        assert!(s_reuse.storage_identity().iter().all(|(_, cap)| *cap > 0));
    }
    let warmed = s_reuse.storage_identity();
    run_interintra(&mut s_reuse, &ws8, &p_v, &bd1, IIM::Vertical, false)?;
    assert_eq!(s_reuse.storage_identity(), warmed);
    Ok(())
}

#[test]
fn extended_segmentation_decode_deinterleave_bounds_and_features() {
    const FIXTURE: &[u8] = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-2frame-global-rotzoom-64x64-q80.ivf"
    );
    let (mut sequence, mut core, _) =
        super::super::tests::parse_inter_core_for_validation(FIXTURE).unwrap();
    sequence.segment = Some(splot_core::headers::sequence::SequenceSegmentConfig {
        enable_ext_seg: true,
        max_segments: 16,
        seq_seg_info_present_flag: false,
        seq_allow_seg_info_change: None,
        segment_info: None,
    });
    let seg = core.segmentation_params.as_mut().unwrap();
    (
        seg.segmentation_enabled,
        seg.segmentation_update_map,
        seg.segmentation_temporal_update,
        seg.last_active_seg_id,
    ) = (true, true, false, 15);
    for (segment, data) in [(8, -30), (15, 20)] {
        seg.features[segment][SEG_LVL_ALT_Q] = splot_core::segment::SegmentFeature {
            enabled: true,
            data,
        };
    }
    core.lossless_info = None;

    let read_ext = |c: &FrameHeaderCore, left: Option<u8>, ext: bool, raw: u8| {
        let payload = crate::bitstream::tile_payload::encode_symbol_sequence(&[
            (Sel::SegIdExtFlag { ctx: 0 }, u8::from(ext)),
            (Sel::SegmentId { ctx: 0, ext }, raw),
        ]);
        let mut wu =
            crate::bitstream::tile_payload::make_test_work_unit(&payload, CdfUpdateMode::Disabled);
        let mut dec = SymbolDecoder::with_base_and_config(
            &payload,
            ByteOffset::new(0),
            SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
        )
        .unwrap();
        let mut state = TileSegmentIdState::new_for_tile(0..64, 0..64).unwrap();
        let col = if let Some(id) = left {
            state.record_block(0, 0, 1, 1, id);
            1
        } else {
            0
        };
        read_segment_id(
            &mut wu,
            &mut dec,
            &state,
            &sequence,
            c,
            &DecodeBlockFrontier::shared_leaf(0, col, BlockSize::new(0).unwrap()),
            false,
            ByteOffset::new(0),
        )
    };

    for (left, ext, raw, exp) in [
        (None, true, 0, 8),
        (None, true, 3, 11),
        (None, true, 7, 15),
        (None, false, 7, 7),
        (Some(15), false, 0, 15),
        (Some(15), false, 1, 14),
        (Some(15), true, 1, 6),
        (Some(15), true, 7, 0),
    ] {
        assert_eq!(read_ext(&core, left, ext, raw).unwrap(), exp);
    }

    assert_eq!(splot_core::segment::MAX_SEGMENTS, 16);
    let mask = segment_feature_mask(&core, SEG_LVL_ALT_Q);
    assert_eq!(mask, 1 << 8 | 1 << 15);
    assert!(
        segment_has(mask, 8)
            && segment_has(mask, 15)
            && !segment_has(mask, 7)
            && !segment_has(mask, 9)
    );
    assert_eq!(
        [15, 8, 9].map(|s| segment_block_qindex(&sequence, &core, s, 100)),
        [120, 70, 100]
    );

    core.segmentation_params
        .as_mut()
        .unwrap()
        .last_active_seg_id = 9;
    assert!(matches!(
        read_ext(&core, None, true, 2),
        Err(DE::MalformedSource { issue }) if issue.spec_section() == Some("6.19.5.8")
    ));
}
