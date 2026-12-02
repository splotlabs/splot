// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::{DecodeContext, DecodeLimitThreshold, DecodeLimits};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream::parse_bitstream_partial;

const OBU_SEQUENCE_HEADER: u8 = 0x04;
const OBU_TEMPORAL_DELIMITER: u8 = 0x08;
const OBU_CLOSED_LOOP_KEY: u8 = 0x10;
const OBU_OPEN_LOOP_KEY: u8 = 0x14;
const OBU_LEADING_TILE_GROUP: u8 = 0x18;
const OBU_REGULAR_TILE_GROUP: u8 = 0x1C;
const OBU_SWITCH: u8 = 0x28;
const OBU_LEADING_SEF: u8 = 0x2C;
const OBU_REGULAR_SEF: u8 = 0x30;
const OBU_LEADING_TIP: u8 = 0x34;
const OBU_REGULAR_TIP: u8 = 0x38;
const OBU_BRIDGE_FRAME: u8 = 0x4C;
const OBU_RAS_FRAME: u8 = 0x54;
const OBU_METADATA_SHORT: u8 = 0x20;
const OBU_LAYER_CONFIGURATION_RECORD: u8 = 0x40;
const OBU_ATLAS_SEGMENT: u8 = 0x44;
const OBU_OPERATING_POINT_SET: u8 = 0x48;
const OBU_MSDO: u8 = 0x50;
const OBU_PADDING: u8 = 0x64;
const OBU_RESERVED_26: u8 = 0x68;
const OBU_RESERVED_31: u8 = 0x7C;

fn obu(header: u8) -> [u8; 2] {
    [0x01, header]
}

fn obu_with_payload(header: u8, payload: u8) -> [u8; 3] {
    [0x02, header, payload]
}

fn extended_obu(header: u8, extension: u8) -> [u8; 3] {
    [0x02, header, extension]
}

fn plan(bytes: &[u8]) -> DecodeStreamPlan {
    let parsed = parse_bitstream_partial(bytes);
    DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap()
}

fn plan_bytes(bytes: &[u8]) -> DecodeStreamPlan {
    DecodeContext::plan_bytes(bytes, DecodeOptions::default()).unwrap()
}

fn ivf_with_payloads(payloads: &[&[u8]]) -> Vec<u8> {
    let mut bytes = Vec::new();
    write_ivf_header(
        &mut bytes,
        &IvfHeader::new(*b"AV02", 16, 16, 24, 1, payloads.len() as u32),
    )
    .unwrap();
    for (index, payload) in payloads.iter().enumerate() {
        write_ivf_frame(&mut bytes, index as u64 * 10, payload).unwrap();
    }
    bytes
}

#[test]
fn raw_annex_b_plan_preserves_order_and_roles() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_PADDING).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan.format(), BitstreamFormat::AnnexB);
    assert_eq!(plan.selected_layer(), DecodeLayerSelection::default());
    assert_eq!(plan.input_len_bytes(), bytes.len() as u64);
    assert_eq!(plan.obu_count(), 4);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(plan.frame_candidates_all().count(), 1);
    assert_eq!(obus[0].index(), 0);
    assert_eq!(obus[0].offset(), ByteOffset::new(1));
    assert_eq!(obus[0].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[1].role(), DecodePlannedObuRole::SelectedLayerState);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::FrameCandidate);
    assert_eq!(obus[2].payload_len(), 0);
    assert_eq!(obus[3].role(), DecodePlannedObuRole::Global);
    assert!(
        obus.iter()
            .all(|obu| obu.source_kind() == DecodeObuSourceKind::AnnexB)
    );
    assert!(obus.iter().all(|obu| obu.ivf_frame().is_none()));
}

