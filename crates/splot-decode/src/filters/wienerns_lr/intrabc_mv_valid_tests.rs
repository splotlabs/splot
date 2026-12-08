// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

fn leaf(mi: (usize, usize), size: usize, rows: usize, cols: usize) -> IntrabcMvBlock {
    IntrabcMvBlock {
        mi,
        size: (size, size),
        chroma: None,
        tile: (0..rows, 0..cols),
        sb_size: 64,
        allow_local_intrabc: false,
        allow_global_intrabc: true,
        allow_extra_ibc_range: false,
    }
}

const fn bv(rows: i32, cols: i32) -> [i32; 2] {
    [rows * 8, cols * 8]
}

fn global(block: &IntrabcMvBlock, mv: [i32; 2]) -> bool {
    is_mv_valid(block, None, mv)
}

fn coded(cells: &[(Range<usize>, Range<usize>)]) -> impl Fn(usize, usize) -> bool + '_ {
    move |r, c| {
        cells
            .iter()
            .any(|(rs, cs)| rs.contains(&r) && cs.contains(&c))
    }
}

fn buffers_after(last: usize) -> IbcBuffers {
    let mut buffers = IbcBuffers::start_sb_row(0, true);
    for col in 0..=last {
        buffers.update(0, col * 16, |_, _| false);
    }
    buffers
}

fn local(
    block: &IntrabcMvBlock,
    sdp_intra: bool,
    buffers: &IbcBuffers,
    coded: &dyn Fn(usize, usize) -> bool,
    mv: [i32; 2],
) -> bool {
    is_mv_valid(
        block,
        Some(&LocalAreaState {
            sdp_intra,
            buffers,
            coded,
        }),
        mv,
    )
}

fn local_leaf(mi: (usize, usize), size: usize) -> IntrabcMvBlock {
    IntrabcMvBlock {
        allow_local_intrabc: true,
        allow_global_intrabc: false,
        ..leaf(mi, size, 32, 128)
    }
}

fn check_tile(tile: &TileLocalIbcState, block: &IntrabcMvBlock, mv: [i32; 2]) -> bool {
    let coded_fn = |r, c| tile.is_coded(r, c);
    local(block, false, tile.buffers(), &coded_fn, mv)
}

#[test]
fn tile_edges_global_delay_wavefront_and_extra_range() {
    let mut block = leaf((16, 16), 16, 32, 64);
    block.tile = (8..32, 8..64);
    let edges = [32, 32, 128, 256];
    for (mv, ok) in [
        (bv(-32, -32), true),
        (bv(-33, -32), false),
        (bv(-32, -33), false),
        (bv(48, 0), true),
        (bv(49, 0), false),
        ([48 * 8 + 1, 0], false),
        (bv(0, 176), true),
        ([0, 176 * 8 + 4], false),
    ] {
        assert_eq!(
            source_within_tile(block.mi, block.size, None, edges, mv),
            ok
        );
    }
    block.mi = (17, 17);
    block.size = (4, 4);
    block.chroma = Some(((16, 16), (8, 8)));
    block.allow_global_intrabc = false;
    block.allow_local_intrabc = true;
    assert!(!is_mv_valid(&block, None, bv(-32, -32)));
    let cmi = block.chroma.map(|(mi, _)| mi);
    assert!(source_within_tile(
        block.mi,
        block.size,
        cmi,
        edges,
        bv(-32, -32)
    ));
    assert!(!source_within_tile(
        block.mi,
        block.size,
        cmi,
        edges,
        bv(-32, -33)
    ));

    let mut b = leaf((16, 32), 16, 32, 64);
    assert!(global(&b, bv(-64, -64)) && global(&b, bv(-64, -16)));
    assert!(!global(&b, bv(-64, -15)) && !global(&b, bv(0, -128)));
    b.allow_global_intrabc = false;
    assert!(!global(&b, bv(-64, -64)));
    b.allow_local_intrabc = true;
    assert!(!global(&b, bv(0, -128)));

    let wf = leaf((16, 0), 16, 32, 256);
    assert!(global(&wf, bv(-64, 48)) && !global(&wf, bv(-64, 49)));

    let mut extra = IntrabcMvBlock {
        sb_size: 128,
        ..leaf((16, 64), 16, 64, 256)
    };
    assert!(!global(&extra, bv(-64, -256)));
    extra.allow_extra_ibc_range = true;
    assert!(global(&extra, bv(-64, -256)) && !global(&extra, bv(-64, -207)));
    extra.mi = (0, 64);
    assert!(!global(&extra, bv(0, -256)));
}

