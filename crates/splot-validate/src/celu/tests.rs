// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::obu::ObuHeader;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

type RoleStep = (ObuType, CeluRole);
type Step = (u8, u8, RoleStep);
type DohStep = (Option<Option<u32>>, Option<Step>);

const fn mk(
    ty: ObuType,
    boundary: FrameBoundary,
    output: Option<bool>,
    order_hint: Option<u32>,
    order_hint_bits: Option<u32>,
) -> RoleStep {
    (
        ty,
        CeluRole::Frame(FrameFacts {
            boundary,
            output,
            order_hint,
            order_hint_bits,
        }),
    )
}
const fn opens(ty: ObuType, out: Option<bool>, oh: Option<u32>) -> RoleStep {
    mk(ty, FrameBoundary::OpensNewUnit, out, oh, None)
}
const fn cont(ty: ObuType, out: Option<bool>, oh: Option<u32>) -> RoleStep {
    mk(ty, FrameBoundary::ContinuesUnit, out, oh, None)
}
const fn ambig(ty: ObuType, out: Option<bool>, oh: Option<u32>) -> RoleStep {
    mk(ty, FrameBoundary::Ambiguous, out, oh, None)
}
const fn out_f(oh: u32) -> RoleStep {
    opens(ObuType::RegularTileGroup, Some(true), Some(oh))
}
const fn non_out(ty: ObuType) -> RoleStep {
    opens(ty, Some(false), Some(0))
}
const fn clk(out: bool) -> RoleStep {
    opens(ObuType::ClosedLoopKey, Some(out), Some(0))
}
const fn lead(ty: ObuType) -> RoleStep {
    opens(ty, Some(true), Some(0))
}
const fn s(m: u8, r: RoleStep) -> Step {
    (0, m, r)
}
const fn df(x: u8, oh: u32, bits: u32) -> DohStep {
    (
        Some(Some(bits)),
        Some((
            x,
            0,
            mk(
                ObuType::RegularTileGroup,
                FrameBoundary::OpensNewUnit,
                Some(true),
                Some(oh),
                Some(bits),
            ),
        )),
    )
}
const fn db(bits: Option<u32>) -> DohStep {
    (Some(bits), None)
}
const fn dn(x: u8, r: RoleStep) -> DohStep {
    (None, Some((x, 0, r)))
}
const fn du(b: Option<u32>, x: u8, r: RoleStep) -> DohStep {
    (Some(b), Some((x, 0, r)))
}

const LCR: RoleStep = (
    ObuType::LayerConfigurationRecord,
    CeluRole::LayerConfigurationRecord,
);
const OPS: RoleStep = (ObuType::OperatingPointSet, CeluRole::OperatingPointSet);
const ATLAS: RoleStep = (ObuType::AtlasSegment, CeluRole::AtlasSegment);
const SEQ: RoleStep = (ObuType::SequenceHeader, CeluRole::SequenceHeader);
const PAD: RoleStep = (ObuType::Padding, CeluRole::Padding);
const CI: RoleStep = (
    ObuType::ContentInterpretation,
    CeluRole::ContentInterpretation,
);
const QM: RoleStep = (ObuType::QuantizationMatrix, CeluRole::FrameInterior);
const META: RoleStep = (ObuType::MetadataShort, CeluRole::FrameInterior);
const UNK: RoleStep = opens(ObuType::RegularTileGroup, None, None);
const UNK_OH: RoleStep = opens(ObuType::RegularTileGroup, Some(true), None);
const OLK: RoleStep = opens(ObuType::OpenLoopKey, Some(true), Some(0));
const TIP_OUT: RoleStep = opens(ObuType::RegularTip, Some(true), Some(0));
const TIP_AMB: RoleStep = ambig(ObuType::RegularTip, None, None);
const TIP_AMB_NON: RoleStep = ambig(ObuType::RegularTip, Some(false), Some(0));
const TIP_NON: RoleStep = non_out(ObuType::RegularTip);
const TG_NON: RoleStep = non_out(ObuType::RegularTileGroup);
const BR_NON: RoleStep = opens(ObuType::BridgeFrame, Some(false), None);
const BR_AMB: RoleStep = ambig(ObuType::BridgeFrame, Some(false), None);
const CLK_AMB: RoleStep = ambig(ObuType::ClosedLoopKey, Some(true), Some(0));
const LEAD_TG: RoleStep = lead(ObuType::LeadingTileGroup);
const ORD: &str = "celu/in-unit-order";
const MISS: &str = "celu/missing-output-frame-unit";
const NO_OUT: &str = "celu/non-output-without-output";
const OH_R: &str = "celu/output-order-hint-mismatch";
const MIX_R: &str = "celu/clk-olk-mixed";
const KEY_R: &str = "celu/key-not-in-first-unit";
const LOW_R: &str = "celu/lowest-layer-not-key";
const LEAD_R: &str = "celu/leading-frame-mix";
const CI_R: &str = "celu/content-interpretation-not-in-first-unit";

