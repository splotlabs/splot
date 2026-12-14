// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn complete_intra_clk_frame_header_body() -> Bits {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), uvlc(0), zeros(6) }
    intra_structure_tail(&mut fb, 0);
    fb.zeros(3);
    fb
}

pub(in crate::validator::tests) fn clk_first_tile_group() -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1);
    for b in complete_intra_clk_frame_header_body().drain_bits() {
        fb.bit(b);
    }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn clk_non_first_tile_group(body_bits: &[u8]) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.raw("01");
    for &b in body_bits {
        fb.bit(b);
    }
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn multitile_clk_first_body() -> Bits {
    let mut fb = Bits::default();
    clk_frame_until_tile_info(&mut fb, 160, 16, (8, 8));
    uniform_3x1_tile_info(&mut fb, 2);
    quant_seg_tail(&mut fb);
    fb.zeros(5);
    fb
}

pub(in crate::validator::tests) fn multitile_clk_copy_body() -> Vec<u8> {
    let mut body = multitile_clk_first_body().drain_bits();
    body.remove(0);
    body
}

pub(in crate::validator::tests) fn finish_multitile_tile_group(
    mut fb: Bits,
    tg_range: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    match tg_range {
        Some((s, e)) => tbits! { fb; bit(1), f(s, 2), f(e, 2) },
        None => fb.bit(0),
    }
    annex_b_obu(CLK_HEADER, &obus![fb.into_bytes(), payload])
}

pub(in crate::validator::tests) fn clk_first_tile_group_multitile_payload(
    tg_range: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    finish_multitile_tile_group(multitile_clk_first_body(), tg_range, payload)
}

pub(in crate::validator::tests) fn clk_non_first_tile_group_multitile_payload(
    header_present: bool,
    copy_body: &[u8],
    tg_range: Option<(u32, u32)>,
    payload: &[u8],
) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(0);
    fb.bit(u8::from(header_present));
    if header_present {
        for &b in copy_body {
            fb.bit(b);
        }
    }
    finish_multitile_tile_group(fb, tg_range, payload)
}

pub(in crate::validator::tests) fn conformant_3tile_payload() -> Vec<u8> {
    vec![0x00, 0xAA, 0x00, 0xBB, 0xCC]
}

pub(in crate::validator::tests) fn clk_first_tile_group_multitile(
    tg_range: Option<(u32, u32)>,
) -> Vec<u8> {
    clk_first_tile_group_multitile_payload(tg_range, &conformant_3tile_payload())
}

pub(in crate::validator::tests) fn td_and_frame_core_seq_160() -> Vec<u8> {
    td_and_frame_core_seq(FrameCoreSeq {
        max_frame_width_minus_1: 159,
        ..FrameCoreSeq::base()
    })
}

#[track_caller]
fn assert_no_prefix(r: &ValidationReport, prefixes: &[&str]) {
    assert!(
        !r.errors()
            .any(|d| prefixes.iter().any(|p| d.rule_id.starts_with(p))),
        "unexpected {prefixes:?} error: {r}"
    );
}

#[test]
fn tile_group_cases_1() {
    let s160 = td_and_frame_core_seq_160();
    assert_no_prefix(
        &validate(&obus![&s160, clk_first_tile_group_multitile(Some((0, 2)))]),
        &["tile-group/", "tile-payload/"],
    );
    assert_no_prefix(
        &validate(&obus![&s160, clk_first_tile_group_multitile(None)]),
        &["tile-group/"],
    );
    for (range, id) in [
        ((1, 2), "tile-group/first-tg-start-not-zero"),
        ((2, 1), "tile-group/tg-end-before-tg-start"),
        ((0, 3), "tile-group/tg-end-out-of-range"),
    ] {
        check_sec(
            &obus![&s160, clk_first_tile_group_multitile(Some(range))],
            id,
            "6.18",
        );
    }
    assert_no_prefix(
        &validate(&obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_first_tile_group()
        ]),
        &["tile-group/"],
    );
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
    let r = validate(&obus![
        td_and_frame_core_seq(seq),
        annex_b_obu(CLK_HEADER, &payload)
    ]);
    assert_err_sec(&r, "tile-group/truncated-structure", "6.2.1");
    assert_no_err(&r, "frame-header/truncated-frame-header");
}

#[test]
fn tile_group_batch_1() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let s160 = td_and_frame_core_seq_160();
    let mut fb = Bits::default();
    fb.bit(1);
    for b in complete_intra_clk_frame_header_body().drain_bits() {
        fb.bit(b);
    }
    assert!(!fb.bit_len().is_multiple_of(8));
    let mut pad_bad = fb.clone();
    pad_bad.bit(1);
    check_sec(
        &obus![&base, annex_b_obu(CLK_HEADER, &pad_bad.into_bytes())],
        "tile-group/byte-alignment-zero-bit",
        "6.2.4",
    );
    let mut one_byte = fb.into_bytes();
    one_byte.push(0x00);
    assert_no_prefix(
        &validate(&obus![&base, annex_b_obu(CLK_HEADER, &one_byte)]),
        &["tile-payload/"],
    );
    let trunc_data = obus![
        &s160,
        clk_first_tile_group_multitile_payload(Some((0, 2)), &[])
    ];
    let r = validate(&trunc_data);
    assert_err_sec(&r, "tile-payload/size-field-truncated", "5.20.1");
    assert!(r.errors().any(|d| {
        d.rule_id == "tile-payload/size-field-truncated"
            && d.byte_offset.is_some_and(|o| o.get() >= s160.len() as u64)
    }));
    check_sec(
        &obus![
            &s160,
            clk_first_tile_group_multitile_payload(Some((0, 2)), &[250, 0, 0, 0])
        ],
        "tile-payload/tile-size-overflows-payload",
        "5.20.1",
    );
    check_err(
        &obus![&base, clk_first_tile_group()],
        "tile-payload/zero-size-tile",
    );
    let body = complete_intra_clk_frame_header_body().drain_bits();
    assert_no_prefix(
        &validate(&obus![
            &base,
            clk_first_tile_group(),
            clk_non_first_tile_group(&body)
        ]),
        &["frame-header/copy-bits-"],
    );
}

