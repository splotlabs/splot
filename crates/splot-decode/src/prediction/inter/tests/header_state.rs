// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;
use crate::reference::buffer::RefSlots;
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, FrameRestorationType, FrameSize, FrameType, MvPrecision,
    RefSlotFacts, RefSlotState, ReferenceHeaderState, SefTrailingBits,
};
use splot_core::types::ObuType;
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_recon::CurrentFrameSurface;

const BRIDGE_CELU_FIXTURE: &[u8] =
    include_bytes!("../../../../../../tests/conformance/vectors/valid/syn-bridge-celu-64x64.ivf");
const BRU_INACTIVE_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-bru-inactive-frame-128x64-q220.ivf"
);
const BRU_INACTIVE_REFRESH_8BIT_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-bru-inactive-refresh-8bit.ivf"
);
const BRU_INACTIVE_REFRESH_10BIT_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-bru-inactive-refresh-10bit.ivf"
);

type SeqCoreCase = (
    fn(&mut SequenceHeader, &mut FrameHeaderCore),
    DecodeHeaderStateError,
);
type CoreCase = (fn(&mut FrameHeaderCore), DecodeHeaderStateError);

struct OrderHintObserver {
    start: Option<u64>,
}

impl splot_core::syntax::SyntaxObserver for OrderHintObserver {
    fn enter_scope(&mut self, _: splot_core::syntax::ScopeKind) {}
    fn exit_scope(&mut self) {}
    fn on_field_read(&mut self, f: splot_core::syntax::SyntaxFieldRead) {
        if f.name == "order_hint_lsb" {
            self.start = Some(f.span.start_bit);
        }
    }
    fn on_field_absent(&mut self, _: splot_core::syntax::SyntaxFieldAbsent) {}
    fn on_error(&mut self, _: splot_core::syntax::SyntaxErrorRef<'_>) {}
}

#[expect(clippy::needless_pass_by_value)]
fn assert_header_err(err: DecodeError, expected: DecodeHeaderStateError) {
    assert!(
        matches!(err, DecodeError::HeaderState { ref source } if *source == expected),
        "expected {expected:?}, got {err}"
    );
    assert!(crate::DecodeDiagnosticReport::from_decode_error(&err).is_none());
}

#[expect(clippy::needless_pass_by_value)]
fn assert_ref_err(err: DecodeError, expected: crate::DecodeReferenceStateError) {
    assert!(
        matches!(err, DecodeError::ReferenceState { ref source } if *source == expected),
        "expected {expected:?}, got {err}"
    );
}

#[expect(clippy::needless_pass_by_value)]
fn assert_malformed(
    err: DecodeError,
    spec: &str,
    frame_index: Option<usize>,
    kind: Option<crate::DecodeSourceIssueKind>,
    offset: Option<ByteOffset>,
    msg_contains: Option<&str>,
) {
    let DecodeError::MalformedSource { issue } = &err else {
        panic!("expected MalformedSource, got {err}");
    };
    assert_eq!(issue.spec_section(), Some(spec));
    if let Some(fi) = frame_index {
        assert_eq!(issue.frame_index(), Some(fi));
    }
    if let Some(k) = kind {
        assert_eq!(issue.kind(), k);
    }
    if let Some(off) = offset {
        assert_eq!(issue.offset(), Some(off));
    }
    if let Some(sub) = msg_contains {
        assert!(
            issue.message().contains(sub),
            "expected {:?} in {:?}",
            sub,
            issue.message()
        );
    }
    let report = crate::DecodeDiagnosticReport::from_decode_error(&err).expect("reportable");
    assert_eq!(report.diagnostic.rule_id, crate::MALFORMED_SOURCE_RULE_ID);
}

fn empty_ref() -> super::super::InterReferenceState<u8> {
    super::super::InterReferenceState::<u8>::empty().expect("reference state")
}

fn ref_with_ohs(ohs: &[u32]) -> super::super::InterReferenceState<u8> {
    let mut r = empty_ref();
    r.header_state = ReferenceHeaderState::empty(ohs.len());
    for (slot, &oh) in ohs.iter().enumerate() {
        r.header_state.slots[slot] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, oh));
    }
    r
}

fn ccso_reuse_plane() -> CcsoPlaneParams {
    CcsoPlaneParams {
        ccso_planes: true,
        reuse_ccso: true,
        sb_reuse_ccso: false,
        ccso_ref_idx: Some(0),
        ccso_bo_only: None,
        ccso_scale_idx: None,
        ccso_quant_idx: None,
        ccso_ext_filter: None,
        ccso_edge_clf: None,
        ccso_max_band_log2: None,
        ccso_offset_idx: CcsoOffsets::default(),
    }
}

fn tip_output_core_for_validation() -> (FrameHeaderCore, ByteOffset) {
    let (_, mut core, offset) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    core.obu_type = ObuType::RegularTip;
    core.frame_is_intra = Some(false);
    core.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsOutput);
    (core, offset)
}

fn first_sef_in(bytes: &[u8]) -> (usize, ObuEnvelope<'_>) {
    let parsed = parse_ivf_fixture(bytes, "SEF families");
    parsed
        .frames
        .iter()
        .enumerate()
        .find_map(|(i, f)| {
            f.obus
                .iter()
                .find(|e| e.header.obu_type.is_sef())
                .copied()
                .map(|e| (i, e))
        })
        .expect("SEF OBU")
}

fn repack_first_sef_payload(payload: &[u8]) -> (Vec<u8>, usize) {
    let parsed = parse_ivf_fixture(SEF_FAMILIES_FIXTURE, "SEF families");
    let mut header = parsed.header.unwrap();
    header.frame_count = u32::try_from(parsed.frames.len()).unwrap();
    let mut bytes = Vec::new();
    write_repacked_ivf_header(&mut bytes, &header);
    let mut replaced = None;
    for (i, frame) in parsed.frames.iter().enumerate() {
        let mut w = BitWriter::new();
        for env in &frame.obus {
            let p = if replaced.is_none() && env.header.obu_type.is_sef() {
                replaced = Some(i);
                payload
            } else {
                env.payload
            };
            write_annexb_obu(&mut w, &env.header, p).unwrap();
        }
        write_repacked_ivf_frame(&mut bytes, frame.frame.pts, &w.into_bytes());
    }
    (bytes, replaced.expect("SEF OBU"))
}

