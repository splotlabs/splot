// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multi-extended-layer decode isolation, selection, streaming, resource-budget, and conformance tests.

#![expect(clippy::unwrap_used)]

mod common;

#[path = "extended_layers/regenerated.rs"]
mod regenerated;

use std::io;

use common::{
    ChunkedReader, append_picture_raw, context, sha256_hex, stream_decode_with_settings,
    stream_pictures, temporal_units, write_obu,
};
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::metadata::MetadataType;
use splot_core::obu::{ObuHeader, ParsedObu, PayloadStatus, read_obu_header_from_slice};
use splot_core::span::ByteOffset;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};
use splot_core::write::BitWriter;
use splot_decode::{
    DataProps, DecodeContext, DecodeError, DecodeFrameReport, DecodeLimitThreshold, DecodeLimits,
    DecodeOptions, Decoder, DecoderSettings, EmbeddedLayerSelection, ExtendedLayerSelection,
    FrameDelay, Picture, TemporalLayerSelection, ThreadCount,
};
use splot_recon::Y4mFrameRate;

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $name))
    };
}

const XLAYER3_7_ISOLATION: &[u8] = fixture!("syn-xlayer3-7-global-lcr-isolation.obu");
const XLAYER3_7_10BIT: &[u8] = fixture!("syn-xlayer3-7-global-lcr-10bit.obu");
const XLAYER3_7_LAYERED_MIXED: &[u8] = fixture!("syn-xlayer3-7-layered-mixed.obu");
const XLAYER1_ONLY_176X144: &[u8] = fixture!("syn-5frame-xlayer1-only-176x144.ivf");

const SHA_ISO_INPUT: &str = "87e62f3da20ce7690dfe0d7a69cb97e15b1ad279e651650d86b4722e410456b2";
const SHA_ISO_X3: &str = "8bdd46a3f2c2af0d989621bd90253a101ee29a5e2274062301dcce60f9398c46";
const SHA_ISO_X7: &str = "0abae5b2ef2bf8a1b8d2000e927da1f55ccd1083ea92d755c45a2893cd057b8e";
const SHA_10B_X3: &str = "49bb757a8539e871f291d96bc62632159f6eea670431a1e04808c3700d52ef94";
const SHA_10B_X7: &str = "32ea1a187f3332e64a900fea920db9e32c82ac0fb68e86af36c91709955dd40e";
const SHA_LAY_X3: &str = "80f2b107ff4512837e25b724f380259077ad451f73e7cb2c046e64feee8062cc";
const SHA_LAY_X7: &str = "8762b65ff05fd6aa3b144f2b0675544f17c61ae8fd8431dbe9f2c7aad9c1598b";
const SHA_X1_ONLY: &str = "027375b43be1226e72df68a996edbc937ae747db39e4ab5da964e50811fa0b4d";

fn xl(bits: u8) -> ExtendedLayerId {
    ExtendedLayerId::from_bits(bits)
}

fn xl_target(bits: u8) -> ExtendedLayerSelection {
    ExtendedLayerSelection::Target(xl(bits))
}

fn xl_opts(sel: ExtendedLayerSelection) -> DecodeOptions {
    DecodeOptions::default().with_extended_layer_selection(sel)
}

fn decode_xl(bytes: &[u8], sel: ExtendedLayerSelection) -> Result<Vec<Picture>, DecodeError> {
    stream_decode_with_settings(
        bytes,
        &DecoderSettings::default().with_extended_layer_selection(sel),
    )
}

#[expect(
    clippy::large_types_passed_by_value,
    reason = "matches DecodeContext::decode_frame_report_bytes signature"
)]
fn report(bytes: &[u8], opts: DecodeOptions) -> Result<DecodeFrameReport<String>, DecodeError> {
    context(1, 2).decode_frame_report_bytes(bytes, opts, common::picture_digest)
}

