// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegmentMode};
use splot_core::span::ByteOffset;
use splot_decode::ExternalAtlases;

macro_rules! ext_hls {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/needs-external-hls/",
            $name
        ))
    };
}

macro_rules! valid_vec {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/valid/",
            $name
        ))
    };
}

const COLLISION_8: &[u8] = ext_hls!("syn-atlas-global-local-id-scope-8bit.obu");
const COLLISION_10: &[u8] = ext_hls!("syn-atlas-global-local-id-scope-10bit.obu");
const LOCAL_ATLAS_8: &[u8] = ext_hls!("syn-atlas-local-8bit.annexb");

fn local_atlas_lcr_without_global_parent() -> (LcrId, Vec<u8>) {
    let obus = parse_annex_b_obus(COLLISION_8).unwrap();
    let obu = obus
        .iter()
        .find(|o| {
            o.header.obu_type == ObuType::LayerConfigurationRecord
                && !o.header.extended_layer_id.is_global()
        })
        .unwrap();
    let (mut id, mut bytes) = (LcrId::from_bits(0), Vec::new());
    edit_lcr(&mut bytes, obu, |rec| {
        let LayerConfigurationRecord::Local(local) = rec else {
            unreachable!();
        };
        local.global_id = 0;
        id = LcrId::from_bits(local.local_id);
    });
    (id, bytes)
}

