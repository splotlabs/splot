// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::oracle::reference_sample;
use super::super::tests::{checked_alias, selected_route};
use super::*;

fn noise(len: usize, seed: u32, value: impl Fn(u32) -> u16) -> Vec<u16> {
    let mut s = seed;
    (0..len)
        .map(|_| {
            s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            value(s)
        })
        .collect()
}

fn window_bounds(w: impl Iterator<Item = u16>) -> [u16; 2] {
    w.fold([u16::MAX, 0], |[lo, hi], s| [lo.min(s), hi.max(s)])
}

fn reference_block(
    plane: &[u16],
    stride: usize,
    (x, y): (usize, usize),
    (w, h): (usize, usize),
    filter: &CdefBlockFilter,
) -> Vec<u16> {
    (0..h)
        .flat_map(|i| {
            (0..w).map(move |j| {
                reference_sample(filter, |dy, dx| {
                    let px = (x + j).wrapping_add_signed(dx);
                    let py = (y + i).wrapping_add_signed(dy);
                    CdefTap {
                        value: i32::from(plane[py * stride + px]),
                        available: true,
                    }
                }) as u16
            })
        })
        .collect()
}

#[test]
fn gather_bounds_and_rejections() {
    let (width, stride) = (44, 48);
    let samples = noise(stride * 14, 0x2468_ace1, |s| (s >> 22) as u16);
    let mut luma = CdefLumaSegment::default();
    assert!(luma.gather(&samples, width, stride, (4, 3)));
    for block in 0..CDEF_SEGMENT_BLOCKS {
        let win = (1..13).flat_map(|y| {
            let s = y * stride + 2 + 8 * block;
            samples[s..s + 12].iter().copied()
        });
        assert_eq!(luma.range(block), Some(window_bounds(win)));
    }
    let u = noise(24 * 10, 0x1357_9bdf, |s| 300 + ((s >> 13) % 40) as u16);
    let v: Vec<u16> = (0..24 * 10)
        .map(|i| 300 + ((i % 24) * (i % 24)) as u16)
        .collect();
    let mut pair = CdefPairSegment::default();
    assert!(pair.gather(&u, &v, 24, 24, (3, 3)));
    for block in 0..CDEF_SEGMENT_BLOCKS {
        let pr = |p: &[u16]| {
            let [lo, hi] = window_bounds((1..9).flat_map(|y| {
                let s = y * 24 + 1 + 4 * block;
                p[s..s + 8].iter().copied()
            }));
            hi - lo
        };
        assert_eq!(pair.range(block), Some(pr(&u).max(pr(&v))));
    }
    for (lw, origin, len) in [
        (width, (1, 3), samples.len()),
        (width, (4, 1), samples.len()),
        (width, (11, 3), samples.len()),
        (width, (4, 3), 405),
        (usize::MAX, (usize::MAX, 3), samples.len()),
    ] {
        assert!(!luma.gather(&samples[..len], lw, stride, origin));
        assert_eq!(luma.range(3), Some([0, u16::MAX]));
        assert!(!pair.gather(&samples, &samples[..len], 24, stride, origin));
        assert_eq!(pair.range(3), Some(u16::MAX));
    }
    assert!(!luma.gather(&samples, width, width - 1, (4, 3)));
    assert!(!pair.gather(&samples, &samples, 24, 23, (3, 3)));
    let f = CdefBlockFilter {
        pri_str: 4,
        sec_str: 2,
        damping: 6,
        dir: 1,
        coeff_shift: 2,
    };
    let (mut out, mut pout) = ([0u16; 64], [0u16; CDEF_PAIR_OUTPUT]);
    for block in [CDEF_SEGMENT_BLOCKS, usize::MAX] {
        assert!(!cdef_filter_block_segment(
            &luma, block, &f, true, &mut out, 8
        ));
        assert!(!cdef_filter_block_chroma_pair_segment(
            &pair, block, &f, &mut pout
        ));
    }
    let mut short = [u16::MAX; 63];
    assert!(!cdef_filter_block_segment(
        &luma, 0, &f, true, &mut short, 8
    ));
    assert!(short.iter().all(|&x| x == u16::MAX));
}

