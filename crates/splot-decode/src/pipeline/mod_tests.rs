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

const MULTI_TG: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2tile-2group-intra-128x64-q80.ivf"
);
const DEFAULT_QM: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-qm-intra-64x64.ivf");
const OUTPUT_CI: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf");
const DEFAULT_QM_DIGEST: &str = "a3a64b8df33017ea9c6c54b94bc54f6694e7ccb5e00edade7d00208de09a14b4";

const OBU_SEQ: u8 = 0x04;
const OBU_TD: u8 = 0x08;
const OBU_CLK: u8 = 0x10;
const OBU_TG: u8 = 0x1C;
const OBU_TIP: u8 = 0x38;
const OBU_OPS: u8 = 0x48;
const OBU_FG: u8 = 0x5C;
const OBU_RES26: u8 = 0x68;

fn annexb_obus(bytes: &[u8]) -> Vec<ObuEnvelope<'_>> {
    let ParsedBitstream::AnnexB(p) = parse_bitstream_partial(bytes) else {
        panic!("expected AnnexB");
    };
    assert!(p.error.is_none());
    p.obus
}

fn concat_obus(headers: &[u8]) -> Vec<u8> {
    headers.iter().flat_map(|&h| [0x01, h]).collect()
}

fn lt(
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

fn unsupported_reason<T>(res: Result<T>) -> Option<&'static str> {
    match res {
        Err(DecodeError::UnsupportedFeature { unsupported }) => Some(unsupported.reason()),
        _ => None,
    }
}

fn ctx1() -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap()
}

#[test]
fn output_adapters_and_bitstream_fixtures_enforce_pipeline_contracts() {
    let mut bytes = OUTPUT_CI.to_vec();
    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(&bytes) else {
        panic!("expected IVF");
    };
    let off = ivf
        .frames
        .iter()
        .flat_map(|f| &f.obus)
        .find(|o| o.header.obu_type == ObuType::ContentInterpretation)
        .unwrap()
        .payload_offset()
        .get() as usize;
    bytes[off] |= 0b01;
    let ctx = ctx1();
    for res in [
        ctx.decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
            .map(drop),
        ctx.decode_raw_bytes(&bytes, DecodeOptions::default(), Vec::new()),
        ctx.decode_y4m_bytes(&bytes, DecodeOptions::default(), Vec::new()),
    ] {
        let Err(DecodeError::UnsupportedFeature { unsupported }) = res else {
            panic!("expected refusal");
        };
        assert_eq!(
            (unsupported.reason(), unsupported.byte_offset()),
            ("content_interpretation_reserved_bits", None)
        );
    }

    let opts = DecodeOptions::default();
    assert_eq!(
        DecodeContext::plan_bytes(MULTI_TG, opts)
            .unwrap()
            .frame_candidate_count(),
        1
    );
    let PipelineDecodedFrame::Eight(f) = decode_frame_from_plan(MULTI_TG, &opts).unwrap() else {
        panic!("expected 8-bit");
    };
    let y = crate::test_support::packed(f.y());
    assert!(y.len() == 128 * 64 && y.iter().all(|&s| s == 126));
    for p in [f.u().unwrap(), f.v().unwrap()] {
        assert!(crate::test_support::packed(p).iter().all(|&s| s == 128));
    }

    let rep = ctx
        .decode_frame_report_bytes(DEFAULT_QM, opts, picture_digest)
        .unwrap();
    assert_eq!(
        (rep.frames.len(), rep.frames[0].value.as_str()),
        (1, DEFAULT_QM_DIGEST)
    );

    let empty = empty_avmenc_ivf();
    let plan = DecodeContext::plan_bytes(&empty, opts).unwrap();
    assert_eq!((plan.obu_count(), plan.frame_candidate_count()), (0, 0));
    assert!(decode_frames_from_plan(&empty, &opts).unwrap().is_empty());

    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(DEFAULT_QM) else {
        panic!("expected IVF");
    };
    let mut bad_prefix = ivf.frames[0].frame.payload.to_vec();
    let meta_at = bad_prefix.len();
    bad_prefix.extend([5, 0x20, 0x22, 9, 0, 0x80]);
    assert_eq!(
        unsupported_reason(ctx.decode_frame_report_bytes(&bad_prefix, opts, picture_digest)),
        Some("unexpected_leading_obu_after_key")
    );
    bad_prefix[meta_at + 2] |= 0x80;
    ctx.decode_frame_report_bytes(&bad_prefix, opts, picture_digest)
        .unwrap();
}

