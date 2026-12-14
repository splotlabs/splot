// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multistream MSDO lifecycle, OPS selection, unaligned random access, and CMVS reset tests.

#![expect(clippy::unwrap_used)]

mod common;

#[path = "msdo_multistream/atlas.rs"]
mod atlas;
#[path = "msdo_multistream/reproducible.rs"]
mod reproducible;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;

use common::{
    ChunkedReader, append_picture_raw, context, sha256_hex,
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
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_decode::{
    BitDepth, DataProps, DecodeError, DecodeFrameReport, DecodeLimitThreshold, DecodeLimits,
    DecodeOptions, DecodeSourceIssue, DecodeSourceIssueKind, Decoder, DecoderSettings,
    EmbeddedLayerSelection, ExtendedLayerSelection, OperatingPointSelection, Picture, SendStatus,
    TemporalLayerSelection, ThreadCount,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $name))
    };
}

const MSDO_8BIT: &[u8] = fixture!("syn-msdo-two-streams-8bit.obu");
const MSDO_10BIT: &[u8] = fixture!("syn-msdo-two-streams-10bit.obu");
const MSDO_4STREAM: &[u8] = fixture!("syn-msdo-four-streams-obu-order.obu");
const MSDO_OPS_RA: &[u8] = fixture!("syn-msdo-ops-random-access.obu");

const SHA_MSDO_8BIT_ALL: &str = "6cdd94998ec0e812fb8c8b029221f95527872abee3c1a9a30dbbaf3e94e5d97b";
const SHA_MSDO_8BIT_X3: &str = "a76f8a3d2bd55c7af06aa183f96977f144498c31587aa62a8bdcbe4534cb3fbe";
const SHA_MSDO_8BIT_X7: &str = "24f5d1b318ed0085b36d6371c3ff331fb4ec329b1ca252e93b40232b1e9f1d4a";
const SHA_MSDO_10BIT_ALL: &str = "754993eb0ce0034850dbe99d1ffa1e7da358b3ce7fa34b32319f53a927e1b62b";
const SHA_MSDO_4STREAM_ALL: &str =
    "45460122ee439e322b620ed69612d173aaf5522658461245edbd9e7d0b4f76be";
const SHA_OPS_ALL: &str = "abcb36ae31ba11246e8445e87f90fd6ffddab5c0eeaf15fdffbe2d53d83b6830";
const SHA_OPS_0_0: &str = "2ec69bc4694d071cad578706823dee7cf1ab9a50c9feee6478bd3f9ca2a1d2c3";
const SHA_OPS_0_1: &str = "1f7bb640c50012cfbbdebbcaf3fce4c2c0442a31899bcb850ef5221153a26c49";
const SHA_OPS_1_0: &str = "5dd12c346465a01afad48df7d8e54aa24f66954c57351064e4144c12607df789";
const SHA_OPS_LOCAL_3_2_0: &str =
    "7eafb4d548549b91d3b30300b0cd32f3ec708a0ea2d3489e9cc9950588625542";

fn xl(bits: u8) -> ExtendedLayerId {
    ExtendedLayerId::from_bits(bits)
}

fn op_global(ops_id: u8, op_index: u8) -> OperatingPointSelection {
    OperatingPointSelection::Global { ops_id, op_index }
}

fn op_local(xlayer: u8, ops_id: u8, op_index: u8) -> OperatingPointSelection {
    OperatingPointSelection::Local {
        xlayer_id: xl(xlayer),
        ops_id,
        op_index,
    }
}

fn op_opts(op: OperatingPointSelection) -> DecodeOptions {
    DecodeOptions::default().with_operating_point_selection(op)
}

fn op_settings(op: OperatingPointSelection) -> DecoderSettings {
    DecoderSettings::default().with_operating_point_selection(op)
}

fn decode_default(bytes: &[u8]) -> Result<Vec<Picture>, DecodeError> {
    stream_decode(bytes, &DecoderSettings::default())
}

fn decode_ok(bytes: &[u8]) -> Vec<Picture> {
    decode_default(bytes).unwrap()
}

#[expect(
    clippy::large_types_passed_by_value,
    reason = "matches DecodeContext::decode_frame_report_bytes signature"
)]
fn report_with(
    threads: usize,
    delay: usize,
    bytes: &[u8],
    opts: DecodeOptions,
) -> Result<DecodeFrameReport<String>, DecodeError> {
    context(threads, delay).decode_frame_report_bytes(bytes, opts, common::picture_digest)
}

#[expect(
    clippy::large_types_passed_by_value,
    reason = "matches DecodeContext::decode_frame_report_reader signature"
)]
fn report_chunked(
    threads: usize,
    delay: usize,
    bytes: &[u8],
    chunk: usize,
    opts: DecodeOptions,
) -> Result<DecodeFrameReport<String>, DecodeError> {
    context(threads, delay).decode_frame_report_reader(
        ChunkedReader::new(bytes, &[chunk]),
        opts,
        common::picture_digest,
    )
}

fn malformed_issue(err: DecodeError) -> DecodeSourceIssue {
    let DecodeError::MalformedSource { issue } = err else {
        unreachable!("expected MalformedSource, got {err:?}");
    };
    issue
}

fn assert_unsupported_reason(err: &DecodeError, reason: &str) {
    assert!(
        matches!(err, DecodeError::UnsupportedFeature { unsupported } if unsupported.reason() == reason),
        "expected {reason}, got {err:?}"
    );
}

fn assert_stream_and_batch(bytes: &[u8], count: usize, sha: &str, last_xl: u8) -> Vec<Picture> {
    let pics = decode_ok(bytes);
    assert_eq!(
        (pics.len(), pics.last().unwrap().extended_layer_id()),
        (count, xl(last_xl))
    );
    assert_eq!(all_sha(&pics), sha);
    assert_eq!(
        report_with(3, 2, bytes, DecodeOptions::default())
            .unwrap()
            .frames
            .len(),
        count
    );
    pics
}

