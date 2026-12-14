// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use apply_ibp_dr_blend_rect as dr_blend;

#[test]
fn ibp_angular_blend_matches_avm_reference_and_scalar_oracle() {
    let rect = |lw, lh| IntraRectBlockSize::new(lw, lh).unwrap();
    let blend = |pv: u16, sv: u16, wv: u16| {
        ((u64::from(pv) * u64::from(wv) + u64::from(sv) * u64::from(128 - wv) + 64) >> 7) as u16
    };
    assert!(
        [39u16, 45, 67, 84, 186, 203, 231]
            .into_iter()
            .all(ibp_blend_fires)
    );
    assert!(
        [0u16, 88, 90, 135, 180, 270]
            .into_iter()
            .all(|pa| !ibp_blend_fires(pa))
    );
    let (mut p45, mut p203, mut noop) = (vec![200u16; 1024], vec![80u16; 256], vec![123u16; 256]);
    dr_blend(rect(5, 5), 45, &mut p45, &vec![50u16; 1024]).unwrap();
    dr_blend(rect(4, 4), 203, &mut p203, &vec![240u16; 256]).unwrap();
    dr_blend(rect(4, 4), 88, &mut noop, &vec![45u16; 256]).unwrap();
    assert_eq!((p45[0], p45[101], p203[35]), (125, 140, 134));
    assert!(noop.iter().all(|&v| v == 123));
    assert!(dr_blend(rect(4, 4), 45, &mut vec![0u16; 255], &vec![0u16; 256]).is_err());
    for ang in (0..ZONE_3_INDEX_BASE).filter(|&pa| ibp_blend_fires(pa)) {
        let [wts, tr] = ibp_weight_table(enabled_weight_angle(ang).unwrap()).unwrap();
        assert!((0..IBP_WEIGHT_SIZE).all(|ri| {
            (0..IBP_WEIGHT_SIZE).all(|ci| wts[ri][ci] <= 128 && wts[ri][ci] == tr[ci][ri])
        }));
        for (lw, lh) in [(2, 2), (3, 4), (4, 3), (5, 4), (6, 6)] {
            let sz = rect(lw, lh);
            let (bw, bh, pat) = (
                sz.width(),
                sz.height(),
                lw.wrapping_add(lh).wrapping_add(ang as u8) % 4,
            );
            let mk = |sd: usize| -> Vec<u16> {
                (0..bw * bh)
                    .map(|i| match pat {
                        0 => 0,
                        1 => u16::MAX,
                        2 => u16::MAX * u16::from((i + sd) % 2 == 1),
                        _ => ((i * 7919 + sd) % 65536) as u16,
                    })
                    .collect()
            };
            let (pv, sv) = (mk(3), mk(11));
            let mut lanes = pv.clone();
            dr_blend(sz, ang, &mut lanes, &sv).unwrap();
            for (i, &got) in lanes.iter().enumerate() {
                let (ri, ci) = ((i / bw) >> (bh >> 5), (i % bw) >> (bw >> 5));
                assert_eq!(
                    got,
                    blend(
                        pv[i],
                        sv[i],
                        if ang < ZONE_1_MAX {
                            wts[ri][ci]
                        } else {
                            wts[ci][ri]
                        }
                    )
                );
            }
            let (mut s8, sec8): (Vec<u8>, Vec<u8>) = (
                pv.iter().map(|&v| v as u8).collect(),
                sv.iter().map(|&v| v as u8).collect(),
            );
            dr_blend(sz, ang, &mut s8, &sec8).unwrap();
            let mut l16: Vec<u16> = pv.iter().map(|&v| u16::from(v as u8)).collect();
            let sec16: Vec<u16> = sec8.iter().map(|&v| u16::from(v)).collect();
            dr_blend(sz, ang, &mut l16, &sec16).unwrap();
            assert!(l16.iter().map(|&v| v as u8).eq(s8));
        }
    }
}
