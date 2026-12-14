// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unit tests for validator-context helper state.

use splot_core::bitio::BitReader;
use splot_core::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
use splot_core::hls::parse_msdo;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, TemporalLayerId};
use splot_core::write::BitWriter;

use super::{
    CmvsState, CmvsTracker, MsdoObservation, MsdoObserver, ValidationReport,
    mlayer_closure_violation, tlayer_closure_violation,
};

fn msdo_bytes_uneven(prof: u8, lvl: u8, tier: u8, n_m2: u8, large_idc: Option<u8>) -> Vec<u8> {
    let mut b = BitWriter::new();
    for (v, w) in [(n_m2, 3), (prof, 5), (lvl, 5), (tier, 1)] {
        b.write_bits(u32::from(v), w).unwrap();
    }
    match large_idc {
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

fn msdo_bytes(prof: u8, lvl: u8, tier: u8, n_m2: u8) -> Vec<u8> {
    msdo_bytes_uneven(prof, lvl, tier, n_m2, None)
}

fn obs(observer: &mut MsdoObserver, bytes: &[u8]) -> MsdoObservation {
    let mut r = BitReader::new(bytes, ByteOffset::new(0));
    observer.observe(&parse_msdo(&mut r).unwrap())
}

#[test]
fn msdo_observer_reports_first_then_unchanged() {
    let mut o = MsdoObserver::default();
    assert_eq!(obs(&mut o, &msdo_bytes(1, 2, 0, 1)), MsdoObservation::First);
    assert_eq!(
        obs(&mut o, &msdo_bytes(1, 2, 0, 1)),
        MsdoObservation::Unchanged
    );
}

#[test]
fn msdo_observer_detects_each_condition_two_key_field_change() {
    let base = msdo_bytes(1, 2, 0, 1);
    for ch in [
        msdo_bytes(2, 2, 0, 1),
        msdo_bytes(1, 3, 0, 1),
        msdo_bytes(1, 2, 1, 1),
        msdo_bytes(1, 2, 0, 2),
        msdo_bytes_uneven(1, 2, 0, 1, Some(0)),
    ] {
        let mut o = MsdoObserver::default();
        assert_eq!(obs(&mut o, &base), MsdoObservation::First);
        assert_eq!(obs(&mut o, &ch), MsdoObservation::Changed);
    }
    let mut o = MsdoObserver::default();
    assert_eq!(
        obs(&mut o, &msdo_bytes_uneven(1, 2, 0, 1, Some(1))),
        MsdoObservation::First
    );
    assert_eq!(
        obs(&mut o, &msdo_bytes_uneven(1, 2, 0, 1, Some(2))),
        MsdoObservation::Changed
    );
}

#[test]
fn msdo_observer_ignores_non_key_field_changes() {
    let mut o = MsdoObserver::default();
    assert_eq!(obs(&mut o, &msdo_bytes(0, 0, 0, 0)), MsdoObservation::First);
    assert_eq!(
        obs(&mut o, &msdo_bytes(0, 0, 0, 0)),
        MsdoObservation::Unchanged
    );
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

#[test]
fn cmvs_starts_outside() {
    assert_eq!(CmvsTracker::default().state(), CmvsState::Outside);
}
#[test]
fn cmvs_begin_condition_1_clk_plus_msdo_enters_inside() {
    assert_eq!(
        step(
            &mut CmvsTracker::default(),
            true,
            Some(MsdoObservation::First),
            false
        ),
        CmvsState::Inside
    );
}
#[test]
fn cmvs_begin_condition_2_changed_msdo_keeps_inside() {
    let mut t = CmvsTracker::default();
    for m in [
        MsdoObservation::First,
        MsdoObservation::Changed,
        MsdoObservation::Unchanged,
    ] {
        assert_eq!(step(&mut t, true, Some(m), false), CmvsState::Inside);
    }
}
#[test]
fn cmvs_begin_condition_3_global_lcr_only_is_unknown() {
    assert_eq!(
        step(&mut CmvsTracker::default(), true, None, true),
        CmvsState::Unknown
    );
}
#[test]
fn cmvs_end_condition_2_clk_without_msdo_exits_inside() {
    let mut t = CmvsTracker::default();
    assert_eq!(
        step(&mut t, true, Some(MsdoObservation::First), false),
        CmvsState::Inside
    );
    assert_eq!(step(&mut t, true, None, false), CmvsState::Outside);
}
#[test]
fn cmvs_end_condition_2_with_global_lcr_is_unknown() {
    let mut t = CmvsTracker::default();
    assert_eq!(
        step(&mut t, true, Some(MsdoObservation::First), false),
        CmvsState::Inside
    );
    assert_eq!(step(&mut t, true, None, true), CmvsState::Unknown);
}
#[test]
fn cmvs_inside_continues_across_non_boundary_tu() {
    let mut t = CmvsTracker::default();
    assert_eq!(
        step(&mut t, true, Some(MsdoObservation::First), false),
        CmvsState::Inside
    );
    assert_eq!(step(&mut t, false, None, false), CmvsState::Inside);
}
#[test]
fn cmvs_no_clk_temporal_unit_does_not_begin() {
    assert_eq!(
        step(
            &mut CmvsTracker::default(),
            false,
            Some(MsdoObservation::First),
            false
        ),
        CmvsState::Outside
    );
}
#[test]
fn cmvs_unknown_is_conservative_and_persists() {
    let mut t = CmvsTracker::default();
    assert_eq!(step(&mut t, true, None, true), CmvsState::Unknown);
    assert_eq!(step(&mut t, false, None, false), CmvsState::Unknown);
    assert_eq!(
        step(&mut t, true, Some(MsdoObservation::First), false),
        CmvsState::Inside
    );
}
#[test]
fn mlayer_closure_violation_reports_missing_required_dependency() {
    assert_eq!(
        mlayer_closure_violation(
            0b10,
            MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(1))
        ),
        Some((1, 0))
    );
}
#[test]
fn mlayer_closure_violation_accepts_closed_and_independent_masks() {
    let map = MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(1));
    for mask in [0b11, 0b01, 0b1000_0000] {
        assert_eq!(mlayer_closure_violation(mask, map), None);
    }
}
#[test]
fn tlayer_closure_violation_reports_missing_required_dependency() {
    let map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(1),
        EmbeddedLayerId::from_bits(1),
    );
    assert_eq!(tlayer_closure_violation(0, 0b10, &map), Some((1, 0)));
}
#[test]
fn tlayer_closure_violation_accepts_closed_masks_and_out_of_range_layers() {
    let map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(1),
        EmbeddedLayerId::from_bits(1),
    );
    for (m, mask) in [(0, 0b11), (0, 0b01), (5, 0b10)] {
        assert_eq!(tlayer_closure_violation(m, mask, &map), None);
    }
}
#[test]
fn repeated_headers_replace_the_same_id_only_in_their_layer()
-> Result<(), Box<dyn std::error::Error>> {
    use super::{ValidationOptions, ValidatorContext};
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::headers::sequence::SequenceHeaderId;
    use splot_core::types::{ExtendedLayerId, ObuType};
    let obus = parse_annex_b_obus(include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-xlayer-independent-reset-8bit.obu"
    ))?;
    let (mut ctx, mut report, opts) = (
        ValidatorContext::default(),
        ValidationReport::default(),
        ValidationOptions::default(),
    );
    for _ in 0..4 {
        for obu in &obus {
            let mut parsed = crate::checks::ParsedObuPayload::parse(obu);
            ctx.observe_obu(obu, &mut parsed, &opts, &mut report);
        }
    }
    assert_eq!(ctx.hls.layers.iter().flatten().count(), 2);
    for layer in [3, 7] {
        let xlayer = ExtendedLayerId::from_bits(layer);
        assert_eq!(
            ctx.hls
                .layer(xlayer)
                .ok_or("missing")?
                .sequences
                .iter()
                .flatten()
                .count(),
            1
        );
        let stored = ctx
            .hls
            .sequence(xlayer, SequenceHeaderId::try_new(0).ok_or("bad id")?)
            .ok_or("missing")?;
        let last = obus
            .iter()
            .rfind(|o| {
                o.header.extended_layer_id == xlayer && o.header.obu_type == ObuType::SequenceHeader
            })
            .ok_or("missing")?;
        assert_eq!(stored.offset, Some(last.offset));
    }
    Ok(())
}
