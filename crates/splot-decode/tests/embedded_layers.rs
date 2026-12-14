// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Embedded enhancement layer (`D-3`) decode, 2D dependency selection, streaming,

#![expect(clippy::unwrap_used)]

mod common;

use core::num::NonZeroU64;

use common::{
    ChunkedReader, context, pictures_to_raw, stream_decode_with_settings, temporal_units, write_obu,
};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::bitio::BitReader;
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::obu::{ObuHeader, read_obu_header_from_slice};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
use splot_core::write::BitWriter;
use splot_decode::{
    DecodeContext, DecodeError, DecodeFrameReport, DecodeLimitThreshold, DecodeLimits,
    DecodeOptions, Decoder, DecoderSettings, EmbeddedLayerSelection, FrameDelay,
    TemporalLayerSelection, ThreadCount,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $name))
    };
}

const MLAYER2_CROSSREF_8BIT: &[u8] = fixture!("syn-mlayer2-crossref-8bit.obu");
const MLAYER2_CROSSREF_10BIT: &[u8] = fixture!("syn-mlayer2-crossref-10bit.obu");
const MLAYER2_MIXEDRES_8BIT: &[u8] = fixture!("syn-mlayer2-mixedres-8bit.obu");
const MLAYER_TLAYER_SPARSE: &[u8] = fixture!("syn-mlayer-tlayer-sparse-state.obu");

type FrameExpectation = (&'static str, u8, u8, usize, usize);

const CROSSREF_8BIT_DIGESTS: &[&str] = &[
    "288626c4f445ff3ec23b3fb548b7bf7144489c8c01168f918bde42ffae8a18bc",
    "812f3f22aeb0397e7934fb8345c12d65f8aeb0ab3358ccbf63f21e454ef8823e",
    "ef3f613220c478096e71c71137a182aee96d40f840c043b57872e8a5af300ce4",
    "f1b9adf579789ac71f1faec94960a561bf363b7448753856cc209f4629d98980",
    "78fe8fe6cbfaa7a99891a4d91b5d611608b1101390aba8e9b7b2b956d86b9c79",
    "b670dd6d7d6e5e0e6f22018444b916bb142a8a23f44d8bab13bb99b1d60fa644",
];

fn expand_frames(
    digests: &[&'static str],
    dims: [(usize, usize); 2],
    has_temporal: bool,
) -> Vec<FrameExpectation> {
    digests
        .iter()
        .enumerate()
        .map(|(i, &digest)| {
            let ml = u8::from(!i.is_multiple_of(2));
            let tl = u8::from(has_temporal && i >= 2);
            let (w, h) = dims[usize::from(ml)];
            (digest, ml, tl, w, h)
        })
        .collect()
}

type EmbeddedFixture<'a> = (&'a [u8], &'a [&'a str], [(usize, usize); 2], bool, bool);

fn report(bytes: &[u8], opts: &DecodeOptions) -> Result<DecodeFrameReport<String>, DecodeError> {
    context(1, 2).decode_frame_report_bytes(bytes, *opts, common::picture_digest)
}

fn raw_via_context(
    bytes: &[u8],
    t_sel: TemporalLayerSelection,
    m_sel: EmbeddedLayerSelection,
) -> Vec<u8> {
    let mut out = Vec::new();
    let opts = DecodeOptions::default()
        .with_temporal_layer_selection(t_sel)
        .with_embedded_layer_selection(m_sel);
    context(1, 2)
        .decode_raw_bytes(bytes, opts, &mut out)
        .unwrap();
    out
}

