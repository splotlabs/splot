// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::super as inter;
use super::*;
use crate::DecodeReferenceStateError as RefErr;
use crate::DecodeSourceIssueKind::FrameHeaderConformanceError as FhErr;
use crate::bitstream::tile_payload::{
    BRU_ACTIVE, LrUnitRestorationType as Lr, WienerNsLrSourceBlock,
};
use crate::pipeline::inflight::RefFrameSlot;
use crate::reference::buffer::RefSlots;
use DecodeHeaderStateError as HdrErr;
use FrameHeaderParseStatus as Status;
use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    CcsoOffsets, CcsoPlaneParams, FrameHeaderParseInput, FrameRestorationType, FrameSize,
    FrameType, MvPrecision, RefSlotFacts, RefSlotState, ReferenceHeaderState, SefTrailingBits,
    parse_frame_header_core_observed,
};
use splot_core::stream_reader::{StreamUnit, TemporalUnitReader};
use splot_core::syntax::{
    ScopeKind, SyntaxErrorRef, SyntaxFieldAbsent, SyntaxFieldRead, SyntaxObserver,
};
use splot_core::types::ObuType;
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_recon::CurrentFrameSurface;
use std::sync::Arc;

macro_rules! vec_bytes {
    ($($f:literal),+) => {
        include_bytes!(concat!("../../../../../../tests/conformance/vectors/valid/", $($f),+)).as_slice()
    };
}

const BRIDGE_CELU_FIXTURE: &[u8] = vec_bytes!("syn-bridge-celu-64x64.ivf");
const BRU_INACTIVE_FIXTURE: &[u8] = vec_bytes!("syn-bru-inactive-frame-128x64-q220.ivf");
const BRU_INACTIVE_REFRESH_8BIT_FIXTURE: &[u8] = vec_bytes!("syn-bru-inactive-refresh-8bit.ivf");
const BRU_INACTIVE_REFRESH_10BIT_FIXTURE: &[u8] = vec_bytes!("syn-bru-inactive-refresh-10bit.ivf");

type SeqCoreCase = (fn(&mut SequenceHeader, &mut FrameHeaderCore), HdrErr);
type CoreCase = (fn(&mut FrameHeaderCore), HdrErr);

struct OrderHintObserver(Option<u64>);
impl SyntaxObserver for OrderHintObserver {
    fn enter_scope(&mut self, _: ScopeKind) {}
    fn exit_scope(&mut self) {}
    fn on_field_read(&mut self, f: SyntaxFieldRead) {
        if f.name == "order_hint_lsb" {
            self.0 = Some(f.span.start_bit);
        }
    }
    fn on_field_absent(&mut self, _: SyntaxFieldAbsent) {}
    fn on_error(&mut self, _: SyntaxErrorRef<'_>) {}
}

fn assert_header_err(err: &DecodeError, expected: &HdrErr) {
    assert!(
        matches!(err, DecodeError::HeaderState { source } if source == expected),
        "got {err}"
    );
    assert!(crate::DecodeDiagnosticReport::from_decode_error(err).is_none());
}

fn assert_ref_err(err: &DecodeError, expected: &RefErr) {
    assert!(
        matches!(err, DecodeError::ReferenceState { source } if source == expected),
        "got {err}"
    );
}

fn assert_unsupported(err: &DecodeError, reason: &str, spec: &str) {
    let DecodeError::UnsupportedFeature { unsupported } = err else {
        panic!("expected unsupported feature, got {err}");
    };
    assert_eq!(
        (unsupported.reason(), unsupported.spec_section()),
        (reason, spec)
    );
}

fn assert_malformed(
    err: &DecodeError,
    spec: &str,
    fi: Option<usize>,
    kind: Option<crate::DecodeSourceIssueKind>,
    offset: Option<ByteOffset>,
    msg: Option<&str>,
) {
    let DecodeError::MalformedSource { issue } = err else {
        panic!("expected MalformedSource, got {err}");
    };
    assert_eq!(issue.spec_section(), Some(spec));
    assert!(fi.is_none_or(|v| issue.frame_index() == Some(v)));
    assert!(kind.is_none_or(|k| issue.kind() == k));
    assert!(offset.is_none_or(|o| issue.offset() == Some(o)));
    if let Some(sub) = msg {
        assert!(
            issue.message().contains(sub),
            "expected {sub:?} in {:?}",
            issue.message()
        );
    }
    let report = crate::DecodeDiagnosticReport::from_decode_error(err).expect("reportable");
    assert_eq!(report.diagnostic.rule_id, crate::MALFORMED_SOURCE_RULE_ID);
}

fn malformed_spec(err: &DecodeError, spec: &str, fi: Option<usize>) {
    assert_malformed(err, spec, fi, None, None, None);
}

fn malformed_fh(
    err: &DecodeError,
    spec: &str,
    fi: Option<usize>,
    off: Option<ByteOffset>,
    msg: &str,
) {
    assert_malformed(err, spec, fi, Some(FhErr), off, Some(msg));
}

fn two_frame_core() -> (SequenceHeader, FrameHeaderCore, ByteOffset) {
    parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap()
}

fn env_with_payload<'a>(mut env: ObuEnvelope<'a>, payload: &'a [u8]) -> ObuEnvelope<'a> {
    env.payload = payload;
    env.size = u32::from(env.header.header_size_bytes) + payload.len() as u32;
    env
}

fn empty_ref() -> inter::InterReferenceState<u8> {
    inter::InterReferenceState::<u8>::empty().expect("reference state")
}

fn ref_state_slots(n: usize) -> inter::InterReferenceState<u8> {
    let mut r = empty_ref();
    r.header_state = ReferenceHeaderState::empty(n);
    r
}

fn ref_with_ohs(ohs: &[u32]) -> inter::InterReferenceState<u8> {
    let mut r = ref_state_slots(ohs.len());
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
    let (_, mut core, offset) = two_frame_core();
    (core.status, core.obu_type, core.frame_is_intra) = (
        Status::InterHeaderComplete,
        ObuType::RegularTip,
        Some(false),
    );
    core.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsOutput);
    (core, offset)
}

fn sef_bytes(bits: &[(u32, u32)]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_uvlc(0).unwrap();
    w.write_uvlc(0).unwrap();
    for &(val, count) in bits {
        if count != 0 {
            w.write_bits(val, count).unwrap();
        }
    }
    w.into_bytes()
}