type SegmentOutput<T> = ([T; 40 * 8], [T; 20 * 4], [T; 20 * 4]);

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
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let shift = u32::from(depth - 8);
    let [u, v] = [31, 71].map(|seed| noise(64, seed, |s| (s >> (32 - depth)) as u16));
    let pad: [u16; CDEF_PADDED_AREA] = core::array::from_fn(|i| {
        [u.as_slice(), v.as_slice()][i % 2]
            .get(i / 2)
            .copied()
            .unwrap_or(0)
    });
    let filter = CdefBlockFilter {
        pri_str: 6 << shift,
        sec_str: 2 << shift,
        damping: 4 + shift as i32,
        dir: 3,
        coeff_shift: shift,
    };
    let [u, v] = [u, v].map(|p| reference_block(&p, 8, (2, 2), (4, 4), &filter));
    let interleaved: [u16; CDEF_PAIR_OUTPUT] = core::array::from_fn(|i| [&u, &v][i % 2][i / 2]);
    let fixture = Fixture {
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
        filter.damping,
    );
    splot_core::with_simd!(backend, simd => checked_case(
        &label,
        &Fixture {
            workload_id: &label, descriptor: &desc,
            input_fingerprint: fingerprint(pad.iter().flat_map(|&s| s.to_le_bytes())),
            implementation: &format!("cdef.chroma-pair.{isa}"), ..fixture
        },
        &mut [u16::MAX; CDEF_PAIR_OUTPUT],
        |out| cdef_filter_block_chroma_pair_rows(simd, &pad, 4, &filter, out),
        |out, wrote| { assert!(wrote); assert_eq!(*out, interleaved); },
    ));
    let label = format!("recon/cdef_publish_pair/4x4/{depth}bit");
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{depth},"storage_bits":{},"width":4,"height":4,"source_stride":8,"output_stride":{STRIDE},"guard":7,"pixels_per_call":32}}"#,
        8 * size_of::<T>(),
    );
    let guard = T::try_from_u16(7).unwrap();
    splot_core::with_simd!(backend, simd => checked_case(
        &label,
        &Fixture {
            workload_id: &label, descriptor: &desc,
            input_fingerprint: fingerprint(interleaved.iter().flat_map(|&s| s.to_le_bytes())),
            implementation: &format!("cdef.publish-pair.{isa}"), ..fixture
        },
        &mut [[guard; STRIDE * 4]; 2],
        |[u, v]| publish_pair(simd, &interleaved, [(u, STRIDE), (v, STRIDE)]),
        |out, wrote| {
            assert_eq!(wrote, Some(()));
            for (plane, want) in out.iter().zip([u.as_slice(), v.as_slice()]) {
                for (i, &got) in plane.iter().enumerate() {
                    let (r, c) = (i / STRIDE, i % STRIDE);
                    assert_eq!(got.to_u16(), if c < 4 { want[r * 4 + c] } else { 7 });
                }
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
            splot_core::in_scope!(token, $register!(token, InLane, MinPos, "native", "avx2", KernelSource::NativeSimd("avx2")));
        }
    }};
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_cdef_segment() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    time_cdef_segment::<u8, true>(policy, resolved, 8, 255);
    time_cdef_segment::<u8, false>(policy, resolved, 8, 255);
    for spread in [127, 255, 1023] {
        time_cdef_segment::<u16, false>(policy, resolved, 10, spread);
    }
}

