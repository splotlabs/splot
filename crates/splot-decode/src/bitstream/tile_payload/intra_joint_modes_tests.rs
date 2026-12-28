// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const WHOLE_TILE: usize = crate::tile::SbRowWindow::WHOLE_TILE_SB_H4;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

#[test]
fn intra_facts_and_segment_id_state() {
    #[rustfmt::skip]
    const NEG: [(i32, i32, i32); 8] = [
        (3, 0, 3), (2, 7, 5), (2, 1, 0), (1, 1, 2), (5, 1, 5), (1, 6, 7), (2, 6, 5), (3, 6, 4),
    ];
    for (r, c) in [(0, 4), (4, 0)] {
        ok! { matches!(TileIntraFactsState::new_for_tile(0..r, 0..c, 16, Vec::new()), Err(TileIntraFactsStateError::EmptyDimensions { .. })); }
    }
    ok! { matches!(TileIntraFactsState::new_for_tile(0..4, 0..4, 0, Vec::new()), Err(TileIntraFactsStateError::EmptySuperblockSize)); }

    let mut seg = TileSegmentIdState::new_for_tile(16..20, 32..37, None).unwrap();
    seg.record_block(17, 34, 2, 2, 7);
    eqs! { seg.grid.cells.len() => 20; seg.predicted.cells.capacity() => 0; }
    for (r, c, e) in [
        (17, 34, Some(7)),
        (18, 35, Some(7)),
        (15, 34, None),
        (17, 37, None),
        (16, 31, None),
    ] {
        assert_eq!(seg.cell(r, c), e);
    }

    eqs! { seg.predictor_and_ctx(18, 35, true, true) => (7, 2); }
    let mut st = TileIntraFactsState::new_for_tile(0..4, 0..4, WHOLE_TILE, Vec::new()).unwrap();
    let kept = vec![CollocatedLuma::IntraBc; 99];
    let next = TileIntraFactsState::new_for_tile(0..4, 0..4, WHOLE_TILE, kept);
    assert_eq!(next.unwrap(), st);
    let dc = IntraJointMode::DC;
    let mk = |d, fsc| {
        let facts = IntraFacts::luma(dc, IntraYMode::Dc, d, fsc, MrlSelection::Disabled);
        facts.collocated()
    };
    assert_ne!(mk(0, 0), IntraFacts::NONE.collocated());
    st.grid_mut().record_block((2, 2), (16, 16), mk(-3, 0));
    st.grid_mut()
        .record_block((0, 2), (1, 1), IntraFacts::NONE.collocated());
    let exp = Some(TileIntraYModeFacts {
        y_mode: IntraYMode::Dc,
        angle_delta_y: -3,
    });
    eqs! { (st.y_mode_facts_at(2, 2), st.y_mode_facts_at(3, 3)) => (exp, exp); }
    ok! { st.y_mode_facts_at(0, 0).is_none() && st.y_mode_facts_at(4, 4).is_none() && !st.uses_fsc_at(2, 2); }
    st.grid_mut().record_block((0, 0), (1, 1), mk(0, 1));
    ok! { st.uses_fsc_at(0, 0); }
    eqs! { st.y_mode_facts_at(0, 2) => Some(TileIntraYModeFacts { y_mode: IntraYMode::Dc, angle_delta_y: 0 }); }

    for (diff, r, e) in NEG {
        assert_eq!(neg_deinterleave(diff, r, 8), e);
    }

    let mut seg2 = TileSegmentIdState::new_for_tile(0..48, 0..4, Some(16)).unwrap();
    eqs! { (seg2.predictor_and_ctx(0, 0, false, false), seg2.predicted_context(0, 0)) => ((0, 0), 0); }
    for (row, col, wd, ht, val) in [(0, 0, 2, 1, 5), (0, 1, 1, 1, 5), (1, 0, 1, 1, 5)] {
        seg2.record_block(row, col, wd, ht, val);
    }
    eqs! { seg2.predictor_and_ctx(1, 1, true, true) => (5, 2); }
    seg2.record_block(1, 0, 1, 1, 3);
    seg2.record_predicted(0, 0, 2, 1, true);
    seg2.record_predicted(1, 0, 1, 2, true);
    eqs! { seg2.predictor_and_ctx(1, 1, true, true) => (5, 1); seg2.predicted_context(1, 1) => 2; }
    seg2.record_predicted(1, 0, 1, 1, false);
    eqs! { seg2.predicted_context(1, 1) => 1; }

    seg2.record_predicted(15, 0, 2, 1, true);
    seg2.record_predicted(16, 0, 1, 1, true);
    eqs! { seg2.predicted_context(16, 1) => 2; seg2.predicted.cells.len() => 80; seg2.cell(0, 1) => Some(5); }
    let mut frame = FrameSegmentIdMap::new(4, 6).unwrap();
    let mut tile = TileSegmentIdState::new_for_tile(1..4, 2..6, None).unwrap();
    tile.record_block(1, 2, 2, 2, 5);
    tile.record_block(2, 3, 3, 2, 3);
    frame.merge_tile(&tile);
    eqs! { (frame.block_min(1, 2, 1, 1), frame.block_min(2, 2, 4, 1), frame.block_min(0, 0, 2, 2)) => (5, 3, 0); }
}