fn assert_x3_x7(pics: &[Picture], sha3: &str, sha7: &str) {
    assert_eq!(sha256_hex(&raw_for_xlayer(pics, 3)), sha3);
    assert_eq!(sha256_hex(&raw_for_xlayer(pics, 7)), sha7);
}

fn assert_malformed_sec(err: &DecodeError, sec: &str) {
    assert!(
        matches!(err, DecodeError::MalformedSource { issue } if issue.spec_section() == Some(sec)),
        "got {err:?}"
    );
}

fn pictures_to_raw(pictures: &[&Picture]) -> Vec<u8> {
    let mut out = Vec::new();
    for picture in pictures {
        append_picture_raw(picture, &mut out);
    }
    out
}

fn raw_for_xlayer(pictures: &[Picture], xlayer: u8) -> Vec<u8> {
    let filtered: Vec<&Picture> = pictures
        .iter()
        .filter(|pic| pic.extended_layer_id().get() == xlayer)
        .collect();
    pictures_to_raw(&filtered)
}

fn raw_via_context(bytes: &[u8], options: &DecodeOptions) -> Vec<u8> {
    let mut out = Vec::new();
    context(1, 2)
        .decode_raw_bytes(bytes, *options, &mut out)
        .unwrap();
    out
}

fn push_obu(out: &mut Vec<u8>, header: ObuHeader, payload: &[u8]) {
    let mut bw = BitWriter::new();
    write_obu(&mut bw, header, payload);
    out.extend_from_slice(&bw.into_bytes());
}

fn write_global_lcr_annexb(global_id: u8, xlayer_map: u32, doh: bool) -> Vec<u8> {
    let mut body = BitWriter::new();
    body.write_bits_u8(global_id, 3).unwrap();
    body.write_bits(xlayer_map, 31).unwrap();
    body.write_bits_u8(0, 5).unwrap();
    body.write_bits_u8(0, 7).unwrap();
    body.write_flag(doh).unwrap();
    body.write_flag(false).unwrap();
    body.write_bits_u8(0, 8).unwrap();
    body.write_bit(0).unwrap();
    let rem = body.bit_len() % 8;
    body.write_trailing_bits(if rem == 0 { 8 } else { 8 - rem })
        .unwrap();
    let mut out = Vec::new();
    push_obu(
        &mut out,
        ObuHeader {
            has_header_extension: true,
            obu_type: ObuType::LayerConfigurationRecord,
            temporal_layer_id: TemporalLayerId::BASE,
            embedded_layer_id: EmbeddedLayerId::BASE,
            extended_layer_id: GLOBAL_XLAYER_ID,
            header_size_bytes: 2,
        },
        &body.into_bytes(),
    );
    out
}

fn body_bit_len(payload: &[u8]) -> usize {
    for (idx, &byte) in payload.iter().enumerate().rev() {
        if byte != 0 {
            return idx * 8 + (7 - byte.trailing_zeros() as usize);
        }
    }
    0
}

fn patch_bits(payload: &[u8], start_bit: usize, width: usize, value: u32) -> Vec<u8> {
    let mut buf = payload.to_vec();
    for i in 0..width {
        let bit = start_bit + i;
        let on = (value >> (width - 1 - i)) & 1 != 0;
        let mask = 1u8 << (7 - (bit % 8));
        if on {
            buf[bit / 8] |= mask;
        } else {
            buf[bit / 8] &= !mask;
        }
    }
    buf
}

fn append_obu_with_seq_id(
    out: &mut Vec<u8>,
    env: &ObuEnvelope<'_>,
    header: ObuHeader,
    seq_id: u32,
) {
    if header.obu_type == ObuType::SequenceHeader || header.obu_type == ObuType::MultiFrameHeader {
        let total = body_bit_len(env.payload);
        let mut r = BitReader::new(env.payload, env.offset);
        let _old_id = r.read_uvlc().unwrap();
        let mut w = BitWriter::new();
        w.write_uvlc(seq_id).unwrap();
        let mut pos = r.consumed_bits() as usize;
        while pos < total {
            w.write_bit(u8::from(r.read_flag().unwrap())).unwrap();
            pos += 1;
        }
        w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
        push_obu(out, header, &w.into_bytes());
    } else {
        push_obu(out, header, env.payload);
    }
}

