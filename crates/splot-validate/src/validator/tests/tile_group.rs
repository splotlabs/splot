// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn complete_intra_clk_frame_header_body() -> Bits {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), zeros(6) }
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
        Some((start, end)) => {
            crate::validator::tests::fixtures::tbits! { fb; bit(1), f(start, 2), f(end, 2) }
        }
        None => {
            fb.bit(0);
        }
    }
    let bytes = obus![fb.into_bytes(), payload];
    annex_b_obu(CLK_HEADER, &bytes)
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
    if header_present {
        fb.bit(1);
        for &b in copy_body {
            fb.bit(b);
        }
    } else {
        fb.bit(0);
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

#[test]
fn tile_group_cases_1() {
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile(Some((0, 2)))
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-group/")
                    || d.rule_id.starts_with("tile-payload/")),
            "a conforming multi-tile tg range + framing must be silent; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile(None)
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-group/")),
            "an inferred tg range must be silent; report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile(Some((1, 2)))
        ];
        let report = validate(&data);
        assert_err_sec(&report, "tile-group/first-tg-start-not-zero", "6.18");
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile(Some((2, 1)))
        ];
        let report = validate(&data);
        assert_err_sec(&report, "tile-group/tg-end-before-tg-start", "6.18");
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile(Some((0, 3)))
        ];
        let report = validate(&data);
        assert_err_sec(&report, "tile-group/tg-end-out-of-range", "6.18");
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_first_tile_group()
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-group/")),
            "a single-tile frame must not fire any tile-group range diagnostic; \
         report was: {report}"
        );
    }
}

#[test]
fn validator_flags_tile_group_structure_truncation() {
    let mut data = td_and_frame_core_seq(FrameCoreSeq {
        max_frame_width_minus_1: 159,
        max_frame_height_minus_1: 159,
        frame_height_bits_minus_1: 7,
        ..FrameCoreSeq::base()
    });
    let mut fh = Bits::default();
    clk_frame_until_tile_info(&mut fh, 160, 160, (8, 8));
    crate::validator::tests::fixtures::tbits! { fh; raw("11111"), zeros(6) }
    quant_seg_tail(&mut fh);
    fh.zeros(5);
    let fh_bits = fh.bit_len();
    let fh_bytes = fh_bits.div_ceil(8);
    let mut fb = fh;
    crate::validator::tests::fixtures::tbits! { fb; bit(1), f(0, 4), f(8, 4) }
    let mut payload = fb.into_bytes();
    payload.truncate(fh_bytes);
    data.extend(annex_b_obu(CLK_HEADER, &payload));
    let report = validate(&data);
    assert_err_sec(&report, "tile-group/truncated-structure", "6.2.1");
    assert_no_err(&report, "frame-header/truncated-frame-header");
}

#[test]
fn tile_group_batch_1() {
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        fb.bit(1);
        for b in complete_intra_clk_frame_header_body().drain_bits() {
            fb.bit(b);
        }
        assert!(
            !fb.bit_len().is_multiple_of(8),
            "test precondition: the intra header body must end unaligned so \
         byte_alignment() reads pad bits"
        );
        fb.bit(1);
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        assert_err_sec(
            &validate(&data),
            "tile-group/byte-alignment-zero-bit",
            "6.2.4",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 2)), &[])
        ];
        assert_err_sec(
            &validate(&data),
            "tile-payload/size-field-truncated",
            "5.20.1",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 2)), &[250, 0, 0, 0],)
        ];
        assert_err_sec(
            &validate(&data),
            "tile-payload/tile-size-overflows-payload",
            "5.20.1",
        );
    }
    {
        let mut data = td_and_frame_core_seq_160();
        let prefix_len = data.len() as u64;
        data.extend(clk_first_tile_group_multitile_payload(Some((0, 2)), &[]));
        let report = validate(&data);
        assert!(
            report
                .errors()
                .any(|d| d.rule_id == "tile-payload/size-field-truncated"
                    && d.byte_offset.is_some_and(|o| o.get() >= prefix_len)),
            "the framing anchor must be inside the tile-group OBU payload region (>= byte \
         {prefix_len}); report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut fb = Bits::default();
        fb.bit(1);
        for b in complete_intra_clk_frame_header_body().drain_bits() {
            fb.bit(b);
        }
        let mut payload = fb.into_bytes();
        payload.push(0x00);
        data.extend(annex_b_obu(CLK_HEADER, &payload));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-payload/")),
            "a single-tile group with a one-byte coded tile must be framing-silent; \
         report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_first_tile_group()
        ];
        assert_err(&validate(&data), "tile-payload/zero-size-tile");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        let body = complete_intra_clk_frame_header_body().drain_bits();
        data.extend(clk_non_first_tile_group(&body));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "a bit-identical frame_header_copy() must be silent; report was: {report}"
        );
    }
}