fn has(r: &ValidationReport, rule: &str) -> bool {
    r.errors().any(|d| d.rule_id == rule)
}
fn run(steps: &[Step], flush: bool) -> ValidationReport {
    let (mut t, mut r) = (
        CodedExtendedLayerTracker::default(),
        ValidationReport::new(),
    );
    for (i, &(x, m, (ty, role))) in steps.iter().enumerate() {
        let env = ObuEnvelope {
            offset: ByteOffset::new(i as u64),
            size: 1,
            header: ObuHeader {
                has_header_extension: true,
                obu_type: ty,
                temporal_layer_id: TemporalLayerId::from_bits(0),
                embedded_layer_id: EmbeddedLayerId::from_bits(m),
                extended_layer_id: ExtendedLayerId::from_bits(x),
                header_size_bytes: 2,
            },
            payload: &[],
        };
        t.observe(&env, role, &mut r);
    }
    if flush {
        t.reset_temporal_unit(&mut r);
    }
    r
}
fn run_doh(doh: bool, steps: &[DohStep]) -> ValidationReport {
    let (mut t, mut r) = (
        CodedExtendedLayerTracker::default(),
        ValidationReport::new(),
    );
    for (i, &(bits, obs)) in steps.iter().enumerate() {
        if let Some(b) = bits {
            t.note_order_hint_bits(b, ByteOffset::new(i as u64));
        }
        if let Some((x, m, (ty, role))) = obs {
            let env = ObuEnvelope {
                offset: ByteOffset::new(i as u64),
                size: 1,
                header: ObuHeader {
                    has_header_extension: true,
                    obu_type: ty,
                    temporal_layer_id: TemporalLayerId::from_bits(0),
                    embedded_layer_id: EmbeddedLayerId::from_bits(m),
                    extended_layer_id: ExtendedLayerId::from_bits(x),
                    header_size_bytes: 2,
                },
                payload: &[],
            };
            t.observe(&env, role, &mut r);
        }
    }
    if doh {
        t.set_doh_flag_active(true);
    }
    t.reset_temporal_unit(&mut r);
    r
}

macro_rules! celu_tests {
    ($($name:ident => [$($st:expr),*], $flush:expr, $rule:expr, $want:expr;)*) => {
        $(#[test] fn $name() { let r = run(&[$($st),*], $flush); assert_eq!(has(&r, $rule), $want, "{r}"); })*
    };
}
macro_rules! doh_tests {
    ($($name:ident => $act:expr, [$($st:expr),*], $want_oh:expr, $wb:expr;)*) => {
        $(#[test] fn $name() {
            let r = run_doh($act, &[$($st),*]);
            assert_eq!(has(&r, "celu/doh-order-hint-mismatch"), $want_oh, "{r}");
            assert_eq!(has(&r, "celu/doh-order-hint-bits-mismatch"), $wb, "{r}");
        })*
    };
}