#[test]
fn non_base_temporal_obus_are_retained_but_not_selected_for_base_only() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER | 0x01).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP | 0x01).as_slice(),
        obu(OBU_METADATA_SHORT | 0x01).as_slice(),
    ]
    .concat();

    let base_options =
        DecodeOptions::default().with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY);
    let parsed = parse_bitstream_partial(&bytes);
    let parsed_plan = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        base_options,
    )
    .unwrap();
    let byte_plan = DecodeContext::plan_bytes(&bytes, base_options).unwrap();
    let obus: Vec<_> = parsed_plan.obus().collect();

    assert_eq!(byte_plan, parsed_plan);
    assert_eq!(
        parsed_plan.selected_layer(),
        DecodeLayerSelection::default().with_temporal_selection(TemporalLayerSelection::BASE_ONLY)
    );
    assert_eq!(parsed_plan.obu_count(), 4);
    assert_eq!(parsed_plan.frame_candidate_count(), 1);
    assert_eq!(parsed_plan.frame_candidates_all().count(), 1);
    assert_eq!(obus[0].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[1].role(), DecodePlannedObuRole::FrameCandidate);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::UnselectedLayer);
    assert_eq!(obus[3].role(), DecodePlannedObuRole::UnselectedLayer);
    assert!(
        obus.iter()
            .filter(|obu| obu.header().temporal_layer_id.get() == 1)
            .all(|obu| !obu.role().is_frame_candidate())
    );
}

#[test]
fn non_base_temporal_obus_consume_obu_but_not_frame_limits() {
    let bytes = [
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP | 0x01).as_slice(),
    ]
    .concat();
    let frame_options = DecodeOptions::new(
        DecodeLimits::unlimited()
            .with_max_obus(DecodeLimitThreshold::Max(2))
            .with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
    )
    .with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY);

    let byte_plan = DecodeContext::plan_bytes(&bytes, frame_options).unwrap();
    let parsed = parse_bitstream_partial(&bytes);
    let parsed_plan = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        frame_options,
    )
    .unwrap();
    for plan in [byte_plan, parsed_plan] {
        assert_eq!(plan.frame_candidate_count(), 1);
    }

    let all_options = DecodeOptions::new(
        DecodeLimits::unlimited()
            .with_max_obus(DecodeLimitThreshold::Max(2))
            .with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
    );
    let all_error = DecodeContext::plan_bytes(&bytes, all_options).unwrap_err();
    assert!(matches!(
        all_error,
        DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));

    let error = DecodeContext::plan_bytes(
        &bytes,
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1))),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxObus
    ));

    let parsed = parse_bitstream_partial(&bytes);
    let error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1))),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxObus
    ));
}

#[test]
fn non_base_temporal_obu_does_not_hide_later_eof() {
    let bytes = [
        obu(OBU_REGULAR_TILE_GROUP | 0x01).as_slice(),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]
    .concat();

    let byte_error = DecodeContext::plan_bytes(&bytes, DecodeOptions::default()).unwrap_err();
    assert!(matches!(byte_error, DecodeError::MalformedSource { .. }));

    let parsed = parse_bitstream_partial(&bytes);
    let parsed_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(parsed_error, DecodeError::MalformedSource { .. }));
}

#[test]
fn reserved_obus_are_retained_without_layer_selection() {
    let reserved_0 = [0x02, 0x00, 0x80];
    let reserved_non_base = extended_obu(OBU_RESERVED_26 | 0x80, 0x20);
    let reserved_31 = [0x02, OBU_RESERVED_31, 0x80];
    let bytes = [
        reserved_0.as_slice(),
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        reserved_non_base.as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        reserved_31.as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan_bytes(&bytes), plan);
    assert_eq!(plan.obu_count(), 6);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(obus[0].payload_len(), 1);
    assert_eq!(obus[0].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[4].role(), DecodePlannedObuRole::Global);
    assert!(obus[0].header().obu_type.is_reserved());
    assert!(obus[2].header().obu_type.is_reserved());
    assert!(obus[4].header().obu_type.is_reserved());

    let error = DecodeContext::plan_bytes(
        &bytes,
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(5))),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxObus
    ));
}

#[test]
fn operating_point_set_is_non_frame_state() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_OPERATING_POINT_SET).as_slice(),
        extended_obu(OBU_OPERATING_POINT_SET | 0x80, 0x1F).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan.obu_count(), 5);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(obus[1].role(), DecodePlannedObuRole::SelectedLayerState);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[4].role(), DecodePlannedObuRole::FrameCandidate);
}