#[test]
fn validator_copy_bits_mismatch_anchors_at_offending_bit() {
    let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
    data.extend(clk_first_tile_group());
    let mut body = complete_intra_clk_frame_header_body().drain_bits();
    body[2] ^= 1;
    let non_first_header_offset = (data.len() + 1) as u64;
    data.extend(clk_non_first_tile_group(&body));
    let report = validate(&data);
    let payload_first_byte = non_first_header_offset + 1;
    let precise = report.errors().find(|d| {
        d.rule_id == "frame-header/copy-bits-mismatch"
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(payload_first_byte)
            && d.bit_offset.map(splot_core::span::BitOffset::get) == Some(4)
            && d.message.contains("header_bit[2]")
    });
    assert!(
        precise.is_some(),
        "copy-bits-mismatch must anchor at byte {payload_first_byte} bit 4 (the differing \
         bit), not the OBU header at {non_first_header_offset}, and carry header_bit[2] in \
         the message; report was: {report}"
    );
    assert!(
        !report.errors().any(|d| {
            d.rule_id == "frame-header/copy-bits-mismatch"
                && d.byte_offset.map(splot_core::span::ByteOffset::get)
                    == Some(non_first_header_offset)
        }),
        "the mismatch must not anchor at the OBU header offset; report was: {report}"
    );
}