#[test]
fn routing_header_unit_vectors_and_flat_output_rejection() {
    assert_eq!(sha256_hex(XLAYER3_7_ISOLATION), SHA_ISO_INPUT);
    for (bytes, obu_type, ext, xlayer) in [
        (&[0x84u8, 0x03][..], ObuType::SequenceHeader, true, xl(3)),
        (&[0x84, 0x07][..], ObuType::SequenceHeader, true, xl(7)),
        (
            &[0x08][..],
            ObuType::TemporalDelimiter,
            false,
            GLOBAL_XLAYER_ID,
        ),
    ] {
        let hdr = read_obu_header_from_slice(bytes, ByteOffset::new(0)).unwrap();
        assert_eq!(
            (
                hdr.obu_type,
                hdr.has_header_extension,
                hdr.extended_layer_id
            ),
            (obu_type, ext, xlayer)
        );
        if ext {
            assert_eq!(hdr.embedded_layer_id, EmbeddedLayerId::BASE);
        }
    }
    let plan = DecodeContext::plan_bytes(
        &[0x01, 0x08, 0x02, 0x84, 0x03, 0x02, 0x84, 0x07],
        DecodeOptions::DEFAULT,
    )
    .unwrap();
    let xlayers: Vec<_> = plan.obus().map(|o| o.header().extended_layer_id).collect();
    assert_eq!(xlayers, [GLOBAL_XLAYER_ID, xl(3), xl(7)]);

    let fps = Y4mFrameRate::new(25, 1).unwrap();
    for sel in [
        ExtendedLayerSelection::All,
        ExtendedLayerSelection::OutputMask((1 << 3) | (1 << 7)),
    ] {
        let opts = xl_opts(sel);
        for err in [
            context(1, 2)
                .decode_raw_bytes(XLAYER3_7_ISOLATION, opts, io::sink())
                .unwrap_err(),
            context(1, 2)
                .decode_y4m_bytes(
                    XLAYER3_7_10BIT,
                    opts.with_y4m_frame_rate_override(Some(fps)),
                    io::sink(),
                )
                .unwrap_err(),
        ] {
            assert!(matches!(
                err,
                DecodeError::UnsupportedFeature { ref unsupported }
                    if unsupported.reason() == "multiple_extended_layers_flat_output"
            ));
        }
    }
    let mut y4m_out = Vec::new();
    context(1, 2)
        .decode_y4m_bytes(
            XLAYER3_7_ISOLATION,
            xl_opts(xl_target(7)).with_y4m_frame_rate_override(Some(fps)),
            &mut y4m_out,
        )
        .unwrap();
    assert!(y4m_out.starts_with(b"YUV4MPEG2 W96 H64 "));
}