fn verify_layer_subset(
    bytes: &[u8],
    expected_all: &[FrameExpectation],
    t_sel: TemporalLayerSelection,
    m_sel: EmbeddedLayerSelection,
    t_mask: u8,
    m_mask: u8,
) {
    let opts = DecodeOptions::default()
        .with_temporal_layer_selection(t_sel)
        .with_embedded_layer_selection(m_sel);
    let rep = report(bytes, &opts).unwrap();
    let expected: Vec<FrameExpectation> = expected_all
        .iter()
        .copied()
        .filter(|&(_, ml, tl, _, _)| (m_mask & (1u8 << ml)) != 0 && (t_mask & (1u8 << tl)) != 0)
        .collect();
    assert_eq!(rep.frames.len(), expected.len(), "({t_sel:?}, {m_sel:?})");
    for (frame, &(digest, _, _, w, h)) in rep.frames.iter().zip(&expected) {
        assert_eq!(
            frame.value, digest,
            "idx {} ({t_sel:?}, {m_sel:?})",
            frame.output_index
        );
        assert_eq!(
            (
                usize::try_from(frame.visible_luma_width).unwrap(),
                usize::try_from(frame.visible_luma_height).unwrap(),
            ),
            (w, h)
        );
    }
    let settings = DecoderSettings::default()
        .with_threads(ThreadCount::from(1usize))
        .with_frame_delay(FrameDelay::from(2usize))
        .with_temporal_layer_selection(t_sel)
        .with_embedded_layer_selection(m_sel);
    let pics = stream_decode_with_settings(bytes, &settings).unwrap();
    assert_eq!(pics.len(), expected.len());
    for (pic, &(_, ml, tl, w, h)) in pics.iter().zip(&expected) {
        assert_eq!(
            (
                pic.embedded_layer_id(),
                pic.temporal_layer_id(),
                pic.width(),
                pic.height()
            ),
            (
                EmbeddedLayerId::from_bits(ml),
                TemporalLayerId::from_bits(tl),
                w,
                h
            )
        );
    }
    assert_eq!(pictures_to_raw(&pics), raw_via_context(bytes, t_sel, m_sel));
}

