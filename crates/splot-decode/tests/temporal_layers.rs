// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal enhancement layer (`D-2`) decode, dependency selection, streaming,

#![expect(clippy::unwrap_used)]

mod common;

use core::num::NonZeroU64;

use common::{
    ChunkedReader, context, pictures_to_raw, stream_decode_with_settings, stream_pictures,
    temporal_units, write_obu,
};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::bitio::BitReader;
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::obu::ObuHeader;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
use splot_core::write::BitWriter;
use splot_decode::{
    DataProps, DecodeContext, DecodeError, DecodeFrameReport, DecodeLimitThreshold, DecodeLimits,
    DecodeOptions, DecodePlannedObuRole, Decoder, DecoderSettings, FrameDelay, SendStatus,
    TemporalLayerSelection, ThreadCount,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $name))
    };
}

const TLAYER2_BASE_AND_ENH: &[u8] = fixture!("syn-tlayer2-base-and-enhancement-64x64.obu");
const TLAYER2_DEP_8BIT: &[u8] = fixture!("syn-tlayer2-dependent-8bit.ivf");
const TLAYER2_DEP_10BIT: &[u8] = fixture!("syn-tlayer2-dependent-10bit.ivf");
const TLAYER4_SPARSE: &[u8] = fixture!("syn-tlayer4-sparse-dependencies.obu");
const TLAYER2_REPRO_8BIT: &[u8] = fixture!("syn-tlayer2-reproducible-8bit.ivf");
const TLAYER2_REPRO_10BIT: &[u8] = fixture!("syn-tlayer2-reproducible-10bit.ivf");
const TLAYER4_REPRO_SPARSE: &[u8] = fixture!("syn-tlayer4-reproducible-sparse.obu");

const TL2_4: &[u8] = &[0, 1, 0, 1];
const TL4_5: &[u8] = &[0, 1, 2, 3, 0];

const BASE_ENH_DIGESTS: &[&str] = &[
    "ce03721c5041e45d02106592c6c55db2bcda0d651568729b92f4ef5d4a665774",
    "ce03721c5041e45d02106592c6c55db2bcda0d651568729b92f4ef5d4a665774",
];
const DEP_8BIT_DIGESTS: &[&str] = &[
    "0551c63c0534deba7c501a83f1d7f088dc40c24897d0008c963850e333efbe97",
    "6ba58e4e61e0b3297e62f53ed9ab7a03a3c1507bbc3c408acdff1a0f3fc36984",
    "b14dc41f7488f9446e80ff644c814a8764273ad04664afe2d3f1b49d46490fac",
    "03aadfe5ea7a933f63962be3899bae88efef11c1ccbe46c15b57aa265ec488a8",
];
const DEP_10BIT_DIGESTS: &[&str] = &[
    "3dba796587f97d1f770ade1ef8d56077acd7ee85c862d5906e96b8c28eef30aa",
    "951c0de9ee58d36008d0ff06cc40f7705d154ec13ba620ad56a0a7c0963bd0f3",
    "e0db0d2065c710909bf97344178b10c42c3fca9768a399b542c76b843633e206",
    "5bbf6d69ce5d7d4a86b6083491bb516c1edc7ea311949082e23d8ca1763f220a",
];
const TLAYER2_REPRO_8BIT_DIGESTS: &[&str] = &[
    "741e58d04df4e817f808f868a1209a0064c2c18f3f07ba8893220894ad7b7de8",
    "96e141e927f8c322c08fe760da7e680dee240bebe785705b31ba8d5f970a4e1a",
    "a46e354e7dbfa0e995357e51969df55217465ecfb41cc21010da7540a8f92b47",
    "42ff904ece30a5b6f6921594a7c62412af87d0600527d842be735acbc5849158",
];
const TLAYER2_REPRO_10BIT_DIGESTS: &[&str] = &[
    "6e77a0f1ebdee145364ea6264a21a7d1ac6d822f97c0a5c362c826f5a228700e",
    "8626238320544ac17b1b4c6974685bac1cdfc6783831badef251ab7b54ca262a",
    "726b26febbe6c7df18ab8d6c9214897a6cd8f9568cf91b5e8060eea29ee12b14",
    "2ee251c61392a155f8f65ebb5de9bf5925b3cb57aec8c24a07312087562e3e7c",
];
const SPARSE_DIGESTS: &[&str] = &[
    "38b0898c51be264f481b99e01a3dbb5e882c95acc6faae3d2de52b07855ee057",
    "0fe1657597546af5ccb9d66bc644ccd39690de1d7cbcb4c67d5537cf878ba22d",
    "bdd6cb0e609912c2654ccef7c0b0b960db77ff346576d0ef167287b13bdf4c46",
    "f57956273cf7d4d10b22e3db499f4f4497fc78cda5d7c71f228c1023c79d6723",
    "bb76cc6a36a203e1f0ff9765da33f1ae6e74c0a4b27568c9139a5f0f94c876ec",
];
const TLAYER4_REPRO_SPARSE_DIGESTS: &[&str] = &[
    "535b93ba28e4d92a65d75326e0dc2fb0a6eb4955ceb392f3f876083aa99bb43d",
    "1077c54b2139ff8a21fec211f9f4cc8faad617e29204bd9880cf5dcba758d2aa",
    "0d2d4dfbdf487bfb1718192237e6f24613e0b96b2189b9153e2dc93436e109d0",
    "0e331e9ac7b9e28bef285a74965c6d85dff2aeecbdb9210e147abf29fee2e042",
    "24c25b58ab6195f1602e1afd7dc43ae1eb3b44bc6416ab91a469c2a51299c75a",
];