#[test]
fn avm_digest_parity_across_full_target_mask_and_3d_selections() {
    let iso_meta = [
        (3, 64, 64),
        (7, 96, 64),
        (3, 64, 64),
        (7, 96, 64),
        (3, 80, 64),
        (7, 96, 64),
        (3, 80, 64),
        (7, 96, 64),
    ];
    for sel in [
        ExtendedLayerSelection::All,
        ExtendedLayerSelection::OutputMask((1 << 3) | (1 << 7)),
    ] {
        let settings = DecoderSettings::default()
            .with_threads(ThreadCount::from(1usize))
            .with_frame_delay(FrameDelay::from(2usize))
            .with_extended_layer_selection(sel);
        let pics = stream_decode_with_settings(XLAYER3_7_ISOLATION, &settings).unwrap();
        let meta: Vec<_> = pics
            .iter()
            .map(|p| (p.extended_layer_id().get(), p.width(), p.height()))
            .collect();
        assert_eq!(meta, iso_meta);
        assert_x3_x7(&pics, SHA_ISO_X3, SHA_ISO_X7);
    }
    let d3 = [(64usize, 64usize), (64, 64), (80, 64), (80, 64)];
    let d7 = [(96usize, 64usize); 4];
    for (sel, xlayer, sha, dims) in [
        (xl_target(3), 3u8, SHA_ISO_X3, d3),
        (
            ExtendedLayerSelection::OutputMask(1 << 3),
            3,
            SHA_ISO_X3,
            d3,
        ),
        (xl_target(7), 7, SHA_ISO_X7, d7),
        (
            ExtendedLayerSelection::OutputMask(1 << 7),
            7,
            SHA_ISO_X7,
            d7,
        ),
    ] {
        let raw = raw_via_context(XLAYER3_7_ISOLATION, &xl_opts(sel));
        assert_eq!(sha256_hex(&raw), sha);
        let pics = decode_xl(XLAYER3_7_ISOLATION, sel).unwrap();
        assert_eq!(
            pics.iter()
                .map(|p| (p.width(), p.height()))
                .collect::<Vec<_>>(),
            dims
        );
        assert!(pics.iter().all(|p| p.extended_layer_id().get() == xlayer));
        assert_eq!(raw_for_xlayer(&pics, xlayer), raw);
    }
    for (fixture, count, sha3, sha7) in [
        (XLAYER3_7_10BIT, 6, SHA_10B_X3, SHA_10B_X7),
        (XLAYER3_7_LAYERED_MIXED, 12, SHA_LAY_X3, SHA_LAY_X7),
    ] {
        let pics = decode_xl(fixture, ExtendedLayerSelection::All).unwrap();
        assert_eq!(pics.len(), count);
        assert_x3_x7(&pics, sha3, sha7);
    }
    for (layer, sha) in [(3, SHA_10B_X3), (7, SHA_10B_X7)] {
        assert_eq!(
            sha256_hex(&raw_via_context(
                XLAYER3_7_10BIT,
                &xl_opts(xl_target(layer))
            )),
            sha
        );
    }
    let pics_3d = stream_decode_with_settings(
        XLAYER3_7_LAYERED_MIXED,
        &DecoderSettings::default()
            .with_extended_layer_selection(ExtendedLayerSelection::OutputMask((1 << 3) | (1 << 7)))
            .with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY)
            .with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY),
    )
    .unwrap();
    let triple = |p: &Picture| {
        (
            p.extended_layer_id().get(),
            p.embedded_layer_id().get(),
            p.temporal_layer_id().get(),
        )
    };
    assert_eq!(
        pics_3d.iter().map(triple).collect::<Vec<_>>(),
        [(3, 0, 0), (7, 0, 0), (7, 0, 0), (7, 0, 0), (7, 0, 0)]
    );
    let x3_ml1_tl1 = stream_decode_with_settings(
        XLAYER3_7_LAYERED_MIXED,
        &DecoderSettings::default()
            .with_extended_layer_selection(xl_target(3))
            .with_embedded_layer_selection(EmbeddedLayerSelection::OutputMask(0b10))
            .with_temporal_layer_selection(TemporalLayerSelection::OutputMask(0b10)),
    )
    .unwrap();
    assert_eq!(x3_ml1_tl1.len(), 3);
    assert!(x3_ml1_tl1.iter().all(|p| triple(p) == (3, 1, 1)));

    for sel in [ExtendedLayerSelection::All, xl_target(1)] {
        let pics = decode_xl(XLAYER1_ONLY_176X144, sel).unwrap();
        assert_eq!(pics.len(), 5);
        assert!(
            pics.iter()
                .all(|p| (p.extended_layer_id().get(), p.width(), p.height()) == (1, 176, 144))
        );
        assert_eq!(sha256_hex(&raw_for_xlayer(&pics, 1)), SHA_X1_ONLY);
    }
    assert!(matches!(
        decode_xl(XLAYER1_ONLY_176X144, xl_target(0)),
        Err(DecodeError::UnsupportedFeature { unsupported })
            if unsupported.reason() == "missing_frame_candidate"
    ));
}