#[test]
fn validator_copy_bits_mismatch_anchors_at_offending_bit() {
    let mut data = obus![
        td_and_frame_core_seq(FrameCoreSeq::base()),
        clk_first_tile_group()
    ];
    let mut body = complete_intra_clk_frame_header_body().drain_bits();
    body[2] ^= 1;
    let non_first_header_offset = (data.len() + 1) as u64;
    data.extend(clk_non_first_tile_group(&body));
    let r = validate(&data);
    let payload_first_byte = non_first_header_offset + 1;
    assert!(r.errors().any(|d| {
        d.rule_id == "frame-header/copy-bits-mismatch"
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(payload_first_byte)
            && d.bit_offset.map(splot_core::span::BitOffset::get) == Some(4)
            && d.message.contains("header_bit[2]")
    }));
    assert!(!r.errors().any(|d| {
        d.rule_id == "frame-header/copy-bits-mismatch"
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(non_first_header_offset)
    }));
}

#[test]
fn tile_group_batch_2() {
    let base = td_and_frame_core_seq(FrameCoreSeq::base());
    let s160 = td_and_frame_core_seq_160();
    let clk = clk_first_tile_group();
    let body = complete_intra_clk_frame_header_body().drain_bits();
    let mut mismatch = body.clone();
    mismatch[2] ^= 1;
    let mut trunc_copy = Bits::default();
    trunc_copy.raw("01");
    for &b in &body {
        trunc_copy.bit(b);
    }
    let mut trunc_payload = trunc_copy.into_bytes();
    trunc_payload.truncate(3);
    let r = validate(&obus![&base, &clk, annex_b_obu(CLK_HEADER, &trunc_payload)]);
    assert_err(&r, "frame-header/copy-bits-truncated");
    assert_no_err(&r, "frame-header/copy-bits-mismatch");

    let mut no_copy = Bits::default();
    tbits! { no_copy; zeros(2), f(0x3FF_FFFF, 26) }
    let mut rtg_first = Bits::default();
    tbits! { rtg_first; bit(1), uvlc(0), uvlc(0), bit(1) }
    let mut rtg_second = Bits::default();
    tbits! { rtg_second; raw("01"), f(0xFFFF, 16) }
    for stream in [
        obus![&base, &clk, annex_b_obu(CLK_HEADER, &no_copy.into_bytes())],
        obus![
            &base,
            annex_b_obu(RTG_HEADER, &rtg_first.into_bytes()),
            annex_b_obu(RTG_HEADER, &rtg_second.into_bytes())
        ],
        obus![&base, &clk, annex_b_obu(CLK_HEADER, &[])],
        obus![
            &base,
            &clk,
            annex_b_obu(CLK_HEADER, &[]),
            clk_non_first_tile_group(&mismatch)
        ],
        obus![&base, &clk, td(), clk_non_first_tile_group(&mismatch)],
    ] {
        assert_no_prefix(&validate(&stream), &["frame-header/copy-bits-"]);
    }
    check_err(
        &obus![
            &base,
            &clk,
            annex_b_obu(CLK_HEADER, &[]),
            td(),
            &clk,
            clk_non_first_tile_group(&mismatch)
        ],
        "frame-header/copy-bits-mismatch",
    );

    let mt_copy = multitile_clk_copy_body();
    assert_no_prefix(
        &validate(&obus![
            &s160,
            clk_first_tile_group_multitile_payload(Some((0, 1)), &[0x00, 0xAA, 0xBB]),
            clk_non_first_tile_group_multitile_payload(true, &mt_copy, Some((2, 2)), &[0xCC])
        ]),
        &["tile-payload/", "frame-header/copy-bits-"],
    );
    let mt_first = clk_first_tile_group_multitile_payload(Some((0, 0)), &[0xAA]);
    for (payload, id) in [
        (&[][..], "tile-payload/size-field-truncated"),
        (
            &[250, 0, 0, 0][..],
            "tile-payload/tile-size-overflows-payload",
        ),
    ] {
        check_sec(
            &obus![
                &s160,
                &mt_first,
                clk_non_first_tile_group_multitile_payload(true, &mt_copy, Some((0, 2)), payload)
            ],
            id,
            "5.20.1",
        );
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
    assert_no_prefix(&r, &["frame-header/copy-bits-"]);

    let mut rtg_a = Bits::default();
    tbits! { rtg_a; bit(1), uvlc(0), uvlc(0), bit(1) }
    let mut rtg_b = Bits::default();
    rtg_b.zeros(2);
    assert_no_prefix(
        &validate(&obus![
            &s160,
            annex_b_obu(RTG_HEADER, &rtg_a.into_bytes()),
            annex_b_obu(RTG_HEADER, &rtg_b.into_bytes())
        ]),
        &["tile-payload/", "tile-group/"],
    );
}

pub(in crate::validator::tests) fn conformant_sef_same_triple() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11") }
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}
