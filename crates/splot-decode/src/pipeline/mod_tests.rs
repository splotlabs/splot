// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::bitstream::byte_stream::{SourceBytes, UnitSource, plan_byte_stream, runtime_obus};
use crate::test_support::empty_avmenc_ivf;
use crate::test_support::sha256::picture_digest;
use crate::{DecodeContext, DecodeRuntimeConfig};
use splot_core::bitio::BitReader;
use splot_core::headers::tile_group::RecordedFrameHeaderBits;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_parallel::ThreadCount;

const MULTIPLE_TILE_GROUP_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2tile-2group-intra-128x64-q80.ivf"
);
const DEFAULT_QM_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-qm-intra-64x64.ivf");
const OUTPUT_EFFECT_CI_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf");
const DEFAULT_QM_AVM_DIGEST: &str =
    "a3a64b8df33017ea9c6c54b94bc54f6694e7ccb5e00edade7d00208de09a14b4";

const OBU_SEQUENCE_HEADER: u8 = 0x04;
const OBU_TEMPORAL_DELIMITER: u8 = 0x08;
const OBU_CLOSED_LOOP_KEY: u8 = 0x10;
const OBU_REGULAR_TILE_GROUP: u8 = 0x1C;
const OBU_REGULAR_TIP: u8 = 0x38;
const OBU_OPERATING_POINT_SET: u8 = 0x48;
const OBU_FILM_GRAIN: u8 = 0x5C;
const OBU_RESERVED_26: u8 = 0x68;

fn obu(header: u8) -> [u8; 2] {
    [0x01, header]
}

fn annexb_obus(bytes: &[u8]) -> Vec<ObuEnvelope<'_>> {
    let parsed = parse_bitstream_partial(bytes);
    assert!(matches!(parsed, ParsedBitstream::AnnexB(_)));
    let ParsedBitstream::AnnexB(parsed) = parsed else {
        return Vec::new();
    };
    assert!(parsed.error.is_none());
    parsed.obus
}

fn recorded_header(byte: u8, bit_len: u64) -> splot_core::Result<RecordedFrameHeaderBits> {
    let bytes = [byte];
    let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
    RecordedFrameHeaderBits::record(&mut reader, bit_len)
}

fn long_term_frame(
    obu_type: ObuType,
    long_term_id: u32,
    hidden: bool,
    frame_index: usize,
) -> InBandLongTermFrame {
    InBandLongTermFrame {
        obu_type,
        long_term_id,
        hidden,
        frame_index,
    }
}

fn unsupported_reason<T>(result: Result<T>) -> Option<&'static str> {
    match result {
        Err(DecodeError::UnsupportedFeature { unsupported }) => Some(unsupported.reason()),
        _ => None,
    }
}

#[test]
fn every_output_adapter_rejects_invalid_frame_effects_in_the_shared_pipeline()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut bytes = OUTPUT_EFFECT_CI_FIXTURE.to_vec();
    let payload_offset = match parse_bitstream_partial(&bytes) {
        ParsedBitstream::Ivf(ivf) => ivf
            .frames
            .iter()
            .flat_map(|frame| &frame.obus)
            .find(|obu| obu.header.obu_type == ObuType::ContentInterpretation)
            .and_then(|obu| usize::try_from(obu.payload_offset().get()).ok()),
        ParsedBitstream::AnnexB(_) => None,
    };
    let payload_offset = payload_offset.ok_or("fixture lacks content interpretation")?;
    bytes[payload_offset] |= 0b01;
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
    let results = [
        (
            "hash",
            context
                .decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
                .map(drop),
        ),
        (
            "raw",
            context.decode_raw_bytes(&bytes, DecodeOptions::default(), Vec::new()),
        ),
        (
            "y4m",
            context.decode_y4m_bytes(&bytes, DecodeOptions::default(), Vec::new()),
        ),
    ];
    for (adapter, result) in results {
        let Err(DecodeError::UnsupportedFeature { unsupported }) = result else {
            return Err(format!("{adapter} output bypassed the shared effect validation").into());
        };
        assert_eq!(
            (unsupported.reason(), unsupported.byte_offset()),
            ("content_interpretation_reserved_bits", None),
            "{adapter} output reported a wrong reason or a false offset"
        );
    }
    Ok(())
}

#[test]
fn in_band_long_term_prelude_accepts_hidden_clk_then_olk_in_sequential_slots() {
    let prelude = InBandLongTermPrelude {
        frames: vec![
            long_term_frame(ObuType::ClosedLoopKey, 3, true, 4),
            long_term_frame(ObuType::OpenLoopKey, 7, true, 6),
        ],
    };
    let result = prelude.validate_required_with(&[3, 7], ByteOffset::new(20), |id, index| {
        (id, index) == (3, 4) || (id, index) == (7, 6)
    });
    assert!(result.is_ok());
}

