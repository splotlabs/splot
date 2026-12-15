// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::io;

use splot_core::bitio::BitReader;
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::ivf::{
    IVF_FRAME_HEADER_SIZE, IVF_HEADER_SIZE, IvfHeader, write_ivf_frame, write_ivf_header,
};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_parallel::ThreadCount as Tc;

use crate::test_support::sha256::{picture_digest, sha256_hex};
use crate::test_support::{MINIMAL_FIXTURE, empty_avmenc_ivf, minimal_fixture_with_timebase as tb};
use crate::{
    DecodeContext, DecodeDiagnosticDetails as Det, DecodeDiagnosticReport, DecodeError as E,
    DecodeLayerSelection, DecodeLimitName, DecodeLimitThreshold as LimT, DecodeLimits,
    DecodeOptions as Opt, DecodeOutputOperation, DecodePlannedObuRole, DecodeRuntimeConfig,
    DecodeSourceIssue, DecodeSourceIssueKind as IssueK, OUTPUT_ERROR_RULE_ID,
    TemporalLayerSelection as TSel,
};

macro_rules! vfx {
    ($n:literal) => {
        include_bytes!(concat!("../../../../tests/conformance/vectors/valid/", $n))
    };
}
const TL_DECL: &[u8] = vfx!("syn-tlayer2-base-only-intra-64x64.ivf");
const TL_STREAM: &[u8] = vfx!("syn-tlayer2-base-and-enhancement-64x64.obu");
const MIN_RAW: &[u8] = vfx!("syn-flat-intra-64x64-minimal.raw");

fn ctx(t: Tc) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(t)).unwrap()
}
fn raw_with(t: Tc, b: &[u8], opts: &Opt) -> Result<Vec<u8>, E> {
    let mut out = Vec::new();
    ctx(t).decode_raw_bytes(b, *opts, &mut out)?;
    Ok(out)
}
fn raw1(b: &[u8], opts: &Opt) -> Vec<u8> {
    raw_with(Tc::from(1usize), b, opts).unwrap()
}
fn raw_ok(t: usize, b: &[u8]) -> Vec<u8> {
    raw_with(Tc::from(t), b, &Opt::DEFAULT).unwrap()
}
fn raw_err_empty(t: usize, b: &[u8], opts: &Opt) -> E {
    let mut out = Vec::new();
    let err = ctx(Tc::from(t))
        .decode_raw_bytes(b, *opts, &mut out)
        .unwrap_err();
    assert!(out.is_empty());
    err
}
fn mal_issue(e: E) -> DecodeSourceIssue {
    let E::MalformedSource { issue } = e else {
        unreachable!()
    };
    issue
}
fn rep1(b: &[u8], opts: &Opt) -> crate::DecodeFrameReport<String> {
    ctx(Tc::from(1usize))
        .decode_frame_report_bytes(b, *opts, picture_digest)
        .unwrap()
}
fn advisory_fixture() -> Vec<u8> {
    let hl = usize::from(IVF_HEADER_SIZE);
    let mut inp = MINIMAL_FIXTURE[..hl].to_vec();
    inp[12..16].fill(0);
    inp[24..28].copy_from_slice(&9u32.to_le_bytes());
    inp.extend_from_slice(&[0; IVF_FRAME_HEADER_SIZE]);
    inp.extend_from_slice(&MINIMAL_FIXTURE[hl..]);
    inp
}