pub(super) fn repack_frame_obu(
    bytes: &[u8],
    target_frame_index: usize,
    mutate_payload: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Vec<u8> {
    let parsed = parse_ivf_fixture(bytes, "bru inactive");
    let mut header = parsed.header.unwrap();
    header.frame_count = u32::try_from(parsed.frames.len()).unwrap();
    let mut out = Vec::new();
    write_repacked_ivf_header(&mut out, &header);
    let mut mutate = Some(mutate_payload);
    for (frame_index, frame) in parsed.frames.iter().enumerate() {
        let mut frame_writer = BitWriter::new();
        for envelope in &frame.obus {
            let replaced;
            let obu_payload = if frame_index == target_frame_index
                && envelope.header.obu_type == ObuType::RegularTileGroup
            {
                replaced = mutate.take().unwrap()(envelope.payload);
                replaced.as_slice()
            } else {
                envelope.payload
            };
            write_annexb_obu(&mut frame_writer, &envelope.header, obu_payload).unwrap();
        }
        write_repacked_ivf_frame(&mut out, frame.frame.pts, &frame_writer.into_bytes());
    }
    out
}

pub(super) fn assert_truncated_bru_payload(fixture: &[u8], kind: &str) {
    let truncated = repack_frame_obu(fixture, 3, |p| p[..p.len() / 2].to_vec());
    let err = crate::pipeline::decode_frames_from_plan(&truncated, &DecodeOptions::default())
        .err()
        .unwrap_or_else(|| panic!("truncated {kind} tile payload must fail"));
    assert!(matches!(err, DecodeError::MalformedSource { .. }), "{err}");
}

pub(super) fn assert_corrupt_bru_payload(fixture: &[u8], kind: &str) {
    let flipped = repack_frame_obu(fixture, 3, |p| {
        let mut c = p.to_vec();
        let last = c.len() - 1;
        c[last] ^= 0xFF;
        if last > 2 {
            c[last - 2] ^= 0x5A;
        }
        c
    });
    assert!(
        crate::pipeline::decode_frames_from_plan(&flipped, &DecodeOptions::default()).is_err(),
        "corrupted {kind} tile payload must fail closed"
    );
}

#[test]
fn avm_inter_fixtures_parse_quarter_and_eighth_pel_precision() {
    for (fixture, expected) in [
        (MULTI_TILE_LR_FIXTURE, MvPrecision::QuarterPel),
        (TWO_FRAME_SUBPEL_FIXTURE, MvPrecision::EighthPel),
    ] {
        let (_, core, _) = parse_inter_core_for_validation(fixture).unwrap();
        assert_eq!(
            core.inter.as_ref().and_then(|i| i.mv_precision),
            Some(expected)
        );
    }
}

#[test]
fn missing_inter_header_regions_are_typed_header_state_errors() {
    use DecodeHeaderStateError as E;
    type Case = (fn(&mut FrameHeaderCore), E);
    let cases: [Case; 10] = [
        (
            |c| c.status = FrameHeaderParseStatus::ActivationFieldsOnly,
            E::IncompleteInterFrame,
        ),
        (|c| c.inter = None, E::MissingInterControlRegion),
        (|c| c.inter_tail = None, E::MissingInterTail),
        (
            |c| c.inter.as_mut().unwrap().interpolation_filter = None,
            E::MissingInterpolationFilter,
        ),
        (
            |c| c.inter.as_mut().unwrap().mv_precision = None,
            E::MissingInterMotionVectorPrecision,
        ),
        (
            |c| c.inter.as_mut().unwrap().max_drl_bits_minus_1 = None,
            E::IncompleteInterFrameTools,
        ),
        (|c| c.order_hint = None, E::MissingDisplayOrderHint),
        (|c| c.frame_size = None, E::MissingFrameSize),
        (
            |c| c.frame_size = Some(FrameSize::new(0, 64)),
            E::ZeroFrameSize,
        ),
        (
            |c| c.frame_size = Some(FrameSize::new(64, 0)),
            E::ZeroFrameSize,
        ),
    ];
    for (mutate, expected) in cases {
        let err =
            decode_inter_frame_after_core_mutation(TWO_FRAME_INTER_FIXTURE, mutate).unwrap_err();
        assert_header_err(err, expected);
    }
}

#[test]
fn truncated_inter_header_regions_are_malformed_source_diagnostics() {
    let (_, mut core, offset) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    for status in [
        FrameHeaderParseStatus::StoppedInsideInterControl,
        FrameHeaderParseStatus::StoppedInsideFilterParams,
        FrameHeaderParseStatus::StoppedInsideIntraTail,
    ] {
        core.status = status;
        let err = super::super::validate_inter_frame_parse(&core, offset, Some(3)).unwrap_err();
        assert_malformed(err, "6.2.1", Some(3), None, None, None);
    }
}

#[test]
fn complete_intra_only_tile_group_is_admitted_for_regular_and_leading_carriers() {
    for obu_type in [ObuType::RegularTileGroup, ObuType::LeadingTileGroup] {
        let (_, mut core) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
        core.obu_type = obu_type;
        core.frame_type = Some(FrameType::IntraOnly);
        core.frame_is_intra = Some(true);
        super::super::validate_inter_frame_parse(&core, ByteOffset::new(74), Some(4)).unwrap();
    }
}

#[test]
fn contradictory_intra_only_tile_group_state_is_typed() {
    let cases: [fn(&mut FrameHeaderCore); 4] = [
        |c| c.obu_type = ObuType::ClosedLoopKey,
        |c| c.frame_type = Some(FrameType::Inter),
        |c| c.frame_is_intra = Some(false),
        |c| c.frame_is_intra = None,
    ];
    for mutate in cases {
        let (_, mut core) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
        core.obu_type = ObuType::RegularTileGroup;
        core.frame_type = Some(FrameType::IntraOnly);
        core.frame_is_intra = Some(true);
        mutate(&mut core);
        let err = super::super::validate_inter_frame_parse(&core, ByteOffset::new(74), Some(4))
            .unwrap_err();
        assert_header_err(err, DecodeHeaderStateError::InvalidIntraOnlyTileGroupState);
    }
}

#[test]
fn intra_only_tile_group_never_enters_split_inter_walk() {
    let (_, mut core, _) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    assert!(super::super::splittable_inter_frame(
        ObuType::RegularTileGroup,
        &core
    ));
    core.status = FrameHeaderParseStatus::IntraHeaderComplete;
    core.frame_type = Some(FrameType::IntraOnly);
    core.frame_is_intra = Some(true);
    assert!(!super::super::splittable_inter_frame(
        ObuType::RegularTileGroup,
        &core
    ));
}

#[test]
fn geometry_tool_bridge_and_residual_state_validation() {
    use DecodeHeaderStateError as E;
    let (sequence, mut core, offset) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    core.frame_size = Some(FrameSize::new(51, 51));
    let geom =
        super::super::FrameDecodeGeometry::new(&core, &sequence, BitDepth::Eight, false).unwrap();
    assert_eq!(geom.mi_dimensions(), (14, 14));
    assert_eq!(
        (
            geom.motion_layout().width8(),
            geom.motion_layout().height8()
        ),
        (7, 7)
    );
    assert_eq!(
        (
            geom.info().coded_luma_size().width(),
            geom.info().storage_luma_size().width(),
            geom.info().visible_luma_rect().width(),
        ),
        (51, 56, 51)
    );

    let geom_cases: [SeqCoreCase; 3] = [
        (|_, c| c.frame_size = None, E::MissingFrameSize),
        (
            |_, c| c.frame_size = Some(FrameSize::new(0, 51)),
            E::ZeroFrameSize,
        ),
        (|s, _| s.partition = None, E::IncompleteInterFrameTools),
    ];
    for (mutate, expected) in geom_cases {
        let (mut s, mut c) = (sequence.clone(), core.clone());
        mutate(&mut s, &mut c);
        assert_header_err(
            super::super::FrameDecodeGeometry::new(&c, &s, BitDepth::Eight, false)
                .err()
                .unwrap(),
            expected,
        );
    }

    let (mut s2, mut c2, _) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    c2.inter.as_mut().unwrap().opfl_refine_type = None;
    assert_header_err(
        super::super::validate_inter_frame_core(&c2, &s2).unwrap_err(),
        E::IncompleteInterFrameTools,
    );
    c2.inter.as_mut().unwrap().opfl_refine_type = Some(0);
    s2.inter = None;
    assert_header_err(
        super::super::validate_inter_frame_core(&c2, &s2).unwrap_err(),
        E::IncompleteInterFrameTools,
    );

    let mut c_cov = core.clone();
    c_cov.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    let DecodeError::UnsupportedFeature { unsupported } =
        super::super::validate_inter_frame_parse(&c_cov, offset, Some(4)).unwrap_err()
    else {
        panic!("expected unsupported feature");
    };
    assert_eq!(
        (unsupported.reason(), unsupported.spec_section()),
        ("AV2-5.18.7-SEGMENTATION-TILING", "5.18.2")
    );

    let (_, bridge, _) = parse_inter_core_for_validation(BRIDGE_CELU_FIXTURE).unwrap();
    assert_eq!(bridge.obu_type, ObuType::BridgeFrame);
    super::super::validate_bridge_frame_core(&bridge).unwrap();
    let bridge_cases: [CoreCase; 12] = [
        (
            |c| c.status = FrameHeaderParseStatus::ActivationFieldsOnly,
            E::IncompleteInterFrame,
        ),
        (|c| c.frame_is_intra = None, E::IncompleteInterFrame),
        (
            |c| c.show_existing_frame = Some(true),
            E::IncompleteInterFrame,
        ),
        (|c| c.order_hint = None, E::MissingDisplayOrderHint),
        (|c| c.frame_size = None, E::MissingFrameSize),
        (
            |c| c.frame_size = Some(FrameSize::new(0, 64)),
            E::ZeroFrameSize,
        ),
        (|c| c.tile_info = None, E::IncompleteInterFrameTools),
        (
            |c| c.quantization_params = None,
            E::IncompleteInterFrameTools,
        ),
        (|c| c.bridge_film_grain = None, E::IncompleteInterFrameTools),
        (|c| c.inter = None, E::MissingInterControlRegion),
        (
            |c| c.bridge_frame_ref_idx = None,
            E::InvalidInterReferenceMap,
        ),
        (
            |c| c.inter.as_mut().unwrap().num_total_refs = Some(2),
            E::InvalidInterReferenceMap,
        ),
    ];
    for (mutate, expected) in bridge_cases {
        let mut m = bridge.clone();
        mutate(&mut m);
        assert_header_err(
            super::super::validate_bridge_frame_core(&m).unwrap_err(),
            expected,
        );
    }

    let mut u_cctx = all_zero_inter_coeff_block();
    u_cctx.cctx_type = Some(1);
    let make_blk = |plane, x, tx_size, cctx_pair_delta, coeffs| super::super::InterResidualBlock {
        plane,
        x,
        y: 0,
        tx_size,
        cctx_pair_delta,
        coeffs,
    };
    let residual_cases: [(usize, std::ops::Range<u32>, Vec<_>, u32, E); 5] = [
        (
            16,
            0..2,
            vec![
                make_blk(PlaneId::U, 0, 0, 1, u_cctx.clone()),
                make_blk(PlaneId::V, 4, 0, -1, all_zero_inter_coeff_block()),
            ],
            100,
            E::MissingInterResidualCctxPair,
        ),
        (4, 1..2, vec![], 0, E::InvalidInterResidualReconstruction),
        (
            4,
            {
                let (s, e) = (1, 0);
                s..e
            },
            vec![],
            0,
            E::InvalidInterResidualReconstruction,
        ),
        (
            4,
            0..1,
            vec![make_blk(
                PlaneId::Y,
                0,
                u8::MAX,
                0,
                all_zero_inter_coeff_block(),
            )],
            0,
            E::InvalidInterResidualReconstruction,
        ),
        (
            16,
            0..2,
            vec![
                make_blk(PlaneId::U, 0, u8::MAX, 1, u_cctx),
                make_blk(PlaneId::V, 0, u8::MAX, -1, all_zero_inter_coeff_block()),
            ],
            0,
            E::InvalidInterResidualReconstruction,
        ),
    ];
    for (dim, block_range, blocks, base_q, expected) in residual_cases {
        let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
            dim,
            dim,
            BitDepth::Eight,
            PixelFormat::Yuv420,
        )
        .unwrap();
        let err = crate::test_support::with_auto_backend!(backend => {
            super::super::add_inter_residual_to_workspace(
                backend,
                &mut CurrentFrameSurface::Frame(&mut ws),
                &super::super::InterResidual { block_range },
                &blocks,
                &[],
                base_q,
                false,
                false,
                BitDepth::Eight,
            )
        })
        .unwrap_err();
        assert_header_err(err, expected);
    }
}