#[test]
fn atlas_segment_is_non_frame_state() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_ATLAS_SEGMENT).as_slice(),
        extended_obu(OBU_ATLAS_SEGMENT | 0x80, 0x1F).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(obus[1].role(), DecodePlannedObuRole::SelectedLayerState);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::Global);
}

#[test]
fn layer_configuration_record_is_non_frame_state() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        extended_obu(OBU_LAYER_CONFIGURATION_RECORD | 0x80, 0x1F).as_slice(),
        obu(OBU_LAYER_CONFIGURATION_RECORD).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan.obu_count(), 5);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(obus[1].role(), DecodePlannedObuRole::Global);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::SelectedLayerState);
    assert_eq!(obus[4].role(), DecodePlannedObuRole::FrameCandidate);
}

#[test]
fn output_effect_obus_are_selected_layer_state() {
    let bytes = obu(OBU_METADATA_SHORT);
    let plan = plan(&bytes);
    let planned = plan.obus().next();

    assert!(matches!(
        planned.map(DecodePlannedObu::role),
        Some(DecodePlannedObuRole::SelectedLayerState)
    ));
}

#[test]
fn regular_tile_group_is_admitted_as_inter_frame_candidate() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan_bytes(&bytes), plan);
    assert_eq!(plan.frame_candidate_count(), 2);
    assert_eq!(plan.frame_candidates_all().count(), 2);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::FrameCandidate);
    assert_eq!(obus[4].role(), DecodePlannedObuRole::InterFrameCandidate);
    assert!(obus[2].role().is_frame_candidate());
    assert!(obus[4].role().is_frame_candidate());
}

#[test]
fn non_first_tile_groups_continue_one_frame_candidate() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x80).as_slice(),
        obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x00).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan_bytes(&bytes), plan);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert_eq!(plan.frame_candidates_all().count(), 1);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::FrameCandidate);
    assert_eq!(obus[3].role(), DecodePlannedObuRole::FrameContinuation);
    assert!(obus[3].role().is_frame_continuation());
}

#[test]
fn regular_tip_is_admitted_as_inter_frame_candidate() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_REGULAR_TIP).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan_bytes(&bytes), plan);
    assert_eq!(plan.frame_candidate_count(), 2);
    assert_eq!(plan.frame_candidates_all().count(), 2);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::FrameCandidate);
    assert_eq!(obus[4].role(), DecodePlannedObuRole::InterFrameCandidate);
    assert!(obus[4].role().is_frame_candidate());
}

#[test]
fn bridge_frame_is_admitted_as_inter_frame_candidate() {
    let bytes = [
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_BRIDGE_FRAME).as_slice(),
    ]
    .concat();

    let plan = plan(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan_bytes(&bytes), plan);
    assert_eq!(plan.frame_candidate_count(), 2);
    assert_eq!(plan.frame_candidates_all().count(), 2);
    assert_eq!(obus[2].role(), DecodePlannedObuRole::InterFrameCandidate);
}

#[test]
fn every_frame_obu_family_is_admitted_as_a_candidate() {
    for (header, role) in [
        (OBU_CLOSED_LOOP_KEY, DecodePlannedObuRole::FrameCandidate),
        (OBU_OPEN_LOOP_KEY, DecodePlannedObuRole::FrameCandidate),
        (
            OBU_LEADING_TILE_GROUP,
            DecodePlannedObuRole::InterFrameCandidate,
        ),
        (
            OBU_REGULAR_TILE_GROUP,
            DecodePlannedObuRole::InterFrameCandidate,
        ),
        (OBU_SWITCH, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_LEADING_SEF, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_REGULAR_SEF, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_LEADING_TIP, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_REGULAR_TIP, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_BRIDGE_FRAME, DecodePlannedObuRole::InterFrameCandidate),
        (OBU_RAS_FRAME, DecodePlannedObuRole::InterFrameCandidate),
    ] {
        let bytes = obu(header);
        let plan = plan(&bytes);
        assert_eq!(plan.frame_candidate_count(), 1, "header {header:#04x}");
        assert_eq!(
            plan.obus().next().map(DecodePlannedObu::role),
            Some(role),
            "header {header:#04x}"
        );
    }
}