fn tl_target(bits: u8) -> TemporalLayerSelection {
    TemporalLayerSelection::Target(TemporalLayerId::from_bits(bits))
}

fn tl_opts(sel: TemporalLayerSelection) -> DecodeOptions {
    DecodeOptions::default().with_temporal_layer_selection(sel)
}

fn tl_settings(threads: usize, delay: usize, sel: TemporalLayerSelection) -> DecoderSettings {
    DecoderSettings::default()
        .with_threads(ThreadCount::from(threads))
        .with_frame_delay(FrameDelay::from(delay))
        .with_temporal_layer_selection(sel)
}

fn report(bytes: &[u8], opts: &DecodeOptions) -> Result<DecodeFrameReport<String>, DecodeError> {
    context(1, 2).decode_frame_report_bytes(bytes, *opts, common::picture_digest)
}

fn raw_via_context(bytes: &[u8], sel: TemporalLayerSelection) -> Vec<u8> {
    let mut out = Vec::new();
    context(1, 2)
        .decode_raw_bytes(bytes, tl_opts(sel), &mut out)
        .unwrap();
    out
}

fn verify_selection(
    bytes: &[u8],
    digests: &[&str],
    tlayers: &[u8],
    sel: TemporalLayerSelection,
    mask: u8,
) {
    let rep = report(bytes, &tl_opts(sel)).unwrap();
    let expected: Vec<(&str, u8)> = digests
        .iter()
        .copied()
        .zip(tlayers.iter().copied())
        .filter(|&(_, tl)| (mask & (1u8 << tl)) != 0)
        .collect();
    assert_eq!(rep.frames.len(), expected.len(), "{sel:?}");
    for (frame, &(digest, _)) in rep.frames.iter().zip(&expected) {
        assert_eq!(frame.value, digest, "{sel:?} idx {}", frame.output_index);
    }
    let pics = stream_decode_with_settings(bytes, &tl_settings(1, 2, sel)).unwrap();
    assert_eq!(pics.len(), expected.len());
    for (pic, &(_, tl)) in pics.iter().zip(&expected) {
        assert_eq!(pic.temporal_layer_id(), TemporalLayerId::from_bits(tl));
    }
    assert_eq!(pictures_to_raw(&pics), raw_via_context(bytes, sel));
}

fn rewrite_unit_obus(bytes: &[u8], mut edit: impl FnMut(&mut ObuHeader)) -> Vec<u8> {
    let mut w = BitWriter::new();
    for unit in temporal_units(bytes) {
        for obu in parse_annex_b_obus(&unit).unwrap() {
            let mut hdr = obu.header;
            edit(&mut hdr);
            write_obu(&mut w, hdr, obu.payload);
        }
    }
    w.into_bytes()
}

