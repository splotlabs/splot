// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for validator-context helper state.

use splot_core::{
    bitio::BitReader,
    headers::sequence::{MLayerDependencyMap, TLayerDependencyMap},
    hls::parse_msdo,
    span::ByteOffset,
    types::{EmbeddedLayerId, TemporalLayerId},
    write::BitWriter,
};

use super::{
    CmvsState, CmvsTracker, MsdoObservation, MsdoObserver, ValidationReport,
    mlayer_closure_violation, tlayer_closure_violation,
};

fn msdo(p: u8, l: u8, t: u8, n_m2: u8, large: Option<u8>) -> Vec<u8> {
    let mut b = BitWriter::new();
    for (v, w) in [(n_m2, 3), (p, 5), (l, 5), (t, 1)] {
        b.write_bits(u32::from(v), w).unwrap();
    }
    match large {
        None => b.write_bits(1, 1).unwrap(),
        Some(idc) => {
            b.write_bits(0, 1).unwrap();
            b.write_bits(u32::from(idc), 3).unwrap();
        }
    }
    for _ in 0..(u32::from(n_m2) + 2) {
        b.write_bits(0, 16).unwrap();
    }
    b.write_bits(0, 1).unwrap();
    b.into_bytes()
}
fn obs(o: &mut MsdoObserver, bytes: &[u8]) -> MsdoObservation {
    o.observe(&parse_msdo(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap())
}
fn step(t: &mut CmvsTracker, clk: bool, m: Option<MsdoObservation>, lcr: bool) -> CmvsState {
    if clk {
        t.note_clk();
    }
    if let Some(m) = m {
        t.note_msdo(m);
    }
    if lcr {
        t.note_global_lcr_present();
    }
    let mut r = ValidationReport::default();
    t.complete_temporal_unit(0, |d| r.push(d));
    t.state()
}

macro_rules! cmvs_tests {
    ($($name:ident => $(($clk:expr, $m:expr, $lcr:expr) -> $st:ident),+;)*) => {
        $(#[test] fn $name() {
            let mut t = CmvsTracker::default();
            $(assert_eq!(step(&mut t, $clk, $m, $lcr), CmvsState::$st);)+
        })*
    };
}

const F: Option<MsdoObservation> = Some(MsdoObservation::First);
const C: Option<MsdoObservation> = Some(MsdoObservation::Changed);
const U: Option<MsdoObservation> = Some(MsdoObservation::Unchanged);

cmvs_tests! {
    cmvs_begin_condition_1_clk_plus_msdo_enters_inside => (true, F, false) -> Inside;
    cmvs_begin_condition_2_changed_msdo_keeps_inside => (true, F, false) -> Inside, (true, C, false) -> Inside, (true, U, false) -> Inside;
    cmvs_begin_condition_3_global_lcr_only_is_unknown => (true, None, true) -> Unknown;
    cmvs_end_condition_2_clk_without_msdo_exits_inside => (true, F, false) -> Inside, (true, None, false) -> Outside;
    cmvs_end_condition_2_with_global_lcr_is_unknown => (true, F, false) -> Inside, (true, None, true) -> Unknown;
    cmvs_inside_continues_across_non_boundary_tu => (true, F, false) -> Inside, (false, None, false) -> Inside;
    cmvs_no_clk_temporal_unit_does_not_begin => (false, F, false) -> Outside;
    cmvs_unknown_is_conservative_and_persists => (true, None, true) -> Unknown, (false, None, false) -> Unknown, (true, F, false) -> Inside;
}

#[test]
fn cmvs_starts_outside() {
    assert_eq!(CmvsTracker::default().state(), CmvsState::Outside);
}
#[test]
fn msdo_observer_reports_first_then_unchanged() {
    for record in [msdo(1, 2, 0, 1, None), msdo(0, 0, 0, 0, None)] {
        let mut o = MsdoObserver::default();
        assert_eq!(
            (obs(&mut o, &record), obs(&mut o, &record)),
            (MsdoObservation::First, MsdoObservation::Unchanged)
        );
    }
}
#[test]
fn msdo_observer_detects_each_condition_two_key_field_change() {
    let base = msdo(1, 2, 0, 1, None);
    for ch in [
        msdo(2, 2, 0, 1, None),
        msdo(1, 3, 0, 1, None),
        msdo(1, 2, 1, 1, None),
        msdo(1, 2, 0, 2, None),
        msdo(1, 2, 0, 1, Some(0)),
    ] {
        let mut o = MsdoObserver::default();
        assert_eq!(
            (obs(&mut o, &base), obs(&mut o, &ch)),
            (MsdoObservation::First, MsdoObservation::Changed)
        );
    }
    let mut o = MsdoObserver::default();
    assert_eq!(
        (
            obs(&mut o, &msdo(1, 2, 0, 1, Some(1))),
            obs(&mut o, &msdo(1, 2, 0, 1, Some(2)))
        ),
        (MsdoObservation::First, MsdoObservation::Changed)
    );
}
#[test]
fn closure_and_layer_replacement() -> Result<(), Box<dyn std::error::Error>> {
    use super::{ValidationOptions, ValidatorContext};
    use splot_core::{
        annexb::parse_annex_b_obus,
        headers::sequence::SequenceHeaderId,
        types::{ExtendedLayerId, ObuType},
    };
    let mmap = MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(1));
    assert_eq!(mlayer_closure_violation(0b10, mmap), Some((1, 0)));
    for m in [0b11, 0b01, 0b1000_0000] {
        assert_eq!(mlayer_closure_violation(m, mmap), None);
    }
    let tmap = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(1),
        EmbeddedLayerId::from_bits(1),
    );
    assert_eq!(tlayer_closure_violation(0, 0b10, &tmap), Some((1, 0)));
    for (m, mask) in [(0, 0b11), (0, 0b01), (5, 0b10)] {
        assert_eq!(tlayer_closure_violation(m, mask, &tmap), None);
    }
    let obus = parse_annex_b_obus(include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-xlayer-independent-reset-8bit.obu"
    ))?;
    let (mut ctx, mut report, opts) = (
        ValidatorContext::default(),
        ValidationReport::new(),
        ValidationOptions::default(),
    );
    for _ in 0..4 {
        for obu in &obus {
            ctx.observe_obu(obu, &opts, &mut report);
        }
    }
    assert_eq!(ctx.hls.layers.iter().flatten().count(), 2);
    for layer in [3, 7] {
        let x = ExtendedLayerId::from_bits(layer);
        assert_eq!(ctx.parser.sequences(x).count(), 1);
        let stored = ctx
            .parser
            .sequence(x, SequenceHeaderId::try_new(0).ok_or("bad id")?)
            .ok_or("missing")?;
        let last = obus
            .iter()
            .rfind(|o| {
                o.header.extended_layer_id == x && o.header.obu_type == ObuType::SequenceHeader
            })
            .ok_or("missing")?;
        assert_eq!(stored.offset, Some(last.offset));
    }
    Ok(())
}