#[test]
fn minimal_fixture_decodes_to_exact_raw_bytes() {
    assert_eq!(raw_ok(1, MINIMAL_FIXTURE), MIN_RAW);
}
#[test]
fn long_raw_decode_keeps_output_frames_out_of_reference_storage() {
    #[derive(Default)]
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let lim = |b| Opt::new(DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(b)));
    assert_eq!(
        raw1(vfx!("syn-frame-sef-families-64x64.ivf"), &lim(36_864)).len(),
        24_576
    );
    let mut out = Counter::default();
    let fx = vfx!("syn-orderhint-wrap-64x64.ivf");
    ctx(Tc::from(1usize))
        .decode_raw_bytes(fx, lim(110_592), &mut out)
        .unwrap();
    assert_eq!(out.0, 121 * 64 * 64 * 3);
}
#[test]
fn advisory_ivf_metadata_and_empty_record_preserve_raw_output() {
    assert_eq!(raw_ok(1, &advisory_fixture()), MIN_RAW);
}
#[test]
fn empty_ivf_record_is_charged_to_the_record_limit() {
    let opts = Opt::new(DecodeLimits::default().with_max_ivf_frame_records(LimT::Max(1)));
    let err = raw_err_empty(1, &advisory_fixture(), &opts);
    assert!(
        matches!(err, E::Limit { source } if source.name() == DecodeLimitName::MaxIvfFrameRecords)
    );
}
#[test]
fn non_av2_ivf_codec_is_a_typed_source_rejection() {
    let mut inp = MINIMAL_FIXTURE.to_vec();
    inp[8..12].copy_from_slice(b"VP90");
    let err = raw_err_empty(1, &inp, &Opt::DEFAULT);
    let rep = DecodeDiagnosticReport::from_decode_error(&err).unwrap();
    assert!(matches!(
        rep.details,
        Det::MalformedSource(d)
        if d.source_issue_kind == IssueK::IvfUnsupportedCodec.as_str()
            && d.parser_rule_id == Some("decode/unsupported-ivf-codec")
    ));
    let iss = mal_issue(err);
    assert_eq!(iss.kind(), IssueK::IvfUnsupportedCodec);
    assert_eq!(iss.rule_id(), Some("decode/unsupported-ivf-codec"));
    assert_eq!(iss.offset(), Some(splot_core::span::ByteOffset::new(8)));
}
#[test]
fn trailing_partial_ivf_header_preserves_complete_frame_output() {
    let mut inp = MINIMAL_FIXTURE.to_vec();
    inp.push(0xAA);
    assert_eq!(raw_ok(1, &inp), MIN_RAW);
}
#[test]
fn truncated_ivf_payload_fails_before_raw_output() {
    let mut inp = MINIMAL_FIXTURE.to_vec();
    let sz = u32::from_le_bytes(inp[32..36].try_into().unwrap());
    inp[32..36].copy_from_slice(&(sz + 1).to_le_bytes());
    let iss = mal_issue(raw_err_empty(1, &inp, &Opt::DEFAULT));
    assert!(iss.kind() == IssueK::IvfContainerError && iss.rule_id().is_some());
}
#[test]
fn truncated_palette_tile_terminal_fails_closed_before_raw_output() {
    let fxs: [&[u8]; 2] = [
        vfx!("syn-luma-palette2-row-mono-16x16-q0.ivf"),
        vfx!("syn-golomb-lossless-mono-16x16.ivf"),
    ];
    for fx in fxs {
        let parsed = splot_core::annexb::parse_annex_b_obus(&fx[44..]).unwrap();
        assert_eq!(parsed.len(), 3);
        let mut ab = BitWriter::new();
        for o in &parsed[..2] {
            write_annexb_obu(&mut ab, &o.header, o.payload).unwrap();
        }
        let tile = &parsed[2];
        write_annexb_obu(
            &mut ab,
            &tile.header,
            &tile.payload[..tile.payload.len() - 1],
        )
        .unwrap();
        let mut inp = Vec::new();
        write_ivf_header(&mut inp, &IvfHeader::new(*b"AV02", 16, 16, 30, 1, 1)).unwrap();
        write_ivf_frame(&mut inp, 0, &ab.into_bytes()).unwrap();
        for t in [1usize, 8] {
            let iss = mal_issue(raw_err_empty(t, &inp, &Opt::DEFAULT));
            assert_eq!(
                (iss.kind(), iss.spec_section()),
                (IssueK::TilePayloadParseError, Some("8.2.4"))
            );
            assert!(iss.message().contains("exit_symbol()"));
        }
    }
}
#[test]
fn empty_ivf_decodes_to_zero_raw_bytes_with_zero_output_limits() {
    let inp = empty_avmenc_ivf();
    let lim = DecodeLimits::default()
        .with_max_obus(LimT::Max(0))
        .with_max_ivf_frame_records(LimT::Max(0))
        .with_max_frames_to_decode(LimT::Max(0))
        .with_max_output_frames(LimT::Max(0));
    for t in [Tc::from(1usize), Tc::Auto, Tc::from(2usize)] {
        assert!(raw_with(t, &inp, &Opt::new(lim)).unwrap().is_empty());
    }
}
#[test]
fn raw_annex_b_payload_decodes_to_exact_raw_bytes() {
    assert_eq!(raw_ok(1, &MINIMAL_FIXTURE[44..]), MIN_RAW);
}
#[test]
fn higher_declared_temporal_layer_decodes_selected_base_layer_to_reference_output() {
    let plan = DecodeContext::plan_bytes(TL_DECL, Opt::DEFAULT).unwrap();
    assert_eq!(plan.selected_layer(), DecodeLayerSelection::default());
    assert_eq!((plan.obu_count(), plan.frame_candidate_count()), (3, 1));
    assert!(plan.frame_candidates_all().all(|c| {
        let h = c.header();
        (
            h.temporal_layer_id.get(),
            h.embedded_layer_id.get(),
            h.extended_layer_id.get(),
        ) == (0, 0, 0)
    }));
    let ParsedBitstream::Ivf(p) = parse_bitstream_partial(TL_DECL) else {
        unreachable!()
    };
    let so = p
        .frames
        .iter()
        .flat_map(|f| &f.obus)
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .unwrap();
    let seq = parse_sequence_header(&mut BitReader::new(so.payload, so.payload_offset())).unwrap();
    assert_eq!(
        (
            seq.general.max_tlayer_id.get(),
            seq.general.max_mlayer_id.get()
        ),
        (1, 0)
    );
    let rep = rep1(TL_DECL, &Opt::DEFAULT);
    assert_eq!(rep.frames.len(), 1);
    assert_eq!(
        rep.frames[0].value,
        "ae245dff6e5b9272ba039d820c58fc77ed9d1184f031fa103b0ee101914eff32"
    );
    assert_eq!(raw_ok(1, TL_DECL).len(), 6144);
}
#[test]
fn non_base_temporal_layer_is_selected_by_default_and_filtered_under_base_only() {
    let sha = "ce03721c5041e45d02106592c6c55db2bcda0d651568729b92f4ef5d4a665774";
    let base_o = Opt::DEFAULT.with_temporal_layer_selection(TSel::BASE_ONLY);
    let bp = DecodeContext::plan_bytes(TL_STREAM, base_o).unwrap();
    let unsel: Vec<_> = bp
        .obus()
        .filter(|o| o.role() == DecodePlannedObuRole::UnselectedLayer)
        .collect();
    assert_eq!(
        bp.selected_layer(),
        DecodeLayerSelection::default().with_temporal_selection(TSel::BASE_ONLY)
    );
    assert_eq!((bp.obu_count(), bp.frame_candidate_count()), (5, 1));
    assert_eq!(
        (unsel.len(), unsel[0].header().temporal_layer_id.get()),
        (1, 1)
    );
    let br = rep1(TL_STREAM, &base_o);
    assert_eq!((br.frames.len(), br.frames[0].value.as_str()), (1, sha));
    assert_eq!(raw1(TL_STREAM, &base_o).len(), 6144);
    let ap = DecodeContext::plan_bytes(TL_STREAM, Opt::DEFAULT).unwrap();
    assert_eq!((ap.obu_count(), ap.frame_candidate_count()), (5, 2));
    let ar = rep1(TL_STREAM, &Opt::DEFAULT);
    assert_eq!((ar.frames.len(), ar.frames[0].value.as_str()), (2, sha));
    assert_eq!(raw_ok(1, TL_STREAM).len(), 12288);
}
#[test]
fn higher_declared_temporal_layer_fixture_eof_fails_closed() {
    let err = DecodeContext::plan_bytes(&TL_DECL[..TL_DECL.len() - 1], Opt::DEFAULT).unwrap_err();
    assert!(matches!(err, E::MalformedSource { .. }));
}
#[test]
fn zero_ivf_timebase_does_not_block_raw_output() {
    for inp in [tb(0, 30), tb(1, 0)] {
        assert_eq!(raw_ok(1, &inp), MIN_RAW);
    }
}
#[test]
fn monochrome_and_queued_grain_raw_outputs() {
    let mono = raw_ok(1, vfx!("syn-mono-intra-64x64.ivf"));
    assert_eq!((mono.len(), &mono[..12]), (4096, &[0x4c; 12][..]));
    assert_eq!(
        (&mono[12..22], &mono[4086..]),
        (&[0x92; 10][..], &[0xaa; 10][..])
    );
    let cases: [(&[u8], &str); 2] = [
        (
            vfx!("syn-bru-inactive-filmgrain-8bit.ivf"),
            "8d29f35416c17ac8fc27f7448022d03e9e50b177d48f96810e4facc2ca5f2e3e",
        ),
        (
            vfx!("syn-3frame-filmgrain-inter-64x64-10bit.ivf"),
            "e03fa2fe0bd341f21282ede12d527aea2066d00ab9603728a3acb31836f54b5b",
        ),
    ];
    for (inp, sha) in cases {
        let exp = raw_ok(1, inp);
        assert_eq!(sha256_hex(&exp), sha);
        let dec = ctx(Tc::from(3usize));
        assert!(matches!(
            dec.decode_raw_bytes(inp, Opt::DEFAULT, &mut [0u8; 1][..]),
            Err(E::Output { .. })
        ));
        let mut out = Vec::new();
        dec.decode_raw_bytes(inp, Opt::DEFAULT, &mut out).unwrap();
        assert_eq!(out, exp);
        let lim =
            DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(exp.len() as u64));
        out.clear();
        dec.decode_raw_bytes(inp, Opt::new(lim), &mut out).unwrap();
        assert_eq!(out, exp);
    }
}
#[test]
fn intra_only_tile_group_fixture_matches_exact_raw_bytes() {
    for t in [1usize, 8] {
        assert_eq!(
            raw_ok(t, vfx!("syn-2frame-intra-only-mono-16x16-q255.ivf")),
            vec![0x80; 512]
        );
    }
}
#[test]
fn raw_output_is_deterministic_across_thread_policies() {
    for t in [Tc::from(1usize), Tc::Auto, Tc::from(2usize)] {
        assert_eq!(
            raw_with(t, MINIMAL_FIXTURE, &Opt::DEFAULT).unwrap(),
            MIN_RAW
        );
    }
}
#[test]
fn caller_writer_io_error_maps_to_raw_output_diagnostic() {
    struct Fail;
    impl io::Write for Fail {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed writer"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let err = ctx(Tc::from(1usize))
        .decode_raw_bytes(MINIMAL_FIXTURE, Opt::DEFAULT, Fail)
        .unwrap_err();
    assert!(matches!(
        err,
        E::Output { ref source } if (source.operation(), source.source_kind()) == (DecodeOutputOperation::WriteRawStream, "io")
    ));
    let rep = DecodeDiagnosticReport::from_decode_error(&err).unwrap();
    assert_eq!(
        (rep.diagnostic.rule_id, rep.diagnostic.spec_section),
        (OUTPUT_ERROR_RULE_ID, None)
    );
    assert!(
        matches!(rep.details, Det::OutputError(d) if (d.operation, d.source_kind) == ("write_raw_stream", "io") && d.source_message.contains("closed writer"))
    );
}