celu_tests! {
    hls_headers_out_of_order_is_flagged => [s(0, OPS), s(0, LCR)], false, ORD, true;
    hls_headers_in_order_is_silent => [s(0, LCR), s(0, LCR), s(0, OPS), s(0, ATLAS), s(0, SEQ)], false, ORD, false;
    hls_header_after_frame_region_is_not_celu_in_unit_order => [s(0, out_f(0)), s(0, LCR)], false, ORD, false;
    descending_mlayer_frame_units_is_flagged => [s(1, out_f(0)), s(0, out_f(0))], false, ORD, true;
    padding_is_transparent_to_in_unit_order => [s(0, OPS), s(0, PAD), s(0, LCR)], false, ORD, true;
    second_output_unit_in_layer_fires_output_slot_grammar => [s(0, out_f(0)), s(0, out_f(0))], false, ORD, true;
    non_output_after_output_in_layer_fires_output_slot_grammar => [s(0, out_f(0)), s(0, TG_NON)], false, ORD, true;
    unknown_class_after_output_in_layer_fires_output_slot_grammar => [s(0, out_f(0)), s(0, UNK)], false, ORD, true;
    unknown_class_earlier_unit_does_not_consume_output_slot => [s(0, UNK), s(0, TG_NON)], false, ORD, false;
    non_outputs_then_output_in_layer_is_silent_on_output_slot_grammar => [s(0, TG_NON), s(0, TG_NON), s(0, out_f(0))], false, ORD, false;
    decided_unit_after_output_with_intervening_ambiguous_fires_output_slot_grammar => [s(0, TIP_OUT), s(0, TIP_AMB), s(0, TIP_NON)], false, ORD, true;
    output_then_ambiguous_no_later_decided_unit_is_silent_on_output_slot_grammar => [s(0, TIP_OUT), s(0, TIP_AMB)], false, ORD, false;
    tip_brt_tip_yields_two_units => [s(0, TIP_OUT), s(0, TIP_NON)], false, ORD, true;
    ci_at_higher_mlayer_then_frame_at_lower_fires_in_unit_order => [s(1, CI), s(0, out_f(0))], false, ORD, true;
    frame_interior_at_higher_mlayer_then_frame_at_lower_fires_in_unit_order => [s(1, QM), s(0, out_f(0))], false, ORD, true;
    conformant_ascending_with_ci_heads_is_silent => [s(0, CI), s(0, out_f(0)), s(1, CI), s(1, out_f(0))], false, ORD, false;
    suffix_interior_same_mlayer_does_not_break_monotonicity => [s(0, out_f(0)), s(0, META), s(1, out_f(0))], false, ORD, false;
    celu_with_no_output_unit_is_flagged => [s(0, TG_NON)], true, MISS, true;
    missing_output_unit_drops_when_a_unit_output_class_is_unknown => [s(0, UNK)], true, MISS, false;
    header_only_celu_fires_missing_output => [s(0, LCR)], true, MISS, true;
    padding_only_xlayer_group_is_silent => [s(0, PAD)], true, MISS, false;
    non_output_without_output_in_layer_is_flagged => [s(0, out_f(0)), s(1, TG_NON)], true, NO_OUT, true;
    non_output_without_output_drops_when_layer_output_unknown => [s(1, out_f(0)), s(0, TG_NON), s(0, UNK)], true, NO_OUT, false;
    ambiguous_undecided_class_obu_poisons_missing_output => [s(0, TIP_NON), s(0, TIP_AMB)], true, MISS, false;
    ambiguous_undecided_class_obu_poisons_non_output_without_output => [s(0, out_f(0)), s(1, TIP_NON), s(1, TIP_AMB)], true, NO_OUT, false;
    ambiguous_bridge_does_not_poison_missing_output => [s(0, BR_NON), s(0, BR_AMB)], true, MISS, true;
    ambiguous_bridge_does_not_poison_non_output_without_output => [s(0, out_f(0)), s(1, BR_NON), s(1, BR_AMB)], true, NO_OUT, true;
    output_units_with_different_order_hint_is_flagged => [s(0, out_f(3)), s(1, out_f(7))], true, OH_R, true;
    output_order_hint_mismatch_fires_despite_a_third_unit_with_unknown_hint => [s(0, out_f(3)), s(1, UNK_OH), s(2, out_f(7))], true, OH_R, true;
    output_order_hint_no_proven_mismatch_with_unknown_hint_is_silent => [s(0, out_f(3)), s(1, UNK_OH)], true, OH_R, false;
    clk_and_olk_mixed_is_flagged => [s(0, clk(true)), s(1, OLK)], false, MIX_R, true;
    olk_then_ambiguous_clk_fires_clk_olk_mixed => [s(0, OLK), s(0, CLK_AMB)], false, MIX_R, true;
    clk_opener_then_olk_continuation_fires_clk_olk_mixed => [s(0, clk(true)), s(0, cont(ObuType::OpenLoopKey, Some(true), Some(0)))], false, MIX_R, true;
    clk_not_in_first_unit_of_layer_is_flagged => [s(0, out_f(0)), s(0, clk(true))], false, KEY_R, true;
    decided_unit_then_ambiguous_then_decided_clk_fires_key_not_in_first_unit => [s(0, TIP_NON), s(0, TIP_AMB_NON), s(0, clk(false))], false, KEY_R, true;
    ambiguous_then_decided_clk_no_decided_earlier_unit_is_silent_on_key_rule => [s(0, TIP_AMB_NON), s(0, clk(false))], false, KEY_R, false;
    clk_lowest_layer_not_key_is_flagged => [s(0, out_f(0)), s(1, clk(true))], true, LOW_R, true;
    mixed_leading_and_non_leading_is_flagged => [s(0, LEAD_TG), s(1, out_f(0))], false, LEAD_R, true;
    leading_then_ambiguous_regular_fires_leading_frame_mix => [s(0, LEAD_TG), s(0, TIP_AMB)], false, LEAD_R, true;
    ambiguous_clk_indeterminate_leadingness_stays_excluded => [s(0, LEAD_TG), s(0, CLK_AMB)], false, LEAD_R, false;
    leading_opener_then_regular_continuation_fires_leading_frame_mix => [s(0, LEAD_TG), s(0, cont(ObuType::RegularTileGroup, Some(true), Some(0)))], false, LEAD_R, true;
    ci_outside_first_frame_unit_is_flagged => [s(0, out_f(0)), s(0, CI)], false, CI_R, true;
}