#[test]
fn atlas_snapshots_modes_and_geometry_limits() {
    let timeline8 = include_str!(
        "../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-8bit.tsv"
    );
    let timeline10 = include_str!(
        "../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-10bit.tsv"
    );
    for (source, timeline, hash, per_stream) in [
        (
            COLLISION_8,
            timeline8,
            SHA_MSDO_8BIT_ALL,
            [(3, SHA_MSDO_8BIT_X3), (7, SHA_MSDO_8BIT_X7)],
        ),
        (
            COLLISION_10,
            timeline10,
            "e694723a6dac2ca92ee9177905f00afa3d4656a5b6bd550f459696e42eb4d441",
            [
                (
                    2,
                    "a19c49839344102ea1dc266b86c2943e47ae2746145326bfa01f14f0819f507b",
                ),
                (
                    9,
                    "366d1de38bc4faa23e6b65e81e9cd07ecfefd5f0c3ed163d459c4c561a2baac5",
                ),
            ],
        ),
    ] {
        for threads in [1usize, 3, 12] {
            let pics = stream_decode(
                source,
                &DecoderSettings::default().with_threads(ThreadCount::from(threads)),
            )
            .unwrap();
            let report = report_chunked(threads, 3, source, 7, DecodeOptions::DEFAULT).unwrap();
            let (native, layers) = raw_all_and_by_xlayer(&pics);
            for (xlayer, expected) in per_stream {
                assert_eq!(sha256_hex(&layers[&xlayer]), expected);
            }
            assert_eq!(
                (sha256_hex(&native).as_str(), pics.len()),
                (hash, report.frames.len())
            );
            let mut actual = String::from(
                "picture\txlayer\tglobal_offset\tglobal_mode\tglobal_segment\tglobal_index\tlocal_offset\n",
            );
            for (pic, frame) in pics.iter().zip(&report.frames) {
                let assocs = pic.atlas_associations();
                assert_eq!(
                    (assocs, pic.extended_layer_id()),
                    (frame.atlas_associations.as_slice(), frame.extended_layer_id)
                );
                let global = &assocs[0];
                assert_eq!((global.scope, global.atlas_id), (GLOBAL_XLAYER_ID, 5));
                let layout = global.layout.as_ref().unwrap();
                assert!(!layout.external);
                let (id, index) = (global.segment_id.unwrap(), global.segment_index().unwrap());
                let local_offset = match &assocs[1..] {
                    [] => "-".to_owned(),
                    [local] => {
                        assert_eq!(
                            (local.scope, local.atlas_id, local.segment_id),
                            (pic.extended_layer_id(), 5, Some(41))
                        );
                        let loc = local.layout.as_ref().unwrap();
                        assert_eq!(
                            (loc.atlas.mode, loc.atlas.label.segment_ids.as_slice()),
                            (AtlasSegmentMode::Single, &[41][..])
                        );
                        loc.offset.get().to_string()
                    }
                    rest => panic!("unexpected associations {rest:?}"),
                };
                writeln!(
                    &mut actual,
                    "{}\t{}\t{}\t{}\t{id}\t{index}\t{local_offset}",
                    frame.output_index,
                    pic.extended_layer_id().get(),
                    layout.offset.get(),
                    layout.atlas.mode.idc()
                )
                .unwrap();
            }
            assert_eq!(actual, timeline);
        }
    }

    let modes: [&[u8]; 5] = [
        valid_vec!("syn-atlas-mode-0.obu"),
        valid_vec!("syn-atlas-mode-1.obu"),
        valid_vec!("syn-atlas-mode-2.obu"),
        valid_vec!("syn-atlas-mode-3.obu"),
        valid_vec!("syn-atlas-mode-4.obu"),
    ];
    for (mode, stream) in modes.iter().enumerate() {
        let pics = decode_ok(stream);
        assert_eq!(pics.len(), 2);
        assert!(pics.iter().all(|p| {
            p.atlas_associations()[0]
                .layout
                .as_ref()
                .unwrap()
                .atlas
                .mode
                .idc()
                == mode as u32
        }));
    }

    let virtual_size = 1 << 28;
    let big_mode3 = rewrite_obus(modes[3], |obu, out| {
        if obu.header.obu_type == ObuType::AtlasSegment {
            edit_atlas(out, obu, |layout| {
                let AtlasModeInfo::Multistream(info) = &mut layout.mode_info else {
                    panic!("expected mode 3");
                };
                (info.width, info.height) = (virtual_size, virtual_size);
            });
        } else {
            write_obu(out, obu.header, obu.payload);
        }
    });
    let limits = DecodeLimits::DEFAULT
        .with_max_frame_width(DecodeLimitThreshold::Max(80))
        .with_max_frame_height(DecodeLimitThreshold::Max(64));
    let report = report_with(1, 1, &big_mode3, DecodeOptions::new(limits)).unwrap();
    assert_eq!(report.frames.len(), 2);
    let AtlasModeInfo::Multistream(info) = &report.frames[0].atlas_associations[0]
        .layout
        .as_ref()
        .unwrap()
        .atlas
        .mode_info
    else {
        panic!("expected mode 3");
    };
    assert_eq!((info.width, info.height), (virtual_size, virtual_size));
}

