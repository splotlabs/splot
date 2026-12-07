// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::types::ObuType;

fn has_err(report: &ValidationReport, rule_id: &str) -> bool {
    report.errors().any(|d| d.rule_id == rule_id)
}

fn ref_sef(slot: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.uvlc(0);
    fb.uvlc(0);
    fb.f(slot, 3);
    fb.bit(1); // derive_sef_order_hint
    fb.bit(1); // trailing_one_bit
    annex_b_obu(REGULAR_SEF_HEADER, &fb.into_bytes())
}

fn ref_inter_tile_group() -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1);
    fb.uvlc(0);
    fb.uvlc(0);
    fb.bit(1);
    fb.bit(0);
    fb.f(0, 1);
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

fn build_inter(spec: InterSpec) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1); // is_first_tile_group
    fb.uvlc(0); // cur_mfh_id
    fb.uvlc(0); // seq_header_id
    fb.bit(1); // frame_is_inter
    fb.bit(u8::from(spec.immediate_output));
    fb.bit(u8::from(!matches!(spec.size_override, SizeOverride::Off)));
    fb.f(0, 1); // order_hint
    fb.bit(u8::from(spec.primary_ref.is_some()));
    fb.bit(0); // disable_cross_frame_cdf_init
    if let Some(primary) = spec.primary_ref {
        fb.f(primary, 3);
    }
    fb.f(spec.refresh, spec.num_ref_frames);
    fb.bit(1); // frame_explicit_ref_frame_map
    fb.f(spec.num_total_refs, 3);
    let slot_bits = ceil_log2_u32(spec.num_ref_frames);
    for _ in 0..spec.num_total_refs {
        fb.f(spec.ref_slot, slot_bits);
    }
    match spec.size_override {
        SizeOverride::Off => {}
        SizeOverride::FromRef => fb.bit(1),
        SizeOverride::Explicit(w, h) => {
            fb.bit(0);
            fb.f(w - 1, 8);
            fb.f(h - 1, 8);
        }
    }
    if let Some(bru_ref) = spec.bru_ref {
        fb.bit(1); // use_bru
        fb.f(bru_ref, ceil_log2_u32(spec.num_total_refs));
        fb.bit(0); // bru_inactive
    }
    fb.bit(0); // allow_screen_content_tools
    fb.bit(0); // allow_intrabc
    fb.bit(0); // use_qtr_precision_mv
    fb.bit(0); // allow_high_precision_mv
    fb.bit(1); // is_filter_switchable
    fb.bit(0); // disable_cdf_update
    annex_b_obu(REGULAR_TILE_GROUP_HEADER, &fb.into_bytes())
}

fn clk_frame_long_term(long_term_id_plus_1: u32, max_mlayer_id: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1);
    fb.uvlc(0);
    fb.uvlc(0);
    fb.f(long_term_id_plus_1, 4);
    fb.bit(1);
    fb.bit(1);
    fb.f(0, 1);
    if max_mlayer_id != 0 {
        fb.f(1, 8);
    }
    fb.f(15, 8);
    fb.f(15, 8);
    fb.bit(0);
    fb.bit(0);
    fb.bit(0);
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
    fb.bit(1);
    fb.uvlc(0);
    fb.uvlc(0);
    fb.bit(0);
    fb.f(1, 3);
    fb.f(ref_long_term_id, 4);
    fb.bit(1);
    fb.f(0, 1);
    if max_mlayer_id != 0 {
        fb.f(0, num_ref_frames);
    }
    fb.f(num_total_refs, 3);
    for _ in 0..num_total_refs {
        fb.f(0, ceil_log2_u32(num_ref_frames));
    }
    fb.f(15, 8);
    fb.f(15, 8);
    if mlayer == 0 {
        annex_b_obu(RAS_HEADER, &fb.into_bytes())
    } else {
        annex_b_obu_with_header(&layer_obu_header(21, 0, mlayer, 0), &fb.into_bytes())
    }
}

