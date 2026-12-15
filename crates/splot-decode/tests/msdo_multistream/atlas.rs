// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegmentMode};
use splot_core::span::ByteOffset;
use splot_decode::ExternalAtlases;

macro_rules! ext_hls {
    ($n:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/needs-external-hls/",
            $n
        ))
    };
}
macro_rules! valid_vec {
    ($n:literal) => {
        include_bytes!(concat!("../../../../tests/conformance/vectors/valid/", $n))
    };
}

const COLLISION_8: &[u8] = ext_hls!("syn-atlas-global-local-id-scope-8bit.obu");
const COLLISION_10: &[u8] = ext_hls!("syn-atlas-global-local-id-scope-10bit.obu");
const LOCAL_ATLAS_8: &[u8] = ext_hls!("syn-atlas-local-8bit.annexb");

helpers! {
    fn parse_lcr(obu: &ObuEnvelope<'_>) -> LayerConfigurationRecord {
        let PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(rec)) = obu.payload_status().unwrap() else { unreachable!() };
        *rec
    }
    fn local_atlas_lcr_without_global_parent() -> (LcrId, Vec<u8>) {
        let obus = parse_annex_b_obus(COLLISION_8).unwrap();
        let obu = obus.iter().find(|o| o.header.obu_type == O::LayerConfigurationRecord && !o.header.extended_layer_id.is_global()).unwrap();
        let LayerConfigurationRecord::Local(local) = parse_lcr(obu) else { unreachable!() };
        let mut bytes = Vec::new();
        write_obu(&mut bytes, obu.header, &patch_bits(obu.payload, 0, 3, 0));
        (LcrId::from_bits(local.local_id), bytes)
    }
}