#[test]
fn in_band_long_term_prelude_rejects_missing_or_visible_reference() {
    let missing = InBandLongTermPrelude::default().validate_required_with(
        &[3],
        ByteOffset::new(20),
        |_, _| true,
    );
    assert_eq!(
        unsupported_reason(missing),
        Some("random_access_long_term_reference_missing")
    );
    let visible = InBandLongTermPrelude {
        frames: vec![long_term_frame(ObuType::ClosedLoopKey, 3, false, 4)],
    }
    .validate_required_with(&[3], ByteOffset::new(20), |_, _| true);
    assert_eq!(
        unsupported_reason(visible),
        Some("random_access_long_term_reference_visible")
    );
}

#[test]
fn in_band_long_term_prelude_rejects_overwritten_slot_and_clk_after_olk() {
    let overwritten = InBandLongTermPrelude {
        frames: vec![long_term_frame(ObuType::ClosedLoopKey, 3, true, 4)],
    }
    .validate_required_with(&[3], ByteOffset::new(20), |_, _| false);
    assert_eq!(
        unsupported_reason(overwritten),
        Some("random_access_long_term_reference_slot_unavailable")
    );
    let wrong_order = InBandLongTermPrelude {
        frames: vec![
            long_term_frame(ObuType::OpenLoopKey, 7, true, 6),
            long_term_frame(ObuType::ClosedLoopKey, 3, true, 4),
        ],
    }
    .validate_required_with(&[3, 7], ByteOffset::new(20), |_, _| true);
    assert_eq!(
        unsupported_reason(wrong_order),
        Some("random_access_long_term_reference_order")
    );
}

#[test]
fn in_band_long_term_prelude_does_not_cross_temporal_unit_boundary() {
    let mut prelude = InBandLongTermPrelude {
        frames: vec![long_term_frame(ObuType::ClosedLoopKey, 3, true, 4)],
    };
    prelude.begin_frame(true);
    let result = prelude.validate_required_with(&[3], ByteOffset::new(20), |_, _| true);
    assert_eq!(
        unsupported_reason(result),
        Some("random_access_long_term_reference_missing")
    );
}

#[test]
fn continuation_prefix_locates_structure_with_and_without_header_copy()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let recorded = recorded_header(0xa0, 4)?;
    let no_copy = [0x02, OBU_CLOSED_LOOP_KEY, 0x00];
    let no_copy_envelope = annexb_obus(&no_copy)[0];
    assert!(matches!(
        continuation_structure_start_bits(no_copy_envelope, &recorded),
        Ok(2)
    ));
    let matching_copy = [0x02, OBU_CLOSED_LOOP_KEY, 0x68];
    let matching_copy_envelope = annexb_obus(&matching_copy)[0];
    assert!(matches!(
        continuation_structure_start_bits(matching_copy_envelope, &recorded),
        Ok(6)
    ));
    Ok(())
}

#[test]
fn continuation_prefix_rejects_mismatch_and_eof_in_header_copy()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let one_bit_header = recorded_header(0x80, 1)?;
    let mismatch = [0x02, OBU_CLOSED_LOOP_KEY, 0x40];
    let mismatch_envelope = annexb_obus(&mismatch)[0];
    assert!(continuation_structure_start_bits(mismatch_envelope, &one_bit_header).is_err());
    let byte_header = recorded_header(0x80, 8)?;
    let truncated = [0x02, OBU_CLOSED_LOOP_KEY, 0x60];
    let truncated_envelope = annexb_obus(&truncated)[0];
    assert!(continuation_structure_start_bits(truncated_envelope, &byte_header).is_err());
    Ok(())
}

#[test]
fn multiple_tile_groups_decode_bit_exact() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let options = DecodeOptions::default();
    let plan = DecodeContext::plan_bytes(MULTIPLE_TILE_GROUP_FIXTURE, options)?;
    assert_eq!(plan.frame_candidate_count(), 1);
    let decoded = decode_frame_from_plan(MULTIPLE_TILE_GROUP_FIXTURE, &options)?;
    let PipelineDecodedFrame::Eight(frame) = decoded else {
        return Err("fixture decoded as 10-bit".into());
    };
    let y = crate::test_support::packed(frame.y());
    assert_eq!(y.len(), 128 * 64);
    assert!(y.iter().all(|&sample| sample == 126));
    assert!(matches!(
        frame.u(),
        Some(plane) if crate::test_support::packed(plane).iter().all(|&sample| sample == 128)
    ));
    assert!(matches!(
        frame.v(),
        Some(plane) if crate::test_support::packed(plane).iter().all(|&sample| sample == 128)
    ));
    Ok(())
}

