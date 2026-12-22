// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end verification of `splot_core::syntax` observation across all AV2

use splot_core::annexb::parse_annex_b_obus;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::FrameHeaderParseInput;
use splot_core::headers::parse_frame_header_core_observed;
use splot_core::ivf::parse_ivf_partial;
use splot_core::obu::{
    ObuHeader, ParsedObu, PayloadStatus, dispatch_obu_payload_observed,
    read_obu_header_from_slice_observed,
};
use splot_core::span::{BitSpan, ByteOffset};
use splot_core::syntax::{
    RecordedScope, SyntaxDescriptor, SyntaxEvent, SyntaxLimits, SyntaxRecorder, SyntaxTrace,
    SyntaxValue,
};
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};

fn hdr(obu_type: ObuType, xlayer: ExtendedLayerId) -> ObuHeader {
    ObuHeader {
        has_header_extension: xlayer != ExtendedLayerId::from_bits(0),
        obu_type,
        temporal_layer_id: TemporalLayerId::from_bits(0),
        embedded_layer_id: EmbeddedLayerId::from_bits(0),
        extended_layer_id: xlayer,
        header_size_bytes: if xlayer == ExtendedLayerId::from_bits(0) {
            1
        } else {
            2
        },
    }
}

const SPEC: &str = include_str!("../../../docs/spec/av2/1.0.0/05-syntax-structures.md");

fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        !text[..at].ends_with(is_word) && !text[at + word.len()..].starts_with(is_word)
    })
}

fn assert_names_match_spec(trace: &SyntaxTrace) {
    let read = trace.fields_read().map(|f| &f.name);
    for name in read.chain(trace.fields_absent().map(|f| &f.name)) {
        assert!(has_word(SPEC, name), "{name} is not a name in the spec");
    }
    for event in &trace.events {
        let SyntaxEvent::EnterScope(RecordedScope::Structure {
            name,
            spec_section: Some(section),
        }) = event
        else {
            continue;
        };
        let heading = format!("{section} ");
        let mut sections = SPEC.split("# § ");
        let found = sections.any(|text| text.starts_with(&heading) && has_word(text, name));
        assert!(found, "{name} is not in § {section}");
    }
}

fn assert_scopes_balanced(trace: &SyntaxTrace) {
    let mut depth: isize = 0;
    for event in &trace.events {
        match event {
            SyntaxEvent::EnterScope(_) => depth += 1,
            SyntaxEvent::ExitScope => {
                depth -= 1;
                assert!(depth >= 0, "scope depth went negative");
            }
            _ => {}
        }
    }
    assert_eq!(depth, 0, "unclosed scope in trace");
    assert_names_match_spec(trace);
}

fn assert_contiguous_reads(trace: &SyntaxTrace, expected_total_bits: u64) {
    let mut cursor = 0u64;
    for field in trace.fields_read() {
        assert_eq!(
            field.span.start_bit, cursor,
            "field {} started at bit {}, expected {}",
            field.name, field.span.start_bit, cursor
        );
        cursor = field.span.end_bit();
    }
    assert_eq!(cursor, expected_total_bits);
}

#[test]
fn obu_header_without_and_with_extension_reports_exact_spans_and_inferred_layers() {
    let mut rec = SyntaxRecorder::with_default_limits();
    let h = read_obu_header_from_slice_observed(&[0x04], ByteOffset::new(128), &mut rec)
        .expect("valid 1-byte OBU header");
    assert_eq!(h.obu_type, ObuType::SequenceHeader);
    let trace = rec.finish();
    assert_scopes_balanced(&trace);
    assert_contiguous_reads(&trace, 8);
    let reads: Vec<_> = trace
        .fields_read()
        .map(|f| (f.name.as_ref(), f.descriptor, f.value, f.span))
        .collect();
    assert_eq!(
        reads,
        vec![
            (
                "obu_header_extension_flag",
                SyntaxDescriptor::F(1),
                SyntaxValue::Bool(false),
                BitSpan::new(0, 1)
            ),
            (
                "obu_type",
                SyntaxDescriptor::F(5),
                SyntaxValue::Unsigned(1),
                BitSpan::new(1, 5)
            ),
            (
                "obu_tlayer_id",
                SyntaxDescriptor::F(2),
                SyntaxValue::Unsigned(0),
                BitSpan::new(6, 2)
            ),
        ]
    );
    let absent: Vec<_> = trace
        .fields_absent()
        .map(|f| (f.name.as_ref(), f.inferred))
        .collect();
    assert_eq!(
        absent,
        vec![
            ("obu_mlayer_id", Some(SyntaxValue::Unsigned(0))),
            ("obu_xlayer_id", Some(SyntaxValue::Unsigned(0))),
        ]
    );
    let mut rec2 = SyntaxRecorder::with_default_limits();
    let h2 = read_obu_header_from_slice_observed(&[0x99, 0x65], ByteOffset::new(512), &mut rec2)
        .expect("valid 2-byte OBU header");
    assert!(h2.has_header_extension);
    let trace2 = rec2.finish();
    assert_scopes_balanced(&trace2);
    assert_contiguous_reads(&trace2, 16);
    assert_eq!(trace2.fields_absent().count(), 0);
}