test_fns! {
    fn atlas_snapshots_modes_and_geometry_limits() {
        let t8 = include_str!("../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-8bit.tsv");
        let t10 = include_str!("../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-10bit.tsv");
        let cases = [
            (COLLISION_8, t8, SHA_8B_ALL, [(3, SHA_8B_X3), (7, SHA_8B_X7)]),
            (COLLISION_10, t10, "e694723a6dac2ca92ee9177905f00afa3d4656a5b6bd550f459696e42eb4d441", [
                (2, "a19c49839344102ea1dc266b86c2943e47ae2746145326bfa01f14f0819f507b"),
                (9, "366d1de38bc4faa23e6b65e81e9cd07ecfefd5f0c3ed163d459c4c561a2baac5"),
            ]),
        ];
        for (src, timeline, hash, per_s) in cases {
            for threads in [1usize, 3, 12] {
                let (pics, rep) = (stream_decode(src, &set_t(threads)).unwrap(), report_chunked(threads, 3, src, 7, &Opt::DEFAULT).unwrap());
                let (native, layers) = raw_all_and_by_xlayer(&pics);
                for (xl_id, exp) in per_s { assert_eq!(sha256_hex(&layers[&xl_id]), exp); }
                assert_eq!((sha256_hex(&native).as_str(), pics.len()), (hash, rep.frames.len()));
                let mut out = String::from("picture\txlayer\tglobal_offset\tglobal_mode\tglobal_segment\tglobal_index\tlocal_offset\n");
                for (pic, fr) in pics.iter().zip(&rep.frames) {
                    let assocs = pic.atlas_associations();
                    assert_eq!((assocs, pic.extended_layer_id()), (fr.atlas_associations.as_slice(), fr.extended_layer_id));
                    let glob = &assocs[0];
                    let lay = glob.layout.as_ref().unwrap();
                    assert!((glob.scope, glob.atlas_id) == (GXL, 5) && !lay.external);
                    let (id, idx) = (glob.segment_id.unwrap(), glob.segment_index().unwrap());
                    let loc_off = match &assocs[1..] {
                        [] => "-".to_owned(),
                        [loc] => {
                            let ll = loc.layout.as_ref().unwrap();
                            assert_eq!((loc.scope, loc.atlas_id, loc.segment_id, ll.atlas.mode, ll.atlas.label.segment_ids.as_slice()), (pic.extended_layer_id(), 5, Some(41), AtlasSegmentMode::Single, &[41][..]));
                            ll.offset.get().to_string()
                        }
                        rest => unreachable!("{rest:?}"),
                    };
                    let (oi, xl_id, lo, midc) = (fr.output_index, pic.extended_layer_id().get(), lay.offset.get(), lay.atlas.mode.idc());
                    writeln!(&mut out, "{oi}\t{xl_id}\t{lo}\t{midc}\t{id}\t{idx}\t{loc_off}").unwrap();
                }
                assert_eq!(out, timeline);
            }
        }

        let modes: [&[u8]; 5] = [valid_vec!("syn-atlas-mode-0.obu"), valid_vec!("syn-atlas-mode-1.obu"), valid_vec!("syn-atlas-mode-2.obu"), valid_vec!("syn-atlas-mode-3.obu"), valid_vec!("syn-atlas-mode-4.obu")];
        for (mode, stream) in modes.iter().enumerate() {
            let pics = decode_ok(stream);
            assert!(pics.len() == 2 && pics.iter().all(|p| p.atlas_associations()[0].layout.as_ref().unwrap().atlas.mode.idc() == mode as u32));
        }

        let vs = 1 << 28;
        let big3 = rewrite_obus(modes[3], |obu, out| {
            if obu.header.obu_type == O::AtlasSegment {
                let (total, mut rd) = (body_bit_len(obu.payload), BitReader::new(obu.payload, obu.offset));
                let (sid, mode_id) = (rd.read_bits(3).unwrap(), rd.read_uvlc().unwrap());
                let _ = (rd.read_uvlc().unwrap(), rd.read_uvlc().unwrap());
                let mut bw = Bw::new();
                bw.b(sid, 3).uv(mode_id).uv(vs).uv(vs);
                copy_tail_and_pad(&mut rd, &mut bw.0, total);
                write_obu(out, obu.header, &bw.0.into_bytes());
            } else { write_obu(out, obu.header, obu.payload); }
        });
        let lim = DecodeLimits::DEFAULT.with_max_frame_width(LimT::Max(80)).with_max_frame_height(LimT::Max(64));
        let rep = report_with(1, 1, &big3, &Opt::new(lim)).unwrap();
        assert_eq!(rep.frames.len(), 2);
        let AtlasModeInfo::Multistream(info) = &rep.frames[0].atlas_associations[0].layout.as_ref().unwrap().atlas.mode_info else { unreachable!() };
        assert_eq!((info.width, info.height), (vs, vs));
    }

    fn external_atlas_optional_global_required_local_and_label_lookup() {
        let (mut no_g, mut no_l, mut lcr_off) = (Vec::new(), Vec::new(), None);
        for obu in parse_annex_b_obus(COLLISION_8).unwrap() {
            let g = obu.header.extended_layer_id.is_global();
            if obu.header.obu_type != O::AtlasSegment || !g { write_obu(&mut no_g, obu.header, obu.payload); }
            if obu.header.obu_type != O::AtlasSegment || g {
                if obu.header.obu_type == O::LayerConfigurationRecord && !g { lcr_off.get_or_insert(no_l.len() as u64 + 1); }
                write_obu(&mut no_l, obu.header, obu.payload);
            }
        }
        let pics = decode_ok(&no_g);
        assert!(!pics.is_empty() && pics.iter().all(|p| { let g = &p.atlas_associations()[0]; g.scope.is_global() && g.atlas_id == 5 && g.layout.is_none() }));
        let iss = malformed_issue(report_with(1, 1, &no_l, &Opt::DEFAULT).unwrap_err());
        assert_eq!((iss.offset().map(ByteOffset::get), iss.spec_section()), (lcr_off, Some("7.3.8.4")));

        let side10 = ext_hls!("syn-atlas-local-10bit.annexb");
        for (bytes, off, side, x) in [(COLLISION_8, 1862, LOCAL_ATLAS_8, 3), (COLLISION_10, 5247, side10.as_slice(), 2)] {
            let rap = &bytes[off..];
            assert_eq!(malformed_issue(report_with(1, 1, rap, &Opt::DEFAULT).unwrap_err()).spec_section(), Some("7.3.8.4"));
            let mut ext = ExternalAtlases::default();
            ext.insert(side, ByteOffset::new(900)).unwrap();
            ext.insert(side, ByteOffset::new(1000)).unwrap();
            assert!(ext.insert(side, ByteOffset::new(u64::MAX)).is_err() && ext.insert(&[side, side].concat(), ByteOffset::new(2000)).is_err());
            let exp = context(1, 1).with_external_atlases(ext.clone()).decode_frame_report_bytes(rap, Opt::DEFAULT, common::picture_digest).unwrap();
            let mut dec = Decoder::new_with_external_atlases(Set::default(), ext).unwrap();
            let prev = stream_pictures(&mut dec, rap).unwrap();
            assert!(prev.iter().zip(&exp.frames).all(|(p, f)| p.atlas_associations() == f.atlas_associations));
            let no_repl = rewrite_obus(rap, |obu, out| {
                if obu.header.obu_type != O::AtlasSegment || obu.header.extended_layer_id.is_global() { write_obu(out, obu.header, obu.payload); }
            });
            dec.flush();
            let sub = stream_pictures(&mut dec, &no_repl).unwrap();
            let loc_lay = |ps: &[Picture]| ps.iter().find(|p| p.extended_layer_id() == xl(x)).unwrap().atlas_associations().iter().find(|a| a.scope == xl(x)).unwrap().layout.clone().unwrap();
            let second = loc_lay(&sub);
            assert!(!loc_lay(&prev).external && second.external && second.offset.get() == 1001 && prev.len() == sub.len());
            assert_eq!(raw_all_and_by_xlayer(&prev), raw_all_and_by_xlayer(&sub));
        }

        let changed = rewrite_obus(COLLISION_8, |obu, out| {
            if obu.offset.get() == 37 {
                let PayloadStatus::Parsed(ParsedObu::AtlasSegment(lay)) = obu.payload_status().unwrap() else { unreachable!() };
                let end = body_bit_len(obu.payload) - usize::from(obu.header.obu_type.is_extensible_obu());
                write_obu(out, obu.header, &patch_bits(obu.payload, end - (lay.label.segment_ids.len() - 1) * 8, 8, 41));
            } else { write_obu(out, obu.header, obu.payload); }
        });
        assert_eq!(report_with(1, 1, &changed, &Opt::DEFAULT.with_extended_layer_selection(XSel::OutputMask(1 << 3))).unwrap().frames[0].atlas_associations[0].segment_index(), Some(1));
        let iss = malformed_issue(report_with(1, 1, &changed, &Opt::DEFAULT).unwrap_err());
        assert!((iss.spec_section(), iss.offset().map(ByteOffset::get)) == (Some("6.9.2"), Some(37)) && iss.message().contains("77"));
    }

    fn local_atlas_precedence_and_lcr_shadowing_across_boundaries() {
        let ((id, local_lcr), units) = (local_atlas_lcr_without_global_parent(), temporal_units(MSDO_OPS_RA));
        for (retire, use_ext) in [(false, false), (true, false), (true, true)] {
            let mut bytes = if retire { units[..2].concat() } else { Vec::new() };
            let (mut ext, mut a_off) = (ExternalAtlases::default(), None);
            if use_ext { ext.insert(LOCAL_ATLAS_8, ByteOffset::new(900)).unwrap(); a_off = Some(901); }
            for (tu, unit) in units.iter().enumerate().skip(2) {
                for obu in parse_annex_b_obus(unit).unwrap() {
                    if retire && obu.header.obu_type == O::Msdo {
                        let mut m = parse_msdo(&obu);
                        m.multistream_level_idx += 1;
                        write_msdo_obu(&mut bytes, obu.header, &m);
                        continue;
                    }
                    if obu.header.extended_layer_id == xl(3) {
                        if tu == 2 && !use_ext && obu.header.obu_type == O::SequenceHeader { a_off = Some(bytes.len() as u64 + 1); bytes.extend_from_slice(LOCAL_ATLAS_8); }
                        if tu == 4 && obu.header.obu_type == O::OperatingPointSet { bytes.extend_from_slice(&local_lcr); }
                        if tu == 4 && obu.header.obu_type == O::SequenceHeader { edit_seq(&mut bytes, &obu, |s| s.general.seq_lcr_id = id); continue; }
                    }
                    write_obu(&mut bytes, obu.header, obu.payload);
                }
            }
            let mut dec = Decoder::new_with_external_atlases(Set::default(), ext.clone()).unwrap();
            let pics = stream_pictures(&mut dec, &bytes).unwrap();
            let native = if retire { "0b301c2b9c4a946cd3d2516c703433b07d33da0d51345d4f0fa1306935fc990d" } else { "41f6c331f13e350167753d725765da86e88b6ac093db9038fc44a5864b82c3a1" };
            assert_eq!(all_sha(&pics), native);
            let (active, prior): (Vec<_>, usize) = (pics.iter().filter(|p| p.extended_layer_id() == xl(3)).collect(), if retire { 2 } else { 0 });
            assert!(active.len() == prior + 2 && active[..prior].iter().all(|p| p.atlas_associations().is_empty()));
            let rep = context(3, 2).with_external_atlases(ext).decode_frame_report_bytes(&bytes, Opt::DEFAULT, common::picture_digest).unwrap();
            assert!(rep.frames.len() == pics.len() && rep.frames.iter().zip(&pics).all(|(fr, pic)| fr.atlas_associations == pic.atlas_associations()));
            for pic in &active[prior..] {
                let [loc] = pic.atlas_associations() else { unreachable!() };
                let lay = loc.layout.as_ref().unwrap();
                assert_eq!((loc.segment_id, lay.external, Some(lay.offset.get())), (Some(41), use_ext, a_off));
            }
        }

        let collision = parse_annex_b_obus(COLLISION_8).unwrap();
        let global = find_obu(&collision, O::LayerConfigurationRecord, GXL);
        for inc in [true, false] {
            let (mut stream, mut seq_off) = (Vec::new(), None);
            for (tu, unit) in units.iter().enumerate().take(5).skip(2) {
                for obu in parse_annex_b_obus(unit).unwrap() {
                    let (ty, x3) = (obu.header.obu_type, obu.header.extended_layer_id == xl(3));
                    if tu == 4 {
                        if ty == O::TemporalDelimiter { write_obu(&mut stream, obu.header, obu.payload); write_obu(&mut stream, global.header, global.payload); }
                        else if x3 && ty == O::SequenceHeader { seq_off = Some(stream.len() as u64 + 1); edit_seq(&mut stream, &obu, |s| s.general.seq_lcr_id = id); }
                        else if x3 && ty == O::ClosedLoopKey { write_obu(&mut stream, obu.header, obu.payload); }
                        continue;
                    }
                    if tu == 2 && x3 && ty == O::SequenceHeader { stream.extend_from_slice(LOCAL_ATLAS_8); if inc { stream.extend_from_slice(&local_lcr); } }
                    write_obu(&mut stream, obu.header, obu.payload);
                }
            }
            let (st, bt) = (decode_default(&stream), report_with(3, 2, &stream, &Opt::DEFAULT));
            if inc {
                let pics = st.unwrap();
                assert_eq!(all_sha(&pics), "51e56b0ab0ec25c38846b7d054b2cf9de179f96b6d56555cfe4e36c544913d9b");
                let last = pics.last().unwrap();
                let [a] = last.atlas_associations() else { unreachable!() };
                assert_eq!((last.extended_layer_id(), a.scope, a.segment_id), (xl(3), xl(3), Some(41)));
                assert_eq!(last.atlas_associations(), bt.unwrap().frames.last().unwrap().atlas_associations);
            } else {
                for err in [st.unwrap_err(), bt.unwrap_err()] {
                    let iss = malformed_issue(err);
                    assert_eq!((iss.spec_section(), iss.offset().map(ByteOffset::get)), (Some("7.3.2"), seq_off));
                }
            }
        }
    }

    fn sequence_lcr_binding_invalid_local_id_and_derived_sef_atlas() {
        let obus = parse_annex_b_obus(COLLISION_8).unwrap();
        for resend in [false, true] {
            let (mut bytes, mut tu, mut glcr, mut gatl, mut llcr, mut latl) = (Vec::new(), 0, Vec::new(), Vec::new(), 0, 0);
            for obu in &obus {
                let (ty, layer) = (obu.header.obu_type, obu.header.extended_layer_id);
                tu += usize::from(ty == O::TemporalDelimiter);
                if tu == 3 && layer == xl(3) && ty == O::SequenceHeader && !resend { continue; }
                let off = bytes.len() as u64 + 1;
                match (ty, layer.is_global()) {
                    (O::LayerConfigurationRecord, true) => glcr.push(off), (O::AtlasSegment, true) => gatl.push(off),
                    (O::LayerConfigurationRecord, false) => llcr = off, (O::AtlasSegment, false) => latl = off,
                    _ => {}
                }
                write_obu(&mut bytes, obu.header, obu.payload);
            }
            let (pics, rep) = (decode_ok(&bytes), report_chunked(2, 2, &bytes, 3, &Opt::DEFAULT).unwrap());
            assert_eq!((all_sha(&pics).as_str(), pics.len(), rep.frames.len()), (SHA_8B_ALL, 8, 8));
            for (i, (pic, fr)) in pics.iter().zip(&rep.frames).enumerate() {
                let (sec, x3) = (i >= 4, pic.extended_layer_id() == xl(3));
                let (ascs, loc) = (pic.atlas_associations(), x3 && sec && resend);
                assert_eq!((fr.atlas_associations.as_slice(), ascs.len()), (ascs, 1 + usize::from(loc)));
                assert!(ascs[0].scope.is_global() && ascs[0].lcr_offset.unwrap().get() == glcr[usize::from(sec && (!x3 || resend))] && ascs[0].layout.as_ref().unwrap().offset.get() == gatl[usize::from(sec)]);
                if loc { assert_eq!((ascs[1].scope, ascs[1].lcr_offset.unwrap().get(), ascs[1].layout.as_ref().unwrap().offset.get()), (xl(3), llcr, latl)); }
            }
        }

        let mut inv_off = None;
        let bad_loc = rewrite_obus(COLLISION_8, |obu, out| {
            if inv_off.is_none() && obu.header.obu_type == O::LayerConfigurationRecord && !obu.header.extended_layer_id.is_global() {
                inv_off = Some(obu.offset);
                write_obu(out, obu.header, &patch_bits(obu.payload, 3, 3, 0));
            } else { write_obu(out, obu.header, obu.payload); }
        });
        for err in [decode_default(&bad_loc).unwrap_err(), report_chunked(2, 2, &bad_loc, 3, &Opt::DEFAULT).unwrap_err()] {
            let iss = malformed_issue(err);
            assert_eq!((iss.kind(), iss.spec_section(), iss.offset()), (IssueK::ObuPayloadParseError, Some("6.8.3"), inv_off));
        }

        let mode0 = parse_annex_b_obus(valid_vec!("syn-atlas-mode-0.obu")).unwrap();
        let atlas = mode0.iter().find(|o| o.header.obu_type == O::AtlasSegment).unwrap();
        let donor = find_obu(&obus, O::LayerConfigurationRecord, GXL);
        let LayerConfigurationRecord::Global(gl) = parse_lcr(donor) else { unreachable!() };
        let mut bw = Bw::new();
        bw.u(gl.global_config_record_id, 3).b(1, 31).f(gl.aggregate_info_present).f(gl.seq_ptl_info_present).f(gl.global_payload_present).f(gl.dependent_xlayers_flag).f(gl.global_atlas_id_present);
        bw.u(gl.global_purpose_id, 7).f(gl.doh_constraint_flag).f(gl.enforce_tile_alignment_flag).bits(&[(gl.global_atlas_id.unwrap_or(gl.reserved_zero_3bits), 3), (gl.reserved_zero_5bits, 5)]);
        if let Some(agg) = &gl.aggregate_info { bw.bits(&[(agg.config_idc, 6), (agg.aggregate_level_idx, 5)]).f(agg.max_tier_flag).u(agg.max_interop, 4); }
        if gl.seq_ptl_info_present {
            let ptl = &gl.seq_ptl_infos[0];
            bw.bits(&[(ptl.seq_profile_idc.get(), 5), (ptl.max_level_idx, 5)]).f(ptl.tier_flag).bits(&[(ptl.max_mlayer_count, 3), (ptl.reserved_2bits, 2)]);
        }
        let xi = &gl.payloads[0].xlayer_info;
        let base = xi.embedded_layer_info.as_ref().unwrap().layers[0];
        let mut enh = base;
        (enh.mlayer_index, enh.atlas_segment_id, enh.dependent_layer_map) = (1, Some(77), Some(1));
        let mut body = Bw::new();
        body.f(xi.rep_info.is_some()).f(xi.purpose_id.is_some()).f(xi.color_info.is_some()).f(true);
        if let Some(rep) = &xi.rep_info {
            body.uv(rep.max_pic_width).uv(rep.max_pic_height).f(rep.format_info.is_some()).f(rep.cropping_window.is_some());
            if let Some(fmt) = rep.format_info { body.uv(fmt.bit_depth_idc).uv(fmt.chroma_format_idc); }
            if let Some(crop) = rep.cropping_window { body.uv(crop.left).uv(crop.right).uv(crop.top).uv(crop.bottom); }
        }
        if let Some(pid) = xi.purpose_id { body.u(pid, 7); }
        if let Some(col) = &xi.color_info {
            body.0.write_rg(col.color_description_idc, 2).unwrap();
            if let Some((pr, tr, mx)) = col.primaries { body.bits(&[(pr, 8), (tr, 8), (mx, 8)]); }
            body.f(col.full_range_flag);
        }
        body.0.align_to_byte();
        body.u(3, 8);
        for (idx, lay) in [(0u8, base), (1u8, enh)] {
            body.u(3, 4);
            if gl.global_atlas_id_present { body.bits(&[(lay.atlas_segment_id.unwrap(), 8), (lay.priority_order.unwrap(), 8), (lay.rendering_method.unwrap(), 8)]); }
            body.u(lay.layer_type, 8);
            if let Some(aux) = lay.auxiliary_type { body.u(aux, 8); }
            body.u(lay.view_type, 8);
            if let Some(vid) = lay.view_id { body.u(vid, 8); }
            if idx > 0 { body.b(lay.dependent_layer_map.unwrap(), u32::from(idx)); }
            body.f(lay.same_sh_max_resolution_flag);
            if let (Some(mw), Some(mh)) = (lay.max_expected_width, lay.max_expected_height) { body.uv(mw).uv(mh); }
            body.0.align_to_byte();
        }
        let body_bytes = body.0.into_bytes();
        bw.0.write_leb128(body_bytes.len() as u32).unwrap();
        bw.0.write_le(&body_bytes).unwrap();
        if donor.header.obu_type.is_extensible_obu() { bw.u(0, 1); }
        let mut prefix = Vec::new();
        write_obu(&mut prefix, donor.header, &bw.finish());
        write_obu(&mut prefix, atlas.header, atlas.payload);
        let stream = rewrite_obus(valid_vec!("syn-mlayer2-derived-sef-8bit.obu"), |obu, out| {
            if obu.header.obu_type == O::LayerConfigurationRecord { out.extend_from_slice(&prefix); } else { write_obu(out, obu.header, obu.payload); }
        });
        let pics = decode_ok(&stream);
        assert_eq!((pics.len(), all_sha(&pics).as_str()), (4, "bca7d45ad940d920c77414eea6516e243bd0ea98d58441a6de270fa1fb231033"));
        for (pic, (ml, lbl)) in pics.iter().zip([(0, 41), (1, 77), (0, 41), (0, 41)]) {
            let [asc] = pic.atlas_associations() else { unreachable!() };
            assert_eq!((pic.embedded_layer_id().get(), pic.temporal_layer_id().get(), asc.segment_id, asc.segment_index()), (ml, 0, Some(lbl), Some(usize::from(ml))));
        }
    }
}
