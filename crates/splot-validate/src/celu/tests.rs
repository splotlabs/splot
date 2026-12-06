// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for the [`super`] CELU (§ 7.3.6) and DOH (§ 7.3.7) state machine.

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

fn frame_with(
    obu_type: ObuType,
    boundary: FrameBoundary,
    output: Option<bool>,
    order_hint: Option<u32>,
    order_hint_bits: Option<u32>,
    leadingness: Leadingness,
) -> (ObuType, CeluRole) {
    (
        obu_type,
        CeluRole::Frame(FrameFacts {
            obu_type,
            boundary,
            output,
            order_hint,
            order_hint_bits,
            leadingness,
        }),
    )
}

fn opens(
    ty: ObuType,
    output: Option<bool>,
    hint: Option<u32>,
    lead: Leadingness,
) -> (ObuType, CeluRole) {
    frame_with(ty, FrameBoundary::OpensNewUnit, output, hint, None, lead)
}

fn cont(
    ty: ObuType,
    output: Option<bool>,
    hint: Option<u32>,
    lead: Leadingness,
) -> (ObuType, CeluRole) {
    frame_with(ty, FrameBoundary::ContinuesUnit, output, hint, None, lead)
}

fn ambig(
    ty: ObuType,
    output: Option<bool>,
    hint: Option<u32>,
    lead: Leadingness,
) -> (ObuType, CeluRole) {
    frame_with(ty, FrameBoundary::Ambiguous, output, hint, None, lead)
}

fn out_frame(hint: u32) -> (ObuType, CeluRole) {
    opens(
        ObuType::RegularTileGroup,
        Some(true),
        Some(hint),
        Leadingness::Regular,
    )
}

fn out_frame_bits(hint: u32, bits: u32) -> (ObuType, CeluRole) {
    frame_with(
        ObuType::RegularTileGroup,
        FrameBoundary::OpensNewUnit,
        Some(true),
        Some(hint),
        Some(bits),
        Leadingness::Regular,
    )
}

fn non_out(ty: ObuType) -> (ObuType, CeluRole) {
    opens(ty, Some(false), Some(0), Leadingness::Regular)
}

fn clk(output: bool) -> (ObuType, CeluRole) {
    opens(
        ObuType::ClosedLoopKey,
        Some(output),
        Some(0),
        Leadingness::Indeterminate,
    )
}

fn olk() -> (ObuType, CeluRole) {
    opens(
        ObuType::OpenLoopKey,
        Some(true),
        Some(0),
        Leadingness::Regular,
    )
}

fn lead(ty: ObuType) -> (ObuType, CeluRole) {
    opens(ty, Some(true), Some(0), Leadingness::Leading)
}

fn has(report: &ValidationReport, rule: &str) -> bool {
    report.errors().any(|d| d.rule_id == rule)
}

type RoleStep = (ObuType, CeluRole);
type Step = (u8, u8, RoleStep);
type DohStep = (Option<Option<u32>>, Option<Step>);

fn run(steps: &[Step], flush: bool) -> ValidationReport {
    let mut t = CodedExtendedLayerTracker::default();
    let mut r = ValidationReport::new();
    for (i, &(x, m, (ty, role))) in steps.iter().enumerate() {
        t.observe(&obu(ty, x, m, i as u64), role, &mut r);
    }
    if flush {
        t.reset_temporal_unit(&mut r);
    }
    r
}