#[test]
fn local_area_buffers_sdp_global_fallback_and_offset() {
    let b = local_leaf((4, 16), 8);
    let bufs = buffers_after(1);
    let c1 = coded(&[(0..8, 0..16), (0..4, 16..32), (4..6, 18..20)]);
    assert!(local(&b, false, &bufs, &c1, bv(0, -32)) && local(&b, false, &bufs, &c1, bv(-16, 0)));
    assert!(!local(&b, false, &bufs, &c1, bv(16, -32)) && !local(&b, false, &bufs, &c1, bv(0, 8)));

    let b5 = local_leaf((4, 80), 8);
    let bufs5 = buffers_after(5);
    let c5 = coded(&[(0..16, 0..80), (0..4, 80..96)]);
    assert!(
        !local(&b5, false, &bufs5, &c5, bv(0, -300))
            && local(&b5, false, &bufs5, &c5, bv(24, -128))
    );
    assert!(
        !local(&b5, false, &bufs5, &c5, bv(-16, -256))
            && local(&b5, false, &bufs5, &c5, bv(24, -256))
    );
    assert!(!local(
        &b5,
        false,
        &IbcBuffers::start_sb_row(0, true),
        &c5,
        bv(24, -128)
    ));

    let b128 = IntrabcMvBlock {
        sb_size: 128,
        ..local_leaf((20, 20), 8)
    };
    let mut bufs128 = IbcBuffers::start_sb_row(0, false);
    for (r, c) in [(0, 0), (0, 16), (16, 0), (16, 16)] {
        bufs128.update(r, c, |_, _| false);
    }
    let c128 = coded(&[(0..32, 0..16), (0..16, 16..32), (16..20, 16..32)]);
    assert!(
        local(&b128, false, &bufs128, &c128, bv(-16, -32))
            && local(&b128, false, &bufs128, &c128, bv(-48, 0))
    );

    let bsdp = IntrabcMvBlock {
        chroma: Some(((4, 16), (8, 8))),
        ..local_leaf((5, 17), 4)
    };
    let csdp = coded(&[(0..16, 0..14), (5..8, 14..16), (0..4, 16..32)]);
    assert!(
        !local(&bsdp, false, &bufs, &csdp, bv(0, -8))
            && local(&bsdp, true, &bufs, &csdp, bv(0, -8))
    );

    let mut both = local_leaf((16, 32), 16);
    let empty_c = coded(&[]);
    let fresh16 = IbcBuffers::start_sb_row(16, true);
    assert!(!local(&both, false, &fresh16, &empty_c, bv(-64, -64)));
    both.allow_global_intrabc = true;
    assert!(local(&both, false, &fresh16, &empty_c, bv(-64, -64)));

    let boff = IntrabcMvBlock {
        allow_local_intrabc: true,
        allow_global_intrabc: false,
        ..leaf((4, 12), 16, 16, 64)
    };
    let coff = coded(&[(0..4, 0..16), (4..16, 0..12)]);
    let fresh0 = IbcBuffers::start_sb_row(0, true);
    let state = LocalAreaState {
        sdp_intra: false,
        buffers: &fresh0,
        coded: &coff,
    };
    assert!(is_mv_valid(&boff, Some(&state), [-128, -160]));
    assert!(!is_offset_mv_valid(
        &boff,
        Some(&state),
        [-128, -160],
        (-1, -1)
    ));
    assert!(is_offset_mv_valid(
        &boff,
        Some(&state),
        [-120, -160],
        (-1, -1)
    ));
}

