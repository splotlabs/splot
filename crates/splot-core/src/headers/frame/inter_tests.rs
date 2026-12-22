// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::ref_state::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use super::*;
use crate::headers::sequence::MLayerDependencyMap;
use crate::test_bits::{Bits, bits_bytes, reader_at_zero, tbits};
fn test_ref_state(slots: &[(usize, u32, u32, u32, u32)]) -> ReferenceHeaderState {
    let mut state = ReferenceHeaderState::empty(MAX_REF_FRAMES);
    for &(idx, w, h, oh, q) in slots {
        let mut f = RefSlotFacts::minimal(w, h, oh);
        f.base_q_idx = q;
        (state.slots[idx], state.counters[idx]) = (RefSlotState::Valid(f), idx as u32);
    }
    state
}
fn inter_seq() -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(4096, 2304).unwrap();
    let ic = &mut seq.inter;
    (
        ic.num_ref_frames,
        ic.explicit_ref_frame_map,
        ic.enable_ref_frame_mvs,
    ) = (8, true, true);
    seq
}
fn implicit_seq() -> SequenceHeader {
    let mut seq = inter_seq();
    seq.inter.explicit_ref_frame_map = false;
    seq
}
fn inter_ctx() -> InterFrameContext {
    InterFrameContext {
        obu_type: ObuType::RegularTileGroup,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        frame_type: FrameType::Inter,
        is_bridge: false,
        bridge_frame_ref_idx: None,
        default_frame_size: Some(FrameSize::new(4096, 2304)),
        order_hint: Some(0),
        ras_long_term_ref_mask: None,
    }
}
fn run_inter(
    seq: &SequenceHeader,
    ctx: &InterFrameContext,
    rs: Option<&ReferenceHeaderState>,
    size_override: bool,
    build: impl FnOnce(&mut Bits),
) -> (InterControl, u64) {
    let data = bits_bytes(build);
    let mut r = reader_at_zero(&data);
    let mut c = InterControl::default();
    parse_inter_control_into(&mut r, seq, ctx, rs, size_override, &mut c).unwrap();
    (c, r.consumed_bits())
}
#[test]
fn frame_max_drl_bits_round_trips_the_reference_quniform_code_for_all_defaults() {
    for seq_m1 in 0u32..=4 {
        for frame_m1 in 0u32..=4 {
            let mut seq = inter_seq();
            let ic = &mut seq.inter;
            (ic.allow_frame_max_drl_bits, ic.seq_max_drl_bits_minus_1) = (true, seq_m1);
            let mut exp_bits = 0u64;
            let (c, n) = run_inter(&seq, &inter_ctx(), None, false, |b| {
                tbits! { b; raw("10"), f(2, 3), f(0, 8), bit(1), f(1, 3), f(0, 3), raw("00") }
                if frame_m1 == seq_m1 {
                    b.bit(0);
                } else {
                    tbits! { b; bit(1), f(frame_m1 - u32::from(frame_m1 > seq_m1), 2) }
                }
                b.raw("110");
                exp_bits = b.bit_len() as u64;
            });
            assert_eq!(
                (c.max_drl_bits_minus_1, n, c.stop),
                (Some(frame_m1), exp_bits, Some(InterStop::ReachedSharedTail))
            );
        }
    }
}
#[test]
fn mv_precision_av2_codes_match_table_6_19() {
    for (p, code) in [
        (MvPrecision::OnePel, 3),
        (MvPrecision::HalfPel, 4),
        (MvPrecision::QuarterPel, 5),
        (MvPrecision::EighthPel, 6),
    ] {
        assert_eq!(p.av2_code(), code);
    }
}
#[test]
fn inter_mv_precision_paths_preserve_following_bit_alignment() {
    for (force_imv, prec_bits, exp, code) in [
        (true, "", MvPrecision::OnePel, 3),
        (false, "00", MvPrecision::HalfPel, 4),
        (false, "1", MvPrecision::QuarterPel, 5),
        (false, "01", MvPrecision::EighthPel, 6),
    ] {
        let mut seq = inter_seq();
        if force_imv {
            let scc = &mut seq.screen_content;
            (scc.seq_force_screen_content_tools, scc.seq_force_integer_mv) = (1, 1);
        }
        let mut exp_bits = 0u64;
        let (c, n) = run_inter(&seq, &inter_ctx(), None, false, |b| {
            tbits! { b; raw("10"), f(2, 3), f(0, 8), bit(1), f(1, 3), f(0, 3), raw("00"), raw(prec_bits), raw("10") }
            exp_bits = b.bit_len() as u64;
        });
        assert_eq!(
            (
                c.mv_precision,
                exp.av2_code(),
                c.force_integer_mv,
                c.interpolation_filter,
                n,
                c.stop
            ),
            (
                Some(exp),
                code,
                Some(force_imv),
                Some(InterpolationFilter::Switchable),
                exp_bits,
                Some(InterStop::ReachedSharedTail)
            )
        );
    }
}
#[test]
fn inter_explicit_map_parses_through_to_shared_tail() {
    let (c, _) = run_inter(&inter_seq(), &inter_ctx(), None, false, |b| {
        tbits! { b; raw("10"), f(2, 3), f(0b1010_1010, 8), bit(1), f(2, 3), f(3, 3), f(5, 3), raw("00000"), f(2, 2), bit(0) }
    });
    assert_eq!(
        (
            c.signal_primary_ref_frame,
            c.primary_ref_frame,
            c.refresh_frame_flags,
            c.explicit_ref_frame_map,
            c.num_total_refs,
            c.ref_frame_idx.as_slice()
        ),
        (
            Some(true),
            Some(2),
            Some(0b1010_1010),
            Some(true),
            Some(2),
            &[3u32, 5][..]
        )
    );
    assert_eq!(
        (
            c.frame_size,
            c.use_ref_frame_mvs,
            c.tip_frame_mode,
            c.allow_tip_hole_fill,
            c.tip_global_wtd_index,
            c.allow_screen_content_tools
        ),
        (
            Some(FrameSize::new(4096, 2304)),
            Some(false),
            Some(TipFrameMode::Disabled),
            Some(false),
            Some(0),
            Some(false)
        )
    );
    assert_eq!(
        (
            c.allow_intrabc,
            c.mv_precision,
            c.interpolation_filter,
            c.frame_enabled_motion_modes,
            c.disable_cdf_update,
            c.stop
        ),
        (
            Some(false),
            Some(MvPrecision::HalfPel),
            Some(InterpolationFilter::EighttapSharp),
            Some([false; MOTION_MODES]),
            Some(false),
            Some(InterStop::ReachedSharedTail)
        )
    );
}
#[test]
fn reached_shared_tail_consumes_disable_cdf_update() {
    for bit in [0u8, 1] {
        let (c, n) = run_inter(&inter_seq(), &inter_ctx(), None, false, |b| {
            tbits! { b; raw("10"), f(2, 3), f(0b1010_1010, 8), bit(1), f(2, 3), f(3, 3), f(5, 3), raw("00000"), f(2, 2), bit(bit) }
        });
        assert_eq!(
            (c.stop, c.disable_cdf_update, n),
            (Some(InterStop::ReachedSharedTail), Some(bit != 0), 31)
        );
    }
}
#[test]
fn inter_control_short_refresh_opfl_and_ref_idx_bounds_cases() {
    let mut seq = inter_seq();
    seq.inter.enable_short_refresh_frame_flags = true;
    let ctx = InterFrameContext {
        obu_type: ObuType::BridgeFrame,
        is_bridge: true,
        bridge_frame_ref_idx: Some(2),
        default_frame_size: None,
        ..inter_ctx()
    };
    let rs = test_ref_state(&[(2, 1280, 720, 0, 0)]);
    let (c, n) = run_inter(
        &seq,
        &ctx,
        Some(&rs),
        false,
        |b| tbits! { b; raw("11"), f(5, 3), f(1919, 12), f(1079, 12) },
    );
    assert_eq!(
        (c.refresh_frame_flags, c.frame_size, c.stop, n),
        (
            Some(1 << 5),
            Some(FrameSize::new(1280, 720)),
            Some(InterStop::BruInactiveOrBridgeReturn),
            29
        )
    );
    for (sw, exp) in [(1u8, REFINE_SWITCHABLE), (0, REFINE_NONE)] {
        let mut seq = inter_seq();
        seq.inter.enable_opfl_refine = REFINE_AUTO;
        let (c, _) = run_inter(&seq, &inter_ctx(), None, false, |b| {
            tbits! { b; raw("00"), f(0, 8), bit(1), f(1, 3), f(0, 3), bit(0), bit(sw) }
            if sw == 0 {
                b.bit(0);
            }
            b.raw("00010");
        });
        assert_eq!(
            (
                c.tip_frame_mode,
                c.opfl_refine_type,
                c.allow_intrabc,
                c.mv_precision,
                c.interpolation_filter,
                c.stop
            ),
            (
                Some(TipFrameMode::Disabled),
                Some(exp),
                Some(false),
                Some(MvPrecision::HalfPel),
                Some(InterpolationFilter::Switchable),
                Some(InterStop::ReachedSharedTail)
            )
        );
    }
    for (idx, exp_inv) in [(7u32, true), (5, false)] {
        let mut seq = inter_seq();
        seq.inter.num_ref_frames = 6;
        let (c, _) = run_inter(
            &seq,
            &inter_ctx(),
            None,
            false,
            |b| tbits! { b; raw("00"), f(0, 6), bit(1), f(1, 3), f(idx, 3), raw("00001") },
        );
        assert_eq!(
            (
                c.has_invalid_ref_frame_idx,
                c.ref_frame_idx.as_slice(),
                c.stop
            ),
            (exp_inv, &[idx][..], Some(InterStop::ReachedSharedTail))
        );
    }
    let (c, _) = run_inter(
        &inter_seq(),
        &inter_ctx(),
        None,
        true,
        |b| tbits! { b; raw("00"), f(0, 8), bit(1), f(1, 3), f(2, 3), raw("1000010") },
    );
    assert_eq!(
        (
            c.frame_size,
            c.use_ref_frame_mvs,
            c.allow_intrabc,
            c.mv_precision,
            c.disable_cdf_update,
            c.stop
        ),
        (
            None,
            Some(false),
            Some(false),
            Some(MvPrecision::HalfPel),
            Some(false),
            Some(InterStop::ReachedSharedTail)
        )
    );
}
#[test]
fn inter_implicit_map_stops_unmodeled() {
    let (c, _) = run_inter(
        &implicit_seq(),
        &inter_ctx(),
        None,
        false,
        |b| tbits! { b; raw("00"), f(0, 8) },
    );
    assert_eq!(
        (c.explicit_ref_frame_map, c.num_total_refs, c.stop),
        (Some(false), None, Some(InterStop::UnmodeledDerivation))
    );
}
#[test]
fn inter_implicit_map_one_valid_slot_reaches_shared_tail() {
    let ctx = InterFrameContext {
        default_frame_size: Some(FrameSize::new(64, 64)),
        ..inter_ctx()
    };
    let rs = test_ref_state(&[(0, 64, 64, 0, 0)]);
    let (c, _) = run_inter(
        &implicit_seq(),
        &ctx,
        Some(&rs),
        false,
        |b| tbits! { b; raw("00"), f(0, 8), raw("000010") },
    );
    assert_eq!(
        (
            c.explicit_ref_frame_map,
            c.num_total_refs,
            c.ref_frame_idx.as_slice(),
            c.use_ref_frame_mvs,
            c.mv_precision,
            c.disable_cdf_update,
            c.stop
        ),
        (
            Some(false),
            Some(1),
            &[0u32][..],
            Some(false),
            Some(MvPrecision::HalfPel),
            Some(false),
            Some(InterStop::ReachedSharedTail)
        )
    );
}
#[test]
fn inter_implicit_map_no_valid_slot_reaches_shared_tail_with_zero_refs() {
    let rs = ReferenceHeaderState::empty(MAX_REF_FRAMES);
    let (c, _) = run_inter(
        &implicit_seq(),
        &inter_ctx(),
        Some(&rs),
        false,
        |b| tbits! { b; raw("00"), f(0, 8), raw("000010") },
    );
    assert_eq!(
        (c.num_total_refs, c.ref_frame_idx.is_empty(), c.stop),
        (Some(0), true, Some(InterStop::ReachedSharedTail))
    );
}
#[test]
fn inter_implicit_map_two_valid_slots_with_base_q_idx_ranks_exact() {
    let seq = implicit_seq();
    let ctx = InterFrameContext {
        order_hint: Some(10),
        ..inter_ctx()
    };
    for (q0, q1, exp) in [(10, 200, &[0u32, 1][..]), (200, 10, &[1, 0][..])] {
        let rs = test_ref_state(&[(0, 4096, 2304, 8, q0), (1, 4096, 2304, 8, q1)]);
        let (c, _) = run_inter(
            &seq,
            &ctx,
            Some(&rs),
            false,
            |b| tbits! { b; raw("00"), f(0, 8), raw("00000"), f(2, 2), bit(0) },
        );
        assert_eq!(
            (c.num_total_refs, c.ref_frame_idx.as_slice(), c.stop),
            (Some(2), exp, Some(InterStop::ReachedSharedTail))
        );
    }
    let mut partial = ReferenceHeaderState::empty(2);
    let mut f = RefSlotFacts::minimal(64, 64, 1);
    f.lr_frame_filter_class_counts = [1, 0, 0];
    (partial.slots[0], partial.slots[1]) = (RefSlotState::Valid(f), RefSlotState::Valid(f));
    let mut slot0: crate::headers::frame::restoration::SlotFrameFilterTaps =
        core::array::from_fn(|_| {
            crate::tile::InlineVec::empty(
                crate::headers::frame::restoration::WienerNsCoeffs::default(),
            )
        });
    slot0[0]
        .push(
            crate::headers::frame::restoration::WienerNsCoeffs::from_iter_checked([1i16; 12])
                .unwrap(),
        )
        .unwrap();
    partial.lr_frame_filter_taps = Some(std::sync::Arc::from([slot0]));
    let (counts, entries) =
        crate::headers::frame::inter_shared_tail::lr_reference_filters(Some(&partial), &[1, 0], 2);
    assert_eq!(
        (counts[0], &entries[0][..]),
        (2, &[None, Some([1i16; 12].as_slice())][..])
    );
}
#[test]
fn inter_implicit_map_filtering_and_dependency_cases() {
    let seq = implicit_seq();
    let rs = test_ref_state(&[(0, 4096, 2304, 8, 40), (1, 4096, 2304, 5, 40)]);
    let (c, _) = run_inter(
        &seq,
        &InterFrameContext {
            order_hint: None,
            ..inter_ctx()
        },
        Some(&rs),
        false,
        |b| tbits! { b; raw("00"), f(0, 8) },
    );
    assert_eq!(
        (c.num_total_refs, c.stop),
        (None, Some(InterStop::UnmodeledDerivation))
    );
    let mut rs = test_ref_state(&[(0, 4096, 2304, 8, 0), (3, 4096, 2304, 8, 0)]);
    rs.allowed_frames = Some(1 << 3);
    let m = derive_implicit_ref_map(&seq, &inter_ctx(), Some(&rs), false, None).unwrap();
    assert_eq!((m.len(), m.as_slice()), (1, &[3u32][..]));
    let rs = test_ref_state(&[
        (0, 192, 192, 3, 140),
        (1, 192, 192, u32::MAX, 140),
        (2, 192, 192, u32::MAX, 140),
    ]);
    let m = derive_implicit_ref_map(
        &seq,
        &InterFrameContext {
            order_hint: Some(4),
            ..inter_ctx()
        },
        Some(&rs),
        true,
        Some(FrameSize::new(192, 192)),
    )
    .unwrap();
    assert_eq!((m.len(), m.as_slice()), (3, &[0u32, 1, 2][..]));
    let mut rs = test_ref_state(&[
        (1, 4096, 2304, 8, 0),
        (2, 4096, 2304, 8, 0),
        (4, 4096, 2304, 8, 0),
    ]);
    rs.allowed_frames = Some((1 << 2) | (1 << 4));
    let ctx = InterFrameContext {
        ras_long_term_ref_mask: Some((1 << 1) | (1 << 2)),
        ..inter_ctx()
    };
    let m = derive_implicit_ref_map(&seq, &ctx, Some(&rs), false, None).unwrap();
    assert_eq!((m.len(), m.as_slice()), (1, &[2u32][..]));
    let mut seq = inter_seq();
    seq.general.max_mlayer_id = EmbeddedLayerId::from_bits(2);
    seq.general.mlayer_dependency_map =
        MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(2));
    seq.general.tlayer_dependency_map = crate::headers::sequence::TLayerDependencyMap::default_for(
        TemporalLayerId::BASE,
        EmbeddedLayerId::from_bits(2),
    );
    let mut rs = test_ref_state(&[(0, 64, 64, 0, 100), (1, 64, 64, 10, 100)]);
    rs.slots[1].facts_mut().unwrap().mlayer_id = 2;
    let mut ctx = InterFrameContext {
        order_hint: Some(12),
        ..inter_ctx()
    };
    for (ml, exp) in [(1u8, &[0u32][..]), (2, &[1, 0][..])] {
        ctx.obu_mlayer_id = EmbeddedLayerId::from_bits(ml);
        let m = derive_implicit_ref_map(&seq, &ctx, Some(&rs), false, Some(FrameSize::new(64, 64)))
            .unwrap();
        assert_eq!(&m[..exp.len()], exp);
    }
}
#[test]
fn inter_ref_idx_out_of_buffer_range_is_flagged() {
    let mut seq = inter_seq();
    seq.inter.num_ref_frames = 20;
    let (c, _) = run_inter(
        &seq,
        &inter_ctx(),
        None,
        false,
        |b| tbits! { b; raw("00"), f(0, 20), bit(1), f(1, 3), f(17, 5), raw("00001") },
    );
    assert_eq!(
        (
            c.has_invalid_ref_frame_idx,
            c.ref_frame_idx.as_slice(),
            c.stop
        ),
        (true, &[17u32][..], Some(InterStop::ReachedSharedTail))
    );
}
#[test]
fn switch_frame_infers_primary_ref_none_and_reads_explicit_map() {
    let ctx = InterFrameContext {
        frame_type: FrameType::Switch,
        obu_type: ObuType::Switch,
        ..inter_ctx()
    };
    let (c, _) = run_inter(
        &inter_seq(),
        &ctx,
        None,
        true,
        |b| tbits! { b; f(0xFF, 8), f(1, 3), f(4, 3), f(1919, 12), f(1079, 12), raw("0001") },
    );
    assert_eq!(
        (
            c.primary_ref_frame,
            c.explicit_ref_frame_map,
            c.num_total_refs,
            c.frame_size,
            c.use_ref_frame_mvs,
            c.stop
        ),
        (
            Some(PRIMARY_REF_NONE),
            Some(true),
            Some(1),
            Some(FrameSize::new(1920, 1080)),
            Some(false),
            Some(InterStop::ReachedSharedTail)
        )
    );
}
#[test]
fn frame_size_with_refs_copies_valid_ref_dims() {
    let rs = test_ref_state(&[(2, 1280, 720, 0, 0)]);
    let (c, _) = run_inter(
        &inter_seq(),
        &inter_ctx(),
        Some(&rs),
        true,
        |b| tbits! { b; raw("00"), f(0, 8), bit(1), f(1, 3), f(2, 3), raw("100001") },
    );
    assert_eq!(c.frame_size, Some(FrameSize::new(1280, 720)));
}
#[test]
fn bru_triple_reads_and_inactive_returns() {
    let mut seq = inter_seq();
    seq.inter.enable_bru = true;
    let (c, _) = run_inter(
        &seq,
        &inter_ctx(),
        None,
        false,
        |b| tbits! { b; raw("00"), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), bit(1), f(1, 1), bit(1) },
    );
    assert_eq!(
        (
            c.use_bru,
            c.bru_ref,
            c.bru_inactive,
            c.use_ref_frame_mvs,
            c.stop
        ),
        (
            Some(true),
            Some(1),
            Some(true),
            Some(false),
            Some(InterStop::BruInactiveOrBridgeReturn)
        )
    );
}
#[test]
fn tip_control_and_ref_count_cases() {
    for tip_out in [false, true] {
        let mut seq = inter_seq();
        let ic = &mut seq.inter;
        (ic.enable_tip, ic.enable_tip_output) = (true, tip_out);
        let ctx = InterFrameContext {
            obu_type: if tip_out {
                ObuType::RegularTip
            } else {
                ObuType::RegularTileGroup
            },
            ..inter_ctx()
        };
        let (c, _) = run_inter(&seq, &ctx, None, false, |b| {
            b.bit(0);
            if !tip_out {
                b.bit(0);
            }
            tbits! { b; f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("10") }
            if !tip_out {
                b.bit(1);
            }
        });
        assert_eq!(
            (
                c.use_ref_frame_mvs,
                c.tmvp_sample_step_minus_1,
                c.tip_frame_mode,
                c.allow_tip_hole_fill,
                c.tip_global_wtd_index,
                c.stop
            ),
            (
                Some(true),
                Some(false),
                Some(if tip_out {
                    TipFrameMode::AsOutput
                } else {
                    TipFrameMode::AsRef
                }),
                Some(false),
                None,
                Some(InterStop::PoisonedReferenceState)
            )
        );
    }
    let tip_ctx = InterFrameContext {
        obu_type: ObuType::RegularTip,
        ..inter_ctx()
    };
    let mut seq = inter_seq();
    let ic = &mut seq.inter;
    (
        ic.enable_tip,
        ic.enable_tip_output,
        ic.enable_tip_refinemv,
        ic.enable_opfl_refine,
    ) = (true, true, true, REFINE_AUTO);
    let (c, n) = run_inter(
        &seq,
        &tip_ctx,
        None,
        false,
        |b| tbits! { b; bit(0), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("10") },
    );
    assert_eq!(
        (
            c.tip_frame_mode,
            c.allow_tip_hole_fill,
            c.tip_global_mv,
            c.tip_interpolation_filter,
            c.opfl_refine_type,
            c.stop,
            n
        ),
        (
            Some(TipFrameMode::AsOutput),
            Some(false),
            None,
            None,
            Some(REFINE_ALL),
            Some(InterStop::PoisonedReferenceState),
            21
        )
    );
    let mut seq = inter_seq();
    let ic = &mut seq.inter;
    (ic.enable_tip, ic.enable_tip_output) = (true, true);
    let rs = test_ref_state(&[(0, 4096, 2304, 1, 0), (1, 4096, 2304, 2, 0)]);
    let (c, n) = run_inter(
        &seq,
        &tip_ctx,
        Some(&rs),
        false,
        |b| tbits! { b; f(0, 9), f(0b101_0000_0011_0101, 15), bit(0), f(3, 4), f(4, 4), raw("1001") },
    );
    assert_eq!(
        (
            c.tip_frame_mode,
            c.tip_global_wtd_index,
            c.tip_global_mv,
            c.tip_interpolation_filter,
            c.stop,
            n
        ),
        (
            Some(TipFrameMode::AsOutput),
            Some(5),
            Some(TipGlobalMv { row: -3, col: 4 }),
            Some(InterpolationFilter::Eighttap),
            Some(InterStop::TipAsOutputReturn),
            37
        )
    );
    let eof = bits_bytes(|b| tbits! { b; f(0, 9), f(0b101_0000_0011_0101, 15) });
    assert!(matches!(
        parse_inter_control_into(
            &mut reader_at_zero(&eof),
            &seq,
            &tip_ctx,
            Some(&rs),
            false,
            &mut InterControl::default()
        ),
        Err(crate::error::Error::UnexpectedEof { .. })
    ));
    seq.inter.enable_tip_output = false;
    let (c, n) = run_inter(
        &seq,
        &tip_ctx,
        None,
        false,
        |b| tbits! { b; bit(0), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("101") },
    );
    assert_eq!(
        (c.tip_frame_mode, c.allow_tip_hole_fill, c.stop, n),
        (
            Some(TipFrameMode::AsRef),
            Some(false),
            Some(InterStop::PoisonedReferenceState),
            22
        )
    );
    for eq_w in [false, true] {
        let mut seq = inter_seq();
        let ic = &mut seq.inter;
        (
            ic.enable_tip,
            ic.enable_tip_hole_fill,
            ic.enable_tip_refinemv,
            ic.enable_opfl_refine,
        ) = (true, true, eq_w, if eq_w { REFINE_ALL as u8 } else { 0 });
        let ctx = InterFrameContext {
            order_hint: Some(if eq_w { 5 } else { 0 }),
            ..inter_ctx()
        };
        let rs = test_ref_state(&[
            (0, 4096, 2304, 1, 0),
            (1, 4096, 2304, if eq_w { 9 } else { 2 }, 0),
        ]);
        let (c, n) = run_inter(&seq, &ctx, Some(&rs), false, |b| {
            tbits! { b; raw("00"), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("1011") }
            if !eq_w {
                b.f(5, 3);
            }
            b.raw("00010");
        });
        assert_eq!(
            (
                c.tip_frame_mode,
                c.allow_tip_hole_fill,
                c.tip_global_wtd_index,
                c.tip_global_mv,
                c.tip_interpolation_filter,
                c.allow_intrabc,
                c.stop,
                n
            ),
            (
                Some(TipFrameMode::AsRef),
                Some(true),
                Some(if eq_w { 0 } else { 5 }),
                Some(TipGlobalMv::default()),
                Some(InterpolationFilter::EighttapSharp),
                Some(false),
                Some(InterStop::ReachedSharedTail),
                if eq_w { 29 } else { 32 }
            )
        );
    }
    let rs_skip = test_ref_state(&[
        (0, 4096, 2304, u32::MAX, 0),
        (1, 4096, 2304, 1, 0),
        (2, 4096, 2304, 9, 0),
    ]);
    assert_eq!(tip_ref_counts(Some(&rs_skip), &[0, 1, 2], 5), Some((1, 1)));
}
#[test]
fn inter_eof_before_primary_ref_is_error() {
    assert!(
        parse_inter_control_into(
            &mut reader_at_zero(&[]),
            &inter_seq(),
            &inter_ctx(),
            None,
            false,
            &mut InterControl::default()
        )
        .is_err()
    );
}
fn parse_inter_fixture(data: &[u8]) -> crate::headers::frame::info::FrameHeaderCore {
    use crate::headers::frame::info::{FrameHeaderParseInput, parse_frame_header_core};
    use crate::obu::{ParsedObu, PayloadStatus};
    use crate::stream::{ParsedBitstream, parse_bitstream_partial};
    let ParsedBitstream::Ivf(ivf) = parse_bitstream_partial(data) else {
        panic!("IVF")
    };
    let (mut seq, mut inter_obu) = (None, None);
    for obu in ivf.frames.iter().flat_map(|f| &f.obus) {
        match obu.header.obu_type {
            ObuType::SequenceHeader => {
                if let Ok(PayloadStatus::Parsed(ParsedObu::SequenceHeader(sh))) =
                    obu.payload_status()
                {
                    seq = Some(*sh);
                }
            }
            ObuType::RegularTileGroup if inter_obu.is_none() => inter_obu = Some(*obu),
            _ => {}
        }
    }
    let (seq, obu) = (seq.unwrap(), inter_obu.unwrap());
    let rs = test_ref_state(&[(0, 64, 64, 0, 0)]);
    let mut r = BitReader::new(obu.payload, obu.payload_offset());
    parse_frame_header_core(
        &mut r,
        &FrameHeaderParseInput {
            obu_type: obu.header.obu_type,
            obu_mlayer_id: obu.header.embedded_layer_id,
            obu_tlayer_id: obu.header.temporal_layer_id,
            first_picture_in_tu: false,
            active_sequence: Some(&seq),
            mfh_record: None,
            reference_state: Some(&rs),
        },
    )
    .unwrap()
}
#[test]
fn frame_header_core_inter_implicit_map_reaches_shared_tail_on_fixture() {
    let c = parse_inter_fixture(include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-key-inter-64x64.ivf"
    ));
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.frame_type,
            i.explicit_ref_frame_map,
            i.num_total_refs,
            i.ref_frame_idx.as_slice(),
            i.stop
        ),
        (
            Some(FrameType::Inter),
            Some(false),
            Some(1),
            &[0u32][..],
            Some(InterStop::ReachedSharedTail)
        )
    );
    assert!(!c.status.is_truncated_in_modeled_region());
}
#[test]
fn frame_header_core_inter_fixture_reaches_inter_header_complete() {
    use crate::headers::frame::info::FrameHeaderParseStatus;
    use crate::headers::frame::tail::TxMode;
    let c = parse_inter_fixture(include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-2frame-inter-64x64.ivf"
    ));
    let (i, tile, tail) = (
        c.inter.as_ref().unwrap(),
        c.tile_info.as_ref().unwrap(),
        c.inter_tail.as_ref().unwrap(),
    );
    assert_eq!(
        (
            c.status,
            c.frame_type,
            i.stop,
            i.explicit_ref_frame_map,
            i.num_total_refs,
            i.ref_frame_idx.as_slice()
        ),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            Some(FrameType::Inter),
            Some(InterStop::ReachedSharedTail),
            Some(false),
            Some(1),
            &[0u32][..]
        )
    );
    assert!(!c.status.is_truncated_in_modeled_region());
    assert_eq!(
        (
            tile.tile_cols,
            tile.tile_rows,
            c.quantization_params.unwrap().base_q_idx,
            c.segmentation_params.unwrap().segmentation_enabled,
            c.deblocking_filter_params.unwrap().apply_deblocking_filter
        ),
        (1, 1, 119, false, [false; 4])
    );
    assert_eq!(
        (
            tail.tx_mode,
            tail.reference_select,
            tail.skip_mode_present,
            tail.allow_bawp,
            tail.allow_warpmv_mode,
            tail.reduced_tx_set,
            tail.global_motion.use_global_motion,
            c.film_grain.unwrap().apply_grain
        ),
        (TxMode::Largest, false, false, false, false, 0, false, false)
    );
}

