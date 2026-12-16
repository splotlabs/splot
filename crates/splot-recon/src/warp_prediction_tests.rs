// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use ext_warp_predict_block_with as ext_blk;
use warp_predict_block_into_with as warp_blk;

fn wp(block_x: i32, block_y: i32, rw: i32, rh: i32, bd: BitDepth) -> WarpPredictBlockParams {
    WarpPredictBlockParams {
        warp_params: IDENTITY_WARP_PARAMS,
        block_x,
        block_y,
        subsampling_x: 0,
        subsampling_y: 0,
        reference_scale_x: 1 << REF_SCALE_SHIFT,
        reference_scale_y: 1 << REF_SCALE_SHIFT,
        first_x: 0,
        first_y: 0,
        last_x: rw - 1,
        last_y: rh - 1,
        bit_depth: bd,
    }
}

fn fill_plane(len: usize, max: u16, kind: usize, seed: &mut u32) -> Vec<u16> {
    (0..len)
        .map(|i| match kind {
            0 => 0,
            1 => max,
            2 => max * u16::from(i & 1 == 1),
            _ => {
                *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((*seed >> 16) % (u32::from(max) + 1)) as u16
            }
        })
        .collect()
}

fn plane_from<T: crate::ReconSample>(rw: usize, rh: usize, data: Vec<T>) -> crate::Plane<T> {
    let sz = crate::PlaneSize::new(rw, rh).unwrap();
    let rc = crate::PlaneRect::new(0, 0, rw, rh).unwrap();
    crate::Plane::from_vec(sz, rw, rc, data).unwrap()
}

#[test]
fn warp_sections_clipped_blocks_and_models_match_oracle() {
    #[cfg(target_arch = "aarch64")]
    for cap in [0, 1] {
        crate::subpel_mc::dot::with_family_cap(cap, sections_match_oracle);
    }
    #[cfg(not(target_arch = "aarch64"))]
    sections_match_oracle();
}