fn clk_override_size(width: u32, height: u32, col_inc: u32) -> Vec<u8> {
    let mut fb = Bits::default();
    fb.bit(1);
    fb.uvlc(0);
    fb.uvlc(0);
    fb.bit(1);
    fb.bit(1);
    fb.f(0, 1);
    fb.f(width - 1, 8);
    fb.f(height - 1, 8);
    fb.bit(0);
    fb.bit(0);
    fb.bit(0);
    intra_structure_tail(&mut fb, col_inc);
    fb.bit(0);
    fb.f(0, 2);
    annex_b_obu(CLK_HEADER, &fb.into_bytes())
}

#[test]
fn inter_control_num_total_refs_primary_ref_and_truncation_checks() {
    let seq2 = FrameCoreSeq {
        explicit_ref_frame_map: true,
        num_ref_frames_minus_1: 1,
        ..FrameCoreSeq::base()
    };
    for (num_total_refs, want_err) in [(2, false), (3, true)] {
        let mut data = td_and_frame_core_seq(seq2);
        data.extend(build_inter(InterSpec {
            num_ref_frames: 2,
            num_total_refs,
            ..InterSpec::default()
        }));
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/num-total-refs-out-of-range"),
            want_err,
            "num_total_refs={num_total_refs}: {report}"
        );
    }

    let mut data = td_and_frame_core_seq(seq2);
    let mut fb = Bits::default();
    fb.bit(1);
    fb.uvlc(0);
    fb.uvlc(0);
    fb.bit(1);
    fb.bit(1);
    fb.bit(0);
    fb.f(0, 1);
    fb.bit(0);
    fb.bit(0);
    fb.f(0, 2);
    fb.bit(1);
    fb.f(3, 3);
    let keep = fb.bit_len().div_ceil(8);
    fb.f(0, 1);
    let mut payload = fb.into_bytes();
    payload.truncate(keep);
    data.extend(annex_b_obu(REGULAR_TILE_GROUP_HEADER, &payload));
    let report = Validator::new(false).validate_bytes(&data);
    assert!(has_err(&report, "frame-header/truncated-frame-header"));
    assert!(has_err(&report, "frame-header/num-total-refs-out-of-range"));

    let seq8 = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    for (primary, nrefs, want_err) in [(1, 2, false), (5, 1, true)] {
        let mut data = td_and_frame_core_seq(seq8);
        data.extend(build_inter(InterSpec {
            primary_ref: Some(primary),
            num_total_refs: nrefs,
            ..InterSpec::default()
        }));
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/primary-ref-frame-out-of-range"),
            want_err,
            "primary={primary}, nrefs={nrefs}: {report}"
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
        let mut data = td_and_frame_core_seq(seq);
        data.extend(clk_frame_long_term(6, max_mlayer_id));
        data.extend(temporal_delimiter_obu());
        data.extend(ras_frame_explicit_map_at_layer(0, 3, max_mlayer_id, 8, 1));
        let report = Validator::new(false).validate_bytes(&data);
        assert!(
            has_err(&report, "frame-header/ras-ref-long-term-id-not-in-use"),
            "max_mlayer_id={max_mlayer_id}: {report}"
        );
    }

    let seq = FrameCoreSeq {
        long_term_frame_id_bits: 4,
        explicit_ref_frame_map: true,
        num_ref_frames_minus_1: 1,
        max_mlayer_id: 1,
        ..FrameCoreSeq::base()
    };
    let mut data = td_and_frame_core_seq(seq);
    data.extend(ras_frame_explicit_map_at_layer(0, 3, 1, 2, 3));
    let report = Validator::new(false).validate_bytes(&data);
    assert!(has_err(&report, "frame-header/num-total-refs-out-of-range"));
    assert!(!has_err(
        &report,
        "frame-header/ras-ref-long-term-id-not-in-use"
    ));
}