fn run_doh(doh_active: bool, steps: &[DohStep]) -> ValidationReport {
    let mut t = CodedExtendedLayerTracker::default();
    let mut r = ValidationReport::new();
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
    let unk = opens(ObuType::RegularTileGroup, None, None, Leadingness::Regular);
    let tip_out = opens(
        ObuType::RegularTip,
        Some(true),
        Some(0),
        Leadingness::Regular,
    );
    let tip_amb = ambig(ObuType::RegularTip, None, None, Leadingness::Regular);
    let tip_non = non_out(ObuType::RegularTip);
    let tg_non = non_out(ObuType::RegularTileGroup);

    let cases: &[(&str, &[Step], bool)] = &[
        ("hls out of order", &[(0, 0, ops), (0, 0, lcr)], true),
        (
            "hls in order",
            &[
                (0, 0, lcr),
                (0, 0, lcr),
                (0, 0, ops),
                (0, 0, atlas),
                (0, 0, seq),
            ],
            false,
        ),
        (
            "hls after frame region deferred",
            &[(0, 0, out_frame(0)), (0, 0, lcr)],
            false,
        ),
        (
            "descending mlayer",
            &[(0, 1, out_frame(0)), (0, 0, out_frame(0))],
            true,
        ),
        (
            "ascending mlayer",
            &[(0, 0, out_frame(0)), (0, 1, out_frame(0))],
            false,
        ),
        (
            "padding transparent",
            &[(0, 0, ops), (0, 0, pad), (0, 0, lcr)],
            true,
        ),
        (
            "second output in layer",
            &[(0, 0, out_frame(0)), (0, 0, out_frame(0))],
            true,
        ),
        (
            "non-output after output",
            &[(0, 0, out_frame(0)), (0, 0, tg_non)],
            true,
        ),
        (
            "unknown after output",
            &[(0, 0, out_frame(0)), (0, 0, unk)],
            true,
        ),
        (
            "unknown before non-output",
            &[(0, 0, unk), (0, 0, tg_non)],
            false,
        ),
        (
            "non-outputs then output",
            &[(0, 0, tg_non), (0, 0, tg_non), (0, 0, out_frame(0))],
            false,
        ),
        (
            "decided after output across ambiguous",
            &[(0, 0, tip_out), (0, 0, tip_amb), (0, 0, tip_non)],
            true,
        ),
        (
            "output then ambiguous only",
            &[(0, 0, tip_out), (0, 0, tip_amb)],
            false,
        ),
        (
            "tip brt tip two units",
            &[(0, 0, tip_out), (0, 0, tip_non)],
            true,
        ),
        (
            "ci higher mlayer then frame lower",
            &[(0, 1, ci), (0, 0, out_frame(0))],
            true,
        ),
        (
            "interior higher mlayer then frame lower",
            &[(0, 1, qm), (0, 0, out_frame(0))],
            true,
        ),
        (
            "ascending with ci heads",
            &[
                (0, 0, ci),
                (0, 0, out_frame(0)),
                (0, 1, ci),
                (0, 1, out_frame(0)),
            ],
            false,
        ),
        (
            "suffix interior same mlayer",
            &[(0, 0, out_frame(0)), (0, 0, meta), (0, 1, out_frame(0))],
            false,
        ),
    ];

    for &(label, steps, expect_error) in cases {
        let r = run(steps, false);
        assert_eq!(
            has(&r, "celu/in-unit-order"),
            expect_error,
            "{label}; report: {r}"
        );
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
    let tg_unk = opens(ObuType::RegularTileGroup, None, None, Leadingness::Regular);
    let tip_non = non_out(ObuType::RegularTip);
    let tip_amb_unk = ambig(ObuType::RegularTip, None, None, Leadingness::Regular);
    let tip_amb_non = ambig(
        ObuType::RegularTip,
        Some(false),
        Some(0),
        Leadingness::Regular,
    );
    let br_non = opens(
        ObuType::BridgeFrame,
        Some(false),
        None,
        Leadingness::Regular,
    );
    let br_amb = ambig(
        ObuType::BridgeFrame,
        Some(false),
        None,
        Leadingness::Regular,
    );

    let cases: &[(&str, &[Step], &str, bool)] = &[
        (
            "no output unit",
            &[(0, 0, tg_non)],
            "celu/missing-output-frame-unit",
            true,
        ),
        (
            "has output unit",
            &[(0, 0, out_frame(0))],
            "celu/missing-output-frame-unit",
            false,
        ),
        (
            "unknown output drops presence",
            &[(0, 0, tg_unk)],
            "celu/missing-output-frame-unit",
            false,
        ),
        (
            "header-only fires missing output",
            &[(0, 0, lcr)],
            "celu/missing-output-frame-unit",
            true,
        ),
        (
            "padding-only group is silent",
            &[(0, 0, pad)],
            "celu/missing-output-frame-unit",
            false,
        ),
        (
            "non-output without output in layer",
            &[(0, 0, out_frame(0)), (0, 1, tg_non)],
            "celu/non-output-without-output",
            true,
        ),
        (
            "non-output with output in same layer",
            &[(0, 0, tg_non), (0, 0, out_frame(0))],
            "celu/non-output-without-output",
            false,
        ),
        (
            "non-output drops when layer output unknown",
            &[(0, 1, out_frame(0)), (0, 0, tg_non), (0, 0, tg_unk)],
            "celu/non-output-without-output",
            false,
        ),
        (
            "ambiguous undecided poisons missing output",
            &[(0, 0, tip_non), (0, 0, tip_amb_unk)],
            "celu/missing-output-frame-unit",
            false,
        ),
        (
            "ambiguous undecided poisons non-output",
            &[(0, 0, out_frame(0)), (0, 1, tip_non), (0, 1, tip_amb_unk)],
            "celu/non-output-without-output",
            false,
        ),
        (
            "ambiguous bridge does not poison missing output",
            &[(0, 0, br_non), (0, 0, br_amb)],
            "celu/missing-output-frame-unit",
            true,
        ),
        (
            "ambiguous bridge does not poison non-output",
            &[(0, 0, out_frame(0)), (0, 1, br_non), (0, 1, br_amb)],
            "celu/non-output-without-output",
            true,
        ),
    ];

    for &(label, steps, rule, expect_error) in cases {
        let r = run(steps, true);
        assert_eq!(has(&r, rule), expect_error, "{label}; report: {r}");
    }

    let r_amb = run(&[(0, 1, tip_non), (0, 1, tip_amb_non)], true);
    assert!(
        has(&r_amb, "celu/missing-output-frame-unit") && !has(&r_amb, "celu/in-unit-order"),
        "report: {r_amb}"
    );

    let r_unk = run_doh(true, &[(None, Some((0, 0, tg_unk)))]);
    assert!(r_unk.diagnostics.is_empty(), "report: {r_unk}");
}

#[test]
fn intra_celu_order_hint_key_leading_and_ci_rules() {
    let out_unk_hint = opens(
        ObuType::RegularTileGroup,
        Some(true),
        None,
        Leadingness::Regular,
    );
    let ci = (
        ObuType::ContentInterpretation,
        CeluRole::ContentInterpretation,
    );
    let tip_non = non_out(ObuType::RegularTip);
    let tip_amb_non = ambig(
        ObuType::RegularTip,
        Some(false),
        Some(0),
        Leadingness::Regular,
    );
    let tip_amb_unk = ambig(ObuType::RegularTip, None, None, Leadingness::Regular);
    let clk_amb = ambig(
        ObuType::ClosedLoopKey,
        Some(true),
        Some(0),
        Leadingness::Indeterminate,
    );

    let cases: &[(&str, &[Step], bool, &str, bool)] = &[
        (
            "different order_hint",
            &[(0, 0, out_frame(3)), (0, 1, out_frame(7))],
            true,
            "celu/output-order-hint-mismatch",
            true,
        ),
        (
            "same order_hint",
            &[(0, 0, out_frame(5)), (0, 1, out_frame(5))],
            true,
            "celu/output-order-hint-mismatch",
            false,
        ),
        (
            "mismatch despite third unknown hint",
            &[
                (0, 0, out_frame(3)),
                (0, 1, out_unk_hint),
                (0, 2, out_frame(7)),
            ],
            true,
            "celu/output-order-hint-mismatch",
            true,
        ),
        (
            "single known plus unknown hint silent",
            &[(0, 0, out_frame(3)), (0, 1, out_unk_hint)],
            true,
            "celu/output-order-hint-mismatch",
            false,
        ),
        (
            "clk and olk mixed",
            &[(0, 0, clk(true)), (0, 1, olk())],
            false,
            "celu/clk-olk-mixed",
            true,
        ),
        (
            "olk then ambiguous clk",
            &[(0, 0, olk()), (0, 0, clk_amb)],
            false,
            "celu/clk-olk-mixed",
            true,
        ),
        (
            "clk opener then olk continuation",
            &[
                (0, 0, clk(true)),
                (
                    0,
                    0,
                    cont(
                        ObuType::OpenLoopKey,
                        Some(true),
                        Some(0),
                        Leadingness::Indeterminate,
                    ),
                ),
            ],
            false,
            "celu/clk-olk-mixed",
            true,
        ),
        (
            "clk not in first unit",
            &[(0, 0, out_frame(0)), (0, 0, clk(true))],
            false,
            "celu/key-not-in-first-unit",
            true,
        ),
        (
            "clk in first unit",
            &[(0, 0, clk(true))],
            false,
            "celu/key-not-in-first-unit",
            false,
        ),
        (
            "decided then ambiguous then clk",
            &[(0, 0, tip_non), (0, 0, tip_amb_non), (0, 0, clk(false))],
            false,
            "celu/key-not-in-first-unit",
            true,
        ),
        (
            "ambiguous then decided clk silent",
            &[(0, 0, tip_amb_non), (0, 0, clk(false))],
            false,
            "celu/key-not-in-first-unit",
            false,
        ),
        (
            "clk lowest layer not key",
            &[(0, 0, out_frame(0)), (0, 1, clk(true))],
            true,
            "celu/lowest-layer-not-key",
            true,
        ),
        (
            "clk lowest layer is key",
            &[(0, 0, clk(true)), (0, 1, clk(true))],
            true,
            "celu/lowest-layer-not-key",
            false,
        ),
        (
            "mixed leading and regular",
            &[
                (0, 0, lead(ObuType::LeadingTileGroup)),
                (0, 1, out_frame(0)),
            ],
            false,
            "celu/leading-frame-mix",
            true,
        ),
        (
            "clk with regular silent on leading mix",
            &[(0, 0, clk(true)), (0, 1, out_frame(0))],
            false,
            "celu/leading-frame-mix",
            false,
        ),
        (
            "clk with leading silent on leading mix",
            &[(0, 0, clk(true)), (0, 1, lead(ObuType::LeadingTileGroup))],
            false,
            "celu/leading-frame-mix",
            false,
        ),
        (
            "all leading silent",
            &[
                (0, 0, lead(ObuType::LeadingTileGroup)),
                (0, 1, lead(ObuType::LeadingSef)),
            ],
            false,
            "celu/leading-frame-mix",
            false,
        ),
        (
            "leading then ambiguous regular",
            &[(0, 0, lead(ObuType::LeadingTileGroup)), (0, 0, tip_amb_unk)],
            false,
            "celu/leading-frame-mix",
            true,
        ),
        (
            "leading then ambiguous clk excluded",
            &[(0, 0, lead(ObuType::LeadingTileGroup)), (0, 0, clk_amb)],
            false,
            "celu/leading-frame-mix",
            false,
        ),
        (
            "leading opener then regular continuation",
            &[
                (0, 0, lead(ObuType::LeadingTileGroup)),
                (
                    0,
                    0,
                    cont(
                        ObuType::RegularTileGroup,
                        Some(true),
                        Some(0),
                        Leadingness::Regular,
                    ),
                ),
            ],
            false,
            "celu/leading-frame-mix",
            true,
        ),
        (
            "ci outside first frame unit",
            &[(0, 0, out_frame(0)), (0, 0, ci)],
            false,
            "celu/content-interpretation-not-in-first-unit",
            true,
        ),
        (
            "ci in first frame unit",
            &[(0, 0, ci), (0, 0, out_frame(0))],
            false,
            "celu/content-interpretation-not-in-first-unit",
            false,
        ),
    ];

    for &(label, steps, flush, rule, expect_error) in cases {
        let r = run(steps, flush);
        assert_eq!(has(&r, rule), expect_error, "{label}; report: {r}");
    }
}

#[test]
fn doh_cross_celu_order_hint_and_bits_rules() {
    let out_unk_hint = opens(
        ObuType::RegularTileGroup,
        Some(true),
        None,
        Leadingness::Regular,
    );
    let tg_non = non_out(ObuType::RegularTileGroup);

    let cases: &[(&str, bool, &[DohStep], bool, bool)] = &[
        (
            "mismatch under flag",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(1, 4)))),
                (Some(Some(4)), Some((1, 0, out_frame_bits(2, 4)))),
            ],
            true,
            false,
        ),
        (
            "drops when bits differ",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(1, 4)))),
                (Some(Some(5)), Some((1, 0, out_frame_bits(2, 5)))),
            ],
            false,
            true,
        ),
        (
            "drops when bits unknown",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(1, 4)))),
                (Some(None), Some((1, 0, out_frame(2)))),
            ],
            false,
            false,
        ),
        (
            "silent without flag",
            false,
            &[
                (None, Some((0, 0, out_frame(1)))),
                (None, Some((1, 0, out_frame(2)))),
            ],
            false,
            false,
        ),
        (
            "agreement under flag silent",
            true,
            &[
                (None, Some((0, 0, out_frame(4)))),
                (None, Some((1, 0, out_frame(4)))),
            ],
            false,
            false,
        ),
        (
            "drops when a celu hint unknown",
            true,
            &[
                (None, Some((0, 0, out_frame(1)))),
                (None, Some((1, 0, out_unk_hint))),
            ],
            false,
            false,
        ),
        (
            "fires despite third undecidable celu",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(1, 4)))),
                (Some(Some(4)), Some((1, 0, out_frame_bits(2, 4)))),
                (Some(Some(4)), Some((2, 0, out_unk_hint))),
            ],
            true,
            false,
        ),
        (
            "fires despite unknown-bits non-output unit",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(1, 4)))),
                (Some(Some(4)), Some((1, 0, out_frame_bits(2, 4)))),
                (Some(None), Some((2, 0, tg_non))),
            ],
            true,
            false,
        ),
        (
            "fires within later bits group",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(0, 4)))),
                (Some(Some(5)), Some((1, 0, out_frame_bits(1, 5)))),
                (Some(Some(5)), Some((2, 0, out_frame_bits(2, 5)))),
            ],
            true,
            true,
        ),
        (
            "groups agree within each bits group",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame_bits(0, 4)))),
                (Some(Some(5)), Some((1, 0, out_frame_bits(7, 5)))),
                (Some(Some(5)), Some((2, 0, out_frame_bits(7, 5)))),
            ],
            false,
            true,
        ),
        (
            "bits mismatch under flag",
            true,
            &[
                (Some(Some(4)), Some((0, 0, out_frame(0)))),
                (Some(Some(5)), Some((1, 0, out_frame(0)))),
            ],
            false,
            true,
        ),
        (
            "bits mismatch without flag silent",
            false,
            &[(Some(Some(4)), None), (Some(Some(5)), None)],
            false,
            false,
        ),
        (
            "bits mismatch fires despite trailing undecidable",
            true,
            &[
                (Some(Some(4)), None),
                (Some(Some(5)), None),
                (Some(None), None),
            ],
            false,
            true,
        ),
        (
            "bits mismatch fires with middle undecidable",
            true,
            &[
                (Some(Some(4)), None),
                (Some(None), None),
                (Some(Some(5)), None),
            ],
            false,
            true,
        ),
        (
            "one known bits plus undecidable silent",
            true,
            &[(Some(Some(4)), None), (Some(None), None)],
            false,
            false,
        ),
    ];

    for &(label, active, steps, expect_hint, expect_bits) in cases {
        let r = run_doh(active, steps);
        assert_eq!(
            has(&r, "celu/doh-order-hint-mismatch"),
            expect_hint,
            "{label}; report: {r}"
        );
        assert_eq!(
            has(&r, "celu/doh-order-hint-bits-mismatch"),
            expect_bits,
            "{label}; report: {r}"
        );
    }
}