#[test]
fn absent_user_qm_data_uses_built_in_matrix() -> std::result::Result<(), Box<dyn std::error::Error>>
{
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
    let report = context.decode_frame_report_bytes(
        DEFAULT_QM_FIXTURE,
        DecodeOptions::default(),
        picture_digest,
    )?;
    assert_eq!(report.frames.len(), 1);
    assert_eq!(report.frames[0].value, DEFAULT_QM_AVM_DIGEST);
    Ok(())
}

#[test]
fn empty_ivf_decodes_to_empty_frame_set() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let bytes = empty_avmenc_ivf();
    let options = DecodeOptions::default();
    let plan = DecodeContext::plan_bytes(&bytes, options)?;
    assert_eq!(plan.obu_count(), 0);
    assert_eq!(plan.frame_candidate_count(), 0);
    let frames = decode_frames_from_plan(&bytes, &options)?;
    assert!(frames.is_empty());
    Ok(())
}

#[test]
fn rejected_prefix_does_not_grow_envelope_storage() {
    let bytes = obu(ObuType::Padding.raw() << 2).repeat(256);
    let limits =
        crate::DecodeLimits::unlimited().with_max_obus(crate::DecodeLimitThreshold::Max(128));
    for capacity in [0, 4] {
        let mut obus = Vec::with_capacity(capacity);
        let mut scan = CandidateScan::new(&DecodeOptions::new(limits));
        let mut cursor = unit_obus(SourceBytes::from(bytes.as_slice()));
        assert!(matches!(
            scan_record_prefix(&mut scan, &mut cursor, None, limits, true, &mut obus),
            Err(DecodeError::Limit { source }) if source.name() == DecodeLimitName::MaxObus
        ));
        assert_eq!(obus.capacity(), capacity);
    }
}

#[test]
fn trailing_obus_count_only_when_decode_reaches_them()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(DEFAULT_QM_FIXTURE) else {
        return Err("expected IVF fixture".into());
    };
    for header in [OBU_RESERVED_26, ObuType::Padding.raw() << 2] {
        let mut payload = ivf.frames[0].frame.payload.to_vec();
        let count = annexb_obus(&payload).len() as u64;
        payload.extend([0x02, header, 0x80]);
        let mut bytes = Vec::new();
        write_ivf_header(&mut bytes, &IvfHeader::new(*b"AV02", 64, 64, 24, 1, 1))?;
        write_ivf_frame(&mut bytes, 0, &payload)?;
        let options = DecodeOptions::new(
            crate::DecodeLimits::default().with_max_obus(crate::DecodeLimitThreshold::Max(count)),
        );
        let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
        let one = options.with_output_frame_limit(core::num::NonZeroU64::new(1));
        let report = context.decode_frame_report_bytes(&bytes, one, picture_digest)?;
        assert_eq!(report.frames[0].value, DEFAULT_QM_AVM_DIGEST);
        assert!(matches!(
            context.decode_frame_report_bytes(&bytes, options, picture_digest),
            Err(DecodeError::Limit { source }) if source.name() == DecodeLimitName::MaxObus
        ));
    }
    Ok(())
}

#[test]
fn prepared_byte_stream_discards_reserved_obus_from_annex_b_and_ivf()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let reserved_0 = [0x02, 0x00, 0x80];
    let reserved_26 = [0x02, OBU_RESERVED_26, 0x80];
    let payload = [
        reserved_0.as_slice(),
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        reserved_26.as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
    ]
    .concat();
    let options = DecodeOptions::default();
    assert_eq!(plan_byte_stream(&payload, &options)?.obu_count(), 5);
    let mut obus = Vec::new();
    runtime_obus(unit_obus(SourceBytes::from(payload.as_slice())), &mut obus)?;
    assert_eq!(obus.len(), 3);
    assert!(obus.iter().all(|obu| !obu.header.obu_type.is_reserved()));
    let mut ivf_bytes = Vec::new();
    let header = IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1);
    write_ivf_header(&mut ivf_bytes, &header)?;
    write_ivf_frame(&mut ivf_bytes, 0, &payload)?;
    assert_eq!(plan_byte_stream(&ivf_bytes, &options)?.obu_count(), 5);
    let mut source =
        crate::bitstream::byte_stream::ReaderUnits::new(ivf_bytes.as_slice(), options.limits());
    let mut buffers = Vec::new();
    let unit = source
        .next_unit(&mut buffers)?
        .ok_or("missing IVF record")?;
    let mut obus = Vec::new();
    runtime_obus(unit_obus(unit.bytes.view()), &mut obus)?;
    let record = 0;
    assert_eq!((record, obus.len()), (0, 3));
    assert!(obus.iter().all(|obu| !obu.header.obu_type.is_reserved()));
    Ok(())
}