#[test]
fn in_band_long_term_prelude_and_continuation_prefix_rules() {
    let ok = InBandLongTermPrelude {
        frames: vec![
            lt(ObuType::ClosedLoopKey, 3, true, 4),
            lt(ObuType::OpenLoopKey, 7, true, 6),
        ],
    };
    assert!(
        ok.validate_required_with(&[3, 7], ByteOffset::new(20), |id, idx| {
            (id, idx) == (3, 4) || (id, idx) == (7, 6)
        })
        .is_ok()
    );
    for (frames, req, avail, expected) in [
        (
            vec![],
            &[3u32][..],
            true,
            "random_access_long_term_reference_missing",
        ),
        (
            vec![lt(ObuType::ClosedLoopKey, 3, false, 4)],
            &[3],
            true,
            "random_access_long_term_reference_visible",
        ),
        (
            vec![lt(ObuType::ClosedLoopKey, 3, true, 4)],
            &[3],
            false,
            "random_access_long_term_reference_slot_unavailable",
        ),
        (
            vec![
                lt(ObuType::OpenLoopKey, 7, true, 6),
                lt(ObuType::ClosedLoopKey, 3, true, 4),
            ],
            &[3, 7],
            true,
            "random_access_long_term_reference_order",
        ),
    ] {
        let p = InBandLongTermPrelude { frames };
        assert_eq!(
            unsupported_reason(p.validate_required_with(req, ByteOffset::new(20), |_, _| avail)),
            Some(expected)
        );
    }
    let mut tu = InBandLongTermPrelude {
        frames: vec![lt(ObuType::ClosedLoopKey, 3, true, 4)],
    };
    tu.begin_frame(true);
    assert_eq!(
        unsupported_reason(tu.validate_required_with(&[3], ByteOffset::new(20), |_, _| true)),
        Some("random_access_long_term_reference_missing")
    );

    let rec = |byte: u8, bits: u64| {
        let b = [byte];
        RecordedFrameHeaderBits::record(&mut BitReader::new(&b, ByteOffset::new(0)), bits).unwrap()
    };
    let r4 = rec(0xa0, 4);
    assert!(matches!(
        continuation_structure_start_bits(annexb_obus(&[0x02, OBU_CLK, 0x00])[0], &r4),
        Ok(2)
    ));
    assert!(matches!(
        continuation_structure_start_bits(annexb_obus(&[0x02, OBU_CLK, 0x68])[0], &r4),
        Ok(6)
    ));
    assert!(
        continuation_structure_start_bits(annexb_obus(&[0x02, OBU_CLK, 0x40])[0], &rec(0x80, 1))
            .is_err()
    );
    assert!(
        continuation_structure_start_bits(annexb_obus(&[0x02, OBU_CLK, 0x60])[0], &rec(0x80, 8))
            .is_err()
    );
}