#[test]
fn reference_slots_cdfs_ccso_and_ras_validation() {
    use crate::DecodeReferenceStateError as RE;
    let mut reference = empty_ref();
    assert_ref_err(
        super::super::hold_reference_slot(&reference, 0)
            .err()
            .unwrap(),
        RE::MissingFrame { slot: 0 },
    );
    assert_ref_err(
        super::super::hold_reference_slot(&reference, 1)
            .err()
            .unwrap(),
        RE::SlotOutOfRange {
            slot: 1,
            slot_count: 1,
        },
    );

    let frame = crate::test_support::decoded_frame(4, 4);
    let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::pending(frame.info()).unwrap();
    reference
        .put(splot_recon::ReferenceSlot::new(0).unwrap(), slot)
        .unwrap();
    assert_ref_err(
        super::super::hold_reference_slot(&reference, 0)
            .err()
            .unwrap(),
        RE::ReferenceSamplesUnavailable { slot: 0 },
    );

    let (slot2, writer2) = crate::pipeline::inflight::RefFrameSlot::pending(frame.info()).unwrap();
    let progress = slot2.progress().unwrap();
    progress.begin(&[(0, 4)]).unwrap();
    progress.publish(0);
    reference
        .put(splot_recon::ReferenceSlot::new(0).unwrap(), slot2)
        .unwrap();
    let (r0, r1) = super::super::hold_reference_pair(&reference, 0, None).unwrap();
    let info = frame.info();
    let scalings =
        super::super::mv_scaling::PlaneScaling::of_reference_planes(info, info.coded_luma_size());
    let held = super::super::HeldInterBlockReferences {
        reference0: r0.samples(&scalings),
        reference1: r1.unwrap_or(r0).samples(&scalings),
        compound: false,
    };
    drop((writer, writer2));
    assert!(
        reference
            .slot(0)
            .and_then(crate::pipeline::inflight::RefFrameSlot::hold_samples)
            .is_none()
    );
    assert_eq!(held.reference0_samples().info(), info);

    let failed = super::super::FrameCdfHandle::pending();
    failed.fail();
    reference.ref_frame_cdfs = RefSlots::from_iter_checked([Some(failed)]).unwrap();
    reference.ref_ccso_headers = RefSlots::from_iter_checked([None]).unwrap();
    for s in [0, 1] {
        assert_ref_err(
            reference.cdfs_for_slot(s).unwrap_err(),
            RE::MissingCdfContext { slot: s as usize },
        );
        assert_ref_err(
            reference.ccso_params_for_slot(s).unwrap_err(),
            RE::MissingCcsoParams { slot: s as usize },
        );
    }

    let (sequence, mut core, offset) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    let inter = core.inter.as_mut().unwrap();
    inter.num_total_refs = Some(1);
    inter.ref_frame_idx = [0].into_iter().collect();
    let saved_ccso = core.ccso_params.clone().unwrap();
    let reuse_plane = ccso_reuse_plane();
    core.ccso_params
        .as_mut()
        .unwrap()
        .planes
        .push(reuse_plane)
        .unwrap();
    let mut disabled_ccso = saved_ccso.clone();
    let mut disabled_plane = reuse_plane;
    disabled_plane.ccso_planes = false;
    disabled_plane.reuse_ccso = false;
    disabled_plane.ccso_ref_idx = None;
    disabled_ccso.planes.push(disabled_plane).unwrap();
    let mut r_ccso = empty_ref();
    for (saved, reuse, sb_reuse) in [
        (saved_ccso.clone(), true, false),
        (disabled_ccso.clone(), true, false),
        (disabled_ccso, false, true),
    ] {
        let p = &mut core.ccso_params.as_mut().unwrap().planes[0];
        p.reuse_ccso = reuse;
        p.sb_reuse_ccso = sb_reuse;
        let mut h = core.clone();
        h.ccso_params = Some(saved);
        r_ccso.ref_ccso_headers =
            RefSlots::from_iter_checked([Some(std::sync::Arc::new(h))]).unwrap();
        let err = super::super::resolve_ccso_reference_reuse(&mut core, &r_ccso, offset, Some(2))
            .unwrap_err();
        assert_malformed(
            err,
            "6.17.7.8",
            Some(2),
            None,
            Some(offset),
            Some(
                "CCSO reference slot 0 has no saved enabled plane 0; SavedCcsoPlanes must equal 1 when ccso_ref_idx is present",
            ),
        );
    }

    let (_, mut ras_no_inter, ras_off) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    ras_no_inter.obu_type = ObuType::RasFrame;
    ras_no_inter.inter = None;
    assert_header_err(
        super::super::validate_ras_reference_ids(&ras_no_inter, &empty_ref(), ras_off, None)
            .unwrap_err(),
        DecodeHeaderStateError::MissingInterControlRegion,
    );

    let (_, mut ras_core, ras_off) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    ras_core.obu_type = ObuType::RasFrame;
    ras_core.ref_long_term_ids = vec![3];
    ras_core.inter.as_mut().unwrap().num_total_refs = Some(1);
    ras_core.inter.as_mut().unwrap().ref_frame_idx = [0].into_iter().collect();
    let mut r_ras = empty_ref();
    r_ras.header_state = ReferenceHeaderState::empty(1);
    let mut facts = RefSlotFacts::minimal(64, 64, 0);
    facts.long_term_id = Some(5);
    r_ras.header_state.slots[0] = RefSlotState::Valid(facts);
    assert_malformed(
        super::super::validate_ras_reference_ids(&ras_core, &r_ras, ras_off, Some(1)).unwrap_err(),
        "6.17.2",
        Some(1),
        Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
        Some(ras_off),
        Some("RefLongTermId 5"),
    );
    ras_core.ref_long_term_ids = vec![5];
    super::super::validate_ras_reference_ids(&ras_core, &r_ras, ras_off, Some(1)).unwrap();

    ras_core.inter.as_mut().unwrap().ref_frame_idx = [1].into_iter().collect();
    assert_malformed(
        super::super::validate_ras_reference_ids(&ras_core, &empty_ref(), ras_off, Some(1))
            .unwrap_err(),
        "6.17.2",
        Some(1),
        Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
        Some(ras_off),
        Some("outside the active reference map of 0 slots"),
    );

    ras_core
        .ccso_params
        .as_mut()
        .unwrap()
        .planes
        .push(ccso_reuse_plane())
        .unwrap();
    let err = super::super::validate_and_resolve_inter_frame_core(
        &mut ras_core,
        &sequence,
        &empty_ref(),
        ras_off,
        Some(1),
    )
    .unwrap_err();
    assert!(matches!(err, DecodeError::MalformedSource { .. }));

    ras_core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    let DecodeError::UnsupportedFeature { unsupported } =
        super::super::validate_and_resolve_inter_frame_core(
            &mut ras_core,
            &sequence,
            &empty_ref(),
            ras_off,
            Some(1),
        )
        .unwrap_err()
    else {
        panic!("expected unsupported feature");
    };
    assert_eq!(
        (unsupported.reason(), unsupported.spec_section()),
        ("AV2-5.18.7-SEGMENTATION-TILING", "5.18.2")
    );

    let primary_err = decode_inter_frame_after_core_mutation(TWO_FRAME_INTER_FIXTURE, |c| {
        let i = c.inter.as_mut().unwrap();
        i.signal_primary_ref_frame = Some(true);
        i.primary_ref_frame = Some(6);
        i.disable_cross_frame_cdf_init = Some(true);
        i.ref_frame_idx = [0].into_iter().collect();
        i.num_total_refs = Some(1);
    })
    .unwrap_err();
    assert_malformed(
        primary_err,
        "6.17",
        Some(1),
        Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
        None,
        Some("primary reference index 6 is outside the active 1-entry map"),
    );
}

