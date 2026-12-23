// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use IntraYMode as Y;

#[rustfmt::skip]
const ALL_Y: [Y; 13] = [
    Y::Dc, Y::Vertical, Y::Horizontal, Y::D45, Y::D135, Y::D113, Y::D157, Y::D203, Y::D67,
    Y::Smooth, Y::SmoothVertical, Y::SmoothHorizontal, Y::Paeth,
];

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn mi(v: usize) -> ModeIndex {
    ModeIndex::try_new(v).unwrap()
}
fn jm(v: usize) -> IntraJointMode {
    IntraJointMode::try_new(v).unwrap()
}

#[test]
fn intra_mode_domains_uv_and_txb_skip_contexts() {
    #[rustfmt::skip]
    const LUMA_SKIP: [(u32, u32, bool, bool, usize); 6] = [
        (0, 0, true, false, 0), (0, 0, false, false, 1), (9, 9, false, false, 5),
        (1, 2, false, false, 3), (0, 0, true, true, TXB_SKIP_CONTEXTS - 1),
        (3, 3, false, true, TXB_SKIP_CONTEXTS - 1),
    ];
    #[rustfmt::skip]
    const V_SKIP: [(bool, bool, bool, bool, usize); 6] = [
        (false, false, true, false, 3), (false, false, false, false, 0),
        (true, false, false, false, 1), (true, true, false, false, 2),
        (true, true, true, false, 5), (true, true, true, true, 11),
    ];
    for (v, m) in ALL_Y.into_iter().enumerate() {
        assert_eq!(m.value(), v);
    }
    eqs! {
        ALL_Y[0].class() => IntraYModeClass::Dc; ALL_Y[4].mode_to_angle() => Some(135);
        ALL_Y[10].class() => IntraYModeClass::Smooth(IntraSmoothMode::SmoothVertical);
        ALL_Y[12].class() => IntraYModeClass::Paeth;
    }
    ok! {
        (0..INTRA_JOINT_MODE_COUNT).all(|v| mi(v).value() == v && jm(v).value() == v);
        matches!(ModeIndex::try_new(INTRA_JOINT_MODE_COUNT), Err(IntraModeStateError::InvalidModeIndex { value: 61 }));
        matches!(IntraJointMode::try_new(INTRA_JOINT_MODE_COUNT), Err(IntraModeStateError::InvalidJointMode { value: 61 }));
    }
    for (m, e) in [(Y::Dc, 0), (Y::Vertical, 1), (Y::D67, 1), (Y::Paeth, 0)] {
        assert_eq!(uv_mode_ctx(m), e);
    }
    for (a, l, fill, fsc, e) in LUMA_SKIP {
        assert_eq!(txb_skip_ctx_luma(a, l, fill, fsc), e);
    }
    for (a, l, lg, u, e) in V_SKIP {
        assert_eq!(v_txb_skip_ctx(a, l, lg, u), e);
    }
}

#[test]
fn chroma_mode_resolution_covers_follow_explicit_and_full_domain() {
    use SupportedChromaMode as C;
    #[rustfmt::skip]
    const MAP: [(Y, u8, Y, C); 15] = [
        (Y::D135, 0, Y::D135, C::D135Follow), (Y::D113, 0, Y::D113, C::D113Follow),
        (Y::D157, 0, Y::D157, C::D157Follow), (Y::D203, 0, Y::D203, C::D203Follow),
        (Y::D67, 0, Y::D67, C::D67Follow), (Y::Vertical, 0, Y::Vertical, C::VerticalFollow),
        (Y::Horizontal, 0, Y::Horizontal, C::HorizontalFollow), (Y::Horizontal, 9, Y::D67, C::D67),
        (Y::Dc, 8, Y::D135, C::D135), (Y::Dc, 12, Y::D203, C::D203), (Y::D67, 12, Y::D203, C::D203),
        (Y::Dc, 11, Y::D157, C::D157), (Y::Dc, 4, Y::Paeth, C::Paeth),
        (Y::D45, 5, Y::Paeth, C::Paeth), (Y::Dc, 6, Y::Horizontal, C::Horizontal),
    ];
    #[rustfmt::skip]
    const EX: [(Y, u8, C); 5] = [
        (Y::D135, 1, C::Dc), (Y::Vertical, 1, C::Dc), (Y::Dc, 0, C::Dc),
        (Y::Dc, 1, C::Smooth), (Y::Dc, 5, C::Vertical),
    ];
    for (y, uv, raw, mode) in MAP {
        eqs! { resolve_chroma_mode(y, uv) => Some((raw as u8, mode)); chroma_mode_symbol(y, raw) => (uv, mode); }
    }
    for (y, uv, exp) in EX {
        assert_eq!(resolve_chroma_mode(y, uv).map(|(_, m)| m), Some(exp));
    }
    for y in ALL_Y {
        assert!(resolve_chroma_mode(y, 13).is_none());
        for uv in 0..13u8 {
            let (raw, prediction) = resolve_chroma_mode(y, uv).unwrap();
            eqs! { chroma_mode_symbol(y, ALL_Y[usize::from(raw)]) => (uv, prediction); }
        }
    }
}

