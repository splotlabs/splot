// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multi-extended-layer decode isolation, selection, streaming, resource-budget, and conformance tests.

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;
#[path = "extended_layers/regenerated.rs"]
mod regenerated;

use std::io;

use common::{
    Bw, append_picture_raw, assert_mal_sec, assert_unsup, body_bit_len, context, copy_tail_and_pad,
    obu_hdr, patch_bits, push_obu, raw_chunked, raw_with, report_chunked, report_with,
    rewrite_obus, sha256_hex, stream_decode_with_settings as sdec, stream_pictures, temporal_units,
};
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::metadata::MetadataType;
use splot_core::obu::{ObuHeader, ParsedObu, PayloadStatus, read_obu_header_from_slice};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID as GXL, ObuType as O};
use splot_decode::{
    DataProps, DecodeContext, DecodeError as E, DecodeLimitThreshold as LimT, DecodeLimits,
    DecodeOptions as Opt, Decoder, DecoderSettings as Set, EmbeddedLayerSelection as MSel,
    ExtendedLayerSelection as XSel, FrameDelay, Picture, TemporalLayerSelection as TSel,
    ThreadCount,
};
use splot_recon::Y4mFrameRate;

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const ISO: &[u8] = fx!("syn-xlayer3-7-global-lcr-isolation.obu");
const TEN_BIT: &[u8] = fx!("syn-xlayer3-7-global-lcr-10bit.obu");
const MIXED: &[u8] = fx!("syn-xlayer3-7-layered-mixed.obu");
const X1_ONLY: &[u8] = fx!("syn-5frame-xlayer1-only-176x144.ivf");
const SHA_ISO_X3: &str = "8bdd46a3f2c2af0d989621bd90253a101ee29a5e2274062301dcce60f9398c46";
const SHA_ISO_X7: &str = "0abae5b2ef2bf8a1b8d2000e927da1f55ccd1083ea92d755c45a2893cd057b8e";
const SHA_10B_X3: &str = "49bb757a8539e871f291d96bc62632159f6eea670431a1e04808c3700d52ef94";
const SHA_10B_X7: &str = "32ea1a187f3332e64a900fea920db9e32c82ac0fb68e86af36c91709955dd40e";

helpers! {
    fn xl(b: u8) -> ExtendedLayerId { ExtendedLayerId::from_bits(b) }
    fn xtgt(b: u8) -> XSel { XSel::Target(xl(b)) }
    fn xopt(s: XSel) -> Opt { Opt::default().with_extended_layer_selection(s) }
    fn dec_xl(b: &[u8], s: XSel) -> Result<Vec<Picture>, E> { sdec(b, &Set::default().with_extended_layer_selection(s)) }
    fn raw_xl(pics: &[Picture], x: u8) -> Vec<u8> {
        let mut out = Vec::new();
        for p in pics.iter().filter(|p| p.extended_layer_id().get() == x) { append_picture_raw(p, &mut out); }
        out
    }
    fn raw_ctx(b: &[u8], o: &Opt) -> Vec<u8> { raw_with(1, 2, b, o).unwrap() }
    fn assert_x3_x7(pics: &[Picture], s3: &str, s7: &str) { assert_eq!((sha256_hex(&raw_xl(pics, 3)).as_str(), sha256_hex(&raw_xl(pics, 7)).as_str()), (s3, s7)); }
    fn push_seq_id(out: &mut Vec<u8>, env: &ObuEnvelope<'_>, hdr: ObuHeader, id: u32) {
        if matches!(hdr.obu_type, O::SequenceHeader | O::MultiFrameHeader) {
            let (total, mut r, mut w) = (body_bit_len(env.payload), BitReader::new(env.payload, env.offset), Bw::new());
            let _ = r.read_uvlc().unwrap();
            w.uv(id);
            copy_tail_and_pad(&mut r, &mut w.0, total);
            push_obu(out, hdr, &w.0.into_bytes());
        } else { push_obu(out, hdr, env.payload); }
    }
}