#[test]
fn buffer_removal_timing_and_metadata_short_preserve_exact_bit_spans() {
    let mut rec = SyntaxRecorder::with_default_limits();
    let PayloadStatus::Parsed(ParsedObu::BufferRemovalTiming(brt)) = dispatch_obu_payload_observed(
        hdr(ObuType::BufferRemovalTiming, ExtendedLayerId::from_bits(0)),
        &[0x9A, 0x9D],
        ByteOffset::new(4096),
        &mut rec,
    )
    .expect("valid BRT") else {
        panic!("expected BRT");
    };
    assert!(brt.is_ops_dependent());
    let trace = rec.finish();
    assert_scopes_balanced(&trace);
    assert_contiguous_reads(&trace, 16);
    let reads: Vec<_> = trace
        .fields_read()
        .take(6)
        .map(|f| (f.name.as_ref(), f.descriptor, f.value, f.span))
        .collect();
    assert_eq!(
        reads,
        vec![
            (
                "br_ops_dependent_flag",
                SyntaxDescriptor::F(1),
                SyntaxValue::Bool(true),
                BitSpan::new(0, 1)
            ),
            (
                "br_ops_id",
                SyntaxDescriptor::F(4),
                SyntaxValue::Unsigned(3),
                BitSpan::new(1, 4)
            ),
            (
                "br_ops_cnt",
                SyntaxDescriptor::F(3),
                SyntaxValue::Unsigned(2),
                BitSpan::new(5, 3)
            ),
            (
                "br_decoder_model_present_op_flag",
                SyntaxDescriptor::F(1),
                SyntaxValue::Bool(true),
                BitSpan::new(8, 1)
            ),
            (
                "br_time_op",
                SyntaxDescriptor::Rg(4),
                SyntaxValue::Unsigned(7),
                BitSpan::new(9, 5)
            ),
            (
                "br_decoder_model_present_op_flag",
                SyntaxDescriptor::F(1),
                SyntaxValue::Bool(false),
                BitSpan::new(14, 1)
            ),
        ]
    );
    let absent: Vec<_> = trace
        .fields_absent()
        .map(|f| (f.name.as_ref(), f.inferred))
        .collect();
    assert!(absent.contains(&("br_time_op", None)));
    assert!(absent.contains(&("br_time", None)));
    let mut mrec = SyntaxRecorder::with_default_limits();
    let PayloadStatus::Parsed(ParsedObu::MetadataShort(parsed)) = dispatch_obu_payload_observed(
        hdr(ObuType::MetadataShort, ExtendedLayerId::from_bits(0)),
        &[0x01, 0x01, 0x03, 0xE8, 0x01, 0x90, 0x80],
        ByteOffset::new(8192),
        &mut mrec,
    )
    .expect("valid metadata") else {
        panic!("expected MetadataShort");
    };
    assert_eq!(parsed.muh_persistence_idc, 1);
    let mtrace = mrec.finish();
    assert_scopes_balanced(&mtrace);
    let max_cll = mtrace
        .fields_read()
        .find(|f| f.name == "max_cll")
        .expect("max_cll");
    assert_eq!(
        (max_cll.span, max_cll.value, max_cll.descriptor),
        (
            BitSpan::new(16, 16),
            SyntaxValue::Unsigned(1000),
            SyntaxDescriptor::F(16)
        )
    );
    let max_fall = mtrace
        .fields_read()
        .find(|f| f.name == "max_fall")
        .expect("max_fall");
    assert_eq!(
        (max_fall.span, max_fall.value),
        (BitSpan::new(32, 16), SyntaxValue::Unsigned(400))
    );
}

