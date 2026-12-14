// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::super::cdf::EobPtSize;
use super::super::{TX_GEOMETRY, coeff_is_low_frequency};
use super::*;
use splot_recon::coefficient_scan_slice;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn geom(w: usize, h: usize) -> &'static TxGeometry {
    TX_GEOMETRY
        .iter()
        .find(|t| usize::from(t.width) == w && usize::from(t.height) == h)
        .unwrap()
}

fn check_lf<const C: usize, const LUMA: bool>(class: TransformClass) {
    for wl in 2..=5u32 {
        for ht in [4, 8, 16, 32] {
            let wd = 1usize << wl;
            let (scan, end) = (
                coefficient_scan_slice(wd, ht, class).unwrap(),
                lf_scan_end::<C, LUMA>(wd, ht),
            );
            for (idx, &pos) in scan.iter().enumerate() {
                let pos = usize::from(pos);
                let ent = CoeffScanEntry::new(idx, pos, pos >> wl, pos % wd);
                assert_eq!(
                    coeff_is_low_frequency(ent, usize::from(!LUMA), class),
                    idx < end
                );
            }
        }
    }
}

#[test]
fn scans_low_frequency_extents_contexts_and_tx_geometry() {
    use TransformClass as TC;
    #[rustfmt::skip]
    const EXT: [(usize, usize, usize, usize); 4] = [(4, 4, 0, 16), (4, 4, 17, 16), (32, 32, 1, 1), (32, 32, 1025, 1024)];
    type GeomCase = (usize, (u8, u8, u8, u8, u8, EobPtSize));
    #[rustfmt::skip]
    const GEOMS: [GeomCase; 4] = [
        (0, (1, 1, 4, 4, 0, EobPtSize::Pt16)), (4, (16, 16, 32, 32, 4, EobPtSize::Pt1024)),
        (6, (2, 1, 8, 4, 1, EobPtSize::Pt32)), (18, (16, 4, 32, 16, 3, EobPtSize::Pt512)),
    ];
    check_lf::<0, true>(TC::TwoD);
    check_lf::<0, false>(TC::TwoD);
    check_lf::<1, true>(TC::Horizontal);
    check_lf::<1, false>(TC::Horizontal);
    check_lf::<2, true>(TC::Vertical);
    check_lf::<2, false>(TC::Vertical);

    for class in [TC::TwoD, TC::Horizontal, TC::Vertical] {
        for wd in [4, 8, 16, 32] {
            for ht in [4, 8, 16, 32] {
                let (tx, scan) = (geom(wd, ht), coefficient_scan_slice(wd, ht, class).unwrap());
                let grid = grid_scan(class, tx, scan.len()).unwrap();
                let mut ext = 0;
                for (idx, (&pos, &ent)) in scan.iter().zip(grid).enumerate() {
                    let pos = usize::from(pos);
                    ext = ext.max(pos + 1);
                    eqs! {
                        (entry_pos(ent), ent >> 22, entry_grid(ent)) => (pos, idx as u32, (pos / wd) * LEVEL_STRIDE + pos % wd);
                        scan_extent(class, tx, idx + 1) => ext;
                    }
                }
            }
        }
    }

    for (w, h, eob, exp) in EXT {
        assert_eq!(scan_extent(TC::TwoD, geom(w, h), eob), exp);
    }
    assert!(
        grid_scan(TC::TwoD, geom(4, 4), 0).is_err() && grid_scan(TC::TwoD, geom(4, 4), 17).is_err()
    );
    eqs! { grid_scan(TC::TwoD, geom(4, 4), 16).unwrap().len() => 16; }

    for w in [4, 8, 16, 32] {
        for h in [4, 8, 16, 32] {
            let scan = grid_scan(TC::TwoD, geom(w, h), w * h).unwrap();
            let lf_end = lf_scan_end::<0, true>(w, h);
            for (si, &e) in scan.iter().enumerate().skip(1) {
                let (pos, cls) = (entry_pos(e), ctx_class_of(e));
                let diag = pos / w + pos % w;
                for (mag, (&hf, &lf)) in CTX_2D[0][cls].iter().zip(&CTX_2D[1][cls]).enumerate() {
                    let half = (mag + 1) >> 1;
                    if si < lf_end {
                        let (cap, off) = LF_2D_CONTEXT_CAP_AND_OFFSET[1 + usize::from(diag >= 2)];
                        assert_eq!(usize::from(lf), half.min(cap) + off);
                    } else {
                        let b = usize::from(diag >= 6) + usize::from(diag >= 8);
                        assert_eq!(usize::from(hf), 2 * (half.min(4) + HF_2D_CONTEXT_OFFSET[b]));
                    }
                }
            }
        }
    }

    for (i, exp) in GEOMS {
        let t = TX_GEOMETRY[i];
        assert_eq!((t.w4, t.h4, t.width, t.height, t.size_ctx, t.eob_size), exp);
    }
}
