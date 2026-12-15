// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::io;

use splot_parallel::ThreadCount as Tc;

use crate::test_support::{MINIMAL_FIXTURE, empty_avmenc_ivf, minimal_fixture_with_timebase as tb};
use crate::{
    DecodeContext, DecodeDiagnosticDetails as Det, DecodeDiagnosticReport, DecodeError as E,
    DecodeLimitThreshold as LimT, DecodeLimits, DecodeOptions as Opt, DecodeOutputOperation as Op,
    DecodeRuntimeConfig, OUTPUT_ERROR_RULE_ID, Y4mFrameRate,
};

const MIN_RAW: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw");

fn ctx(t: Tc) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(t)).unwrap()
}
fn y_ok(t: Tc, b: &[u8], opts: &Opt) -> Vec<u8> {
    let mut out = Vec::new();
    ctx(t).decode_y4m_bytes(b, *opts, &mut out).unwrap();
    out
}
fn y1(b: &[u8], opts: &Opt) -> Vec<u8> {
    y_ok(Tc::from(1usize), b, opts)
}
fn y_err(b: &[u8], opts: &Opt) -> E {
    let mut out = Vec::new();
    let err = ctx(Tc::from(1usize))
        .decode_y4m_bytes(b, *opts, &mut out)
        .unwrap_err();
    assert!(out.is_empty());
    err
}
fn fps(n: u32, d: u32) -> Opt {
    Opt::DEFAULT.with_y4m_frame_rate_override(Some(Y4mFrameRate::new(n, d).unwrap()))
}
fn min_y4m(r: &str) -> Vec<u8> {
    [
        format!("YUV4MPEG2 W64 H64 F{r} Ip A0:0 C420\nFRAME\n").as_bytes(),
        MIN_RAW,
    ]
    .concat()
}
fn assert_fs_err(b: &[u8], opts: &Opt, needle: &str) {
    assert!(matches!(
        y_err(b, opts),
        E::Output { source } if source.operation() == Op::SerializeY4m
            && source.source_kind() == "frame_set"
            && source.source_message().contains(needle)
    ));
}
fn assert_diag(err: &E, op: &str, kind: &str, needle: &str) {
    assert!(
        matches!(err, E::Output { source } if (source.operation().as_str(), source.source_kind()) == (op, kind))
    );
    let rep = DecodeDiagnosticReport::from_decode_error(err).unwrap();
    assert_eq!(
        (rep.diagnostic.rule_id, rep.diagnostic.spec_section),
        (OUTPUT_ERROR_RULE_ID, None)
    );
    assert!(
        matches!(rep.details, Det::OutputError(d) if (d.operation, d.source_kind) == (op, kind) && d.source_message.contains(needle))
    );
}

#[test]
fn minimal_fixture_decodes_to_exact_y4m_bytes() {
    assert_eq!(y1(MINIMAL_FIXTURE, &Opt::DEFAULT), min_y4m("30:1"));
}
#[test]
fn empty_ivf_y4m_fails_with_typed_empty_frame_set_error() {
    let opts = Opt::new(DecodeLimits::default().with_max_output_frames(LimT::Max(0)));
    assert_fs_err(&empty_avmenc_ivf(), &opts, "at least one decoded frame");
}
#[test]
fn raw_annex_b_payload_y4m_requires_frame_rate() {
    assert_fs_err(
        &MINIMAL_FIXTURE[44..],
        &Opt::DEFAULT,
        "caller-provided frame rate",
    );
}
#[test]
fn raw_annex_b_payload_decodes_to_exact_y4m_with_frame_rate() {
    const FX: &[u8] = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-2seq-compatible-intra-64x64.obu"
    );
    let mut raw = Vec::new();
    ctx(Tc::from(1usize))
        .decode_raw_bytes(FX, Opt::DEFAULT, &mut raw)
        .unwrap();
    assert_eq!(raw.len(), 2 * 6_144);
    let mut exp = b"YUV4MPEG2 W64 H64 F24000:1001 Ip A0:0 C420\n".to_vec();
    for fr in raw.chunks_exact(6_144) {
        exp.extend_from_slice(b"FRAME\n");
        exp.extend_from_slice(fr);
    }
    assert_eq!(y1(FX, &fps(24_000, 1_001)), exp);
}
#[test]
fn caller_frame_rate_overrides_ivf_timebase() {
    assert_eq!(
        y1(MINIMAL_FIXTURE, &fps(24_000, 1_001)),
        min_y4m("24000:1001")
    );
    let mono =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-mono-intra-64x64.ivf");
    let mut raw = Vec::new();
    ctx(Tc::from(1usize))
        .decode_raw_bytes(mono, Opt::DEFAULT, &mut raw)
        .unwrap();
    let (y4m, hdr) = (
        y1(mono, &Opt::DEFAULT),
        b"YUV4MPEG2 W64 H64 F1:1 Ip A0:0 Cmono\nFRAME\n",
    );
    assert_eq!(
        (&y4m[..hdr.len()], &y4m[hdr.len()..]),
        (hdr.as_slice(), raw.as_slice())
    );
}
#[test]
fn zero_ivf_timebase_fails_as_y4m_output_diagnostic_before_writer_success() {
    for inp in [tb(0, 30), tb(1, 0)] {
        assert_diag(
            &y_err(&inp, &Opt::DEFAULT),
            "serialize_y4m",
            "y4m",
            "invalid Y4M frame rate",
        );
    }
}
#[test]
fn caller_frame_rate_rescues_zero_ivf_timebase() {
    for inp in [tb(0, 30), tb(1, 0)] {
        assert_eq!(y1(&inp, &fps(30, 1)), min_y4m("30:1"));
    }
}
#[test]
fn y4m_output_is_deterministic_across_thread_policies() {
    let exp = min_y4m("30:1");
    for t in [Tc::from(1usize), Tc::Auto, Tc::from(2usize)] {
        assert_eq!(y_ok(t, MINIMAL_FIXTURE, &Opt::DEFAULT), exp);
    }
}
#[test]
fn caller_writer_io_error_maps_to_output_diagnostic() {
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
        .decode_y4m_bytes(MINIMAL_FIXTURE, Opt::DEFAULT, Fail)
        .unwrap_err();
    assert_diag(&err, "write_y4m_stream", "io", "closed writer");
}