#[test]
fn bru_conformance_and_reference_size_checks() {
    let bru_seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        enable_bru: true,
        ..FrameCoreSeq::base()
    };
    let bru_rules = [
        "frame-header/bru-ref-out-of-range",
        "frame-header/bru-without-immediate-output",
        "frame-header/bru-ref-refresh-flag-unset",
    ];
    for (imm, nrefs, bru_ref, refresh, expected) in [
        (true, 3, 2, 1, None),
        (true, 3, 3, 1, Some("frame-header/bru-ref-out-of-range")),
        (
            true,
            2,
            0,
            0,
            Some("frame-header/bru-ref-refresh-flag-unset"),
        ),
        (true, 2, 0, 1, None),
        (
            false,
            3,
            2,
            1,
            Some("frame-header/bru-without-immediate-output"),
        ),
    ] {
        let mut data = td_and_frame_core_seq(bru_seq);
        data.extend(build_inter(InterSpec {
            immediate_output: imm,
            num_total_refs: nrefs,
            refresh,
            bru_ref: Some(bru_ref),
            ..InterSpec::default()
        }));
        let report = Validator::new(false).validate_bytes(&data);
        for rule in bru_rules {
            assert_eq!(
                has_err(&report, rule),
                expected == Some(rule),
                "case ({imm},{nrefs},{bru_ref},{refresh}) rule {rule}: {report}"
            );
        }
    }

    for (clk_dims, want_err) in [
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
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/bru-ref-frame-size-mismatch"),
            want_err,
            "clk_dims={clk_dims:?}: {report}"
        );
        assert!(!has_err(&report, "frame-header/ref-frame-scale-ratio"));
    }

    let no_bru = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    let mut data = td_and_frame_core_seq(no_bru);
    data.extend(clk_override_size(16, 8, 0));
    data.extend(build_inter(InterSpec {
        size_override: SizeOverride::Explicit(16, 16),
        ..InterSpec::default()
    }));
    let report = Validator::new(false).validate_bytes(&data);
    assert!(!has_err(
        &report,
        "frame-header/bru-ref-frame-size-mismatch"
    ));
}

#[test]
fn reference_slot_validity_poisoning_and_olk_preservation() {
    let explicit_seq = FrameCoreSeq {
        explicit_ref_frame_map: true,
        ..FrameCoreSeq::base()
    };
    for (with_clk, slot, want_err) in [(true, 3, true), (true, 0, false), (false, 3, false)] {
        let mut data = td_and_frame_core_seq(explicit_seq);
        if with_clk {
            data.extend(clk_frame_decidable(true, true));
        }
        data.extend(build_inter(InterSpec {
            ref_slot: slot,
            ..InterSpec::default()
        }));
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/ref-frame-idx-invalid-slot"),
            want_err,
            "with_clk={with_clk}, slot={slot}: {report}"
        );
    }

    let cases: &[(&str, Vec<Vec<u8>>, bool)] = &[
        (
            "sef_invalid",
            vec![clk_frame_decidable(true, true), ref_sef(3)],
            true,
        ),
        (
            "sef_valid",
            vec![clk_frame_decidable(true, true), ref_sef(0)],
            false,
        ),
        ("sef_unknown", vec![ref_sef(3)], false),
        (
            "inter_poison_valid",
            vec![
                clk_frame_decidable(true, true),
                ref_inter_tile_group(),
                ref_sef(0),
            ],
            false,
        ),
        (
            "inter_poison_invalid",
            vec![
                clk_frame_decidable(true, true),
                ref_inter_tile_group(),
                ref_sef(3),
            ],
            false,
        ),
        (
            "second_clk_resets",
            vec![
                clk_frame_decidable(true, true),
                temporal_delimiter_obu(),
                clk_frame_decidable(true, true),
                ref_sef(5),
            ],
            true,
        ),
    ];
    for (name, obus, want_err) in cases {
        let mut data = seg_td_and_seq();
        for obu in obus {
            data.extend(obu);
        }
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/show-existing-frame-invalid-slot"),
            *want_err,
            "case {name}: {report}"
        );
    }

    let mut data = td_and_frame_core_seq(explicit_seq);
    data.extend(clk_frame_decidable(true, true));
    data.extend(build_inter(InterSpec::default()));
    data.extend(ref_sef(5));
    let report = Validator::new(false).validate_bytes(&data);
    assert!(!has_err(
        &report,
        "frame-header/show-existing-frame-invalid-slot"
    ));

    let key_frame = |obu_type: ObuType, mlayer, order_hint, refresh| {
        let mut fb = Bits::default();
        fb.bit(1);
        fb.uvlc(0);
        fb.uvlc(0);
        if obu_type == ObuType::ClosedLoopKey {
            fb.bit(1);
        }
        fb.bit(0);
        fb.f(order_hint, 1);
        fb.f(refresh, 8);
        fb.bit(0);
        fb.bit(0);
        fb.bit(0);
        intra_structure_tail(&mut fb, 0);
        fb.bit(0);
        fb.f(0, 2);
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
    let mut data = td_and_frame_core_seq(seq);
    data.extend(key_frame(ObuType::ClosedLoopKey, 0, 0, 1));
    data.extend(td_and_frame_core_seq(seq));
    for (mlayer, slot) in [(0, 1), (1, 2)] {
        data.extend(key_frame(ObuType::OpenLoopKey, mlayer, 1, 1 << slot));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(ObuType::RegularSef.raw(), 0, mlayer, 0),
            &ref_sef(slot)[2..],
        ));
    }
    data.extend(temporal_delimiter_obu());
    for (mlayer, slot, invalid) in [(0, 1, false), (1, 2, false), (0, 0, true)] {
        let mut stream = data.clone();
        let inter = build_inter(InterSpec {
            ref_slot: slot,
            ..InterSpec::default()
        });
        stream.extend(annex_b_obu_with_header(
            &layer_obu_header(ObuType::RegularTileGroup.raw(), 0, mlayer, 0),
            &inter[2..],
        ));
        let report = Validator::new(false).validate_bytes(&stream);
        assert_eq!(
            has_err(&report, "frame-header/ref-frame-idx-invalid-slot"),
            invalid,
            "slot {slot}: {report}"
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
    let report = Validator::new(false).validate_bytes(&data);
    assert!(report.errors().any(|d| {
        d.rule_id == "frame-header/frame-size-exceeds-sequence-max"
            && d.byte_offset.map(splot_core::span::ByteOffset::get) == Some(inter_offset)
    }));

    for (ref_dims, slot, frame_dims, want_scale, want_invalid) in [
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
            size_override: SizeOverride::Explicit(frame_dims.0, frame_dims.1),
            ..InterSpec::default()
        }));
        let report = Validator::new(false).validate_bytes(&data);
        assert_eq!(
            has_err(&report, "frame-header/ref-frame-scale-ratio"),
            want_scale,
            "ref={ref_dims:?}, slot={slot}, frame={frame_dims:?}: {report}"
        );
        assert_eq!(
            has_err(&report, "frame-header/ref-frame-idx-invalid-slot"),
            want_invalid,
            "ref={ref_dims:?}, slot={slot}, frame={frame_dims:?}: {report}"
        );
    }
}

