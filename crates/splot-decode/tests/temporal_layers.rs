// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal enhancement layer (`D-2`) decode, dependency selection, streaming,

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use core::num::NonZeroU64;

use common::{
    assert_sef_slot_filter, check_chunks_and_threads, drain_err, pictures_to_raw, push_obu,
    raw_with, report_with, stream_decode_with_settings as sdec, stream_pictures, temporal_units,
};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::obu::ObuHeader;
use splot_core::types::{ExtendedLayerId, ObuType as O, TemporalLayerId};
use splot_decode::{
    DataProps, DecodeContext, DecodeError as E, DecodeLimitThreshold as LimT, DecodeLimits,
    DecodeOptions as Opt, DecodePlannedObuRole, Decoder, DecoderSettings as Set, FrameDelay,
    SendStatus, TemporalLayerSelection as TSel, ThreadCount,
};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const BASE_ENH: &[u8] = fx!("syn-tlayer2-base-and-enhancement-64x64.obu");
const DEP_8: &[u8] = fx!("syn-tlayer2-dependent-8bit.ivf");
const DEP_10: &[u8] = fx!("syn-tlayer2-dependent-10bit.ivf");
const SPARSE: &[u8] = fx!("syn-tlayer4-sparse-dependencies.obu");
const REPRO_8: &[u8] = fx!("syn-tlayer2-reproducible-8bit.ivf");
const REPRO_10: &[u8] = fx!("syn-tlayer2-reproducible-10bit.ivf");
const REPRO_SP: &[u8] = fx!("syn-tlayer4-reproducible-sparse.obu");
const SPARSE_SHAS: &[&str] = &[
    "38b0898c51be264f481b99e01a3dbb5e882c95acc6faae3d2de52b07855ee057",
    "0fe1657597546af5ccb9d66bc644ccd39690de1d7cbcb4c67d5537cf878ba22d",
    "bdd6cb0e609912c2654ccef7c0b0b960db77ff346576d0ef167287b13bdf4c46",
    "f57956273cf7d4d10b22e3db499f4f4497fc78cda5d7c71f228c1023c79d6723",
    "bb76cc6a36a203e1f0ff9765da33f1ae6e74c0a4b27568c9139a5f0f94c876ec",
];

helpers! {
    fn tl_tgt(b: u8) -> TSel { TSel::Target(TemporalLayerId::from_bits(b)) }
    fn tl_opt(s: TSel) -> Opt { Opt::default().with_temporal_layer_selection(s) }
    fn tl_set(t: usize, d: usize, s: TSel) -> Set { Set::default().with_threads(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(d)).with_temporal_layer_selection(s) }
    fn raw_tl(b: &[u8], s: TSel) -> Vec<u8> { raw_with(1, 2, b, &tl_opt(s)).unwrap() }
    fn verify(bytes: &[u8], digests: &[&str], tlayers: &[u8], sel: TSel, mask: u8) {
        let rep = report_with(1, 2, bytes, &tl_opt(sel)).unwrap();
        let exp: Vec<_> = digests.iter().copied().zip(tlayers.iter().copied()).filter(|&(_, tl)| (mask & (1 << tl)) != 0).collect();
        assert!(rep.frames.len() == exp.len() && rep.frames.iter().zip(&exp).all(|(f, &(d, _))| f.value == d));
        let pics = sdec(bytes, &tl_set(1, 2, sel)).unwrap();
        assert!(pics.len() == exp.len() && pics.iter().zip(&exp).all(|(p, &(_, tl))| p.temporal_layer_id().get() == tl));
        assert_eq!(pictures_to_raw(&pics), raw_tl(bytes, sel));
    }
    fn rewrite_hdrs(bytes: &[u8], mut edit: impl FnMut(&mut ObuHeader)) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in temporal_units(bytes) {
            for obu in parse_annex_b_obus(&unit).unwrap() { let mut h = obu.header; edit(&mut h); push_obu(&mut out, h, obu.payload); }
        }
        out
    }
}