fn time_cdef_segment<T: crate::ReconSample, const PACKED: bool>(
    policy: splot_core::simd::SimdPolicy,
    resolved: splot_core::simd::ResolvedBackend,
    depth: u8,
    spread: u16,
) {
    use crate::kernel_timing::{Fixture, fingerprint};

    let backend = resolved.backend();
    let base = ((1u16 << depth) - 1 - spread) / 2;
    let source = |seed| {
        noise(48 * 14, seed, |s| {
            base + (s % (u32::from(spread) + 1)) as u16
        })
    };
    let words = [source(0x1234), source(0x5678), source(0x9abc)];
    let [y, u, v] = words.each_ref().map(|p| {
        p.iter()
            .map(|&s| T::try_from_u16(s).unwrap())
            .collect::<Vec<_>>()
    });
    let mut segment = CdefLumaSegment::default();
    let mut pair = CdefPairSegment::default();
    if PACKED {
        assert!(segment.gather_bytes_with(backend, T::u8_slice(&y).unwrap(), 44, 48, (4, 3)));
        assert!(pair.gather_bytes_with(
            backend,
            T::u8_slice(&u).unwrap(),
            T::u8_slice(&v).unwrap(),
            22,
            24,
            (3, 3)
        ));
    } else {
        assert!(segment.gather_with(backend, &y, 44, 48, (4, 3)));
        assert!(pair.gather_with(backend, &u, &v, 22, 24, (3, 3)));
    }
    let strengths = CdefStrengths {
        y_pri: 6,
        y_sec: 2,
        uv_pri: 3,
        uv_sec: 1,
        damping: 4,
        coeff_shift: u32::from(depth - 8),
        uv_dir: CDEF_UV_DIR[1][1],
    };
    let unit = CdefUnitFilters::new(&strengths);
    assert!(!PACKED || unit.luma_bytes_suffice() && unit.chroma_bytes_suffice());
    let packing = if PACKED { "packed" } else { "padded" };
    let hash = fingerprint(words.iter().flatten().flat_map(|&s| s.to_le_bytes()));
    time_cdef_gather::<T, PACKED>(policy, resolved, [&y, &u, &v], depth, spread, hash);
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
                    reference_segment(words.each_ref().map(Vec::as_slice), &strengths, blocks);
                for (b, block) in blocks.into_iter().enumerate() {
                    if block.luma {
                        for r in 0..8 {
                            for c in 0..8 {
                                let at = r * 40 + 8 * b + c;
                                out.0[at] = T::try_from_u16(ey[at] ^ 1).unwrap();
                            }
                        }
                    }
                    if block.chroma {
                        for r in 0..4 {
                            for c in 0..4 {
                                let at = r * 20 + 4 * b + c;
                                out.1[at] = T::try_from_u16(eu[at] ^ 1).unwrap();
                                out.2[at] = T::try_from_u16(ev[at] ^ 1).unwrap();
                            }
                        }
                    }
                }
            }
            out
        };
        macro_rules! register {
            ($simd:ident, $quads:expr, $bounds:expr, $name:literal, $isa:expr, $source:expr) => {{
                let mut out = verify_init();
                let alias = (mask == "all" && selected_route(backend, $name)).then(|| {
                    match (depth, PACKED, spread) {
                        (8, true, _) => format!("recon/cdef_segment_bytes/32x8/{depth}bit"),
                        (10, false, 127 | 255) => {
                            format!("recon/cdef_segment_rebased/10bit/spread{spread}/32x8")
                        }
                        _ => format!("recon/cdef_segment/32x8/{depth}bit"),
                    }
                });
                checked_alias(
                    &format!("{workload}/{}", $name),
                    alias,
                    &Fixture {
                        workload_id: &workload,
                        descriptor: &descriptor,
                        input_fingerprint: hash,
                        requested_policy: policy.as_str(),
                        resolved_backend: resolved.name(),
                        implementation: &format!("cdef.segment.{}.{packing}.{}", $name, $isa),
                        source: $source,
                        production_dispatch: false,
                    },
                    &mut out,
                    |(y, u, v)| {
                        segment_with::<_, _, _, PACKED>(
                            $simd,
                            $quads,
                            &segment,
                            &unit,
                            blocks,
                            [true; 3],
                            ((y, 40), Some((&pair, [(u, 20), (v, 20)]))),
                        )
                    },
                    |(y, u, v), wrote| {
                        assert!(wrote);
                        let (ey, eu, ev) = reference_segment(
                            words.each_ref().map(Vec::as_slice),
                            &strengths,
                            blocks,
                        );
                        assert!(y.iter().map(|&s| s.to_u16()).eq(ey));
                        assert!(u.iter().map(|&s| s.to_u16()).eq(eu));
                        assert!(v.iter().map(|&s| s.to_u16()).eq(ev));
                    },
                );
            }};
        }
        time_segment_routes!(backend, register);
    }
}