#[test]
fn external_atlas_optional_global_required_local_and_label_lookup() {
    let (mut no_global, mut no_local, mut first_local_lcr) = (Vec::new(), Vec::new(), None);
    for obu in parse_annex_b_obus(COLLISION_8).unwrap() {
        let global = obu.header.extended_layer_id.is_global();
        if obu.header.obu_type != ObuType::AtlasSegment || !global {
            write_obu(&mut no_global, obu.header, obu.payload);
        }
        if obu.header.obu_type != ObuType::AtlasSegment || global {
            if obu.header.obu_type == ObuType::LayerConfigurationRecord && !global {
                first_local_lcr.get_or_insert(no_local.len() as u64 + 1);
            }
            write_obu(&mut no_local, obu.header, obu.payload);
        }
    }
    let pics = decode_ok(&no_global);
    assert!(!pics.is_empty());
    assert!(pics.iter().all(|p| {
        let g = &p.atlas_associations()[0];
        g.scope.is_global() && g.atlas_id == 5 && g.layout.is_none()
    }));
    let issue = malformed_issue(report_with(1, 1, &no_local, DecodeOptions::DEFAULT).unwrap_err());
    assert_eq!(
        (issue.offset().map(ByteOffset::get), issue.spec_section()),
        (first_local_lcr, Some("7.3.8.4"))
    );

    let side10 = ext_hls!("syn-atlas-local-10bit.annexb");
    for (bytes, offset, sidecar, xlayer) in [
        (COLLISION_8, 1862, LOCAL_ATLAS_8, 3),
        (COLLISION_10, 5247, side10.as_slice(), 2),
    ] {
        let rap = &bytes[offset..];
        assert_eq!(
            malformed_issue(report_with(1, 1, rap, DecodeOptions::DEFAULT).unwrap_err())
                .spec_section(),
            Some("7.3.8.4")
        );
        let mut external = ExternalAtlases::default();
        external.insert(sidecar, ByteOffset::new(900)).unwrap();
        external.insert(sidecar, ByteOffset::new(1000)).unwrap();
        assert!(external.insert(sidecar, ByteOffset::new(u64::MAX)).is_err());
        assert!(
            external
                .insert(&[sidecar, sidecar].concat(), ByteOffset::new(2000))
                .is_err()
        );
        let expected = context(1, 1)
            .with_external_atlases(external.clone())
            .decode_frame_report_bytes(rap, DecodeOptions::DEFAULT, common::picture_digest)
            .unwrap();
        let mut dec =
            Decoder::new_with_external_atlases(DecoderSettings::default(), external).unwrap();
        let previous = stream_pictures(&mut dec, rap).unwrap();
        for (pic, frame) in previous.iter().zip(&expected.frames) {
            assert_eq!(pic.atlas_associations(), frame.atlas_associations);
        }
        let no_repl = rewrite_obus(rap, |obu, out| {
            if obu.header.obu_type != ObuType::AtlasSegment
                || obu.header.extended_layer_id.is_global()
            {
                write_obu(out, obu.header, obu.payload);
            }
        });
        dec.flush();
        let subsequent = stream_pictures(&mut dec, &no_repl).unwrap();
        let local_layout = |pics: &[Picture]| {
            pics.iter()
                .find(|p| p.extended_layer_id() == xl(xlayer))
                .unwrap()
                .atlas_associations()
                .iter()
                .find(|a| a.scope == xl(xlayer))
                .unwrap()
                .layout
                .clone()
                .unwrap()
        };
        assert!(!local_layout(&previous).external);
        let second = local_layout(&subsequent);
        assert!(second.external && second.offset.get() == 1001);
        assert_eq!(previous.len(), subsequent.len());
        assert_eq!(
            raw_all_and_by_xlayer(&previous),
            raw_all_and_by_xlayer(&subsequent)
        );
    }

    let changed = rewrite_obus(COLLISION_8, |obu, out| {
        if obu.offset.get() == 37 {
            edit_atlas(out, obu, |layout| layout.label.segment_ids[1] = 41);
        } else {
            write_obu(out, obu.header, obu.payload);
        }
    });
    let first = report_with(
        1,
        1,
        &changed,
        DecodeOptions::DEFAULT
            .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << 3)),
    )
    .unwrap();
    assert_eq!(
        first.frames[0].atlas_associations[0].segment_index(),
        Some(1)
    );
    let issue = malformed_issue(report_with(1, 1, &changed, DecodeOptions::DEFAULT).unwrap_err());
    assert_eq!(
        (issue.spec_section(), issue.offset().map(ByteOffset::get)),
        (Some("6.9.2"), Some(37))
    );
    assert!(issue.message().contains("77"));
}

