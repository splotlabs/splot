// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn complete_intra_clk_frame_header_body() -> Bits {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    fb
}
pub(crate) fn clk_first_tile_group() -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1);
    fb.bits
        .extend(complete_intra_clk_frame_header_body().drain_bits());
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn clk_non_first_tile_group(body_bits: &[u8]) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.raw("01");
    fb.bits.extend_from_slice(body_bits);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}
pub(crate) fn multitile_clk_first_body() -> Bits {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
    uniform_3x1_tile_info(&mut fb, 2);
    quant_seg_tail(&mut fb);
    fb.zeros(5);
    fb
}
pub(crate) fn multitile_clk_copy_body() -> Vec<u8> {
    let mut body = multitile_clk_first_body().drain_bits();
    body.remove(0);
    body
}
pub(crate) fn finish_multitile_tile_group(
    mut fb: Bits,
    tg: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    match tg {
        Some((s, e)) => tbits! { fb; bit(1), f(s, 2), f(e, 2) },
        None => fb.bit(0),
    }
    annex_b_obu(CLK_HEADER, &obus![fb.into_bytes(), payload])
}
pub(crate) fn clk_first_tile_group_multitile_payload(
    tg: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    finish_multitile_tile_group(multitile_clk_first_body(), tg, payload)
}
pub(crate) fn clk_non_first_tile_group_multitile_payload(
    hdr: bool,
    copy_body: &[u8],
    tg: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(0), bit(u8::from(hdr)) }
    if hdr {
        fb.bits.extend_from_slice(copy_body);
    }
    finish_multitile_tile_group(fb, tg, payload)
}
pub(crate) fn conformant_3tile_payload() -> Vec<u8> {
    vec![0x00, 0xAA, 0x00, 0xBB, 0xCC]
}
pub(crate) fn clk_first_tile_group_multitile(tg: Option<(u32, u32)>) -> Vec<u8> {
    clk_first_tile_group_multitile_payload(tg, &conformant_3tile_payload())
}
pub(crate) fn td_and_frame_core_seq_160() -> Vec<u8> {
    td_and_frame_core_seq(FrameCoreSeq {
        max_frame_width_minus_1: 159,
        ..FrameCoreSeq::base()
    })
}
pub(crate) fn conformant_sef_same_triple() -> Vec<u8> {
    bits_obu!(REGULAR_SEF_HEADER; uvlc(0), uvlc(0), f(0, 3), raw("11"))
}

#[track_caller]
fn no_pfx(r: &ValidationReport, pfx: &[&str]) {
    assert!(
        !r.errors()
            .any(|d| pfx.iter().any(|p| d.rule_id.starts_with(p))),
        "unexpected {pfx:?} error: {r}"
    );
}
macro_rules! chk_nopfx {
    ($pfx:expr; $($p:expr),+) => { no_pfx(&validate(&obus![$($p),+]), $pfx) };
}

#[test]
fn tile_group_cases_1() {
    let s160 = td_and_frame_core_seq_160();
    chk_nopfx!(&["tile-group/", "tile-payload/"]; &s160, clk_first_tile_group_multitile(Some((0, 2))));
    chk_nopfx!(&["tile-group/"]; &s160, clk_first_tile_group_multitile(None));
    for (range, id) in [
        ((1, 2), "tile-group/first-tg-start-not-zero"),
        ((2, 1), "tile-group/tg-end-before-tg-start"),
        ((0, 3), "tile-group/tg-end-out-of-range"),
    ] {
        chk!(sec id, "6.18"; &s160, clk_first_tile_group_multitile(Some(range)));
    }
    chk_nopfx!(&["tile-group/"]; td_and_frame_core_seq(FrameCoreSeq::base()), clk_first_tile_group());
}

#[test]
fn validator_flags_tile_group_structure_truncation() {
    let seq = FrameCoreSeq {
        max_frame_width_minus_1: 159,
        max_frame_height_minus_1: 159,
        frame_height_bits_minus_1: 7,
        ..FrameCoreSeq::base()
    };
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 160, 160, (8, 8));
    tbits! { fb; raw("11111"), zeros(6) }
    quant_seg_tail(&mut fb);
    fb.zeros(5);
    let fh_bytes = fb.bit_len().div_ceil(8);
    tbits! { fb; bit(1), f(0, 4), f(8, 4) }
    let mut payload = fb.into_bytes();
    payload.truncate(fh_bytes);
    chk!(both_sec "tile-group/truncated-structure", "6.2.1", "frame-header/truncated-frame-header"; td_and_frame_core_seq(seq), annex_b_obu(CLK_HEADER, &payload));
}