#[test]
fn shared_numeric_hls_ids_global_metadata_and_streaming_recovery() {
    let mut collided_a = Vec::new();
    for env in parse_annex_b_obus(XLAYER3_7_ISOLATION).unwrap() {
        if env.header.extended_layer_id.get() == 7 {
            append_obu_with_seq_id(&mut collided_a, &env, env.header, 0);
        } else {
            push_obu(&mut collided_a, env.header, env.payload);
        }
    }
    let pics_a = stream_decode_with_settings(
        &collided_a,
        &DecoderSettings::default().with_threads(ThreadCount::from(3usize)),
    )
    .unwrap();
    assert_eq!(pics_a.len(), 8);
    assert_x3_x7(&pics_a, SHA_ISO_X3, SHA_ISO_X7);

    let (tus_8b, tus_10b) = (
        temporal_units(XLAYER3_7_LAYERED_MIXED),
        temporal_units(XLAYER3_7_10BIT),
    );
    let mut collided_b = Vec::new();
    for i in 0..3 {
        for (tu, dst) in [(&tus_10b[i], 3u8), (&tus_8b[i], 7u8)] {
            for env in parse_annex_b_obus(tu).unwrap() {
                let mut hdr = env.header;
                let global = hdr.obu_type == ObuType::TemporalDelimiter
                    || (hdr.obu_type == ObuType::LayerConfigurationRecord
                        && hdr.extended_layer_id == GLOBAL_XLAYER_ID);
                if global {
                    if dst == 3 {
                        push_obu(&mut collided_b, hdr, env.payload);
                    }
                } else if hdr.extended_layer_id.get() == 7 {
                    hdr.extended_layer_id = xl(dst);
                    append_obu_with_seq_id(&mut collided_b, &env, hdr, 0);
                }
            }
        }
    }
    let pics_b = decode_xl(&collided_b, ExtendedLayerSelection::All).unwrap();
    assert_eq!(pics_b.len(), 6);
    assert_eq!(sha256_hex(&raw_for_xlayer(&pics_b, 3)), SHA_10B_X7);
    assert_eq!(
        raw_via_context(&collided_b, &xl_opts(xl_target(7))),
        raw_for_xlayer(&pics_b, 7)
    );

    let mut mg_payload = vec![0x00, 0x00, 0x01, 0x10, 0x04, 0x68, 0x00];
    mg_payload.extend_from_slice(&(1u32 << 3).to_be_bytes());
    mg_payload.extend_from_slice(&[0x01, 0x00, 0x64, 0x00, 0x32, 0x80]);
    let mut mg_obu = Vec::new();
    push_obu(
        &mut mg_obu,
        ObuHeader {
            has_header_extension: true,
            obu_type: ObuType::MetadataGroup,
            temporal_layer_id: TemporalLayerId::BASE,
            embedded_layer_id: EmbeddedLayerId::BASE,
            extended_layer_id: GLOBAL_XLAYER_ID,
            header_size_bytes: 2,
        },
        &mg_payload,
    );
    assert!(matches!(
        parse_annex_b_obus(&mg_obu).unwrap()[0]
            .payload_status()
            .unwrap(),
        PayloadStatus::Parsed(ParsedObu::MetadataGroup(_))
    ));
    let tus = temporal_units(XLAYER3_7_ISOLATION);
    let (mut with_mg, mut inserted) = (Vec::new(), false);
    for env in parse_annex_b_obus(&tus[0]).unwrap() {
        push_obu(&mut with_mg, env.header, env.payload);
        if env.header.obu_type == ObuType::LayerConfigurationRecord && !inserted {
            with_mg.extend_from_slice(&mg_obu);
            inserted = true;
        }
    }
    assert!(inserted);
    for tu in &tus[1..] {
        with_mg.extend_from_slice(tu);
    }
    let pics = decode_xl(&with_mg, ExtendedLayerSelection::All).unwrap();
    assert_eq!(pics.len(), 8);
    assert_eq!(
        (pics[0].extended_layer_id().get(), pics[0].metadata().len()),
        (3, 1)
    );
    assert_eq!(pics[0].metadata()[0].metadata_type, MetadataType::HdrCll);
    assert_eq!(pics[1].extended_layer_id().get(), 7);
    assert!(pics[1].metadata().is_empty() && pics[2].metadata().is_empty());

    let expected = report(XLAYER3_7_ISOLATION, DecodeOptions::DEFAULT).unwrap();
    for threads in [1usize, 3, 12] {
        for chunk in [1usize, 7] {
            let rep = context(threads, 2)
                .decode_frame_report_reader(
                    ChunkedReader::new(XLAYER3_7_ISOLATION, &[chunk]),
                    DecodeOptions::DEFAULT,
                    common::picture_digest,
                )
                .unwrap();
            assert_eq!(rep.frames.len(), expected.frames.len());
            for (got, exp) in rep.frames.iter().zip(&expected.frames) {
                assert_eq!(got.value, exp.value);
            }
            for (xlayer, sha) in [(3u8, SHA_ISO_X3), (7u8, SHA_ISO_X7)] {
                let mut raw = Vec::new();
                context(threads, 2)
                    .decode_raw_reader(
                        ChunkedReader::new(XLAYER3_7_ISOLATION, &[chunk]),
                        xl_opts(xl_target(xlayer)),
                        &mut raw,
                    )
                    .unwrap();
                assert_eq!(sha256_hex(&raw), sha);
            }
        }
    }
    let mut dec = Decoder::new(DecoderSettings::default()).unwrap();
    for tu in &tus[..2] {
        let _ = dec.send_data(tu, DataProps::default()).unwrap();
        while dec.get_picture().unwrap().is_some() {}
    }
    dec.flush();
    while dec.get_picture().unwrap().is_some() {}
    let post_flush = stream_pictures(&mut dec, XLAYER3_7_ISOLATION).unwrap();
    assert_eq!(post_flush.len(), 8);
    assert_x3_x7(&post_flush, SHA_ISO_X3, SHA_ISO_X7);
}