#[test]
fn activation_prefix_and_sef_malformed_and_state_checks() {
    let (sequence, _) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
    let parsed = parse_ivf_fixture(TWO_FRAME_INTER_FIXTURE, "inter");
    let tg = parsed.frames[1]
        .obus
        .iter()
        .find(|e| e.header.obu_type == ObuType::RegularTileGroup)
        .copied()
        .unwrap();
    let r = empty_ref();
    for (obu_type, payload, spec, msg) in [
        (
            ObuType::RegularTileGroup,
            &[0u8][..],
            "5.18.2",
            "unexpected end of input",
        ),
        (
            ObuType::RegularTileGroup,
            &[][..],
            "5.19",
            "tile group payload ends before is_first_tile_group",
        ),
        (
            ObuType::RegularTip,
            &[][..],
            "5.18.2",
            "unexpected end of input",
        ),
    ] {
        let mut env = tg;
        env.header.obu_type = obu_type;
        env.payload = payload;
        env.size = u32::from(env.header.header_size_bytes) + payload.len() as u32;
        let err = super::super::parse_inter_frame_activation(env, &sequence, &r, true, Some(1))
            .unwrap_err();
        assert_malformed(
            err,
            spec,
            Some(1),
            Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
            Some(env.offset),
            Some(msg),
        );
    }

    let (bytes, fi) = repack_first_sef_payload(&[]);
    assert_malformed(
        decode_frames_from_plan(&bytes, &DecodeOptions::default()).unwrap_err(),
        "5.18.2",
        Some(fi),
        Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
        None,
        Some("unexpected end of input"),
    );

    let mut bad_tail = BitWriter::new();
    bad_tail.write_uvlc(0).unwrap();
    bad_tail.write_uvlc(0).unwrap();
    bad_tail.write_bits(0, 3).unwrap();
    bad_tail.write_flag(true).unwrap();
    bad_tail.write_bit(1).unwrap();
    bad_tail.write_bit(1).unwrap();
    let (bytes, fi) = repack_first_sef_payload(&bad_tail.into_bytes());
    assert_malformed(
        decode_frames_from_plan(&bytes, &DecodeOptions::default()).unwrap_err(),
        "6.2.3",
        Some(fi),
        None,
        None,
        Some("trailing_zero_bit"),
    );

    let (mut sef_seq, _) = fixture_sequence_and_key_core(SEF_FAMILIES_FIXTURE);
    let (sef_fi, sef_env) = first_sef_in(SEF_FAMILIES_FIXTURE);
    sef_seq.film_grain_params_present = Some(true);
    let mut fg_eof = BitWriter::new();
    fg_eof.write_uvlc(0).unwrap();
    fg_eof.write_uvlc(0).unwrap();
    fg_eof.write_bits(6, 3).unwrap();
    fg_eof.write_flag(true).unwrap();
    fg_eof.write_flag(true).unwrap();
    fg_eof.write_bits(2, 3).unwrap();
    fg_eof.write_bits(0, 8).unwrap();
    let fg_bytes = fg_eof.into_bytes();
    let mut env_fg = sef_env;
    env_fg.payload = &fg_bytes;
    env_fg.size = u32::from(env_fg.header.header_size_bytes) + fg_bytes.len() as u32;
    assert_malformed(
        super::super::parse_inter_frame_activation(env_fg, &sef_seq, &r, true, Some(sef_fi))
            .unwrap_err(),
        "5.18.2",
        Some(sef_fi),
        Some(crate::DecodeSourceIssueKind::FrameHeaderConformanceError),
        Some(env_fg.offset),
        Some("show-existing frame header ends inside film_grain_config()"),
    );

    let (mut seq3, _) = fixture_sequence_and_key_core(SEF_FAMILIES_FIXTURE);
    seq3.inter.as_mut().unwrap().num_ref_frames = 3;
    let oh_bits = u32::from(seq3.inter.as_ref().unwrap().order_hint_bits);
    let mut r3 = empty_ref();
    r3.header_state = ReferenceHeaderState::empty(3);
    for derive_oh in [false, true] {
        let mut p = BitWriter::new();
        p.write_uvlc(0).unwrap();
        p.write_uvlc(0).unwrap();
        p.write_bits(3, 2).unwrap();
        p.write_flag(derive_oh).unwrap();
        if !derive_oh {
            p.write_bits(0, oh_bits).unwrap();
        }
        p.write_bit(1).unwrap();
        let pb = p.into_bytes();
        let mut env = sef_env;
        env.payload = &pb;
        env.size = u32::from(env.header.header_size_bytes) + pb.len() as u32;
        assert_malformed(
            super::super::parse_validated_inter_frame_core(
                env,
                &seq3,
                &r3,
                true,
                |_| panic!(),
                Some(sef_fi),
            )
            .unwrap_err(),
            "6.17.2",
            Some(sef_fi),
            None,
            None,
            Some("show-existing-frame reference slot 3 is outside the active 3-slot buffer"),
        );
    }

    let (orig_seq, _) = fixture_sequence_and_key_core(SEF_FAMILIES_FIXTURE);
    let mut r_full = empty_ref();
    r_full.header_state =
        ReferenceHeaderState::empty(usize::from(orig_seq.inter.as_ref().unwrap().num_ref_frames));
    let mut sef_core =
        super::super::parse_inter_frame_activation(sef_env, &orig_seq, &r_full, true, Some(2))
            .unwrap();
    let mut empty_tail = sef_core.clone();
    empty_tail.sef_trailing_bits = Some(SefTrailingBits::Empty);
    assert_malformed(
        super::super::validate_sef_frame_core(&empty_tail, &r_full, sef_env.offset, Some(2))
            .unwrap_err(),
        "6.2.1",
        None,
        None,
        None,
        None,
    );
    sef_core.immediate_output_frame = None;
    assert_header_err(
        super::super::validate_sef_frame_core(&sef_core, &r_full, sef_env.offset, Some(2))
            .unwrap_err(),
        DecodeHeaderStateError::IncompleteShowExistingFrame,
    );
}