fn sections_match_oracle() {
    let (be, mut seed, rw, rh) = (crate::test_backend(), 0x1234_5678u32, 40usize, 36usize);
    assert!(WARPED_FILTERS.len() == 449 && warped_filter_row(0).len() == WARP_FILTER_TAPS);
    assert!(
        warp_shear_is_valid(IDENTITY_WARP_PARAMS)
            && !warp_shear_is_valid([0, 0, 1 << 16, 1 << 16, 0, 1 << 16])
    );
    let models = [
        IDENTITY_WARP_PARAMS,
        [1 << 15, -(1 << 15), 1 << 16, 0, 0, 1 << 16],
        [
            17_000,
            -13_000,
            (1 << 16) + 1536,
            -1024,
            1024,
            (1 << 16) - 1280,
        ],
    ];
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let max = bd.max_sample();
        for kind in 0..4 {
            let s16 = fill_plane(rw * rh, max, kind, &mut seed);
            let p8 = (bd == BitDepth::Eight)
                .then(|| plane_from(rw, rh, s16.iter().map(|&v| v as u8).collect()));
            let p16 = plane_from(rw, rh, s16);
            let v16 = p16.as_plane_ref();
            for (mi, &model) in models.iter().enumerate() {
                let sh = setup_shear(model).unwrap();
                let shear = [sh.alpha, sh.beta, sh.gamma, sh.delta];
                for (bx, by) in [(0, 0), (8, 8), (32, 28)] {
                    let mut prm = wp(bx, by, rw as i32, rh as i32, bd);
                    prm.warp_params = model;
                    let cmp = mi % 2 == 1;
                    let r1 = if cmp {
                        INTER_ROUND1_COMPOUND
                    } else {
                        INTER_ROUND1_NON_COMPOUND
                    };
                    let want = oracle::section_with_shear(&v16, &prm, r1, shear);
                    let mut got = [0; 64];
                    warp_blk(be, &v16, &prm, cmp, &mut got).unwrap();
                    assert_eq!(got, want);
                    if let Some(p8) = &p8 {
                        warp_blk(be, &p8.as_plane_ref(), &prm, cmp, &mut got).unwrap();
                        assert_eq!(got, want);
                    }
                }
                let mut prm = wp(4, 4, rw as i32, rh as i32, bd);
                prm.warp_params = model;
                let prep = PreparedWarpPrediction::new(&prm).unwrap();
                for (bw, bh) in [(8usize, 8usize), (16, 16), (24, 12), (12, 10)] {
                    let (st, mut out) = (bw + 3, vec![0u16; (bw + 3) * bh]);
                    prep.predict_clipped_into_with(be, &v16, [4, 4, bw, bh], &mut out, st)
                        .unwrap();
                    for sy in (0..bh).step_by(8) {
                        for sx in (0..bw).step_by(8) {
                            let mut sp = prm;
                            (sp.block_x, sp.block_y) = ((4 + sx) as i32, (4 + sy) as i32);
                            let want = oracle::section_with_shear(
                                &v16,
                                &sp,
                                INTER_ROUND1_NON_COMPOUND,
                                shear,
                            );
                            for row in 0..(bh - sy).min(8) {
                                for col in 0..(bw - sx).min(8) {
                                    assert_eq!(
                                        out[(sy + row) * st + sx + col],
                                        want[row * 8 + col].clamp(0, i32::from(max)) as u16
                                    );
                                }
                            }
                        }
                    }
                    if let Some(p8) = &p8 {
                        let mut o8 = vec![0u8; st * bh];
                        prep.predict_clipped_into_with(
                            be,
                            &p8.as_plane_ref(),
                            [4, 4, bw, bh],
                            &mut o8,
                            st,
                        )
                        .unwrap();
                        for row in 0..bh {
                            assert!(
                                o8[row * st..][..bw]
                                    .iter()
                                    .map(|&v| u16::from(v))
                                    .eq(out[row * st..][..bw].iter().copied())
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn ext_warp_and_validation_match_oracle() {
    let (be, mut seed, rw, rh) = (crate::test_backend(), 0x55aa_99ccu32, 32usize, 32usize);
    let bnd = |_, _| [0, 0, rw as i32 - 1, rh as i32 - 1];
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        for kind in 0..4 {
            let s16 = fill_plane(rw * rh, bd.max_sample(), kind, &mut seed);
            let s8: Vec<u8> = s16.iter().map(|&v| v as u8).collect();
            let p16 = plane_from(rw, rh, s16);
            let (v16, v8) = (
                p16.as_plane_ref(),
                crate::PlaneSlice::from_contiguous(&s8, rw, rh).unwrap(),
            );
            for (sx, sy) in [
                (1 << REF_SCALE_SHIFT, 1 << REF_SCALE_SHIFT),
                (1 << (REF_SCALE_SHIFT - 1), 3 << (REF_SCALE_SHIFT - 1)),
                (2 << REF_SCALE_SHIFT, 1 << REF_SCALE_SHIFT),
            ] {
                let mut prm = wp(8, 8, rw as i32, rh as i32, bd);
                prm.warp_params = [12_345, -23_456, (1 << 16) + 900, -700, 500, (1 << 16) - 800];
                (prm.reference_scale_x, prm.reference_scale_y) = (sx, sy);
                for cmp in [false, true] {
                    let sh = if cmp {
                        INTER_ROUND1_COMPOUND
                    } else {
                        INTER_ROUND1_NON_COMPOUND
                    };
                    assert_eq!(
                        ext_warp_predict_unit_with(be, &v16, &prm, 1, 1, cmp).unwrap(),
                        oracle::extended(&v16, &prm, 1, 1, sh)
                    );
                }
                for [bw, bh] in [[8usize, 4], [4, 8]] {
                    let st = bw + 3;
                    let (mut g16, mut w16, mut gc, mut wc) = (
                        vec![0x5au16; bh * st],
                        vec![0x5au16; bh * st],
                        vec![0i32; bw * bh],
                        vec![0i32; bw * bh],
                    );
                    for i4 in 0..bh / 4 {
                        for j4 in 0..bw / 4 {
                            let nc =
                                oracle::extended(&v16, &prm, i4, j4, INTER_ROUND1_NON_COMPOUND);
                            let cp = oracle::extended(&v16, &prm, i4, j4, INTER_ROUND1_COMPOUND);
                            for idx in 0..16 {
                                w16[(i4 * 4 + idx / 4) * st + j4 * 4 + idx % 4] =
                                    nc[idx].clamp(0, i32::from(bd.max_sample())) as u16;
                                wc[(i4 * 4 + idx / 4) * bw + j4 * 4 + idx % 4] = cp[idx];
                            }
                        }
                    }
                    ext_blk(
                        be,
                        &v16,
                        &prm,
                        [bw, bh],
                        bnd,
                        ExtWarpOutput::Clipped {
                            output: &mut g16,
                            stride: st,
                        },
                    )
                    .unwrap();
                    ext_blk(
                        be,
                        &v16,
                        &prm,
                        [bw, bh],
                        bnd,
                        ExtWarpOutput::Compound(&mut gc),
                    )
                    .unwrap();
                    assert_eq!((&g16, &gc), (&w16, &wc));
                    if bd == BitDepth::Eight {
                        let mut g8 = vec![0x5au8; bh * st];
                        ext_blk(
                            be,
                            &v8,
                            &prm,
                            [bw, bh],
                            bnd,
                            ExtWarpOutput::Clipped {
                                output: &mut g8,
                                stride: st,
                            },
                        )
                        .unwrap();
                        assert!(g8.iter().map(|&v| u16::from(v)).eq(w16));
                    }
                }
            }
        }
    }
    let base = wp(0, 0, 16, 16, BitDepth::Eight);
    for edit in [
        (|p: &mut WarpPredictBlockParams| p.subsampling_x = 2) as fn(&mut WarpPredictBlockParams),
        |p| p.reference_scale_x = 0,
        |p| (p.first_x, p.last_x) = (10, 5),
    ] {
        let mut bad = base;
        edit(&mut bad);
        assert!(PreparedWarpPrediction::new(&bad).is_err());
    }
    let mut bs = base;
    bs.warp_params[2] = 0;
    assert!(
        PreparedWarpPrediction::with_valid_shear(&bs)
            .unwrap()
            .is_none()
    );
    let prep = PreparedWarpPrediction::new(&base).unwrap();
    let p16 = plane_from(16, 16, vec![0u8; 256]);
    let mut o8 = [0u8; 64];
    assert!(
        prep.predict_clipped_into_with(be, &p16.as_plane_ref(), [0, 0, 8, 8], &mut o8, 4)
            .is_err()
    );
    assert!(
        prep.predict_clipped_into_with(be, &p16.as_plane_ref(), [0, 0, 8, 8], &mut o8[..63], 8)
            .is_err()
    );
    let buf: Vec<u8> = (0..768).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let part = crate::PlaneSlice::from_published_strided(&buf, 24, 24, 32, 16).unwrap();
    let pp = wp(8, 8, 24, 32, BitDepth::Eight);
    let mut pp15 = pp;
    pp15.last_y = 15;
    let (mut got, mut want) = ([0i32; 64], [0i32; 64]);
    warp_blk(be, &part, &pp, false, &mut got).unwrap();
    warp_blk(be, &part, &pp15, false, &mut want).unwrap();
    assert_eq!(got, want);
    for (out, last_y) in [(&mut got, 31), (&mut want, 15)] {
        let held = |_, _| [0, 0, 23, last_y];
        ext_blk(be, &part, &pp, [8, 8], held, ExtWarpOutput::Compound(out)).unwrap();
    }
    assert_eq!(got, want);
    let mut cl = [0u8; 32];
    assert!(
        ext_blk(
            be,
            &part,
            &pp,
            [6, 4],
            bnd,
            ExtWarpOutput::Compound(&mut [0; 24])
        )
        .is_err()
    );
    let bad_bnd = |_, _| [8, 0, 7, 15];
    assert!(
        ext_blk(
            be,
            &part,
            &pp,
            [4, 4],
            bad_bnd,
            ExtWarpOutput::Clipped {
                output: &mut cl,
                stride: 4
            }
        )
        .is_err()
    );
    assert!(
        ext_blk(
            be,
            &part,
            &pp,
            [8, 4],
            bnd,
            ExtWarpOutput::Clipped {
                output: &mut cl,
                stride: 4
            }
        )
        .is_err()
    );
    assert!(
        ext_blk(
            be,
            &part,
            &pp,
            [4, 4],
            bnd,
            ExtWarpOutput::Clipped {
                output: &mut cl[..16],
                stride: usize::MAX
            }
        )
        .is_err()
    );
}
