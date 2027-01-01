// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::oracle::reference_sample;
use super::super::tests::{checked_alias, selected_route};
use super::*;

fn noise(len: usize, mut seed: u32, value: impl Fn(u32) -> u16) -> Vec<u16> {
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            value(seed)
        })
        .collect()
}

fn window_bounds(window: impl Iterator<Item = u16>) -> [u16; 2] {
    window.fold([u16::MAX, 0], |[lo, hi], sample| {
        [lo.min(sample), hi.max(sample)]
    })
}

fn reference_block(
    plane: &[u16],
    stride: usize,
    (ox, oy): (usize, usize),
    (width, height): (usize, usize),
    filter: &CdefBlockFilter,
) -> Vec<u16> {
    (0..height)
        .flat_map(|row| {
            (0..width).map(move |col| {
                reference_sample(filter, |dy, dx| CdefTap {
                    value: i32::from(
                        plane[(oy + row).wrapping_add_signed(dy) * stride
                            + (ox + col).wrapping_add_signed(dx)],
                    ),
                    available: true,
                }) as u16
            })
        })
        .collect()
}

type SegmentOutput<T> = ([T; 40 * 8], [T; 20 * 4], [T; 20 * 4]);

fn reference_segment(
    [luma, u_plane, v_plane]: [&[u16]; 3],
    strengths: &CdefStrengths,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
) -> SegmentOutput<u16> {
    let mut want = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
    let write = |out: &mut [u16], os: usize, width: usize, src: &[u16]| {
        for (row, line) in src.chunks(width).enumerate() {
            out[row * os..row * os + width].copy_from_slice(line); // splot-copy-ok: stage test segment
        }
    };
    for (bi, flags) in blocks.into_iter().enumerate() {
        let inp = core::array::from_fn(|row| {
            core::array::from_fn(|col| {
                i32::from(luma[(3 + row) * 48 + 4 + 8 * bi + col] >> strengths.coeff_shift) - 128
            })
        });
        let (dir, var) = if strengths.y_pri == 0 && strengths.uv_pri == 0 {
            (0, 0)
        } else {
            cdef_direction(&inp)
        };
        let [yf, uvf] = strengths.filters(dir, var);
        if flags.luma && (yf.pri_str != 0 || yf.sec_str != 0) {
            write(
                &mut want.0[8 * bi..],
                40,
                8,
                &reference_block(luma, 48, (4 + 8 * bi, 3), (8, 8), &yf),
            );
        }
        if flags.chroma && (strengths.uv_pri != 0 || strengths.uv_sec != 0) {
            for (plane, out) in [(u_plane, &mut want.1), (v_plane, &mut want.2)] {
                write(
                    &mut out[4 * bi..],
                    20,
                    4,
                    &reference_block(plane, 24, (3 + 4 * bi, 3), (4, 4), &uvf),
                );
            }
        }
    }
    want
}