#[test]
fn tip_output_and_as_ref_validation_and_runtime_errors() {
    use DecodeHeaderStateError as E;
    let (mut seq, mut core, offset) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    seq.inter.as_mut().unwrap().enable_tip_explicit_qp = false;
    core.quantization_params = None;
    core.inter = None;
    assert_header_err(
        super::super::infer_tip_output_quantization(&mut core, &seq, &empty_ref(), offset, None)
            .unwrap_err(),
        E::MissingInterControlRegion,
    );

    for (explicit_qp, ohs, fi) in [(false, &[10u32, 10][..], 6), (true, &[12, 13][..], 7)] {
        let (mut s, _) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
        let (mut c, off) = tip_output_core_for_validation();
        s.inter.as_mut().unwrap().enable_tip_explicit_qp = explicit_qp;
        c.order_hint_lsb = Some(10);
        c.order_hint = Some(10);
        if !explicit_qp {
            c.quantization_params = None;
        } else {
            assert!(c.quantization_params.is_some());
        }
        c.inter.as_mut().unwrap().ref_frame_idx = [0, 1].into_iter().collect();
        let err = super::super::infer_tip_output_quantization(
            &mut c,
            &s,
            &ref_with_ohs(ohs),
            off,
            Some(fi),
        )
        .unwrap_err();
        assert_malformed(err, "7.10.1", Some(fi), None, None, None);
    }

    let (seq2, mut as_ref, off2) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    as_ref.order_hint_lsb = Some(10);
    as_ref.order_hint = Some(10);
    let inter = as_ref.inter.as_mut().unwrap();
    inter.tip_frame_mode = Some(TipFrameMode::AsRef);
    inter.ref_frame_idx = [0, 1].into_iter().collect();
    inter.num_total_refs = Some(2);
    assert_malformed(
        super::super::validate_and_resolve_inter_frame_core(
            &mut as_ref,
            &seq2,
            &ref_with_ohs(&[12, 13]),
            off2,
            Some(8),
        )
        .unwrap_err(),
        "7.10.1",
        Some(8),
        None,
        None,
        None,
    );

    let (mut tip_core, tip_off) = tip_output_core_for_validation();
    let mut trunc = tip_core.clone();
    trunc.status = FrameHeaderParseStatus::StoppedInsideInterControl;
    assert_malformed(
        super::super::validate_tip_output_frame_parse(&trunc, tip_off, Some(3)).unwrap_err(),
        "6.2.1",
        Some(3),
        None,
        None,
        None,
    );

    let mut disabled = tip_core.clone();
    disabled.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::Disabled);
    assert_malformed(
        super::super::validate_tip_output_frame_parse(&disabled, tip_off, Some(4)).unwrap_err(),
        "6.17.2",
        Some(4),
        None,
        None,
        None,
    );

    let mut cov = tip_core.clone();
    cov.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    let DecodeError::UnsupportedFeature { unsupported } =
        super::super::validate_tip_output_frame_parse(&cov, tip_off, Some(5)).unwrap_err()
    else {
        panic!("expected unsupported feature");
    };
    assert_eq!(
        (unsupported.reason(), unsupported.spec_section()),
        ("AV2-5.18.7-SEGMENTATION-TILING", "5.18.2")
    );

    tip_core.frame_is_intra = Some(true);
    assert_header_err(
        super::super::validate_tip_output_frame_core(&tip_core).unwrap_err(),
        E::IncompleteTipOutput,
    );

    let (sp_seq, _) = fixture_sequence_and_key_core(SINGLE_PICTURE_BRIDGE_FIXTURE);
    assert!(sp_seq.general.single_picture_header_flag);
    let sp_parsed = parse_ivf_fixture(SINGLE_PICTURE_BRIDGE_FIXTURE, "single-picture bridge");
    let (sp_fi, mut sp_env) = sp_parsed
        .frames
        .iter()
        .enumerate()
        .find_map(|(i, f)| {
            f.obus
                .iter()
                .find(|e| e.header.obu_type == ObuType::ClosedLoopKey)
                .copied()
                .map(|e| (i, e))
        })
        .unwrap();
    let mut reader = BitReader::new(sp_env.payload, sp_env.payload_offset());
    reader.read_bit().unwrap();
    let mut payload = BitWriter::new();
    while reader.remaining_bits() != 0 {
        payload.write_bit(reader.read_bit().unwrap()).unwrap();
    }
    let pb = payload.into_bytes();
    sp_env.header.obu_type = ObuType::RegularTip;
    sp_env.payload = &pb;
    assert_malformed(
        super::super::parse_validated_inter_frame_core(
            sp_env,
            &sp_seq,
            &empty_ref(),
            true,
            |_| panic!(),
            Some(sp_fi),
        )
        .unwrap_err(),
        "6.17.2",
        Some(sp_fi),
        None,
        None,
        None,
    );

    let (base_seq, base_core, base_off) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    let runtime_cases: [SeqCoreCase; 4] = [
        (|_, c| c.frame_size = None, E::MissingFrameSize),
        (|_, c| c.inter = None, E::MissingInterControlRegion),
        (|s, _| s.partition = None, E::IncompleteInterFrameTools),
        (|_, c| c.order_hint = None, E::MissingDisplayOrderHint),
    ];
    for (mutate, expected) in runtime_cases {
        let (mut s, mut c) = (base_seq.clone(), base_core.clone());
        mutate(&mut s, &mut c);
        let geom = match super::super::FrameDecodeGeometry::new(&c, &s, BitDepth::Eight, false) {
            Ok(g) => g,
            Err(err) => {
                assert_header_err(err, expected);
                continue;
            }
        };
        let err = crate::test_support::with_auto_backend!(backend => {
            super::super::block::tip::reconstruct_output(
                backend,
                &mut super::super::InterDecodeScratch::default(),
                splot_recon::FramePlaneSamples::default(),
                &s,
                &c,
                &empty_ref(),
                geom,
                base_off,
            )
        })
        .unwrap_err();
        assert_header_err(err, expected);
    }

    let mut mf_core = base_core;
    mf_core.inter.as_mut().unwrap().ref_frame_idx = [0].into_iter().collect();
    let mut mf_ref = empty_ref();
    mf_ref.ref_motion_fields =
        RefSlots::from_iter_checked([Some(super::super::MotionFieldHandle::pending_with_layout(
            super::super::MotionFieldLayout::new(16, 16, 16).unwrap(),
        ))])
        .unwrap();
    let geom = super::super::FrameDecodeGeometry::new(&mf_core, &base_seq, BitDepth::Eight, false)
        .unwrap();
    let err = crate::test_support::with_auto_backend!(backend => {
        super::super::block::tip::reconstruct_output(
            backend,
            &mut super::super::InterDecodeScratch::default(),
            splot_recon::FramePlaneSamples::default(),
            &base_seq,
            &mf_core,
            &mf_ref,
            geom,
            base_off,
        )
    })
    .unwrap_err();
    assert_ref_err(
        err,
        crate::DecodeReferenceStateError::MissingMotionFieldPublication,
    );
}

