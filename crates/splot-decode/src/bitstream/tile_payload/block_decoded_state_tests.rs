// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

const SB: usize = 16;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

impl TileBlockDecodedState {
    fn flag(&self, plane: usize, x: isize, y: isize) -> bool {
        match (usize::try_from(x), usize::try_from(y)) {
            (_, Err(_)) => x < self.above_len[plane] as isize,
            (Err(_), Ok(y)) => y < self.left_len[plane],
            (Ok(x), Ok(y)) => {
                x < MAX_CELLS && y < self.plane_rows[plane] && self.rows[plane][y] >> x & 1 != 0
            }
        }
    }
    fn force(&mut self, plane: usize, x: usize, y: usize) {
        self.rows[plane][y] |= 1 << x;
    }
}
fn mk(w: usize, h: usize) -> TileBlockDecodedState {
    TileBlockDecodedState::new(3, 1, 1, SB, w, h).unwrap()
}

#[test]
fn split_bottom_left_reads_decoded_top_right_sibling() {
    let mut s = mk(16, 16);
    s.clear_superblock(0, 0);
    eqs! { s.count_top_right_avail(0, 0, 8, 8) => 0; }
    s.set_block(0, 0, 0, 8, 8);
    s.set_transform(0, 32, 0, 8, 8);
    eqs! { s.count_top_right_avail(0, 0, 8, 8) => 8; }
}
#[test]
fn geometry_clear_counts_reset_and_set_leaf() {
    use TileBlockDecodedStateError as E;
    #[rustfmt::skip]
    const FLAGS: [(usize, isize, isize, bool); 12] = [
        (0, 0, -1, true), (0, 31, -1, true), (0, 15, -1, true), (0, -1, 0, true),
        (0, -1, 15, true), (0, 0, 0, false), (0, 5, 5, false), (0, -1, -1, true),
        (1, 0, -1, true), (1, 15, -1, true), (1, -1, 0, true), (1, -1, 7, true),
    ];
    let ub = usize::BITS as usize;
    ok! {
        matches!(TileBlockDecodedState::new(0, 1, 1, SB, 16, 16), Err(E::InvalidPlanes { num_planes: 0 }));
        matches!(TileBlockDecodedState::new(4, 1, 1, SB, 16, 16), Err(E::InvalidPlanes { num_planes: 4 }));
        matches!(TileBlockDecodedState::new(3, 1, 1, 0, 16, 16), Err(E::EmptySuperblock));
        matches!(TileBlockDecodedState::new(3, 1, 1, usize::MAX, 16, 16), Err(E::Overflow));
        matches!(TileBlockDecodedState::new(3, ub, 1, SB, 16, 16), Err(E::InvalidSubsampling { axis: "horizontal", value }) if value == ub);
        matches!(TileBlockDecodedState::new(3, 1, ub, SB, 16, 16), Err(E::InvalidSubsampling { axis: "vertical", value }) if value == ub);
    }
    let mut s = mk(32, 32);
    s.clear_superblock(0, 0);
    for (p, x, y, exp) in FLAGS {
        assert_eq!(s.flag(p, x, y), exp);
    }
    s.clear_superblock(0, 16);
    ok! { s.flag(0, 15, -1); !s.flag(0, 16, -1); !s.flag(0, 31, -1); }
    s.clear_superblock(0, 0);
    s.set_block(1, 9, 12, 2, 0);
    ok! { s.flag(1, 6, 4); s.count_top_right_avail(1, 5, 5, 1) == 1; }
    let mut cap = mk(32, 20);
    cap.force(0, 5, 5);
    cap.clear_superblock(16, 0);
    ok! { cap.flag(0, -1, 3); !cap.flag(0, -1, 4); !cap.flag(0, 5, 5); }
    let mut cnt = mk(16, 16);
    cnt.clear_superblock(0, 0);
    for (x, y) in [(8, 7), (9, 7), (7, 8), (7, 9)] {
        cnt.force(0, x, y);
    }
    eqs! { cnt.count_top_right_avail(0, 0, 8, 8) => 2; cnt.count_bottom_left_avail(0, 8, 0, 8) => 2; }
    let mut wide = TileBlockDecodedState::new(1, 0, 0, 64, 192, 64).unwrap();
    wide.clear_superblock(0, 0);
    eqs! { wide.count_top_right_avail(0, 0, 0, 64) => 64; wide.count_top_right_avail(0, 32, 0, 32) => 32; }
    wide.set_block(0, 0, 0, 64, 1);
    ok! { wide.flag(0, 0, 0); wide.flag(0, 63, 0); !wide.flag(0, 64, 0); }
    eqs! { wide.count_top_right_avail(0, 0, 1, 60) => 4; wide.count_top_right_avail(0, 32, 1, 32) => 0; }
    wide.set_block(0, 1, 0, 64, 63);
    eqs! { wide.count_bottom_left_avail(0, 1, 0, 32) => 32; wide.count_bottom_left_avail(0, 1, 32, 32) => 0; }
    let mut corner = mk(64, 64);
    corner.clear_superblock(0, 0);
    ok! { !corner.flag(0, -1, SB as isize); corner.flag(0, -1, SB as isize - 1); }
    let mut pre = TileBlockDecodedState::new(3, 1, 1, 32, 64, 64).unwrap();
    let mut cmt = pre.clone();
    for i in 0..4 {
        let sz = if i % 2 == 0 { 16 } else { 32 };
        cmt.clear_superblock(0, 0);
        cmt.force(0, 0, 0);
        pre.reset(3, 1, 1, sz, 48, 48).unwrap();
        cmt.clone_from(&pre);
        ok! { cmt == TileBlockDecodedState::new(3, 1, 1, sz, 48, 48).unwrap(); !cmt.flag(0, 0, 0); }
    }
    for (sx, sy) in [(1, 1), (1, 0), (0, 0)] {
        for planes in [0..3, 0..1, 1..3] {
            for (r, c, w4, h4) in [(0, 0, 1, 1), (3, 5, 1, 2), (4, 8, 8, 4), (0, 12, 4, 16)] {
                let mut leaf = TileBlockDecodedState::new(3, sx, sy, SB, 64, 64).unwrap();
                let mut blks = leaf.clone();
                let mut transforms = leaf.clone();
                leaf.set_leaf(planes.clone(), r, c, w4, h4);
                for p in planes.clone() {
                    let (psx, psy) = blks.subsampling(p);
                    let (width, height) = ((w4 >> psx).max(1), (h4 >> psy).max(1));
                    blks.set_block(p, r, c, width, height);
                    let plane_x = ((SB + c) * 4) >> psx;
                    let plane_y = ((SB + r) * 4) >> psy;
                    transforms.set_transform(p, plane_x as u32, plane_y as u32, width, height);
                }
                assert_eq!(leaf, blks);
                assert_eq!(transforms, blks);
            }
        }
    }
}