fn time_cdef_gather<T: crate::ReconSample, const PACKED: bool>(
    policy: splot_core::simd::SimdPolicy,
    resolved: splot_core::simd::ResolvedBackend,
    [y, u, v]: [&[T]; 3],
    depth: u8,
    spread: u16,
    hash: u64,
) {
    use crate::kernel_timing::Fixture;

    let backend = resolved.backend();
    let packing = if PACKED { "packed" } else { "padded" };
    let expected_y: [u16; LUMA_SEGMENT_AREA] = core::array::from_fn(|i| {
        if i < 36 * 12 {
            y[(i / 36 + 1) * 48 + 2 + i % 36].to_u16()
        } else {
            0
        }
    });
    let expected_uv: [u16; PAIR_SEGMENT_AREA] = core::array::from_fn(|i| {
        if i < 40 * 8 {
            [u, v][i % 2][(i / 40 + 1) * 24 + 1 + (i % 40) / 2].to_u16()
        } else {
            0
        }
    });
    let bounds_y: [[u16; 2]; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|b| {
        window_bounds(
            expected_y[..36 * 12]
                .chunks_exact(36)
                .flat_map(|row| row[b * 8..b * 8 + 12].iter().copied()),
        )
    });
    let bounds_uv: [u16; CDEF_SEGMENT_BLOCKS] = core::array::from_fn(|b| {
        let range = |plane| {
            let [lo, hi] = window_bounds(
                expected_uv[..40 * 8]
                    .chunks_exact(40)
                    .flat_map(|row| row[b * 8 + plane..b * 8 + 16].iter().step_by(2).copied()),
            );
            hi - lo
        };
        range(0).max(range(1))
    });
    macro_rules! register {
        ($simd:ident, $quads:expr, $bounds:expr, $name:literal, $isa:expr, $source:expr) => {{
            macro_rules! measure {
                ($plane:literal, $state:expr, $run:expr, $check:expr) => {{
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
                    let alias = legacy.filter(|_| spread == (1 << depth) - 1 && selected_route(backend, $name))
                        .map(|case| format!("recon/{case}/{depth}bit"));
                    checked_alias(
                        &format!("{workload}/{}", $name), alias,
                        &Fixture {
                            workload_id: &workload, descriptor: &descriptor, input_fingerprint: hash,
                            requested_policy: policy.as_str(), resolved_backend: resolved.name(),
                            implementation: &format!("cdef.gather.{}.{}.{}", $plane, $name, $isa),
                            source: $source, production_dispatch: false,
                        },
                        $state, $run, $check,
                    );
                }};
            }
            measure!("luma", &mut CdefLumaSegment::default(), |out| {
                if PACKED {
                    gather_luma_bytes_with($simd, $bounds, T::u8_slice(y).unwrap(), 44, 48, &mut out.bytes, (4, 3))
                } else {
                    gather_luma_with($simd, $bounds, y, 44, 48, (&mut out.pad, &mut out.bytes), (4, 3))
                }
            }, |out, bounds| {
                assert_eq!(bounds, Some(bounds_y));
                if PACKED {
                    for (b, window) in out.bytes.chunks_exact(LUMA_BYTE_BLOCK).take(4).enumerate() {
                        for (i, &got) in window.iter().enumerate() {
                            let x = if b == 3 && i % 16 >= 12 { 20 + i % 4 } else { b * 8 + i % 16 };
                            assert_eq!(got ^ 0x80, expected_y[36 * (i / 16) + x] as u8);
                        }
                    }
                } else {
                    assert_eq!(out.pad, expected_y);
                    if depth == 8 {
                        assert!(out.bytes[..36 * 12].iter().zip(expected_y).all(|(&a, b)| a ^ 0x80 == b as u8));
                    }
                }
            });
            measure!("pair", &mut CdefPairSegment::default(), |out| {
                gather_pair_with::<_, _, T, PACKED>($simd, $bounds, u, v, 22, 24, (&mut out.pad, &mut out.bytes), (3, 3))
            }, |out, bounds| {
                assert_eq!(bounds, Some(bounds_uv));
                if PACKED {
                    for (b, window) in out.bytes.chunks_exact(PAIR_BYTE_BLOCK).take(4).enumerate() {
                        for (i, &got) in window.iter().enumerate() {
                            assert_eq!(got ^ 0x80, expected_uv[40 * (i / 16) + 8 * b + i % 16] as u8);
                        }
                    }
                } else {
                    assert_eq!(out.pad, expected_uv);
                    if depth == 8 {
                        assert!(out.bytes[..40 * 8].iter().zip(expected_uv).all(|(&a, b)| a ^ 0x80 == b as u8));
                    }
                }
            });
        }};
    }
    time_segment_routes!(backend, register);
}