fn raw_all_and_by_xlayer(pics: &[Picture]) -> (Vec<u8>, BTreeMap<u8, Vec<u8>>) {
    let mut all = Vec::new();
    let mut by_x: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
    for pic in pics {
        append_picture_raw(pic, &mut all);
        append_picture_raw(pic, by_x.entry(pic.extended_layer_id().get()).or_default());
    }
    (all, by_x)
}

fn all_sha(pics: &[Picture]) -> String {
    sha256_hex(&raw_all_and_by_xlayer(pics).0)
}

fn write_obu(out: &mut Vec<u8>, header: ObuHeader, payload: &[u8]) {
    let mut bw = BitWriter::new();
    write_annexb_obu(&mut bw, &header, payload).unwrap();
    out.extend_from_slice(&bw.into_bytes());
}

fn body_bit_len(payload: &[u8]) -> usize {
    for (idx, &byte) in payload.iter().enumerate().rev() {
        if byte != 0 {
            return idx * 8 + (7 - byte.trailing_zeros() as usize);
        }
    }
    0
}

fn copy_tail_and_pad(r: &mut BitReader<'_>, w: &mut BitWriter, total: usize) {
    let mut pos = r.consumed_bits() as usize;
    while pos < total {
        w.write_bit(u8::from(r.read_flag().unwrap())).unwrap();
        pos += 1;
    }
    w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
}

fn write_msdo_obu(out: &mut Vec<u8>, header: ObuHeader, msdo: &MultistreamDecoderOperation) {
    let mut w = BitWriter::new();
    let count = usize::from(msdo.num_streams_minus_2) + 2;
    w.write_bits_u8(msdo.num_streams_minus_2, 3).unwrap();
    w.write_bits_u8(msdo.multistream_profile_idc.get(), 5)
        .unwrap();
    w.write_bits_u8(msdo.multistream_level_idx, 5).unwrap();
    w.write_bits_u8(msdo.multistream_tier, 1).unwrap();
    w.write_flag(msdo.multistream_even_allocation_flag).unwrap();
    if let Some(idc) = msdo.multistream_large_picture_idc {
        w.write_bits_u8(idc, 3).unwrap();
    }
    for sub in &msdo.sub_streams[..count] {
        w.write_bits_u8(sub.sub_xlayer_id, 5).unwrap();
        w.write_bits_u8(sub.sub_stream_max_profile, 5).unwrap();
        w.write_bits_u8(sub.sub_stream_max_level, 5).unwrap();
        w.write_bits_u8(sub.sub_stream_max_tier, 1).unwrap();
    }
    w.write_flag(msdo.multistream_doh_constraint_flag).unwrap();
    if header.obu_type.is_extensible_obu() {
        w.write_bit(0).unwrap();
    }
    w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
    write_obu(out, header, &w.into_bytes());
}

fn rewrite_obus(bytes: &[u8], mut f: impl FnMut(&ObuEnvelope<'_>, &mut Vec<u8>)) -> Vec<u8> {
    let mut out = Vec::new();
    for obu in parse_annex_b_obus(bytes).unwrap() {
        f(&obu, &mut out);
    }
    out
}

fn find_obu<'a>(
    obus: &'a [ObuEnvelope<'a>],
    obu_type: ObuType,
    xlayer: ExtendedLayerId,
) -> &'a ObuEnvelope<'a> {
    obus.iter()
        .find(|o| o.header.obu_type == obu_type && o.header.extended_layer_id == xlayer)
        .unwrap()
}

