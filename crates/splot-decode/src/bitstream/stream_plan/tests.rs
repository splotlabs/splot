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

fn plan_with(bytes: &[u8], options: &DecodeOptions) -> Result<DecodeStreamPlan> {
    let parsed = parse_bitstream_partial(bytes);
    DecodeContext::plan_stream(
        DecodeStreamInput::new(&parsed, bytes.len() as u64),
        *options,
    )
}

fn plan_both(bytes: &[u8], options: &DecodeOptions) -> DecodeStreamPlan {
    let from_stream = plan_with(bytes, options).unwrap();
    let from_bytes = DecodeContext::plan_bytes(bytes, *options).unwrap();
    assert_eq!(from_bytes, from_stream);
    from_stream
}

fn plan(bytes: &[u8]) -> DecodeStreamPlan {
    plan_both(bytes, &DecodeOptions::default())
}

fn assert_limit(err: &DecodeError, expected: DecodeLimitName) {
    assert!(
        matches!(err, DecodeError::Limit { source } if source.name() == expected),
        "expected {expected:?}, got {err:?}"
    );
}

fn assert_malformed(
    err: &DecodeError,
    expected: DecodeSourceIssueKind,
    offset: Option<ByteOffset>,
    frame: Option<usize>,
) {
    assert!(
        matches!(
            err,
            DecodeError::MalformedSource { issue }
                if issue.kind() == expected
                    && (offset.is_none() || issue.offset() == offset)
                    && (frame.is_none() || issue.frame_index() == frame)
        ),
        "expected {expected:?} ({offset:?}, {frame:?}), got {err:?}"
    );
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
fn raw_annex_b_and_non_frame_roles() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_PADDING).as_slice(),
    ]
    .concat();
    let p = plan(&bytes);
    let obus: Vec<_> = p.obus().collect();
    assert_eq!(p.format(), BitstreamFormat::AnnexB);
    assert_eq!(p.selected_layer(), DecodeLayerSelection::default());
    assert_eq!(p.input_len_bytes(), bytes.len() as u64);
    assert_eq!(p.obu_count(), 4);
    assert_eq!(p.frame_candidate_count(), 1);
    assert_eq!(p.frame_candidates_all().count(), 1);
    assert_eq!(obus[0].index(), 0);
    assert_eq!(obus[0].offset(), ByteOffset::new(1));
    assert_eq!(obus[2].payload_len(), 0);
    assert_eq!(
        obus.iter().map(|o| o.role()).collect::<Vec<_>>(),
        [
            DecodePlannedObuRole::Global,
            DecodePlannedObuRole::SelectedLayerState,
            DecodePlannedObuRole::FrameCandidate,
            DecodePlannedObuRole::Global,
        ]
    );
    assert!(
        obus.iter()
            .all(|o| o.source_kind() == DecodeObuSourceKind::AnnexB && o.ivf_frame().is_none())
    );

    for (local, global) in [
        (
            obu(OBU_OPERATING_POINT_SET),
            extended_obu(OBU_OPERATING_POINT_SET | 0x80, 0x1F),
        ),
        (
            obu(OBU_ATLAS_SEGMENT),
            extended_obu(OBU_ATLAS_SEGMENT | 0x80, 0x1F),
        ),
        (
            obu(OBU_LAYER_CONFIGURATION_RECORD),
            extended_obu(OBU_LAYER_CONFIGURATION_RECORD | 0x80, 0x1F),
        ),
    ] {
        let stream = [
            obu(OBU_TEMPORAL_DELIMITER).as_slice(),
            &local,
            &global,
            &obu(OBU_SEQUENCE_HEADER),
            &obu(OBU_CLOSED_LOOP_KEY),
        ]
        .concat();
        let p = plan(&stream);
        let roles: Vec<_> = p.obus().map(DecodePlannedObu::role).collect();
        assert_eq!(p.obu_count(), 5);
        assert_eq!(p.frame_candidate_count(), 1);
        assert_eq!(
            roles,
            [
                DecodePlannedObuRole::Global,
                DecodePlannedObuRole::SelectedLayerState,
                DecodePlannedObuRole::Global,
                DecodePlannedObuRole::SelectedLayerState,
                DecodePlannedObuRole::FrameCandidate,
            ]
        );
    }

    assert_eq!(
        plan(&obu(OBU_METADATA_SHORT))
            .obus()
            .next()
            .map(DecodePlannedObu::role),
        Some(DecodePlannedObuRole::SelectedLayerState)
    );
}

