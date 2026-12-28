// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::intra_dc_math::{resolve_divisor_32, round2_u32};
use apply_ibp_dr_blend_rect as dr_blend;
use apply_ibp_dr_blend_rect_strided_with as dr_strided;
use splot_core::simd::{SimdPolicy, resolve_backend};

#[test]
fn ibp_angular_blend_matches_avm_reference_and_scalar_oracle() {
    let rect = |lw, lh| IntraRectBlockSize::new(lw, lh).unwrap();
    let blend = |pv: u16, sv: u16, wv: u16| {
        ((u64::from(pv) * u64::from(wv) + u64::from(sv) * u64::from(128 - wv) + 64) >> 7) as u16
    };
    for ang in [0u16, 90, 135, 180, 270, u16::MAX] {
        assert!(matches!(
            dr_blend(rect(4, 4), ang, &mut [123u16; 256], &[45u16; 256]),
            Err(crate::ReconError::InvalidParameter { .. })
        ));
    }
    let (mut p45, mut p203) = (vec![200u16; 1024], vec![80u16; 256]);
    dr_blend(rect(5, 5), 45, &mut p45, &vec![50u16; 1024]).unwrap();
    dr_blend(rect(4, 4), 203, &mut p203, &vec![240u16; 256]).unwrap();
    assert_eq!((p45[0], p45[101], p203[35]), (125, 140, 134));
    assert!(dr_blend(rect(4, 4), 45, &mut vec![0u16; 255], &vec![0u16; 256]).is_err());
    let be = crate::test_backend();
    assert!(dr_strided(be, rect(2, 2), 45, &mut [0u8; 16], 3, &[0u8; 16]).is_err());
    assert!(dr_strided(be, rect(2, 2), 45, &mut [0u8; 20], 6, &[0u8; 16]).is_err());
    let floor = resolve_backend(SimdPolicy::Sse2).unwrap_or(be);
    let wide = resolve_backend(SimdPolicy::Avx512).unwrap_or(be);
    let angles = (1..ZONE_1_MAX).flat_map(|a| [a, ZONE_3_INDEX_BASE - a]);
    for (ang, target) in angles.flat_map(|a| [(a, floor), (a, wide)]) {
        let angle = weight_angle(ang).unwrap();
        let [wts, tr] = ibp_weight_table(angle).unwrap();
        let dy = u32::from(DR_INTRA_DERIVATIVE[usize::from(90 - angle.max(39))]);
        for (r, row) in wts.iter().enumerate() {
            for (c, &w) in row.iter().enumerate() {
                let y = (c as u32 + 1) * dy;
                let (shift, scale) = resolve_divisor_32((r as u32 + 1) * 64 + y).unwrap();
                let want = round2_u32(y * u32::from(scale), shift - 7);
                assert_eq!((u32::from(w), tr[c][r]), (want, w));
            }
        }
        for (lw, lh) in (2..=6).flat_map(|w| (2..=6).map(move |h| (w, h))) {
            let sz = rect(lw, lh);
            let (bw, bh) = (sz.width(), sz.height());
            let st = bw + 5;
            let pat = (u16::from(lw + lh) + ang) % 5;
            let mk = |sd: usize| -> Vec<u16> {
                let mut seed = sd as u32;
                (0..bw * bh)
                    .map(|i| match pat {
                        0 => u16::MAX * u16::from(sd == 3),
                        1 => u16::MAX * u16::from(sd != 3),
                        2 => u16::MAX * u16::from((i + sd) % 2 == 1),
                        _ => {
                            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                            (seed >> if pat == 3 { 22 } else { 16 }) as u16
                        }
                    })
                    .collect()
            };
            let (pv, sv) = (mk(3), mk(112));
            let mut lanes = pv.clone();
            dr_blend(sz, ang, &mut lanes, &sv).unwrap();
            let pad = |src: &[u16], guard| {
                let mut out = vec![guard; (bh - 1) * st + bw];
                for (i, &sample) in src.iter().enumerate() {
                    out[i / bw * st + i % bw] = sample;
                }
                out
            };
            let mut strided = pad(&pv, 777);
            dr_strided(target, sz, ang, &mut strided, st, &sv).unwrap();
            let bytes = |s: &[u16]| s.iter().map(|&v| v as u8).collect::<Vec<_>>();
            let (mut s8, sec8, mut pst8) = (bytes(&pv), bytes(&sv), bytes(&pad(&pv, 99)));
            dr_blend(sz, ang, &mut s8, &sec8).unwrap();
            dr_strided(target, sz, ang, &mut pst8, st, &sec8).unwrap();
            for (i, &got) in lanes.iter().enumerate() {
                let (r, c) = (i / bw, i % bw);
                let (ri, ci) = (r >> (bh >> 5), c >> (bw >> 5));
                let (wy, wx) = if ang < ZONE_1_MAX { (ri, ci) } else { (ci, ri) };
                let w = wts[wy][wx];
                let want = blend(pv[i], sv[i], w);
                let want8 = blend(pv[i] & 255, sv[i] & 255, w) as u8;
                assert_eq!((got, strided[r * st + c]), (want, want));
                assert_eq!((s8[i], pst8[r * st + c]), (want8, want8));
            }
            for r in 0..bh - 1 {
                let tail = r * st + bw..(r + 1) * st;
                assert!(strided[tail.clone()].iter().all(|&v| v == 777));
                assert!(pst8[tail].iter().all(|&v| v == 99));
            }
        }
    }
}