fn copy_bits(r: &mut BitReader<'_>, w: &mut BitWriter, count: u64) {
    for _ in 0..count {
        w.write_bit(r.read_bit().unwrap()).unwrap();
    }
}

type TipMut = (fn(&mut FrameHeaderCore), &'static str, usize);

fn first_obu_matching<'a>(
    bytes: &'a [u8],
    name: &str,
    pred: impl Fn(ObuType) -> bool,
) -> (usize, ObuEnvelope<'a>) {
    parse_ivf_fixture(bytes, name)
        .frames
        .iter()
        .enumerate()
        .find_map(|(i, f)| {
            f.obus
                .iter()
                .find(|e| pred(e.header.obu_type))
                .copied()
                .map(|e| (i, e))
        })
        .expect("matching OBU")
}

fn frame_tg_obu<'a>(bytes: &'a [u8], name: &str, fi: usize) -> ObuEnvelope<'a> {
    parse_ivf_fixture(bytes, name).frames[fi]
        .obus
        .iter()
        .find(|e| e.header.obu_type == ObuType::RegularTileGroup)
        .copied()
        .unwrap()
}

fn repack_matching_obu(
    bytes: &[u8],
    name: &str,
    mut matches: impl FnMut(usize, ObuType) -> bool,
    mutate: impl FnOnce(&[u8]) -> Vec<u8>,
) -> (Vec<u8>, usize) {
    let parsed = parse_ivf_fixture(bytes, name);
    let mut header = parsed.header.unwrap();
    header.frame_count = u32::try_from(parsed.frames.len()).unwrap();
    let mut out = Vec::new();
    write_repacked_ivf_header(&mut out, &header);
    let (mut mutate, mut replaced) = (Some(mutate), None);
    for (fi, frame) in parsed.frames.iter().enumerate() {
        let mut w = BitWriter::new();
        for env in &frame.obus {
            let owned;
            let p = if replaced.is_none() && matches(fi, env.header.obu_type) {
                replaced = Some(fi);
                owned = mutate.take().unwrap()(env.payload);
                owned.as_slice()
            } else {
                env.payload
            };
            write_annexb_obu(&mut w, &env.header, p).unwrap();
        }
        write_repacked_ivf_frame(&mut out, frame.frame.pts, &w.into_bytes());
    }
    (out, replaced.expect("matching OBU"))
}

pub(super) fn repack_frame_obu(
    bytes: &[u8],
    target_frame_index: usize,
    mutate_payload: impl FnOnce(&[u8]) -> Vec<u8>,
) -> Vec<u8> {
    repack_matching_obu(
        bytes,
        "bru inactive",
        |fi, ty| fi == target_frame_index && ty == ObuType::RegularTileGroup,
        mutate_payload,
    )
    .0
}

pub(super) fn assert_truncated_bru_payload(fixture: &[u8], kind: &str) {
    let truncated = repack_frame_obu(fixture, 3, |p| p[..p.len() / 2].to_vec());
    let err = decode_frames_from_plan(&truncated, &DecodeOptions::default())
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
        decode_frames_from_plan(&flipped, &DecodeOptions::default()).is_err(),
        "corrupted {kind} tile payload must fail closed"
    );
}

fn run_tip_output(
    seq: &SequenceHeader,
    core: &FrameHeaderCore,
    reference: &inter::InterReferenceState<u8>,
    geom: inter::FrameDecodeGeometry,
    offset: ByteOffset,
) -> Result<()> {
    crate::test_support::with_auto_backend!(backend => {
        inter::block::tip::reconstruct_output(
            backend, &mut inter::InterDecodeScratch::default(), splot_recon::FramePlaneSamples::default(),
            seq, core, reference, geom, offset,
        )
    })
    .map(|_| ())
}

fn frames_equal(a: &PipelineDecodedFrame, b: &PipelineDecodedFrame) -> bool {
    match (a, b) {
        (PipelineDecodedFrame::Eight(x), PipelineDecodedFrame::Eight(y)) => **x == **y,
        (PipelineDecodedFrame::Ten(x), PipelineDecodedFrame::Ten(y)) => **x == **y,
        _ => panic!("mismatched bit depths"),
    }
}

fn expect_519_err(err: &DecodeError, expect_519: bool) {
    let DecodeError::MalformedSource { issue } = err else {
        panic!("unexpected error: {err}");
    };
    assert!(
        expect_519 && issue.spec_section() == Some("5.19"),
        "unexpected malformed: {err}"
    );
}

fn feed_ivf_stream(dec: &mut crate::Decoder, bytes: &[u8], expect_519: bool) -> (usize, bool) {
    let poll = |dec: &mut crate::Decoder, count: &mut usize| loop {
        match dec.get_picture() {
            Ok(Some(_)) => *count += 1,
            Ok(None) => return false,
            Err(err) => {
                expect_519_err(&err, expect_519);
                return true;
            }
        }
    };
    let (mut count, mut saw_err) = (0usize, false);
    let mut reader = TemporalUnitReader::new(bytes);
    'feed: while let Some(unit) = reader.next_unit().unwrap() {
        let StreamUnit::IvfFrame { payload, .. } = unit else {
            continue;
        };
        if payload.is_empty() {
            continue;
        }
        loop {
            match dec.send_data(payload, crate::DataProps::default()) {
                Ok(status) => {
                    if poll(dec, &mut count) {
                        saw_err = true;
                        break 'feed;
                    }
                    if status == crate::SendStatus::Accepted {
                        break;
                    }
                    std::thread::yield_now();
                }
                Err(err) => {
                    expect_519_err(&err, expect_519);
                    saw_err = true;
                    break 'feed;
                }
            }
        }
    }
    if !saw_err {
        dec.drain();
        saw_err = poll(dec, &mut count);
    }
    (count, saw_err)
}

