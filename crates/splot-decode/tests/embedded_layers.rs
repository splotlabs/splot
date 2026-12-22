// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Embedded enhancement layer (`D-3`) decode, 2D dependency selection, streaming,

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use core::num::NonZeroU64;

use common::{
    assert_mal_sec, assert_sef_slot_filter, check_chunks_and_threads, malformed_issue,
    pictures_to_raw, push_obu, raw_with, report_with, rewrite_obus,
    stream_decode_with_settings as sdec, temporal_units,
};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::bitio::BitReader;
use splot_core::obu::read_obu_header_from_slice;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType as O, TemporalLayerId};
use splot_decode::{
    DecodeContext, DecodeError as E, DecodeLimitThreshold as LimT, DecodeLimits,
    DecodeOptions as Opt, Decoder, DecoderSettings as Set, EmbeddedLayerSelection as MSel,
    FrameDelay, TemporalLayerSelection as TSel, ThreadCount,
};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const CROSS_8: &[u8] = fx!("syn-mlayer2-crossref-8bit.obu");
const CROSS_10: &[u8] = fx!("syn-mlayer2-crossref-10bit.obu");
const MIXED_8: &[u8] = fx!("syn-mlayer2-mixedres-8bit.obu");
const SPARSE: &[u8] = fx!("syn-mlayer-tlayer-sparse-state.obu");
type FrameExp = (&'static str, u8, u8, usize, usize);
const CROSS_8_SHAS: &[&str] = &[
    "288626c4f445ff3ec23b3fb548b7bf7144489c8c01168f918bde42ffae8a18bc",
    "812f3f22aeb0397e7934fb8345c12d65f8aeb0ab3358ccbf63f21e454ef8823e",
    "ef3f613220c478096e71c71137a182aee96d40f840c043b57872e8a5af300ce4",
    "f1b9adf579789ac71f1faec94960a561bf363b7448753856cc209f4629d98980",
    "78fe8fe6cbfaa7a99891a4d91b5d611608b1101390aba8e9b7b2b956d86b9c79",
    "b670dd6d7d6e5e0e6f22018444b916bb142a8a23f44d8bab13bb99b1d60fa644",
];

helpers! {
    fn expand(shas: &[&'static str], dims: [(usize, usize); 2], has_tl: bool) -> Vec<FrameExp> {
        shas.iter().enumerate().map(|(i, &d)| {
            let (ml, tl) = (u8::from(!i.is_multiple_of(2)), u8::from(has_tl && i >= 2));
            let (w, h) = dims[usize::from(ml)];
            (d, ml, tl, w, h)
        }).collect()
    }
    fn verify(bytes: &[u8], all: &[FrameExp], ts: TSel, ms: MSel, tm: u8, mm: u8) {
        let opts = Opt::default().with_temporal_layer_selection(ts).with_embedded_layer_selection(ms);
        let rep = report_with(1, 2, bytes, &opts).unwrap();
        let exp: Vec<_> = all.iter().copied().filter(|&(_, ml, tl, _, _)| (mm & (1 << ml)) != 0 && (tm & (1 << tl)) != 0).collect();
        assert_eq!(rep.frames.len(), exp.len());
        for (fr, &(d, _, _, w, h)) in rep.frames.iter().zip(&exp) {
            assert_eq!((fr.value.as_str(), fr.visible_luma_width as usize, fr.visible_luma_height as usize), (d, w, h));
        }
        let set = Set::default().with_threads(ThreadCount::from(1usize)).with_frame_delay(FrameDelay::from(2usize)).with_temporal_layer_selection(ts).with_embedded_layer_selection(ms);
        let pics = sdec(bytes, &set).unwrap();
        assert_eq!(pics.len(), exp.len());
        for (p, &(_, ml, tl, w, h)) in pics.iter().zip(&exp) {
            assert_eq!((p.embedded_layer_id().get(), p.temporal_layer_id().get(), p.width(), p.height()), (ml, tl, w, h));
        }
        assert_eq!(pictures_to_raw(&pics), raw_with(1, 2, bytes, &opts).unwrap());
    }
}

test_fns! {
    fn avm_digest_parity_dimensions_2d_selection_derived_sef_and_reproducible() {
        let (ta, tb, t2) = (TSel::All, TSel::BASE_ONLY, TSel::OutputMask(2));
        let (ma, mb, m2, m3, mt) = (MSel::All, MSel::BASE_ONLY, MSel::OutputMask(2), MSel::OutputMask(3), MSel::Target(EmbeddedLayerId::from_bits(1)));
        let (full_s, short_s) = ([(ma, 3u8), (mb, 1), (mt, 2), (m2, 2), (m3, 3)], [(ma, 3u8), (mb, 1), (m2, 2)]);
        let check_fx = |fx: &[u8], shas: &[&'static str], dims, has_tl, full| {
            let exp = expand(shas, dims, has_tl);
            for &(sel, mask) in if full { &full_s[..] } else { &short_s[..] } { verify(fx, &exp, ta, sel, 15, mask); }
            if has_tl { verify(fx, &exp, t2, m2, 2, 2); }
        };
        check_fx(CROSS_8, CROSS_8_SHAS, [(64, 64); 2], false, true);
        check_fx(CROSS_10, &[
            "5f3e15e550268d3e21c7519a11c580ed6c5fce17dcf70508e3956e051b6a06ed", "d16b1d89ab5f1fe11426c05e6d0208148646624f672ffa6f433c41abb9ac1fe1",
            "88006be671fae476b1af520b784e4e69ab7e4465db2a54f5747014c7254f49fe", "623a651dd6a386e4e9a6a1ab4bbe9fa68dee02aedf68e6044c54c55849b4e69d",
            "7565d3afc702929d00082ea4b32c7c38f7951a63235adc62ea59aeb65d70b2e9", "ba5306340f27f520941bd3aa6ce44ce6ee3e59e952716f8ebc7ea565d1eee4a6",
        ], [(64, 64); 2], false, true);
        check_fx(MIXED_8, &[
            "72871f34c436e342b7a3ff5cd06065187537204a58007ff3e5967dfc37f5c944", "43a620e7f289b6ae0fde7047b6cc79fc8f2e91a58bfec581be472101599b0c4a",
            "9a65800fc01dcd61ac5a7b97fab9e708e0231885cb42bfe3434f2c46ef6f7911", "99c3734efd4068db3307462d5b3e5d5d1f868efd2f773ea4da60da07932d60ce",
            "7032464f5e57045b218b87b77dfd86eb6af35f8db541eb7b29987b98a32a72f2", "36b2bdcea2ae3bd7a26675202d975e4468e142f3e1c0e80497c25a18d822de18",
        ], [(128, 128), (256, 256)], false, true);
        check_fx(fx!("syn-mlayer2-reproducible-8bit.obu"), &[
            "535b93ba28e4d92a65d75326e0dc2fb0a6eb4955ceb392f3f876083aa99bb43d", "b9a036ae922c285d02f682eed315be2228137bd25986c419df52ab4a53cc631f",
            "c5b91fb56eb11a167be79d6911ed5bb55741e889a5953e930ac208b64a6bde1a", "16c8e352af3bbd3d747149ba7968703fe64c2dcacadc3ae1c14905f16d035b97",
            "b5b01b45428d5a41d777cb7ec08c4a4f4b79e24e5070226fcb0408d0413d887b", "1d7e030876b05ebfb017d6d6639befa9181fd42bab1e822a4e16edfbec1f3c6a",
        ], [(64, 64); 2], false, false);
        check_fx(fx!("syn-mlayer2-reproducible-10bit.obu"), &[
            "6e77a0f1ebdee145364ea6264a21a7d1ac6d822f97c0a5c362c826f5a228700e", "d473de8f487b0b3b621dedea21573bee8e09bf21299c4e6c279c69e3c8f2d312",
            "8626238320544ac17b1b4c6974685bac1cdfc6783831badef251ab7b54ca262a", "72f8e55188e44c04ff19f846a96a67e86619fe2ab636b51d86955ef1fa3752b9",
            "2bbec173a99e27e8c5773d322db69c2b602d2f24ecb904acd5ef358511632128", "389fd774a7748dba125d0d4b8d80af915af01001e5111b2f13f8d29c173cffc0",
        ], [(64, 64); 2], false, false);
        check_fx(fx!("syn-mlayer2-reproducible-mixedres-8bit.obu"), &[
            "2aa346ae9b3cc3a1c89a505218e11b872a2799df55b246bd16a64f04ba54f7ab", "95a60a72938f95213e62371f3f64fb06948950389f25b8ce11e9ddc3b0a33af9",
            "bd4c25dd8cb3e28d34b7788409a794e54c594a181f7a170fe9f4f7440900189f", "51f7e021535871d38009ab00dbe63e90ca52871dbf51a33ac883d6e2f1b66a06",
            "e98555a53b61ba790bf9e707305803b2606ab40b7f4e7798e69df99549128cc0", "6dbe99b98a191dbdeffb8c4c8a6b92c4dd7f0b8c6a44be5c8a1ea54740018ae0",
        ], [(128, 128), (256, 256)], false, false);
        check_fx(fx!("syn-mlayer2-reproducible-2d-8bit.obu"), &[
            "741e58d04df4e817f808f868a1209a0064c2c18f3f07ba8893220894ad7b7de8", "3b47b376808d3a4b007379ac54a0dc55c9503a9473dd03948365edb2dec74e35",
            "96e141e927f8c322c08fe760da7e680dee240bebe785705b31ba8d5f970a4e1a", "10ea15ddf6a4246177a891e3270fb4ea6e2b1954a19661d5ca26d80ea1d472ec",
            "97eb10984a653ef0b26e663640cde35c78bccb6fde6418f9721c426a86b2f1db", "e87820ff20d49994b6afc7350472b456ae574431e3ef82da9d7b9657a1dc7896",
            "969912ccbe05db7e5482bc8392ea58abec362ecb4d5923f7fdad66b3aa5025d2", "d592eab8e864d8fea43aa99f70b5fb856cb9c93e968eee901fcc798bba599786",
        ], [(128, 64); 2], true, false);

        let sp_shas = [CROSS_8_SHAS, &["46c42673015b8b364bcad631239cb8466e6e0a639266ebb20b10e012577888b0", "ad21eb73ded16bfee2867b96fcae7363d68baddff068f1aba95c26fa9ea5b735"]].concat();
        let sp_exp = expand(&sp_shas, [(64, 64); 2], true);
        for (ts, ms, tm, mm) in [(ta, ma, 3, 3), (tb, ma, 1, 3), (tb, mb, 1, 1), (tb, m2, 1, 2), (t2, mb, 2, 1), (t2, m2, 2, 2), (t2, mt, 2, 2)] { verify(SPARSE, &sp_exp, ts, ms, tm, mm); }

        let (der, cr) = (fx!("syn-mlayer2-derived-sef-8bit.obu"), expand(CROSS_8_SHAS, [(64, 64); 2], false));
        let (all, base_only) = ([cr[0], cr[1], cr[0], cr[2]], [cr[0], cr[0]]);
        for (ts, ms, exp, tm, mm) in [(ta, ma, &all[..], 15, 3), (ta, mb, &base_only[..], 15, 1), (ta, m2, &all[..], 15, 2), (t2, ma, &all[..], 2, 3)] { verify(der, exp, ts, ms, tm, mm); }
    }

    fn chunked_streaming_thread_widths_header_parse_and_output_limits() {
        for fx in [CROSS_8, MIXED_8, SPARSE] {
            for sel in [MSel::All, MSel::BASE_ONLY, MSel::OutputMask(2)] {
                check_chunks_and_threads(fx, true, &Opt::default().with_embedded_layer_selection(sel), |t| {
                    Set::default().with_threads(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(3usize)).with_embedded_layer_selection(sel)
                });
            }
        }
        let h = read_obu_header_from_slice(&[0x9D, 0x23], ByteOffset::new(0)).unwrap();
        assert!(h.has_header_extension && (h.obu_type, h.temporal_layer_id, h.embedded_layer_id, h.extended_layer_id) == (O::RegularTileGroup, TemporalLayerId::from_bits(1), EmbeddedLayerId::from_bits(1), ExtendedLayerId::from_bits(3)));
        assert!(read_obu_header_from_slice(&[0x9D], ByteOffset::new(0)).is_err());

        let sel = MSel::OutputMask(2);
        let rep = report_with(1, 2, CROSS_8, &Opt::default().with_embedded_layer_selection(sel).with_output_frame_limit(NonZeroU64::new(3))).unwrap();
        assert_eq!(rep.frames.iter().map(|f| f.value.as_str()).collect::<Vec<_>>(), [CROSS_8_SHAS[1], CROSS_8_SHAS[3], CROSS_8_SHAS[5]]);
        let lim = |n| DecodeLimits::default().with_max_output_frames(LimT::max(n));
        assert_eq!(report_with(1, 2, CROSS_8, &Opt::new(lim(3)).with_embedded_layer_selection(sel)).unwrap(), rep);
        assert!(matches!(report_with(1, 2, CROSS_8, &Opt::new(lim(2)).with_embedded_layer_selection(sel)), Err(E::Limit { .. })));
        let pics = sdec(CROSS_8, &Set::default().with_limits(lim(3)).with_embedded_layer_selection(sel)).unwrap();
        assert!(pics.len() == 3 && pics.iter().all(|p| p.embedded_layer_id() == EmbeddedLayerId::from_bits(1)));
    }

    fn reject_invalid_selections_excess_ids_dependencies_profile_and_missing_lcr() {
        for inv in [MSel::Target(EmbeddedLayerId::from_bits(8)), MSel::OutputMask(0)] {
            let o = Opt::default().with_embedded_layer_selection(inv);
            assert!(matches!(DecodeContext::plan_bytes(CROSS_8, o), Err(E::InvalidEmbeddedSelection { .. })));
            assert!(matches!(report_with(1, 1, CROSS_8, &o), Err(E::InvalidEmbeddedSelection { .. })));
            assert!(matches!(Decoder::new(Set::default().with_embedded_layer_selection(inv)), Err(E::InvalidEmbeddedSelection { .. })));
        }

        let (mut excess, mut bumped) = (Vec::new(), false);
        for unit in temporal_units(CROSS_8) {
            for obu in parse_annex_b_obus(&unit).unwrap() {
                let mut h = obu.header;
                if h.obu_type == O::RegularTileGroup && h.embedded_layer_id.get() == 1 { h.embedded_layer_id = EmbeddedLayerId::from_bits(2); bumped = true; }
                push_obu(&mut excess, h, obu.payload);
            }
        }
        assert!(bumped && matches!(report_with(1, 2, &excess, &Opt::DEFAULT), Err(E::MalformedSource { .. })) && matches!(sdec(&excess, &Set::default()), Err(E::MalformedSource { .. })));

        assert_sef_slot_filter(CROSS_8, 0);

        let bad_prof = rewrite_obus(CROSS_8, |obu, out| {
            if obu.header.obu_type == O::SequenceHeader {
                let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                let _ = r.read_uvlc().unwrap();
                push_obu(out, obu.header, &common::patch_bits(obu.payload, r.consumed_bits() as usize, 5, 0));
            } else { push_obu(out, obu.header, obu.payload); }
        });
        assert_mal_sec(report_with(1, 2, &bad_prof, &Opt::DEFAULT).unwrap_err(), "A.2");
        for fx in [CROSS_8, CROSS_10] {
            let no_lcr = rewrite_obus(fx, |obu, out| if obu.header.obu_type != O::LayerConfigurationRecord { push_obu(out, obu.header, obu.payload); });
            let iss = malformed_issue(report_with(1, 2, &no_lcr, &Opt::DEFAULT).unwrap_err());
            assert!(iss.spec_section() == Some("A.2") && iss.message().contains("Annex A Table A.4"));
        }
    }
}