#[test]
fn ibc_buffers_bru_reset_and_tile_local_state_invariants() {
    for (inactive, expected) in [(false, Some((0, 0))), (true, None)] {
        let mut b = IbcBuffers::start_sb_row(0, true);
        assert_eq!((b.cur(), b.stored()), ((0, 0), [None; 4]));
        assert!(b.update(0, 16, |r, c| {
            assert_eq!((r, c), (0, 0));
            inactive
        }));
        assert_eq!(
            (b.cur(), b.stored()),
            ((0, 1), [expected, None, None, None])
        );

        let mut b4 = IbcBuffers::start_sb_row(0, true);
        for col in [16, 32, 48] {
            b4.update(0, col, |_, _| false);
        }
        b4.update(0, 64, |r, c| {
            assert_eq!((r, c), (0, 48));
            inactive
        });
        assert_eq!(b4.cur(), (0, 4));
        assert_eq!(
            b4.stored(),
            if inactive {
                [None; 4]
            } else {
                [Some((0, 0)), Some((0, 1)), Some((0, 2)), Some((0, 3))]
            }
        );
    }
    for (r, c) in [(0, 16), (16, 0), (16, 16)] {
        let mut b128 = IbcBuffers::start_sb_row(0, false);
        assert!(b128.update(r, c, |_, _| true));
        assert_eq!(b128.stored(), [Some((0, 0)), None, None, None]);
    }

    let mut tile = TileLocalIbcState::new(0..32, 0..96, 16, false).unwrap();
    tile.begin_superblock(0, true);
    tile.enter_leaf(0, 0, 16, 16, true);
    assert!(tile.is_coded(0, 0));
    tile.begin_superblock(0, false);
    tile.enter_leaf(0, 16, 4, 4, false);
    assert_eq!(tile.buffers().stored(), [None; 4]);
    let b_sb1 = IntrabcMvBlock {
        tile: (0..32, 0..96),
        ..local_leaf((4, 16), 8)
    };
    assert!(
        !check_tile(&tile, &b_sb1, bv(0, -16))
            && !check_tile(&tile, &b_sb1, bv(0, 4))
            && check_tile(&tile, &b_sb1, bv(-16, 0))
    );

    tile.enter_leaf(4, 16, 12, 12, false);
    tile.begin_superblock(0, false);
    tile.enter_leaf(0, 32, 16, 16, false);
    tile.begin_superblock(0, false);
    tile.enter_leaf(0, 48, 4, 4, false);
    assert_eq!(
        tile.buffers().stored(),
        [None, Some((0, 1)), Some((0, 2)), None]
    );
    let b_sb3 = IntrabcMvBlock {
        mi: (4, 48),
        ..b_sb1
    };
    assert!(
        check_tile(&tile, &b_sb3, bv(0, -64))
            && check_tile(&tile, &b_sb3, bv(0, -128))
            && !check_tile(&tile, &b_sb3, bv(-16, -192))
    );

    let mut tile2 = TileLocalIbcState::new(0..16, 16..64, 16, false).unwrap();
    tile2.begin_superblock(0, false);
    tile2.enter_leaf(0, 16, 16, 16, false);
    tile2.begin_superblock(0, false);
    tile2.enter_leaf(0, 32, 4, 4, false);
    let b_t2 = IntrabcMvBlock {
        tile: (0..16, 16..64),
        ..local_leaf((0, 32), 8)
    };
    assert!(check_tile(&tile2, &b_t2, bv(0, -16)) && !check_tile(&tile2, &b_t2, bv(0, -68)));
}