#[test]
fn gather_segment_u8_quad_and_rejections_match_oracle() {
    let backend = crate::test_backend();
    let (width, stride) = (44, 48);
    let samples = noise(stride * 14, 0x2468_ace1, |val| (val >> 22) as u16);
    let (mut luma, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
    assert!(luma.gather_with(backend, &samples, width, stride, (4, 3)));
    for blk in 0..CDEF_SEGMENT_BLOCKS {
        let win =
            (1..13).flat_map(|row| samples[row * stride + 2 + 8 * blk..][..12].iter().copied());
        assert_eq!(luma.range(blk), Some(window_bounds(win)));
    }
    let u_plane = noise(240, 0x1357_9bdf, |val| 300 + ((val >> 13) % 40) as u16);
    let v_plane: Vec<u16> = (0..240)
        .map(|idx| 300 + ((idx % 24) * (idx % 24)) as u16)
        .collect();
    assert!(pair.gather_with(backend, [&u_plane, &v_plane], 24, 24, (3, 3)));
    for blk in 0..CDEF_SEGMENT_BLOCKS {
        let span = |plane: &[u16]| {
            let [lo, hi] = window_bounds(
                (1..9).flat_map(|row| plane[row * 24 + 1 + 4 * blk..][..8].iter().copied()),
            );
            hi - lo
        };
        assert_eq!(pair.range(blk), Some(span(&u_plane).max(span(&v_plane))));
    }
    for (lw, orig, len) in [
        (width, (1, 3), 672),
        (width, (4, 1), 672),
        (width, (11, 3), 672),
        (width, (4, 3), 405),
        (usize::MAX, (usize::MAX, 3), 672),
    ] {
        assert!(!luma.gather_with(backend, &samples[..len], lw, stride, orig));
        assert_eq!(luma.range(3), Some([0, u16::MAX]));
        assert!(!pair.gather_with(backend, [&samples, &samples[..len]], 24, stride, orig));
        assert_eq!(pair.range(3), Some(u16::MAX));
    }
    assert!(!luma.gather_with(backend, &samples, width, width - 1, (4, 3)));
    assert!(!pair.gather_with(backend, [&samples, &samples], 24, 23, (3, 3)));
    assert!(luma.block(4).is_none() && pair.block(usize::MAX).is_none());
    let unit = CdefUnitFilters::new(&CdefStrengths {
        y_pri: 4,
        y_sec: 2,
        uv_pri: 3,
        uv_sec: 1,
        damping: 4,
        coeff_shift: 2,
        uv_dir: CDEF_UV_DIR[1][1],
    });
    let mut short = [u16::MAX; 63];
    assert!(!cdef_filter_segment_with(
        backend,
        &luma,
        &unit,
        [CdefSegmentBlock {
            luma: true,
            chroma: false
        }; 4],
        [true; 3],
        ((&mut short, 32), None),
    ));
    assert!(short.iter().all(|&val| val == u16::MAX));
    for (pri_str, sec_str, damping) in [(-2, 0, 0), (4, 2, 3), (16, 4, 6), (64, 16, 9), (10, -1, 5)]
    {
        let flt = CdefBlockFilter {
            pri_str,
            sec_str,
            damping,
            dir: 0,
            coeff_shift: 0,
        };
        let plan = CdefFilterPlan::new(flt);
        for range in [0, 1, 8, 32, 127, 255, 1023, 65_535] {
            assert_eq!(plan.mode(range), cdef_window_mode(&flt, range));
        }
    }

    #[cfg(target_arch = "x86_64")]
    let avx512 = crate::wide_kernels::test_support::avx512_backend();
    let sets = [
        (4, 2, 3, 1, 4),
        (15, 4, 15, 4, 6),
        (0, 1, 7, 0, 5),
        (9, 2, 0, 1, 6),
    ];
    let masks = [
        [(true, true); 4],
        [(true, false), (false, true), (false, false), (true, true)],
    ];
    for (ci, (shift, kind)) in [
        (0u32, 0u8),
        (0, 1),
        (0, 2),
        (0, 3),
        (0, 4),
        (2, 0),
        (2, 1),
        (2, 2),
        (2, 3),
        (2, 4),
    ]
    .into_iter()
    .enumerate()
    {
        let max_v = (256u16 << shift) - 1;
        let mk = |rows: usize, ps: usize, seed: u32| -> Vec<u16> {
            match kind {
                0 => vec![0u16; rows * ps],
                1 => vec![max_v; rows * ps],
                2 => (0..rows * ps)
                    .map(|idx| {
                        if ((idx % ps) + (idx / ps)) & 1 == 0 {
                            0
                        } else {
                            max_v
                        }
                    })
                    .collect(),
                3 => noise(rows * ps, seed, |val| ((val >> 8) % 41) as u16 + max_v / 2),
                _ => noise(rows * ps, seed, |val| (val >> (24 - shift)) as u16),
            }
        };
        let mut ly = mk(14, stride, 0x1234 + ci as u32);
        let flat = ly[stride + 26];
        for row in 1..13 {
            ly[row * stride + 26..row * stride + 38].fill(flat);
        }
        let (lu, lv) = (
            mk(10, 24, 0x5678 + ci as u32),
            mk(10, 24, 0x9abc + ci as u32),
        );
        let [l8, u8_s, v8_s] =
            [&ly, &lu, &lv].map(|plane| plane.iter().map(|&val| val as u8).collect::<Vec<_>>());
        for (y_pri, y_sec, uv_pri, uv_sec, damping) in sets {
            let st = CdefStrengths {
                y_pri,
                y_sec,
                uv_pri,
                uv_sec,
                damping,
                coeff_shift: shift,
                uv_dir: CDEF_UV_DIR[1][1],
            };
            let uf = CdefUnitFilters::new(&st);
            for mask in masks {
                let blocks = mask.map(|(luma_on, chroma_on)| CdefSegmentBlock {
                    luma: luma_on,
                    chroma: chroma_on,
                });
                let want = reference_segment([&ly, &lu, &lv], &st, blocks);
                let (mut oy, mut ou, mut ov) = ([7u16; 320], [7u16; 80], [7u16; 80]);
                assert!(luma.gather_with(backend, &ly, width, stride, (4, 3)));
                assert!(pair.gather_with(backend, [&lu, &lv], 22, 24, (3, 3)));
                assert!(cdef_filter_segment_with(
                    backend,
                    &luma,
                    &uf,
                    blocks,
                    [true; 3],
                    ((&mut oy, 40), Some((&pair, [(&mut ou, 20), (&mut ov, 20)]))),
                ));
                assert_eq!((oy, ou, ov), want);
                #[cfg(target_arch = "x86_64")]
                if let Some(avx512) = avx512 {
                    let (mut oy_v4, mut ou_v4, mut ov_v4) = ([7u16; 320], [7u16; 80], [7u16; 80]);
                    assert!(cdef_filter_segment_with(
                        avx512,
                        &luma,
                        &uf,
                        blocks,
                        [true; 3],
                        (
                            (&mut oy_v4, 40),
                            Some((&pair, [(&mut ou_v4, 20), (&mut ov_v4, 20)]))
                        ),
                    ));
                    assert_eq!((oy_v4, ou_v4, ov_v4), want);
                }
                if shift == 0 {
                    let (mut oy8, mut ou8, mut ov8) = ([7u8; 320], [7u8; 80], [7u8; 80]);
                    assert!(luma.gather_bytes_with(backend, &l8, width, stride, (4, 3)));
                    assert!(pair.gather_bytes_with(backend, [&u8_s, &v8_s], 22, 24, (3, 3)));
                    assert!(cdef_filter_segment_with(
                        backend,
                        &luma,
                        &uf,
                        blocks,
                        [true; 3],
                        (
                            (&mut oy8, 40),
                            Some((&pair, [(&mut ou8, 20), (&mut ov8, 20)]))
                        ),
                    ));
                    assert!(oy8.iter().map(|&val| u16::from(val)).eq(want.0));
                    assert!(ou8.iter().map(|&val| u16::from(val)).eq(want.1));
                    assert!(ov8.iter().map(|&val| u16::from(val)).eq(want.2));
                    #[cfg(target_arch = "x86_64")]
                    if let Some(avx512) = avx512 {
                        let (mut oy8_v4, mut ou8_v4, mut ov8_v4) =
                            ([7u8; 320], [7u8; 80], [7u8; 80]);
                        assert!(cdef_filter_segment_with(
                            avx512,
                            &luma,
                            &uf,
                            blocks,
                            [true; 3],
                            (
                                (&mut oy8_v4, 40),
                                Some((&pair, [(&mut ou8_v4, 20), (&mut ov8_v4, 20)]))
                            ),
                        ));
                        assert!(oy8_v4.iter().map(|&val| u16::from(val)).eq(want.0));
                        assert!(ou8_v4.iter().map(|&val| u16::from(val)).eq(want.1));
                        assert!(ov8_v4.iter().map(|&val| u16::from(val)).eq(want.2));
                    }
                }
            }
        }
        assert!(luma.gather_with(backend, &ly, width, stride, (4, 3)));
        let [base, hi] = luma.range(0).unwrap();
        if hi - base <= 255 {
            const STRIDE: usize = CDEF_SEGMENT_STRIDE;
            const SPAN: usize = 7 * STRIDE + 8;
            const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
            let flt = CdefBlockFilter {
                pri_str: 12,
                sec_str: 8,
                damping: 5,
                dir: 4,
                coeff_shift: shift,
            };
            let plan = CdefFilterPlan::new(flt);
            let mut wide = [0u16; 64];
            fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
                if hi - base <= 127 {
                    let _ = cdef_by_families!(flt, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_SIGNED>(simd, Ordered, (luma.block(0).unwrap(), &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                } else {
                    let _ = cdef_by_families!(flt, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_REBASED>(simd, Ordered, (luma.block(0).unwrap(), &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                }
            });
            assert_eq!(
                wide[..],
                reference_block(&ly, stride, (4, 3), (8, 8), &flt)[..]
            );
            #[cfg(target_arch = "x86_64")]
            if let Some(v4) = avx512.and_then(SimdBackend::avx512_v4) {
                let mut v4_out = [0u16; 64];
                assert!(crate::avx512_v4::cdef_luma_u16(
                    v4,
                    luma.block(0).unwrap(),
                    [base, hi],
                    &plan,
                    (&mut v4_out, 8),
                ));
                assert_eq!(v4_out, wide);
            }
        }
    }
}

fn filters<T: crate::ReconSample>(
    segment: &CdefLumaSegment,
    pair: &CdefPairSegment,
    unit: &CdefUnitFilters,
) -> bool {
    let mut out = ([T::default(); 320], [T::default(); 80], [T::default(); 80]);
    cdef_filter_segment_with(
        crate::test_backend(),
        segment,
        unit,
        [CdefSegmentBlock {
            luma: true,
            chroma: true,
        }; CDEF_SEGMENT_BLOCKS],
        [true; 3],
        (
            (&mut out.0, 40),
            Some((pair, [(&mut out.1, 20), (&mut out.2, 20)])),
        ),
    )
}

#[test]
fn segment_filter_requires_its_sample_size_and_holds_every_signalled_strength() {
    let backend = crate::test_backend();
    let unit = |(y_pri, y_sec), (uv_pri, uv_sec), damping| {
        CdefUnitFilters::new(&CdefStrengths {
            y_pri,
            y_sec,
            uv_pri,
            uv_sec,
            damping,
            coeff_shift: 0,
            uv_dir: CDEF_UV_DIR[1][1],
        })
    };
    for damping in 3..=6 {
        for luma in (0..16).flat_map(|pri| [0, 1, 2, 4].map(|sec| (pri, sec))) {
            let unit = unit(luma, luma, damping);
            assert!(unit.luma.iter().chain([&unit.chroma]).all(|p| p.wide8));
        }
    }

    let words = noise(48 * 14, 0x2468_ace1, |val| (val >> 24) as u16);
    let bytes: Vec<u8> = words.iter().map(|&val| val as u8).collect();
    for size in 0..3 {
        let (mut luma, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
        assert!(match size {
            1 =>
                luma.gather_bytes_with(backend, &bytes, 44, 48, (4, 3))
                    && pair.gather_bytes_with(backend, [&bytes, &bytes], 22, 24, (3, 3)),
            2 =>
                luma.gather_with(backend, &words, 44, 48, (4, 3))
                    && pair.gather_with(backend, [&words, &words], 22, 24, (3, 3)),
            _ =>
                !luma.gather_with(backend, &[], 44, 48, (4, 3))
                    && !pair.gather_with(backend, [&[], &[]], 22, 24, (3, 3)),
        });
        for (y_sec, uv_sec, held) in [(2, 0, true), (0, 1, true), (20, 0, false), (0, 20, false)] {
            let unit = unit((0, y_sec), (0, uv_sec), 4);
            let (unread_luma, unread_pair) = Default::default();
            let luma = if y_sec == 0 { &unread_luma } else { &luma };
            let pair = if uv_sec == 0 { &unread_pair } else { &pair };
            assert_eq!(filters::<u8>(luma, pair, &unit), size == 1 && held);
            assert_eq!(filters::<u16>(luma, pair, &unit), size == 2);
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_cdef_pair() {
    time_cdef_pair::<u8>(8);
    time_cdef_pair::<u16>(10);
}

fn time_cdef_pair<T: crate::ReconSample>(depth: u8) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    const STRIDE: usize = 7;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let (backend, shift) = (resolved.without_avx512(), u32::from(depth - 8));
    let isa = backend.kind().as_str();
    let [u_p, v_p] = [31, 71].map(|seed| noise(64, seed, |val| (val >> (32 - depth)) as u16));
    let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|idx| {
        [u_p.as_slice(), v_p.as_slice()][idx & 1]
            .get(idx / 2)
            .copied()
            .unwrap_or(0)
    });
    let flt = CdefBlockFilter {
        pri_str: 6 << shift,
        sec_str: 2 << shift,
        damping: 4 + shift as i32,
        dir: 3,
        coeff_shift: shift,
    };
    let [u_ref, v_ref] = [u_p, v_p].map(|plane| reference_block(&plane, 8, (2, 2), (4, 4), &flt));
    let interleaved: [u16; CDEF_PAIR_OUTPUT] =
        core::array::from_fn(|idx| [&u_ref, &v_ref][idx & 1][idx / 2]);
    let base = Fixture {
        workload_id: "",
        descriptor: "",
        input_fingerprint: 0,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "",
        source: KernelSource::generic(isa),
        production_dispatch: false,
    };
    let label = format!("recon/cdef_chroma_pair/4x4/{depth}bit");
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":16,"width":4,"height":4,"source_stride":16,"primary":6,"secondary":2,"direction":3,"damping":{},"pixels_per_call":32}}"#,
        flt.damping
    );
    splot_core::with_simd!(backend, simd => checked_case(
        &label,
        &Fixture { workload_id: &label, descriptor: &desc, input_fingerprint: fingerprint(pad.iter().flat_map(|&val| val.to_le_bytes())), implementation: &format!("cdef.chroma-pair.{isa}"), ..base },
        &mut [u16::MAX; CDEF_PAIR_OUTPUT],
        |out| cdef_filter_block_chroma_pair_rows(simd, &pad, 4, &flt, out),
        |out, wrote| { assert!(wrote); assert_eq!(*out, interleaved); },
    ));
    let label = format!("recon/cdef_publish_pair/4x4/{depth}bit");
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"width":4,"height":4,"source_stride":8,"output_stride":{STRIDE},"guard":7,"pixels_per_call":32}}"#,
        8 * size_of::<T>()
    );
    let guard = T::try_from_u16(7).unwrap();
    splot_core::with_simd!(backend, simd => checked_case(
        &label,
        &Fixture { workload_id: &label, descriptor: &desc, input_fingerprint: fingerprint(interleaved.iter().flat_map(|&val| val.to_le_bytes())), implementation: &format!("cdef.publish-pair.{isa}"), ..base },
        &mut [[guard; STRIDE * 4]; 2],
        |[u_out, v_out]| publish_pair(simd, &interleaved, [(u_out, STRIDE), (v_out, STRIDE)]),
        |out, wrote| {
            assert_eq!(wrote, Some(()));
            for (plane, want) in out.iter().zip([u_ref.as_slice(), v_ref.as_slice()]) {
                assert!(plane.iter().enumerate().all(|(idx, &got)| {
                    got.to_u16() == if idx % STRIDE < 4 { want[idx / STRIDE * 4 + idx % STRIDE] } else { 7 }
                }));
            }
        },
    ));
}

macro_rules! time_segment_routes {
    ($backend:ident, $register:ident) => {{
        use crate::kernel_timing::KernelSource;
        let isa = $backend.kind().as_str();
        splot_core::with_simd!($backend, simd => $register!(simd, Ordered, Reduced, "generic", isa, KernelSource::generic(isa)));
        #[cfg(target_arch = "x86_64")]
        if let Some(token) = $backend.avx2_token() {
            splot_core::in_scope!(token, $register!(token, InLane(None), MinPos, "native", "avx2", KernelSource::NativeSimd("avx2")));
        }
    }};
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_cdef_segment() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    time_cdef_segment::<u8, true>(policy, resolved, 8, 255);
    for spread in [127, 255, 1023] {
        time_cdef_segment::<u16, false>(policy, resolved, 10, spread);
    }
}

fn time_cdef_segment<T: crate::ReconSample, const PACKED: bool>(
    policy: splot_core::simd::SimdPolicy,
    resolved: splot_core::simd::SimdBackend,
    depth: u8,
    spread: u16,
) {
    use crate::kernel_timing::{Fixture, fingerprint};
    let backend = resolved.without_avx512();
    let base = ((1u16 << depth) - 1 - spread) / 2;
    let words = [0x1234, 0x5678, 0x9abc].map(|seed| {
        noise(48 * 14, seed, |val| {
            base + (val % (u32::from(spread) + 1)) as u16
        })
    });
    let [yp, up, vp] = words.each_ref().map(|plane| {
        plane
            .iter()
            .map(|&val| T::try_from_u16(val).unwrap())
            .collect::<Vec<_>>()
    });
    let (mut segment, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
    let word = |plane| T::u16_slice(plane).unwrap();
    if PACKED {
        assert!(segment.gather_bytes_with(backend, T::u8_slice(&yp).unwrap(), 44, 48, (4, 3)));
        assert!(pair.gather_bytes_with(
            backend,
            [T::u8_slice(&up).unwrap(), T::u8_slice(&vp).unwrap()],
            22,
            24,
            (3, 3)
        ));
    } else {
        assert!(segment.gather_with(backend, word(&yp), 44, 48, (4, 3)));
        assert!(pair.gather_with(backend, [word(&up), word(&vp)], 22, 24, (3, 3)));
    }
    let st = CdefStrengths {
        y_pri: 6,
        y_sec: 2,
        uv_pri: 3,
        uv_sec: 1,
        damping: 4,
        coeff_shift: u32::from(depth - 8),
        uv_dir: CDEF_UV_DIR[1][1],
    };
    let unit = CdefUnitFilters::new(&st);
    let packing = if PACKED { "packed" } else { "padded" };
    let hash = fingerprint(words.iter().flatten().flat_map(|&val| val.to_le_bytes()));
    time_cdef_gather::<T, PACKED>(policy, resolved, [&yp, &up, &vp], depth, spread, hash);
    for (mask, active) in [
        ("all", [[true, true]; CDEF_SEGMENT_BLOCKS]),
        (
            "mixed",
            [[true, false], [false, true], [false, false], [true, true]],
        ),
    ] {
        let blocks = active.map(|[luma, chroma]| CdefSegmentBlock { luma, chroma });
        let workload = format!("recon/cdef-segment/{depth}bit/{packing}/spread{spread}/{mask}");
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"luma_shape":[32,8],"chroma_shape":[16,4],"luma_stride":48,"chroma_stride":24,"luma_origin":[4,3],"chroma_origin":[3,3],"output_strides":[40,20,20],"guard":7,"spread":{spread},"strengths":[6,2,3,1,4],"prepared":"{packing}","active":{active:?}}}"#,
            8 * size_of::<T>(),
        );
        let guard = T::try_from_u16(7).unwrap();
        let verify_init = || {
            let mut out: SegmentOutput<T> = ([guard; 320], [guard; 80], [guard; 80]);
            if std::env::var_os("SPLOT_KERNEL_VERIFY").is_some() {
                let (ey, eu, ev) =
                    reference_segment(words.each_ref().map(Vec::as_slice), &st, blocks);
                let flip =
                    |dst: &mut [T], src: &[u16], os: usize, bw: usize, bh: usize, bi: usize| {
                        for row in 0..bh {
                            for col in 0..bw {
                                let at = row * os + bw * bi + col;
                                dst[at] = T::try_from_u16(src[at] ^ 1).unwrap();
                            }
                        }
                    };
                for (bi, blk) in blocks.into_iter().enumerate() {
                    if blk.luma {
                        flip(&mut out.0, &ey, 40, 8, 8, bi);
                    }
                    if blk.chroma {
                        flip(&mut out.1, &eu, 20, 4, 4, bi);
                        flip(&mut out.2, &ev, 20, 4, 4, bi);
                    }
                }
            }
            out
        };
        let verify = |(yo, uo, vo): &SegmentOutput<T>, wrote: bool| {
            assert!(wrote);
            let (ey, eu, ev) = reference_segment(words.each_ref().map(Vec::as_slice), &st, blocks);
            assert!(
                yo.iter().map(|&val| val.to_u16()).eq(ey)
                    && uo.iter().map(|&val| val.to_u16()).eq(eu)
                    && vo.iter().map(|&val| val.to_u16()).eq(ev)
            );
        };
        macro_rules! register {
            ($simd:ident, $quads:expr, $bounds:expr, $name:literal, $isa:expr, $source:expr) => {{
                let selected = selected_route(backend, $name);
                #[cfg(target_arch = "x86_64")]
                let selected = if resolved.avx512_v4().is_some() {
                    $name == "avx512"
                } else {
                    selected
                };
                let alias = (mask == "all" && selected).then(|| match (depth, PACKED, spread) {
                    (8, true, _) => format!("recon/cdef_segment_bytes/32x8/{depth}bit"),
                    (10, false, 127 | 255) => {
                        format!("recon/cdef_segment_rebased/10bit/spread{spread}/32x8")
                    }
                    _ => format!("recon/cdef_segment/32x8/{depth}bit"),
                });
                let fixture = Fixture {
                    workload_id: &workload,
                    descriptor: &descriptor,
                    input_fingerprint: hash,
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    implementation: &format!("cdef.segment.{}.{packing}.{}", $name, $isa),
                    source: $source,
                    production_dispatch: false,
                };
                checked_alias(
                    &format!("{workload}/{}", $name),
                    alias,
                    &fixture,
                    &mut verify_init(),
                    |(yo, uo, vo)| {
                        segment_with(
                            $simd,
                            $quads,
                            &segment,
                            &unit,
                            blocks,
                            [true; 3],
                            ((yo, 40), Some((&pair, [(uo, 20), (vo, 20)]))),
                        )
                    },
                    verify,
                );
                if selected {
                    crate::kernel_timing::checked_case(
                        &format!("{workload}/dispatch"),
                        &Fixture {
                            production_dispatch: true,
                            ..fixture
                        },
                        &mut verify_init(),
                        |(yo, uo, vo)| {
                            cdef_filter_segment_with(
                                resolved,
                                &segment,
                                &unit,
                                blocks,
                                [true; 3],
                                ((yo, 40), Some((&pair, [(uo, 20), (vo, 20)]))),
                            )
                        },
                        verify,
                    );
                }
            }};
        }
        time_segment_routes!(backend, register);
        #[cfg(target_arch = "x86_64")]
        if let (Some(token), Some(v4)) = (resolved.avx2_token(), resolved.avx512_v4()) {
            use crate::kernel_timing::KernelSource;
            splot_core::in_scope!(
                token,
                register!(
                    token,
                    InLane(Some(v4)),
                    MinPos,
                    "avx512",
                    "avx512",
                    KernelSource::NativeSimd("avx512")
                )
            );
        }
    }
}

fn time_cdef_gather<T: crate::ReconSample, const PACKED: bool>(
    policy: splot_core::simd::SimdPolicy,
    resolved: splot_core::simd::SimdBackend,
    [yp, up, vp]: [&[T]; 3],
    depth: u8,
    spread: u16,
    hash: u64,
) {
    use crate::kernel_timing::Fixture;
    let (backend, packing) = (
        resolved.without_avx512(),
        if PACKED { "packed" } else { "padded" },
    );
    let ey: [u16; LUMA_SEGMENT_AREA] = core::array::from_fn(|idx| {
        if idx < 36 * 12 {
            yp[(idx / 36 + 1) * 48 + 2 + idx % 36].to_u16()
        } else {
            0
        }
    });
    let euv: [u16; PAIR_SEGMENT_AREA] = core::array::from_fn(|idx| {
        if idx < 40 * 8 {
            [up, vp][idx & 1][(idx / 40 + 1) * 24 + 1 + (idx % 40) / 2].to_u16()
        } else {
            0
        }
    });
    let by: [[u16; 2]; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|blk| {
        window_bounds(
            ey[..36 * 12]
                .chunks_exact(36)
                .flat_map(|row| row[blk * 8..blk * 8 + 12].iter().copied()),
        )
    });
    let buv: [u16; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|blk| {
        [0, 1]
            .map(|plane| {
                let [lo, hi] = window_bounds(euv[..40 * 8].chunks_exact(40).flat_map(|row| {
                    row[blk * 8 + plane..blk * 8 + 16]
                        .iter()
                        .step_by(2)
                        .copied()
                }));
                hi - lo
            })
            .into_iter()
            .max()
            .unwrap()
    });
    macro_rules! register {
        ($simd:ident, $quads:expr, $bounds:expr, $name:literal, $isa:expr, $source:expr) => {{
            macro_rules! measure {
                ($plane:literal, $state:expr, |$out:ident| $run:block, $check:expr) => {{
                    let workload = format!("recon/cdef-gather/{depth}bit/{packing}/spread{spread}/{}", $plane);
                    let descriptor = format!(
                        r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"luma_stride":48,"chroma_stride":24,"luma_origin":[4,3],"chroma_origin":[3,3],"luma_window":[36,12],"chroma_window":[20,8],"spread":{spread},"prepared":"{packing}","planes":"{}"}}"#,
                        8 * size_of::<T>(), $plane
                    );
                    let legacy = match ($plane, PACKED) {
                        ("luma", false) => Some("cdef_gather/32x8"),
                        ("luma", true) => Some("cdef_gather_bytes/32x8"),
                        ("pair", false) => Some("cdef_gather_pair/16x4"),
                        _ => None,
                    };
                    let alias = legacy.filter(|_| spread == (1 << depth) - 1 && ($plane == "pair" || selected_route(backend, $name)))
                        .map(|case| format!("recon/{case}/{depth}bit"));
                    checked_alias(
                        &format!("{workload}/{}", $name), alias,
                        &Fixture {
                            workload_id: &workload, descriptor: &descriptor, input_fingerprint: hash,
                            requested_policy: policy.as_str(), resolved_backend: resolved.name(),
                            implementation: &format!("cdef.gather.{}.{}.{}", $plane, $name, $isa),
                            source: $source, production_dispatch: false,
                        },
                        $state, |$out| splot_core::in_scope!($simd, $run), $check,
                    );
                }};
            }
            measure!("luma", &mut (vec![0u8; LUMA_BYTES_AREA], vec![0u16; LUMA_SEGMENT_AREA]), |out| {
                if PACKED {
                    gather_luma_bytes_with($simd, $bounds, T::u8_slice(yp).unwrap(), 44, 48, out.0.as_mut_slice().try_into().unwrap(), (4, 3))
                } else {
                    gather_luma_with($simd, $bounds, T::u16_slice(yp).unwrap(), 44, 48, out.1.as_mut_slice().try_into().unwrap(), (4, 3))
                }
            }, |out, bounds| {
                assert_eq!(bounds, Some(by));
                if PACKED {
                    for (blk, win) in out.0.chunks_exact(LUMA_BYTE_BLOCK).take(4).enumerate() {
                        assert!(win.iter().enumerate().all(|(idx, &got)| {
                            let col = if blk == 3 && idx % 16 >= 12 { 20 + idx % 4 } else { blk * 8 + idx % 16 };
                            got ^ 0x80 == ey[36 * (idx / 16) + col] as u8
                        }));
                    }
                } else {
                    assert_eq!(out.1.as_slice(), ey.as_slice());
                }
            });
            if $name == "generic" {
                measure!("pair", &mut (vec![0u8; PAIR_BYTES_AREA], vec![0u16; PAIR_SEGMENT_AREA]), |out| {
                    if PACKED {
                        gather_pair_bytes_with($simd, [up, vp].map(|plane| T::u8_slice(plane).unwrap()), 22, 24, out.0.as_mut_slice().try_into().unwrap(), (3, 3))
                    } else {
                        gather_pair_with($simd, [up, vp].map(|plane| T::u16_slice(plane).unwrap()), 22, 24, out.1.as_mut_slice().try_into().unwrap(), (3, 3))
                    }
                }, |out, bounds| {
                    assert_eq!(bounds, Some(buv));
                    if PACKED {
                        for (blk, win) in out.0.chunks_exact(PAIR_BYTE_BLOCK).take(4).enumerate() {
                            assert!(win.iter().enumerate().all(|(idx, &got)| got ^ 0x80 == euv[40 * (idx / 16) + 8 * blk + idx % 16] as u8));
                        }
                    } else { assert_eq!(out.1.as_slice(), euv.as_slice()); }
                });
            }
        }};
    }
    time_segment_routes!(backend, register);
}