#[test]
fn single_and_extended_tlayer1_obu_headers_plan_and_decode_identically() {
    let base = temporal_units(TLAYER2_DEP_8BIT).concat();
    let ext = rewrite_unit_obus(TLAYER2_DEP_8BIT, |hdr| {
        if !hdr.obu_type.requires_global_xlayer() {
            assert!(!hdr.has_header_extension);
            hdr.has_header_extension = true;
            hdr.extended_layer_id = ExtendedLayerId::from_bits(3);
            hdr.header_size_bytes = 2;
        }
    });
    let tl1 = TemporalLayerId::from_bits(1);
    for (stream, is_ext, expected_bytes) in [
        (&base, false, &[0x1Du8][..]),
        (&ext, true, &[0x9Du8, 0x03][..]),
    ] {
        let plan = DecodeContext::plan_bytes(stream, DecodeOptions::default()).unwrap();
        let planned = plan
            .obus()
            .find(|o| o.header().temporal_layer_id == tl1)
            .unwrap();
        let obus = parse_annex_b_obus(stream).unwrap();
        let env = obus
            .iter()
            .find(|o| o.header.temporal_layer_id == tl1)
            .unwrap();
        let start = env.payload_offset().get() as usize - usize::from(env.header.header_size_bytes);
        assert_eq!(&stream[start..start + expected_bytes.len()], expected_bytes);
        assert_eq!(planned.header().has_header_extension, is_ext);
        assert_eq!(
            planned.header().extended_layer_id.get(),
            if is_ext { 3 } else { 0 }
        );
        assert_eq!(planned.role(), DecodePlannedObuRole::InterFrameCandidate);
    }
    assert_eq!(
        raw_via_context(&ext, TemporalLayerSelection::All),
        raw_via_context(&base, TemporalLayerSelection::All)
    );
    let pics = stream_decode_with_settings(
        &ext,
        &DecoderSettings::default().with_temporal_layer_selection(TemporalLayerSelection::All),
    )
    .unwrap();
    assert_eq!(pics.len(), 4);
    assert_eq!(
        (pics[1].temporal_layer_id(), pics[3].temporal_layer_id()),
        (tl1, tl1)
    );
}

#[test]
fn avm_digest_parity_selection_modes_and_layer_skipping() {
    let (all, base) = (
        TemporalLayerSelection::All,
        TemporalLayerSelection::BASE_ONLY,
    );
    let m = TemporalLayerSelection::OutputMask;
    let tl2 = [
        (all, 0b1111u8),
        (base, 0b0001),
        (tl_target(1), 0b0011),
        (m(0b0010), 0b0010),
    ];
    for (fixture, digests, tlayers) in [
        (TLAYER2_BASE_AND_ENH, BASE_ENH_DIGESTS, &[0u8, 1][..]),
        (TLAYER2_DEP_8BIT, DEP_8BIT_DIGESTS, TL2_4),
        (TLAYER2_DEP_10BIT, DEP_10BIT_DIGESTS, TL2_4),
        (TLAYER2_REPRO_8BIT, TLAYER2_REPRO_8BIT_DIGESTS, TL2_4),
        (TLAYER2_REPRO_10BIT, TLAYER2_REPRO_10BIT_DIGESTS, TL2_4),
    ] {
        for (sel, mask) in tl2 {
            verify_selection(fixture, digests, tlayers, sel, mask);
        }
    }
    let tl4 = [
        (all, 0b1111u8),
        (base, 0b0001),
        (tl_target(1), 0b0011),
        (tl_target(2), 0b0111),
        (tl_target(3), 0b1111),
        (m(0b0100), 0b0100),
        (m(0b1000), 0b1000),
        (m(0b0101), 0b0101),
    ];
    for (fixture, digests) in [
        (TLAYER4_SPARSE, SPARSE_DIGESTS),
        (TLAYER4_REPRO_SPARSE, TLAYER4_REPRO_SPARSE_DIGESTS),
    ] {
        for (sel, mask) in tl4 {
            verify_selection(fixture, digests, TL4_5, sel, mask);
        }
        let plan = DecodeContext::plan_bytes(fixture, tl_opts(m(0b1000))).unwrap();
        let active: Vec<u8> = plan
            .obus()
            .filter(|o| o.role().is_frame_candidate())
            .map(|o| o.header().temporal_layer_id.get())
            .collect();
        assert_eq!(active, [0, 2, 3, 0]);
        let skipped: Vec<_> = plan
            .obus()
            .filter(|o| o.header().temporal_layer_id.get() == 1)
            .collect();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].role(), DecodePlannedObuRole::UnselectedLayer);
    }
}