#[test]
fn avm_digest_parity_dimensions_2d_selection_derived_sef_and_reproducible() {
    let (ta, tb, t2) = (
        TemporalLayerSelection::All,
        TemporalLayerSelection::BASE_ONLY,
        TemporalLayerSelection::OutputMask(0b10),
    );
    let (ma, mb, m2, m3, mt) = (
        EmbeddedLayerSelection::All,
        EmbeddedLayerSelection::BASE_ONLY,
        EmbeddedLayerSelection::OutputMask(0b10),
        EmbeddedLayerSelection::OutputMask(0b11),
        EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(1)),
    );
    let fixtures: &[EmbeddedFixture<'_>] = &[
        (
            MLAYER2_CROSSREF_8BIT,
            CROSSREF_8BIT_DIGESTS,
            [(64, 64); 2],
            false,
            true,
        ),
        (
            MLAYER2_CROSSREF_10BIT,
            &[
                "5f3e15e550268d3e21c7519a11c580ed6c5fce17dcf70508e3956e051b6a06ed",
                "d16b1d89ab5f1fe11426c05e6d0208148646624f672ffa6f433c41abb9ac1fe1",
                "88006be671fae476b1af520b784e4e69ab7e4465db2a54f5747014c7254f49fe",
                "623a651dd6a386e4e9a6a1ab4bbe9fa68dee02aedf68e6044c54c55849b4e69d",
                "7565d3afc702929d00082ea4b32c7c38f7951a63235adc62ea59aeb65d70b2e9",
                "ba5306340f27f520941bd3aa6ce44ce6ee3e59e952716f8ebc7ea565d1eee4a6",
            ],
            [(64, 64); 2],
            false,
            true,
        ),
        (
            MLAYER2_MIXEDRES_8BIT,
            &[
                "72871f34c436e342b7a3ff5cd06065187537204a58007ff3e5967dfc37f5c944",
                "43a620e7f289b6ae0fde7047b6cc79fc8f2e91a58bfec581be472101599b0c4a",
                "9a65800fc01dcd61ac5a7b97fab9e708e0231885cb42bfe3434f2c46ef6f7911",
                "99c3734efd4068db3307462d5b3e5d5d1f868efd2f773ea4da60da07932d60ce",
                "7032464f5e57045b218b87b77dfd86eb6af35f8db541eb7b29987b98a32a72f2",
                "36b2bdcea2ae3bd7a26675202d975e4468e142f3e1c0e80497c25a18d822de18",
            ],
            [(128, 128), (256, 256)],
            false,
            true,
        ),
        (
            fixture!("syn-mlayer2-reproducible-8bit.obu"),
            &[
                "535b93ba28e4d92a65d75326e0dc2fb0a6eb4955ceb392f3f876083aa99bb43d",
                "b9a036ae922c285d02f682eed315be2228137bd25986c419df52ab4a53cc631f",
                "c5b91fb56eb11a167be79d6911ed5bb55741e889a5953e930ac208b64a6bde1a",
                "16c8e352af3bbd3d747149ba7968703fe64c2dcacadc3ae1c14905f16d035b97",
                "b5b01b45428d5a41d777cb7ec08c4a4f4b79e24e5070226fcb0408d0413d887b",
                "1d7e030876b05ebfb017d6d6639befa9181fd42bab1e822a4e16edfbec1f3c6a",
            ],
            [(64, 64); 2],
            false,
            false,
        ),
        (
            fixture!("syn-mlayer2-reproducible-10bit.obu"),
            &[
                "6e77a0f1ebdee145364ea6264a21a7d1ac6d822f97c0a5c362c826f5a228700e",
                "d473de8f487b0b3b621dedea21573bee8e09bf21299c4e6c279c69e3c8f2d312",
                "8626238320544ac17b1b4c6974685bac1cdfc6783831badef251ab7b54ca262a",
                "72f8e55188e44c04ff19f846a96a67e86619fe2ab636b51d86955ef1fa3752b9",
                "2bbec173a99e27e8c5773d322db69c2b602d2f24ecb904acd5ef358511632128",
                "389fd774a7748dba125d0d4b8d80af915af01001e5111b2f13f8d29c173cffc0",
            ],
            [(64, 64); 2],
            false,
            false,
        ),
        (
            fixture!("syn-mlayer2-reproducible-mixedres-8bit.obu"),
            &[
                "2aa346ae9b3cc3a1c89a505218e11b872a2799df55b246bd16a64f04ba54f7ab",
                "95a60a72938f95213e62371f3f64fb06948950389f25b8ce11e9ddc3b0a33af9",
                "bd4c25dd8cb3e28d34b7788409a794e54c594a181f7a170fe9f4f7440900189f",
                "51f7e021535871d38009ab00dbe63e90ca52871dbf51a33ac883d6e2f1b66a06",
                "e98555a53b61ba790bf9e707305803b2606ab40b7f4e7798e69df99549128cc0",
                "6dbe99b98a191dbdeffb8c4c8a6b92c4dd7f0b8c6a44be5c8a1ea54740018ae0",
            ],
            [(128, 128), (256, 256)],
            false,
            false,
        ),
        (
            fixture!("syn-mlayer2-reproducible-2d-8bit.obu"),
            &[
                "741e58d04df4e817f808f868a1209a0064c2c18f3f07ba8893220894ad7b7de8",
                "3b47b376808d3a4b007379ac54a0dc55c9503a9473dd03948365edb2dec74e35",
                "96e141e927f8c322c08fe760da7e680dee240bebe785705b31ba8d5f970a4e1a",
                "10ea15ddf6a4246177a891e3270fb4ea6e2b1954a19661d5ca26d80ea1d472ec",
                "97eb10984a653ef0b26e663640cde35c78bccb6fde6418f9721c426a86b2f1db",
                "e87820ff20d49994b6afc7350472b456ae574431e3ef82da9d7b9657a1dc7896",
                "969912ccbe05db7e5482bc8392ea58abec362ecb4d5923f7fdad66b3aa5025d2",
                "d592eab8e864d8fea43aa99f70b5fb856cb9c93e968eee901fcc798bba599786",
            ],
            [(128, 64); 2],
            true,
            false,
        ),
    ];
    let full_sels = [(ma, 0b11u8), (mb, 0b01), (mt, 0b10), (m2, 0b10), (m3, 0b11)];
    let basic_sels = [(ma, 0b11u8), (mb, 0b01), (m2, 0b10)];
    for &(fixture, digests, dims, has_temporal, full) in fixtures {
        let expected = expand_frames(digests, dims, has_temporal);
        let sels = if full {
            full_sels.as_slice()
        } else {
            basic_sels.as_slice()
        };
        for &(sel, mask) in sels {
            verify_layer_subset(fixture, &expected, ta, sel, 0x0f, mask);
        }
        if has_temporal {
            verify_layer_subset(fixture, &expected, t2, m2, 0b10, 0b10);
        }
    }

    let sparse_digests = [
        CROSSREF_8BIT_DIGESTS,
        [
            "46c42673015b8b364bcad631239cb8466e6e0a639266ebb20b10e012577888b0",
            "ad21eb73ded16bfee2867b96fcae7363d68baddff068f1aba95c26fa9ea5b735",
        ]
        .as_slice(),
    ]
    .concat();
    let sparse_expected = expand_frames(&sparse_digests, [(64, 64); 2], true);
    for (ts, ms, tm, mm) in [
        (ta, ma, 0b11u8, 0b11u8),
        (tb, ma, 0b01, 0b11),
        (tb, mb, 0b01, 0b01),
        (tb, m2, 0b01, 0b10),
        (t2, mb, 0b10, 0b01),
        (t2, m2, 0b10, 0b10),
        (t2, mt, 0b10, 0b10),
    ] {
        verify_layer_subset(MLAYER_TLAYER_SPARSE, &sparse_expected, ts, ms, tm, mm);
    }

    let derived = fixture!("syn-mlayer2-derived-sef-8bit.obu");
    let crossref = expand_frames(CROSSREF_8BIT_DIGESTS, [(64, 64); 2], false);
    let [base, enh, hidden, ..] = crossref.as_slice() else {
        panic!("Missing AVM frame expectations.");
    };
    let (all, base_only) = ([*base, *enh, *base, *hidden], [*base, *base]);
    for (ts, ms, exp, tm, mm) in [
        (ta, ma, all.as_slice(), 0x0f, 0b11),
        (ta, mb, base_only.as_slice(), 0x0f, 0b01),
        (ta, m2, all.as_slice(), 0x0f, 0b10),
        (t2, ma, all.as_slice(), 0b10, 0b11),
    ] {
        verify_layer_subset(derived, exp, ts, ms, tm, mm);
    }
}

