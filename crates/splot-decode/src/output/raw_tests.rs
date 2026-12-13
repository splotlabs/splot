// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::test_support::sha256::picture_digest;
use std::io;

use splot_core::bitio::BitReader;
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::ivf::{
    IVF_FRAME_HEADER_SIZE, IVF_HEADER_SIZE, IvfHeader, write_ivf_frame, write_ivf_header,
};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_parallel::ThreadCount;

use crate::test_support::{MINIMAL_FIXTURE, empty_avmenc_ivf, minimal_fixture_with_timebase};
use crate::{
    DecodeContext, DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeError,
    DecodeLayerSelection, DecodeLimitName, DecodeLimitThreshold, DecodeLimits, DecodeOptions,
    DecodeOutputOperation, DecodePlannedObuRole, DecodeRuntimeConfig, DecodeSourceIssueKind,
    OUTPUT_ERROR_RULE_ID, TemporalLayerSelection,
};

const MONO_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-mono-intra-64x64.ivf");
const PALETTE_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-luma-palette2-row-mono-16x16-q0.ivf"
);
const GOLOMB_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-golomb-lossless-mono-16x16.ivf"
);
const INTRA_ONLY_TILE_GROUP_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2frame-intra-only-mono-16x16-q255.ivf"
);
const TEMPORAL_LAYER_DECLARATION_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-tlayer2-base-only-intra-64x64.ivf"
);
const TEMPORAL_LAYER_STREAM_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-tlayer2-base-and-enhancement-64x64.obu"
);
const SEF_FAMILIES_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-frame-sef-families-64x64.ivf");
const ORDER_HINT_WRAP_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf");
const MONO_LUMA_BYTES: usize = 64 * 64;
const TEMPORAL_LAYER_DECLARATION_AVM_DIGEST: &str =
    "ae245dff6e5b9272ba039d820c58fc77ed9d1184f031fa103b0ee101914eff32";
const TEMPORAL_LAYER_STREAM_BASE_AVM_DIGEST: &str =
    "ce03721c5041e45d02106592c6c55db2bcda0d651568729b92f4ef5d4a665774";

fn context(threads: ThreadCount) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(threads)).unwrap()
}

fn collect_raw(context: &DecodeContext, bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut raw = Vec::new();
    context.decode_raw_bytes(bytes, DecodeOptions::default(), &mut raw)?;
    Ok(raw)
}

fn expected_minimal_raw() -> Vec<u8> {
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw")
        .to_vec()
}

fn minimal_fixture_with_advisory_metadata_and_empty_record() -> Vec<u8> {
    let header_len = usize::from(IVF_HEADER_SIZE);
    let mut input = MINIMAL_FIXTURE[..header_len].to_vec();
    input[12..16].fill(0);
    input[24..28].copy_from_slice(&9u32.to_le_bytes());
    input.extend_from_slice(&[0; IVF_FRAME_HEADER_SIZE]);
    input.extend_from_slice(&MINIMAL_FIXTURE[header_len..]);
    input
}

#[test]
fn minimal_fixture_decodes_to_exact_raw_bytes() {
    let context = context(ThreadCount::from(1usize));
    let bytes = collect_raw(&context, MINIMAL_FIXTURE).unwrap();
    assert_eq!(bytes, expected_minimal_raw());
}

#[test]
fn shared_show_existing_outputs_do_not_consume_reference_store_bytes() {
    let options = DecodeOptions::new(
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(36_864)),
    );
    let mut bytes = Vec::new();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(SEF_FAMILIES_FIXTURE, options, &mut bytes)
        .unwrap();
    assert_eq!(bytes.len(), 24_576);
}

#[test]
fn long_raw_decode_keeps_output_frames_out_of_reference_storage() {
    #[derive(Default)]
    struct CountingWriter(usize);
    impl io::Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let options = DecodeOptions::new(
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(110_592)),
    );
    let mut output = CountingWriter::default();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(ORDER_HINT_WRAP_FIXTURE, options, &mut output)
        .unwrap();
    assert_eq!(output.0, 121 * 64 * 64 * 3);
}