#[test]
fn byte_planner_raw_annex_b_matches_parsed_plan() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_PADDING).as_slice(),
    ]
    .concat();

    assert_eq!(plan_bytes(&bytes), plan(&bytes));
}

#[test]
fn ivf_plan_preserves_frame_context_and_warning_metadata() {
    let first = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
    ]
    .concat();
    let second = obu(OBU_CLOSED_LOOP_KEY);
    let mut bytes = ivf_with_payloads(&[&first, &second]);
    bytes.push(0xAA);

    let plan = plan_bytes(&bytes);
    let obus: Vec<_> = plan.obus().collect();

    assert_eq!(plan.format(), BitstreamFormat::Ivf);
    assert_eq!(plan.source_warnings().len(), 1);
    assert_eq!(
        plan.source_warnings()[0].kind(),
        DecodeSourceIssueKind::IvfWarning
    );
    assert_eq!(obus.len(), 3);
    assert_eq!(obus[0].source_kind(), DecodeObuSourceKind::Ivf);
    let first_context = obus[0].ivf_frame().unwrap();
    assert_eq!(first_context.frame_index(), 0);
    assert_eq!(first_context.pts(), 0);
    assert_eq!(first_context.frame_payload_offset(), ByteOffset::new(44));
    assert_eq!(obus[0].offset(), ByteOffset::new(45));
    let second_context = obus[2].ivf_frame().unwrap();
    assert_eq!(second_context.frame_index(), 1);
    assert_eq!(second_context.pts(), 10);

    let parsed_plan = {
        let parsed = parse_bitstream_partial(&bytes);
        DecodeContext::plan_stream(
            DecodeStreamInput::new(&parsed, bytes.len() as u64),
            DecodeOptions::default(),
        )
        .unwrap()
    };
    assert_eq!(plan, parsed_plan);
}

#[test]
fn malformed_raw_source_is_transactional() {
    let bytes = [0x01, OBU_TEMPORAL_DELIMITER, 0x05, OBU_CLOSED_LOOP_KEY];
    let parsed = parse_bitstream_partial(&bytes);

    let error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::AnnexBParseError
            && issue.offset() == Some(ByteOffset::new(3))
    ));
}

#[test]
fn byte_planner_malformed_sources_are_transactional() {
    let raw = [0x01, OBU_TEMPORAL_DELIMITER, 0x05, OBU_CLOSED_LOOP_KEY];
    let raw_error = DecodeContext::plan_bytes(&raw, DecodeOptions::default()).unwrap_err();

    assert!(matches!(
        raw_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::AnnexBParseError
            && issue.offset() == Some(ByteOffset::new(3))
    ));

    let truncated_header = b"DKIF";
    let container_error =
        DecodeContext::plan_bytes(truncated_header, DecodeOptions::default()).unwrap_err();
    assert!(matches!(
        container_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfContainerError
    ));

    let ivf = ivf_with_payloads(&[&[0x05, OBU_CLOSED_LOOP_KEY]]);
    let frame_error = DecodeContext::plan_bytes(&ivf, DecodeOptions::default()).unwrap_err();
    assert!(matches!(
        frame_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfFramePayloadError
            && issue.frame_index() == Some(0)
    ));
}

#[test]
fn byte_planner_ivf_eof_branches_are_transactional() {
    let mut truncated_frame_header = Vec::new();
    write_ivf_header(
        &mut truncated_frame_header,
        &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1),
    )
    .unwrap();
    truncated_frame_header.push(0xAA);
    let frame_header_error =
        DecodeContext::plan_bytes(&truncated_frame_header, DecodeOptions::default()).unwrap_err();

    assert!(matches!(
        frame_header_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfContainerError
            && issue.frame_index() == Some(0)
    ));

    let mut truncated_payload = Vec::new();
    write_ivf_header(
        &mut truncated_payload,
        &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1),
    )
    .unwrap();
    truncated_payload.extend_from_slice(&4u32.to_le_bytes());
    truncated_payload.extend_from_slice(&0u64.to_le_bytes());
    truncated_payload.push(0x01);

    let payload_error =
        DecodeContext::plan_bytes(&truncated_payload, DecodeOptions::default()).unwrap_err();
    assert!(matches!(
        payload_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfContainerError
            && issue.frame_index() == Some(0)
    ));
}