#[test]
fn sequence_and_frame_headers_observe_full_syntax_and_inferred_fields() {
    let ivf =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");
    let parsed_ivf = parse_ivf_partial(ivf);
    assert!(parsed_ivf.error.is_none());
    let obus = parse_annex_b_obus(parsed_ivf.frames[0].payload).expect("parse obus");
    let seq_obu = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .expect("seq obu");
    let mut rec = SyntaxRecorder::with_default_limits();
    let PayloadStatus::Parsed(ParsedObu::SequenceHeader(parsed_seq)) =
        dispatch_obu_payload_observed(
            seq_obu.header,
            seq_obu.payload,
            ByteOffset::new(100),
            &mut rec,
        )
        .expect("parse seq")
    else {
        panic!("expected sequence header");
    };
    assert_eq!(parsed_seq.general.max_frame_width.get(), 64);
    let seq_trace = rec.finish();
    assert_scopes_balanced(&seq_trace);
    assert!(seq_trace.fields_read().any(|f| f.name == "seq_header_id"));
    assert!(
        seq_trace
            .fields_absent()
            .any(|f| f.name == "seq_tier" && f.inferred == Some(SyntaxValue::Unsigned(0)))
    );
    let clk_obu = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::ClosedLoopKey)
        .expect("clk obu");
    let mut prefix_rec = SyntaxRecorder::with_default_limits();
    let _ = dispatch_obu_payload_observed(
        clk_obu.header,
        clk_obu.payload,
        ByteOffset::new(0),
        &mut prefix_rec,
    )
    .expect("tg prefix");
    let prefix_trace = prefix_rec.finish();
    assert_scopes_balanced(&prefix_trace);
    assert!(
        prefix_trace
            .fields_absent()
            .any(|f| f.name == "frame_header_present_flag"
                && f.inferred == Some(SyntaxValue::Bool(true)))
    );
    let mut fh_reader = BitReader::new(clk_obu.payload, ByteOffset::new(0));
    assert!(fh_reader.read_flag().expect("first tg bit"));
    let mut fh_rec = SyntaxRecorder::with_default_limits();
    let input = FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: Some(&parsed_seq),
        mfh_record: None,
        reference_state: None,
    };
    let core =
        parse_frame_header_core_observed(&mut fh_reader, &input, &mut fh_rec).expect("parse fh");
    assert_eq!(core.frame_size.map(|s| (s.width, s.height)), Some((64, 64)));
    let fh_trace = fh_rec.finish();
    assert_scopes_balanced(&fh_trace);
    assert_contiguous_reads(&fh_trace, core.consumed_bits);
    assert!(fh_trace.fields_read().any(|f| f.name == "base_q_idx"));
}