#[test]
fn advisory_ivf_metadata_and_empty_record_preserve_raw_output() {
    let mut bytes = Vec::new();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(
            &minimal_fixture_with_advisory_metadata_and_empty_record(),
            DecodeOptions::default(),
            &mut bytes,
        )
        .unwrap();
    assert_eq!(bytes, expected_minimal_raw());
}

#[test]
fn empty_ivf_record_is_charged_to_the_record_limit() {
    let options = DecodeOptions::new(
        DecodeLimits::default().with_max_ivf_frame_records(DecodeLimitThreshold::Max(1)),
    );
    let mut bytes = Vec::new();
    let error = context(ThreadCount::from(1usize))
        .decode_raw_bytes(
            &minimal_fixture_with_advisory_metadata_and_empty_record(),
            options,
            &mut bytes,
        )
        .unwrap_err();
    assert!(bytes.is_empty());
    assert!(matches!(
        error,
        DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxIvfFrameRecords
    ));
}

#[test]
fn non_av2_ivf_codec_is_a_typed_source_rejection() {
    let mut input = MINIMAL_FIXTURE.to_vec();
    input[8..12].copy_from_slice(b"VP90");
    let mut bytes = Vec::new();
    let error = context(ThreadCount::from(1usize))
        .decode_raw_bytes(&input, DecodeOptions::default(), &mut bytes)
        .unwrap_err();
    assert!(bytes.is_empty());
    let report = DecodeDiagnosticReport::from_decode_error(&error).unwrap();
    assert!(matches!(
        report.details,
        DecodeDiagnosticDetails::MalformedSource(_)
    ));
    let DecodeDiagnosticDetails::MalformedSource(details) = report.details else {
        return;
    };
    assert_eq!(
        details.source_issue_kind,
        DecodeSourceIssueKind::IvfUnsupportedCodec.as_str()
    );
    assert_eq!(details.parser_rule_id, Some("decode/unsupported-ivf-codec"));
    assert!(matches!(
        error,
        DecodeError::MalformedSource { issue }
            if issue.kind() == DecodeSourceIssueKind::IvfUnsupportedCodec
                && issue.rule_id() == Some("decode/unsupported-ivf-codec")
                && issue.offset() == Some(splot_core::span::ByteOffset::new(8))
    ));
}

#[test]
fn trailing_partial_ivf_header_preserves_complete_frame_output() {
    let mut input = MINIMAL_FIXTURE.to_vec();
    input.push(0xAA);
    let mut bytes = Vec::new();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(&input, DecodeOptions::default(), &mut bytes)
        .unwrap();
    assert_eq!(bytes, expected_minimal_raw());
}

#[test]
fn truncated_ivf_payload_fails_before_raw_output() {
    let mut input = MINIMAL_FIXTURE.to_vec();
    let declared_size = u32::from_le_bytes(input[32..36].try_into().unwrap());
    input[32..36].copy_from_slice(&(declared_size + 1).to_le_bytes());
    let mut bytes = Vec::new();
    let error = context(ThreadCount::from(1usize))
        .decode_raw_bytes(&input, DecodeOptions::default(), &mut bytes)
        .unwrap_err();
    assert!(bytes.is_empty());
    assert!(matches!(
        error,
        DecodeError::MalformedSource { issue }
            if issue.kind() == DecodeSourceIssueKind::IvfContainerError
                && issue.rule_id().is_some()
    ));
}