#[test]
fn negative_lcr_scope_leading_prefix_corruption_and_aggregate_bounds() {
    let iso_units = temporal_units(XLAYER3_7_ISOLATION);
    let tu0_obus = parse_annex_b_obus(&iso_units[0]).unwrap();
    let mut leading = Vec::new();
    for obu in &tu0_obus {
        if obu.header.obu_type == ObuType::TemporalDelimiter
            || obu.header.extended_layer_id.get() == 3
        {
            push_obu(&mut leading, obu.header, obu.payload);
        }
    }
    let grain = tu0_obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::FilmGrain)
        .unwrap();
    push_obu(&mut leading, grain.header, grain.payload);
    let offset = parse_annex_b_obus(&leading).unwrap().last().unwrap().offset;
    leading.extend_from_slice(XLAYER3_7_ISOLATION);
    for layer in [3, 7] {
        assert!(
            matches!(
                context(1, 1).decode_frame_report_bytes(&leading, xl_opts(xl_target(layer)), common::picture_digest),
                Err(DecodeError::UnsupportedFeature { unsupported })
                    if unsupported.reason() == "unexpected_leading_obu_after_key"
                        && unsupported.byte_offset() == Some(offset)
            ),
            "selected layer {layer}"
        );
    }

    for invalid in [
        xl_target(31),
        ExtendedLayerSelection::OutputMask(0),
        ExtendedLayerSelection::OutputMask(1u32 << 31),
    ] {
        assert!(matches!(
            DecodeContext::plan_bytes(XLAYER3_7_ISOLATION, xl_opts(invalid)),
            Err(DecodeError::InvalidExtendedSelection { .. })
        ));
        assert!(matches!(
            Decoder::new(DecoderSettings::default().with_extended_layer_selection(invalid)),
            Err(DecodeError::InvalidExtendedSelection { .. })
        ));
    }

    let partial_lcr = write_global_lcr_annexb(1, 1 << 3, true);
    let (mut missing_lcr, mut mismatched_lcr) = (Vec::new(), Vec::new());
    let (mut global_seq, mut bad_td, mut corrupted_x7) = (Vec::new(), Vec::new(), Vec::new());
    for env in parse_annex_b_obus(XLAYER3_7_ISOLATION).unwrap() {
        if env.header.obu_type == ObuType::LayerConfigurationRecord {
            mismatched_lcr.extend_from_slice(&partial_lcr);
        } else {
            push_obu(&mut missing_lcr, env.header, env.payload);
            push_obu(&mut mismatched_lcr, env.header, env.payload);
        }
        let mut h_seq = env.header;
        if h_seq.obu_type == ObuType::SequenceHeader {
            h_seq.extended_layer_id = GLOBAL_XLAYER_ID;
        }
        push_obu(&mut global_seq, h_seq, env.payload);
        let mut h_td = env.header;
        if h_td.obu_type == ObuType::TemporalDelimiter {
            h_td.has_header_extension = true;
            h_td.extended_layer_id = xl(3);
            h_td.header_size_bytes = 2;
        }
        push_obu(&mut bad_td, h_td, env.payload);
        if env.header.obu_type == ObuType::RegularTileGroup
            && env.header.extended_layer_id.get() == 7
        {
            let mut bad = env.payload.to_vec();
            let len = bad.len();
            bad[len - 1] ^= 0xff;
            if len > 8 {
                bad[len / 2] ^= 0xa5;
            }
            push_obu(&mut corrupted_x7, env.header, &bad);
        } else {
            push_obu(&mut corrupted_x7, env.header, env.payload);
        }
    }
    for stream in [&missing_lcr, &mismatched_lcr] {
        assert!(matches!(
            report(stream, DecodeOptions::DEFAULT),
            Err(DecodeError::MalformedSource { .. })
        ));
    }
    for stream in [&global_seq, &bad_td] {
        assert!(matches!(
            DecodeContext::plan_bytes(stream, DecodeOptions::DEFAULT),
            Err(DecodeError::UnsupportedStructure { .. })
        ));
    }
    assert_eq!(
        sha256_hex(&raw_via_context(&corrupted_x7, &xl_opts(xl_target(3)))),
        SHA_ISO_X3
    );
    assert!(report(&corrupted_x7, DecodeOptions::DEFAULT).is_err());

    for (fixture, delay, limits) in [
        (
            XLAYER3_7_ISOLATION,
            2usize,
            DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::Max(4)),
        ),
        (
            XLAYER3_7_10BIT,
            1,
            DecodeLimits::default()
                .with_max_reference_store_bytes(DecodeLimitThreshold::Max(80_000)),
        ),
    ] {
        let ctx = context(1, delay);
        assert!(
            ctx.decode_raw_bytes(
                fixture,
                DecodeOptions::new(limits).with_extended_layer_selection(xl_target(3)),
                io::sink()
            )
            .is_ok()
        );
        assert!(matches!(
            ctx.decode_frame_report_bytes(
                fixture,
                DecodeOptions::new(limits),
                common::picture_digest
            ),
            Err(DecodeError::Limit { .. })
        ));
    }
}

