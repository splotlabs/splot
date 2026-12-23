// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;
use splot_core::types::ObuType;

fn has_err(r: &ValidationReport, id: &str) -> bool {
    r.errors().any(|d| d.rule_id == id)
}
fn ref_sef(slot: u32) -> Vec<u8> {
    bits_obu!(REGULAR_SEF_HEADER; uvlc(0), uvlc(0), f(slot, 3), raw("11"))
}
fn ref_inter_tg() -> Vec<u8> {
    bits_obu!(REGULAR_TILE_GROUP_HEADER; bit(1), uvlc(0), uvlc(0), bit(1), zeros(2))
}

#[derive(Clone, Copy)]
enum SizeOvr {
    Off,
    FromRef,
    Explicit(u32, u32),
}

#[expect(clippy::too_many_arguments, reason = "one for each header field")]
fn inter(
    imm: bool,
    primary: Option<u32>,
    nref: u32,
    refresh: u32,
    ntotal: u32,
    slot: u32,
    size: SizeOvr,
    bru: Option<u32>,
) -> Vec<u8> {
    let mut fb = Bits::default();
    let ovr = u8::from(!matches!(size, SizeOvr::Off));
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), bit(u8::from(imm)), bit(ovr), f(0, 1), bit(u8::from(primary.is_some())), bit(0) }
    if let Some(p) = primary {
        fb.f(p, 3);
    }
    tbits! { fb; f(refresh, nref), bit(1), f(ntotal, 3) }
    for _ in 0..ntotal {
        fb.f(slot, ceil_log2_u32(nref));
    }
    match size {
        SizeOvr::Off => {}
        SizeOvr::FromRef => fb.bit(1),
        SizeOvr::Explicit(w, h) => tbits! { fb; bit(0), f(w - 1, 8), f(h - 1, 8) },
    }
    if let Some(b) = bru {
        tbits! { fb; bit(1), f(b, ceil_log2_u32(ntotal)), bit(0) }
    }
    tbits! { fb; zeros(4), raw("10") }
    annex_b_obu(REGULAR_TILE_GROUP_HEADER, &fb.into_bytes())
}

fn clk_lt(lt_plus1: u32, max_m: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), f(lt_plus1, 4), raw("11"), f(0, 1) }
    if max_m != 0 {
        fb.f(1, 8);
    }
    tbits! { fb; f(15, 8), f(15, 8), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(crate) fn ras_frame_explicit_map_at_layer(
    mlayer: u8,
    ref_lt: u32,
    max_m: u32,
    nref: u32,
    ntotal: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0), f(1, 3), f(ref_lt, 4), bit(1), f(0, 1) }
    if max_m != 0 {
        fb.f(0, nref);
    }
    fb.f(ntotal, 3);
    for _ in 0..ntotal {
        fb.f(0, ceil_log2_u32(nref));
    }
    tbits! { fb; f(15, 8), f(15, 8) }
    let bytes = fb.into_bytes();
    if mlayer == 0 {
        annex_b_obu(RAS_HEADER, &bytes)
    } else {
        annex_b_obu_with_header(&layer_obu_header(21, 0, mlayer, 0), &bytes)
    }
}

fn clk_size(w: u32, h: u32, col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("11"), f(0, 1), f(w - 1, 8), f(h - 1, 8), zeros(3) }
    intra_structure_tail(&mut fb, col_inc);
    fb.zeros(3);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn inter_control_num_total_refs_primary_ref_and_truncation_checks() {
    let seq2 = FrameCoreSeq {
        explicit_ref_frame_map: true,
        num_ref_frames_minus_1: 1,
        ..FrameCoreSeq::base()
    };
    let seq8 = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    chk_cases! {
        "frame-header/num-total-refs-out-of-range" =>
            [td_and_frame_core_seq(seq2), inter(true, None, 2, 0, 2, 0, SizeOvr::Off, None)] => false,
            [td_and_frame_core_seq(seq2), inter(true, None, 2, 0, 3, 0, SizeOvr::Off, None)] => true;
        "frame-header/primary-ref-frame-out-of-range" =>
            [td_and_frame_core_seq(seq8), inter(true, Some(1), 8, 0, 2, 0, SizeOvr::Off, None)] => false,
            [td_and_frame_core_seq(seq8), inter(true, Some(5), 8, 0, 1, 0, SizeOvr::Off, None)] => true;
    }
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("11"), zeros(6), bit(1), f(3, 3) }
    let keep = fb.bit_len().div_ceil(8);
    fb.f(0, 1);
    let mut payload = fb.into_bytes();
    payload.truncate(keep);
    let r = validate(&obus![
        td_and_frame_core_seq(seq2),
        annex_b_obu(REGULAR_TILE_GROUP_HEADER, &payload)
    ]);
    assert_err(&r, "frame-header/truncated-frame-header");
    assert_err(&r, "frame-header/num-total-refs-out-of-range");
}