#[test]
fn local_atlas_precedence_and_lcr_shadowing_across_boundaries() {
    let (id, local_lcr) = local_atlas_lcr_without_global_parent();
    let units = temporal_units(MSDO_OPS_RA);
    for (retire_rap, use_external) in [(false, false), (true, false), (true, true)] {
        let mut bytes = if retire_rap {
            units[..2].concat()
        } else {
            Vec::new()
        };
        let mut external = ExternalAtlases::default();
        let mut atlas_offset = None;
        if use_external {
            external
                .insert(LOCAL_ATLAS_8, ByteOffset::new(900))
                .unwrap();
            atlas_offset = Some(901);
        }
        for (tu, unit) in units.iter().enumerate().skip(2) {
            for obu in parse_annex_b_obus(unit).unwrap() {
                if retire_rap && obu.header.obu_type == ObuType::Msdo {
                    let PayloadStatus::Parsed(ParsedObu::Msdo(mut msdo)) =
                        obu.payload_status().unwrap()
                    else {
                        panic!("expected MSDO");
                    };
                    msdo.multistream_level_idx += 1;
                    write_parsed(&mut bytes, obu.header, &ParsedObu::Msdo(msdo));
                    continue;
                }
                if obu.header.extended_layer_id == xl(3) {
                    if tu == 2 && !use_external && obu.header.obu_type == ObuType::SequenceHeader {
                        atlas_offset = Some(bytes.len() as u64 + 1);
                        bytes.extend_from_slice(LOCAL_ATLAS_8);
                    }
                    if tu == 4 && obu.header.obu_type == ObuType::OperatingPointSet {
                        bytes.extend_from_slice(&local_lcr);
                    }
                    if tu == 4 && obu.header.obu_type == ObuType::SequenceHeader {
                        edit_seq(&mut bytes, &obu, |seq| seq.general.seq_lcr_id = id);
                        continue;
                    }
                }
                write_obu(&mut bytes, obu.header, obu.payload);
            }
        }
        let mut dec =
            Decoder::new_with_external_atlases(DecoderSettings::default(), external.clone())
                .unwrap();
        let pics = stream_pictures(&mut dec, &bytes).unwrap();
        let native = if retire_rap {
            "0b301c2b9c4a946cd3d2516c703433b07d33da0d51345d4f0fa1306935fc990d"
        } else {
            "41f6c331f13e350167753d725765da86e88b6ac093db9038fc44a5864b82c3a1"
        };
        assert_eq!(all_sha(&pics), native);
        let active: Vec<_> = pics
            .iter()
            .filter(|p| p.extended_layer_id() == xl(3))
            .collect();
        let prior = if retire_rap { 2 } else { 0 };
        assert_eq!(active.len(), prior + 2);
        assert!(
            active[..prior]
                .iter()
                .all(|p| p.atlas_associations().is_empty())
        );
        let report = context(3, 2)
            .with_external_atlases(external)
            .decode_frame_report_bytes(&bytes, DecodeOptions::DEFAULT, common::picture_digest)
            .unwrap();
        assert_eq!(report.frames.len(), pics.len());
        for (frame, pic) in report.frames.iter().zip(&pics) {
            assert_eq!(frame.atlas_associations, pic.atlas_associations());
        }
        for pic in &active[prior..] {
            let [local] = pic.atlas_associations() else {
                panic!("expected only the local atlas");
            };
            assert_eq!(
                (
                    local.segment_id,
                    local.layout.as_ref().unwrap().external,
                    local.layout.as_ref().map(|l| l.offset.get()),
                ),
                (Some(41), use_external, atlas_offset)
            );
        }
    }

    let collision = parse_annex_b_obus(COLLISION_8).unwrap();
    let global = find_obu(
        &collision,
        ObuType::LayerConfigurationRecord,
        GLOBAL_XLAYER_ID,
    );
    for include_local in [true, false] {
        let (mut stream, mut seq_offset) = (Vec::new(), None);
        for (tu, unit) in units.iter().enumerate().take(5).skip(2) {
            for obu in parse_annex_b_obus(unit).unwrap() {
                let (kind, x3) = (obu.header.obu_type, obu.header.extended_layer_id == xl(3));
                if tu == 4 {
                    if kind == ObuType::TemporalDelimiter {
                        write_obu(&mut stream, obu.header, obu.payload);
                        write_obu(&mut stream, global.header, global.payload);
                    } else if x3 && kind == ObuType::SequenceHeader {
                        seq_offset = Some(stream.len() as u64 + 1);
                        edit_seq(&mut stream, &obu, |seq| seq.general.seq_lcr_id = id);
                    } else if x3 && kind == ObuType::ClosedLoopKey {
                        write_obu(&mut stream, obu.header, obu.payload);
                    }
                    continue;
                }
                if tu == 2 && x3 && kind == ObuType::SequenceHeader {
                    stream.extend_from_slice(LOCAL_ATLAS_8);
                    if include_local {
                        stream.extend_from_slice(&local_lcr);
                    }
                }
                write_obu(&mut stream, obu.header, obu.payload);
            }
        }
        let streaming = decode_default(&stream);
        let batch = report_with(3, 2, &stream, DecodeOptions::DEFAULT);
        if include_local {
            let pics = streaming.unwrap();
            assert_eq!(
                all_sha(&pics),
                "51e56b0ab0ec25c38846b7d054b2cf9de179f96b6d56555cfe4e36c544913d9b"
            );
            let last = pics.last().unwrap();
            assert_eq!(last.extended_layer_id(), xl(3));
            let [assoc] = last.atlas_associations() else {
                panic!("expected a local atlas");
            };
            assert_eq!((assoc.scope, assoc.segment_id), (xl(3), Some(41)));
            assert_eq!(
                last.atlas_associations(),
                batch.unwrap().frames.last().unwrap().atlas_associations
            );
        } else {
            for err in [streaming.unwrap_err(), batch.unwrap_err()] {
                let issue = malformed_issue(err);
                assert_eq!(
                    (issue.spec_section(), issue.offset().map(ByteOffset::get)),
                    (Some("7.3.2"), seq_offset)
                );
            }
        }
    }
}

