// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;
use splot_core::types::ObuType;

fn has_err(r: &ValidationReport, id: &str) -> bool {
    r.errors().any(|d| d.rule_id == id)
}

fn ref_sef(slot: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; uvlc(0), uvlc(0), f(slot, 3), raw("11") }
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}

fn ref_inter_tile_group() -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), zeros(2) }
    annex_b_obu(REGULAR_TILE_GROUP_HEADER, &fb.into_bytes())
}

#[derive(Clone, Copy)]
enum SizeOverride {
    Off,
    FromRef,
    Explicit(u32, u32),
}

#[derive(Clone, Copy)]
struct InterSpec {
    immediate_output: bool,
    primary_ref: Option<u32>,
    num_ref_frames: u32,
    refresh: u32,
    num_total_refs: u32,
    ref_slot: u32,
    size_override: SizeOverride,
    bru_ref: Option<u32>,
}

impl Default for InterSpec {
    fn default() -> Self {
        Self {
            immediate_output: true,
            primary_ref: None,
            num_ref_frames: 8,
            refresh: 0,
            num_total_refs: 1,
            ref_slot: 0,
            size_override: SizeOverride::Off,
            bru_ref: None,
        }
    }
}

fn build_inter(s: InterSpec) -> Vec<u8> {
    let mut fb = Bits::default();
    let sz_ovr = u8::from(!matches!(s.size_override, SizeOverride::Off));
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(1), bit(u8::from(s.immediate_output)), bit(sz_ovr),
    f(0, 1), bit(u8::from(s.primary_ref.is_some())), bit(0) }
    if let Some(p) = s.primary_ref {
        fb.f(p, 3);
    }
    tbits! { fb; f(s.refresh, s.num_ref_frames), bit(1), f(s.num_total_refs, 3) }
    let slot_bits = ceil_log2_u32(s.num_ref_frames);
    for _ in 0..s.num_total_refs {
        fb.f(s.ref_slot, slot_bits);
    }
    match s.size_override {
        SizeOverride::Off => {}
        SizeOverride::FromRef => fb.bit(1),
        SizeOverride::Explicit(w, h) => tbits! { fb; bit(0), f(w - 1, 8), f(h - 1, 8) },
    }
    if let Some(bru) = s.bru_ref {
        tbits! { fb; bit(1), f(bru, ceil_log2_u32(s.num_total_refs)), bit(0) }
    }
    tbits! { fb; zeros(4), raw("10") }
    annex_b_obu(REGULAR_TILE_GROUP_HEADER, &fb.into_bytes())
}

fn clk_frame_long_term(long_term_id_plus_1: u32, max_mlayer_id: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), f(long_term_id_plus_1, 4), raw("11"), f(0, 1) }
    if max_mlayer_id != 0 {
        fb.f(1, 8);
    }
    tbits! { fb; f(15, 8), f(15, 8), zeros(3) }
    intra_structure_tail(&mut fb, 0);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

pub(in crate::validator::tests) fn ras_frame_explicit_map_at_layer(
    mlayer: u8,
    ref_long_term_id: u32,
    max_mlayer_id: u32,
    num_ref_frames: u32,
    num_total_refs: u32,
) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), bit(0), f(1, 3), f(ref_long_term_id, 4), bit(1), f(0, 1) }
    if max_mlayer_id != 0 {
        fb.f(0, num_ref_frames);
    }
    fb.f(num_total_refs, 3);
    for _ in 0..num_total_refs {
        fb.f(0, ceil_log2_u32(num_ref_frames));
    }
    tbits! { fb; f(15, 8), f(15, 8) }
    if mlayer == 0 {
        annex_b_obu(RAS_HEADER, &fb.into_bytes())
    } else {
        annex_b_obu_with_header(&layer_obu_header(21, 0, mlayer, 0), &fb.into_bytes())
    }
}