fn sb_mode(modes: &[(usize, usize, Option<u8>)], row: usize, col: usize) -> Option<u8> {
    modes
        .iter()
        .find(|&&(r, c, _)| r == row && c == col)
        .and_then(|&(_, _, m)| m)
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
    let cases: [CoreCase; 10] = [
        (
            |c| c.status = Status::ActivationFieldsOnly,
            HdrErr::IncompleteInterFrame,
        ),
        (|c| c.inter = None, HdrErr::MissingInterControlRegion),
        (|c| c.inter_tail = None, HdrErr::MissingInterTail),
        (
            |c| c.inter.as_mut().unwrap().interpolation_filter = None,
            HdrErr::MissingInterpolationFilter,
        ),
        (
            |c| c.inter.as_mut().unwrap().mv_precision = None,
            HdrErr::MissingInterMotionVectorPrecision,
        ),
        (
            |c| c.inter.as_mut().unwrap().max_drl_bits_minus_1 = None,
            HdrErr::IncompleteInterFrameTools,
        ),
        (|c| c.order_hint = None, HdrErr::MissingDisplayOrderHint),
        (|c| c.frame_size = None, HdrErr::MissingFrameSize),
        (
            |c| c.frame_size = Some(FrameSize::new(0, 64)),
            HdrErr::ZeroFrameSize,
        ),
        (
            |c| c.frame_size = Some(FrameSize::new(64, 0)),
            HdrErr::ZeroFrameSize,
        ),
    ];
    for (mutate, expected) in cases {
        assert_header_err(
            &decode_inter_frame_after_core_mutation(TWO_FRAME_INTER_FIXTURE, mutate).unwrap_err(),
            &expected,
        );
    }
}

#[test]
fn truncated_inter_header_regions_are_malformed_source_diagnostics() {
    let (_, mut core, offset) = two_frame_core();
    for status in [
        Status::StoppedInsideInterControl,
        Status::StoppedInsideFilterParams,
        Status::StoppedInsideIntraTail,
    ] {
        core.status = status;
        malformed_spec(
            &inter::validate_inter_frame_parse(&core, offset, Some(3)).unwrap_err(),
            "6.2.1",
            Some(3),
        );
    }
}

#[test]
fn complete_intra_only_tile_group_is_admitted_for_regular_and_leading_carriers() {
    for obu_type in [ObuType::RegularTileGroup, ObuType::LeadingTileGroup] {
        let (_, mut core) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
        (core.obu_type, core.frame_type, core.frame_is_intra) =
            (obu_type, Some(FrameType::IntraOnly), Some(true));
        inter::validate_inter_frame_parse(&core, ByteOffset::new(74), Some(4)).unwrap();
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
        (core.obu_type, core.frame_type, core.frame_is_intra) = (
            ObuType::RegularTileGroup,
            Some(FrameType::IntraOnly),
            Some(true),
        );
        mutate(&mut core);
        assert_header_err(
            &inter::validate_inter_frame_parse(&core, ByteOffset::new(74), Some(4)).unwrap_err(),
            &HdrErr::InvalidIntraOnlyTileGroupState,
        );
    }
}

#[test]
fn intra_only_tile_group_never_enters_split_inter_walk() {
    let (_, mut core, _) = two_frame_core();
    assert!(inter::splittable_inter_frame(
        ObuType::RegularTileGroup,
        &core
    ));
    (core.status, core.frame_type, core.frame_is_intra) = (
        Status::IntraHeaderComplete,
        Some(FrameType::IntraOnly),
        Some(true),
    );
    assert!(!inter::splittable_inter_frame(
        ObuType::RegularTileGroup,
        &core
    ));
}