fn inspect_bru_refresh_fixture(
    bytes: &[u8],
    expected_frames: usize,
    src_index: usize,
    inactive_index: usize,
    next_motion_cell: Option<(usize, usize)>,
) {
    let frames =
        crate::pipeline::collect_frames_from_plan(bytes, &DecodeOptions::default(), 1, |f| {
            Ok((
                f.ccso_header.clone().unwrap(),
                f.motion_field.field().cloned(),
                f.segment_ids.product().cloned(),
                f.ready_frame()?,
            ))
        })
        .unwrap();
    assert_eq!(frames.len(), expected_frames);
    let (ref core_i, ref mf_i, ref seg_i, ref dec_i) = frames[inactive_index];
    let inter_i = core_i.inter.as_ref().unwrap();
    assert_eq!(
        (inter_i.use_bru, inter_i.bru_inactive),
        (Some(true), Some(true))
    );
    let bru_ref = usize::try_from(inter_i.bru_ref.unwrap()).unwrap();
    assert!(bru_ref > 0);
    let ref_slot = inter_i.ref_frame_idx[bru_ref];
    if next_motion_cell.is_some() {
        assert_ne!(usize::try_from(ref_slot).unwrap(), bru_ref);
    }
    assert_ne!(core_i.refresh_frame_flags.unwrap() & (1 << ref_slot), 0);
    assert_eq!(core_i.disable_cdf_update, Some(true));
    assert!(core_i.ccso_params.is_none() && core_i.lr_params.is_none());
    assert_eq!(
        mf_i.as_ref().unwrap().stored_cell(0, 0),
        Some([bru_ref as u8, 0, 0, bru_ref as u8, 0, 0])
    );
    assert!(seg_i.is_some());
    let assert_same_eq = |a: &PipelineDecodedFrame, b: &PipelineDecodedFrame, eq: bool| match (a, b)
    {
        (PipelineDecodedFrame::Eight(x), PipelineDecodedFrame::Eight(y)) => {
            assert_eq!(**x == **y, eq);
        }
        (PipelineDecodedFrame::Ten(x), PipelineDecodedFrame::Ten(y)) => {
            assert_eq!(**x == **y, eq);
        }
        _ => panic!("mismatched bit depths"),
    };
    assert_same_eq(&frames[src_index].3, dec_i, true);
    if let Some((row, col)) = next_motion_cell {
        let (ref core_n, ref mf_n, _, ref dec_n) = frames[inactive_index + 1];
        let inter_n = core_n.inter.as_ref().unwrap();
        let mf_n = mf_n.as_ref().unwrap();
        let cell = mf_n.stored_cell(row, col).unwrap();
        let inactive_hint = core_i.display_order_hint().unwrap();
        assert_ne!(
            core_i.display_order_hint(),
            frames[src_index].0.display_order_hint()
        );
        assert!([cell[0], cell[3]].iter().any(|&idx| {
            let idx = usize::from(idx);
            inter_n.ref_frame_idx.get(idx) == Some(&ref_slot)
                && mf_n.stored_ref_order_hint(idx) == Some(inactive_hint)
        }));
        assert_same_eq(dec_i, dec_n, false);
    }
}