fn reference_segment(
    [luma, u, v]: [&[u16]; 3],
    st: &CdefStrengths,
    blocks: [CdefSegmentBlock; CDEF_SEGMENT_BLOCKS],
) -> SegmentOutput<u16> {
    let stride = 48;
    let mut want = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
    for (b, fl) in blocks.into_iter().enumerate() {
        let inp = core::array::from_fn(|i| {
            core::array::from_fn(|j| {
                i32::from(luma[(3 + i) * stride + 4 + 8 * b + j] >> st.coeff_shift) - 128
            })
        });
        let (yd, var) = if st.y_pri == 0 && st.uv_pri == 0 {
            (0, 0)
        } else {
            cdef_direction(&inp)
        };
        let [yf, uvf] = st.filters(yd, var);
        let wr = |out: &mut [u16], os: usize, w: usize, s: Vec<u16>| {
            for (r, l) in s.chunks(w).enumerate() {
                out[r * os..r * os + w].copy_from_slice(l); // splot-copy-ok: stage padded 8x8 test segment
            }
        };
        if fl.luma && (yf.pri_str != 0 || yf.sec_str != 0) {
            wr(
                &mut want.0[8 * b..],
                40,
                8,
                reference_block(luma, stride, (4 + 8 * b, 3), (8, 8), &yf),
            );
        }
        if fl.chroma && (st.uv_pri != 0 || st.uv_sec != 0) {
            for (p, o) in [(u, &mut want.1), (v, &mut want.2)] {
                wr(
                    &mut o[4 * b..],
                    20,
                    4,
                    reference_block(p, 24, (3 + 4 * b, 3), (4, 4), &uvf),
                );
            }
        }
    }
    want
}

#[test]
fn segment_and_bytes_only_filter_match_per_sample_oracle() {
    let (width, stride) = (44, 48);
    let sets = [
        (4, 2, 3, 1, 4),
        (15, 4, 15, 4, 6),
        (0, 1, 7, 0, 5),
        (9, 2, 0, 1, 6),
    ];
    let patterns = [
        [(true, true); 4],
        [(true, false), (false, true), (false, false), (true, true)],
    ];
    for (seed, (shift, spread)) in [(0, 1), (0, 40), (0, 255), (2, 3), (2, 60), (2, 1023)]
        .into_iter()
        .enumerate()
    {
        let max = (256u32 << shift) - 1;
        let val = |s: u32| {
            let base = (max / 2).saturating_sub(spread / 2);
            (base + (s >> 8) % (spread + 1)).min(max) as u16
        };
        let mut luma = noise(stride * 14, 0x1234 + seed as u32, val);
        let flat = luma[stride + 26];
        for r in 1..13 {
            luma[r * stride + 26..r * stride + 38].fill(flat);
        }
        let u = noise(24 * 10, 0x5678 + seed as u32, val);
        let v = noise(24 * 10, 0x9abc + seed as u32, val);
        let (mut seg, mut pair) = (CdefLumaSegment::default(), CdefPairSegment::default());
        let to_u8 = |p: &[u16]| p.iter().map(|&s| s as u8).collect::<Vec<u8>>();
        let (l8, u8_, v8) = (to_u8(&luma), to_u8(&u), to_u8(&v));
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
            let unit = CdefUnitFilters::new(&st);
            for pat in patterns {
                let blocks = pat.map(|(luma, chroma)| CdefSegmentBlock { luma, chroma });
                let want = reference_segment([&luma, &u, &v], &st, blocks);
                let (mut o, mut ou, mut ov) = ([7u16; 40 * 8], [7u16; 20 * 4], [7u16; 20 * 4]);
                assert!(seg.gather(&luma, width, stride, (4, 3)));
                assert!(pair.gather(&u, &v, 22, 24, (3, 3)));
                assert!(cdef_filter_segment(
                    &seg,
                    &unit,
                    blocks,
                    [true; 3],
                    ((&mut o, 40), Some((&pair, [(&mut ou, 20), (&mut ov, 20)])))
                ));
                assert_eq!((o, ou, ov), want);
                if shift == 0 {
                    let (mut o8, mut u8o, mut v8o) = ([7u8; 40 * 8], [7u8; 20 * 4], [7u8; 20 * 4]);
                    assert!(seg.gather_bytes_with(
                        crate::test_backend(),
                        &l8,
                        width,
                        stride,
                        (4, 3)
                    ));
                    assert!(pair.gather_bytes_with(
                        crate::test_backend(),
                        &u8_,
                        &v8,
                        22,
                        24,
                        (3, 3)
                    ));
                    assert!(cdef_filter_segment(
                        &seg,
                        &unit,
                        blocks,
                        [true; 3],
                        (
                            (&mut o8, 40),
                            Some((&pair, [(&mut u8o, 20), (&mut v8o, 20)]))
                        )
                    ));
                    assert!(o8.iter().map(|&b| u16::from(b)).eq(want.0));
                    assert!(u8o.iter().map(|&b| u16::from(b)).eq(want.1));
                    assert!(v8o.iter().map(|&b| u16::from(b)).eq(want.2));
                }
            }
        }
    }
}

