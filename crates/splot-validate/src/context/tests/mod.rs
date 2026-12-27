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
fn switch_risk_window_checks_bawp_and_intrabc() -> Result<(), Box<dyn std::error::Error>> {
    use super::{ValidationOptions, ValidatorContext};
    use splot_core::{
        annexb::parse_annex_b_obus,
        headers::sequence::SequenceHeaderId,
        ivf::parse_ivf_partial,
        types::{ExtendedLayerId, ObuType},
    };
    let raw = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-3frame-restricted-switch-bawp-gate-176x144.ivf"
    );
    let parsed = parse_ivf_partial(raw);
    let (mut ctx, mut rep, opts) = (
        ValidatorContext::default(),
        ValidationReport::new(),
        ValidationOptions::default(),
    );
    let mut frames = Vec::new();
    for frame in &parsed.frames {
        for obu in parse_annex_b_obus(frame.payload)? {
            let facts = ctx.observe_obu(&obu, &opts, &mut rep);
            if let Some(core) = facts.frame.as_ref().and_then(|f| f.core()).cloned() {
                frames.push((obu.header, core));
            }
        }
    }
    assert_eq!(
        rep.diagnostics
            .iter()
            .map(|d| d.rule_id.as_str())
            .collect::<Vec<_>>(),
        vec!["frame-header/switch-inter-allow-bawp-forbidden"],
    );
    let mut seq = ctx
        .parser
        .sequence(
            ExtendedLayerId::BASE,
            SequenceHeaderId::try_new(0).ok_or("id")?,
        )
        .ok_or("seq")?
        .header
        .clone();
    let (sw_hdr, sw_core) = frames
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::Switch)
        .ok_or("switch")?
        .clone();
    let (inter_hdr, mut inter_core) = frames
        .iter()
        .find(|(h, _)| h.obu_type == ObuType::RegularTileGroup)
        .ok_or("inter")?
        .clone();
    inter_core.inter_tail.as_mut().ok_or("tail")?.allow_bawp = true;
    inter_core.inter.as_mut().ok_or("inter")?.allow_intrabc = Some(true);
    let env = |header| splot_core::annexb::ObuEnvelope {
        offset: ByteOffset::new(0),
        size: 1,
        header,
        payload: &[],
    };
    let (mut risk, mut olk) = ([[0u8; 8]; 32], [false; 32]);
    let mut run = |header, core: Option<&splot_core::headers::frame::FrameHeaderCore>, seq: &_| {
        let mut r = ValidationReport::new();
        super::observe_switch_risk_window(
            &mut risk,
            &mut olk,
            &env(header),
            true,
            core,
            seq,
            &mut r,
        );
        r.diagnostics
            .into_iter()
            .map(|d| d.rule_id)
            .collect::<Vec<_>>()
    };
    seq.inter.enable_opfl_refine = 1;
    seq.inter.enable_refinemv = false;
    seq.inter.enable_refmvbank = true;
    assert!(run(sw_hdr, Some(&sw_core), &seq).is_empty());
    assert_eq!(
        run(inter_hdr, Some(&inter_core), &seq),
        vec![
            "frame-header/switch-inter-allow-bawp-forbidden",
            "frame-header/switch-inter-allow-intrabc-forbidden",
        ]
    );
    let mut no_refine = seq.clone();
    no_refine.inter.enable_opfl_refine = 0;
    assert!(run(inter_hdr, Some(&inter_core), &no_refine).is_empty());
    let mut olk_hdr = inter_hdr;
    olk_hdr.obu_type = ObuType::OpenLoopKey;
    let mut lead_hdr = inter_hdr;
    lead_hdr.obu_type = ObuType::LeadingTileGroup;
    assert!(run(olk_hdr, None, &seq).is_empty());
    assert_eq!(run(lead_hdr, Some(&inter_core), &seq).len(), 2);
    assert!(run(inter_hdr, Some(&inter_core), &seq).is_empty());
    let mut clk_hdr = inter_hdr;
    clk_hdr.obu_type = ObuType::ClosedLoopKey;
    assert!(run(sw_hdr, Some(&sw_core), &seq).is_empty());
    assert!(run(clk_hdr, None, &seq).is_empty());
    assert!(run(inter_hdr, Some(&inter_core), &seq).is_empty());
    Ok(())
}