#[test]
fn chunked_annex_b_streaming_thread_widths_and_output_limits() {
    let annex_b = temporal_units(TLAYER2_DEP_8BIT).concat();
    let repro_annex_b = temporal_units(TLAYER2_REPRO_8BIT).concat();
    for (fixture, is_annex_b) in [
        (&annex_b[..], true),
        (TLAYER2_DEP_10BIT, false),
        (TLAYER4_SPARSE, true),
        (&repro_annex_b[..], true),
        (TLAYER2_REPRO_10BIT, false),
        (TLAYER4_REPRO_SPARSE, true),
    ] {
        for sel in [
            TemporalLayerSelection::All,
            TemporalLayerSelection::BASE_ONLY,
            TemporalLayerSelection::OutputMask(0b0010),
        ] {
            let expected = raw_via_context(fixture, sel);
            let options = tl_opts(sel);
            if is_annex_b {
                for chunk in [1usize, 7] {
                    let mut out = Vec::new();
                    context(1, 2)
                        .decode_raw_reader(ChunkedReader::new(fixture, &[chunk]), options, &mut out)
                        .unwrap();
                    assert_eq!(out, expected, "chunk {chunk}B {sel:?}");
                }
            }
            for threads in [1usize, 3, 12] {
                let mut out = Vec::new();
                context(threads, 3)
                    .decode_raw_bytes(fixture, options, &mut out)
                    .unwrap();
                assert_eq!(out, expected, "threads={threads}");
                let pics =
                    stream_decode_with_settings(fixture, &tl_settings(threads, 3, sel)).unwrap();
                assert_eq!(pictures_to_raw(&pics), expected);
            }
        }
    }

    let sel = TemporalLayerSelection::OutputMask(0b1000);
    let rep = report(
        TLAYER4_SPARSE,
        &tl_opts(sel).with_output_frame_limit(NonZeroU64::new(1)),
    )
    .unwrap();
    assert_eq!(rep.frames.len(), 1);
    assert_eq!(rep.frames[0].value, SPARSE_DIGESTS[3]);
    let lim1 = DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::max(1));
    let lim2 = DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::max(2));
    assert_eq!(
        report(
            TLAYER4_SPARSE,
            &DecodeOptions::new(lim1).with_temporal_layer_selection(sel)
        )
        .unwrap(),
        rep
    );
    assert!(matches!(
        report(
            TLAYER4_SPARSE,
            &DecodeOptions::new(lim2)
                .with_temporal_layer_selection(TemporalLayerSelection::OutputMask(0b0101)),
        ),
        Err(DecodeError::Limit { .. })
    ));
    let pics = stream_decode_with_settings(
        TLAYER4_SPARSE,
        &DecoderSettings::default()
            .with_limits(lim1)
            .with_temporal_layer_selection(sel),
    )
    .unwrap();
    assert_eq!(pics.len(), 1);
    assert_eq!(pics[0].temporal_layer_id(), TemporalLayerId::from_bits(3));
}