#[test]
fn tip_ref_pair_validation_and_truncation_safety() {
    let invalid = include_bytes!(
        "../../../../../tests/conformance/vectors/invalid/syn-tip-intra-pair-72x40.ivf"
    );
    let report = Validator::new(false).validate_bytes(invalid);
    let diag = report
        .errors()
        .find(|d| d.rule_id == "frame-header/tip-ref-pair-ineligible-frame-type")
        .unwrap_or_else(|| panic!("expected TIP pair error: {report}"));
    assert_eq!(diag.spec_section.as_deref(), Some("7.9"));

    for valid in [
        &include_bytes!(
            "../../../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"
        )[..],
        &include_bytes!(
            "../../../../../tests/conformance/vectors/valid/syn-tip-output-window-64x64-q210.ivf"
        )[..],
    ] {
        let report = Validator::new(false).validate_bytes(valid);
        assert!(report.is_conformant(), "valid TIP stream: {report}");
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
        let report = Validator::new(false).validate_bytes(&invalid[..len]);
        saw_trunc |= report
            .errors()
            .any(|d| d.rule_id.contains("truncated") || d.rule_id == "bitstream/empty");
    }
    assert!(saw_trunc);

    let mut annex_b = Vec::new();
    let mut pos = 32;
    let mut last_start = 0;
    while pos + 12 <= invalid.len() {
        let size = u32::from_le_bytes(invalid[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 12;
        last_start = annex_b.len();
        annex_b.extend_from_slice(&invalid[pos..pos + size]);
        pos += size;
    }
    let report = Validator::new(false).validate_bytes(&annex_b[..last_start + 8]);
    assert!(!has_err(
        &report,
        "frame-header/tip-ref-pair-ineligible-frame-type"
    ));
    assert!(!report.is_conformant());
}