#[test]
fn global_and_local_lcr_parent_and_agreement_rules() {
    for split_refs in [false, true] {
        let mut bytes = Vec::new();
        for (tu, unit) in temporal_units(XLAYER3_7_ISOLATION).iter().enumerate() {
            for env in parse_annex_b_obus(unit).unwrap() {
                let hdr = env.header;
                if let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(rec)) =
                    env.payload_status().unwrap()
                    && matches!(rec.as_ref(), LayerConfigurationRecord::Global(_))
                {
                    if split_refs || tu < 2 {
                        push_obu(&mut bytes, hdr, env.payload);
                    }
                    if split_refs || tu >= 2 {
                        push_obu(&mut bytes, hdr, &patch_bits(env.payload, 0, 3, 2));
                    }
                    continue;
                }
                if (split_refs && hdr.extended_layer_id.get() == 7 || !split_refs && tu >= 2)
                    && let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) =
                        env.payload_status().unwrap()
                {
                    let mut r = BitReader::new(env.payload, env.offset);
                    let _ = r.read_uvlc().unwrap();
                    let _ = r.read_bits(11).unwrap();
                    if seq.general.seq_level_idx.get() > 3
                        && !seq.general.single_picture_header_flag
                    {
                        let _ = r.read_flag().unwrap();
                    }
                    let _ = (r.read_uvlc().unwrap(), r.read_uvlc().unwrap());
                    let start = r.consumed_bits() as usize;
                    push_obu(&mut bytes, hdr, &patch_bits(env.payload, start, 3, 2));
                } else {
                    push_obu(&mut bytes, hdr, env.payload);
                }
            }
        }
        let batch = context(3, 2).decode_frame_report_bytes(
            &bytes,
            DecodeOptions::default(),
            common::picture_digest,
        );
        let streaming = decode_xl(&bytes, ExtendedLayerSelection::All);
        if split_refs {
            assert_malformed_sec(&batch.unwrap_err(), "6.8.2");
            assert_malformed_sec(&streaming.unwrap_err(), "6.8.2");
        } else {
            assert_eq!(batch.unwrap().frames.len(), 8);
            assert_x3_x7(&streaming.unwrap(), SHA_ISO_X3, SHA_ISO_X7);
        }
    }

    let mut bad_parent = Vec::new();
    for env in parse_annex_b_obus(XLAYER3_7_LAYERED_MIXED).unwrap() {
        let mut payload = env.payload.to_vec();
        if env.header.obu_type == ObuType::LayerConfigurationRecord
            && env.header.extended_layer_id.get() == 3
        {
            assert_eq!(payload[0], 0x24);
            payload[0] = 0x04;
        }
        push_obu(&mut bad_parent, env.header, &payload);
    }
    assert_malformed_sec(
        &report(&bad_parent, DecodeOptions::default()).unwrap_err(),
        "6.8.2",
    );

    let shared = fixture!("syn-xlayer3-7-9-shared-global-parent.obu");
    for (sel, expected_count) in [
        (ExtendedLayerSelection::All, 12),
        (ExtendedLayerSelection::OutputMask((1 << 7) | (1 << 9)), 8),
    ] {
        let batch = context(3, 2)
            .decode_frame_report_bytes(shared, xl_opts(sel), common::picture_digest)
            .unwrap();
        let streaming = decode_xl(shared, sel).unwrap();
        assert_eq!(
            (batch.frames.len(), streaming.len()),
            (expected_count, expected_count)
        );
        assert_eq!(sha256_hex(&raw_for_xlayer(&streaming, 7)), SHA_ISO_X7);
        assert_eq!(sha256_hex(&raw_for_xlayer(&streaming, 9)), SHA_ISO_X7);
        if sel == ExtendedLayerSelection::All {
            assert_eq!(sha256_hex(&raw_for_xlayer(&streaming, 3)), SHA_ISO_X3);
        } else {
            assert!(raw_for_xlayer(&streaming, 3).is_empty());
        }
    }
}