#[test]
fn switch_risk_window_and_vcwg_g144_diagnostics() {
    use super::{ValidationOptions, ValidatorContext, check_switch_risk};
    use splot_core::{
        annexb::parse_annex_b_obus,
        headers::sequence::{SequenceHeaderId, SwitchRiskWindow},
        types::{ExtendedLayerId, ObuType},
    };
    let mmap = MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(1));
    let tmap = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(2),
        EmbeddedLayerId::from_bits(1),
    );
    let (m0, m1) = (EmbeddedLayerId::from_bits(0), EmbeddedLayerId::from_bits(1));
    let (t0, t1, t2) = (
        TemporalLayerId::from_bits(0),
        TemporalLayerId::from_bits(1),
        TemporalLayerId::from_bits(2),
    );
    assert!(tmap.transitively_depends_on(m0, t2, t0));
    assert!(!tmap.transitively_depends_on(m0, t0, t2));
    let mut win = SwitchRiskWindow::default();
    win.observe(mmap, &tmap, ObuType::Switch, (m0, t0), true, false);
    assert!(!win.is_active(m0, t0));
    win.observe(mmap, &tmap, ObuType::Switch, (m0, t0), true, true);
    assert!(win.is_active(m0, t0) && win.is_active(m1, t2));
    win.observe(mmap, &tmap, ObuType::OpenLoopKey, (m0, t0), true, false);
    win.observe(
        mmap,
        &tmap,
        ObuType::LeadingTileGroup,
        (m0, t1),
        true,
        false,
    );
    assert!(win.is_active(m0, t1));
    win.observe(mmap, &tmap, ObuType::RegularSef, (m0, t0), true, false);
    assert!(!win.is_active(m0, t0));
    win.observe(mmap, &tmap, ObuType::Switch, (m0, t0), true, true);
    win.observe(mmap, &tmap, ObuType::RasFrame, (m0, t0), true, false);
    assert!(!win.is_active(m0, t0));

    let obus = parse_annex_b_obus(include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-xlayer-independent-reset-8bit.obu"
    ))
    .unwrap();
    let (mut ctx, mut report, opts) = (
        ValidatorContext::default(),
        ValidationReport::new(),
        ValidationOptions::default(),
    );
    for obu in &obus {
        ctx.observe_obu(obu, &opts, &mut report);
    }
    let mut seq = ctx
        .parser
        .sequence(
            ExtendedLayerId::from_bits(3),
            SequenceHeaderId::try_new(0).unwrap(),
        )
        .unwrap()
        .header
        .clone();
    seq.inter.enable_opfl_refine = 1;
    seq.inter.enable_refinemv = true;
    seq.inter.enable_refmvbank = true;
    seq.inter.enable_bawp = true;
    let run = |seq: &splot_core::headers::sequence::SequenceHeader| {
        let (mut risk, mut rep) = (SwitchRiskWindow::default(), ValidationReport::new());
        check_switch_risk(
            seq,
            (ObuType::Switch, m0, t0, true),
            (true, false, false, false),
            ByteOffset::new(0),
            &mut risk,
            &mut rep,
        );
        check_switch_risk(
            seq,
            (ObuType::RegularTileGroup, m0, t0, true),
            (false, true, true, true),
            ByteOffset::new(16),
            &mut risk,
            &mut rep,
        );
        rep.errors().map(|d| d.rule_id.clone()).collect::<Vec<_>>()
    };
    let rules = run(&seq);
    assert!(
        rules
            .iter()
            .any(|r| r == "frame-header/switch-dependent-bawp-forbidden")
    );
    assert!(
        rules
            .iter()
            .any(|r| r == "frame-header/switch-dependent-intrabc-forbidden")
    );
    seq.inter.enable_opfl_refine = 0;
    seq.inter.enable_refinemv = false;
    assert!(run(&seq).is_empty());
}
