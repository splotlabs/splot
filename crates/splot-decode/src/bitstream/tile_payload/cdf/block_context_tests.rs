// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn mode_index(value: usize) -> ModeIndex {
    ModeIndex::try_new(value).expect("test mode index")
}

fn joint_mode(value: usize) -> IntraJointMode {
    IntraJointMode::try_new(value).expect("test joint mode")
}

#[test]
fn intra_mode_domains_uv_and_txb_skip_contexts() {
    let modes = [
        IntraYMode::Dc,
        IntraYMode::Vertical,
        IntraYMode::Horizontal,
        IntraYMode::D45,
        IntraYMode::D135,
        IntraYMode::D113,
        IntraYMode::D157,
        IntraYMode::D203,
        IntraYMode::D67,
        IntraYMode::Smooth,
        IntraYMode::SmoothVertical,
        IntraYMode::SmoothHorizontal,
        IntraYMode::Paeth,
    ];
    for (v, m) in modes.into_iter().enumerate() {
        assert_eq!(m.value(), v);
    }
    assert_eq!(modes[0].class(), IntraYModeClass::Dc);
    assert_eq!(modes[4].mode_to_angle(), Some(135));
    assert_eq!(
        modes[10].class(),
        IntraYModeClass::Smooth(IntraSmoothMode::SmoothVertical)
    );
    assert_eq!(modes[12].class(), IntraYModeClass::Paeth);

    for value in 0..INTRA_JOINT_MODE_COUNT {
        assert_eq!(mode_index(value).value(), value);
        assert_eq!(joint_mode(value).value(), value);
    }
    assert!(matches!(
        ModeIndex::try_new(INTRA_JOINT_MODE_COUNT),
        Err(IntraModeStateError::InvalidModeIndex { value: 61 })
    ));
    assert!(matches!(
        IntraJointMode::try_new(INTRA_JOINT_MODE_COUNT),
        Err(IntraModeStateError::InvalidJointMode { value: 61 })
    ));

    for (mode, expected) in [
        (IntraYMode::Dc, 0),
        (IntraYMode::Vertical, 1),
        (IntraYMode::D67, 1),
        (IntraYMode::Paeth, 0),
    ] {
        assert_eq!(uv_mode_ctx(mode), expected);
    }

    for (a, l, fill, fsc, expected) in [
        (0, 0, true, false, 0),
        (0, 0, false, false, 1),
        (9, 9, false, false, 5),
        (1, 2, false, false, 3),
        (0, 0, true, true, TXB_SKIP_CONTEXTS - 1),
        (3, 3, false, true, TXB_SKIP_CONTEXTS - 1),
    ] {
        assert_eq!(txb_skip_ctx_luma(a, l, fill, fsc), expected);
    }
    for (a, l, larger, u_eob, expected) in [
        (false, false, true, false, 3),
        (false, false, false, false, 0),
        (true, false, false, false, 1),
        (true, true, false, false, 2),
        (true, true, true, false, 5),
        (true, true, true, true, 11),
    ] {
        assert_eq!(v_txb_skip_ctx(a, l, larger, u_eob), expected);
    }
}

#[test]
fn chroma_mode_resolution_covers_follow_explicit_and_full_domain() {
    use IntraYMode as Y;
    use SupportedChromaMode as C;
    for (y, uv, exp_raw, exp_mode) in [
        (Y::D135, 0, Y::D135.value() as u8, C::D135Follow),
        (Y::D113, 0, Y::D113.value() as u8, C::D113Follow),
        (Y::D157, 0, Y::D157.value() as u8, C::D157Follow),
        (Y::D203, 0, Y::D203.value() as u8, C::D203Follow),
        (Y::D67, 0, Y::D67.value() as u8, C::D67Follow),
        (Y::Vertical, 0, Y::Vertical.value() as u8, C::VerticalFollow),
        (
            Y::Horizontal,
            0,
            Y::Horizontal.value() as u8,
            C::HorizontalFollow,
        ),
        (Y::Horizontal, 9, Y::D67.value() as u8, C::D67),
        (Y::Dc, 8, Y::D135.value() as u8, C::D135),
        (Y::Dc, 12, Y::D203.value() as u8, C::D203),
        (Y::D67, 12, Y::D203.value() as u8, C::D203),
        (Y::Dc, 11, Y::D157.value() as u8, C::D157),
        (Y::Dc, 4, Y::Paeth.value() as u8, C::Paeth),
        (Y::D45, 5, Y::Paeth.value() as u8, C::Paeth),
        (Y::Dc, 6, Y::Horizontal.value() as u8, C::Horizontal),
    ] {
        assert_eq!(get_intra_uv_mode_set(y, uv), Some(exp_raw));
        assert_eq!(resolve_chroma_mode(y, uv).map(|(_, m)| m), Some(exp_mode));
    }
    for (y, uv, exp) in [
        (Y::D135, 1, C::Dc),
        (Y::Vertical, 1, C::Dc),
        (Y::Dc, 0, C::Dc),
        (Y::Dc, 1, C::Smooth),
        (Y::Dc, 5, C::Vertical),
    ] {
        assert_eq!(resolve_chroma_mode(y, uv).map(|(_, m)| m), Some(exp));
    }
    let all_y = [
        Y::Dc,
        Y::Vertical,
        Y::Horizontal,
        Y::D45,
        Y::D135,
        Y::D113,
        Y::D157,
        Y::D203,
        Y::D67,
        Y::Smooth,
        Y::SmoothVertical,
        Y::SmoothHorizontal,
        Y::Paeth,
    ];
    for y in all_y {
        for uv in 0..13u8 {
            assert!(get_intra_uv_mode_set(y, uv).is_some());
            assert!(resolve_chroma_mode(y, uv).is_some());
        }
    }
}