#[test]
fn implicit_map_rank_order_and_eligibility() {
    let seq = implicit_seq();
    let mut ctx = inter_ctx();
    ctx.order_hint = Some(100);
    let mut rs = test_ref_state(&[
        (0, 64, 64, 8, 40),
        (1, 64, 64, 5, 40),
        (3, 64, 64, 8, 40),
        (4, 64, 64, RESTRICTED_ORDER_HINT, 40),
    ]);
    rs.counters[3] = rs.counters[0];
    let refs = |state: &ReferenceHeaderState, check, size| {
        derive_implicit_ref_map(&seq, &ctx, Some(state), check, size).unwrap()
    };
    let small = Some(FrameSize::new(64, 64));
    let large = Some(FrameSize::new(1280, 720));
    let single = test_ref_state(&[(0, 64, 64, 99, 70)]);
    for check in [false, true] {
        assert_eq!(refs(&single, check, small).as_slice(), [0]);
        assert!(refs(&test_ref_state(&[]), check, small).is_empty());
    }
    let tie = test_ref_state(&[(0, 64, 64, 99, 40), (1, 64, 64, 101, 40)]);
    assert_eq!(refs(&tie, false, None).as_slice(), [0, 1]);
    assert_eq!(refs(&rs, false, None).as_slice(), [0, 1]);
    assert_eq!(refs(&rs, true, small).as_slice(), [0, 1, 4]);
    assert_eq!(refs(&rs, true, large).as_slice(), [4]);
    rs.allowed_frames = Some(!1);
    assert_eq!(refs(&rs, true, small).as_slice(), [1, 4]);
    rs.allowed_frames = Some(1 << 3);
    assert!(refs(&rs, false, None).is_empty());
    let mut full = ReferenceHeaderState::empty(8);
    for i in 0..8 {
        let mut f = RefSlotFacts::minimal(64, 64, 90 - i * 3);
        f.base_q_idx = 50 + i;
        full.slots[i as usize] = RefSlotState::Valid(f);
        full.counters[i as usize] = i;
    }
    let ranked = refs(&full, false, None);
    assert_eq!(ranked.as_slice(), [0, 1, 2, 3, 4, 5, 6]);
    let mut temporal = test_ref_state(&[
        (0, 64, 64, 8, 40),
        (1, 64, 64, 9, 40),
        (2, 64, 64, RESTRICTED_ORDER_HINT, 40),
    ]);
    for (s, id) in temporal.slots[..3].iter_mut().zip([0, 2, 3]) {
        s.facts_mut().unwrap().tlayer_id = id;
    }
    let mut seq = seq;
    seq.general.tlayer_dependency_map = crate::headers::sequence::TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(3),
        EmbeddedLayerId::BASE,
    );
    ctx.obu_tlayer_id = TemporalLayerId::from_bits(1);
    let m = derive_implicit_ref_map(&seq, &ctx, Some(&temporal), true, small).unwrap();
    assert_eq!(m.as_slice(), [0]);
}
#[test]
fn implicit_map_uses_default_size_only_when_known() {
    let seq = implicit_seq();
    let rs = test_ref_state(&[(1, 64, 64, 0, 40), (4, 64, 64, RESTRICTED_ORDER_HINT, 40)]);
    for (size, expected, stop) in [
        (None, 1, InterStop::UnmodeledDerivation),
        (
            Some(FrameSize::new(1280, 720)),
            4,
            InterStop::ReachedSharedTail,
        ),
    ] {
        let ctx = InterFrameContext {
            default_frame_size: size,
            ..inter_ctx()
        };
        let (c, _) = run_inter(
            &seq,
            &ctx,
            Some(&rs),
            false,
            |b| tbits! {b; raw("00"), f(0,8),raw("000010")},
        );
        assert_eq!(c.stop, Some(stop));
        assert_eq!(c.num_total_refs, Some(1));
        assert_eq!(c.ref_frame_idx.as_slice(), [expected]);
    }
}
