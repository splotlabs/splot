// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use splot_core::obu::ObuHeader;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};

fn obu(obu_type: ObuType, xlayer: u8, mlayer: u8, offset: u64) -> ObuEnvelope<'static> {
    ObuEnvelope {
        offset: ByteOffset::new(offset),
        size: 1,
        header: ObuHeader {
            has_header_extension: true,
            obu_type,
            temporal_layer_id: TemporalLayerId::from_bits(0),
            embedded_layer_id: EmbeddedLayerId::from_bits(mlayer),
            extended_layer_id: ExtendedLayerId::from_bits(xlayer),
            header_size_bytes: 2,
        },
        payload: &[],
    }
}

type RoleStep = (ObuType, CeluRole);
type Step = (u8, u8, RoleStep);
type DohStep = (Option<Option<u32>>, Option<Step>);

const fn mk(
    ty: ObuType,
    b: FrameBoundary,
    out: Option<bool>,
    oh: Option<u32>,
    bits: Option<u32>,
) -> RoleStep {
    (
        ty,
        CeluRole::Frame(FrameFacts {
            boundary: b,
            output: out,
            order_hint: oh,
            order_hint_bits: bits,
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

fn has(report: &ValidationReport, rule: &str) -> bool {
    report.errors().any(|d| d.rule_id == rule)
}

fn run(steps: &[Step], flush: bool) -> ValidationReport {
    let (mut t, mut r) = (
        CodedExtendedLayerTracker::default(),
        ValidationReport::new(),
    );
    for (i, &(x, m, (ty, role))) in steps.iter().enumerate() {
        t.observe(&obu(ty, x, m, i as u64), role, &mut r);
    }
    if flush {
        t.reset_temporal_unit(&mut r);
    }
    r
}

fn run_doh(doh_active: bool, steps: &[DohStep]) -> ValidationReport {
    let (mut t, mut r) = (
        CodedExtendedLayerTracker::default(),
        ValidationReport::new(),
    );
    for (i, &(bits, obs)) in steps.iter().enumerate() {
        if let Some(b) = bits {
            t.note_order_hint_bits(b, ByteOffset::new(i as u64));
        }
        if let Some((x, m, (ty, role))) = obs {
            t.observe(&obu(ty, x, m, i as u64), role, &mut r);
        }
    }
    if doh_active {
        t.set_doh_flag_active(true);
    }
    t.reset_temporal_unit(&mut r);
    r
}

#[test]
fn in_unit_order_and_output_slot_grammar() {
    let lcr = (
        ObuType::LayerConfigurationRecord,
        CeluRole::LayerConfigurationRecord,
    );
    let ops = (ObuType::OperatingPointSet, CeluRole::OperatingPointSet);
    let atlas = (ObuType::AtlasSegment, CeluRole::AtlasSegment);
    let seq = (ObuType::SequenceHeader, CeluRole::SequenceHeader);
    let pad = (ObuType::Padding, CeluRole::Padding);
    let ci = (
        ObuType::ContentInterpretation,
        CeluRole::ContentInterpretation,
    );
    let qm = (ObuType::QuantizationMatrix, CeluRole::FrameInterior);
    let meta = (ObuType::MetadataShort, CeluRole::FrameInterior);
    let unk = opens(ObuType::RegularTileGroup, None, None);
    let tip_out = opens(ObuType::RegularTip, Some(true), Some(0));
    let tip_amb = ambig(ObuType::RegularTip, None, None);
    let tip_non = non_out(ObuType::RegularTip);
    let tg_non = non_out(ObuType::RegularTileGroup);
    let cases: &[(&[Step], bool)] = &[
        (&[s(0, ops), s(0, lcr)], true),
        (
            &[s(0, lcr), s(0, lcr), s(0, ops), s(0, atlas), s(0, seq)],
            false,
        ),
        (&[s(0, out_f(0)), s(0, lcr)], false),
        (&[s(1, out_f(0)), s(0, out_f(0))], true),
        (&[s(0, out_f(0)), s(1, out_f(0))], false),
        (&[s(0, ops), s(0, pad), s(0, lcr)], true),
        (&[s(0, out_f(0)), s(0, out_f(0))], true),
        (&[s(0, out_f(0)), s(0, tg_non)], true),
        (&[s(0, out_f(0)), s(0, unk)], true),
        (&[s(0, unk), s(0, tg_non)], false),
        (&[s(0, tg_non), s(0, tg_non), s(0, out_f(0))], false),
        (&[s(0, tip_out), s(0, tip_amb), s(0, tip_non)], true),
        (&[s(0, tip_out), s(0, tip_amb)], false),
        (&[s(0, tip_out), s(0, tip_non)], true),
        (&[s(1, ci), s(0, out_f(0))], true),
        (&[s(1, qm), s(0, out_f(0))], true),
        (&[s(0, ci), s(0, out_f(0)), s(1, ci), s(1, out_f(0))], false),
        (&[s(0, out_f(0)), s(0, meta), s(1, out_f(0))], false),
    ];
    for (i, &(steps, want)) in cases.iter().enumerate() {
        let r = run(steps, false);
        assert_eq!(has(&r, "celu/in-unit-order"), want, "case {i}; {r}");
    }
}

#[test]
fn output_presence_and_non_output_without_output_rules() {
    let lcr = (
        ObuType::LayerConfigurationRecord,
        CeluRole::LayerConfigurationRecord,
    );
    let pad = (ObuType::Padding, CeluRole::Padding);
    let tg_non = non_out(ObuType::RegularTileGroup);
    let tg_unk = opens(ObuType::RegularTileGroup, None, None);
    let tip_non = non_out(ObuType::RegularTip);
    let tip_amb_unk = ambig(ObuType::RegularTip, None, None);
    let tip_amb_non = ambig(ObuType::RegularTip, Some(false), Some(0));
    let br_non = opens(ObuType::BridgeFrame, Some(false), None);
    let br_amb = ambig(ObuType::BridgeFrame, Some(false), None);
    let miss = "celu/missing-output-frame-unit";
    let no_out = "celu/non-output-without-output";
    let cases: &[(&[Step], &str, bool)] = &[
        (&[s(0, tg_non)], miss, true),
        (&[s(0, out_f(0))], miss, false),
        (&[s(0, tg_unk)], miss, false),
        (&[s(0, lcr)], miss, true),
        (&[s(0, pad)], miss, false),
        (&[s(0, out_f(0)), s(1, tg_non)], no_out, true),
        (&[s(0, tg_non), s(0, out_f(0))], no_out, false),
        (&[s(1, out_f(0)), s(0, tg_non), s(0, tg_unk)], no_out, false),
        (&[s(0, tip_non), s(0, tip_amb_unk)], miss, false),
        (
            &[s(0, out_f(0)), s(1, tip_non), s(1, tip_amb_unk)],
            no_out,
            false,
        ),
        (&[s(0, br_non), s(0, br_amb)], miss, true),
        (&[s(0, out_f(0)), s(1, br_non), s(1, br_amb)], no_out, true),
    ];
    for (i, &(steps, rule, want)) in cases.iter().enumerate() {
        let r = run(steps, true);
        assert_eq!(has(&r, rule), want, "case {i}; {r}");
    }
    let r_amb = run(&[s(1, tip_non), s(1, tip_amb_non)], true);
    assert!(
        has(&r_amb, miss) && !has(&r_amb, "celu/in-unit-order"),
        "{r_amb}"
    );
    assert!(
        run_doh(true, &[(None, Some(s(0, tg_unk)))])
            .diagnostics
            .is_empty()
    );
}

#[test]
fn intra_celu_order_hint_key_leading_and_ci_rules() {
    let unk_oh = opens(ObuType::RegularTileGroup, Some(true), None);
    let ci = (
        ObuType::ContentInterpretation,
        CeluRole::ContentInterpretation,
    );
    let olk = opens(ObuType::OpenLoopKey, Some(true), Some(0));
    let tip_non = non_out(ObuType::RegularTip);
    let tip_amb_non = ambig(ObuType::RegularTip, Some(false), Some(0));
    let tip_amb_unk = ambig(ObuType::RegularTip, None, None);
    let clk_amb = ambig(ObuType::ClosedLoopKey, Some(true), Some(0));
    let lead_tg = lead(ObuType::LeadingTileGroup);
    let oh_r = "celu/output-order-hint-mismatch";
    let mix_r = "celu/clk-olk-mixed";
    let key_r = "celu/key-not-in-first-unit";
    let low_r = "celu/lowest-layer-not-key";
    let lead_r = "celu/leading-frame-mix";
    let ci_r = "celu/content-interpretation-not-in-first-unit";
    let cases: &[(&[Step], bool, &str, bool)] = &[
        (&[s(0, out_f(3)), s(1, out_f(7))], true, oh_r, true),
        (&[s(0, out_f(5)), s(1, out_f(5))], true, oh_r, false),
        (
            &[s(0, out_f(3)), s(1, unk_oh), s(2, out_f(7))],
            true,
            oh_r,
            true,
        ),
        (&[s(0, out_f(3)), s(1, unk_oh)], true, oh_r, false),
        (&[s(0, clk(true)), s(1, olk)], false, mix_r, true),
        (&[s(0, olk), s(0, clk_amb)], false, mix_r, true),
        (
            &[
                s(0, clk(true)),
                s(0, cont(ObuType::OpenLoopKey, Some(true), Some(0))),
            ],
            false,
            mix_r,
            true,
        ),
        (&[s(0, out_f(0)), s(0, clk(true))], false, key_r, true),
        (&[s(0, clk(true))], false, key_r, false),
        (
            &[s(0, tip_non), s(0, tip_amb_non), s(0, clk(false))],
            false,
            key_r,
            true,
        ),
        (&[s(0, tip_amb_non), s(0, clk(false))], false, key_r, false),
        (&[s(0, out_f(0)), s(1, clk(true))], true, low_r, true),
        (&[s(0, clk(true)), s(1, clk(true))], true, low_r, false),
        (&[s(0, lead_tg), s(1, out_f(0))], false, lead_r, true),
        (&[s(0, clk(true)), s(1, out_f(0))], false, lead_r, false),
        (&[s(0, clk(true)), s(1, lead_tg)], false, lead_r, false),
        (
            &[s(0, lead_tg), s(1, lead(ObuType::LeadingSef))],
            false,
            lead_r,
            false,
        ),
        (&[s(0, lead_tg), s(0, tip_amb_unk)], false, lead_r, true),
        (&[s(0, lead_tg), s(0, clk_amb)], false, lead_r, false),
        (
            &[
                s(0, lead_tg),
                s(0, cont(ObuType::RegularTileGroup, Some(true), Some(0))),
            ],
            false,
            lead_r,
            true,
        ),
        (&[s(0, out_f(0)), s(0, ci)], false, ci_r, true),
        (&[s(0, ci), s(0, out_f(0))], false, ci_r, false),
    ];
    for (i, &(steps, flush, rule, want)) in cases.iter().enumerate() {
        let r = run(steps, flush);
        assert_eq!(has(&r, rule), want, "case {i}; {r}");
    }
}

#[test]
fn doh_cross_celu_order_hint_and_bits_rules() {
    let unk_oh = opens(ObuType::RegularTileGroup, Some(true), None);
    let tg_non = non_out(ObuType::RegularTileGroup);
    let cases: &[(bool, &[DohStep], bool, bool)] = &[
        (true, &[df(0, 1, 4), df(1, 2, 4)], true, false),
        (true, &[df(0, 1, 4), df(1, 2, 5)], false, true),
        (
            true,
            &[df(0, 1, 4), (Some(None), Some((1, 0, out_f(2))))],
            false,
            false,
        ),
        (
            false,
            &[
                (None, Some((0, 0, out_f(1)))),
                (None, Some((1, 0, out_f(2)))),
            ],
            false,
            false,
        ),
        (
            true,
            &[
                (None, Some((0, 0, out_f(4)))),
                (None, Some((1, 0, out_f(4)))),
            ],
            false,
            false,
        ),
        (
            true,
            &[(None, Some((0, 0, out_f(1)))), (None, Some((1, 0, unk_oh)))],
            false,
            false,
        ),
        (
            true,
            &[
                df(0, 1, 4),
                df(1, 2, 4),
                (Some(Some(4)), Some((2, 0, unk_oh))),
            ],
            true,
            false,
        ),
        (
            true,
            &[df(0, 1, 4), df(1, 2, 4), (Some(None), Some((2, 0, tg_non)))],
            true,
            false,
        ),
        (true, &[df(0, 0, 4), df(1, 1, 5), df(2, 2, 5)], true, true),
        (true, &[df(0, 0, 4), df(1, 7, 5), df(2, 7, 5)], false, true),
        (
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_f(0)))),
                (Some(Some(5)), Some((1, 0, out_f(0)))),
            ],
            false,
            true,
        ),
        (false, &[db(Some(4)), db(Some(5))], false, false),
        (true, &[db(Some(4)), db(Some(5)), db(None)], false, true),
        (true, &[db(Some(4)), db(None), db(Some(5))], false, true),
        (true, &[db(Some(4)), db(None)], false, false),
    ];
    for (i, &(active, steps, want_oh, want_bits)) in cases.iter().enumerate() {
        let r = run_doh(active, steps);
        assert_eq!(
            has(&r, "celu/doh-order-hint-mismatch"),
            want_oh,
            "case {i}; {r}"
        );
        assert_eq!(
            has(&r, "celu/doh-order-hint-bits-mismatch"),
            want_bits,
            "case {i}; {r}"
        );
    }
}