#[test]
fn y_mode_reconstruction_and_neighbour_reordering() {
    for (idx, exp_y, exp_delta, exp_joint) in [
        (5, IntraYMode::Vertical, 0, Some(22)),
        (6, IntraYMode::Horizontal, 0, Some(50)),
        (9, IntraYMode::D113, 0, Some(29)),
        (10, IntraYMode::D135, 0, None),
        (13, IntraYMode::Vertical, -2, Some(20)),
        (44, IntraYMode::D203, 1, Some(58)),
    ] {
        let r = reconstruct_y_mode_top_left(mode_index(idx)).unwrap();
        assert_eq!((r.y_mode, r.angle_delta_y), (exp_y, exp_delta));
        if let Some(j) = exp_joint {
            assert_eq!(r.intra_joint_mode.value(), j);
        }
    }
    for offset in 0..MODE_OFFSET_COUNT {
        let r = reconstruct_y_mode_top_left(mode_index(
            usize::from(MODE_INDEX_COUNT - 1) + usize::from(offset),
        ))
        .unwrap();
        assert!((-MAX_ANGLE_DELTA..=MAX_ANGLE_DELTA).contains(&r.angle_delta_y));
    }

    let r1 = reconstruct_y_mode_with_neighbours(
        mode_index(5),
        [joint_mode(36), IntraJointMode::DC],
        16,
        16,
    )
    .unwrap();
    assert_eq!(
        (r1.intra_joint_mode.value(), r1.y_mode, r1.angle_delta_y),
        (36, IntraYMode::D135, 0)
    );
    let r2 =
        reconstruct_y_mode_with_neighbours(mode_index(6), [joint_mode(36), joint_mode(36)], 16, 16)
            .unwrap();
    assert_eq!(r2.intra_joint_mode.value(), 35);
    let r3 = reconstruct_y_mode_with_neighbours(
        mode_index(6),
        [joint_mode(36), IntraJointMode::DC],
        2,
        2,
    )
    .unwrap();
    assert_eq!(
        (r3.intra_joint_mode.value(), r3.y_mode),
        (22, IntraYMode::Vertical)
    );

    for (w, h, exp_joint, exp_y) in [
        (1usize, 4usize, 18, IntraYMode::D67),
        (4, 1, 18, IntraYMode::D67),
        (1, 1, 22, IntraYMode::Vertical),
        (1, 2, 22, IntraYMode::Vertical),
        (2, 1, 22, IntraYMode::Vertical),
    ] {
        let r = reconstruct_y_mode_with_neighbours(
            mode_index(5),
            [joint_mode(18), joint_mode(19)],
            w,
            h,
        )
        .unwrap();
        assert_eq!((r.intra_joint_mode.value(), r.y_mode), (exp_joint, exp_y));
    }

    for mode in 0..INTRA_JOINT_MODE_COUNT {
        for left in 0..INTRA_JOINT_MODE_COUNT {
            for above in 0..INTRA_JOINT_MODE_COUNT {
                for (w, h) in [(1, 1), (2, 2), (16, 16)] {
                    assert!(
                        reconstruct_y_mode_with_neighbours(
                            mode_index(mode),
                            [joint_mode(left), joint_mode(above)],
                            w,
                            h,
                        )
                        .is_ok()
                    );
                }
            }
        }
    }
}