test_fns! {
    fn routing_header_unit_vectors_and_flat_output_rejection() {
        assert_eq!(sha256_hex(ISO), "87e62f3da20ce7690dfe0d7a69cb97e15b1ad279e651650d86b4722e410456b2");
        for (b, ty, ext, x) in [(&[0x84u8, 0x03][..], O::SequenceHeader, true, xl(3)), (&[0x84, 0x07], O::SequenceHeader, true, xl(7)), (&[0x08], O::TemporalDelimiter, false, GXL)] {
            let h = read_obu_header_from_slice(b, ByteOffset::new(0)).unwrap();
            assert!((h.obu_type, h.has_header_extension, h.extended_layer_id) == (ty, ext, x) && (!ext || h.embedded_layer_id == EmbeddedLayerId::BASE));
        }
        let plan = DecodeContext::plan_bytes(&[1, 8, 2, 0x84, 3, 2, 0x84, 7], Opt::DEFAULT).unwrap();
        assert_eq!(plan.obus().map(|o| o.header().extended_layer_id).collect::<Vec<_>>(), [GXL, xl(3), xl(7)]);

        let fps = Y4mFrameRate::new(25, 1).unwrap();
        for sel in [XSel::All, XSel::OutputMask((1 << 3) | (1 << 7))] {
            let o = xopt(sel);
            assert_unsup(&raw_with(1, 2, ISO, &o).unwrap_err(), "multiple_extended_layers_flat_output");
            assert_unsup(&context(1, 2).decode_y4m_bytes(TEN_BIT, o.with_y4m_frame_rate_override(Some(fps)), io::sink()).unwrap_err(), "multiple_extended_layers_flat_output");
        }
        let mut y4m = Vec::new();
        context(1, 2).decode_y4m_bytes(ISO, xopt(xtgt(7)).with_y4m_frame_rate_override(Some(fps)), &mut y4m).unwrap();
        assert!(y4m.starts_with(b"YUV4MPEG2 W96 H64 "));
    }

    fn avm_digest_parity_across_full_target_mask_and_3d_selections() {
        let iso_meta = [(3, 64, 64), (7, 96, 64), (3, 64, 64), (7, 96, 64), (3, 80, 64), (7, 96, 64), (3, 80, 64), (7, 96, 64)];
        for sel in [XSel::All, XSel::OutputMask((1 << 3) | (1 << 7))] {
            let s = Set::default().with_threads(ThreadCount::from(1usize)).with_frame_delay(FrameDelay::from(2usize)).with_extended_layer_selection(sel);
            let pics = sdec(ISO, &s).unwrap();
            assert_eq!(pics.iter().map(|p| (p.extended_layer_id().get(), p.width(), p.height())).collect::<Vec<_>>(), iso_meta);
            assert_x3_x7(&pics, SHA_ISO_X3, SHA_ISO_X7);
        }
        let (d3, d7) = ([(64, 64), (64, 64), (80, 64), (80, 64)], [(96, 64); 4]);
        for (sel, x, sha, dims) in [(xtgt(3), 3u8, SHA_ISO_X3, d3), (XSel::OutputMask(1 << 3), 3, SHA_ISO_X3, d3), (xtgt(7), 7, SHA_ISO_X7, d7), (XSel::OutputMask(1 << 7), 7, SHA_ISO_X7, d7)] {
            let (raw, pics) = (raw_ctx(ISO, &xopt(sel)), dec_xl(ISO, sel).unwrap());
            assert_eq!((sha256_hex(&raw).as_str(), pics.iter().map(|p| (p.width(), p.height())).collect::<Vec<_>>()), (sha, dims.to_vec()));
            assert!(pics.iter().all(|p| p.extended_layer_id().get() == x) && raw_xl(&pics, x) == raw);
        }
        for (fx, n, s3, s7) in [
            (TEN_BIT, 6, SHA_10B_X3, SHA_10B_X7),
            (MIXED, 12, "80f2b107ff4512837e25b724f380259077ad451f73e7cb2c046e64feee8062cc", "8762b65ff05fd6aa3b144f2b0675544f17c61ae8fd8431dbe9f2c7aad9c1598b"),
        ] {
            let pics = dec_xl(fx, XSel::All).unwrap();
            assert_eq!(pics.len(), n);
            assert_x3_x7(&pics, s3, s7);
        }
        for (l, sha) in [(3, SHA_10B_X3), (7, SHA_10B_X7)] { assert_eq!(sha256_hex(&raw_ctx(TEN_BIT, &xopt(xtgt(l)))), sha); }
        let tri = |p: &Picture| (p.extended_layer_id().get(), p.embedded_layer_id().get(), p.temporal_layer_id().get());
        let s3d = Set::default().with_extended_layer_selection(XSel::OutputMask((1 << 3) | (1 << 7))).with_embedded_layer_selection(MSel::BASE_ONLY).with_temporal_layer_selection(TSel::BASE_ONLY);
        assert_eq!(sdec(MIXED, &s3d).unwrap().iter().map(tri).collect::<Vec<_>>(), [(3, 0, 0), (7, 0, 0), (7, 0, 0), (7, 0, 0), (7, 0, 0)]);
        let s311 = Set::default().with_extended_layer_selection(xtgt(3)).with_embedded_layer_selection(MSel::OutputMask(2)).with_temporal_layer_selection(TSel::OutputMask(2));
        let p311 = sdec(MIXED, &s311).unwrap();
        assert!(p311.len() == 3 && p311.iter().all(|p| tri(p) == (3, 1, 1)));

        for sel in [XSel::All, xtgt(1)] {
            let pics = dec_xl(X1_ONLY, sel).unwrap();
            assert!(pics.len() == 5 && pics.iter().all(|p| (p.extended_layer_id().get(), p.width(), p.height()) == (1, 176, 144)));
            assert_eq!(sha256_hex(&raw_xl(&pics, 1)), "027375b43be1226e72df68a996edbc937ae747db39e4ab5da964e50811fa0b4d");
        }
        assert_unsup(&dec_xl(X1_ONLY, xtgt(0)).unwrap_err(), "missing_frame_candidate");
    }

    fn shared_numeric_hls_ids_global_metadata_and_streaming_recovery() {
        let col_a = rewrite_obus(ISO, |e, out| {
            if e.header.extended_layer_id.get() == 7 { push_seq_id(out, e, e.header, 0); } else { push_obu(out, e.header, e.payload); }
        });
        let pa = sdec(&col_a, &Set::default().with_threads(ThreadCount::from(3usize))).unwrap();
        assert_eq!(pa.len(), 8);
        assert_x3_x7(&pa, SHA_ISO_X3, SHA_ISO_X7);

        let (t8, t10, mut col_b) = (temporal_units(MIXED), temporal_units(TEN_BIT), Vec::new());
        for idx in 0..3 {
            for (tu, dst) in [(&t10[idx], 3u8), (&t8[idx], 7u8)] {
                for env in parse_annex_b_obus(tu).unwrap() {
                    let mut hdr = env.header;
                    let glob = hdr.obu_type == O::TemporalDelimiter || (hdr.obu_type == O::LayerConfigurationRecord && hdr.extended_layer_id == GXL);
                    if glob && dst == 3 { push_obu(&mut col_b, hdr, env.payload); }
                    else if !glob && hdr.extended_layer_id.get() == 7 { hdr.extended_layer_id = xl(dst); push_seq_id(&mut col_b, &env, hdr, 0); }
                }
            }
        }
        let pb = dec_xl(&col_b, XSel::All).unwrap();
        assert_eq!((pb.len(), sha256_hex(&raw_xl(&pb, 3)).as_str()), (6, SHA_10B_X7));
        assert_eq!(raw_ctx(&col_b, &xopt(xtgt(7))), raw_xl(&pb, 7));

        let mut mg_p = vec![0, 0, 1, 0x10, 4, 0x68, 0];
        mg_p.extend_from_slice(&(1u32 << 3).to_be_bytes());
        mg_p.extend_from_slice(&[1, 0, 0x64, 0, 0x32, 0x80]);
        let mut mg = Vec::new();
        push_obu(&mut mg, obu_hdr(O::MetadataGroup, GXL, true), &mg_p);
        assert!(matches!(parse_annex_b_obus(&mg).unwrap()[0].payload_status().unwrap(), PayloadStatus::Parsed(ParsedObu::MetadataGroup(_))));
        let (tus, mut ins) = (temporal_units(ISO), false);
        let mut with_mg = rewrite_obus(&tus[0], |e, out| {
            push_obu(out, e.header, e.payload);
            if e.header.obu_type == O::LayerConfigurationRecord && !ins { out.extend_from_slice(&mg); ins = true; }
        });
        assert!(ins);
        with_mg.extend(tus[1..].iter().flatten());
        let pics = dec_xl(&with_mg, XSel::All).unwrap();
        assert_eq!((pics.len(), pics[0].extended_layer_id().get(), pics[0].metadata().len(), pics[0].metadata()[0].metadata_type, pics[1].extended_layer_id().get()), (8, 3, 1, MetadataType::HdrCll, 7));
        assert!(pics[1].metadata().is_empty() && pics[2].metadata().is_empty());

        let exp = report_with(1, 2, ISO, &Opt::DEFAULT).unwrap();
        let exp_v: Vec<_> = exp.frames.iter().map(|f| &f.value).collect();
        for threads in [1usize, 3, 12] {
            for chunk in [1usize, 7] {
                let rep = report_chunked(threads, 2, ISO, chunk, &Opt::DEFAULT).unwrap();
                assert_eq!(rep.frames.iter().map(|f| &f.value).collect::<Vec<_>>(), exp_v);
                for (xl_id, sha) in [(3u8, SHA_ISO_X3), (7, SHA_ISO_X7)] { assert_eq!(sha256_hex(&raw_chunked(threads, 2, ISO, chunk, &xopt(xtgt(xl_id)))), sha); }
            }
        }
        let mut dec = Decoder::new(Set::default()).unwrap();
        for tu in &tus[..2] { let _ = dec.send_data(tu, DataProps::default()).unwrap(); while dec.get_picture().unwrap().is_some() {} }
        dec.flush();
        while dec.get_picture().unwrap().is_some() {}
        let post = stream_pictures(&mut dec, ISO).unwrap();
        assert_eq!(post.len(), 8);
        assert_x3_x7(&post, SHA_ISO_X3, SHA_ISO_X7);
    }

    fn negative_lcr_scope_leading_prefix_corruption_and_aggregate_bounds() {
        let tus0 = temporal_units(ISO);
        let tu0 = parse_annex_b_obus(&tus0[0]).unwrap();
        let mut leading = Vec::new();
        for obu in &tu0 { if obu.header.obu_type == O::TemporalDelimiter || obu.header.extended_layer_id.get() == 3 { push_obu(&mut leading, obu.header, obu.payload); } }
        let grain = tu0.iter().find(|o| o.header.obu_type == O::FilmGrain).unwrap();
        push_obu(&mut leading, grain.header, grain.payload);
        let off = parse_annex_b_obus(&leading).unwrap().last().unwrap().offset;
        leading.extend_from_slice(ISO);
        for lay in [3, 7] {
            let err = report_with(1, 1, &leading, &xopt(xtgt(lay))).unwrap_err();
            assert!(matches!(err, E::UnsupportedFeature { unsupported: u } if u.reason() == "unexpected_leading_obu_after_key" && u.byte_offset() == Some(off)));
        }

        for inv in [xtgt(31), XSel::OutputMask(0), XSel::OutputMask(1u32 << 31)] {
            assert!(matches!(DecodeContext::plan_bytes(ISO, xopt(inv)), Err(E::InvalidExtendedSelection { .. })));
            assert!(matches!(Decoder::new(Set::default().with_extended_layer_selection(inv)), Err(E::InvalidExtendedSelection { .. })));
        }

        let (mut bw, mut partial) = (Bw::new(), Vec::new());
        bw.u(1, 3).b(1 << 3, 31).u(0, 5).u(0, 7).f(true).f(false).u(0, 8).u(0, 1);
        push_obu(&mut partial, obu_hdr(O::LayerConfigurationRecord, GXL, true), &bw.finish());
        let (mut miss, mut mis, mut gseq, mut btd, mut bad7) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for env in parse_annex_b_obus(ISO).unwrap() {
            if env.header.obu_type == O::LayerConfigurationRecord { mis.extend_from_slice(&partial); }
            else { push_obu(&mut miss, env.header, env.payload); push_obu(&mut mis, env.header, env.payload); }
            let mut hs = env.header;
            if hs.obu_type == O::SequenceHeader { hs.extended_layer_id = GXL; }
            push_obu(&mut gseq, hs, env.payload);
            let ht = if env.header.obu_type == O::TemporalDelimiter { obu_hdr(O::TemporalDelimiter, xl(3), true) } else { env.header };
            push_obu(&mut btd, ht, env.payload);
            if env.header.obu_type == O::RegularTileGroup && env.header.extended_layer_id.get() == 7 {
                let mut buf = env.payload.to_vec();
                let len = buf.len();
                buf[len - 1] ^= 0xff;
                if len > 8 { buf[len / 2] ^= 0xa5; }
                push_obu(&mut bad7, env.header, &buf);
            } else { push_obu(&mut bad7, env.header, env.payload); }
        }
        for stream in [&miss, &mis] { assert!(matches!(report_with(1, 2, stream, &Opt::DEFAULT), Err(E::MalformedSource { .. }))); }
        for stream in [&gseq, &btd] { assert!(matches!(DecodeContext::plan_bytes(stream, Opt::DEFAULT), Err(E::UnsupportedStructure { .. }))); }
        assert!(sha256_hex(&raw_ctx(&bad7, &xopt(xtgt(3)))) == SHA_ISO_X3 && report_with(1, 2, &bad7, &Opt::DEFAULT).is_err());

        for (fx, delay, lim) in [(ISO, 2usize, DecodeLimits::default().with_max_output_frames(LimT::Max(4))), (TEN_BIT, 1, DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(80_000)))] {
            assert!(raw_with(1, delay, fx, &Opt::new(lim).with_extended_layer_selection(xtgt(3))).is_ok());
            assert!(matches!(report_with(1, delay, fx, &Opt::new(lim)), Err(E::Limit { .. })));
        }
    }

    fn global_and_local_lcr_parent_and_agreement_rules() {
        for split in [false, true] {
            let mut bytes = Vec::new();
            for (tu, unit) in temporal_units(ISO).iter().enumerate() {
                for e in parse_annex_b_obus(unit).unwrap() {
                    let h = e.header;
                    if let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(rec)) = e.payload_status().unwrap()
                        && matches!(rec.as_ref(), LayerConfigurationRecord::Global(_))
                    {
                        if split || tu < 2 { push_obu(&mut bytes, h, e.payload); }
                        if split || tu >= 2 { push_obu(&mut bytes, h, &patch_bits(e.payload, 0, 3, 2)); }
                        continue;
                    }
                    if (split && h.extended_layer_id.get() == 7 || !split && tu >= 2)
                        && let PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) = e.payload_status().unwrap()
                    {
                        let mut r = BitReader::new(e.payload, e.offset);
                        let _ = (r.read_uvlc().unwrap(), r.read_bits(11).unwrap());
                        if seq.general.seq_level_idx.get() > 3 && !seq.general.single_picture_header_flag { let _ = r.read_flag().unwrap(); }
                        let _ = (r.read_uvlc().unwrap(), r.read_uvlc().unwrap());
                        push_obu(&mut bytes, h, &patch_bits(e.payload, r.consumed_bits() as usize, 3, 2));
                    } else { push_obu(&mut bytes, h, e.payload); }
                }
            }
            let (bt, st) = (report_with(3, 2, &bytes, &Opt::DEFAULT), dec_xl(&bytes, XSel::All));
            if split { assert_mal_sec(bt.unwrap_err(), "6.8.2"); assert_mal_sec(st.unwrap_err(), "6.8.2"); }
            else { assert_eq!(bt.unwrap().frames.len(), 8); assert_x3_x7(&st.unwrap(), SHA_ISO_X3, SHA_ISO_X7); }
        }

        let bad_par = rewrite_obus(MIXED, |e, out| {
            let mut p = e.payload.to_vec();
            if e.header.obu_type == O::LayerConfigurationRecord && e.header.extended_layer_id.get() == 3 { assert_eq!(p[0], 0x24); p[0] = 0x04; }
            push_obu(out, e.header, &p);
        });
        assert_mal_sec(report_with(1, 2, &bad_par, &Opt::DEFAULT).unwrap_err(), "6.8.2");

        let shared = fx!("syn-xlayer3-7-9-shared-global-parent.obu");
        for (sel, n) in [(XSel::All, 12), (XSel::OutputMask((1 << 7) | (1 << 9)), 8)] {
            let (bt, st) = (report_with(3, 2, shared, &xopt(sel)).unwrap(), dec_xl(shared, sel).unwrap());
            assert_eq!((bt.frames.len(), st.len(), sha256_hex(&raw_xl(&st, 7)).as_str(), sha256_hex(&raw_xl(&st, 9)).as_str()), (n, n, SHA_ISO_X7, SHA_ISO_X7));
            if sel == XSel::All { assert_eq!(sha256_hex(&raw_xl(&st, 3)), SHA_ISO_X3); } else { assert!(raw_xl(&st, 3).is_empty()); }
        }
    }
}