#[test]
fn ras_ref_long_term_checks_cover_grounded_and_unknown_slots() {
    for max_m in [0, 1] {
        let seq = FrameCoreSeq {
            long_term_frame_id_bits: 4,
            explicit_ref_frame_map: true,
            max_mlayer_id: max_m,
            ..FrameCoreSeq::base()
        };
        chk!(err "frame-header/ras-ref-long-term-id-not-in-use"; td_and_frame_core_seq(seq), clk_lt(6, max_m), td(), ras_frame_explicit_map_at_layer(0, 3, max_m, 8, 1));
    }
    let seq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        explicit_ref_frame_map: true,
        num_ref_frames_minus_1: 1,
        max_mlayer_id: 1,
        ..FrameCoreSeq::base()
    };
    chk!(both "frame-header/num-total-refs-out-of-range", "frame-header/ras-ref-long-term-id-not-in-use"; td_and_frame_core_seq(seq), ras_frame_explicit_map_at_layer(0, 3, 1, 2, 3));
}

#[test]
fn bru_conformance_and_reference_size_checks() {
    let bru_seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        enable_bru: true,
        ..FrameCoreSeq::base()
    };
    let rules = [
        "frame-header/bru-ref-out-of-range",
        "frame-header/bru-without-immediate-output",
        "frame-header/bru-ref-refresh-flag-unset",
    ];
    for (imm, ntotal, bru, refresh, want) in [
        (true, 3, 2, 1, None),
        (true, 3, 3, 1, Some(rules[0])),
        (true, 2, 0, 0, Some(rules[2])),
        (true, 2, 0, 1, None),
        (false, 3, 2, 1, Some(rules[1])),
    ] {
        let r = validate(&obus![
            td_and_frame_core_seq(bru_seq),
            inter(imm, None, 8, refresh, ntotal, 0, SizeOvr::Off, Some(bru))
        ]);
        for rule in rules {
            assert_eq!(has_err(&r, rule), want == Some(rule), "{rule}: {r}");
        }
    }
    for (dims, want) in [
        (Some((16, 16)), false),
        (Some((16, 8)), true),
        (None, false),
    ] {
        let mut d = td_and_frame_core_seq(bru_seq);
        if let Some((w, h)) = dims {
            d.extend(clk_size(w, h, 0));
        }
        d.extend(inter(true, None, 8, 1, 2, 0, SizeOvr::Off, Some(0)));
        let r = validate(&d);
        assert_eq!(
            has_err(&r, "frame-header/bru-ref-frame-size-mismatch"),
            want
        );
        assert_no_err(&r, "frame-header/ref-frame-scale-ratio");
    }
    let no_bru = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    chk!(ok "frame-header/bru-ref-frame-size-mismatch"; td_and_frame_core_seq(no_bru), clk_size(16, 8, 0), inter(true, None, 8, 0, 1, 0, SizeOvr::Explicit(16, 16), None));
}

