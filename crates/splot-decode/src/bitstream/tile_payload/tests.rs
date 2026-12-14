// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use super::cdf::{TileCdfError, TileCdfPolicyInput, TileCdfSelector};
use super::*;
use crate::DecodeLimitThreshold;
use splot_core::headers::tile_group::{TileGroupFraming, parse_tile_group_framing};
use splot_core::symbol::{SymbolDecoder, SymbolDecoderConfig};
use splot_core::types::ObuType;

const MAX: fn(u64) -> DecodeLimitThreshold = DecodeLimitThreshold::Max;
fn one_grid() -> TileGridFacts<'static> {
    TileGridFacts::new(1, 1, &[0, 16], &[0, 8])
}
fn two_grid() -> TileGridFacts<'static> {
    TileGridFacts::new(2, 1, &[0, 16, 32], &[0, 8])
}
fn base_frame() -> TileFrameFacts {
    TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false)
}
fn one_framing(p: &[u8]) -> TileGroupFraming {
    parse_tile_group_framing(p, 0, 0, 1, false)
}

fn input<'a>(
    p: &'a [u8],
    f: &'a TileGroupFraming,
    grid: TileGridFacts<'a>,
    frame: TileFrameFacts,
    limits: DecodeLimits,
) -> TilePayloadBoundaryInput<'a, 'a> {
    TilePayloadBoundaryInput::new(p, ByteOffset::new(256), f, grid, frame, limits)
}