#[test]
fn y_mode_reconstruction_and_neighbour_reordering() {
    #[rustfmt::skip]
    const TOP: [(usize, Y, i8, usize); 6] = [
        (5, Y::Vertical, 0, 22), (6, Y::Horizontal, 0, 50), (9, Y::D113, 0, 29),
        (10, Y::D135, 0, 36), (13, Y::Vertical, -2, 20), (44, Y::D203, 1, 58),
    ];
    #[rustfmt::skip]
    const WH: [(usize, usize, usize, Y); 5] = [
        (1, 4, 18, Y::D67), (4, 1, 18, Y::D67), (1, 1, 22, Y::Vertical),
        (1, 2, 22, Y::Vertical), (2, 1, 22, Y::Vertical),
    ];
    for (idx, ey, ed, ej) in TOP {
        let r = reconstruct_y_mode_top_left(mi(idx)).unwrap();
        eqs! { (r.y_mode, r.angle_delta_y, r.intra_joint_mode.value()) => (ey, ed, ej); }
    }
    ok! { IntraJointMode::from_y_mode(Y::Vertical, i8::MIN).is_none(); IntraJointMode::from_y_mode(Y::Dc, 1).is_none(); }
    for off in 0..MODE_OFFSET_COUNT {
        let idx = usize::from(MODE_INDEX_COUNT - 1) + usize::from(off);
        let r = reconstruct_y_mode_top_left(mi(idx)).unwrap();
        assert!((-MAX_ANGLE_DELTA..=MAX_ANGLE_DELTA).contains(&r.angle_delta_y));
    }
    let rec = |idx, n, w, h| reconstruct_y_mode_with_neighbours(mi(idx), n, w, h).unwrap();
    let r1 = rec(5, [jm(36), IntraJointMode::DC], 16, 16);
    let r3 = rec(6, [jm(36), IntraJointMode::DC], 2, 2);
    eqs! {
        (r1.intra_joint_mode.value(), r1.y_mode, r1.angle_delta_y) => (36, Y::D135, 0);
        rec(6, [jm(36), jm(36)], 16, 16).intra_joint_mode.value() => 35;
        (r3.intra_joint_mode.value(), r3.y_mode) => (22, Y::Vertical);
    }
    for (w, h, ej, ey) in WH {
        let r = rec(5, [jm(18), jm(19)], w, h);
        eqs! { (r.intra_joint_mode.value(), r.y_mode) => (ej, ey); }
    }
    for mode in 0..INTRA_JOINT_MODE_COUNT {
        for left in 0..INTRA_JOINT_MODE_COUNT {
            for above in 0..INTRA_JOINT_MODE_COUNT {
                for (w, h) in [(1, 1), (2, 2), (16, 16)] {
                    let neighbours = [jm(left), jm(above)];
                    let r = rec(mode, neighbours, w, h);
                    eqs! { IntraJointMode::from_y_mode(r.y_mode, r.angle_delta_y) => Some(r.intra_joint_mode); r.intra_joint_mode.y_mode_index(neighbours, w, h) => mode; }
                }
            }
        }
    }
}