#[test]
fn truncated_malformed_and_hostile_limits_capture_errors() {
    let seq_hdr = hdr(ObuType::SequenceHeader, ExtendedLayerId::from_bits(0));
    let mut rec = SyntaxRecorder::with_default_limits();
    assert!(
        dispatch_obu_payload_observed(seq_hdr, &[0b1000_0000], ByteOffset::new(0), &mut rec)
            .is_err()
    );
    let trace = rec.finish();
    assert_scopes_balanced(&trace);
    let read_names: Vec<_> = trace.fields_read().map(|f| f.name.as_ref()).collect();
    assert_eq!(
        read_names,
        vec![
            "seq_header_id",
            "seq_profile_idc",
            "single_picture_header_flag"
        ]
    );
    let err = trace.error.as_ref().expect("located error");
    assert_eq!(
        (err.bit_offset, err.field.as_deref()),
        (7, Some("seq_level_idx"))
    );
    let mut p_rec = SyntaxRecorder::with_default_limits();
    assert!(
        dispatch_obu_payload_observed(
            hdr(ObuType::Padding, ExtendedLayerId::from_bits(0)),
            &[0x00, 0x00],
            ByteOffset::new(0),
            &mut p_rec,
        )
        .is_err()
    );
    let p_trace = p_rec.finish();
    assert_scopes_balanced(&p_trace);
    assert_eq!(p_trace.error.as_ref().map(|e| e.bit_offset), Some(0));
    let ivf =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");
    let obus = parse_annex_b_obus(parse_ivf_partial(ivf).frames[0].payload).expect("parse obus");
    let seq_obu = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .expect("seq obu");
    let mut lim_rec = SyntaxRecorder::new(SyntaxLimits::new(5, 1));
    let _ = dispatch_obu_payload_observed(
        seq_obu.header,
        seq_obu.payload,
        ByteOffset::new(0),
        &mut lim_rec,
    )
    .expect("parse");
    let lim_trace = lim_rec.finish();
    assert_scopes_balanced(&lim_trace);
    assert!(lim_trace.is_truncated() && lim_trace.elements_truncated && lim_trace.depth_truncated);
    assert!(lim_trace.fields_read().count() + lim_trace.fields_absent().count() <= 5);
    let mut zero_rec = SyntaxRecorder::new(SyntaxLimits::new(0, 0));
    assert!(
        dispatch_obu_payload_observed(seq_hdr, &[0b1000_0000], ByteOffset::new(0), &mut zero_rec)
            .is_err()
    );
    let zero_trace = zero_rec.finish();
    assert!(
        zero_trace.events.is_empty() && zero_trace.elements_truncated && zero_trace.error.is_some()
    );
}

#[test]
fn all_other_obu_header_parsers_emit_balanced_traces() {
    let x0 = ExtendedLayerId::from_bits(0);
    let x1 = ExtendedLayerId::from_bits(1);
    let cases: &[(ObuType, ExtendedLayerId, &[u8])] = &[
        (ObuType::OperatingPointSet, x1, &[0x18, 0x40]),
        (
            ObuType::LayerConfigurationRecord,
            x0,
            &[0b0000_0100, 0x00, 0x00, 0x40],
        ),
        (
            ObuType::ContentInterpretation,
            x0,
            &[0b0100_0000, 0b0100_0000],
        ),
        (ObuType::QuantizationMatrix, x0, &[0x00, 0x00, 0x80]),
        (ObuType::FilmGrain, x0, &[0x00, 0xC0]),
        (ObuType::AtlasSegment, x0, &[0b0000_1111, 0b0010_0000]),
        (ObuType::Padding, x0, &[0xAA, 0xBB, 0x80]),
        (
            ObuType::Msdo,
            GLOBAL_XLAYER_ID,
            &[0x00, 0b0000_0010, 0x00, 0x00, 0x00, 0x00, 0x80],
        ),
        (ObuType::MultiFrameHeader, x0, &[0b1100_0010]),
        (
            ObuType::MetadataGroup,
            GLOBAL_XLAYER_ID,
            &[0x00, 0x00, 0x02, 0x01, 0x80],
        ),
    ];
    for &(ty, xl, payload) in cases {
        let mut rec = SyntaxRecorder::with_default_limits();
        let _ = dispatch_obu_payload_observed(hdr(ty, xl), payload, ByteOffset::new(16), &mut rec)
            .unwrap_or_else(|e| panic!("dispatch {ty:?} failed: {e}"));
        let trace = rec.finish();
        assert_scopes_balanced(&trace);
        assert!(trace.fields_read().count() > 0, "{ty:?} emitted no reads");
    }
    for metadata_type in 1..=11 {
        let mut payload = [0; 48];
        (payload[0], payload[1], payload[47]) = (0x01, metadata_type, 0x80);
        let mut rec = SyntaxRecorder::with_default_limits();
        dispatch_obu_payload_observed(
            hdr(ObuType::MetadataShort, x0),
            &payload,
            ByteOffset::new(0),
            &mut rec,
        )
        .unwrap_or_else(|e| panic!("metadata type {metadata_type} failed: {e}"));
        assert_scopes_balanced(&rec.finish());
    }
}