#[test]
fn truncated_palette_tile_terminal_fails_closed_before_raw_output() {
    for fixture in [PALETTE_FIXTURE, GOLOMB_FIXTURE] {
        let parsed = splot_core::annexb::parse_annex_b_obus(&fixture[44..]).unwrap();
        assert_eq!(parsed.len(), 3);
        let mut annex_b = BitWriter::new();
        for obu in &parsed[..2] {
            write_annexb_obu(&mut annex_b, &obu.header, obu.payload).unwrap();
        }
        let tile_obu = parsed.last().unwrap();
        let truncated_payload = &tile_obu.payload[..tile_obu.payload.len() - 1];
        write_annexb_obu(&mut annex_b, &tile_obu.header, truncated_payload).unwrap();
        let mut input = Vec::new();
        write_ivf_header(&mut input, &IvfHeader::new(*b"AV02", 16, 16, 30, 1, 1)).unwrap();
        write_ivf_frame(&mut input, 0, &annex_b.into_bytes()).unwrap();
        for threads in [1usize, 8] {
            let mut raw = Vec::new();
            let error = context(ThreadCount::from(threads))
                .decode_raw_bytes(&input, DecodeOptions::default(), &mut raw)
                .unwrap_err();
            assert!(raw.is_empty());
            assert!(matches!(
                error,
                DecodeError::MalformedSource { issue }
                    if issue.kind() == DecodeSourceIssueKind::TilePayloadParseError
                        && issue.spec_section() == Some("8.2.4")
                        && issue.message().contains("exit_symbol()")
            ));
        }
    }
}

#[test]
fn empty_ivf_decodes_to_zero_raw_bytes_with_zero_output_limits() {
    let input = empty_avmenc_ivf();
    let limits = DecodeLimits::default()
        .with_max_obus(DecodeLimitThreshold::Max(0))
        .with_max_ivf_frame_records(DecodeLimitThreshold::Max(0))
        .with_max_frames_to_decode(DecodeLimitThreshold::Max(0))
        .with_max_output_frames(DecodeLimitThreshold::Max(0));
    for threads in [
        ThreadCount::from(1usize),
        ThreadCount::Auto,
        ThreadCount::from(2usize),
    ] {
        let mut bytes = Vec::new();
        context(threads)
            .decode_raw_bytes(&input, DecodeOptions::new(limits), &mut bytes)
            .unwrap();
        assert!(bytes.is_empty());
    }
}

#[test]
fn raw_annex_b_payload_decodes_to_exact_raw_bytes() {
    let mut bytes = Vec::new();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(&MINIMAL_FIXTURE[44..], DecodeOptions::default(), &mut bytes)
        .unwrap();
    assert_eq!(bytes, expected_minimal_raw());
}