#[test]
fn tile_group_batch_1() {
    let (base, s160) = (
        td_and_frame_core_seq(FrameCoreSeq::base()),
        td_and_frame_core_seq_160(),
    );
    let mut fb = Bits::default();
    fb.bit(1);
    fb.bits
        .extend(complete_intra_clk_frame_header_body().drain_bits());
    assert!(!fb.bit_len().is_multiple_of(8));
    let mut pad_bad = fb.clone();
    pad_bad.bit(1);
    chk!(sec "tile-group/byte-alignment-zero-bit", "6.2.4"; &base, annex_b_obu(CLK_HEADER, &pad_bad.into_bytes()));
    let mut one_byte = fb.into_bytes();
    one_byte.push(0x00);
    chk_nopfx!(&["tile-payload/"]; &base, annex_b_obu(CLK_HEADER, &one_byte));
    let r = validate(&obus![
        &s160,
        clk_first_tile_group_multitile_payload(Some((0, 2)), &[])
    ]);
    assert_err_sec(&r, "tile-payload/size-field-truncated", "5.20.1");
    assert!(
        r.errors()
            .any(|d| d.rule_id == "tile-payload/size-field-truncated"
                && d.byte_offset.is_some_and(|o| o.get() >= s160.len() as u64))
    );
    chk!(sec "tile-payload/tile-size-overflows-payload", "5.20.1"; &s160, clk_first_tile_group_multitile_payload(Some((0, 2)), &[250, 0, 0, 0]));
    chk!(err "tile-payload/zero-size-tile"; &base, clk_first_tile_group());
    let body = complete_intra_clk_frame_header_body().drain_bits();
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, clk_first_tile_group(), clk_non_first_tile_group(&body));
}

#[test]
fn validator_copy_bits_mismatch_anchors_at_offending_bit() {
    let mut data = obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        clk_first_tile_group()
    ];
    let mut body = complete_intra_clk_frame_header_body().drain_bits();
    body[2] ^= 1;
    let nf_off = (data.len() + 1) as u64;
    data.extend(clk_non_first_tile_group(&body));
    let r = validate(&data);
    assert!(
        r.errors()
            .any(|d| d.rule_id == "frame-header/copy-bits-mismatch"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(nf_off + 1)
                && d.bit_offset.map(splot_core::span::BitOffset::get) == Some(4)
                && d.message.contains("header_bit[2]"))
    );
    assert!(
        !r.errors()
            .any(|d| d.rule_id == "frame-header/copy-bits-mismatch"
                && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(nf_off))
    );
}