#[test]
fn geometry_tool_bridge_and_residual_state_validation() {
    let (sequence, mut core, offset) = two_frame_core();
    core.frame_size = Some(FrameSize::new(51, 51));
    let geom = inter::FrameDecodeGeometry::new(&core, &sequence, BitDepth::Eight, false).unwrap();
    assert_eq!(
        (
            geom.mi_dimensions(),
            (
                geom.motion_layout().width8(),
                geom.motion_layout().height8()
            ),
            geom.info().coded_luma_size().width(),
            geom.info().storage_luma_size().width(),
            geom.info().visible_luma_rect().width(),
        ),
        ((14, 14), (7, 7), 51, 56, 51)
    );

    let geom_cases: [SeqCoreCase; 3] = [
        (|_, c| c.frame_size = None, HdrErr::MissingFrameSize),
        (
            |_, c| c.frame_size = Some(FrameSize::new(0, 51)),
            HdrErr::ZeroFrameSize,
        ),
        (|s, _| s.partition = None, HdrErr::IncompleteInterFrameTools),
    ];
    for (mutate, expected) in geom_cases {
        let (mut s, mut c) = (sequence.clone(), core.clone());
        mutate(&mut s, &mut c);
        assert_header_err(
            &inter::FrameDecodeGeometry::new(&c, &s, BitDepth::Eight, false)
                .err()
                .unwrap(),
            &expected,
        );
    }

    let tool_cases: [fn(&mut SequenceHeader, &mut FrameHeaderCore); 2] = [
        |_, c| c.inter.as_mut().unwrap().opfl_refine_type = None,
        |s, _| s.inter = None,
    ];
    for mutate in tool_cases {
        let (mut s, mut c, _) = two_frame_core();
        mutate(&mut s, &mut c);
        assert_header_err(
            &inter::validate_inter_frame_core(&c, &s).unwrap_err(),
            &HdrErr::IncompleteInterFrameTools,
        );
    }

    let mut c_cov = core;
    c_cov.status = Status::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    assert_unsupported(
        &inter::validate_inter_frame_parse(&c_cov, offset, Some(4)).unwrap_err(),
        "AV2-5.18.7-SEGMENTATION-TILING",
        "5.18.2",
    );

    let (_, bridge, _) = parse_inter_core_for_validation(BRIDGE_CELU_FIXTURE).unwrap();
    assert_eq!(bridge.obu_type, ObuType::BridgeFrame);
    inter::validate_bridge_frame_core(&bridge).unwrap();
    let bridge_cases: [CoreCase; 12] = [
        (
            |c| c.status = Status::ActivationFieldsOnly,
            HdrErr::IncompleteInterFrame,
        ),
        (|c| c.frame_is_intra = None, HdrErr::IncompleteInterFrame),
        (
            |c| c.show_existing_frame = Some(true),
            HdrErr::IncompleteInterFrame,
        ),
        (|c| c.order_hint = None, HdrErr::MissingDisplayOrderHint),
        (|c| c.frame_size = None, HdrErr::MissingFrameSize),
        (
            |c| c.frame_size = Some(FrameSize::new(0, 64)),
            HdrErr::ZeroFrameSize,
        ),
        (|c| c.tile_info = None, HdrErr::IncompleteInterFrameTools),
        (
            |c| c.quantization_params = None,
            HdrErr::IncompleteInterFrameTools,
        ),
        (
            |c| c.bridge_film_grain = None,
            HdrErr::IncompleteInterFrameTools,
        ),
        (|c| c.inter = None, HdrErr::MissingInterControlRegion),
        (
            |c| c.bridge_frame_ref_idx = None,
            HdrErr::InvalidInterReferenceMap,
        ),
        (
            |c| c.inter.as_mut().unwrap().num_total_refs = Some(2),
            HdrErr::InvalidInterReferenceMap,
        ),
    ];
    for (mutate, expected) in bridge_cases {
        let mut m = bridge.clone();
        mutate(&mut m);
        assert_header_err(
            &inter::validate_bridge_frame_core(&m).unwrap_err(),
            &expected,
        );
    }

    let mut u_cctx = all_zero_inter_coeff_block();
    u_cctx.cctx_type = Some(1);
    let blk = |plane, x, tx_size, cctx_pair_delta, coeffs| inter::InterResidualBlock {
        plane,
        x,
        y: 0,
        tx_size,
        cctx_pair_delta,
        coeffs,
    };
    let z = all_zero_inter_coeff_block;
    let empty_rev = {
        let (s, e) = (1, 0);
        s..e
    };
    let residual_cases: [(usize, std::ops::Range<u32>, Vec<_>, u32, HdrErr); 5] = [
        (
            16,
            0..2,
            vec![
                blk(PlaneId::U, 0, 0, 1, u_cctx.clone()),
                blk(PlaneId::V, 4, 0, -1, z()),
            ],
            100,
            HdrErr::MissingInterResidualCctxPair,
        ),
        (
            4,
            1..2,
            vec![],
            0,
            HdrErr::InvalidInterResidualReconstruction,
        ),
        (
            4,
            empty_rev,
            vec![],
            0,
            HdrErr::InvalidInterResidualReconstruction,
        ),
        (
            4,
            0..1,
            vec![blk(PlaneId::Y, 0, u8::MAX, 0, z())],
            0,
            HdrErr::InvalidInterResidualReconstruction,
        ),
        (
            16,
            0..2,
            vec![
                blk(PlaneId::U, 0, u8::MAX, 1, u_cctx),
                blk(PlaneId::V, 0, u8::MAX, -1, z()),
            ],
            0,
            HdrErr::InvalidInterResidualReconstruction,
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
            inter::add_inter_residual_to_workspace(
                backend, &mut CurrentFrameSurface::Frame(&mut ws), &inter::InterResidual { block_range },
                &blocks, &[], base_q, false, false, BitDepth::Eight,
            )
        })
        .unwrap_err();
        assert_header_err(&err, &expected);
    }
}