doh_tests! {
    doh_cross_celu_order_hint_mismatch_under_flag_is_flagged => true, [df(0, 1, 4), df(1, 2, 4)], true, false;
    doh_cross_celu_order_hint_mismatch_drops_when_bits_differ => true, [df(0, 1, 4), df(1, 2, 5)], false, true;
    doh_cross_celu_order_hint_mismatch_drops_when_bits_unknown => true, [df(0, 1, 4), du(None, 1, out_f(2))], false, false;
    doh_cross_celu_order_hint_mismatch_without_flag_is_silent => false, [dn(0, out_f(1)), dn(1, out_f(2))], false, false;
    doh_cross_celu_order_hint_drops_when_a_celu_hint_is_unknown => true, [dn(0, out_f(1)), dn(1, UNK_OH)], false, false;
    doh_cross_celu_order_hint_mismatch_fires_despite_a_third_undecidable_celu => true, [df(0, 1, 4), df(1, 2, 4), du(Some(4), 2, UNK_OH)], true, false;
    doh_cross_celu_order_hint_mismatch_fires_despite_unknown_bits_nonoutput_unit => true, [df(0, 1, 4), df(1, 2, 4), du(None, 2, TG_NON)], true, false;
    doh_cross_celu_order_hint_mismatch_fires_within_a_later_bits_group => true, [df(0, 0, 4), df(1, 1, 5), df(2, 2, 5)], true, true;
    doh_cross_celu_order_hint_groups_agree_within_each_bits_group_is_silent => true, [df(0, 0, 4), df(1, 7, 5), df(2, 7, 5)], false, true;
    doh_order_hint_bits_mismatch_under_flag_is_flagged => true, [du(Some(4), 0, out_f(0)), du(Some(5), 1, out_f(0))], false, true;
    doh_order_hint_bits_mismatch_without_flag_is_silent => false, [db(Some(4)), db(Some(5))], false, false;
    doh_order_hint_bits_mismatch_fires_despite_an_undecidable_frame => true, [db(Some(4)), db(Some(5)), db(None)], false, true;
    doh_order_hint_bits_mismatch_fires_with_undecidable_between_known => true, [db(Some(4)), db(None), db(Some(5))], false, true;
}

#[test]
fn ambiguous_run_with_no_output_fires_missing_output_on_decided_unit() {
    let r = run(&[s(1, TIP_NON), s(1, TIP_AMB_NON)], true);
    assert!(has(&r, MISS) && !has(&r, ORD), "{r}");
}

#[test]
fn fully_unknown_celu_is_silent() {
    assert!(run_doh(true, &[dn(0, UNK)]).diagnostics.is_empty());
}

#[test]
fn celu_additional_silent_cases() {
    for (st, fl, rule) in [
        (&[s(0, out_f(0)), s(1, out_f(0))][..], false, ORD),
        (&[s(0, out_f(0))], true, MISS),
        (&[s(0, TG_NON), s(0, out_f(0))], true, NO_OUT),
        (&[s(0, out_f(5)), s(1, out_f(5))], true, OH_R),
        (&[s(0, clk(true))], false, KEY_R),
        (&[s(0, clk(true)), s(1, clk(true))], true, LOW_R),
        (&[s(0, clk(true)), s(1, out_f(0))], false, LEAD_R),
        (&[s(0, clk(true)), s(1, LEAD_TG)], false, LEAD_R),
        (
            &[s(0, LEAD_TG), s(1, lead(ObuType::LeadingSef))],
            false,
            LEAD_R,
        ),
        (&[s(0, CI), s(0, out_f(0))], false, CI_R),
    ] {
        assert!(!has(&run(st, fl), rule));
    }
    for st in [
        &[dn(0, out_f(4)), dn(1, out_f(4))][..],
        &[db(Some(4)), db(None)],
    ] {
        let r = run_doh(true, st);
        assert!(
            !has(&r, "celu/doh-order-hint-mismatch")
                && !has(&r, "celu/doh-order-hint-bits-mismatch")
        );
    }
}