#[test]
fn bru_inactive_refresh_recovery_and_incompatible_refs() {
    inspect_bru_refresh_fixture(BRU_INACTIVE_FIXTURE, 5, 2, 4, None);
    inspect_bru_refresh_fixture(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 8, 3, 5, Some((0, 8)));
    inspect_bru_refresh_fixture(BRU_INACTIVE_REFRESH_10BIT_FIXTURE, 8, 3, 5, Some((7, 8)));
    for fixture in [
        include_bytes!(
            "../../../../../../tests/conformance/vectors/valid/syn-bru-inactive-block-use-8bit.ivf"
        )
        .as_slice(),
        include_bytes!(
            "../../../../../../tests/conformance/vectors/valid/syn-bru-inactive-block-use-10bit.ivf"
        ),
    ] {
        inspect_bru_refresh_fixture(fixture, 8, 3, 5, Some((0, 0)));
    }

    let options = DecodeOptions::default();
    let truncated = repack_frame_obu(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 5, |p| {
        p[..p.len() - 1].to_vec()
    });
    assert_malformed(
        decode_frames_from_plan(&truncated, &options).unwrap_err(),
        "6.2.1",
        Some(5),
        None,
        None,
        None,
    );

    for flip_mask in [0x01u8, 0x08u8] {
        let bad_tail = repack_frame_obu(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 5, |p| {
            let mut c = p.to_vec();
            *c.last_mut().unwrap() ^= flip_mask;
            c
        });
        assert_malformed(
            decode_frames_from_plan(&bad_tail, &options).unwrap_err(),
            "5.19",
            Some(5),
            None,
            None,
            None,
        );

        for (threads, frame_delay) in [(1usize, 1usize), (2, 2), (4, 4)] {
            let settings = crate::DecoderSettings::default()
                .with_threads(crate::ThreadCount::from(threads))
                .with_frame_delay(crate::FrameDelay::from(frame_delay));
            let mut dec = crate::Decoder::new(settings).unwrap();
            let poll_bad = |dec: &mut crate::Decoder| loop {
                match dec.get_picture() {
                    Ok(Some(_)) => {}
                    Ok(None) => return false,
                    Err(DecodeError::MalformedSource { issue }) => {
                        assert_eq!(issue.spec_section(), Some("5.19"));
                        return true;
                    }
                    Err(other) => panic!("unexpected error: {other}"),
                }
            };
            let mut reader = splot_core::stream_reader::TemporalUnitReader::new(&bad_tail[..]);
            let mut saw_malformed = false;
            'feed: while let Some(unit) = reader.next_unit().unwrap() {
                let splot_core::stream_reader::StreamUnit::IvfFrame { payload, .. } = unit else {
                    continue;
                };
                if payload.is_empty() {
                    continue;
                }
                loop {
                    match dec.send_data(payload, crate::DataProps::default()) {
                        Ok(crate::SendStatus::Accepted) => {
                            saw_malformed = poll_bad(&mut dec);
                            if saw_malformed {
                                break 'feed;
                            }
                            break;
                        }
                        Ok(crate::SendStatus::Full) => {
                            if poll_bad(&mut dec) {
                                saw_malformed = true;
                                break 'feed;
                            }
                            std::thread::yield_now();
                        }
                        Err(DecodeError::MalformedSource { issue }) => {
                            assert_eq!(issue.spec_section(), Some("5.19"));
                            saw_malformed = true;
                            break 'feed;
                        }
                        Err(other) => panic!("unexpected send error: {other}"),
                    }
                }
            }
            if !saw_malformed {
                dec.drain();
                saw_malformed = poll_bad(&mut dec);
            }
            assert!(saw_malformed);
            dec.flush();
            let mut ok_reader = splot_core::stream_reader::TemporalUnitReader::new(
                BRU_INACTIVE_REFRESH_8BIT_FIXTURE,
            );
            let mut recovered = 0usize;
            while let Some(unit) = ok_reader.next_unit().unwrap() {
                let splot_core::stream_reader::StreamUnit::IvfFrame { payload, .. } = unit else {
                    continue;
                };
                if payload.is_empty() {
                    continue;
                }
                while dec.send_data(payload, crate::DataProps::default()).unwrap()
                    == crate::SendStatus::Full
                {
                    while dec.get_picture().unwrap().is_some() {
                        recovered += 1;
                    }
                    std::thread::yield_now();
                }
                while dec.get_picture().unwrap().is_some() {
                    recovered += 1;
                }
            }
            dec.drain();
            while dec.get_picture().unwrap().is_some() {
                recovered += 1;
            }
            assert_eq!(recovered, 8);
        }
    }

    let parsed = parse_ivf_fixture(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, "bru refresh");
    let frame5_obu = parsed.frames[5]
        .obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::RegularTileGroup)
        .copied()
        .unwrap();
    let frame5_cand = plan_fixture(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, &options)
        .frame_candidates_all()
        .nth(5)
        .unwrap()
        .clone();
    let (mut sequence, _) = fixture_sequence_and_key_core(BRU_INACTIVE_REFRESH_8BIT_FIXTURE);
    let mut reference = super::super::InterReferenceState::<u8>::with_slot_count(8).unwrap();
    reference.header_state = ReferenceHeaderState::empty(8);
    for (slot, (oh, is_inter)) in [(0, false), (2, true), (3, true), (4, true)]
        .into_iter()
        .enumerate()
    {
        let mut facts = RefSlotFacts::minimal(128, 64, oh);
        facts.base_q_idx = 220;
        facts.num_total_refs = 4;
        facts.frame_type = if is_inter {
            FrameType::Inter
        } else {
            FrameType::Key
        };
        reference.header_state.slots[slot] = RefSlotState::Valid(facts);
        reference.header_state.counters[slot] = oh;
    }
    let intact = super::super::parse_inter_frame_core(
        frame5_obu,
        &sequence,
        &reference,
        true,
        None,
        Some(5),
    )
    .unwrap();
    assert_eq!(intact.status, FrameHeaderParseStatus::InterHeaderComplete);
    assert_eq!(
        intact.inter.as_ref().and_then(|i| i.bru_inactive),
        Some(true)
    );

    let mut obs_r = BitReader::new(frame5_obu.payload, ByteOffset::new(0));
    assert_eq!(obs_r.read_bit().unwrap(), 1);
    let mut obs = OrderHintObserver { start: None };
    let obs_in = splot_core::headers::frame::FrameHeaderParseInput {
        obu_type: frame5_obu.header.obu_type,
        obu_mlayer_id: frame5_obu.header.embedded_layer_id,
        obu_tlayer_id: frame5_obu.header.temporal_layer_id,
        first_picture_in_tu: true,
        active_sequence: Some(&sequence),
        mfh_record: None,
        reference_state: Some(&reference.header_state),
    };
    splot_core::headers::frame::parse_frame_header_core_observed(&mut obs_r, &obs_in, &mut obs)
        .unwrap();
    let oh_bit = 1 + obs.start.unwrap();
    let hdr_bits = 1 + intact.consumed_bits;
    let extra = u8::try_from((8 - (hdr_bits % 8)) % 8).unwrap();
    sequence.inter.as_mut().unwrap().order_hint_bits += extra;
    let mut r = BitReader::new(frame5_obu.payload, ByteOffset::new(0));
    let mut w = BitWriter::new();
    for _ in 0..oh_bit {
        w.write_bit(r.read_bit().unwrap()).unwrap();
    }
    w.write_bits(0, u32::from(extra)).unwrap();
    for _ in oh_bit..hdr_bits {
        w.write_bit(r.read_bit().unwrap()).unwrap();
    }
    let zt_bytes = w.into_bytes();
    let mut zt_obu = frame5_obu;
    zt_obu.payload = &zt_bytes;
    zt_obu.size = u32::from(zt_obu.header.header_size_bytes) + zt_bytes.len() as u32;
    assert_malformed(
        super::super::parse_inter_frame_core(zt_obu, &sequence, &reference, true, None, Some(5))
            .unwrap_err(),
        "5.19",
        None,
        None,
        None,
        None,
    );

    let bru_slot = super::super::bru_ref_slot(&intact).unwrap() as usize;
    assert_eq!(bru_slot, 1);
    super::super::validate_and_resolve_inter_frame_core(
        &mut intact.clone(),
        &sequence,
        &reference,
        frame5_obu.offset,
        Some(5),
    )
    .unwrap();

    reference.header_state.slots[bru_slot]
        .facts_mut()
        .unwrap()
        .width = 64;
    assert_malformed(
        super::super::validate_and_resolve_inter_frame_core(
            &mut intact.clone(),
            &sequence,
            &reference,
            frame5_obu.offset,
            Some(5),
        )
        .unwrap_err(),
        "6.17.2",
        None,
        None,
        None,
        None,
    );
    reference.header_state.slots[bru_slot]
        .facts_mut()
        .unwrap()
        .width = 128;

    for mutate in [
        (|c: &mut FrameHeaderCore| c.immediate_output_frame = Some(false))
            as fn(&mut FrameHeaderCore),
        |c| c.refresh_frame_flags = Some(0),
    ] {
        let mut bad = intact.clone();
        mutate(&mut bad);
        let err = super::super::validate_and_resolve_inter_frame_core(
            &mut bad,
            &sequence,
            &reference,
            frame5_obu.offset,
            Some(5),
        )
        .unwrap_err();
        assert!(matches!(err, DecodeError::MalformedSource { .. }));
    }

    let mut products = super::super::FrameProductWriters::fresh().unwrap();
    let err = crate::test_support::with_auto_backend!(backend => {
        super::super::decode_bridge_frame(
            backend,
            &frame5_cand,
            frame5_obu,
            std::sync::Arc::new(intact),
            &sequence,
            &options,
            &reference,
            BitDepth::Eight,
            &mut products,
        )
    })
    .err()
    .unwrap();
    assert_ref_err(
        err,
        crate::DecodeReferenceStateError::MissingFrame { slot: bru_slot },
    );
}