#[test]
fn non_base_temporal_filtering_limits_and_eof() {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER | 0x01).as_slice(),
        &obu(OBU_CLOSED_LOOP_KEY),
        &obu(OBU_REGULAR_TILE_GROUP | 0x01),
        &obu(OBU_METADATA_SHORT | 0x01),
    ]
    .concat();
    let base_options =
        DecodeOptions::default().with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY);
    let p = plan_both(&bytes, &base_options);
    let obus: Vec<_> = p.obus().collect();
    assert_eq!(
        p.selected_layer(),
        DecodeLayerSelection::default().with_temporal_selection(TemporalLayerSelection::BASE_ONLY)
    );
    assert_eq!(p.obu_count(), 4);
    assert_eq!(p.frame_candidate_count(), 1);
    assert_eq!(
        obus.iter().map(|o| o.role()).collect::<Vec<_>>(),
        [
            DecodePlannedObuRole::Global,
            DecodePlannedObuRole::FrameCandidate,
            DecodePlannedObuRole::UnselectedLayer,
            DecodePlannedObuRole::UnselectedLayer,
        ]
    );

    let two = [
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        &obu(OBU_REGULAR_TILE_GROUP | 0x01),
    ]
    .concat();
    let base_limited = DecodeOptions::new(
        DecodeLimits::unlimited()
            .with_max_obus(DecodeLimitThreshold::Max(2))
            .with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
    )
    .with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY);
    assert_eq!(plan_both(&two, &base_limited).frame_candidate_count(), 1);

    let all_limited = DecodeOptions::new(
        DecodeLimits::unlimited()
            .with_max_obus(DecodeLimitThreshold::Max(2))
            .with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
    );
    assert_limit(
        &DecodeContext::plan_bytes(&two, all_limited).unwrap_err(),
        DecodeLimitName::MaxFramesToDecode,
    );
    let one_obu =
        DecodeOptions::new(DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1)));
    assert_limit(
        &DecodeContext::plan_bytes(&two, one_obu).unwrap_err(),
        DecodeLimitName::MaxObus,
    );
    assert_limit(
        &plan_with(&two, &one_obu).unwrap_err(),
        DecodeLimitName::MaxObus,
    );

    let trailing_eof = [
        obu(OBU_REGULAR_TILE_GROUP | 0x01).as_slice(),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]
    .concat();
    assert_malformed(
        &DecodeContext::plan_bytes(&trailing_eof, DecodeOptions::default()).unwrap_err(),
        DecodeSourceIssueKind::AnnexBParseError,
        None,
        None,
    );
    assert_malformed(
        &plan_with(&trailing_eof, &DecodeOptions::default()).unwrap_err(),
        DecodeSourceIssueKind::AnnexBParseError,
        None,
        None,
    );
}

#[test]
fn reserved_obus_and_frame_candidates_and_continuations() {
    let bytes = [
        [0x02, 0x00, 0x80].as_slice(),
        &obu(OBU_TEMPORAL_DELIMITER),
        &extended_obu(OBU_RESERVED_26 | 0x80, 0x20),
        &obu(OBU_SEQUENCE_HEADER),
        &[0x02, OBU_RESERVED_31, 0x80],
        &obu(OBU_CLOSED_LOOP_KEY),
    ]
    .concat();
    let p = plan(&bytes);
    let obus: Vec<_> = p.obus().collect();
    assert_eq!(p.obu_count(), 6);
    assert_eq!(p.frame_candidate_count(), 1);
    assert_eq!(obus[0].payload_len(), 1);
    for idx in [0, 2, 4] {
        assert_eq!(obus[idx].role(), DecodePlannedObuRole::Global);
        assert!(obus[idx].header().obu_type.is_reserved());
    }
    assert_limit(
        &DecodeContext::plan_bytes(
            &bytes,
            DecodeOptions::new(
                DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(5)),
            ),
        )
        .unwrap_err(),
        DecodeLimitName::MaxObus,
    );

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
        let p = plan(&obu(header));
        assert_eq!(p.frame_candidate_count(), 1, "header {header:#04x}");
        let got = p.obus().next().unwrap().role();
        assert_eq!(got, role, "header {header:#04x}");
        assert!(got.is_frame_candidate());
    }

    let split = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &obu(OBU_SEQUENCE_HEADER),
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x80),
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0x00),
    ]
    .concat();
    let p = plan(&split);
    assert_eq!(p.frame_candidate_count(), 1);
    assert_eq!(
        p.obus().nth(3).unwrap().role(),
        DecodePlannedObuRole::FrameContinuation
    );
    assert!(p.obus().nth(3).unwrap().role().is_frame_continuation());
}