#[test]
fn chunked_streaming_thread_widths_header_parse_and_output_limits() {
    for fixture in [
        MLAYER2_CROSSREF_8BIT,
        MLAYER2_MIXEDRES_8BIT,
        MLAYER_TLAYER_SPARSE,
    ] {
        for sel in [
            EmbeddedLayerSelection::All,
            EmbeddedLayerSelection::BASE_ONLY,
            EmbeddedLayerSelection::OutputMask(0b10),
        ] {
            let expected = raw_via_context(fixture, TemporalLayerSelection::All, sel);
            let opts = DecodeOptions::default().with_embedded_layer_selection(sel);
            for chunk in [1usize, 7] {
                let mut out = Vec::new();
                context(1, 2)
                    .decode_raw_reader(ChunkedReader::new(fixture, &[chunk]), opts, &mut out)
                    .unwrap();
                assert_eq!(out, expected, "chunk {chunk}B {sel:?}");
            }
            for threads in [1usize, 3, 12] {
                let mut out = Vec::new();
                context(threads, 3)
                    .decode_raw_bytes(fixture, opts, &mut out)
                    .unwrap();
                assert_eq!(out, expected, "threads={threads}");
                let settings = DecoderSettings::default()
                    .with_threads(ThreadCount::from(threads))
                    .with_frame_delay(FrameDelay::from(3usize))
                    .with_embedded_layer_selection(sel);
                let pics = stream_decode_with_settings(fixture, &settings).unwrap();
                assert_eq!(pictures_to_raw(&pics), expected);
            }
        }
    }
    let hdr = read_obu_header_from_slice(&[0x9D, 0x23], ByteOffset::new(0)).unwrap();
    assert!(hdr.has_header_extension);
    assert_eq!(
        (
            hdr.obu_type,
            hdr.temporal_layer_id,
            hdr.embedded_layer_id,
            hdr.extended_layer_id
        ),
        (
            ObuType::RegularTileGroup,
            TemporalLayerId::from_bits(1),
            EmbeddedLayerId::from_bits(1),
            ExtendedLayerId::from_bits(3),
        )
    );
    assert!(read_obu_header_from_slice(&[0x9D], ByteOffset::new(0)).is_err());

    let sel = EmbeddedLayerSelection::OutputMask(0b10);
    let rep = report(
        MLAYER2_CROSSREF_8BIT,
        &DecodeOptions::default()
            .with_embedded_layer_selection(sel)
            .with_output_frame_limit(NonZeroU64::new(3)),
    )
    .unwrap();
    let got: Vec<&str> = rep.frames.iter().map(|f| f.value.as_str()).collect();
    assert_eq!(
        got,
        [
            CROSSREF_8BIT_DIGESTS[1],
            CROSSREF_8BIT_DIGESTS[3],
            CROSSREF_8BIT_DIGESTS[5]
        ]
    );
    let lim3 = DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::max(3));
    let lim2 = DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::max(2));
    assert_eq!(
        report(
            MLAYER2_CROSSREF_8BIT,
            &DecodeOptions::new(lim3).with_embedded_layer_selection(sel)
        )
        .unwrap(),
        rep
    );
    assert!(matches!(
        report(
            MLAYER2_CROSSREF_8BIT,
            &DecodeOptions::new(lim2).with_embedded_layer_selection(sel)
        ),
        Err(DecodeError::Limit { .. })
    ));
    let pics = stream_decode_with_settings(
        MLAYER2_CROSSREF_8BIT,
        &DecoderSettings::default()
            .with_limits(lim3)
            .with_embedded_layer_selection(sel),
    )
    .unwrap();
    assert_eq!(pics.len(), 3);
    assert!(
        pics.iter()
            .all(|p| p.embedded_layer_id() == EmbeddedLayerId::from_bits(1))
    );
}