#[test]
fn reference_slots_cdfs_ccso_and_ras_validation() {
    let mut reference = empty_ref();
    for (slot, exp) in [
        (0, RefErr::MissingFrame { slot: 0 }),
        (
            1,
            RefErr::SlotOutOfRange {
                slot: 1,
                slot_count: 1,
            },
        ),
    ] {
        assert_ref_err(
            &inter::hold_reference_slot(&reference, slot).err().unwrap(),
            &exp,
        );
    }

    let frame = crate::test_support::decoded_frame(4, 4);
    let slot0 = splot_recon::ReferenceSlot::new(0).unwrap();
    let (slot, writer) = RefFrameSlot::pending(frame.info()).unwrap();
    reference.put(slot0, slot).unwrap();
    assert_ref_err(
        &inter::hold_reference_slot(&reference, 0).err().unwrap(),
        &RefErr::ReferenceSamplesUnavailable { slot: 0 },
    );

    let (slot2, writer2) = RefFrameSlot::pending(frame.info()).unwrap();
    let progress = slot2.progress().unwrap();
    progress.begin(&[(0, 4)]).unwrap();
    progress.publish(0);
    reference.put(slot0, slot2).unwrap();
    let (r0, r1) = inter::hold_reference_pair(&reference, 0, None).unwrap();
    let info = frame.info();
    let scalings =
        inter::mv_scaling::PlaneScaling::of_reference_planes(info, info.coded_luma_size());
    let held = inter::HeldInterBlockReferences {
        reference0: r0.samples(&scalings),
        reference1: r1.unwrap_or(r0).samples(&scalings),
        compound: false,
    };
    drop((writer, writer2));
    assert!(
        reference
            .slot(0)
            .and_then(RefFrameSlot::hold_samples)
            .is_none()
    );
    assert_eq!(held.reference0_samples().info(), info);

    let failed = inter::FrameCdfHandle::pending();
    failed.fail();
    reference.ref_frame_cdfs = RefSlots::from_iter_checked([Some(failed)]).unwrap();
    reference.ref_ccso_headers = RefSlots::from_iter_checked([None]).unwrap();
    for s in [0, 1] {
        assert_ref_err(
            &reference.cdfs_for_slot(s).unwrap_err(),
            &RefErr::MissingCdfContext { slot: s as usize },
        );
        assert_ref_err(
            &reference.ccso_params_for_slot(s).unwrap_err(),
            &RefErr::MissingCcsoParams { slot: s as usize },
        );
    }

    let (sequence, mut core, offset) = two_frame_core();
    let ic = core.inter.as_mut().unwrap();
    (ic.num_total_refs, ic.ref_frame_idx) = (Some(1), [0].into_iter().collect());
    let saved_ccso = core.ccso_params.clone().unwrap();
    let reuse_plane = ccso_reuse_plane();
    core.ccso_params
        .as_mut()
        .unwrap()
        .planes
        .push(reuse_plane)
        .unwrap();
    let mut disabled_ccso = saved_ccso.clone();
    let mut dp = reuse_plane;
    (dp.ccso_planes, dp.reuse_ccso, dp.ccso_ref_idx) = (false, false, None);
    disabled_ccso.planes.push(dp).unwrap();
    let mut r_ccso = empty_ref();
    let ccso_msg = "CCSO reference slot 0 has no saved enabled plane 0; SavedCcsoPlanes must equal 1 when ccso_ref_idx is present";
    for (saved, reuse, sb_reuse) in [
        (saved_ccso.clone(), true, false),
        (disabled_ccso.clone(), true, false),
        (disabled_ccso, false, true),
    ] {
        let p = &mut core.ccso_params.as_mut().unwrap().planes[0];
        (p.reuse_ccso, p.sb_reuse_ccso) = (reuse, sb_reuse);
        let mut h = core.clone();
        h.ccso_params = Some(saved);
        r_ccso.ref_ccso_headers = RefSlots::from_iter_checked([Some(Arc::new(h))]).unwrap();
        let err =
            inter::resolve_ccso_reference_reuse(&mut core, &r_ccso, offset, Some(2)).unwrap_err();
        assert_malformed(
            &err,
            "6.17.7.8",
            Some(2),
            None,
            Some(offset),
            Some(ccso_msg),
        );
    }

    let (_, mut ras_core, ras_off) = two_frame_core();
    let mut ras_no_inter = ras_core.clone();
    (ras_no_inter.obu_type, ras_no_inter.inter) = (ObuType::RasFrame, None);
    assert_header_err(
        &inter::validate_ras_reference_ids(&ras_no_inter, &empty_ref(), ras_off, None).unwrap_err(),
        &HdrErr::MissingInterControlRegion,
    );

    (ras_core.obu_type, ras_core.ref_long_term_ids) = (ObuType::RasFrame, vec![3]);
    let ri = ras_core.inter.as_mut().unwrap();
    (ri.num_total_refs, ri.ref_frame_idx) = (Some(1), [0].into_iter().collect());
    let mut r_ras = ref_state_slots(1);
    let mut facts = RefSlotFacts::minimal(64, 64, 0);
    facts.long_term_id = Some(5);
    r_ras.header_state.slots[0] = RefSlotState::Valid(facts);
    malformed_fh(
        &inter::validate_ras_reference_ids(&ras_core, &r_ras, ras_off, Some(1)).unwrap_err(),
        "6.17.2",
        Some(1),
        Some(ras_off),
        "RefLongTermId 5",
    );
    ras_core.ref_long_term_ids = vec![5];
    inter::validate_ras_reference_ids(&ras_core, &r_ras, ras_off, Some(1)).unwrap();

    ras_core.inter.as_mut().unwrap().ref_frame_idx = [1].into_iter().collect();
    malformed_fh(
        &inter::validate_ras_reference_ids(&ras_core, &empty_ref(), ras_off, Some(1)).unwrap_err(),
        "6.17.2",
        Some(1),
        Some(ras_off),
        "outside the active reference map of 0 slots",
    );

    ras_core
        .ccso_params
        .as_mut()
        .unwrap()
        .planes
        .push(ccso_reuse_plane())
        .unwrap();
    assert!(matches!(
        inter::validate_and_resolve_inter_frame_core(
            &mut ras_core,
            &sequence,
            &empty_ref(),
            ras_off,
            Some(1)
        ),
        Err(DecodeError::MalformedSource { .. })
    ));
    ras_core.status = Status::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    assert_unsupported(
        &inter::validate_and_resolve_inter_frame_core(
            &mut ras_core,
            &sequence,
            &empty_ref(),
            ras_off,
            Some(1),
        )
        .unwrap_err(),
        "AV2-5.18.7-SEGMENTATION-TILING",
        "5.18.2",
    );

    let primary_err = decode_inter_frame_after_core_mutation(TWO_FRAME_INTER_FIXTURE, |c| {
        let i = c.inter.as_mut().unwrap();
        (
            i.signal_primary_ref_frame,
            i.primary_ref_frame,
            i.disable_cross_frame_cdf_init,
            i.num_total_refs,
        ) = (Some(true), Some(6), Some(true), Some(1));
        i.ref_frame_idx = [0].into_iter().collect();
    })
    .unwrap_err();
    malformed_fh(
        &primary_err,
        "6.17",
        Some(1),
        None,
        "primary reference index 6 is outside the active 1-entry map",
    );
}