#[test]
fn u8_quad_and_filter_plan_modes_match_oracle() {
    const STRIDE: usize = CDEF_SEGMENT_STRIDE;
    const SPAN: usize = 7 * STRIDE + 8;
    const AREA: usize = CDEF_SEGMENT_BLOCK_AREA;
    for (pri_str, sec_str, damping) in (-2..66)
        .step_by(6)
        .flat_map(|p| [0, 2, 4, 16, -1].map(|s| (p, s)))
        .flat_map(|(p, s)| [0, 3, 6, 9].map(|d| (p, s, d)))
    {
        let f = CdefBlockFilter {
            pri_str,
            sec_str,
            damping,
            dir: 0,
            coeff_shift: 0,
        };
        let plan = CdefFilterPlan::new(f);
        for r in [0, 1, 3, 8, 32, 127, 255, 1023, 65_535] {
            assert_eq!(plan.mode(r), cdef_window_mode(&f, r));
        }
    }
    for (seed, (shift, mode)) in [(0u32, 0u8), (2, 1), (2, 2), (0, 3)]
        .into_iter()
        .enumerate()
    {
        let luma: Vec<u16> = noise(48 * 14, 0x7f4a_7c15 ^ seed as u32, |s| (s >> 16) as u16)
            .into_iter()
            .enumerate()
            .map(|(i, s)| match mode {
                0 => s & 255,
                1 => 300 + (s & 255),
                2 => 1023 - 127 * ((i % 48 + i / 48) & 1) as u16,
                _ => 255 * ((i % 48 + i / 48) & 1) as u16,
            })
            .collect();
        let mut seg = CdefLumaSegment::default();
        assert!(seg.gather(&luma, 44, 48, (4, 3)));
        for (pri_str, sec_str, damping) in [(4, 2, 4), (21, 0, 5), (0, 10, 6), (12, 8, 5)] {
            let f = CdefBlockFilter {
                pri_str,
                sec_str,
                damping,
                dir: (pri_str + sec_str) as usize % 8,
                coeff_shift: shift,
            };
            let plan = CdefFilterPlan::new(f);
            let pad = seg.block(0).unwrap();
            let [base, max] = seg.range(0).unwrap();
            let want = reference_block(&luma, 48, (4, 3), (8, 8), &f);
            let mut wide = [0u16; 64];
            fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
                if max - base <= 127 {
                    let _ = cdef_by_families!(f, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_SIGNED>(simd, Ordered, (pad, &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                } else {
                    let _ = cdef_by_families!(f, cdef_filter_rows_u8_quad::<_, _, _, STRIDE, 2, 8, SPAN, AREA, QUAD_REBASED>(simd, Ordered, (pad, &plan, base, &CDEF_SEGMENT_TAP_STARTS), (&mut wide, 8)), Some(()));
                }
            });
            assert_eq!(wide[..], want[..]);
        }
    }
}