#[test]
fn leading_frame_unit_allows_ops_before_sequence()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_OPERATING_POINT_SET).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP).as_slice(),
    ]
    .concat();
    let obus = annexb_obus(&bytes);
    let ([td, sequence, key], frame_unit_len) = require_leading_frame_unit(&obus)?;
    assert_eq!(td.header.obu_type, ObuType::TemporalDelimiter);
    assert_eq!(sequence.header.obu_type, ObuType::SequenceHeader);
    assert_eq!(key.header.obu_type, ObuType::ClosedLoopKey);
    assert_eq!(frame_unit_len, 4);
    assert_eq!(frame_prefix(&obus, 4)?, &obus[4..4]);
    assert!(
        require_inter_frame_units(&obus, frame_unit_len, "unexpected_leading_obu_after_key")
            .is_ok()
    );
    Ok(())
}

#[test]
fn inter_frame_unit_order_accepts_regular_tip_with_optional_film_grain() {
    let without_film_grain = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_REGULAR_TIP).as_slice(),
    ]
    .concat();
    let with_film_grain = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_FILM_GRAIN).as_slice(),
        obu(OBU_REGULAR_TIP).as_slice(),
    ]
    .concat();
    assert!(require_inter_obu_order(&annexb_obus(&without_film_grain)).is_ok());
    assert!(require_inter_obu_order(&annexb_obus(&with_film_grain)).is_ok());
}

#[test]
fn leading_frame_unit_allows_film_grain_before_key_and_inter()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_OPERATING_POINT_SET).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_FILM_GRAIN).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_FILM_GRAIN).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP).as_slice(),
    ]
    .concat();
    let obus = annexb_obus(&bytes);
    let ([td, sequence, key], frame_unit_len) = require_leading_frame_unit(&obus)?;
    assert_eq!(td.header.obu_type, ObuType::TemporalDelimiter);
    assert_eq!(sequence.header.obu_type, ObuType::SequenceHeader);
    let leading_prefix = leading_prefix_obus(&obus)?;
    assert_eq!(leading_prefix.len(), 4);
    assert_eq!(leading_prefix[2].offset, sequence.offset);
    assert_eq!(leading_prefix[3].header.obu_type, ObuType::FilmGrain);
    assert_eq!(key.header.obu_type, ObuType::ClosedLoopKey);
    assert_eq!(frame_unit_len, 5);
    assert_eq!(frame_prefix(&obus, 6)?, &obus[5..6]);
    assert!(
        require_inter_frame_units(&obus, frame_unit_len, "unexpected_leading_obu_after_key")
            .is_ok()
    );
    Ok(())
}

#[test]
fn leading_annexb_regular_after_key_stops_at_next_temporal_delimiter()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let bytes = [
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_SEQUENCE_HEADER).as_slice(),
        obu(OBU_CLOSED_LOOP_KEY).as_slice(),
        obu(OBU_FILM_GRAIN).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP).as_slice(),
        obu(OBU_TEMPORAL_DELIMITER).as_slice(),
        obu(OBU_REGULAR_TILE_GROUP).as_slice(),
    ]
    .concat();
    let obus = annexb_obus(&bytes);
    let (_, frame_unit_len) = require_leading_frame_unit(&obus)?;
    assert_eq!(frame_unit_len, 3);
    assert_eq!(frame_prefix(&obus, 4)?, &obus[3..4]);
    assert_eq!(frame_prefix(&obus, 6)?, &obus[5..6]);
    assert!(require_inter_obu_order(&obus[5..]).is_ok());
    Ok(())
}

#[test]
fn leading_frame_rejects_misplaced_prefix_metadata()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(DEFAULT_QM_FIXTURE) else {
        return Err("expected IVF fixture".into());
    };
    let mut bytes = ivf.frames[0].frame.payload.to_vec();
    let metadata_start = bytes.len();
    bytes.extend([5, 0x20, 0x22, 9, 0, 0x80]);
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
    assert_eq!(
        unsupported_reason(context.decode_frame_report_bytes(
            &bytes,
            DecodeOptions::default(),
            picture_digest
        )),
        Some("unexpected_leading_obu_after_key")
    );
    bytes[metadata_start + 2] |= 0x80;
    context.decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)?;
    Ok(())
}