#[test]
fn reject_invalid_selections_dependencies_and_truncated_continuations() {
    for invalid in [
        tl_target(4),
        TemporalLayerSelection::OutputMask(0),
        TemporalLayerSelection::OutputMask(0x10),
    ] {
        let options = tl_opts(invalid);
        assert!(matches!(
            DecodeContext::plan_bytes(TLAYER2_DEP_8BIT, options),
            Err(DecodeError::InvalidTemporalSelection { .. })
        ));
        assert!(matches!(
            context(1, 1).decode_frame_report_bytes(
                TLAYER2_DEP_8BIT,
                options,
                common::picture_digest
            ),
            Err(DecodeError::InvalidTemporalSelection { .. })
        ));
        assert!(matches!(
            Decoder::new(DecoderSettings::default().with_temporal_layer_selection(invalid)),
            Err(DecodeError::InvalidTemporalSelection { .. })
        ));
    }

    for (fixture, src_tl, dst_tl, check_stream) in [
        (TLAYER2_DEP_8BIT, 1u8, 2u8, true),
        (TLAYER4_SPARSE, 2, 1, false),
    ] {
        let mut changed = false;
        let bad = rewrite_unit_obus(fixture, |hdr| {
            if hdr.obu_type == ObuType::RegularTileGroup && hdr.temporal_layer_id.get() == src_tl {
                hdr.temporal_layer_id = TemporalLayerId::from_bits(dst_tl);
                changed = true;
            }
        });
        assert!(changed);
        assert!(matches!(
            report(&bad, &DecodeOptions::default()),
            Err(DecodeError::MalformedSource { .. })
        ));
        if check_stream {
            assert!(matches!(
                stream_decode_with_settings(&bad, &DecoderSettings::default()),
                Err(DecodeError::MalformedSource { .. })
            ));
        }
    }

    let obus = parse_annex_b_obus(TLAYER4_SPARSE).unwrap();
    let seq_payload = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .unwrap()
        .payload;
    let seq = parse_sequence_header(&mut BitReader::new(seq_payload, ByteOffset::new(0))).unwrap();
    let ref_bits = splot_core::headers::frame::ceil_log2(u32::from(
        seq.inter.as_ref().map_or(8, |i| i.num_ref_frames),
    ));
    let mut prefix = BitWriter::new();
    for obu in obus[..=4].iter().chain(core::iter::once(&obus[0])) {
        write_obu(&mut prefix, obu.header, obu.payload);
    }
    let prefix = prefix.into_bytes();
    let (mut accepted, mut rejected) = (Vec::new(), Vec::new());
    for slot in 0..8u32 {
        let mut sef = BitWriter::new();
        sef.write_uvlc(0).unwrap();
        sef.write_uvlc(u32::from(seq.general.seq_header_id.get()))
            .unwrap();
        sef.write_bits(slot, ref_bits).unwrap();
        sef.write_flag(true).unwrap();
        if seq.film_grain_params_present == Some(true) {
            sef.write_flag(false).unwrap();
        }
        sef.write_trailing_bits(8 - sef.bit_len() % 8).unwrap();
        let hdr = ObuHeader {
            has_header_extension: false,
            obu_type: ObuType::RegularSef,
            temporal_layer_id: TemporalLayerId::from_bits(2),
            embedded_layer_id: EmbeddedLayerId::BASE,
            extended_layer_id: ExtendedLayerId::BASE,
            header_size_bytes: 1,
        };
        let mut cand = BitWriter::new();
        cand.write_le(&prefix).unwrap();
        write_obu(&mut cand, hdr, &sef.into_bytes());
        match report(&cand.into_bytes(), &DecodeOptions::default()) {
            Ok(_) | Err(DecodeError::ReferenceState { .. }) => accepted.push(slot),
            Err(DecodeError::MalformedSource { .. }) => rejected.push(slot),
            Err(other) => panic!("unexpected error for slot {slot}: {other:?}"),
        }
    }
    assert!(
        !rejected.is_empty() && !accepted.is_empty(),
        "acc={accepted:?} rej={rejected:?}"
    );

    let units = temporal_units(TLAYER2_DEP_8BIT);
    assert_eq!(units.len(), 4);
    let f1 = parse_annex_b_obus(&units[1]).unwrap();
    assert_eq!((f1.len(), f1[2].header.temporal_layer_id.get()), (3, 1));
    let mut u1 = BitWriter::new();
    for (idx, obu) in f1.iter().enumerate() {
        write_obu(
            &mut u1,
            obu.header,
            if idx == 2 {
                &obu.payload[..8]
            } else {
                obu.payload
            },
        );
    }
    let trunc_u1 = u1.into_bytes();
    let trunc_stream: Vec<u8> = units
        .iter()
        .enumerate()
        .flat_map(|(i, u)| if i == 1 { &trunc_u1 } else { u })
        .copied()
        .collect();
    assert_eq!(
        raw_via_context(&trunc_stream, TemporalLayerSelection::BASE_ONLY),
        raw_via_context(TLAYER2_DEP_8BIT, TemporalLayerSelection::BASE_ONLY)
    );
    let sel_tl1 = TemporalLayerSelection::OutputMask(0b0010);
    for opts in [DecodeOptions::default(), tl_opts(sel_tl1)] {
        assert!(report(&trunc_stream, &opts).is_err());
    }
    let mut dec = Decoder::new(tl_settings(1, 2, sel_tl1)).unwrap();
    for unit in [&units[0], &trunc_u1] {
        assert_eq!(
            dec.send_data(unit, DataProps::default()).unwrap(),
            SendStatus::Accepted
        );
    }
    dec.drain();
    let mut saw_err = false;
    loop {
        match dec.get_picture() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                saw_err = true;
                break;
            }
        }
    }
    assert!(saw_err, "truncated TL1 continuation must fail closed");
    dec.flush();
    let recovered = stream_pictures(&mut dec, TLAYER2_DEP_8BIT).unwrap();
    assert_eq!(
        pictures_to_raw(&recovered),
        raw_via_context(TLAYER2_DEP_8BIT, sel_tl1)
    );
}