#[test]
fn higher_declared_temporal_layer_decodes_selected_base_layer_to_reference_output() {
    let context = context(ThreadCount::from(1usize));
    let plan =
        DecodeContext::plan_bytes(TEMPORAL_LAYER_DECLARATION_FIXTURE, DecodeOptions::default())
            .unwrap();
    assert_eq!(plan.selected_layer(), DecodeLayerSelection::default());
    assert_eq!(plan.obu_count(), 3);
    assert_eq!(plan.frame_candidate_count(), 1);
    assert!(plan.frame_candidates_all().all(|candidate| {
        candidate.header().temporal_layer_id.get() == 0
            && candidate.header().embedded_layer_id.get() == 0
            && candidate.header().extended_layer_id.get() == 0
    }));
    let parsed = parse_bitstream_partial(TEMPORAL_LAYER_DECLARATION_FIXTURE);
    assert!(matches!(parsed, ParsedBitstream::Ivf(_)));
    let ParsedBitstream::Ivf(parsed) = parsed else {
        return;
    };
    let sequence = parsed
        .frames
        .iter()
        .flat_map(|frame| &frame.obus)
        .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
        .unwrap();
    let mut reader = BitReader::new(sequence.payload, sequence.payload_offset());
    let sequence = parse_sequence_header(&mut reader).unwrap();
    assert_eq!(sequence.general.max_tlayer_id.get(), 1);
    assert_eq!(sequence.general.max_mlayer_id.get(), 0);
    let report = context
        .decode_frame_report_bytes(
            TEMPORAL_LAYER_DECLARATION_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    assert_eq!(
        report.frames[0].value,
        TEMPORAL_LAYER_DECLARATION_AVM_DIGEST
    );
    let mut raw = Vec::new();
    context
        .decode_raw_bytes(
            TEMPORAL_LAYER_DECLARATION_FIXTURE,
            DecodeOptions::default(),
            &mut raw,
        )
        .unwrap();
    assert_eq!(raw.len(), 64 * 64 + 2 * 32 * 32);
}

#[test]
fn non_base_temporal_layer_is_selected_by_default_and_filtered_under_base_only() {
    let context = context(ThreadCount::from(1usize));
    let base_options =
        DecodeOptions::default().with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY);
    let base_plan = DecodeContext::plan_bytes(TEMPORAL_LAYER_STREAM_FIXTURE, base_options).unwrap();
    let unselected: Vec<_> = base_plan
        .obus()
        .filter(|obu| obu.role() == DecodePlannedObuRole::UnselectedLayer)
        .collect();
    assert_eq!(
        base_plan.selected_layer(),
        DecodeLayerSelection::default().with_temporal_selection(TemporalLayerSelection::BASE_ONLY)
    );
    assert_eq!(base_plan.obu_count(), 5);
    assert_eq!(base_plan.frame_candidate_count(), 1);
    assert_eq!(unselected.len(), 1);
    assert_eq!(unselected[0].header().temporal_layer_id.get(), 1);
    let base_report = context
        .decode_frame_report_bytes(TEMPORAL_LAYER_STREAM_FIXTURE, base_options, picture_digest)
        .unwrap();
    assert_eq!(base_report.frames.len(), 1);
    assert_eq!(
        base_report.frames[0].value,
        TEMPORAL_LAYER_STREAM_BASE_AVM_DIGEST
    );
    let mut base_raw = Vec::new();
    context
        .decode_raw_bytes(TEMPORAL_LAYER_STREAM_FIXTURE, base_options, &mut base_raw)
        .unwrap();
    assert_eq!(base_raw.len(), 64 * 64 + 2 * 32 * 32);
    let all_plan =
        DecodeContext::plan_bytes(TEMPORAL_LAYER_STREAM_FIXTURE, DecodeOptions::default()).unwrap();
    assert_eq!(all_plan.obu_count(), 5);
    assert_eq!(all_plan.frame_candidate_count(), 2);
    let all_report = context
        .decode_frame_report_bytes(
            TEMPORAL_LAYER_STREAM_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(all_report.frames.len(), 2);
    assert_eq!(
        all_report.frames[0].value,
        TEMPORAL_LAYER_STREAM_BASE_AVM_DIGEST
    );
    let mut all_raw = Vec::new();
    context
        .decode_raw_bytes(
            TEMPORAL_LAYER_STREAM_FIXTURE,
            DecodeOptions::default(),
            &mut all_raw,
        )
        .unwrap();
    assert_eq!(all_raw.len(), 2 * (64 * 64 + 2 * 32 * 32));
}

#[test]
fn higher_declared_temporal_layer_fixture_eof_fails_closed() {
    let truncated =
        &TEMPORAL_LAYER_DECLARATION_FIXTURE[..TEMPORAL_LAYER_DECLARATION_FIXTURE.len() - 1];
    let error = DecodeContext::plan_bytes(truncated, DecodeOptions::default()).unwrap_err();
    assert!(matches!(error, DecodeError::MalformedSource { .. }));
}

#[test]
fn zero_ivf_timebase_does_not_block_raw_output() {
    for input in [
        minimal_fixture_with_timebase(0, 30),
        minimal_fixture_with_timebase(1, 0),
    ] {
        let mut bytes = Vec::new();
        context(ThreadCount::from(1usize))
            .decode_raw_bytes(&input, DecodeOptions::default(), &mut bytes)
            .unwrap();
        assert_eq!(bytes, expected_minimal_raw());
    }
}

#[test]
fn monochrome_fixture_decodes_to_luma_only_raw_bytes() {
    let mut bytes = Vec::new();
    context(ThreadCount::from(1usize))
        .decode_raw_bytes(MONO_FIXTURE, DecodeOptions::default(), &mut bytes)
        .unwrap();
    assert_eq!(bytes.len(), MONO_LUMA_BYTES);
    assert_eq!(&bytes[..12], &[0x4c; 12]);
    assert_eq!(&bytes[12..22], &[0x92; 10]);
    assert_eq!(&bytes[MONO_LUMA_BYTES - 10..], &[0xaa; 10]);
}

#[test]
fn intra_only_tile_group_fixture_matches_exact_raw_bytes() {
    for threads in [1usize, 8] {
        let bytes = collect_raw(
            &context(ThreadCount::from(threads)),
            INTRA_ONLY_TILE_GROUP_FIXTURE,
        )
        .unwrap();
        assert_eq!(bytes, vec![0x80; 512]);
    }
}

#[test]
fn raw_output_is_deterministic_across_thread_policies() {
    let decode = |threads| {
        let mut bytes = Vec::new();
        context(threads)
            .decode_raw_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), &mut bytes)
            .unwrap();
        bytes
    };
    let expected = expected_minimal_raw();
    assert_eq!(decode(ThreadCount::from(1usize)), expected);
    assert_eq!(decode(ThreadCount::Auto), expected);
    assert_eq!(decode(ThreadCount::from(2usize)), expected);
}