#[test]
fn single_multi_tile_cdf_policy_and_continuation_scratch_reuse() {
    let payload = [0x80, 0x00];
    let framing = one_framing(&payload);
    let mut plan = plan_tile_payload_boundary(&input(
        &payload,
        &framing,
        one_grid(),
        base_frame(),
        DecodeLimits::unlimited(),
    ))
    .unwrap();
    assert_eq!(plan.work_units().len(), 1);
    let (tile_bytes, unit) = plan.tile_mut(0).unwrap();
    assert_eq!(
        (
            unit.tile_num(),
            unit.mi_row_range(),
            unit.mi_col_range(),
            tile_bytes,
            unit.tile_byte_span(),
            unit.tile_size()
        ),
        (
            0,
            0..8,
            0..16,
            payload.as_slice(),
            ByteSpan::new(ByteOffset::new(256), 2),
            2
        )
    );
    assert_eq!(
        (
            unit.cdf().update_mode(),
            unit.cdf().save_policy().copy_cdf,
            unit.cdf().save_policy().avg_cdf
        ),
        (CdfUpdateMode::Enabled, true, false)
    );
    let sel = TileCdfSelector::DoSplit {
        plane_start: 0,
        ctx: 0,
    };
    let before = unit
        .cdf_mut()
        .tile_cdfs_mut()
        .with_row_mut(sel, |r| r.to_vec())
        .unwrap();
    assert_eq!(before, splot_core::tables::cdf::DEFAULT_DO_SPLIT_CDF[0][0]);
    let mut sym = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(256),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled),
    )
    .unwrap();
    plan.work_units_mut()[0]
        .cdf_mut()
        .tile_cdfs_mut()
        .read_partition_entry_symbol(sel, &mut sym)
        .unwrap();
    assert_ne!(
        plan.work_units_mut()[0]
            .cdf_mut()
            .tile_cdfs_mut()
            .with_row_mut(sel, |r| r.to_vec())
            .unwrap(),
        before
    );
    assert!(plan.reaches_last_tile_group());

    let mut df = base_frame();
    df.disable_cdf_update = true;
    assert_eq!(
        plan_tile_payload_boundary(&input(
            &[0x80],
            &one_framing(&[0x80]),
            one_grid(),
            df,
            DecodeLimits::unlimited()
        ))
        .unwrap()
        .work_units()[0]
            .cdf()
            .update_mode(),
        CdfUpdateMode::Disabled
    );

    let pf = base_frame().with_cdf_policy(TileCdfPolicyInput::new(16, 1, true, true, 0));
    let sp = plan_tile_payload_boundary(&input(
        &payload,
        &framing,
        one_grid(),
        pf,
        DecodeLimits::unlimited(),
    ))
    .unwrap()
    .work_units()[0]
        .cdf()
        .save_policy();
    assert_eq!((sp.num_log2, sp.avg_cdf, sp.copy_cdf), (0, true, false));

    let bad_pf = base_frame().with_cdf_policy(TileCdfPolicyInput::new(16, 1, false, false, 2));
    assert!(matches!(
        plan_tile_payload_boundary(&input(
            &payload,
            &framing,
            one_grid(),
            bad_pf,
            DecodeLimits::unlimited()
        )),
        Err(TilePayloadBoundaryError::Cdf(
            TileCdfError::ContextUpdateTileOutOfRange {
                context_update_tile_id: 2,
                tile_count: 1
            }
        ))
    ));

    let mp = [0x00, 0x80, 0x00];
    let mf = parse_tile_group_framing(&mp, 0, 1, 1, false);
    let mplan = plan_tile_payload_boundary(&input(
        &mp,
        &mf,
        two_grid(),
        base_frame(),
        DecodeLimits::unlimited(),
    ))
    .unwrap();
    assert_eq!(mplan.work_units().len(), 2);
    let (u0, u1) = (&mplan.work_units()[0], &mplan.work_units()[1]);
    assert_eq!(
        (
            u0.tile_num(),
            u0.mi_col_range(),
            mplan.resolved_tile_bytes(u0),
            u0.tile_byte_span(),
            u0.cdf().save_policy().copy_cdf
        ),
        (
            0,
            0..16,
            Some(&[0x80][..]),
            ByteSpan::new(ByteOffset::new(257), 1),
            true
        )
    );
    assert_eq!(
        (
            u1.tile_num(),
            u1.mi_col_range(),
            mplan.resolved_tile_bytes(u1),
            u1.tile_byte_span(),
            u1.cdf().save_policy().copy_cdf
        ),
        (
            1,
            16..32,
            Some(&[0x00][..]),
            ByteSpan::new(ByteOffset::new(258), 1),
            false
        )
    );

    let mut storage = TileCdfStorage::default();
    let low = Arc::clone(TileCdfStorage::defaults(&mut storage.defaults, 0));
    assert!(Arc::ptr_eq(
        &low,
        TileCdfStorage::defaults(&mut storage.defaults, 90)
    ));
    let high = TileCdfStorage::defaults(&mut storage.defaults, 255);
    assert_eq!(
        (
            **high == FrameCdfSubset::default_for_base_q(255),
            *low == FrameCdfSubset::from_defaults()
        ),
        (true, true)
    );
    let ptr = Arc::as_ptr(high);
    let reset = TileCdfStorage::defaults(&mut storage.defaults, 91);
    assert_eq!(
        (ptr, **reset == FrameCdfSubset::default_for_base_q(91)),
        (Arc::as_ptr(reset), true)
    );

    let init = Arc::new(FrameCdfSubset::from_defaults());
    let framing = one_framing(&[0x80]);
    let inp = input(
        &[0x80],
        &framing,
        one_grid(),
        base_frame().with_initial_cdfs(Arc::clone(&init)),
        DecodeLimits::unlimited(),
    );
    let mut scratch = TilePayloadScratch::default();
    let base_rc = Arc::strong_count(&init);
    let p1 = plan_tile_payload_boundary_with_storage(
        &inp,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    let cdf_ptr = std::ptr::from_ref(p1.work_units()[0].cdf().tile_cdfs());
    assert_eq!(Arc::strong_count(&init), base_rc + 1);
    p1.retire_into(&mut scratch);
    assert_eq!(Arc::strong_count(&init), base_rc);
    let p2 = plan_tile_payload_boundary_with_storage(
        &inp,
        &mut scratch.work_units,
        &mut scratch.tile_cdfs,
    )
    .unwrap();
    assert_eq!(
        std::ptr::from_ref(p2.work_units()[0].cdf().tile_cdfs()),
        cdf_ptr
    );

    let (p_a, p_b) = ([0x80], [0x00]);
    let (f_a, f_b) = (
        parse_tile_group_framing(&p_a, 0, 0, 1, false),
        parse_tile_group_framing(&p_b, 1, 1, 1, false),
    );
    let i_a = TilePayloadBoundaryInput::new(
        &p_a,
        ByteOffset::new(17),
        &f_a,
        two_grid(),
        TileFrameFacts::new(ObuType::ClosedLoopKey, true, false, 42, false),
        DecodeLimits::unlimited(),
    );
    let i_b = TilePayloadBoundaryInput::new(
        &p_b,
        ByteOffset::new(901),
        &f_b,
        two_grid(),
        TileFrameFacts::new(ObuType::ClosedLoopKey, true, true, 42, false),
        DecodeLimits::unlimited(),
    );
    let mut c1 = plan_tile_payload_boundary(&i_a).unwrap();
    let c2 = plan_tile_payload_boundary(&i_b).unwrap();
    let src = SourceBytes::new(&p_a, 17);
    assert!(c1.uses_only(src) && !c1.uses_only(SourceBytes::new(&p_a, 18)));
    c1.append_continuation(c2, &mut Vec::new()).unwrap();
    assert!(!c1.uses_only(src));
    assert_eq!(
        (
            c1.resolved_tile_bytes(&c1.work_units()[0]),
            c1.resolved_tile_bytes(&c1.work_units()[1]),
            c1.work_units()[0].tile_byte_span().start.get(),
            c1.work_units()[1].tile_byte_span().start.get()
        ),
        (Some(&[0x80][..]), Some(&[0x00][..]), 17, 901)
    );

    let mut sc = TilePayloadScratch::default();
    let mut a =
        plan_tile_payload_boundary_with_storage(&i_a, &mut sc.work_units, &mut sc.tile_cdfs)
            .unwrap();
    core::mem::swap(&mut sc.work_units, &mut sc.continuation_work_units);
    let b = plan_tile_payload_boundary_with_storage(&i_b, &mut sc.work_units, &mut sc.tile_cdfs)
        .unwrap();
    a.append_continuation(b, &mut sc.continuation_work_units)
        .unwrap();
    let cont_ptr = sc.continuation_work_units.as_ptr();
    a.retire_into(&mut sc);
    let mut a =
        plan_tile_payload_boundary_with_storage(&i_a, &mut sc.work_units, &mut sc.tile_cdfs)
            .unwrap();
    core::mem::swap(&mut sc.work_units, &mut sc.continuation_work_units);
    let b = plan_tile_payload_boundary_with_storage(&i_b, &mut sc.work_units, &mut sc.tile_cdfs)
        .unwrap();
    assert_eq!(b.work_units.as_ptr(), cont_ptr);
    a.append_continuation(b, &mut sc.continuation_work_units)
        .unwrap();
    assert_eq!(a.work_units.len(), 2);

    let mut grow = TilePayloadScratch::default();
    grow.work_units.reserve_exact(1);
    assert_eq!(
        plan_tile_payload_boundary_with_storage(
            &input(
                &mp,
                &mf,
                two_grid(),
                base_frame(),
                DecodeLimits::unlimited()
            ),
            &mut grow.work_units,
            &mut grow.tile_cdfs
        )
        .unwrap()
        .work_units()
        .len(),
        2
    );
}