#[test]
fn ivf_plan_warnings_malformed_and_error_precedence() {
    let first = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &obu(OBU_SEQUENCE_HEADER),
    ]
    .concat();
    let second = obu(OBU_CLOSED_LOOP_KEY);
    let mut with_tail = ivf_with_payloads(&[&first, &second]);
    with_tail.push(0xAA);
    let p = plan(&with_tail);
    let obus: Vec<_> = p.obus().collect();
    assert_eq!(p.format(), BitstreamFormat::Ivf);
    assert_eq!(p.source_warnings().len(), 1);
    assert_eq!(
        p.source_warnings()[0].kind(),
        DecodeSourceIssueKind::IvfWarning
    );
    assert_eq!(obus.len(), 3);
    assert_eq!(obus[0].source_kind(), DecodeObuSourceKind::Ivf);
    let f0 = obus[0].ivf_frame().unwrap();
    assert_eq!(
        (f0.frame_index(), f0.pts(), f0.frame_payload_offset()),
        (0, 0, ByteOffset::new(44))
    );
    assert_eq!(obus[0].offset(), ByteOffset::new(45));
    let f1 = obus[2].ivf_frame().unwrap();
    assert_eq!((f1.frame_index(), f1.pts()), (1, 10));

    let raw_bad = [0x01, OBU_TEMPORAL_DELIMITER, 0x05, OBU_CLOSED_LOOP_KEY];
    let ivf_bad = ivf_with_payloads(&[&[0x05, OBU_CLOSED_LOOP_KEY]]);
    let ivf_later_bad = ivf_with_payloads(&[
        &extended_obu(OBU_MSDO | 0x80, 0x03),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]);
    for (input, kind, offset, frame) in [
        (
            raw_bad.as_slice(),
            DecodeSourceIssueKind::AnnexBParseError,
            Some(ByteOffset::new(3)),
            None,
        ),
        (
            b"DKIF".as_slice(),
            DecodeSourceIssueKind::IvfContainerError,
            None,
            None,
        ),
        (
            ivf_bad.as_slice(),
            DecodeSourceIssueKind::IvfFramePayloadError,
            None,
            Some(0),
        ),
        (
            ivf_later_bad.as_slice(),
            DecodeSourceIssueKind::IvfFramePayloadError,
            None,
            Some(1),
        ),
    ] {
        assert_malformed(
            &DecodeContext::plan_bytes(input, DecodeOptions::default()).unwrap_err(),
            kind,
            offset,
            frame,
        );
        assert_malformed(
            &plan_with(input, &DecodeOptions::default()).unwrap_err(),
            kind,
            offset,
            frame,
        );
    }

    let mut trunc_hdr = Vec::new();
    write_ivf_header(&mut trunc_hdr, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
    trunc_hdr.push(0xAA);
    let mut trunc_payload = Vec::new();
    write_ivf_header(
        &mut trunc_payload,
        &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1),
    )
    .unwrap();
    trunc_payload.extend_from_slice(&4u32.to_le_bytes());
    trunc_payload.extend_from_slice(&0u64.to_le_bytes());
    trunc_payload.push(0x01);
    for input in [&trunc_hdr, &trunc_payload] {
        assert_malformed(
            &DecodeContext::plan_bytes(input, DecodeOptions::default()).unwrap_err(),
            DecodeSourceIssueKind::IvfContainerError,
            None,
            Some(0),
        );
    }

    let ops_opt =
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
        assert_malformed(
            &DecodeContext::plan_bytes(&bytes, ops_opt).unwrap_err(),
            byte_kind,
            None,
            None,
        );
        assert_malformed(
            &plan_with(&bytes, &ops_opt).unwrap_err(),
            DecodeSourceIssueKind::IvfUnsupportedCodec,
            None,
            None,
        );
    }
}