#[test]
fn reference_slot_validity_poisoning_and_olk_preservation() {
    let explicit = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    let (clk, tg) = (clk_frame_decidable(true, true), ref_inter_tg());
    let s = td_and_frame_core_seq(explicit);
    let b = seg_td_and_seq();
    chk_cases! {
        "frame-header/ref-frame-idx-invalid-slot" =>
            [&s, &clk, inter(true, None, 8, 0, 1, 3, SizeOvr::Off, None)] => true,
            [&s, &clk, inter(true, None, 8, 0, 1, 0, SizeOvr::Off, None)] => false,
            [&s, inter(true, None, 8, 0, 1, 3, SizeOvr::Off, None)] => false;
        "frame-header/show-existing-frame-invalid-slot" =>
            [&b, &clk, ref_sef(3)] => true, [&b, &clk, ref_sef(0)] => false, [&b, ref_sef(3)] => false,
            [&b, &clk, &tg, ref_sef(0)] => false, [&b, &clk, &tg, ref_sef(3)] => false, [&b, &clk, td(), &clk, ref_sef(5)] => true,
            [&s, &clk, inter(true, None, 8, 0, 1, 0, SizeOvr::Off, None), ref_sef(5)] => false;
    }
    let key_frame = |ty: ObuType, m, oh, refresh| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0) }
        if ty == ObuType::ClosedLoopKey {
            fb.bit(1);
        }
        tbits! { fb; bit(0), f(oh, 1), f(refresh, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        fb.zeros(3);
        annex_b_obu_with_header(&layer_obu_header(ty.raw(), 0, m, 0), &fb.into_bytes())
    };
    let seq = FrameCoreSeq {
        max_mlayer_id: 1,
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    let mut base = obus![
        td_and_frame_core_seq(seq),
        key_frame(ObuType::ClosedLoopKey, 0, 0, 1),
        td_and_frame_core_seq(seq)
    ];
    for (m, slot) in [(0, 1), (1, 2)] {
        base.extend(key_frame(ObuType::OpenLoopKey, m, 1, 1 << slot));
        base.extend(annex_b_obu_with_header(
            &layer_obu_header(ObuType::RegularSef.raw(), 0, m, 0),
            &ref_sef(slot)[2..],
        ));
    }
    base.extend(td());
    for (m, slot, invalid) in [(0, 1, false), (1, 2, false), (0, 0, true)] {
        let f = inter(true, None, 8, 0, 1, slot, SizeOvr::Off, None);
        let d = obus![
            &base,
            annex_b_obu_with_header(
                &layer_obu_header(ObuType::RegularTileGroup.raw(), 0, m, 0),
                &f[2..]
            )
        ];
        assert_eq!(
            has_err(&validate(&d), "frame-header/ref-frame-idx-invalid-slot"),
            invalid
        );
    }
}

#[test]
fn reference_size_propagation_and_scaling_ratio_checks() {
    let seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    let mut d = td_and_frame_core_seq(seq);
    let clk = clk_size(256, 8, 1);
    let inter_off = (d.len() + clk.len()) as u64 + 1;
    d.extend(clk);
    d.extend(inter(true, None, 8, 0, 1, 0, SizeOvr::FromRef, None));
    assert!(validate(&d).errors().any(|e| e.rule_id
        == "frame-header/frame-size-exceeds-sequence-max"
        && e.byte_offset.map(splot_core::span::ByteOffset::get) == Some(inter_off)));
    for (rdims, slot, (fw, fh), want_scale, want_inv) in [
        (Some((16, 16)), 0, (16, 16), false, false),
        (Some((16, 16)), 0, (8, 8), false, false),
        (None, 0, (1, 1), false, false),
        (Some((16, 16)), 0, (7, 16), true, false),
        (Some((16, 16)), 0, (16, 7), true, false),
        (Some((15, 15)), 0, (241, 15), true, false),
        (Some((15, 15)), 0, (15, 241), true, false),
        (Some((16, 16)), 3, (7, 16), false, true),
    ] {
        let mut d = td_and_frame_core_seq(seq);
        if let Some((rw, rh)) = rdims {
            d.extend(clk_size(rw, rh, 1));
        }
        d.extend(inter(
            true,
            None,
            8,
            0,
            1,
            slot,
            SizeOvr::Explicit(fw, fh),
            None,
        ));
        let r = validate(&d);
        assert_eq!(
            (
                has_err(&r, "frame-header/ref-frame-scale-ratio"),
                has_err(&r, "frame-header/ref-frame-idx-invalid-slot")
            ),
            (want_scale, want_inv)
        );
    }
}

#[test]
fn tip_ref_pair_validation_and_truncation_safety() {
    let invalid = include_bytes!(
        "../../../../../tests/conformance/vectors/invalid/syn-tip-intra-pair-72x40.ivf"
    );
    check_sec(
        invalid,
        "frame-header/tip-ref-pair-ineligible-frame-type",
        "7.9",
    );
    for valid in [
        &include_bytes!(
            "../../../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"
        )[..],
        &include_bytes!(
            "../../../../../tests/conformance/vectors/valid/syn-tip-output-window-64x64-q210.ivf"
        )[..],
    ] {
        assert!(validate(valid).is_conformant());
    }
    assert!(
        [
            0,
            16,
            32,
            44,
            invalid.len() / 2,
            invalid.len() - 64,
            invalid.len() - 1
        ]
        .into_iter()
        .any(|n| validate(&invalid[..n])
            .errors()
            .any(|e| e.rule_id.contains("truncated") || e.rule_id == "bitstream/empty"))
    );
    let (mut annex_b, mut pos) = (Vec::new(), 32);
    while pos + 12 <= invalid.len() {
        let size = u32::from_le_bytes(invalid[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        annex_b.extend_from_slice(&invalid[pos..pos + size]);
        pos += size;
    }
    let tip_pos = validate(&annex_b)
        .errors()
        .find(|e| e.rule_id == "frame-header/tip-ref-pair-ineligible-frame-type")
        .and_then(|e| e.byte_offset)
        .expect("TIP")
        .get() as usize;
    let (mut prefix, mut tip_obu) = (splot_core::write::BitWriter::new(), None);
    for o in splot_core::annexb::parse_annex_b_obus(&annex_b).unwrap() {
        if o.offset.get() as usize == tip_pos {
            tip_obu = Some(o);
            break;
        }
        splot_core::write::write_annexb_obu(&mut prefix, &o.header, o.payload).unwrap();
    }
    let tip_obu = tip_obu.expect("TIP");
    let mut w = splot_core::write::BitWriter::new();
    splot_core::write::write_annexb_obu(&mut w, &tip_obu.header, &tip_obu.payload[..2]).unwrap();
    chk!(both "frame-header/truncated-frame-header", "frame-header/tip-ref-pair-ineligible-frame-type"; prefix.into_bytes(), w.into_bytes());
}

#[test]
fn reused_filter_parameters_must_exist_in_the_reference() {
    const CCSO: &str = "frame-header/ccso-ref-not-reusable";
    macro_rules! flipped_bits {
        ($($file:literal, $bit:literal, $rule:expr, $defect:literal;)+) => {$({
            let mut stream = include_bytes!(concat!("../../../../../tests/conformance/vectors/valid/", $file)).to_vec();
            check_ok(&stream, $rule);
            stream[$bit / 8] ^= 0x80 >> ($bit % 8);
            check_msg(&stream, $rule, $defect);
        })+};
    }
    flipped_bits! {
        "syn-warp-global-mono-176x144-q160.ivf", 11618, "frame-header/lr-ref-without-frame-filters", "RefFrameFiltersOn";
        "syn-2frame-ccso-reuse-inter-64x64-10bit.ivf", 623, CCSO, "SavedCcsoPlanes";
        "syn-intrabc-inter-local-128x64.ivf", 28843, CCSO, "NumTotalRefs";
        "syn-5frame-restricted-switch-temporal-mv-176x144.ivf", 65319, CCSO, "RESTRICTED_OH";
        "syn-scaled-lowdelay-420-10bit-200x150-q200.ivf", 4449, CCSO, "MiRows";
        "syn-12frame-sframe-ref-chain-topo-sort-176x144.ivf", 620, CCSO, "SavedCcsoLumaSizeLog2 differs";
        "syn-2frame-ccso-reuse-inter-64x64-10bit.ivf", 545, CCSO, "CCSO_LUMA_SIZE_LOG2";
    }
}