#[test]
fn malformed_ivf_container_and_frame_payload_are_transactional() {
    let truncated_header = b"DKIF";
    let parsed_container = parse_bitstream_partial(truncated_header);
    let container_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed_container, truncated_header.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        container_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfContainerError
    ));

    let bytes = ivf_with_payloads(&[&[0x05, OBU_CLOSED_LOOP_KEY]]);
    let parsed_frame = parse_bitstream_partial(&bytes);
    let frame_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed_frame, bytes.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        frame_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfFramePayloadError
            && issue.frame_index() == Some(0)
    ));
}

#[test]
fn malformed_later_ivf_payload_wins_over_earlier_unsupported_obu() {
    let unsupported = extended_obu(OBU_MSDO | 0x80, 0x03);
    let malformed = [0x05, OBU_CLOSED_LOOP_KEY];
    let bytes = ivf_with_payloads(&[&unsupported, &malformed]);

    let parsed = parse_bitstream_partial(&bytes);
    let parsed_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(
        parsed_error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfFramePayloadError
            && issue.frame_index() == Some(1)
    ));

    let error = DecodeContext::plan_bytes(&bytes, DecodeOptions::default()).unwrap_err();

    assert!(matches!(
        error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::IvfFramePayloadError
            && issue.frame_index() == Some(1)
    ));
}

#[test]
fn wrong_ivf_codec_preserves_byte_and_parsed_error_order() {
    let options =
        DecodeOptions::default().with_operating_point_selection(OperatingPointSelection::Global {
            ops_id: 0,
            op_index: 0,
        });
    for (payload, byte_kind) in [
        (
            obu(OBU_OPERATING_POINT_SET),
            DecodeSourceIssueKind::ObuPayloadParseError,
        ),
        (
            [5, OBU_CLOSED_LOOP_KEY],
            DecodeSourceIssueKind::IvfUnsupportedCodec,
        ),
    ] {
        let mut bytes = ivf_with_payloads(&[&payload]);
        bytes[8..12].copy_from_slice(b"AV01");
        let parsed = parse_bitstream_partial(&bytes);
        let input = DecodeStreamInput::new(&parsed, bytes.len() as u64);
        for (result, expected) in [
            (DecodeContext::plan_bytes(&bytes, options), byte_kind),
            (
                DecodeContext::plan_stream(input, options),
                DecodeSourceIssueKind::IvfUnsupportedCodec,
            ),
        ] {
            assert!(
                matches!(result, Err(DecodeError::MalformedSource { issue }) if issue.kind() == expected)
            );
        }
    }
}

#[test]
fn parsed_ivf_obu_limits_win_before_later_payload_errors() {
    let accepted = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
    ]
    .concat();
    let malformed = [0x05, OBU_CLOSED_LOOP_KEY];
    let bytes = ivf_with_payloads(&[&accepted, &malformed]);
    let parsed = parse_bitstream_partial(&bytes);

    let obu_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1))),
    )
    .unwrap_err();
    assert!(matches!(
        obu_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxObus
    ));

    let frame_candidates = [
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();
    let bytes = ivf_with_payloads(&[&frame_candidates, &malformed]);
    let parsed = parse_bitstream_partial(&bytes);
    let frame_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        frame_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));
}