test_fns! {
    fn single_and_extended_tlayer1_obu_headers_plan_and_decode_identically() {
        let base = temporal_units(DEP_8).concat();
        let ext = rewrite_hdrs(DEP_8, |h| {
            if !h.obu_type.requires_global_xlayer() {
                assert!(!h.has_header_extension);
                (h.has_header_extension, h.extended_layer_id, h.header_size_bytes) = (true, ExtendedLayerId::from_bits(3), 2);
            }
        });
        let tl1 = TemporalLayerId::from_bits(1);
        for (stream, is_ext, exp) in [(&base, false, &[0x1Du8][..]), (&ext, true, &[0x9D, 0x03])] {
            let plan = DecodeContext::plan_bytes(stream, Opt::DEFAULT).unwrap();
            let pl = plan.obus().find(|o| o.header().temporal_layer_id == tl1).unwrap();
            let obus = parse_annex_b_obus(stream).unwrap();
            let env = obus.iter().find(|o| o.header.temporal_layer_id == tl1).unwrap();
            let st = env.payload_offset().get() as usize - usize::from(env.header.header_size_bytes);
            assert_eq!((&stream[st..st + exp.len()], pl.header().has_header_extension, pl.header().extended_layer_id.get(), pl.role()), (exp, is_ext, if is_ext { 3 } else { 0 }, DecodePlannedObuRole::InterFrameCandidate));
        }
        assert_eq!(raw_tl(&ext, TSel::All), raw_tl(&base, TSel::All));
        let pics = sdec(&ext, &Set::default().with_temporal_layer_selection(TSel::All)).unwrap();
        assert_eq!((pics.len(), pics[1].temporal_layer_id(), pics[3].temporal_layer_id()), (4, tl1, tl1));
    }

    fn avm_digest_parity_selection_modes_and_layer_skipping() {
        let (all, base, m) = (TSel::All, TSel::BASE_ONLY, TSel::OutputMask);
        let (tl2, s0) = ([(all, 15u8), (base, 1), (tl_tgt(1), 3), (m(2), 2)], "ce03721c5041e45d02106592c6c55db2bcda0d651568729b92f4ef5d4a665774");
        let chk2 = |fx: &[u8], tls: &[u8], shas: &[&str]| for (sel, mask) in tl2 { verify(fx, shas, tls, sel, mask); };
        chk2(BASE_ENH, &[0, 1], &[s0, s0]);
        chk2(DEP_8, &[0, 1, 0, 1], &["0551c63c0534deba7c501a83f1d7f088dc40c24897d0008c963850e333efbe97", "6ba58e4e61e0b3297e62f53ed9ab7a03a3c1507bbc3c408acdff1a0f3fc36984", "b14dc41f7488f9446e80ff644c814a8764273ad04664afe2d3f1b49d46490fac", "03aadfe5ea7a933f63962be3899bae88efef11c1ccbe46c15b57aa265ec488a8"]);
        chk2(DEP_10, &[0, 1, 0, 1], &["3dba796587f97d1f770ade1ef8d56077acd7ee85c862d5906e96b8c28eef30aa", "951c0de9ee58d36008d0ff06cc40f7705d154ec13ba620ad56a0a7c0963bd0f3", "e0db0d2065c710909bf97344178b10c42c3fca9768a399b542c76b843633e206", "5bbf6d69ce5d7d4a86b6083491bb516c1edc7ea311949082e23d8ca1763f220a"]);
        chk2(REPRO_8, &[0, 1, 0, 1], &["741e58d04df4e817f808f868a1209a0064c2c18f3f07ba8893220894ad7b7de8", "96e141e927f8c322c08fe760da7e680dee240bebe785705b31ba8d5f970a4e1a", "a46e354e7dbfa0e995357e51969df55217465ecfb41cc21010da7540a8f92b47", "42ff904ece30a5b6f6921594a7c62412af87d0600527d842be735acbc5849158"]);
        chk2(REPRO_10, &[0, 1, 0, 1], &["6e77a0f1ebdee145364ea6264a21a7d1ac6d822f97c0a5c362c826f5a228700e", "8626238320544ac17b1b4c6974685bac1cdfc6783831badef251ab7b54ca262a", "726b26febbe6c7df18ab8d6c9214897a6cd8f9568cf91b5e8060eea29ee12b14", "2ee251c61392a155f8f65ebb5de9bf5925b3cb57aec8c24a07312087562e3e7c"]);
        let tl4 = [(all, 15u8), (base, 1), (tl_tgt(1), 3), (tl_tgt(2), 7), (tl_tgt(3), 15), (m(4), 4), (m(8), 8), (m(5), 5)];
        let repro_sp_shas = &["535b93ba28e4d92a65d75326e0dc2fb0a6eb4955ceb392f3f876083aa99bb43d", "1077c54b2139ff8a21fec211f9f4cc8faad617e29204bd9880cf5dcba758d2aa", "0d2d4dfbdf487bfb1718192237e6f24613e0b96b2189b9153e2dc93436e109d0", "0e331e9ac7b9e28bef285a74965c6d85dff2aeecbdb9210e147abf29fee2e042", "24c25b58ab6195f1602e1afd7dc43ae1eb3b44bc6416ab91a469c2a51299c75a"];
        for (fx, shas) in [(SPARSE, SPARSE_SHAS), (REPRO_SP, repro_sp_shas)] {
            for (sel, mask) in tl4 { verify(fx, shas, &[0, 1, 2, 3, 0], sel, mask); }
            let plan = DecodeContext::plan_bytes(fx, tl_opt(m(8))).unwrap();
            assert_eq!(plan.obus().filter(|o| o.role().is_frame_candidate()).map(|o| o.header().temporal_layer_id.get()).collect::<Vec<_>>(), [0, 2, 3, 0]);
            let sk: Vec<_> = plan.obus().filter(|o| o.header().temporal_layer_id.get() == 1).collect();
            assert_eq!((sk.len(), sk[0].role()), (1, DecodePlannedObuRole::UnselectedLayer));
        }
    }

    fn chunked_annex_b_streaming_thread_widths_and_output_limits() {
        let (ab, rab) = (temporal_units(DEP_8).concat(), temporal_units(REPRO_8).concat());
        for (fx, is_ab) in [(&ab[..], true), (DEP_10, false), (SPARSE, true), (&rab[..], true), (REPRO_10, false), (REPRO_SP, true)] {
            for sel in [TSel::All, TSel::BASE_ONLY, TSel::OutputMask(2)] { check_chunks_and_threads(fx, is_ab, &tl_opt(sel), |t| tl_set(t, 3, sel)); }
        }
        let sel = TSel::OutputMask(8);
        let rep = report_with(1, 2, SPARSE, &tl_opt(sel).with_output_frame_limit(NonZeroU64::new(1))).unwrap();
        assert_eq!((rep.frames.len(), rep.frames[0].value.as_str()), (1, SPARSE_SHAS[3]));
        let lim = |n| DecodeLimits::default().with_max_output_frames(LimT::max(n));
        assert_eq!(report_with(1, 2, SPARSE, &Opt::new(lim(1)).with_temporal_layer_selection(sel)).unwrap(), rep);
        assert!(matches!(report_with(1, 2, SPARSE, &Opt::new(lim(2)).with_temporal_layer_selection(TSel::OutputMask(5))), Err(E::Limit { .. })));
        let pics = sdec(SPARSE, &Set::default().with_limits(lim(1)).with_temporal_layer_selection(sel)).unwrap();
        assert_eq!((pics.len(), pics[0].temporal_layer_id()), (1, TemporalLayerId::from_bits(3)));
    }

    fn reject_invalid_selections_dependencies_and_truncated_continuations() {
        for inv in [tl_tgt(4), TSel::OutputMask(0), TSel::OutputMask(0x10)] {
            let o = tl_opt(inv);
            assert!(matches!(DecodeContext::plan_bytes(DEP_8, o), Err(E::InvalidTemporalSelection { .. })));
            assert!(matches!(report_with(1, 1, DEP_8, &o), Err(E::InvalidTemporalSelection { .. })));
            assert!(matches!(Decoder::new(Set::default().with_temporal_layer_selection(inv)), Err(E::InvalidTemporalSelection { .. })));
        }
        for (fx, src, dst, chk_s) in [(DEP_8, 1u8, 2u8, true), (SPARSE, 2, 1, false)] {
            let mut chg = false;
            let bad = rewrite_hdrs(fx, |h| if h.obu_type == O::RegularTileGroup && h.temporal_layer_id.get() == src { h.temporal_layer_id = TemporalLayerId::from_bits(dst); chg = true; });
            assert!(chg && matches!(report_with(1, 2, &bad, &Opt::DEFAULT), Err(E::MalformedSource { .. })));
            if chk_s { assert!(matches!(sdec(&bad, &Set::default()), Err(E::MalformedSource { .. }))); }
        }

        assert_sef_slot_filter(SPARSE, 2);

        let units = temporal_units(DEP_8);
        let f1 = parse_annex_b_obus(&units[1]).unwrap();
        assert_eq!((units.len(), f1.len(), f1[2].header.temporal_layer_id.get()), (4, 3, 1));
        let mut trunc_u1 = Vec::new();
        for (i, obu) in f1.iter().enumerate() { push_obu(&mut trunc_u1, obu.header, if i == 2 { &obu.payload[..8] } else { obu.payload }); }
        let trunc: Vec<u8> = units.iter().enumerate().flat_map(|(i, u)| if i == 1 { &trunc_u1 } else { u }).copied().collect();
        assert_eq!(raw_tl(&trunc, TSel::BASE_ONLY), raw_tl(DEP_8, TSel::BASE_ONLY));
        let sel1 = TSel::OutputMask(2);
        assert!(report_with(1, 2, &trunc, &Opt::DEFAULT).is_err() && report_with(1, 2, &trunc, &tl_opt(sel1)).is_err());
        let mut dec = Decoder::new(tl_set(1, 2, sel1)).unwrap();
        for u in [&units[0], &trunc_u1] { assert_eq!(dec.send_data(u, DataProps::default()).unwrap(), SendStatus::Accepted); }
        assert!(drain_err(&mut dec).is_some());
        dec.flush();
        assert_eq!(pictures_to_raw(&stream_pictures(&mut dec, DEP_8).unwrap()), raw_tl(DEP_8, sel1));
    }
}