#[test]
fn caller_writer_io_error_maps_to_raw_output_diagnostic() {
    struct FailingWriter;
    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed writer"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let error = context(ThreadCount::from(1usize))
        .decode_raw_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), FailingWriter)
        .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Output {
            ref source
        } if source.operation() == DecodeOutputOperation::WriteRawStream
            && source.source_kind() == "io"
    ));
    let report = DecodeDiagnosticReport::from_decode_error(&error).unwrap();
    assert_eq!(report.diagnostic.rule_id, OUTPUT_ERROR_RULE_ID);
    assert_eq!(report.diagnostic.spec_section, None);
    assert!(matches!(
        &report.details,
        DecodeDiagnosticDetails::OutputError(_)
    ));
    let DecodeDiagnosticDetails::OutputError(details) = report.details else {
        return;
    };
    assert_eq!(details.operation, "write_raw_stream");
    assert_eq!(details.source_kind, "io");
    assert!(details.source_message.contains("closed writer"));
}

#[test]
fn queued_grain_survives_writer_failure_and_context_reuse() {
    for (input, avm_raw_sha256) in [
        (
            &include_bytes!(
                "../../../../tests/conformance/vectors/valid/syn-bru-inactive-filmgrain-8bit.ivf"
            )[..],
            "8d29f35416c17ac8fc27f7448022d03e9e50b177d48f96810e4facc2ca5f2e3e",
        ),
        (
            &include_bytes!(
                "../../../../tests/conformance/vectors/valid/syn-3frame-filmgrain-inter-64x64-10bit.ivf"
            )[..],
            "e03fa2fe0bd341f21282ede12d527aea2066d00ab9603728a3acb31836f54b5b",
        ),
    ] {
        let expected = collect_raw(&context(ThreadCount::from(1usize)), input).unwrap();
        assert_eq!(
            crate::test_support::sha256::sha256_hex(&expected),
            avm_raw_sha256
        );
        let decoder = context(ThreadCount::from(3usize));
        let error = decoder
            .decode_raw_bytes(input, DecodeOptions::default(), &mut [0u8; 1][..])
            .unwrap_err();
        assert!(matches!(error, DecodeError::Output { .. }));
        assert_eq!(collect_raw(&decoder, input).unwrap(), expected);
        let options = DecodeOptions::new(
            DecodeLimits::default()
                .with_max_reference_store_bytes(DecodeLimitThreshold::Max(expected.len() as u64)),
        );
        let mut bounded = Vec::new();
        decoder
            .decode_raw_bytes(input, options, &mut bounded)
            .unwrap();
        assert_eq!(bounded, expected);
    }
}