#[test]
fn byte_ivf_record_limit_wins_over_earlier_unsupported_obu() {
    let unsupported = extended_obu(OBU_MSDO | 0x80, 0x03);
    let second = obu(OBU_TEMPORAL_DELIMITER);
    let bytes = ivf_with_payloads(&[&unsupported, &second]);

    let error = DecodeContext::plan_bytes(
        &bytes,
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();

    assert!(matches!(
        error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxIvfFrameRecords
    ));
}

#[test]
fn local_limits_reject_input_obus_ivf_records_and_frame_candidates() {
    let bytes = [
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();
    let parsed = parse_bitstream_partial(&bytes);

    let input_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_input_bytes(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        input_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxInputBytes
    ));

    let obu_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(2))),
    )
    .unwrap_err();
    assert!(matches!(
        obu_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxObus
    ));

    let ivf_bytes = ivf_with_payloads(&[&[], &[]]);
    let parsed_ivf = parse_bitstream_partial(&ivf_bytes);
    let ivf_record_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed_ivf, ivf_bytes.len() as u64),
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        ivf_record_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxIvfFrameRecords
    ));

    let frame_error = DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        frame_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));
}

#[test]
fn byte_planner_limits_reject_before_unbounded_traversal() {
    let malformed_second_obu = [0x01, OBU_TEMPORAL_DELIMITER, 0x05, OBU_CLOSED_LOOP_KEY];

    let input_error = DecodeContext::plan_bytes(
        &malformed_second_obu,
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_input_bytes(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        input_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxInputBytes
    ));

    let obu_error = DecodeContext::plan_bytes(
        &malformed_second_obu,
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1))),
    )
    .unwrap_err();
    assert!(matches!(
        obu_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxObus
    ));

    let ivf = ivf_with_payloads(&[&[], &[0x05, OBU_CLOSED_LOOP_KEY]]);
    let ivf_record_error = DecodeContext::plan_bytes(
        &ivf,
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        ivf_record_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxIvfFrameRecords
    ));

    let frames = [
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        &[0x05, OBU_CLOSED_LOOP_KEY][..],
    ]
    .concat();
    let frame_error = DecodeContext::plan_bytes(
        &frames,
        DecodeOptions::new(
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
        ),
    )
    .unwrap_err();
    assert!(matches!(
        frame_error,
        DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));
}

#[test]
fn a_stream_on_one_nonzero_extended_layer_is_planned() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        extended_obu(OBU_SEQUENCE_HEADER | 0x80, 0x01).as_slice(),
        extended_obu(OBU_CLOSED_LOOP_KEY | 0x80, 0x01).as_slice(),
    ]
    .concat();

    let parsed = plan(&bytes);
    let from_bytes = DecodeContext::plan_bytes(&bytes, DecodeOptions::default()).unwrap();
    for plan in [parsed, from_bytes] {
        assert_eq!(plan.frame_candidate_count(), 1);
        assert_eq!(plan.selected_layer().extended_layer_id().get(), 1);
    }
}

#[test]
fn unsupported_layers_and_obu_types_are_typed() {
    let cases = [
        (
            obu(OBU_MSDO | 0x01).to_vec(),
            DecodeUnsupportedReason::InvalidLayerScope,
        ),
        (
            extended_obu(OBU_MSDO | 0x80, 0x03).to_vec(),
            DecodeUnsupportedReason::InvalidLayerScope,
        ),
        (
            extended_obu(0x88, 0x00).to_vec(),
            DecodeUnsupportedReason::InvalidLayerScope,
        ),
        (
            extended_obu(0x90, 0x1F).to_vec(),
            DecodeUnsupportedReason::InvalidLayerScope,
        ),
        (
            extended_obu(0x84, 0x1F).to_vec(),
            DecodeUnsupportedReason::InvalidLayerScope,
        ),
    ];

    for (bytes, reason) in cases {
        let parsed = parse_bitstream_partial(&bytes);
        let parsed_error = DecodeContext::plan_stream(
            DecodeStreamInput::new(&parsed, bytes.len() as u64),
            DecodeOptions::default(),
        )
        .unwrap_err();

        let byte_error = DecodeContext::plan_bytes(&bytes, DecodeOptions::default()).unwrap_err();
        for error in [parsed_error, byte_error] {
            assert!(matches!(
                error,
                DecodeError::UnsupportedStructure {
                    unsupported
                } if unsupported.reason() == reason
                    && unsupported.rule_id() == UNSUPPORTED_FEATURE_RULE_ID
                    && unsupported.feature_id() == DECODE_STREAM_STATE_FEATURE_ID
            ));
        }
    }

    for accepted_msdo in [
        obu(OBU_MSDO).to_vec(),
        extended_obu(OBU_MSDO | 0x80, 0x1F).to_vec(),
    ] {
        let plan = DecodeContext::plan_bytes(&accepted_msdo, DecodeOptions::default()).unwrap();
        assert_eq!(plan.obu_count(), 1);
        assert_eq!(
            plan.obus().next().unwrap().role(),
            DecodePlannedObuRole::Global
        );
    }
}

