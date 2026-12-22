// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream MSDO lifecycle, OPS selection, unaligned random access, and CMVS reset tests.

#![expect(clippy::unwrap_used, reason = "fails the test")]

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

#[path = "msdo_multistream/atlas.rs"]
mod atlas;
mod common;
#[path = "msdo_multistream/reproducible.rs"]
mod reproducible;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;

use common::{
    Bw, append_picture_raw, assert_rule, assert_unsup, body_bit_len, context, copy_tail_and_pad,
    drain_err, find_obu, malformed_issue, obu_hdr, patch_bits, push_obu as write_obu,
    report_chunked, report_with, rewrite_obus, sha256_hex,
    stream_decode_with_settings as stream_decode, stream_pictures, temporal_units,
};
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::ceil_log2;
use splot_core::headers::layer_config_record::LayerConfigurationRecord;
use splot_core::headers::sequence::{
    FrameDimensionBits, FrameHeight, FrameWidth, LcrId, LevelIdx, SequenceHeader, SequenceHeaderId,
    Tier,
};
use splot_core::hls::MultistreamDecoderOperation;
use splot_core::obu::{ObuHeader, ParsedObu, PayloadStatus};
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID as GXL, ObuType as O, TemporalLayerId,
};
use splot_decode::{
    BitDepth, DataProps, DecodeError as E, DecodeLimitThreshold as LimT, DecodeLimits,
    DecodeOptions as Opt, DecodeSourceIssueKind as IssueK, Decoder, DecoderSettings as Set,
    EmbeddedLayerSelection, ExtendedLayerSelection as XSel, OperatingPointSelection as Op, Picture,
    SendStatus, TemporalLayerSelection, ThreadCount,
};

macro_rules! fixture {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}

const MSDO_8BIT: &[u8] = fixture!("syn-msdo-two-streams-8bit.obu");
const MSDO_10BIT: &[u8] = fixture!("syn-msdo-two-streams-10bit.obu");
const MSDO_4STREAM: &[u8] = fixture!("syn-msdo-four-streams-obu-order.obu");
const MSDO_OPS_RA: &[u8] = fixture!("syn-msdo-ops-random-access.obu");
const SHA_8B_ALL: &str = "6cdd94998ec0e812fb8c8b029221f95527872abee3c1a9a30dbbaf3e94e5d97b";
const SHA_8B_X3: &str = "a76f8a3d2bd55c7af06aa183f96977f144498c31587aa62a8bdcbe4534cb3fbe";
const SHA_8B_X7: &str = "24f5d1b318ed0085b36d6371c3ff331fb4ec329b1ca252e93b40232b1e9f1d4a";
const SHA_10B_ALL: &str = "754993eb0ce0034850dbe99d1ffa1e7da358b3ce7fa34b32319f53a927e1b62b";
const SHA_OPS_0_1: &str = "1f7bb640c50012cfbbdebbcaf3fce4c2c0442a31899bcb850ef5221153a26c49";