#[test]
fn tile_group_batch_2() {
    let (base, s160, clk) = (
        td_and_frame_core_seq(FrameCoreSeq::base()),
        td_and_frame_core_seq_160(),
        clk_first_tile_group(),
    );
    let body = complete_intra_clk_frame_header_body().drain_bits();
    let mut mismatch = body.clone();
    mismatch[2] ^= 1;
    let mut tc = Bits::default();
    tc.raw("01");
    tc.bits.extend_from_slice(&body);
    let mut tp = tc.into_bytes();
    tp.truncate(3);
    chk!(both "frame-header/copy-bits-truncated", "frame-header/copy-bits-mismatch"; &base, &clk, annex_b_obu(CLK_HEADER, &tp));
    let (no_copy, rtg1, rtg2) = (
        bits_obu!(CLK_HEADER; zeros(2), f(0x3FF_FFFF, 26)),
        bits_obu!(RTG_HEADER; bit(1), uvlc(0), uvlc(0), bit(1)),
        bits_obu!(RTG_HEADER; raw("01"), f(0xFFFF, 16)),
    );
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, &clk, no_copy);
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, &rtg1, rtg2);
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, &clk, annex_b_obu(CLK_HEADER, &[]));
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, &clk, annex_b_obu(CLK_HEADER, &[]), clk_non_first_tile_group(&mismatch));
    chk_nopfx!(&["frame-header/copy-bits-"]; &base, &clk, td(), clk_non_first_tile_group(&mismatch));
    chk!(err "frame-header/copy-bits-mismatch"; &base, &clk, annex_b_obu(CLK_HEADER, &[]), td(), &clk, clk_non_first_tile_group(&mismatch));

    let mt_copy = multitile_clk_copy_body();
    chk_nopfx!(&["tile-payload/", "frame-header/copy-bits-"]; &s160, clk_first_tile_group_multitile_payload(Some((0, 1)), &[0x00, 0xAA, 0xBB]), clk_non_first_tile_group_multitile_payload(true, &mt_copy, Some((2, 2)), &[0xCC]));
    let mt_first = clk_first_tile_group_multitile_payload(Some((0, 0)), &[0xAA]);
    for (p, id) in [
        (&[][..], "tile-payload/size-field-truncated"),
        (
            &[250, 0, 0, 0][..],
            "tile-payload/tile-size-overflows-payload",
        ),
    ] {
        chk!(sec id, "5.20.1"; &s160, &mt_first, clk_non_first_tile_group_multitile_payload(true, &mt_copy, Some((0, 2)), p));
    }
    let mut bad_mt = mt_copy;
    bad_mt[2] ^= 1;
    let r = validate(&obus![
        &s160,
        &mt_first,
        clk_non_first_tile_group_multitile_payload(true, &bad_mt, Some((0, 2)), &[])
    ]);
    assert_err(&r, "frame-header/copy-bits-mismatch");
    assert_err(&r, "tile-payload/size-field-truncated");
    let r = validate(&obus![
        &s160,
        &mt_first,
        clk_non_first_tile_group_multitile_payload(false, &[], Some((0, 2)), &[])
    ]);
    assert_err_sec(&r, "tile-payload/size-field-truncated", "5.20.1");
    no_pfx(&r, &["frame-header/copy-bits-"]);
    chk_nopfx!(&["tile-payload/", "tile-group/"]; &s160, rtg1, bits_obu!(RTG_HEADER; zeros(2)));
}

#[test]
fn tile_groups_of_inter_frames_are_checked() {
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
    use splot_core::types::ObuType;
    macro_rules! vector {
        ($name:literal) => {
            &include_bytes!(concat!(
                "../../../../../tests/conformance/vectors/valid/",
                $name
            ))[..]
        };
    }
    for (data, defect) in [
        (
            vector!("syn-3frame-filmgrain-inter-64x64-10bit.ivf"),
            "tile-payload/zero-size-tile",
        ),
        (
            vector!("syn-bru-inter-128x64-q220.ivf"),
            "tile-payload/zero-size-tile",
        ),
        (
            vector!("syn-bru-multitile-256x128-q220.ivf"),
            "tile-payload/size-field-truncated",
        ),
    ] {
        let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(data) else {
            panic!("IVF")
        };
        let obus: Vec<_> = ivf.frames.iter().flat_map(|f| &f.obus).collect();
        let last = obus
            .iter()
            .rposition(|o| o.header.obu_type == ObuType::RegularTileGroup)
            .unwrap();
        let encode = |payload: &[u8], i: usize| {
            let h = obus[i].header;
            let (t, m) = (h.temporal_layer_id.get(), h.embedded_layer_id.get());
            let header = layer_obu_header(h.obu_type.raw(), t, m, h.extended_layer_id.get());
            annex_b_obu_with_header(&header, payload)
        };
        let prefix: Vec<u8> = (0..last).flat_map(|i| encode(obus[i].payload, i)).collect();
        let first = obus[last].payload;
        let cut = |len| validate(&obus![&prefix, encode(&first[..len], last)]);
        assert!((1..first.len().min(64)).any(|len| has_error(&cut(len), defect)));

        let mut copy: Vec<u8> = (0..first.len())
            .map(|i| (first[i] >> 1) | (i.checked_sub(1).map_or(0, |p| first[p]) << 7))
            .collect();
        for mismatch in [false, true] {
            copy[0] ^= u8::from(mismatch) << 5;
            let r = validate(&obus![&prefix, encode(first, last), encode(&copy, last)]);
            assert_eq!(has_error(&r, "frame-header/copy-bits-mismatch"), mismatch);
        }
    }
}