#[test]
fn sequence_lcr_binding_invalid_local_id_and_derived_sef_atlas() {
    let obus = parse_annex_b_obus(COLLISION_8).unwrap();
    for resend_header in [false, true] {
        let (mut bytes, mut tu) = (Vec::new(), 0);
        let (mut global_lcr, mut global_atlas, mut local_lcr, mut local_atlas) =
            (Vec::new(), Vec::new(), 0, 0);
        for obu in &obus {
            let (kind, layer) = (obu.header.obu_type, obu.header.extended_layer_id);
            if kind == ObuType::TemporalDelimiter {
                tu += 1;
            }
            if tu == 3 && layer == xl(3) && kind == ObuType::SequenceHeader && !resend_header {
                continue;
            }
            let offset = bytes.len() as u64 + 1;
            match (kind, layer.is_global()) {
                (ObuType::LayerConfigurationRecord, true) => global_lcr.push(offset),
                (ObuType::AtlasSegment, true) => global_atlas.push(offset),
                (ObuType::LayerConfigurationRecord, false) => local_lcr = offset,
                (ObuType::AtlasSegment, false) => local_atlas = offset,
                _ => {}
            }
            write_obu(&mut bytes, obu.header, obu.payload);
        }
        let pics = decode_ok(&bytes);
        let report = report_chunked(2, 2, &bytes, 3, DecodeOptions::DEFAULT).unwrap();
        assert_eq!(
            (all_sha(&pics).as_str(), pics.len(), report.frames.len()),
            (SHA_MSDO_8BIT_ALL, 8, 8)
        );
        for (idx, (pic, frame)) in pics.iter().zip(&report.frames).enumerate() {
            let (second, x3) = (idx >= 4, pic.extended_layer_id() == xl(3));
            let assocs = pic.atlas_associations();
            assert_eq!(frame.atlas_associations, assocs);
            let expect_local = x3 && second && resend_header;
            assert_eq!(assocs.len(), 1 + usize::from(expect_local));
            assert!(assocs[0].scope.is_global());
            let rebind = second && (!x3 || resend_header);
            assert_eq!(
                assocs[0].lcr_offset.unwrap().get(),
                global_lcr[usize::from(rebind)]
            );
            assert_eq!(
                assocs[0].layout.as_ref().unwrap().offset.get(),
                global_atlas[usize::from(second)]
            );
            if expect_local {
                assert_eq!(
                    (
                        assocs[1].scope,
                        assocs[1].lcr_offset.unwrap().get(),
                        assocs[1].layout.as_ref().unwrap().offset.get(),
                    ),
                    (xl(3), local_lcr, local_atlas)
                );
            }
        }
    }

    let mut invalid_offset = None;
    let bad_local = rewrite_obus(COLLISION_8, |obu, out| {
        if invalid_offset.is_none()
            && obu.header.obu_type == ObuType::LayerConfigurationRecord
            && !obu.header.extended_layer_id.is_global()
        {
            invalid_offset = Some(obu.offset);
            edit_lcr(out, obu, |rec| {
                let LayerConfigurationRecord::Local(local) = rec else {
                    panic!("expected local LCR");
                };
                local.local_id = 0;
            });
        } else {
            write_obu(out, obu.header, obu.payload);
        }
    });
    for error in [
        decode_default(&bad_local).unwrap_err(),
        report_chunked(2, 2, &bad_local, 3, DecodeOptions::DEFAULT).unwrap_err(),
    ] {
        let issue = malformed_issue(error);
        assert_eq!(
            (issue.kind(), issue.spec_section(), issue.offset()),
            (
                DecodeSourceIssueKind::ObuPayloadParseError,
                Some("6.8.3"),
                invalid_offset
            )
        );
    }

    let mode0 = parse_annex_b_obus(valid_vec!("syn-atlas-mode-0.obu")).unwrap();
    let atlas = mode0
        .iter()
        .find(|o| o.header.obu_type == ObuType::AtlasSegment)
        .unwrap();
    let donor = find_obu(&obus, ObuType::LayerConfigurationRecord, GLOBAL_XLAYER_ID);
    let mut prefix = Vec::new();
    edit_lcr(&mut prefix, donor, |rec| {
        let LayerConfigurationRecord::Global(global) = rec else {
            panic!("expected global LCR");
        };
        global.xlayer_map = 1;
        global.payloads.truncate(1);
        let p = &mut global.payloads[0];
        p.xlayer_id = 0;
        p.data_size += 6;
        let emb = p.xlayer_info.embedded_layer_info.as_mut().unwrap();
        emb.mlayer_map = 3;
        emb.layers[0].tlayer_map = 3;
        let mut enh = emb.layers[0];
        enh.mlayer_index = 1;
        enh.atlas_segment_id = Some(77);
        enh.dependent_layer_map = Some(1);
        emb.layers.push(enh);
    });
    write_obu(&mut prefix, atlas.header, atlas.payload);
    let stream = rewrite_obus(
        valid_vec!("syn-mlayer2-derived-sef-8bit.obu"),
        |obu, out| {
            if obu.header.obu_type == ObuType::LayerConfigurationRecord {
                out.extend_from_slice(&prefix);
            } else {
                write_obu(out, obu.header, obu.payload);
            }
        },
    );
    let pics = decode_ok(&stream);
    assert_eq!(
        (all_sha(&pics).as_str(), pics.len()),
        (
            "bca7d45ad940d920c77414eea6516e243bd0ea98d58441a6de270fa1fb231033",
            4
        )
    );
    for (pic, (mlayer, label)) in pics.iter().zip([(0, 41), (1, 77), (0, 41), (0, 41)]) {
        let [assoc] = pic.atlas_associations() else {
            panic!("expected one global atlas");
        };
        assert_eq!(
            (pic.embedded_layer_id().get(), pic.temporal_layer_id().get()),
            (mlayer, 0)
        );
        assert_eq!(
            (assoc.segment_id, assoc.segment_index()),
            (Some(label), Some(usize::from(mlayer)))
        );
    }
}