fn edit_seq(out: &mut Vec<u8>, obu: &ObuEnvelope<'_>, edit: impl FnOnce(&mut SequenceHeader)) {
    let PayloadStatus::Parsed(ParsedObu::SequenceHeader(mut seq)) = obu.payload_status().unwrap()
    else {
        unreachable!();
    };
    let old = seq.general;
    edit(&mut seq);
    let g = &seq.general;
    let total = body_bit_len(obu.payload);
    let mut r = BitReader::new(obu.payload, obu.offset);
    let _ = r.read_uvlc().unwrap();
    let _ = r.read_bits(5 + 1 + 5).unwrap();
    if old.seq_level_idx.get() > 3 && !old.single_picture_header_flag {
        let _ = r.read_flag().unwrap();
    }
    let _ = r.read_uvlc().unwrap();
    let _ = r.read_uvlc().unwrap();
    if !old.single_picture_header_flag {
        let _ = r.read_bits(3 + 1 + 2 + 3).unwrap();
        if old.max_mlayer_id.get() > 0 {
            let _ = r
                .read_bits(ceil_log2(u32::from(old.max_mlayer_id.get()) + 1))
                .unwrap();
        }
        let _ = r.read_flag().unwrap();
    }
    let _ = r
        .read_bits(
            4 + 4 + u32::from(old.frame_width_bits.get()) + u32::from(old.frame_height_bits.get()),
        )
        .unwrap();
    let mut w = BitWriter::new();
    w.write_uvlc(u32::from(g.seq_header_id.get())).unwrap();
    w.write_bits_u8(g.seq_profile_idc.get(), 5).unwrap();
    w.write_flag(g.single_picture_header_flag).unwrap();
    w.write_bits_u8(g.seq_level_idx.get(), 5).unwrap();
    if g.seq_level_idx.get() > 3 && !g.single_picture_header_flag {
        w.write_flag(matches!(g.seq_tier, Tier::High)).unwrap();
    }
    w.write_uvlc(u32::from(g.chroma_format_idc.get())).unwrap();
    w.write_uvlc(u32::from(g.bit_depth_idc.get())).unwrap();
    if !g.single_picture_header_flag {
        w.write_bits_u8(g.seq_lcr_id.get(), 3).unwrap();
        w.write_flag(g.still_picture).unwrap();
        w.write_bits_u8(g.max_tlayer_id.get(), 2).unwrap();
        w.write_bits_u8(g.max_mlayer_id.get(), 3).unwrap();
        if g.max_mlayer_id.get() > 0 {
            w.write_bits(
                u32::from(g.seq_max_mlayer_count.get() - 1),
                ceil_log2(u32::from(g.max_mlayer_id.get()) + 1),
            )
            .unwrap();
        }
        w.write_flag(g.monotonic_output_order_flag).unwrap();
    }
    w.write_bits_u8(g.frame_width_bits.get() - 1, 4).unwrap();
    w.write_bits_u8(g.frame_height_bits.get() - 1, 4).unwrap();
    w.write_bits(
        g.max_frame_width.minus_1(),
        u32::from(g.frame_width_bits.get()),
    )
    .unwrap();
    w.write_bits(
        g.max_frame_height.minus_1(),
        u32::from(g.frame_height_bits.get()),
    )
    .unwrap();
    copy_tail_and_pad(&mut r, &mut w, total);
    write_obu(out, obu.header, &w.into_bytes());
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

fn make_msdo_obu(ext_header: bool, lvl: u8, doh_flag: bool, subs: &[(u8, u8, u8, u8)]) -> Vec<u8> {
    let mut body = BitWriter::new();
    body.write_bits_u8((subs.len() - 2) as u8, 3).unwrap();
    body.write_bits_u8(2, 5).unwrap();
    body.write_bits_u8(lvl, 5).unwrap();
    body.write_bits_u8(0, 1).unwrap();
    body.write_flag(true).unwrap();
    for &(x, p, l, t) in subs {
        body.write_bits_u8(x, 5).unwrap();
        body.write_bits_u8(p, 5).unwrap();
        body.write_bits_u8(l, 5).unwrap();
        body.write_bits_u8(t, 1).unwrap();
    }
    body.write_flag(doh_flag).unwrap();
    let rem = body.bit_len() % 8;
    body.write_trailing_bits(if rem == 0 { 8 } else { 8 - rem })
        .unwrap();
    let header = ObuHeader {
        has_header_extension: ext_header,
        obu_type: ObuType::Msdo,
        temporal_layer_id: TemporalLayerId::BASE,
        embedded_layer_id: EmbeddedLayerId::BASE,
        extended_layer_id: GLOBAL_XLAYER_ID,
        header_size_bytes: if ext_header { 2 } else { 1 },
    };
    let mut out = Vec::new();
    write_obu(&mut out, header, &body.into_bytes());
    out
}

fn edit_msdo(bytes: &[u8], edit: impl Fn(&mut MultistreamDecoderOperation)) -> Vec<u8> {
    rewrite_obus(bytes, |obu, out| {
        if obu.header.obu_type == ObuType::Msdo {
            let PayloadStatus::Parsed(ParsedObu::Msdo(mut msdo)) = obu.payload_status().unwrap()
            else {
                unreachable!();
            };
            edit(&mut msdo);
            write_msdo_obu(out, obu.header, &msdo);
        } else {
            write_obu(out, obu.header, obu.payload);
        }
    })
}

fn drain_until_error(decoder: &mut Decoder) -> Option<DecodeError> {
    decoder.drain();
    loop {
        match decoder.get_picture() {
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(err) => return Some(err),
        }
    }
}

#[test]
fn content_interpretation_inheritance_and_default_priority() {
    let first_tu = &fixture!("syn-mlayer2-reproducible-8bit.obu")[..525];
    let ci = &fixture!("syn-output-ci-2frame-64x64.ivf")[70..82];
    let pics = decode_ok(&[&first_tu[..33], ci, &first_tu[33..], first_tu].concat());
    assert_eq!(pics.len(), 4);
    assert_eq!(
        (pics[0].embedded_layer_id(), pics[1].embedded_layer_id()),
        (EmbeddedLayerId::BASE, EmbeddedLayerId::from_bits(1))
    );
    let direct = pics[0].content_interpretation().unwrap();
    assert!(direct.timing_info.is_some() && pics[1].content_interpretation() == Some(direct));
    assert!(
        pics[2..]
            .iter()
            .all(|p| p.content_interpretation().is_none())
    );

    let pics = decode_ok(fixture!("syn-mlayer3-ci-default-priority.obu"));
    let primaries: Vec<_> = pics
        .iter()
        .map(|p| {
            let color = p.content_interpretation().map_or(
                splot_core::headers::content_interpretation::DerivedColorInfo::UNSPECIFIED,
                splot_core::headers::content_interpretation::ContentInterpretation::derived_color,
            );
            (
                p.embedded_layer_id().get(),
                color.code_points.color_primaries,
            )
        })
        .collect();
    assert_eq!(primaries, [(0, 1), (1, 2), (2, 2)]);
}

#[test]
fn uneven_msdo_allocation_resolves_noncontiguous_layers_before_picture_allocation() {
    for (large_index, small_xlayer) in [(0, 7), (1, 3)] {
        let data = edit_msdo(MSDO_8BIT, |msdo| {
            msdo.multistream_even_allocation_flag = false;
            msdo.multistream_large_picture_idc = Some(large_index);
        });
        let obus = parse_annex_b_obus(&data).unwrap();
        let small_key = find_obu(&obus, ObuType::ClosedLoopKey, xl(small_xlayer));
        let issue = malformed_issue(decode_default(&data).unwrap_err());
        assert_eq!(
            (issue.kind(), issue.spec_section(), issue.offset()),
            (
                DecodeSourceIssueKind::FrameHeaderConformanceError,
                Some("A.4"),
                Some(small_key.offset)
            )
        );
        assert_eq!(
            issue.message(),
            format!("extended layer {small_xlayer} frame exceeds MaxTiles: 1 > 0")
        );
    }
}

#[test]
fn msdo_frame_width_uses_the_allocated_layer_and_aggregate_level() {
    let ivf = splot_core::ivf::parse_ivf_partial(fixture!("syn-gdf-xtile-lr-512x256-q190.ivf"));
    let obus = parse_annex_b_obus(ivf.frames[0].payload).unwrap();
    for aggregate_level in [4, 6] {
        let mut data = Vec::new();
        write_obu(&mut data, obus[0].header, obus[0].payload);
        let desc = make_msdo_obu(false, aggregate_level, true, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
        data.extend(edit_msdo(&desc, |m| {
            m.multistream_even_allocation_flag = false;
            m.multistream_large_picture_idc = Some(1);
        }));
        for xlayer in [3, 7] {
            for obu in &obus[1..] {
                let hdr = ObuHeader {
                    has_header_extension: true,
                    header_size_bytes: 2,
                    extended_layer_id: xl(xlayer),
                    ..obu.header
                };
                write_obu(&mut data, hdr, obu.payload);
            }
        }
        let result = decode_default(&data);
        if aggregate_level == 4 {
            let issue = malformed_issue(result.unwrap_err());
            assert_eq!(
                (issue.spec_section(), issue.message()),
                (
                    Some("A.4"),
                    "extended layer 3 frame exceeds MaxHSize: 512 > 384"
                )
            );
        } else {
            let pics = result.unwrap();
            assert_eq!(pics.len(), 2);
            assert_eq!(
                [
                    pics[0].extended_layer_id().get(),
                    pics[1].extended_layer_id().get()
                ],
                [3, 7]
            );
        }
    }
}

#[test]
fn msdo_level_ceilings_ref_capacity_and_routing_scope() {
    let first_tu = &temporal_units(MSDO_8BIT)[0];
    let uneven_tu = edit_msdo(first_tu, |m| {
        m.multistream_level_idx = 4;
        m.multistream_even_allocation_flag = false;
        m.multistream_large_picture_idc = Some(1);
        m.sub_streams[0].sub_stream_max_level = 4;
    });
    let mut count = 0;
    let data = rewrite_obus(&uneven_tu, |obu, out| {
        if obu.header.extended_layer_id == xl(3) && obu.header.obu_type == ObuType::SequenceHeader {
            edit_seq(out, obu, |seq| {
                seq.general.seq_level_idx = LevelIdx::from_bits(4);
                seq.general.max_frame_width = FrameWidth::from_minus_1(1279);
                seq.general.max_frame_height = FrameHeight::from_minus_1(1023);
                seq.general.frame_width_bits = FrameDimensionBits::from_minus_1(10);
                seq.general.frame_height_bits = FrameDimensionBits::from_minus_1(9);
                let tile = seq.tile.as_mut().unwrap();
                tile.seq_tile_info_present_flag = false;
                (tile.allow_tile_info_change, tile.params) = (None, None);
                tile.seq_sb_col_starts = std::sync::Arc::default();
                tile.seq_sb_row_starts = std::sync::Arc::default();
                count = seq.inter.as_ref().unwrap().num_ref_frames;
            });
        } else {
            write_obu(out, obu.header, obu.payload);
        }
    });
    assert!(count > 1);
    let issue = malformed_issue(decode_default(&data).unwrap_err());
    assert_eq!(
        (issue.kind(), issue.spec_section()),
        (
            DecodeSourceIssueKind::SequenceHeaderConformanceError,
            Some("A.4")
        )
    );
    assert_eq!(
        issue.message(),
        format!("extended layer 3 sequence exceeds MaxLevelRefFrames: {count} > 1")
    );

    let reserved = edit_msdo(first_tu, |m| m.multistream_level_idx = 22);
    let issue = malformed_issue(decode_default(&reserved).unwrap_err());
    assert_eq!(
        (issue.spec_section(), issue.message()),
        (
            Some("A.4"),
            "OBU_MSDO uses reserved multistream_level_idx 22"
        )
    );

    let mut ceiling = None;
    let ceiling_data = rewrite_obus(first_tu, |obu, out| {
        match obu.header.obu_type {
            ObuType::Msdo => {
                let PayloadStatus::Parsed(ParsedObu::Msdo(msdo)) = obu.payload_status().unwrap()
                else {
                    unreachable!();
                };
                ceiling = Some(
                    msdo.sub_streams()
                        .iter()
                        .find(|s| s.sub_xlayer_id == 7)
                        .unwrap()
                        .sub_stream_max_level,
                );
            }
            ObuType::SequenceHeader if obu.header.extended_layer_id == xl(7) => {
                edit_seq(out, obu, |s| {
                    s.general.seq_level_idx = LevelIdx::from_bits(ceiling.unwrap() + 1);
                });
                return;
            }
            _ => {}
        }
        write_obu(out, obu.header, obu.payload);
    });
    let seq7_off = find_obu(
        &parse_annex_b_obus(&ceiling_data).unwrap(),
        ObuType::SequenceHeader,
        xl(7),
    )
    .offset;
    let issue = malformed_issue(decode_default(&ceiling_data).unwrap_err());
    assert_eq!(
        (issue.spec_section(), issue.offset()),
        (Some("6.6"), Some(seq7_off))
    );
    assert!(
        issue
            .message()
            .contains("extended layer 7 sequence PTL exceeds OBU_MSDO ceiling")
    );

    for prefix in [&[0x01u8, 0x50][..], &[0x02u8, 0xD0, 0x1F][..]] {
        let err = report_with(
            1,
            1,
            &[prefix, &[0x01, 0x0A]].concat(),
            DecodeOptions::DEFAULT,
        )
        .unwrap_err();
        assert!(
            !matches!(&err, DecodeError::UnsupportedStructure { unsupported } if unsupported.reason().as_str() == "invalid_layer_scope"),
            "valid MSDO {prefix:02x?} hit InvalidLayerScope: {err:?}"
        );
    }
    for bad in [
        &[0x02u8, 0xD0, 0x03][..],
        &[0x02, 0xD0, 0x9F][..],
        &[0x02, 0xD0, 0x5F][..],
        &[0x02, 0xD0, 0x00][..],
    ] {
        let err = report_with(1, 1, bad, DecodeOptions::DEFAULT).unwrap_err();
        assert!(
            matches!(
                &err,
                DecodeError::UnsupportedStructure { unsupported }
                    if unsupported.reason().as_str() == "invalid_layer_scope"
                        && matches!(unsupported.spec_section(), "6.2.2" | "6.6")
            ),
            "expected InvalidLayerScope for {bad:02x?}, got {err:?}"
        );
    }
}

#[test]
fn avm_digest_parity_timelines_chunked_streaming_and_flush_recovery() {
    let timeline_8b = [(3, 64, 64, BitDepth::Eight), (7, 80, 64, BitDepth::Eight)].repeat(4);
    let timeline_4s = [(1, 64, 64), (5, 80, 64), (12, 64, 80), (20, 96, 64)].repeat(3);
    let ops_cases = [
        (OperatingPointSelection::None, 12usize, SHA_OPS_ALL),
        (op_global(0, 0), 6, SHA_OPS_0_0),
        (op_global(0, 1), 6, SHA_OPS_0_1),
        (op_global(1, 0), 9, SHA_OPS_1_0),
        (op_local(3, 2, 0), 9, SHA_OPS_LOCAL_3_2_0),
    ];
    for threads in [1usize, 3, 12] {
        let base = DecoderSettings::default().with_threads(ThreadCount::from(threads));
        let pics1 = stream_decode(MSDO_8BIT, &base).unwrap();
        let got1: Vec<_> = pics1
            .iter()
            .map(|p| {
                (
                    p.extended_layer_id().get(),
                    p.width(),
                    p.height(),
                    p.bit_depth(),
                )
            })
            .collect();
        assert_eq!(got1, timeline_8b);
        let (all1, by_x1) = raw_all_and_by_xlayer(&pics1);
        assert_eq!(sha256_hex(&all1), SHA_MSDO_8BIT_ALL);
        assert_eq!(
            (
                sha256_hex(&by_x1[&3]).as_str(),
                sha256_hex(&by_x1[&7]).as_str()
            ),
            (SHA_MSDO_8BIT_X3, SHA_MSDO_8BIT_X7)
        );

        let pics2 = stream_decode(MSDO_10BIT, &base).unwrap();
        assert!(pics2.len() == 10 && pics2.iter().all(|p| p.bit_depth() == BitDepth::Ten));
        assert_eq!(all_sha(&pics2), SHA_MSDO_10BIT_ALL);

        let pics3 = stream_decode(MSDO_4STREAM, &base).unwrap();
        let got3: Vec<_> = pics3
            .iter()
            .map(|p| (p.extended_layer_id().get(), p.width(), p.height()))
            .collect();
        assert_eq!(
            (got3.as_slice(), all_sha(&pics3).as_str()),
            (timeline_4s.as_slice(), SHA_MSDO_4STREAM_ALL)
        );

        for (op, expected_count, expected_sha) in ops_cases {
            let pics4 =
                stream_decode(MSDO_OPS_RA, &base.with_operating_point_selection(op)).unwrap();
            assert_eq!(
                (pics4.len(), all_sha(&pics4).as_str()),
                (expected_count, expected_sha),
                "op={op:?}"
            );
        }
    }

    let mut raw = Vec::new();
    context(1, 2)
        .decode_raw_bytes(MSDO_OPS_RA, op_opts(op_global(0, 1)), &mut raw)
        .unwrap();
    assert_eq!(sha256_hex(&raw), SHA_OPS_0_1);
    for multi_op in [op_global(1, 0), op_local(3, 2, 0)] {
        let err = context(1, 2)
            .decode_raw_bytes(MSDO_OPS_RA, op_opts(multi_op), io::sink())
            .unwrap_err();
        assert_unsupported_reason(&err, "multiple_extended_layers_flat_output");
    }

    for (bytes, op) in [
        (MSDO_8BIT, OperatingPointSelection::None),
        (MSDO_OPS_RA, op_global(1, 0)),
        (MSDO_OPS_RA, op_local(3, 2, 0)),
    ] {
        let opts = op_opts(op);
        let expected = report_with(1, 2, bytes, opts).unwrap();
        for threads in [1usize, 3, 12] {
            for chunk in [1usize, 7] {
                assert_eq!(
                    report_chunked(threads, 2, bytes, chunk, opts)
                        .unwrap()
                        .frames,
                    expected.frames,
                    "t={threads} c={chunk}"
                );
            }
        }
    }
    let mut decoder = Decoder::new(DecoderSettings::default()).unwrap();
    let mut bad = temporal_units(MSDO_8BIT)[0].clone();
    bad.truncate(4);
    assert_eq!(
        decoder.send_data(&bad, DataProps::default()).unwrap(),
        SendStatus::Accepted
    );
    assert!(matches!(
        drain_until_error(&mut decoder).unwrap(),
        DecodeError::MalformedSource { .. }
    ));
    decoder.flush();
    let mut recovered = Vec::new();
    for (idx, unit) in temporal_units(MSDO_8BIT).iter().enumerate() {
        assert_eq!(
            decoder
                .send_data(unit, DataProps::default().with_pts(idx as i64))
                .unwrap(),
            SendStatus::Accepted
        );
        while let Some(pic) = decoder.get_picture().unwrap() {
            recovered.push(pic);
        }
    }
    decoder.drain();
    while let Some(pic) = decoder.get_picture().unwrap() {
        recovered.push(pic);
    }
    assert_eq!(all_sha(&recovered), SHA_MSDO_8BIT_ALL);
}

#[test]
fn unaligned_rap_pre_skip_cmvs_transitions_and_first_unit_ordering() {
    let tus_ra = temporal_units(MSDO_OPS_RA);
    let sliced = tus_ra[2..].concat();
    for (op, expected) in [
        (OperatingPointSelection::None, (2usize, 4usize)),
        (op_global(1, 0), (2, 2)),
    ] {
        let pics = stream_decode(&sliced, &op_settings(op)).unwrap();
        let c3 = pics
            .iter()
            .filter(|p| p.extended_layer_id() == xl(3))
            .count();
        let c7 = pics
            .iter()
            .filter(|p| p.extended_layer_id() == xl(7))
            .count();
        assert_eq!((c3, c7), expected);
    }

    let mut cmvs = Vec::new();
    for (ti, tu) in temporal_units(MSDO_8BIT).iter().enumerate() {
        let new_msdo = make_msdo_obu(
            false,
            u8::from(ti >= 2),
            true,
            &[(3, 2, 1, 0), (7, 2, 1, 0)],
        );
        cmvs.extend(rewrite_obus(tu, |env, out| {
            if env.header.obu_type == ObuType::Msdo {
                out.extend_from_slice(&new_msdo);
            } else {
                write_obu(out, env.header, env.payload);
            }
        }));
    }
    let pics_cmvs = decode_ok(&cmvs);
    assert_eq!(
        (pics_cmvs.len(), all_sha(&pics_cmvs).as_str()),
        (8, SHA_MSDO_8BIT_ALL)
    );

    let (rap, following) = (
        parse_annex_b_obus(&tus_ra[2]).unwrap(),
        parse_annex_b_obus(&tus_ra[3]).unwrap(),
    );
    let mut order_bytes = Vec::new();
    for obu in &rap[..2] {
        write_obu(&mut order_bytes, obu.header, obu.payload);
    }
    for obu in rap.iter().filter(|o| o.header.extended_layer_id == xl(7)) {
        write_obu(
            &mut order_bytes,
            ObuHeader {
                extended_layer_id: xl(3),
                ..obu.header
            },
            obu.payload,
        );
    }
    let ops = find_obu(&rap, ObuType::OperatingPointSet, xl(3));
    let other_frame = following
        .iter()
        .find(|o| {
            o.header.extended_layer_id == xl(3)
                && o.header.temporal_layer_id == TemporalLayerId::from_bits(1)
                && o.header.obu_type == ObuType::RegularTileGroup
        })
        .unwrap();
    for obu in [ops, other_frame] {
        write_obu(
            &mut order_bytes,
            ObuHeader {
                extended_layer_id: xl(7),
                ..obu.header
            },
            obu.payload,
        );
    }
    let all = decode_ok(&order_bytes);
    let selected = stream_decode(
        &order_bytes,
        &DecoderSettings::default()
            .with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY),
    )
    .unwrap();
    assert_eq!(
        (all.len(), selected.len(), selected[0].extended_layer_id()),
        (1, 1, xl(3))
    );
    assert_eq!(
        raw_all_and_by_xlayer(&selected).0,
        raw_all_and_by_xlayer(&all).0
    );

    let mut misplaced = tus_ra[2].clone();
    let last_hdr = parse_annex_b_obus(&misplaced)
        .unwrap()
        .last()
        .unwrap()
        .header;
    write_obu(
        &mut misplaced,
        ObuHeader {
            obu_type: ObuType::MetadataShort,
            ..last_hdr
        },
        &[0x22, 9, 0, 0x80],
    );
    assert_unsupported_reason(
        &report_with(1, 1, &misplaced, DecodeOptions::default()).unwrap_err(),
        "unexpected_leading_obu_after_key",
    );
}

#[test]
fn cmvs_end_transitions_reuse_hls_and_shadow_global_lcr() {
    let units_8b = temporal_units(MSDO_8BIT);
    let single = rewrite_obus(&units_8b[0], |env, out| {
        let mut hdr = env.header;
        if hdr.extended_layer_id == xl(3) {
            hdr.extended_layer_id = xl(9);
        } else if hdr.obu_type != ObuType::TemporalDelimiter {
            return;
        }
        write_obu(out, hdr, env.payload);
    });
    let units_10b = temporal_units(MSDO_10BIT);
    let obus_10b0 = parse_annex_b_obus(&units_10b[0]).unwrap();
    let global_lcr = find_obu(
        &obus_10b0,
        ObuType::LayerConfigurationRecord,
        GLOBAL_XLAYER_ID,
    );
    let global_lcr_only = fixture!("syn-xlayer3-7-global-lcr-isolation.obu");
    let msdo_then_single = "64fdd83bafcdf7ceaf9b87d848b460f1f4ec7aa52d51dd10eaf0a2e6d4bfc6b4";
    for (prior, lcr_opt, avm_sha) in [
        (MSDO_8BIT, None, msdo_then_single),
        (MSDO_8BIT, Some(global_lcr), msdo_then_single),
        (
            global_lcr_only,
            None,
            "ee5ee2e55a7d69117ab67ea6df4c5360de5ef1d23db63dbe788ea9e5ef4ff0c2",
        ),
    ] {
        let mut combined = prior.to_vec();
        combined.extend(rewrite_obus(&single, |env, out| {
            write_obu(out, env.header, env.payload);
            if env.header.obu_type == ObuType::TemporalDelimiter
                && let Some(lcr) = lcr_opt
            {
                write_obu(out, lcr.header, lcr.payload);
            }
        }));
        assert_stream_and_batch(&combined, 9, avm_sha, 9);
    }

    let seq_u2_off = find_obu(
        &parse_annex_b_obus(&units_8b[2]).unwrap(),
        ObuType::SequenceHeader,
        xl(3),
    )
    .offset;
    for stage_unused_seq in [false, true] {
        let mut combined = MSDO_8BIT.to_vec();
        combined.extend(rewrite_obus(&units_8b[0], |env, out| {
            if env.header.obu_type == ObuType::TemporalDelimiter
                || (env.header.obu_type == ObuType::ClosedLoopKey
                    && env.header.extended_layer_id == xl(3))
            {
                write_obu(out, env.header, env.payload);
            } else if stage_unused_seq
                && env.header.extended_layer_id == xl(3)
                && env.header.obu_type == ObuType::SequenceHeader
            {
                edit_seq(out, env, |s| {
                    s.general.seq_header_id = SequenceHeaderId::try_new(1).unwrap();
                });
            }
        }));
        let pics = assert_stream_and_batch(&combined, 9, msdo_then_single, 3);
        let p = pics.last().unwrap().provenance();
        assert_eq!(
            (
                p.sequence_header.user_data,
                p.sequence_header.offset,
                p.coded.user_data
            ),
            (2, seq_u2_off, units_8b.len() as u64)
        );
    }

    let mut mfh_combined = global_lcr_only.to_vec();
    mfh_combined.extend(rewrite_obus(
        &temporal_units(global_lcr_only)[0],
        |env, out| {
            if env.header.extended_layer_id == xl(7)
                && env.header.obu_type == ObuType::SequenceHeader
            {
                edit_seq(out, env, |s| s.general.seq_lcr_id = LcrId::from_bits(0));
                edit_seq(out, env, |s| {
                    s.general.seq_lcr_id = LcrId::from_bits(0);
                    s.general.seq_header_id = SequenceHeaderId::try_new(0).unwrap();
                });
            } else if env.header.obu_type == ObuType::TemporalDelimiter
                || (env.header.extended_layer_id == xl(7)
                    && env.header.obu_type == ObuType::ClosedLoopKey)
            {
                write_obu(out, env.header, env.payload);
            }
        },
    ));
    assert_stream_and_batch(
        &mfh_combined,
        9,
        "b5d63982ae20876398411909697cd8299bea23ab6677b699ebc617b0b825e9c5",
        7,
    );

    let embedded = fixture!("syn-mlayer2-crossref-10bit.obu");
    for keep_local in [true, false] {
        let mut combined = MSDO_8BIT.to_vec();
        let mut idx = 0;
        combined.extend(rewrite_obus(embedded, |env, out| {
            let mut hdr = env.header;
            if !hdr.extended_layer_id.is_global() {
                if !keep_local && hdr.obu_type == ObuType::LayerConfigurationRecord {
                    idx += 1;
                    return;
                }
                (
                    hdr.extended_layer_id,
                    hdr.has_header_extension,
                    hdr.header_size_bytes,
                ) = (xl(2), true, 2);
            }
            write_obu(out, hdr, env.payload);
            if idx == 0 {
                write_obu(out, global_lcr.header, global_lcr.payload);
            }
            idx += 1;
        }));
        if keep_local {
            assert_stream_and_batch(
                &combined,
                14,
                "217f4167763d3c7e4b572ff6992ad7bcae87042aeac00b34e02cb7dac07804ac",
                2,
            );
        } else {
            assert_eq!(
                malformed_issue(decode_default(&combined).unwrap_err()).spec_section(),
                Some("7.3.2")
            );
            assert_eq!(
                malformed_issue(
                    report_with(3, 2, &combined, DecodeOptions::default()).unwrap_err()
                )
                .spec_section(),
                Some("7.3.2")
            );
        }
    }

    let mut msdo_switch = units_10b[0].clone();
    for raise_x9 in [false, true] {
        msdo_switch.extend(rewrite_obus(&units_10b[0], |env, out| {
            match env.header.obu_type {
                ObuType::LayerConfigurationRecord => {}
                ObuType::SequenceHeader => {
                    edit_seq(out, env, |s| s.general.seq_lcr_id = LcrId::from_bits(0));
                }
                ObuType::Msdo if raise_x9 => {
                    let PayloadStatus::Parsed(ParsedObu::Msdo(mut msdo)) =
                        env.payload_status().unwrap()
                    else {
                        unreachable!();
                    };
                    assert_eq!(msdo.sub_streams[1].sub_xlayer_id, 9);
                    msdo.sub_streams[1].sub_stream_max_level += 1;
                    write_msdo_obu(out, env.header, &msdo);
                }
                _ => write_obu(out, env.header, env.payload),
            }
        }));
    }
    let pics = decode_ok(&msdo_switch);
    assert_eq!(
        (pics.len(), all_sha(&pics).as_str()),
        (
            6,
            "d0d884316a744753b962983bce246765c69e9d08ba06b94a3135be3bb6cab0e6"
        )
    );

    let mut msdo_buf = Vec::new();
    let filtered = rewrite_obus(MSDO_10BIT, |env, out| match env.header.obu_type {
        ObuType::Msdo => {
            write_obu(&mut msdo_buf, env.header, env.payload);
            out.extend(&msdo_buf);
        }
        ObuType::LayerConfigurationRecord => {
            write_obu(out, env.header, &patch_bits(env.payload, 46, 1, 0));
        }
        ObuType::SequenceHeader => {
            write_obu(
                out,
                ObuHeader {
                    obu_type: ObuType::LayerConfigurationRecord,
                    ..env.header
                },
                &[0x24, 0, 0, 0x40],
            );
            write_obu(out, env.header, env.payload);
        }
        ObuType::TemporalDelimiter => {
            write_obu(out, env.header, env.payload);
            out.extend(&msdo_buf);
        }
        _ => write_obu(out, env.header, env.payload),
    });
    for sel in [
        ExtendedLayerSelection::All,
        ExtendedLayerSelection::OutputMask((1 << 2) | (1 << 9)),
    ] {
        let pics = stream_decode(
            &filtered,
            &DecoderSettings::default().with_extended_layer_selection(sel),
        )
        .unwrap();
        assert_eq!(
            (pics.len(), all_sha(&pics).as_str()),
            (10, SHA_MSDO_10BIT_ALL)
        );
    }
}

#[test]
fn negative_msdo_ops_lifecycle_ordering_doh_and_aggregate_limits() {
    for opts in [
        op_opts(op_global(0, 0))
            .with_extended_layer_selection(ExtendedLayerSelection::Target(xl(3))),
        op_opts(op_global(0, 0)).with_temporal_layer_selection(TemporalLayerSelection::BASE_ONLY),
        op_opts(op_local(3, 2, 0)).with_embedded_layer_selection(EmbeddedLayerSelection::BASE_ONLY),
    ] {
        assert!(matches!(
            report_with(1, 1, MSDO_OPS_RA, opts),
            Err(DecodeError::InvalidOperatingPointSelection { .. })
        ));
    }
    assert!(matches!(
        Decoder::new(
            op_settings(op_global(0, 0))
                .with_extended_layer_selection(ExtendedLayerSelection::OutputMask(1 << 3))
        ),
        Err(DecodeError::InvalidOperatingPointSelection { .. })
    ));
    assert!(matches!(
        stream_decode(MSDO_OPS_RA, &op_settings(op_global(0, 7))),
        Err(DecodeError::InvalidOperatingPointSelection { .. })
    ));
    for unavailable in [op_global(9, 0), op_global(0, 6), op_local(7, 2, 0)] {
        assert!(matches!(
            stream_decode(MSDO_OPS_RA, &op_settings(unavailable)),
            Err(DecodeError::MalformedSource { .. })
        ));
    }

    let tus_8b = temporal_units(MSDO_8BIT);
    let diff_msdo = make_msdo_obu(false, 1, true, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
    let (mut bad_non_rap, mut bad_non_clk) = (Vec::new(), Vec::new());
    for (ti, tu) in tus_8b.iter().enumerate() {
        for env in parse_annex_b_obus(tu).unwrap() {
            write_obu(&mut bad_non_rap, env.header, env.payload);
            if ti == 1 && env.header.obu_type == ObuType::TemporalDelimiter {
                bad_non_rap.extend_from_slice(&diff_msdo);
            }
            if ti == 2 && env.header.obu_type == ObuType::Msdo {
                bad_non_clk.extend_from_slice(&diff_msdo);
            } else if ti == 2 && env.header.obu_type == ObuType::ClosedLoopKey {
                write_obu(
                    &mut bad_non_clk,
                    ObuHeader {
                        obu_type: ObuType::OpenLoopKey,
                        ..env.header
                    },
                    env.payload,
                );
            } else {
                write_obu(&mut bad_non_clk, env.header, env.payload);
            }
        }
    }
    assert_eq!(
        malformed_issue(decode_default(&bad_non_rap).unwrap_err()).spec_section(),
        Some("7.3.8.2")
    );
    assert_eq!(
        malformed_issue(decode_default(&bad_non_clk).unwrap_err()).spec_section(),
        Some("7.3.2")
    );

    let dup_msdo = make_msdo_obu(false, 0, true, &[(3, 0, 0, 0), (7, 0, 0, 0)]);
    for after_frame in [false, true] {
        let bad = rewrite_obus(&tus_8b[0], |env, out| {
            write_obu(out, env.header, env.payload);
            if (!after_frame && env.header.obu_type == ObuType::Msdo)
                || (after_frame
                    && env.header.obu_type == ObuType::ClosedLoopKey
                    && env.header.extended_layer_id == xl(7))
            {
                out.extend_from_slice(&dup_msdo);
            }
        });
        assert!(matches!(
            decode_default(&bad).unwrap_err(),
            DecodeError::MalformedSource { .. } | DecodeError::UnsupportedFeature { .. }
        ));
    }

    let envs0 = parse_annex_b_obus(&tus_8b[0]).unwrap();
    let mut reordered = Vec::new();
    for target in [GLOBAL_XLAYER_ID, xl(7), xl(3)] {
        for env in envs0
            .iter()
            .filter(|e| e.header.extended_layer_id == target)
        {
            write_obu(&mut reordered, env.header, env.payload);
        }
    }
    assert!(matches!(
        decode_default(&reordered).unwrap_err(),
        DecodeError::UnsupportedFeature { .. }
    ));

    let bad_interop = rewrite_obus(MSDO_10BIT, |env, out| {
        if env.header.obu_type == ObuType::LayerConfigurationRecord {
            write_obu(out, env.header, &patch_bits(env.payload, 68, 4, 1));
        } else {
            write_obu(out, env.header, env.payload);
        }
    });
    assert_eq!(
        malformed_issue(decode_default(&bad_interop).unwrap_err()).spec_section(),
        Some("6.8.2")
    );

    for keep_msdo in [false, true] {
        let mut bad = tus_8b[0].clone();
        let resume = parse_annex_b_obus(&tus_8b[2]).unwrap();
        let msdo = find_obu(&resume, ObuType::Msdo, GLOBAL_XLAYER_ID);
        bad.extend(rewrite_obus(&tus_8b[1], |env, out| {
            if env.header.extended_layer_id == GLOBAL_XLAYER_ID
                || env.header.extended_layer_id == xl(3)
            {
                write_obu(out, env.header, env.payload);
            }
            if keep_msdo && env.header.obu_type == ObuType::TemporalDelimiter {
                write_obu(out, msdo.header, msdo.payload);
            }
        }));
        for env in resume
            .iter()
            .filter(|e| e.header.extended_layer_id == xl(7))
        {
            if env.header.obu_type == ObuType::SequenceHeader {
                edit_seq(&mut bad, env, |sh| {
                    sh.general.seq_header_id = SequenceHeaderId::try_new(0).unwrap();
                });
            } else {
                write_obu(&mut bad, env.header, env.payload);
            }
        }
        let err = decode_default(&bad).unwrap_err();
        if keep_msdo {
            assert_eq!(malformed_issue(err).spec_section(), Some("7.3.7"));
        } else {
            assert_unsupported_reason(&err, "missing_random_access_frame");
        }
    }

    let mut bad_ops = Vec::new();
    for env in parse_annex_b_obus(&temporal_units(MSDO_OPS_RA)[0]).unwrap() {
        if env.header.obu_type == ObuType::OperatingPointSet
            && env.header.extended_layer_id == GLOBAL_XLAYER_ID
            && env.payload.len() > 2
        {
            write_obu(&mut bad_ops, env.header, &env.payload[..2]);
            break;
        }
        write_obu(&mut bad_ops, env.header, env.payload);
    }
    let mut dec = Decoder::new(op_settings(op_global(0, 0))).unwrap();
    assert_eq!(
        dec.send_data(&bad_ops, DataProps::default()).unwrap(),
        SendStatus::Accepted
    );
    assert!(matches!(
        drain_until_error(&mut dec).unwrap(),
        DecodeError::MalformedSource { .. }
    ));
    dec.flush();
    for (idx, unit) in temporal_units(MSDO_OPS_RA).iter().enumerate() {
        assert_eq!(
            dec.send_data(unit, DataProps::default().with_pts(idx as i64))
                .unwrap(),
            SendStatus::Accepted
        );
        while dec.get_picture().unwrap().is_some() {}
    }
    dec.drain();
    while dec.get_picture().unwrap().is_some() {}

    for limits in [
        DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::Max(11)),
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(16_384)),
    ] {
        assert!(matches!(
            report_with(1, 2, MSDO_4STREAM, DecodeOptions::new(limits)),
            Err(DecodeError::Limit { .. })
        ));
    }
}