#[test]
fn activation_prefix_and_sef_malformed_and_state_checks() {
    let (sequence, _) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
    let tg = frame_tg_obu(TWO_FRAME_INTER_FIXTURE, "inter", 1);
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
        let mut env = env_with_payload(tg, payload);
        env.header.obu_type = obu_type;
        let err =
            inter::parse_inter_frame_activation(env, &sequence, &r, true, Some(1)).unwrap_err();
        malformed_fh(&err, spec, Some(1), Some(env.offset), msg);
    }

    let repack_sef = |p: &[u8]| {
        repack_matching_obu(
            SEF_FAMILIES_FIXTURE,
            "SEF families",
            |_, t| t.is_sef(),
            |_| p.to_vec(),
        )
    };
    let (bytes, fi) = repack_sef(&[]);
    malformed_fh(
        &decode_frames_from_plan(&bytes, &DecodeOptions::default()).unwrap_err(),
        "5.18.2",
        Some(fi),
        None,
        "unexpected end of input",
    );
    let (bytes, fi) = repack_sef(&sef_bytes(&[(0, 3), (1, 1), (0b11, 2)]));
    assert_malformed(
        &decode_frames_from_plan(&bytes, &DecodeOptions::default()).unwrap_err(),
        "6.2.3",
        Some(fi),
        None,
        None,
        Some("trailing_zero_bit"),
    );

    let (mut sef_seq, _) = fixture_sequence_and_key_core(SEF_FAMILIES_FIXTURE);
    let (sef_fi, sef_env) =
        first_obu_matching(SEF_FAMILIES_FIXTURE, "SEF families", ObuType::is_sef);
    sef_seq.film_grain_params_present = Some(true);
    let fg_bytes = sef_bytes(&[(6, 3), (1, 1), (1, 1), (2, 3), (0, 8)]);
    let env_fg = env_with_payload(sef_env, &fg_bytes);
    malformed_fh(
        &inter::parse_inter_frame_activation(env_fg, &sef_seq, &r, true, Some(sef_fi)).unwrap_err(),
        "5.18.2",
        Some(sef_fi),
        Some(env_fg.offset),
        "show-existing frame header ends inside film_grain_config()",
    );

    let (mut seq3, _) = fixture_sequence_and_key_core(SEF_FAMILIES_FIXTURE);
    seq3.inter.as_mut().unwrap().num_ref_frames = 3;
    let oh_bits = u32::from(seq3.inter.as_ref().unwrap().order_hint_bits);
    let r3 = ref_state_slots(3);
    for derive_oh in [false, true] {
        let pb = sef_bytes(&[
            (3, 2),
            (u32::from(derive_oh), 1),
            (0, if derive_oh { 0 } else { oh_bits }),
            (1, 1),
        ]);
        let env = env_with_payload(sef_env, &pb);
        assert_malformed(
            &inter::parse_validated_inter_frame_core(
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
    let r_full = ref_state_slots(usize::from(orig_seq.inter.as_ref().unwrap().num_ref_frames));
    let mut sef_core =
        inter::parse_inter_frame_activation(sef_env, &orig_seq, &r_full, true, Some(2)).unwrap();
    let mut empty_tail = sef_core.clone();
    empty_tail.sef_trailing_bits = Some(SefTrailingBits::Empty);
    malformed_spec(
        &inter::validate_sef_frame_core(&empty_tail, &r_full, sef_env.offset, Some(2)).unwrap_err(),
        "6.2.1",
        None,
    );
    sef_core.immediate_output_frame = None;
    assert_header_err(
        &inter::validate_sef_frame_core(&sef_core, &r_full, sef_env.offset, Some(2)).unwrap_err(),
        &HdrErr::IncompleteShowExistingFrame,
    );
}

#[test]
fn tip_output_and_as_ref_validation_and_runtime_errors() {
    let (mut seq, mut core, offset) = two_frame_core();
    seq.inter.as_mut().unwrap().enable_tip_explicit_qp = false;
    (core.quantization_params, core.inter) = (None, None);
    assert_header_err(
        &inter::infer_tip_output_quantization(&mut core, &seq, &empty_ref(), offset, None)
            .unwrap_err(),
        &HdrErr::MissingInterControlRegion,
    );

    for (explicit_qp, ohs, fi) in [(false, &[10u32, 10][..], 6), (true, &[12, 13][..], 7)] {
        let (mut s, _) = fixture_sequence_and_key_core(TWO_FRAME_INTER_FIXTURE);
        let (mut c, off) = tip_output_core_for_validation();
        s.inter.as_mut().unwrap().enable_tip_explicit_qp = explicit_qp;
        (c.order_hint_lsb, c.order_hint) = (Some(10), Some(10));
        if explicit_qp {
            assert!(c.quantization_params.is_some());
        } else {
            c.quantization_params = None;
        }
        c.inter.as_mut().unwrap().ref_frame_idx = [0, 1].into_iter().collect();
        malformed_spec(
            &inter::infer_tip_output_quantization(&mut c, &s, &ref_with_ohs(ohs), off, Some(fi))
                .unwrap_err(),
            "7.10.1",
            Some(fi),
        );
    }

    let (seq2, mut as_ref, off2) = two_frame_core();
    (as_ref.order_hint_lsb, as_ref.order_hint) = (Some(10), Some(10));
    let ic = as_ref.inter.as_mut().unwrap();
    (ic.tip_frame_mode, ic.ref_frame_idx, ic.num_total_refs) = (
        Some(TipFrameMode::AsRef),
        [0, 1].into_iter().collect(),
        Some(2),
    );
    malformed_spec(
        &inter::validate_and_resolve_inter_frame_core(
            &mut as_ref,
            &seq2,
            &ref_with_ohs(&[12, 13]),
            off2,
            Some(8),
        )
        .unwrap_err(),
        "7.10.1",
        Some(8),
    );

    let (mut tip_core, tip_off) = tip_output_core_for_validation();
    let tip_bad: [TipMut; 2] = [
        (|c| c.status = Status::StoppedInsideInterControl, "6.2.1", 3),
        (
            |c| c.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::Disabled),
            "6.17.2",
            4,
        ),
    ];
    for (mutate, spec, fi) in tip_bad {
        let mut c = tip_core.clone();
        mutate(&mut c);
        malformed_spec(
            &inter::validate_tip_output_frame_parse(&c, tip_off, Some(fi)).unwrap_err(),
            spec,
            Some(fi),
        );
    }
    let mut cov = tip_core.clone();
    cov.status = Status::UnsupportedUntilFeature {
        feature_id: "AV2-5.18.7-SEGMENTATION-TILING",
    };
    assert_unsupported(
        &inter::validate_tip_output_frame_parse(&cov, tip_off, Some(5)).unwrap_err(),
        "AV2-5.18.7-SEGMENTATION-TILING",
        "5.18.2",
    );
    tip_core.frame_is_intra = Some(true);
    assert_header_err(
        &inter::validate_tip_output_frame_core(&tip_core).unwrap_err(),
        &HdrErr::IncompleteTipOutput,
    );

    let (sp_seq, _) = fixture_sequence_and_key_core(SINGLE_PICTURE_BRIDGE_FIXTURE);
    assert!(sp_seq.general.single_picture_header_flag);
    let (sp_fi, mut sp_env) = first_obu_matching(
        SINGLE_PICTURE_BRIDGE_FIXTURE,
        "single-picture bridge",
        |t| t == ObuType::ClosedLoopKey,
    );
    let mut reader = BitReader::new(sp_env.payload, sp_env.payload_offset());
    reader.read_bit().unwrap();
    let mut payload = BitWriter::new();
    let rem = reader.remaining_bits();
    copy_bits(&mut reader, &mut payload, rem);
    let pb = payload.into_bytes();
    (sp_env.header.obu_type, sp_env.payload) = (ObuType::RegularTip, &pb);
    malformed_spec(
        &inter::parse_validated_inter_frame_core(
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
    );

    let (base_seq, base_core, base_off) = two_frame_core();
    let runtime_cases: [SeqCoreCase; 4] = [
        (|_, c| c.frame_size = None, HdrErr::MissingFrameSize),
        (|_, c| c.inter = None, HdrErr::MissingInterControlRegion),
        (|s, _| s.partition = None, HdrErr::IncompleteInterFrameTools),
        (|_, c| c.order_hint = None, HdrErr::MissingDisplayOrderHint),
    ];
    for (mutate, expected) in runtime_cases {
        let (mut s, mut c) = (base_seq.clone(), base_core.clone());
        mutate(&mut s, &mut c);
        let err = inter::FrameDecodeGeometry::new(&c, &s, BitDepth::Eight, false)
            .and_then(|geom| run_tip_output(&s, &c, &empty_ref(), geom, base_off))
            .unwrap_err();
        assert_header_err(&err, &expected);
    }

    let mut mf_core = base_core;
    mf_core.inter.as_mut().unwrap().ref_frame_idx = [0].into_iter().collect();
    let mut mf_ref = empty_ref();
    mf_ref.ref_motion_fields =
        RefSlots::from_iter_checked([Some(inter::MotionFieldHandle::pending_with_layout(
            inter::MotionFieldLayout::new(16, 16, 16).unwrap(),
        ))])
        .unwrap();
    let geom =
        inter::FrameDecodeGeometry::new(&mf_core, &base_seq, BitDepth::Eight, false).unwrap();
    assert_ref_err(
        &run_tip_output(&base_seq, &mf_core, &mf_ref, geom, base_off).unwrap_err(),
        &RefErr::MissingMotionFieldPublication,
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
    let ref_slot = inter_i.ref_frame_idx[bru_ref];
    assert!(
        bru_ref > 0
            && next_motion_cell.is_none_or(|_| usize::try_from(ref_slot).unwrap() != bru_ref)
    );
    assert_ne!(core_i.refresh_frame_flags.unwrap() & (1 << ref_slot), 0);
    assert_eq!(core_i.disable_cdf_update, Some(true));
    assert!(core_i.ccso_params.is_none() && core_i.lr_params.is_none() && seg_i.is_some());
    assert_eq!(
        mf_i.as_ref().unwrap().stored_cell(0, 0),
        Some([bru_ref as u8, 0, 0, bru_ref as u8, 0, 0])
    );
    assert!(frames_equal(&frames[src_index].3, dec_i));
    if let Some((row, col)) = next_motion_cell {
        let (ref core_n, ref mf_n, _, ref dec_n) = frames[inactive_index + 1];
        let (inter_n, mf_n) = (core_n.inter.as_ref().unwrap(), mf_n.as_ref().unwrap());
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
        assert!(!frames_equal(dec_i, dec_n));
    }
}

#[test]
fn bru_inactive_refresh_recovery_and_incompatible_refs() {
    for (fixture, n, src, inact, cell) in [
        (BRU_INACTIVE_FIXTURE, 5, 2, 4, None),
        (BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 8, 3, 5, Some((0, 8))),
        (BRU_INACTIVE_REFRESH_10BIT_FIXTURE, 8, 3, 5, Some((7, 8))),
        (
            vec_bytes!("syn-bru-inactive-block-use-8bit.ivf"),
            8,
            3,
            5,
            Some((0, 0)),
        ),
        (
            vec_bytes!("syn-bru-inactive-block-use-10bit.ivf"),
            8,
            3,
            5,
            Some((0, 0)),
        ),
    ] {
        inspect_bru_refresh_fixture(fixture, n, src, inact, cell);
    }

    let options = DecodeOptions::default();
    let truncated = repack_frame_obu(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 5, |p| {
        p[..p.len() - 1].to_vec()
    });
    malformed_spec(
        &decode_frames_from_plan(&truncated, &options).unwrap_err(),
        "6.2.1",
        Some(5),
    );

    for flip_mask in [0x01u8, 0x08u8] {
        let bad_tail = repack_frame_obu(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, 5, |p| {
            let mut c = p.to_vec();
            *c.last_mut().unwrap() ^= flip_mask;
            c
        });
        malformed_spec(
            &decode_frames_from_plan(&bad_tail, &options).unwrap_err(),
            "5.19",
            Some(5),
        );
        for (threads, frame_delay) in [(1usize, 1usize), (2, 2), (4, 4)] {
            let settings = crate::DecoderSettings::default()
                .with_threads(crate::ThreadCount::from(threads))
                .with_frame_delay(crate::FrameDelay::from(frame_delay));
            let mut dec = crate::Decoder::new(settings).unwrap();
            assert!(feed_ivf_stream(&mut dec, &bad_tail, true).1);
            dec.flush();
            assert_eq!(
                feed_ivf_stream(&mut dec, BRU_INACTIVE_REFRESH_8BIT_FIXTURE, false).0,
                8
            );
        }
    }

    let frame5_obu = frame_tg_obu(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, "bru refresh", 5);
    let frame5_cand = plan_fixture(BRU_INACTIVE_REFRESH_8BIT_FIXTURE, &options)
        .frame_candidates_all()
        .nth(5)
        .unwrap()
        .clone();
    let (mut sequence, _) = fixture_sequence_and_key_core(BRU_INACTIVE_REFRESH_8BIT_FIXTURE);
    let mut reference = inter::InterReferenceState::<u8>::with_slot_count(8).unwrap();
    reference.header_state = ReferenceHeaderState::empty(8);
    for (slot, (oh, is_inter)) in [(0, false), (2, true), (3, true), (4, true)]
        .into_iter()
        .enumerate()
    {
        let mut facts = RefSlotFacts::minimal(128, 64, oh);
        (facts.base_q_idx, facts.num_total_refs) = (220, 4);
        facts.frame_type = if is_inter {
            FrameType::Inter
        } else {
            FrameType::Key
        };
        (
            reference.header_state.slots[slot],
            reference.header_state.counters[slot],
        ) = (RefSlotState::Valid(facts), oh);
    }
    let intact =
        inter::parse_inter_frame_core(frame5_obu, &sequence, &reference, true, None, Some(5))
            .unwrap();
    assert_eq!(
        (
            intact.status,
            intact.inter.as_ref().and_then(|i| i.bru_inactive)
        ),
        (Status::InterHeaderComplete, Some(true))
    );

    let mut obs_r = BitReader::new(frame5_obu.payload, ByteOffset::new(0));
    assert_eq!(obs_r.read_bit().unwrap(), 1);
    let mut obs = OrderHintObserver(None);
    let obs_in = FrameHeaderParseInput {
        obu_type: frame5_obu.header.obu_type,
        obu_mlayer_id: frame5_obu.header.embedded_layer_id,
        obu_tlayer_id: frame5_obu.header.temporal_layer_id,
        first_picture_in_tu: true,
        active_sequence: Some(&sequence),
        mfh_record: None,
        reference_state: Some(&reference.header_state),
    };
    parse_frame_header_core_observed(&mut obs_r, &obs_in, &mut obs).unwrap();
    let (oh_bit, hdr_bits) = (1 + obs.0.unwrap(), 1 + intact.consumed_bits);
    let extra = u8::try_from((8 - (hdr_bits % 8)) % 8).unwrap();
    sequence.inter.as_mut().unwrap().order_hint_bits += extra;
    let (mut r, mut w) = (
        BitReader::new(frame5_obu.payload, ByteOffset::new(0)),
        BitWriter::new(),
    );
    copy_bits(&mut r, &mut w, oh_bit);
    w.write_bits(0, u32::from(extra)).unwrap();
    copy_bits(&mut r, &mut w, hdr_bits - oh_bit);
    let zt_bytes = w.into_bytes();
    let zt_obu = env_with_payload(frame5_obu, &zt_bytes);
    malformed_spec(
        &inter::parse_inter_frame_core(zt_obu, &sequence, &reference, true, None, Some(5))
            .unwrap_err(),
        "5.19",
        None,
    );

    let bru_slot = inter::bru_ref_slot(&intact).unwrap() as usize;
    assert_eq!(bru_slot, 1);
    let validate = |c: &mut FrameHeaderCore, r: &inter::InterReferenceState<u8>| {
        inter::validate_and_resolve_inter_frame_core(c, &sequence, r, frame5_obu.offset, Some(5))
    };
    validate(&mut intact.clone(), &reference).unwrap();

    reference.header_state.slots[bru_slot]
        .facts_mut()
        .unwrap()
        .width = 64;
    malformed_spec(
        &validate(&mut intact.clone(), &reference).unwrap_err(),
        "6.17.2",
        None,
    );
    reference.header_state.slots[bru_slot]
        .facts_mut()
        .unwrap()
        .width = 128;

    let bad_muts: [fn(&mut FrameHeaderCore); 2] = [
        |c| c.immediate_output_frame = Some(false),
        |c| c.refresh_frame_flags = Some(0),
    ];
    for mutate in bad_muts {
        let mut bad = intact.clone();
        mutate(&mut bad);
        assert!(matches!(
            validate(&mut bad, &reference),
            Err(DecodeError::MalformedSource { .. })
        ));
    }

    let mut products = inter::FrameProductWriters::fresh().unwrap();
    let err = crate::test_support::with_auto_backend!(backend => {
        inter::decode_bridge_frame(
            backend, &frame5_cand, frame5_obu, Arc::new(intact), &sequence, &options, &reference,
            BitDepth::Eight, &mut products,
        )
    })
    .err()
    .unwrap();
    assert_ref_err(&err, &RefErr::MissingFrame { slot: bru_slot });
}

#[test]
fn bru_lr_vectors_and_corrupt_payloads() {
    macro_rules! bru_lr_case {
        ($n:literal, $lr:expr, $fr:expr, $iso:expr, $col:literal) => {
            ($n, vec_bytes!($n, ".ivf"), $lr, $fr, $iso, $col)
        };
    }
    let fixtures = [
        bru_lr_case!(
            "syn-bru-lr-stripe-wienerns-8bit",
            Lr::WienerNonsep,
            FrameRestorationType::WienerNonsep,
            None,
            8
        ),
        bru_lr_case!(
            "syn-bru-lr-stripe-wienerns-10bit",
            Lr::WienerNonsep,
            FrameRestorationType::WienerNonsep,
            None,
            0
        ),
        bru_lr_case!(
            "syn-bru-lr-stripe-pcwiener-8bit",
            Lr::PcWiener,
            FrameRestorationType::PcWiener,
            None,
            0
        ),
        bru_lr_case!(
            "syn-bru-lr-stripe-pcwiener-10bit",
            Lr::PcWiener,
            FrameRestorationType::PcWiener,
            None,
            0
        ),
        bru_lr_case!(
            "syn-bru-lr-multitile-cross-8bit",
            Lr::PcWiener,
            FrameRestorationType::PcWiener,
            Some(false),
            16
        ),
        bru_lr_case!(
            "syn-bru-lr-multitile-isolated-8bit",
            Lr::PcWiener,
            FrameRestorationType::PcWiener,
            Some(true),
            16
        ),
    ];
    for (name, bytes, expected_unit, expected_fr, expected_isolated, col) in fixtures {
        let (frames, audits) =
            crate::pipeline::collect_bru_lr_audit(bytes, &DecodeOptions::default()).unwrap();
        assert_eq!((frames.len(), audits.len()), (6, 6), "{name}");
        let (mut bru_lr_indices, mut shifted_gates) = (Vec::new(), 0);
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
            for &(row, c, mode) in &audit.superblock_modes {
                let Some(next_mode) = mode.filter(|_| row >= 16) else {
                    continue;
                };
                let prev_mode = sb_mode(&audit.superblock_modes, row - 16, c).unwrap();
                if (prev_mode == BRU_ACTIVE) == (next_mode == BRU_ACTIVE) {
                    continue;
                }
                for plane in 0..3 {
                    let shift = usize::from(plane != 0);
                    let (x, y) = ((c * 4) >> shift, (row * 4 - 8) >> shift);
                    let covers = |b: &WienerNsLrSourceBlock| {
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
        assert_eq!(
            sb_mode(&audits[4].superblock_modes, 0, col / 16 * 16),
            Some(BRU_ACTIVE)
        );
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
    let cross = decode_frames_from_plan(fixtures[4].1, &DecodeOptions::default()).unwrap();
    let iso = decode_frames_from_plan(fixtures[5].1, &DecodeOptions::default()).unwrap();
    assert!(
        matches!((&cross[3], &iso[3]), (PipelineDecodedFrame::Eight(a), PipelineDecodedFrame::Eight(b)) if **a != **b)
    );
    for fixture in [fixtures[0].1, fixtures[2].1] {
        assert_truncated_bru_payload(fixture, "BRU+LR");
        assert_corrupt_bru_payload(fixture, "BRU+LR");
    }
}