#[test]
fn boundary_malformed_limits_admission_and_fuzz_safety() {
    let p2 = [0x80, 0x00];
    let f2 = one_framing(&p2);
    assert!(matches!(
        plan_tile_payload_boundary(&input(&p2, &parse_tile_group_framing(&p2, 2, 1, 1, false), one_grid(), base_frame(), DecodeLimits::unlimited())),
        Err(TilePayloadBoundaryError::Unsupported(u)) if u.reason() == TilePayloadUnsupportedReason::MissingTileFramingRecords
    ));
    assert!(matches!(
        plan_tile_payload_boundary(&input(
            &[0x80],
            &parse_tile_group_framing(&[0x80], 1, 1, 1, false),
            one_grid(),
            base_frame(),
            DecodeLimits::unlimited()
        )),
        Err(TilePayloadBoundaryError::Malformed(
            TilePayloadMalformed::InvalidTileGrid { tile_num: 1 }
        ))
    ));
    assert!(matches!(
        plan_tile_payload_boundary(&input(&[], &parse_tile_group_framing(&[], 0, 0, 1, false), one_grid(), base_frame(), DecodeLimits::unlimited())),
        Err(TilePayloadBoundaryError::Malformed(TilePayloadMalformed::FramingDefect(d))) if d.label() == "zero-size-tile"
    ));
    assert!(matches!(
        check_tile_range(&[0x80], 0, 0, 2),
        Err(TilePayloadBoundaryError::Malformed(
            TilePayloadMalformed::TileRangeOutOfBounds {
                tile_num: 0,
                tile_data_offset: 0,
                tile_size: 2,
                payload_len: 1
            }
        ))
    ));
    assert!(matches!(
        check_tile_range(&[0x80], 0, u64::MAX, 1),
        Err(TilePayloadBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.op() == Some(DecodeLimitOp::Add)
    ));

    assert!(matches!(
        plan_tile_payload_boundary(&input(&p2, &f2, one_grid(), base_frame(), DecodeLimits::unlimited().with_max_tile_payload_bytes(MAX(1)))),
        Err(TilePayloadBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.actual() == Some(2)
    ));
    assert!(matches!(
        plan_tile_payload_boundary(&input(&p2, &f2, one_grid(), base_frame(), DecodeLimits::unlimited().with_max_tile_count(MAX(0)))),
        Err(TilePayloadBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(1)
    ));
    assert!(
        plan_tile_payload_boundary(&input(
            &p2,
            &f2,
            one_grid(),
            base_frame(),
            DecodeLimits::unlimited()
                .with_max_tile_payload_bytes(MAX(2))
                .with_max_tile_count(MAX(1))
        ))
        .is_ok()
    );
    let mp = [0x00, 0x80, 0x80];
    assert_eq!(
        plan_tile_payload_boundary(&input(
            &mp,
            &parse_tile_group_framing(&mp, 0, 1, 1, false),
            two_grid(),
            base_frame(),
            DecodeLimits::unlimited().with_max_tile_payload_bytes(MAX(1))
        ))
        .unwrap()
        .work_units()
        .len(),
        2
    );
    assert!(matches!(
        plan_tile_payload_boundary(&input(&[0x80], &parse_tile_group_framing(&[0x80], 1, 1, 1, false), two_grid(), base_frame(), DecodeLimits::unlimited().with_max_tile_count(MAX(1)))),
        Err(TilePayloadBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(2)
    ));

    let p1 = [0x80];
    let f1 = one_framing(&p1);
    let olk = plan_tile_payload_boundary(&input(
        &p1,
        &f1,
        one_grid(),
        TileFrameFacts::new(ObuType::OpenLoopKey, true, true, 0, false),
        DecodeLimits::unlimited(),
    ))
    .unwrap();
    assert_eq!(
        (
            olk.work_units().len(),
            olk.resolved_tile_bytes(&olk.work_units()[0]),
            olk.reaches_last_tile_group()
        ),
        (1, Some(&p1[..]), true)
    );
    for (frame, reason) in [
        (
            TileFrameFacts::new(ObuType::Padding, true, true, 0, false),
            TilePayloadUnsupportedReason::NonClosedLoopKey,
        ),
        (
            TileFrameFacts::new(ObuType::ClosedLoopKey, false, true, 0, false),
            TilePayloadUnsupportedReason::NonIntraFrame,
        ),
    ] {
        assert!(matches!(
            plan_tile_payload_boundary(&input(&p1, &f1, one_grid(), frame, DecodeLimits::unlimited())),
            Err(TilePayloadBoundaryError::Unsupported(u)) if u.reason() == reason && u.byte_offset() == ByteOffset::new(256) && !u.message().is_empty()
        ));
    }

    for grid in [
        TileGridFacts::new(1, 1, &[0], &[0, 8]),
        TileGridFacts::new(1, 1, &[0, 16], &[8, 8]),
        TileGridFacts::new(1, 1, &[0, 16], &[8, 0]),
        TileGridFacts::new(1, 1, &[4, 4], &[0, 8]),
        TileGridFacts::new(1, 1, &[16, 0], &[0, 8]),
    ] {
        assert!(matches!(
            plan_tile_payload_boundary(&input(
                &p1,
                &f1,
                grid,
                base_frame(),
                DecodeLimits::unlimited()
            )),
            Err(TilePayloadBoundaryError::Malformed(
                TilePayloadMalformed::InvalidTileGrid { tile_num: 0 }
            ))
        ));
    }
    for err in [
        checked_byte_offset(
            ByteOffset::new(u64::MAX),
            1,
            DecodeLimitName::MaxTilePayloadBytes,
        )
        .unwrap_err(),
        checked_byte_span(
            ByteOffset::new(u64::MAX),
            1,
            DecodeLimitName::MaxTilePayloadBytes,
        )
        .unwrap_err(),
    ] {
        assert_eq!(
            (err.name(), err.op()),
            (
                DecodeLimitName::MaxTilePayloadBytes,
                Some(DecodeLimitOp::Add)
            )
        );
    }
    for len in 0..=8usize {
        let p = vec![0x80; len];
        let _ = plan_tile_payload_boundary(&input(
            &p,
            &one_framing(&p),
            one_grid(),
            base_frame(),
            DecodeLimits::unlimited(),
        ));
    }
}