#[test]
fn obu_limits_reserved_filtering_and_frame_unit_ordering() {
    let pad = [0x01, ObuType::Padding.raw() << 2].repeat(256);
    let lim = crate::DecodeLimits::unlimited().with_max_obus(crate::DecodeLimitThreshold::Max(128));
    for cap in [0, 4] {
        let mut obus = Vec::with_capacity(cap);
        let mut scan = CandidateScan::new(&DecodeOptions::new(lim));
        let mut cur = unit_obus(SourceBytes::from(pad.as_slice()));
        assert!(matches!(
            scan_record_prefix(&mut scan, &mut cur, None, lim, true, &mut obus),
            Err(DecodeError::Limit { source }) if source.name() == DecodeLimitName::MaxObus
        ));
        assert_eq!(obus.capacity(), cap);
    }

    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(DEFAULT_QM) else {
        panic!("expected IVF");
    };
    let ctx = ctx1();
    for hdr in [OBU_RES26, ObuType::Padding.raw() << 2] {
        let mut payload = ivf.frames[0].frame.payload.to_vec();
        let count = annexb_obus(&payload).len() as u64;
        payload.extend([0x02, hdr, 0x80]);
        let mut bytes = Vec::new();
        write_ivf_header(&mut bytes, &IvfHeader::new(*b"AV02", 64, 64, 24, 1, 1)).unwrap();
        write_ivf_frame(&mut bytes, 0, &payload).unwrap();
        let opts = DecodeOptions::new(
            crate::DecodeLimits::default().with_max_obus(crate::DecodeLimitThreshold::Max(count)),
        );
        let one = opts.with_output_frame_limit(core::num::NonZeroU64::new(1));
        assert_eq!(
            ctx.decode_frame_report_bytes(&bytes, one, picture_digest)
                .unwrap()
                .frames[0]
                .value,
            DEFAULT_QM_DIGEST
        );
        assert!(matches!(
            ctx.decode_frame_report_bytes(&bytes, opts, picture_digest),
            Err(DecodeError::Limit { source }) if source.name() == DecodeLimitName::MaxObus
        ));
    }

    let payload = [
        &[0x02, 0x00, 0x80][..],
        &[0x01, OBU_TD],
        &[0x02, OBU_RES26, 0x80],
        &[0x01, OBU_SEQ],
        &[0x01, OBU_CLK],
    ]
    .concat();
    let opts = DecodeOptions::default();
    assert_eq!(plan_byte_stream(&payload, &opts).unwrap().obu_count(), 5);
    let mut obus = Vec::new();
    runtime_obus(unit_obus(SourceBytes::from(payload.as_slice())), &mut obus).unwrap();
    assert!(obus.len() == 3 && obus.iter().all(|o| !o.header.obu_type.is_reserved()));

    let mut ivf_bytes = Vec::new();
    write_ivf_header(&mut ivf_bytes, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
    write_ivf_frame(&mut ivf_bytes, 0, &payload).unwrap();
    assert_eq!(plan_byte_stream(&ivf_bytes, &opts).unwrap().obu_count(), 5);
    let mut src =
        crate::bitstream::byte_stream::ReaderUnits::new(ivf_bytes.as_slice(), opts.limits());
    let unit = src.next_unit(&mut Vec::new()).unwrap().unwrap();
    obus.clear();
    runtime_obus(unit_obus(unit.bytes.view()), &mut obus).unwrap();
    assert!(obus.len() == 3 && obus.iter().all(|o| !o.header.obu_type.is_reserved()));

    for (hdrs, exp_len, prefix_idx, exp_slice) in [
        (&[OBU_TD, OBU_OPS, OBU_SEQ, OBU_CLK, OBU_TG][..], 4, 4, 4..4),
        (
            &[OBU_TD, OBU_OPS, OBU_SEQ, OBU_FG, OBU_CLK, OBU_FG, OBU_TG],
            5,
            6,
            5..6,
        ),
        (
            &[OBU_TD, OBU_SEQ, OBU_CLK, OBU_FG, OBU_TG, OBU_TD, OBU_TG],
            3,
            4,
            3..4,
        ),
    ] {
        let bytes = concat_obus(hdrs);
        let obus = annexb_obus(&bytes);
        let ([td, seq, key], len) = require_leading_frame_unit(&obus).unwrap();
        assert_eq!(
            (
                td.header.obu_type,
                seq.header.obu_type,
                key.header.obu_type,
                len
            ),
            (
                ObuType::TemporalDelimiter,
                ObuType::SequenceHeader,
                ObuType::ClosedLoopKey,
                exp_len
            )
        );
        assert_eq!(frame_prefix(&obus, prefix_idx).unwrap(), &obus[exp_slice]);
        if hdrs.len() == 7 && hdrs[3] == OBU_FG && hdrs[4] == OBU_CLK {
            let lp = leading_prefix_obus(&obus).unwrap();
            assert_eq!(
                (lp.len(), lp[2].offset, lp[3].header.obu_type),
                (4, seq.offset, ObuType::FilmGrain)
            );
            assert!(
                require_inter_frame_units(&obus, len, "unexpected_leading_obu_after_key").is_ok()
            );
        } else if hdrs.len() == 5 {
            assert!(
                require_inter_frame_units(&obus, len, "unexpected_leading_obu_after_key").is_ok()
            );
        } else {
            assert_eq!(frame_prefix(&obus, 6).unwrap(), &obus[5..6]);
            assert!(require_inter_obu_order(&obus[5..]).is_ok());
        }
    }
    for inter in [&[OBU_TD, OBU_TIP][..], &[OBU_TD, OBU_FG, OBU_TIP]] {
        assert!(require_inter_obu_order(&annexb_obus(&concat_obus(inter))).is_ok());
    }
}