fn replanned(
    units: &[(SourceBytes<'_>, Option<DecodeIvfFrameContext>)],
) -> (Vec<DecodePlannedObu>, Vec<DecodePlannedObu>) {
    let mut scan = CandidateScan::new(&DecodeOptions::default());
    let (mut candidates, mut continuations) = (Vec::new(), Vec::new());
    for &(bytes, frame) in units {
        while let Some(candidate) = scan
            .next(bytes, frame, crate::DecodeLimits::default())
            .unwrap()
        {
            continuations.extend(tile_group_continuations(bytes, &candidate));
            candidates.push(candidate);
        }
    }
    (candidates, continuations)
}

#[test]
fn the_decode_pass_replans_the_planned_candidates_and_continuations() {
    let key = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &obu(OBU_SEQUENCE_HEADER),
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x80),
        &obu(OBU_PADDING),
        &extended_obu(OBU_PADDING | 0x80, 0x1f),
        &extended_obu(OBU_PADDING | 0x80, 0x21),
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x00),
        &obu(OBU_RESERVED_26),
    ]
    .concat();
    let inter = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &obu_with_payload(OBU_REGULAR_TILE_GROUP, 0x80),
        &obu_with_payload(OBU_REGULAR_TILE_GROUP, 0x80),
        &obu_with_payload(OBU_REGULAR_TILE_GROUP, 0x00),
    ]
    .concat();
    let ivf = ivf_with_payloads(&[&key, &[], &inter]);
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(&ivf) else {
        unreachable!("IVF input");
    };
    let records: Vec<_> = parsed
        .frames
        .iter()
        .map(|frame| {
            (
                SourceBytes::new(frame.frame.payload, frame.frame.payload_offset.get()),
                Some(ivf_frame_context(frame.frame)),
            )
        })
        .collect();
    let annex_b = [key, inter].concat();
    for (bytes, units) in [
        (ivf.as_slice(), records),
        (annex_b.as_slice(), vec![(annex_b.as_slice().into(), None)]),
    ] {
        let plan = plan_bytes(bytes);
        let (candidates, continuations) = replanned(&units);
        assert_eq!(candidates.len(), 3);
        assert_eq!(continuations.len(), 2);
        assert!(candidates.iter().eq(plan.frame_candidates_all()));
        assert!(
            continuations
                .iter()
                .eq(plan.obus().filter(|obu| obu.role().is_frame_continuation()))
        );
    }
}

#[test]
fn continuations_stop_at_the_first_different_layer_or_frame() {
    let first = obu_with_payload(OBU_REGULAR_TILE_GROUP, 0x80);
    let continuation = obu_with_payload(OBU_REGULAR_TILE_GROUP, 0);
    let plan = plan(&first);
    let candidate = plan.obus().next().unwrap();
    for boundary in [
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 1, 0][..], // extended layer 1
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0],  // embedded layer 1
        &obu_with_payload(OBU_REGULAR_TILE_GROUP | 1, 0), // temporal layer 1
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 0x1f, 0],  // invalid global scope
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0),
        &first,
        &[0xff], // invalid length before the next group
    ] {
        let bytes = [first.as_slice(), boundary, &continuation].concat();
        assert_eq!(
            tile_group_continuations(bytes.as_slice().into(), candidate).count(),
            0
        );
    }
}