#[test]
fn tile_group_batch_2() {
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        let body = complete_intra_clk_frame_header_body().drain_bits();
        let mut copy = Bits::default();
        copy.raw("01");
        for b in body {
            copy.bit(b);
        }
        let mut payload = copy.into_bytes();
        payload.truncate(3);
        data.extend(annex_b_obu(CLK_HEADER, &payload));
        let report = validate(&data);
        assert_err(&report, "frame-header/copy-bits-truncated");
        assert_no_err(&report, "frame-header/copy-bits-mismatch");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        let mut fb = Bits::default();
        fb.zeros(2);
        for _ in 0..26 {
            fb.bit(1);
        }
        data.extend(annex_b_obu(CLK_HEADER, &fb.into_bytes()));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "frame_header_present_flag == 0 carries no copy region; report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        let mut first = Bits::default();
        crate::validator::tests::fixtures::tbits! { first; bit(1), uvlc(0), uvlc(0), bit(1) }
        data.extend(annex_b_obu(RTG_HEADER, &first.into_bytes()));
        let mut second = Bits::default();
        crate::validator::tests::fixtures::tbits! { second; raw("01"), f(0xFFFF, 16) }
        data.extend(annex_b_obu(RTG_HEADER, &second.into_bytes()));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "an incomplete first header must leave the copy region unparsed (no copy \
         diagnostic); report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq(FrameCoreSeq::base()),
            clk_first_tile_group(),
            annex_b_obu(CLK_HEADER, &[])
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "an Ambiguous-boundary tile group must make no copy judgment; report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        data.extend(annex_b_obu(CLK_HEADER, &[]));
        let mut mismatched = complete_intra_clk_frame_header_body().drain_bits();
        mismatched[2] ^= 1;
        data.extend(clk_non_first_tile_group(&mismatched));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "a record poisoned by an Ambiguous boundary must not pair with a later flag-0 \
         tile group; report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        data.extend(annex_b_obu(CLK_HEADER, &[]));
        data.extend(temporal_delimiter_obu());
        data.extend(clk_first_tile_group());
        let mut mismatched = complete_intra_clk_frame_header_body().drain_bits();
        mismatched[2] ^= 1;
        data.extend(clk_non_first_tile_group(&mismatched));
        assert_err(&validate(&data), "frame-header/copy-bits-mismatch");
    }
    {
        let mut data = td_and_frame_core_seq(FrameCoreSeq::base());
        data.extend(clk_first_tile_group());
        data.extend(temporal_delimiter_obu());
        let mut mismatched = complete_intra_clk_frame_header_body().drain_bits();
        mismatched[2] ^= 1;
        data.extend(clk_non_first_tile_group(&mismatched));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "a record from a prior temporal unit must not pair across the boundary; \
         report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 1)), &[0x00, 0xAA, 0xBB],),
            clk_non_first_tile_group_multitile_payload(
                true,
                &multitile_clk_copy_body(),
                Some((2, 2)),
                &[0xCC],
            )
        ];
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-payload/")
                    || d.rule_id.starts_with("frame-header/copy-bits-")),
            "a conformant continuation tile group must be framing- and copy-silent; \
         report was: {report}"
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 0)), &[0xAA],),
            clk_non_first_tile_group_multitile_payload(
                true,
                &multitile_clk_copy_body(),
                Some((0, 2)),
                &[],
            )
        ];
        assert_err_sec(
            &validate(&data),
            "tile-payload/size-field-truncated",
            "5.20.1",
        );
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 0)), &[0xAA],),
            clk_non_first_tile_group_multitile_payload(
                true,
                &multitile_clk_copy_body(),
                Some((0, 2)),
                &[250, 0, 0, 0],
            )
        ];
        assert_err_sec(
            &validate(&data),
            "tile-payload/tile-size-overflows-payload",
            "5.20.1",
        );
    }
    {
        let mut data = td_and_frame_core_seq_160();
        data.extend(clk_first_tile_group_multitile_payload(
            Some((0, 0)),
            &[0xAA],
        ));
        let mut copy = multitile_clk_copy_body();
        copy[2] ^= 1;
        data.extend(clk_non_first_tile_group_multitile_payload(
            true,
            &copy,
            Some((0, 2)),
            &[],
        ));
        let report = validate(&data);
        assert_err(&report, "frame-header/copy-bits-mismatch");
        assert_err(&report, "tile-payload/size-field-truncated");
    }
    {
        let data = obus![
            td_and_frame_core_seq_160(),
            clk_first_tile_group_multitile_payload(Some((0, 0)), &[0xAA],),
            clk_non_first_tile_group_multitile_payload(false, &[], Some((0, 2)), &[],)
        ];
        let report = validate(&data);
        assert_err_sec(&report, "tile-payload/size-field-truncated", "5.20.1");
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("frame-header/copy-bits-")),
            "the frame_header_present == 0 arm carries no copy region; report was: {report}"
        );
    }
    {
        let mut data = td_and_frame_core_seq_160();
        let mut first = Bits::default();
        crate::validator::tests::fixtures::tbits! { first; bit(1), uvlc(0), uvlc(0), bit(1) }
        data.extend(annex_b_obu(RTG_HEADER, &first.into_bytes()));
        let mut second = Bits::default();
        second.zeros(2);
        data.extend(annex_b_obu(RTG_HEADER, &second.into_bytes()));
        let report = validate(&data);
        assert!(
            !report
                .errors()
                .any(|d| d.rule_id.starts_with("tile-payload/")
                    || d.rule_id.starts_with("tile-group/")),
            "a continuation with no recorded first-header layout must leave the §5.19 \
         structure unparsed; report was: {report}"
        );
    }
}

pub(in crate::validator::tests) fn conformant_sef_same_triple() -> Vec<u8> {
    let mut fb = Bits::default();
    crate::validator::tests::fixtures::tbits! { fb; uvlc(0), uvlc(0), f(0, 3), raw("11") }
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}