#[test]
fn planner_limits_enforced_for_stream_and_bytes() {
    let raw = [
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        &obu(OBU_CLOSED_LOOP_KEY),
        &obu(OBU_CLOSED_LOOP_KEY),
    ]
    .concat();
    let ivf_empty = ivf_with_payloads(&[&[], &[]]);
    let ivf_bad_tail = ivf_with_payloads(&[
        &[
            obu(OBU_TEMPORAL_DELIMITER).as_slice(),
            &obu(OBU_SEQUENCE_HEADER),
        ]
        .concat(),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]);
    let ivf_frames_bad = ivf_with_payloads(&[
        &[
            obu(OBU_CLOSED_LOOP_KEY).as_slice(),
            &obu(OBU_CLOSED_LOOP_KEY),
        ]
        .concat(),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]);
    let ivf_unsupported = ivf_with_payloads(&[
        &extended_obu(OBU_MSDO | 0x80, 0x03),
        &obu(OBU_TEMPORAL_DELIMITER),
    ]);
    let raw_malformed = [0x01, OBU_TEMPORAL_DELIMITER, 0x05, OBU_CLOSED_LOOP_KEY];
    let raw_frames_malformed = [
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        &obu(OBU_CLOSED_LOOP_KEY),
        &[0x05, OBU_CLOSED_LOOP_KEY],
    ]
    .concat();

    let both_cases: &[(&[u8], DecodeLimits, DecodeLimitName)] = &[
        (
            &raw,
            DecodeLimits::unlimited().with_max_input_bytes(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxInputBytes,
        ),
        (
            &raw,
            DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(2)),
            DecodeLimitName::MaxObus,
        ),
        (
            &raw,
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxFramesToDecode,
        ),
        (
            &ivf_empty,
            DecodeLimits::unlimited().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxIvfFrameRecords,
        ),
        (
            &ivf_bad_tail,
            DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxObus,
        ),
        (
            &ivf_frames_bad,
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxFramesToDecode,
        ),
    ];
    for &(input, limits, name) in both_cases {
        let opts = DecodeOptions::new(limits);
        assert_limit(&DecodeContext::plan_bytes(input, opts).unwrap_err(), name);
        assert_limit(&plan_with(input, &opts).unwrap_err(), name);
    }

    let byte_only_cases: &[(&[u8], DecodeLimits, DecodeLimitName)] = &[
        (
            &ivf_unsupported,
            DecodeLimits::unlimited().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxIvfFrameRecords,
        ),
        (
            &raw_malformed,
            DecodeLimits::unlimited().with_max_input_bytes(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxInputBytes,
        ),
        (
            &raw_malformed,
            DecodeLimits::unlimited().with_max_obus(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxObus,
        ),
        (
            &raw_frames_malformed,
            DecodeLimits::unlimited().with_max_frames_to_decode(DecodeLimitThreshold::Max(1)),
            DecodeLimitName::MaxFramesToDecode,
        ),
    ];
    for &(input, limits, name) in byte_only_cases {
        assert_limit(
            &DecodeContext::plan_bytes(input, DecodeOptions::new(limits)).unwrap_err(),
            name,
        );
    }
}

#[test]
fn layer_scopes_msdo_and_invalid_selections() {
    let nonzero_xlayer = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &extended_obu(OBU_SEQUENCE_HEADER | 0x80, 0x01),
        &extended_obu(OBU_CLOSED_LOOP_KEY | 0x80, 0x01),
    ]
    .concat();
    let p = plan(&nonzero_xlayer);
    assert_eq!(p.frame_candidate_count(), 1);
    assert_eq!(p.selected_layer().extended_layer_id().get(), 1);

    for bytes in [
        obu(OBU_MSDO | 0x01).to_vec(),
        extended_obu(OBU_MSDO | 0x80, 0x03).to_vec(),
        extended_obu(0x88, 0x00).to_vec(),
        extended_obu(0x90, 0x1F).to_vec(),
        extended_obu(0x84, 0x1F).to_vec(),
    ] {
        for err in [
            plan_with(&bytes, &DecodeOptions::default()).unwrap_err(),
            DecodeContext::plan_bytes(&bytes, DecodeOptions::default()).unwrap_err(),
        ] {
            assert!(matches!(
                err,
                DecodeError::UnsupportedStructure { unsupported }
                    if unsupported.reason() == DecodeUnsupportedReason::InvalidLayerScope
                        && unsupported.rule_id() == UNSUPPORTED_FEATURE_RULE_ID
                        && unsupported.feature_id() == DECODE_STREAM_STATE_FEATURE_ID
            ));
        }
    }

    for accepted_msdo in [
        obu(OBU_MSDO).to_vec(),
        extended_obu(OBU_MSDO | 0x80, 0x1F).to_vec(),
    ] {
        let p = plan(&accepted_msdo);
        assert_eq!(p.obu_count(), 1);
        assert_eq!(
            p.obus().next().unwrap().role(),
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
fn replan_and_continuation_boundaries() {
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
        let p = plan(bytes);
        let (candidates, continuations) = replanned(&units);
        assert_eq!((candidates.len(), continuations.len()), (3, 2));
        assert!(candidates.iter().eq(p.frame_candidates_all()));
        assert!(
            continuations
                .iter()
                .eq(p.obus().filter(|o| o.role().is_frame_continuation()))
        );
    }

    let first = obu_with_payload(OBU_REGULAR_TILE_GROUP, 0x80);
    let cont = obu_with_payload(OBU_REGULAR_TILE_GROUP, 0);
    let candidate = plan(&first).obus().next().unwrap().clone();
    for boundary in [
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 1, 0][..],
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0],
        &obu_with_payload(OBU_REGULAR_TILE_GROUP | 1, 0),
        &[3, OBU_REGULAR_TILE_GROUP | 0x80, 0x1f, 0],
        &obu_with_payload(OBU_CLOSED_LOOP_KEY, 0),
        &first,
        &[0xff],
    ] {
        let bytes = [first.as_slice(), boundary, &cont].concat();
        assert_eq!(
            tile_group_continuations(bytes.as_slice().into(), &candidate).count(),
            0
        );
    }
}

#[test]
fn embedded_and_extended_layer_planning_and_filtering() {
    let embedded = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        &obu(OBU_SEQUENCE_HEADER),
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x00, 0x80],
        &[0x03, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0x80],
        &[0x03, OBU_REGULAR_TILE_GROUP | 0x80, 0x20, 0x00],
    ]
    .concat();
    let all_plan = plan(&embedded);
    assert_eq!(all_plan.frame_candidate_count(), 2);
    let conts: Vec<_> =
        tile_group_continuations(embedded.as_slice().into(), all_plan.obus().nth(3).unwrap())
            .collect();
    assert_eq!(conts.len(), 1);
    assert_eq!(conts[0].header().embedded_layer_id.get(), 1);

    let base_plan = plan_both(
        &embedded,
        &DecodeOptions::default().with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY),
    );
    assert_eq!(
        base_plan
            .obus()
            .map(DecodePlannedObu::role)
            .collect::<Vec<_>>(),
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

    let multi_x = [
        &[0x01, 0x08][..],
        &[0x02, 0x84, 0x03],
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x03, 0x80],
        &[0x02, 0x84, 0x07],
        &[0x03, OBU_CLOSED_LOOP_KEY | 0x80, 0x07, 0x80],
    ]
    .concat();
    let all_x = plan(&multi_x);
    assert_eq!(all_x.frame_candidate_count(), 2);
    assert_eq!(all_x.selected_layer().extended_layer_id().get(), 3);
    assert_eq!(
        all_x.obus().next().unwrap().header().extended_layer_id,
        splot_core::types::GLOBAL_XLAYER_ID
    );
    assert_eq!(
        all_x
            .obus()
            .nth(1)
            .unwrap()
            .header()
            .extended_layer_id
            .get(),
        3
    );
    assert_eq!(
        all_x
            .obus()
            .nth(3)
            .unwrap()
            .header()
            .extended_layer_id
            .get(),
        7
    );

    let only_7 = plan_both(
        &multi_x,
        &DecodeOptions::default().with_extended_layer_selection(ExtendedLayerSelection::Target(
            ExtendedLayerId::from_bits(7),
        )),
    );
    assert_eq!(only_7.frame_candidate_count(), 1);
    assert_eq!(only_7.selected_layer().extended_layer_id().get(), 7);
    assert_eq!(
        only_7.obus().nth(1).unwrap().role(),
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
                &multi_x,
                DecodeOptions::default().with_extended_layer_selection(bad),
            ),
            Err(DecodeError::InvalidExtendedSelection { .. })
        ));
    }
}