#[test]
fn bru_lr_vectors_and_corrupt_payloads() {
    use crate::bitstream::tile_payload::{BRU_ACTIVE, LrUnitRestorationType as Lr};
    let fixtures: [(&str, &[u8], Lr, Option<bool>); 6] = [
        (
            "syn-bru-lr-stripe-wienerns-8bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-stripe-wienerns-8bit.ivf"
            ),
            Lr::WienerNonsep,
            None,
        ),
        (
            "syn-bru-lr-stripe-wienerns-10bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-stripe-wienerns-10bit.ivf"
            ),
            Lr::WienerNonsep,
            None,
        ),
        (
            "syn-bru-lr-stripe-pcwiener-8bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-stripe-pcwiener-8bit.ivf"
            ),
            Lr::PcWiener,
            None,
        ),
        (
            "syn-bru-lr-stripe-pcwiener-10bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-stripe-pcwiener-10bit.ivf"
            ),
            Lr::PcWiener,
            None,
        ),
        (
            "syn-bru-lr-multitile-cross-8bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-multitile-cross-8bit.ivf"
            ),
            Lr::PcWiener,
            Some(false),
        ),
        (
            "syn-bru-lr-multitile-isolated-8bit",
            include_bytes!(
                "../../../../../../tests/conformance/vectors/valid/syn-bru-lr-multitile-isolated-8bit.ivf"
            ),
            Lr::PcWiener,
            Some(true),
        ),
    ];
    for (name, bytes, expected_unit, expected_isolated) in fixtures {
        let (frames, audits) =
            crate::pipeline::collect_bru_lr_audit(bytes, &DecodeOptions::default()).unwrap();
        assert_eq!((frames.len(), audits.len()), (6, 6), "{name}");
        let mut bru_lr_indices = Vec::new();
        let mut shifted_gates = 0;
        for (idx, audit) in audits.iter().enumerate() {
            if let Some(isolated) = expected_isolated {
                assert_eq!(
                    audit.disable_loopfilters_across_tiles, isolated,
                    "{name} f{idx}"
                );
            }
            if !audit.use_bru {
                continue;
            }
            assert!(!audit.bru_inactive);
            let active = audit
                .superblock_modes
                .iter()
                .filter(|(_, _, m)| *m == Some(BRU_ACTIVE))
                .count();
            let inactive = audit
                .superblock_modes
                .iter()
                .filter(|(_, _, m)| m.is_some() && *m != Some(BRU_ACTIVE))
                .count();
            assert!(active > 0 && inactive > 0);
            if !audit.lr_uses_lr {
                continue;
            }
            let expected_fr = match expected_unit {
                Lr::WienerNonsep => FrameRestorationType::WienerNonsep,
                Lr::PcWiener => FrameRestorationType::PcWiener,
                Lr::None => FrameRestorationType::None,
            };
            assert!(
                audit.plane_restoration_types.contains(&expected_fr)
                    || audit
                        .plane_restoration_types
                        .contains(&FrameRestorationType::Switchable)
            );
            if !audit
                .pre_bru_blocks
                .iter()
                .any(|b| b.restoration_type == expected_unit)
            {
                continue;
            }
            bru_lr_indices.push(idx);
            for &(row, col, mode) in &audit.superblock_modes {
                let Some(next_mode) = mode.filter(|_| row >= 16) else {
                    continue;
                };
                let prev_mode = audit
                    .superblock_modes
                    .iter()
                    .find(|&&(pr, pc, _)| pr == row - 16 && pc == col)
                    .and_then(|&(_, _, m)| m)
                    .unwrap();
                if (prev_mode == BRU_ACTIVE) == (next_mode == BRU_ACTIVE) {
                    continue;
                }
                for plane in 0..3 {
                    let shift = usize::from(plane != 0);
                    let (x, y) = ((col * 4) >> shift, (row * 4 - 8) >> shift);
                    let covers = |b: &crate::bitstream::tile_payload::WienerNsLrSourceBlock| {
                        b.plane == plane
                            && b.restoration_type == expected_unit
                            && b.tile_mi_row_end > row
                            && (b.x..b.x + b.width).contains(&x)
                            && (b.y..b.y + b.height).contains(&y)
                    };
                    if audit.pre_bru_blocks.iter().any(covers) {
                        assert_eq!(
                            audit.post_bru_blocks.iter().any(covers),
                            next_mode == BRU_ACTIVE
                        );
                        shifted_gates += 1;
                    }
                }
            }
        }
        assert!(!bru_lr_indices.is_empty() && shifted_gates > 0 && bru_lr_indices.contains(&3));
        assert_eq!(frames[3].header.refresh_frame_flags, Some(0x02));
        let col = match name {
            "syn-bru-lr-stripe-wienerns-8bit" => 8,
            "syn-bru-lr-multitile-cross-8bit" | "syn-bru-lr-multitile-isolated-8bit" => 16,
            _ => 0,
        };
        let cm = audits[4]
            .superblock_modes
            .iter()
            .find(|&&(r, c, _)| r == 0 && c == col / 16 * 16)
            .and_then(|&(_, _, m)| m);
        assert_eq!(cm, Some(BRU_ACTIVE));
        let refs = &frames[4].header.inter.as_ref().unwrap().ref_frame_idx;
        let cell = frames[4]
            .motion_field
            .as_ref()
            .unwrap()
            .stored_cell(0, col / 2)
            .unwrap();
        assert!(
            [cell[0], cell[3]]
                .iter()
                .any(|&i| refs.get(usize::from(i)) == Some(&1))
        );
    }
    let cross =
        crate::pipeline::decode_frames_from_plan(fixtures[4].1, &DecodeOptions::default()).unwrap();
    let iso =
        crate::pipeline::decode_frames_from_plan(fixtures[5].1, &DecodeOptions::default()).unwrap();
    match (&cross[3], &iso[3]) {
        (PipelineDecodedFrame::Eight(a), PipelineDecodedFrame::Eight(b)) => assert_ne!(&**a, &**b),
        _ => panic!("expected 8-bit frames"),
    }
    for fixture in [fixtures[0].1, fixtures[2].1] {
        assert_truncated_bru_payload(fixture, "BRU+LR");
        assert_corrupt_bru_payload(fixture, "BRU+LR");
    }
}