helpers! {
    fn xl(b: u8) -> ExtendedLayerId { ExtendedLayerId::from_bits(b) }
    fn xl_hdr(mut h: ObuHeader, x: u8) -> ObuHeader { (h.has_header_extension, h.header_size_bytes, h.extended_layer_id) = (true, 2, xl(x)); h }
    fn set_t(t: usize) -> Set { Set::default().with_threads(ThreadCount::from(t)) }
    fn op_g(ops_id: u8, op_index: u8) -> Op { Op::Global { ops_id, op_index } }
    fn op_l(x: u8, ops_id: u8, op_index: u8) -> Op { Op::Local { xlayer_id: xl(x), ops_id, op_index } }
    fn op_opts(op: Op) -> Opt { Opt::default().with_operating_point_selection(op) }
    fn op_set(op: Op) -> Set { Set::default().with_operating_point_selection(op) }
    fn decode_default(bytes: &[u8]) -> Result<Vec<Picture>, E> { stream_decode(bytes, &Set::default()) }
    fn decode_ok(bytes: &[u8]) -> Vec<Picture> { decode_default(bytes).unwrap() }
    fn raw_all_and_by_xlayer(pics: &[Picture]) -> (Vec<u8>, BTreeMap<u8, Vec<u8>>) {
        let (mut all, mut by_x) = (Vec::new(), BTreeMap::<u8, Vec<u8>>::new());
        for pic in pics {
            append_picture_raw(pic, &mut all);
            append_picture_raw(pic, by_x.entry(pic.extended_layer_id().get()).or_default());
        }
        (all, by_x)
    }
    fn all_sha(pics: &[Picture]) -> String { sha256_hex(&raw_all_and_by_xlayer(pics).0) }
    fn assert_stream_and_batch(bytes: &[u8], n: usize, sha: &str, last_xl: u8) -> Vec<Picture> {
        let pics = decode_ok(bytes);
        assert_eq!((pics.len(), pics[n - 1].extended_layer_id(), all_sha(&pics).as_str()), (n, xl(last_xl), sha));
        assert_eq!(report_with(3, 2, bytes, &Opt::DEFAULT).unwrap().frames.len(), n);
        pics
    }
    fn write_msdo_obu(out: &mut Vec<u8>, hdr: ObuHeader, m: &MultistreamDecoderOperation) {
        let (mut w, n) = (Bw::new(), usize::from(m.num_streams_minus_2) + 2);
        w.bits(&[(m.num_streams_minus_2, 3), (m.multistream_profile_idc.get(), 5), (m.multistream_level_idx, 5), (m.multistream_tier, 1)]).f(m.multistream_even_allocation_flag);
        if let Some(idc) = m.multistream_large_picture_idc { w.u(idc, 3); }
        for s in &m.sub_streams[..n] { w.bits(&[(s.sub_xlayer_id, 5), (s.sub_stream_max_profile, 5), (s.sub_stream_max_level, 5), (s.sub_stream_max_tier, 1)]); }
        w.f(m.multistream_doh_constraint_flag);
        if hdr.obu_type.is_extensible_obu() { w.u(0, 1); }
        write_obu(out, hdr, &w.finish());
    }
    fn make_msdo_obu(lvl: u8, subs: &[(u8, u8, u8, u8)]) -> Vec<u8> {
        let mut bw = Bw::new();
        bw.bits(&[((subs.len() - 2) as u8, 3), (2, 5), (lvl, 5), (0, 1)]).f(true);
        for &(xl_id, prof, max_lvl, tier) in subs { bw.bits(&[(xl_id, 5), (prof, 5), (max_lvl, 5), (tier, 1)]); }
        bw.f(true);
        let mut out = Vec::new();
        write_obu(&mut out, obu_hdr(O::Msdo, GXL, false), &bw.finish());
        out
    }
    fn parse_msdo(obu: &ObuEnvelope<'_>) -> MultistreamDecoderOperation {
        let PayloadStatus::Parsed(ParsedObu::Msdo(m)) = obu.payload_status().unwrap() else { unreachable!() };
        m
    }
    fn edit_msdo(bytes: &[u8], edit: impl Fn(&mut MultistreamDecoderOperation)) -> Vec<u8> {
        rewrite_obus(bytes, |obu, out| {
            if obu.header.obu_type == O::Msdo {
                let mut m = parse_msdo(obu);
                edit(&mut m);
                write_msdo_obu(out, obu.header, &m);
            } else { write_obu(out, obu.header, obu.payload); }
        })
    }
    fn edit_seq(out: &mut Vec<u8>, obu: &ObuEnvelope<'_>, edit: impl FnOnce(&mut SequenceHeader)) {
        let PayloadStatus::Parsed(ParsedObu::SequenceHeader(mut seq)) = obu.payload_status().unwrap() else { unreachable!() };
        let old = seq.general;
        edit(&mut seq);
        let (g, total) = (&seq.general, body_bit_len(obu.payload));
        let mut r = BitReader::new(obu.payload, obu.offset);
        let _ = (r.read_uvlc().unwrap(), r.read_bits(11).unwrap());
        if old.seq_level_idx.get() > 3 && !old.single_picture_header_flag { let _ = r.read_flag().unwrap(); }
        let _ = (r.read_uvlc().unwrap(), r.read_uvlc().unwrap());
        if !old.single_picture_header_flag {
            let _ = r.read_bits(9).unwrap();
            if old.max_mlayer_id.get() > 0 { let _ = r.read_bits(ceil_log2(u32::from(old.max_mlayer_id.get()) + 1)).unwrap(); }
            let _ = r.read_flag().unwrap();
        }
        let _ = r.read_bits(8 + u32::from(old.frame_width_bits.get()) + u32::from(old.frame_height_bits.get())).unwrap();
        let mut w = Bw::new();
        w.uv(u32::from(g.seq_header_id.get())).u(g.seq_profile_idc.get(), 5).f(g.single_picture_header_flag).u(g.seq_level_idx.get(), 5);
        if g.seq_level_idx.get() > 3 && !g.single_picture_header_flag { w.f(matches!(g.seq_tier, Tier::High)); }
        w.uv(u32::from(g.chroma_format_idc.get())).uv(u32::from(g.bit_depth_idc.get()));
        if !g.single_picture_header_flag {
            w.u(g.seq_lcr_id.get(), 3).f(g.still_picture).u(g.max_tlayer_id.get(), 2).u(g.max_mlayer_id.get(), 3);
            if g.max_mlayer_id.get() > 0 { w.b(u32::from(g.seq_max_mlayer_count.get() - 1), ceil_log2(u32::from(g.max_mlayer_id.get()) + 1)); }
            w.f(g.monotonic_output_order_flag);
        }
        w.u(g.frame_width_bits.get() - 1, 4).u(g.frame_height_bits.get() - 1, 4);
        w.b(g.max_frame_width.minus_1(), u32::from(g.frame_width_bits.get())).b(g.max_frame_height.minus_1(), u32::from(g.frame_height_bits.get()));
        copy_tail_and_pad(&mut r, &mut w.0, total);
        write_obu(out, obu.header, &w.0.into_bytes());
    }
}