#[test]
fn non_base_embedded_obus_are_planned_and_filtered_with_continuations() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x00, 0x80],
        &[0x03, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0x80],
        &[0x03, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0x00],
    ]
    .concat();

    let all_plan = plan(&bytes);
    assert_eq!(all_plan.frame_candidate_count(), 2);
    let conts: Vec<_> =
        tile_group_continuations(bytes.as_slice().into(), all_plan.obus().nth(3).unwrap())
            .collect();
    assert_eq!(conts.len(), 1);
    assert_eq!(conts[0].header().embedded_layer_id.get(), 1);

    let base_options =
        DecodeOptions::default().with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY);
    let base_plan = DecodeContext::plan_bytes(&bytes, base_options).unwrap();
    let roles: Vec<_> = base_plan.obus().map(DecodePlannedObu::role).collect();
    assert_eq!(
        roles,
        [
            DecodePlannedObuRole::Global,
            DecodePlannedObuRole::SelectedLayerState,
            DecodePlannedObuRole::FrameCandidate,
            DecodePlannedObuRole::UnselectedLayer,
            DecodePlannedObuRole::UnselectedLayer,
        ]
    );

    let filter = ActiveLayerFilter::new(
        TemporalLayerSelection::Target(TemporalLayerId::from_bits(1)),
        EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(1)),
    );
    assert!(filter.is_layer_selected(EmbeddedLayerId::from_bits(0), TemporalLayerId::from_bits(0)));
    assert!(!filter.is_layer_output(EmbeddedLayerId::from_bits(0), TemporalLayerId::from_bits(0)));
    assert!(filter.is_layer_output(EmbeddedLayerId::from_bits(1), TemporalLayerId::from_bits(1)));
}

#[test]
fn multiple_extended_layers_plan_and_filter_independently() {
    let bytes = [
        &[0x01, 0x08][..],
        &[0x02, 0x84, 0x03][..],
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x03, 0x80][..],
        &[0x02, 0x84, 0x07][..],
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x07, 0x80][..],
    ]
    .concat();

    let all_plan = plan(&bytes);
    assert_eq!(all_plan.frame_candidate_count(), 2);
    assert_eq!(all_plan.selected_layer().extended_layer_id().get(), 3);

    let roles: Vec<_> = all_plan.obus().map(DecodePlannedObu::role).collect();
    assert_eq!(
        roles,
        [
            DecodePlannedObuRole::Global,
            DecodePlannedObuRole::SelectedLayerState,
            DecodePlannedObuRole::FrameCandidate,
            DecodePlannedObuRole::SelectedLayerState,
            DecodePlannedObuRole::FrameCandidate,
        ]
    );
    let hdr_td = all_plan.obus().next().unwrap().header();
    assert_eq!(
        hdr_td.extended_layer_id,
        splot_core::types::GLOBAL_XLAYER_ID
    );
    assert_eq!(
        all_plan
            .obus()
            .nth(1)
            .unwrap()
            .header()
            .extended_layer_id
            .get(),
        3
    );
    assert_eq!(
        all_plan
            .obus()
            .nth(3)
            .unwrap()
            .header()
            .extended_layer_id
            .get(),
        7
    );

    let only_7 = DecodeContext::plan_bytes(
        &bytes,
        DecodeOptions::default().with_extended_layer_selection(ExtendedLayerSelection::Target(
            ExtendedLayerId::from_bits(7),
        )),
    )
    .unwrap();
    assert_eq!(only_7.frame_candidate_count(), 1);
    assert_eq!(only_7.selected_layer().extended_layer_id().get(), 7);
    assert_eq!(
        only_7.obus().nth(1).unwrap().role(),
        DecodePlannedObuRole::UnselectedLayer
    );
    assert_eq!(
        only_7.obus().nth(2).unwrap().role(),
        DecodePlannedObuRole::UnselectedLayer
    );
    assert_eq!(
        only_7.obus().nth(4).unwrap().role(),
        DecodePlannedObuRole::FrameCandidate
    );

    for bad in [
        ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(31)),
        ExtendedLayerSelection::OutputMask(0),
        ExtendedLayerSelection::OutputMask(1u32 << 31),
    ] {
        assert!(matches!(
            DecodeContext::plan_bytes(
                &bytes,
                DecodeOptions::default().with_extended_layer_selection(bad),
            ),
            Err(DecodeError::InvalidExtendedSelection { .. })
        ));
    }
}