#[test]
fn reject_invalid_selections_excess_ids_dependencies_profile_and_missing_lcr() {
    for invalid in [
        EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(8)),
        EmbeddedLayerSelection::OutputMask(0),
    ] {
        let opts = DecodeOptions::default().with_embedded_layer_selection(invalid);
        assert!(matches!(
            DecodeContext::plan_bytes(MLAYER2_CROSSREF_8BIT, opts),
            Err(DecodeError::InvalidEmbeddedSelection { .. })
        ));
        assert!(matches!(
            context(1, 1).decode_frame_report_bytes(
                MLAYER2_CROSSREF_8BIT,
                opts,
                common::picture_digest
            ),
            Err(DecodeError::InvalidEmbeddedSelection { .. })
        ));
        assert!(matches!(
            Decoder::new(DecoderSettings::default().with_embedded_layer_selection(invalid)),
            Err(DecodeError::InvalidEmbeddedSelection { .. })
        ));
    }

    let (mut excess_w, mut bumped) = (BitWriter::new(), false);
    for unit in temporal_units(MLAYER2_CROSSREF_8BIT) {
        for obu in parse_annex_b_obus(&unit).unwrap() {
            let mut hdr = obu.header;
            if hdr.obu_type == ObuType::RegularTileGroup && hdr.embedded_layer_id.get() == 1 {
                hdr.embedded_layer_id = EmbeddedLayerId::from_bits(2);
                bumped = true;
            }
            write_obu(&mut excess_w, hdr, obu.payload);
        }
    }
    assert!(bumped);
    let excess = excess_w.into_bytes();
    assert!(matches!(
        report(&excess, &DecodeOptions::default()),
        Err(DecodeError::MalformedSource { .. })
    ));
    assert!(matches!(
        stream_decode_with_settings(&excess, &DecoderSettings::default()),
        Err(DecodeError::MalformedSource { .. })
    ));

    let obus = parse_annex_b_obus(MLAYER2_CROSSREF_8BIT).unwrap();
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
            temporal_layer_id: TemporalLayerId::BASE,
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

    let mut bad_seq = obus
        .iter()
        .find(|o| o.header.obu_type == ObuType::SequenceHeader)
        .unwrap()
        .payload
        .to_vec();
    let mut r = BitReader::new(&bad_seq, ByteOffset::new(0));
    let _ = r.read_uvlc().unwrap();
    let start = r.consumed_bits() as usize;
    for bit in start..start + 5 {
        bad_seq[bit / 8] &= !(1u8 << (7 - (bit % 8)));
    }
    let mut bad_profile = BitWriter::new();
    for obu in &obus {
        let payload = if obu.header.obu_type == ObuType::SequenceHeader {
            bad_seq.as_slice()
        } else {
            obu.payload
        };
        write_obu(&mut bad_profile, obu.header, payload);
    }
    assert!(matches!(
        report(&bad_profile.into_bytes(), &DecodeOptions::default()),
        Err(DecodeError::MalformedSource { issue }) if issue.spec_section() == Some("A.2")
    ));
    for fixture in [MLAYER2_CROSSREF_8BIT, MLAYER2_CROSSREF_10BIT] {
        let mut no_lcr = BitWriter::new();
        for obu in parse_annex_b_obus(fixture).unwrap() {
            if obu.header.obu_type != ObuType::LayerConfigurationRecord {
                write_obu(&mut no_lcr, obu.header, obu.payload);
            }
        }
        assert!(matches!(
            report(&no_lcr.into_bytes(), &DecodeOptions::default()),
            Err(DecodeError::MalformedSource { issue })
                if issue.spec_section() == Some("A.2")
                    && issue.message().contains("Annex A Table A.4")
        ));
    }
}