test_fns! {
    fn content_interpretation_inheritance_and_default_priority() {
        use splot_core::headers::content_interpretation::{ContentInterpretation, DerivedColorInfo};
        let tu = &fixture!("syn-mlayer2-reproducible-8bit.obu")[..525];
        let ci = &fixture!("syn-output-ci-2frame-64x64.ivf")[70..82];
        let pics = decode_ok(&[&tu[..33], ci, &tu[33..], tu].concat());
        assert_eq!((pics.len(), pics[0].embedded_layer_id(), pics[1].embedded_layer_id()), (4, EmbeddedLayerId::BASE, EmbeddedLayerId::from_bits(1)));
        let direct = pics[0].content_interpretation().unwrap();
        assert!(direct.timing_info.is_some() && pics[1].content_interpretation() == Some(direct));
        assert!(pics[2..].iter().all(|p| p.content_interpretation().is_none()));
        let got: Vec<_> = decode_ok(fixture!("syn-mlayer3-ci-default-priority.obu")).iter().map(|p| {
            let c = p.content_interpretation().map_or(DerivedColorInfo::UNSPECIFIED, ContentInterpretation::derived_color);
            (p.embedded_layer_id().get(), c.code_points.color_primaries)
        }).collect();
        assert_eq!(got, [(0, 1), (1, 2), (2, 2)]);
    }

    fn uneven_msdo_allocation_resolves_noncontiguous_layers_before_picture_allocation() {
        for (large_idx, small_xl) in [(0, 7), (1, 3)] {
            let data = edit_msdo(MSDO_8BIT, |m| (m.multistream_even_allocation_flag, m.multistream_large_picture_idc) = (false, Some(large_idx)));
            let off = find_obu(&parse_annex_b_obus(&data).unwrap(), O::ClosedLoopKey, xl(small_xl)).offset;
            let iss = malformed_issue(decode_default(&data).unwrap_err());
            assert_eq!((iss.kind(), iss.spec_section(), iss.offset()), (IssueK::FrameHeaderConformanceError, Some("A.4"), Some(off)));
            assert_eq!(iss.message(), format!("extended layer {small_xl} frame exceeds MaxTiles: 1 > 0"));
        }
    }

    fn msdo_frame_width_uses_the_allocated_layer_and_aggregate_level() {
        let ivf = splot_core::ivf::parse_ivf_partial(fixture!("syn-gdf-xtile-lr-512x256-q190.ivf"));
        let obus = parse_annex_b_obus(ivf.frames[0].payload).unwrap();
        for lvl in [4, 6] {
            let mut data = Vec::new();
            write_obu(&mut data, obus[0].header, obus[0].payload);
            let desc = make_msdo_obu(lvl, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
            data.extend(edit_msdo(&desc, |m| (m.multistream_even_allocation_flag, m.multistream_large_picture_idc) = (false, Some(1))));
            for x in [3, 7] { for obu in &obus[1..] { write_obu(&mut data, xl_hdr(obu.header, x), obu.payload); } }
            let res = decode_default(&data);
            if lvl == 4 {
                let iss = malformed_issue(res.unwrap_err());
                assert_eq!((iss.spec_section(), iss.message()), (Some("A.4"), "extended layer 3 frame exceeds MaxHSize: 512 > 384"));
            } else {
                assert_eq!(res.unwrap().iter().map(|p| p.extended_layer_id().get()).collect::<Vec<_>>(), [3, 7]);
            }
        }
    }

    fn msdo_level_ceilings_ref_capacity_and_routing_scope() {
        let tu0 = &temporal_units(MSDO_8BIT)[0];
        let uneven = edit_msdo(tu0, |m| {
            (m.multistream_level_idx, m.multistream_even_allocation_flag) = (4, false);
            (m.multistream_large_picture_idc, m.sub_streams[0].sub_stream_max_level) = (Some(1), 4);
        });
        let mut count = 0;
        let data = rewrite_obus(&uneven, |obu, out| {
            if obu.header.extended_layer_id == xl(3) && obu.header.obu_type == O::SequenceHeader {
                edit_seq(out, obu, |seq| {
                    seq.general.seq_level_idx = LevelIdx::from_bits(4);
                    seq.general.max_frame_width = FrameWidth::from_minus_1(1279);
                    seq.general.max_frame_height = FrameHeight::from_minus_1(1023);
                    seq.general.frame_width_bits = FrameDimensionBits::from_minus_1(10);
                    seq.general.frame_height_bits = FrameDimensionBits::from_minus_1(9);
                    count = seq.inter.as_ref().unwrap().num_ref_frames;
                });
            } else { write_obu(out, obu.header, obu.payload); }
        });
        assert!(count > 1);
        let iss = malformed_issue(decode_default(&data).unwrap_err());
        assert_eq!((iss.kind(), iss.spec_section()), (IssueK::SequenceHeaderConformanceError, Some("A.4")));
        assert_eq!(iss.message(), format!("extended layer 3 sequence exceeds MaxLevelRefFrames: {count} > 1"));

        let iss = malformed_issue(decode_default(&edit_msdo(tu0, |m| m.multistream_level_idx = 22)).unwrap_err());
        assert_eq!((iss.spec_section(), iss.message()), (Some("A.4"), "OBU_MSDO uses reserved multistream_level_idx 22"));

        let mut ceiling = None;
        let ceil_data = rewrite_obus(tu0, |obu, out| {
            match obu.header.obu_type {
                O::Msdo => ceiling = parse_msdo(obu).sub_streams().iter().find(|s| s.sub_xlayer_id == 7).map(|s| s.sub_stream_max_level),
                O::SequenceHeader if obu.header.extended_layer_id == xl(7) => {
                    edit_seq(out, obu, |s| s.general.seq_level_idx = LevelIdx::from_bits(ceiling.unwrap() + 1));
                    return;
                }
                _ => {}
            }
            write_obu(out, obu.header, obu.payload);
        });
        let off = find_obu(&parse_annex_b_obus(&ceil_data).unwrap(), O::SequenceHeader, xl(7)).offset;
        let iss = malformed_issue(decode_default(&ceil_data).unwrap_err());
        assert_eq!((iss.spec_section(), iss.offset()), (Some("6.6"), Some(off)));
        assert!(iss.message().contains("extended layer 7 sequence PTL exceeds OBU_MSDO ceiling"));

        for pfx in [&[0x01u8, 0x50][..], &[0x02u8, 0xD0, 0x1F][..]] {
            let err = report_with(1, 1, &[pfx, &[0x01, 0x0A]].concat(), &Opt::DEFAULT).unwrap_err();
            assert!(!matches!(&err, E::UnsupportedStructure { unsupported: u } if u.reason().as_str() == "invalid_layer_scope"));
        }
        for bad in [&[0x02u8, 0xD0, 0x03][..], &[0x02, 0xD0, 0x9F], &[0x02, 0xD0, 0x5F], &[0x02, 0xD0, 0x00]] {
            let err = report_with(1, 1, bad, &Opt::DEFAULT).unwrap_err();
            assert!(matches!(&err, E::UnsupportedStructure { unsupported: u } if u.reason().as_str() == "invalid_layer_scope" && matches!(u.spec_section(), "6.2.2" | "6.6")));
        }
    }

    fn avm_digest_parity_timelines_chunked_streaming_and_flush_recovery() {
        let tl8 = [(3, 64, 64, BitDepth::Eight), (7, 80, 64, BitDepth::Eight)].repeat(4);
        let tl4 = [(1, 64, 64), (5, 80, 64), (12, 64, 80), (20, 96, 64)].repeat(3);
        let ops = [
            (Op::None, 12usize, "abcb36ae31ba11246e8445e87f90fd6ffddab5c0eeaf15fdffbe2d53d83b6830"),
            (op_g(0, 0), 6, "2ec69bc4694d071cad578706823dee7cf1ab9a50c9feee6478bd3f9ca2a1d2c3"),
            (op_g(0, 1), 6, SHA_OPS_0_1),
            (op_g(1, 0), 9, "5dd12c346465a01afad48df7d8e54aa24f66954c57351064e4144c12607df789"),
            (op_l(3, 2, 0), 9, "7eafb4d548549b91d3b30300b0cd32f3ec708a0ea2d3489e9cc9950588625542"),
        ];
        for t in [1usize, 3, 12] {
            let base = set_t(t);
            let p1 = stream_decode(MSDO_8BIT, &base).unwrap();
            assert_eq!(p1.iter().map(|p| (p.extended_layer_id().get(), p.width(), p.height(), p.bit_depth())).collect::<Vec<_>>(), tl8);
            let (all1, by_x) = raw_all_and_by_xlayer(&p1);
            assert_eq!((sha256_hex(&all1).as_str(), sha256_hex(&by_x[&3]).as_str(), sha256_hex(&by_x[&7]).as_str()), (SHA_8B_ALL, SHA_8B_X3, SHA_8B_X7));
            let p2 = stream_decode(MSDO_10BIT, &base).unwrap();
            assert!(p2.len() == 10 && p2.iter().all(|p| p.bit_depth() == BitDepth::Ten) && all_sha(&p2) == SHA_10B_ALL);
            let p3 = stream_decode(MSDO_4STREAM, &base).unwrap();
            assert_eq!(p3.iter().map(|p| (p.extended_layer_id().get(), p.width(), p.height())).collect::<Vec<_>>(), tl4);
            assert_eq!(all_sha(&p3), "45460122ee439e322b620ed69612d173aaf5522658461245edbd9e7d0b4f76be");
            for (op, n, sha) in ops {
                let p4 = stream_decode(MSDO_OPS_RA, &base.with_operating_point_selection(op)).unwrap();
                assert_eq!((p4.len(), all_sha(&p4).as_str()), (n, sha), "op={op:?}");
            }
        }
        let mut raw = Vec::new();
        context(1, 2).decode_raw_bytes(MSDO_OPS_RA, op_opts(op_g(0, 1)), &mut raw).unwrap();
        assert_eq!(sha256_hex(&raw), SHA_OPS_0_1);
        for op in [op_g(1, 0), op_l(3, 2, 0)] {
            assert_unsup(&context(1, 2).decode_raw_bytes(MSDO_OPS_RA, op_opts(op), io::sink()).unwrap_err(), "multiple_extended_layers_flat_output");
        }
        for (bytes, op) in [(MSDO_8BIT, Op::None), (MSDO_OPS_RA, op_g(1, 0)), (MSDO_OPS_RA, op_l(3, 2, 0))] {
            let opts = op_opts(op);
            let exp = report_with(1, 2, bytes, &opts).unwrap();
            for t in [1usize, 3, 12] { for c in [1usize, 7] { assert_eq!(report_chunked(t, 2, bytes, c, &opts).unwrap().frames, exp.frames); } }
        }
        let mut dec = Decoder::new(Set::default()).unwrap();
        assert_eq!(dec.send_data(&temporal_units(MSDO_8BIT)[0][..4], DataProps::default()).unwrap(), SendStatus::Accepted);
        assert!(matches!(drain_err(&mut dec).unwrap(), E::MalformedSource { .. }));
        dec.flush();
        assert_eq!(all_sha(&stream_pictures(&mut dec, MSDO_8BIT).unwrap()), SHA_8B_ALL);
    }

    fn unaligned_rap_pre_skip_cmvs_transitions_and_first_unit_ordering() {
        let tus = temporal_units(MSDO_OPS_RA);
        let sliced = tus[2..].concat();
        for (op, exp) in [(Op::None, (2usize, 4usize)), (op_g(1, 0), (2, 2))] {
            let pics = stream_decode(&sliced, &op_set(op)).unwrap();
            let cnt = |id| pics.iter().filter(|p| p.extended_layer_id() == xl(id)).count();
            assert_eq!((cnt(3), cnt(7)), exp);
        }
        let mut cmvs = Vec::new();
        for (ti, tu) in temporal_units(MSDO_8BIT).iter().enumerate() {
            let msdo = make_msdo_obu(u8::from(ti >= 2), &[(3, 2, 1, 0), (7, 2, 1, 0)]);
            cmvs.extend(rewrite_obus(tu, |e, out| {
                if e.header.obu_type == O::Msdo { out.extend_from_slice(&msdo); } else { write_obu(out, e.header, e.payload); }
            }));
        }
        let pics = decode_ok(&cmvs);
        assert_eq!((pics.len(), all_sha(&pics).as_str()), (8, SHA_8B_ALL));

        let (rap, next) = (parse_annex_b_obus(&tus[2]).unwrap(), parse_annex_b_obus(&tus[3]).unwrap());
        let mut ob = Vec::new();
        for o in &rap[..2] { write_obu(&mut ob, o.header, o.payload); }
        for o in rap.iter().filter(|o| o.header.extended_layer_id == xl(7)) { write_obu(&mut ob, ObuHeader { extended_layer_id: xl(3), ..o.header }, o.payload); }
        let ops = find_obu(&rap, O::OperatingPointSet, xl(3));
        let tl1 = TemporalLayerId::from_bits(1);
        let other = next.iter().find(|o| o.header.extended_layer_id == xl(3) && o.header.temporal_layer_id == tl1 && o.header.obu_type == O::RegularTileGroup).unwrap();
        for o in [ops, other] { write_obu(&mut ob, ObuHeader { extended_layer_id: xl(7), ..o.header }, o.payload); }
        let all = decode_ok(&ob);
        let sel = stream_decode(&ob, &Set::default().with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY)).unwrap();
        assert_eq!((all.len(), sel.len(), sel[0].extended_layer_id()), (1, 1, xl(3)));
        assert_eq!(raw_all_and_by_xlayer(&sel).0, raw_all_and_by_xlayer(&all).0);

        let mut bad = tus[2].clone();
        let last_h = parse_annex_b_obus(&bad).unwrap().last().unwrap().header;
        write_obu(&mut bad, ObuHeader { obu_type: O::MetadataShort, ..last_h }, &[0x22, 9, 0, 0x80]);
        assert_rule(report_with(1, 1, &bad, &Opt::DEFAULT).unwrap_err(), "unexpected_leading_obu_after_key");
    }

    fn cmvs_end_transitions_reuse_hls_and_shadow_global_lcr() {
        let (u8b, u10b) = (temporal_units(MSDO_8BIT), temporal_units(MSDO_10BIT));
        let single = rewrite_obus(&u8b[0], |e, out| {
            let mut h = e.header;
            if h.extended_layer_id == xl(3) { h.extended_layer_id = xl(9); } else if h.obu_type != O::TemporalDelimiter { return; }
            write_obu(out, h, e.payload);
        });
        let obus10 = parse_annex_b_obus(&u10b[0]).unwrap();
        let glcr = find_obu(&obus10, O::LayerConfigurationRecord, GXL);
        let glcr_only = fixture!("syn-xlayer3-7-global-lcr-isolation.obu");
        let sha_single = "64fdd83bafcdf7ceaf9b87d848b460f1f4ec7aa52d51dd10eaf0a2e6d4bfc6b4";
        let sha_iso = "ee5ee2e55a7d69117ab67ea6df4c5360de5ef1d23db63dbe788ea9e5ef4ff0c2";
        for (prior, lcr, sha) in [(MSDO_8BIT, None, sha_single), (MSDO_8BIT, Some(glcr), sha_single), (glcr_only, None, sha_iso)] {
            let mut comb = prior.to_vec();
            comb.extend(rewrite_obus(&single, |e, out| {
                write_obu(out, e.header, e.payload);
                if e.header.obu_type == O::TemporalDelimiter && let Some(l) = lcr { write_obu(out, l.header, l.payload); }
            }));
            assert_stream_and_batch(&comb, 9, sha, 9);
        }

        let off2 = find_obu(&parse_annex_b_obus(&u8b[2]).unwrap(), O::SequenceHeader, xl(3)).offset;
        for stage in [false, true] {
            let mut comb = MSDO_8BIT.to_vec();
            comb.extend(rewrite_obus(&u8b[0], |e, out| {
                let (ty, x3) = (e.header.obu_type, e.header.extended_layer_id == xl(3));
                if ty == O::TemporalDelimiter || (ty == O::ClosedLoopKey && x3) { write_obu(out, e.header, e.payload); }
                else if stage && x3 && ty == O::SequenceHeader { edit_seq(out, e, |s| s.general.seq_header_id = SequenceHeaderId::try_new(1).unwrap()); }
            }));
            let pics = assert_stream_and_batch(&comb, 9, sha_single, 3);
            let p = pics.last().unwrap().provenance();
            assert_eq!((p.sequence_header.user_data, p.sequence_header.offset, p.coded.user_data), (2, off2, u8b.len() as u64));
        }

        let mut mfh = glcr_only.to_vec();
        mfh.extend(rewrite_obus(&temporal_units(glcr_only)[0], |e, out| {
            let (ty, x7) = (e.header.obu_type, e.header.extended_layer_id == xl(7));
            if x7 && ty == O::SequenceHeader {
                edit_seq(out, e, |s| s.general.seq_lcr_id = LcrId::from_bits(0));
                edit_seq(out, e, |s| { s.general.seq_lcr_id = LcrId::from_bits(0); s.general.seq_header_id = SequenceHeaderId::try_new(0).unwrap(); });
            } else if ty == O::TemporalDelimiter || (x7 && ty == O::ClosedLoopKey) { write_obu(out, e.header, e.payload); }
        }));
        assert_stream_and_batch(&mfh, 9, "b5d63982ae20876398411909697cd8299bea23ab6677b699ebc617b0b825e9c5", 7);

        let embedded = fixture!("syn-mlayer2-crossref-10bit.obu");
        for keep_local in [true, false] {
            let (mut comb, mut idx) = (MSDO_8BIT.to_vec(), 0);
            comb.extend(rewrite_obus(embedded, |e, out| {
                let mut h = e.header;
                if !h.extended_layer_id.is_global() {
                    if !keep_local && h.obu_type == O::LayerConfigurationRecord { idx += 1; return; }
                    h = xl_hdr(h, 2);
                }
                write_obu(out, h, e.payload);
                if idx == 0 { write_obu(out, glcr.header, glcr.payload); }
                idx += 1;
            }));
            if keep_local {
                assert_stream_and_batch(&comb, 14, "217f4167763d3c7e4b572ff6992ad7bcae87042aeac00b34e02cb7dac07804ac", 2);
            } else {
                assert_eq!(malformed_issue(decode_default(&comb).unwrap_err()).spec_section(), Some("7.3.2"));
                assert_eq!(malformed_issue(report_with(3, 2, &comb, &Opt::DEFAULT).unwrap_err()).spec_section(), Some("7.3.2"));
            }
        }

        let mut sw = u10b[0].clone();
        for raise in [false, true] {
            sw.extend(rewrite_obus(&u10b[0], |e, out| match e.header.obu_type {
                O::LayerConfigurationRecord => {}
                O::SequenceHeader => edit_seq(out, e, |s| s.general.seq_lcr_id = LcrId::from_bits(0)),
                O::Msdo if raise => {
                    let mut m = parse_msdo(e);
                    assert_eq!(m.sub_streams[1].sub_xlayer_id, 9);
                    m.sub_streams[1].sub_stream_max_level += 1;
                    write_msdo_obu(out, e.header, &m);
                }
                _ => write_obu(out, e.header, e.payload),
            }));
        }
        let pics = decode_ok(&sw);
        assert_eq!((pics.len(), all_sha(&pics).as_str()), (6, "d0d884316a744753b962983bce246765c69e9d08ba06b94a3135be3bb6cab0e6"));

        let mut mbuf = Vec::new();
        let filt = rewrite_obus(MSDO_10BIT, |e, out| match e.header.obu_type {
            O::Msdo => { write_obu(&mut mbuf, e.header, e.payload); out.extend(&mbuf); }
            O::LayerConfigurationRecord => write_obu(out, e.header, &patch_bits(e.payload, 46, 1, 0)),
            O::SequenceHeader => {
                write_obu(out, ObuHeader { obu_type: O::LayerConfigurationRecord, ..e.header }, &[0x24, 0, 0, 0x40]);
                write_obu(out, e.header, e.payload);
            }
            O::TemporalDelimiter => { write_obu(out, e.header, e.payload); out.extend(&mbuf); }
            _ => write_obu(out, e.header, e.payload),
        });
        for sel in [XSel::All, XSel::OutputMask((1 << 2) | (1 << 9))] {
            let pics = stream_decode(&filt, &Set::default().with_extended_layer_selection(sel)).unwrap();
            assert_eq!((pics.len(), all_sha(&pics).as_str()), (10, SHA_10B_ALL));
        }
    }

    fn negative_msdo_ops_lifecycle_ordering_doh_and_aggregate_limits() {
        for opts in [
            op_opts(op_g(0, 0)).with_extended_layer_selection(XSel::Target(xl(3))),
            op_opts(op_g(0, 0)).with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY),
            op_opts(op_l(3, 2, 0)).with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY),
        ] {
            assert!(matches!(report_with(1, 1, MSDO_OPS_RA, &opts), Err(E::InvalidOperatingPointSelection { .. })));
        }
        assert!(matches!(Decoder::new(op_set(op_g(0, 0)).with_extended_layer_selection(XSel::OutputMask(1 << 3))), Err(E::InvalidOperatingPointSelection { .. })));
        assert!(matches!(stream_decode(MSDO_OPS_RA, &op_set(op_g(0, 7))), Err(E::InvalidOperatingPointSelection { .. })));
        for op in [op_g(9, 0), op_g(0, 6), op_l(7, 2, 0)] { assert!(matches!(stream_decode(MSDO_OPS_RA, &op_set(op)), Err(E::MalformedSource { .. }))); }

        let tus = temporal_units(MSDO_8BIT);
        let diff = make_msdo_obu(1, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
        let (mut non_rap, mut non_clk) = (Vec::new(), Vec::new());
        for (ti, tu) in tus.iter().enumerate() {
            for e in parse_annex_b_obus(tu).unwrap() {
                write_obu(&mut non_rap, e.header, e.payload);
                if ti == 1 && e.header.obu_type == O::TemporalDelimiter { non_rap.extend_from_slice(&diff); }
                match (ti, e.header.obu_type) {
                    (2, O::Msdo) => non_clk.extend_from_slice(&diff),
                    (2, O::ClosedLoopKey) => write_obu(&mut non_clk, ObuHeader { obu_type: O::OpenLoopKey, ..e.header }, e.payload),
                    _ => write_obu(&mut non_clk, e.header, e.payload),
                }
            }
        }
        assert_eq!(malformed_issue(decode_default(&non_rap).unwrap_err()).spec_section(), Some("7.3.8.2"));
        assert_eq!(malformed_issue(decode_default(&non_clk).unwrap_err()).spec_section(), Some("7.3.2"));

        let dup = make_msdo_obu(0, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
        for (after, rule) in [(false, "unexpected_msdo_order"), (true, "unexpected_leading_obu_after_key")] {
            let bad = rewrite_obus(&tus[0], |e, out| {
                write_obu(out, e.header, e.payload);
                if (!after && e.header.obu_type == O::Msdo) || (after && e.header.obu_type == O::ClosedLoopKey && e.header.extended_layer_id == xl(7)) {
                    out.extend_from_slice(&dup);
                }
            });
            assert_rule(decode_default(&bad).unwrap_err(), rule);
        }

        let envs0 = parse_annex_b_obus(&tus[0]).unwrap();
        let mut reordered = Vec::new();
        for tgt in [GXL, xl(7), xl(3)] { for e in envs0.iter().filter(|e| e.header.extended_layer_id == tgt) { write_obu(&mut reordered, e.header, e.payload); } }
        assert_rule(decode_default(&reordered).unwrap_err(), "unexpected_xlayer_order");

        let bad_interop = rewrite_obus(MSDO_10BIT, |e, out| {
            if e.header.obu_type == O::LayerConfigurationRecord { write_obu(out, e.header, &patch_bits(e.payload, 68, 4, 1)); }
            else { write_obu(out, e.header, e.payload); }
        });
        assert_eq!(malformed_issue(decode_default(&bad_interop).unwrap_err()).spec_section(), Some("6.8.2"));

        for keep in [false, true] {
            let (mut bad, resume) = (tus[0].clone(), parse_annex_b_obus(&tus[2]).unwrap());
            let msdo = find_obu(&resume, O::Msdo, GXL);
            bad.extend(rewrite_obus(&tus[1], |e, out| {
                if e.header.extended_layer_id == GXL || e.header.extended_layer_id == xl(3) { write_obu(out, e.header, e.payload); }
                if keep && e.header.obu_type == O::TemporalDelimiter { write_obu(out, msdo.header, msdo.payload); }
            }));
            for e in resume.iter().filter(|e| e.header.extended_layer_id == xl(7)) {
                if e.header.obu_type == O::SequenceHeader { edit_seq(&mut bad, e, |sh| sh.general.seq_header_id = SequenceHeaderId::try_new(0).unwrap()); }
                else { write_obu(&mut bad, e.header, e.payload); }
            }
            let err = decode_default(&bad).unwrap_err();
            if keep { assert_eq!(malformed_issue(err).spec_section(), Some("7.3.7")); } else { assert_rule(err, "missing_random_access_frame"); }
        }

        let mut bad_ops = Vec::new();
        for e in parse_annex_b_obus(&temporal_units(MSDO_OPS_RA)[0]).unwrap() {
            if e.header.obu_type == O::OperatingPointSet && e.header.extended_layer_id == GXL && e.payload.len() > 2 {
                write_obu(&mut bad_ops, e.header, &e.payload[..2]);
                break;
            }
            write_obu(&mut bad_ops, e.header, e.payload);
        }
        let mut dec = Decoder::new(op_set(op_g(0, 0))).unwrap();
        assert_eq!(dec.send_data(&bad_ops, DataProps::default()).unwrap(), SendStatus::Accepted);
        assert!(matches!(drain_err(&mut dec).unwrap(), E::MalformedSource { .. }));
        dec.flush();
        let _ = stream_pictures(&mut dec, MSDO_OPS_RA).unwrap();

        for lim in [DecodeLimits::default().with_max_output_frames(LimT::Max(11)), DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(16_384))] {
            assert!(matches!(report_with(1, 2, MSDO_4STREAM, &Opt::new(lim)), Err(E::Limit { .. })));
        }
    }
}