#[test]
fn large_leaves_collisions_slot_reset_and_non_intrabc_sb64() {
    let mut sb128 = TileLocalIbcState::new(0..32, 0..56, 32, false).unwrap();
    sb128.begin_superblock(0, true);
    sb128.enter_leaf(0, 0, 32, 32, true);
    sb128.finish_large_leaf(0, 0, 32, 32, true);
    assert_eq!(
        (sb128.buffers().cur(), sb128.buffers().stored()),
        ((1, 1), [Some((0, 0)), Some((0, 1)), Some((1, 0)), None])
    );

    let mut clipped = TileLocalIbcState::new(0..32, 0..40, 32, false).unwrap();
    clipped.begin_superblock(0, false);
    clipped.enter_leaf(0, 0, 16, 16, false);
    clipped.enter_leaf(0, 16, 16, 16, false);
    clipped.record_out_of_frame(16, 16, 16, 16, false);
    assert!(clipped.is_coded(31, 31) && clipped.buffers().cur() == (1, 1));

    let mut row = TileLocalIbcState::new(0..16, 0..128, 16, false).unwrap();
    for col in [0, 16, 32, 48] {
        row.begin_superblock(0, false);
        row.enter_leaf(0, col, 16, 16, false);
    }
    row.begin_superblock(0, false);
    row.enter_leaf(0, 64, 4, 4, false);
    let b_row = IntrabcMvBlock {
        tile: (0..16, 0..128),
        ..local_leaf((4, 64), 8)
    };
    assert!(
        !check_tile(&row, &b_row, bv(-16, -256))
            && !check_tile(&row, &b_row, [0, -60])
            && check_tile(&row, &b_row, bv(-16, -64))
    );

    let mut st = TileLocalIbcState::new(0..16, 0..32, 16, false).unwrap();
    st.begin_superblock(0, false);
    st.enter_leaf(0, 0, 8, 8, false);
    assert!(st.is_coded(4, 4));
    st.reset_for_tile(16..48, 32..96, 32, true).unwrap();
    assert!(!st.is_coded(0, 0) && !st.is_coded(4, 4) && !st.is_coded(16, 32));
    assert_eq!(
        (st.buffers().cur(), st.buffers().stored()),
        ((0, 2), [None; 4])
    );
    st.begin_superblock(16, false);
    st.enter_leaf(16, 32, 8, 8, false);
    assert!(st.is_coded(20, 36) && st.buffers().cur() == (1, 2));

    let (mut seq, mut en) = crate::test_support::minimal_intra_sequence_and_core();
    en.allow_intrabc = Some(true);
    en.intrabc = Some(splot_core::headers::frame::IntrabcParams {
        allow_intrabc: true,
        allow_local_intrabc: Some(true),
        allow_global_intrabc: Some(false),
        change_bvp_drl: None,
        max_bvp_drl_bits_minus_1: None,
    });
    let mut dis = en.clone();
    (dis.allow_intrabc, dis.intrabc) = (Some(false), None);
    let mut slot = TileLocalIbcSlot::default();
    assert!(slot.ensure_active().unwrap().is_none());
    slot.reset_for_tile(&seq, &en, 0..16, 0..32, 16);
    {
        let a = slot.ensure_active().unwrap().unwrap();
        a.begin_superblock(0, false);
        a.enter_leaf(0, 0, 8, 8, false);
    }
    assert!(slot.ensure_active().unwrap().unwrap().is_coded(0, 0));
    slot.reset_for_tile(&seq, &dis, 0..16, 0..32, 16);
    assert!(slot.ensure_active().unwrap().is_none());
    seq.partition.as_mut().unwrap().enable_sdp = true;
    slot.reset_for_tile(&seq, &en, 16..48, 32..96, 32);
    let a = slot.ensure_active().unwrap().unwrap();
    assert!(
        !a.is_coded(0, 0)
            && !a.is_coded(16, 32)
            && a.buffers().cur() == (0, 2)
            && a.buffers().stored() == [None; 4]
    );

    #[expect(clippy::type_complexity)]
    let cases: &[&[(usize, usize, usize, usize, bool)]] = &[
        &[(0, 0, 16, 16, false)],
        &[(0, 0, 16, 8, false), (8, 0, 16, 8, false)],
        &[(0, 0, 8, 16, false), (0, 8, 8, 16, false)],
        &[
            (0, 0, 8, 8, false),
            (0, 8, 8, 8, false),
            (8, 0, 8, 8, false),
            (8, 8, 8, 8, true),
        ],
        &[
            (0, 0, 16, 4, false),
            (4, 0, 16, 4, false),
            (8, 0, 16, 4, false),
            (12, 0, 16, 4, false),
        ],
    ];
    for bru in [false, true] {
        for &leaves in cases {
            let mut batched = TileLocalIbcState::default();
            batched.reset_for_tile(0..16, 0..48, 16, false).unwrap();
            let mut exp = batched.clone();
            batched.record_non_intrabc_sb64(0, 0, !bru);
            exp.begin_superblock(0, !bru);
            exp.enter_leaf(0, 0, 16, 16, !bru);
            batched.record_non_intrabc_sb64(0, 16, bru);
            exp.begin_superblock(0, bru);
            for &(r, c, w, h, oof) in leaves {
                if oof {
                    exp.record_out_of_frame(r, 16 + c, w, h, bru);
                } else {
                    exp.enter_leaf(r, 16 + c, w, h, bru);
                    exp.finish_large_leaf(r, 16 + c, w, h, bru);
                }
            }
            assert_eq!(
                (batched.buffers().cur(), batched.buffers().stored()),
                (exp.buffers().cur(), exp.buffers().stored())
            );
            for r in 0..16 {
                for c in 0..32 {
                    assert_eq!(batched.is_coded(r, c), exp.is_coded(r, c));
                }
            }
        }
    }
}