fn clk_override_size(width: u32, height: u32, col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    tbits! { fb; bit(1), uvlc(0), uvlc(0), raw("11"), f(0, 1), f(width - 1, 8), f(height - 1, 8), zeros(3) }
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
    for (num_total_refs, want) in [(2, false), (3, true)] {
        let data = obus![
            td_and_frame_core_seq(seq2),
            build_inter(InterSpec {
                num_ref_frames: 2,
                num_total_refs,
                ..InterSpec::default()
            })
        ];
        assert_eq!(
            has_err(&validate(&data), "frame-header/num-total-refs-out-of-range"),
            want
        );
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
    let seq8 = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    for (primary, nrefs, want) in [(1, 2, false), (5, 1, true)] {
        let data = obus![
            td_and_frame_core_seq(seq8),
            build_inter(InterSpec {
                primary_ref: Some(primary),
                num_total_refs: nrefs,
                ..InterSpec::default()
            })
        ];
        assert_eq!(
            has_err(
                &validate(&data),
                "frame-header/primary-ref-frame-out-of-range"
            ),
            want
        );
    }
}

#[test]
fn ras_ref_long_term_checks_cover_grounded_and_unknown_slots() {
    for max_mlayer_id in [0, 1] {
        let seq = FrameCoreSeq {
            long_term_frame_id_bits: 4,
            explicit_ref_frame_map: true,
            max_mlayer_id,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            clk_frame_long_term(6, max_mlayer_id),
            td(),
            ras_frame_explicit_map_at_layer(0, 3, max_mlayer_id, 8, 1)
        ];
        check_err(&data, "frame-header/ras-ref-long-term-id-not-in-use");
    }
    let seq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        explicit_ref_frame_map: true,
        num_ref_frames_minus_1: 1,
        max_mlayer_id: 1,
        ..FrameCoreSeq::base()
    };
    let r = validate(&obus![
        td_and_frame_core_seq(seq),
        ras_frame_explicit_map_at_layer(0, 3, 1, 2, 3)
    ]);
    assert_err(&r, "frame-header/num-total-refs-out-of-range");
    assert_no_err(&r, "frame-header/ras-ref-long-term-id-not-in-use");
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
    for (imm, nrefs, bru_ref, refresh, want) in [
        (true, 3, 2, 1, None),
        (true, 3, 3, 1, Some(rules[0])),
        (true, 2, 0, 0, Some(rules[2])),
        (true, 2, 0, 1, None),
        (false, 3, 2, 1, Some(rules[1])),
    ] {
        let data = obus![
            td_and_frame_core_seq(bru_seq),
            build_inter(InterSpec {
                immediate_output: imm,
                num_total_refs: nrefs,
                refresh,
                bru_ref: Some(bru_ref),
                ..InterSpec::default()
            })
        ];
        let r = validate(&data);
        for rule in rules {
            assert_eq!(has_err(&r, rule), want == Some(rule), "{rule}: {r}");
        }
    }
    for (clk_dims, want) in [
        (Some((16, 16)), false),
        (Some((16, 8)), true),
        (None, false),
    ] {
        let mut data = td_and_frame_core_seq(bru_seq);
        if let Some((w, h)) = clk_dims {
            data.extend(clk_override_size(w, h, 0));
        }
        data.extend(build_inter(InterSpec {
            num_total_refs: 2,
            refresh: 1,
            bru_ref: Some(0),
            ..InterSpec::default()
        }));
        let r = validate(&data);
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
    check_ok(
        &obus![
            td_and_frame_core_seq(no_bru),
            clk_override_size(16, 8, 0),
            build_inter(InterSpec {
                size_override: SizeOverride::Explicit(16, 16),
                ..InterSpec::default()
            })
        ],
        "frame-header/bru-ref-frame-size-mismatch",
    );
}

#[test]
fn reference_slot_validity_poisoning_and_olk_preservation() {
    let explicit_seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    for (with_clk, slot, want) in [(true, 3, true), (true, 0, false), (false, 3, false)] {
        let mut data = td_and_frame_core_seq(explicit_seq);
        if with_clk {
            data.extend(clk_frame_decidable(true, true));
        }
        data.extend(build_inter(InterSpec {
            ref_slot: slot,
            ..InterSpec::default()
        }));
        assert_eq!(
            has_err(&validate(&data), "frame-header/ref-frame-idx-invalid-slot"),
            want
        );
    }
    let clk = clk_frame_decidable(true, true);
    let inter = ref_inter_tile_group();
    for (stream, want) in [
        (obus![&clk, ref_sef(3)], true),
        (obus![&clk, ref_sef(0)], false),
        (ref_sef(3), false),
        (obus![&clk, &inter, ref_sef(0)], false),
        (obus![&clk, &inter, ref_sef(3)], false),
        (obus![&clk, td(), &clk, ref_sef(5)], true),
    ] {
        let r = validate(&obus![seg_td_and_seq(), stream]);
        assert_eq!(
            has_err(&r, "frame-header/show-existing-frame-invalid-slot"),
            want
        );
    }
    check_ok(
        &obus![
            td_and_frame_core_seq(explicit_seq),
            &clk,
            build_inter(InterSpec::default()),
            ref_sef(5)
        ],
        "frame-header/show-existing-frame-invalid-slot",
    );
    let key_frame = |obu_type: ObuType, mlayer, order_hint, refresh| {
        let mut fb = Bits::default();
        tbits! { fb; bit(1), uvlc(0), uvlc(0) }
        if obu_type == ObuType::ClosedLoopKey {
            fb.bit(1);
        }
        tbits! { fb; bit(0), f(order_hint, 1), f(refresh, 8), zeros(3) }
        intra_structure_tail(&mut fb, 0);
        fb.zeros(3);
        annex_b_obu_with_header(
            &layer_obu_header(obu_type.raw(), 0, mlayer, 0),
            &fb.into_bytes(),
        )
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
    for (mlayer, slot) in [(0, 1), (1, 2)] {
        base.extend(key_frame(ObuType::OpenLoopKey, mlayer, 1, 1 << slot));
        base.extend(annex_b_obu_with_header(
            &layer_obu_header(ObuType::RegularSef.raw(), 0, mlayer, 0),
            &ref_sef(slot)[2..],
        ));
    }
    base.extend(td());
    for (mlayer, slot, invalid) in [(0, 1, false), (1, 2, false), (0, 0, true)] {
        let inter = build_inter(InterSpec {
            ref_slot: slot,
            ..InterSpec::default()
        });
        let data = obus![
            &base,
            annex_b_obu_with_header(
                &layer_obu_header(ObuType::RegularTileGroup.raw(), 0, mlayer, 0),
                &inter[2..]
            )
        ];
        assert_eq!(
            has_err(&validate(&data), "frame-header/ref-frame-idx-invalid-slot"),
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
    let mut data = td_and_frame_core_seq(seq);
    let clk = clk_override_size(256, 8, 1);
    let inter_offset = (data.len() + clk.len()) as u64 + 1;
    data.extend(clk);
    data.extend(build_inter(InterSpec {
        size_override: SizeOverride::FromRef,
        ..InterSpec::default()
    }));
    assert!(validate(&data).errors().any(|d| {
        d.rule_id == "frame-header/frame-size-exceeds-sequence-max"
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(inter_offset)
    }));
    for (ref_dims, slot, (fw, fh), want_scale, want_invalid) in [
        (Some((16, 16)), 0, (16, 16), false, false),
        (Some((16, 16)), 0, (8, 8), false, false),
        (None, 0, (1, 1), false, false),
        (Some((16, 16)), 0, (7, 16), true, false),
        (Some((16, 16)), 0, (16, 7), true, false),
        (Some((15, 15)), 0, (241, 15), true, false),
        (Some((15, 15)), 0, (15, 241), true, false),
        (Some((16, 16)), 3, (7, 16), false, true),
    ] {
        let mut data = td_and_frame_core_seq(seq);
        if let Some((rw, rh)) = ref_dims {
            data.extend(clk_override_size(rw, rh, 1));
        }
        data.extend(build_inter(InterSpec {
            ref_slot: slot,
            size_override: SizeOverride::Explicit(fw, fh),
            ..InterSpec::default()
        }));
        let r = validate(&data);
        assert_eq!(
            has_err(&r, "frame-header/ref-frame-scale-ratio"),
            want_scale
        );
        assert_eq!(
            has_err(&r, "frame-header/ref-frame-idx-invalid-slot"),
            want_invalid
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
        let r = validate(valid);
        assert!(r.is_conformant(), "valid TIP stream: {r}");
    }
    let mut saw_trunc = false;
    for len in [
        0,
        16,
        32,
        44,
        invalid.len() / 2,
        invalid.len() - 64,
        invalid.len() - 1,
    ] {
        saw_trunc |= validate(&invalid[..len])
            .errors()
            .any(|d| d.rule_id.contains("truncated") || d.rule_id == "bitstream/empty");
    }
    assert!(saw_trunc);
    let mut annex_b = Vec::new();
    let mut pos = 32;
    while pos + 12 <= invalid.len() {
        let size = u32::from_le_bytes(invalid[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        annex_b.extend_from_slice(&invalid[pos..pos + size]);
        pos += size;
    }
    let tip_pos = validate(&annex_b)
        .errors()
        .find(|d| d.rule_id == "frame-header/tip-ref-pair-ineligible-frame-type")
        .and_then(|d| d.byte_offset)
        .expect("TIP OBU")
        .get() as usize;
    let mut prefix = splot_core::write::BitWriter::new();
    let mut tip_obu = None;
    for o in splot_core::annexb::parse_annex_b_obus(&annex_b).unwrap() {
        if o.offset.get() as usize == tip_pos {
            tip_obu = Some(o);
            break;
        }
        splot_core::write::write_annexb_obu(&mut prefix, &o.header, o.payload).unwrap();
    }
    let tip_obu = tip_obu.expect("TIP OBU");
    let mut w = splot_core::write::BitWriter::new();
    splot_core::write::write_annexb_obu(&mut w, &tip_obu.header, &tip_obu.payload[..2]).unwrap();
    let r = validate(&obus![prefix.into_bytes(), w.into_bytes()]);
    assert_err(&r, "frame-header/truncated-frame-header");
    assert_no_err(&r, "frame-header/tip-ref-pair-ineligible-frame-type");
}
