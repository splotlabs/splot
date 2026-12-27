// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::tables::conversion::{Q_FIRST, Q_THRESH_MULTS, W_MULT};

use super::super::{
    DeblockFilterChoice, DeblockSampleFilter, deblock_filter_choice, deblock_sample_filter,
};
use super::*;

struct Noise(u64);
impl Noise {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

const POS: [usize; 5] = [1, 3, 4, 6, 8];
const NEG: [usize; 6] = [1, 2, 3, 4, 6, 8];

fn random_edge(noise: &mut Noise, max_sample: i32, widest: usize) -> DeblockEdge {
    if noise.below(8) == 0 {
        return DeblockEdge::NONE;
    }
    let pos = loop {
        let width = POS[noise.below(5) as usize];
        if width <= widest {
            break width;
        }
    };
    let neg = loop {
        let width = NEG[noise.below(6) as usize];
        if width <= pos {
            break width;
        }
    };
    let (scale, lossless) = ((max_sample + 1) / 256, noise.below(6));
    DeblockEdge::new(
        1 + noise.below(120) as i32 * scale,
        1 + noise.below(52) as i32 * scale,
        neg,
        pos,
        lossless == 0,
        lossless == 1,
    )
    .unwrap()
}

fn plane(noise: &mut Noise, len: usize, max_sample: i32) -> Vec<u16> {
    let mut level = max_sample / 2;
    (0..len)
        .map(|_| {
            if noise.below(5) == 0 {
                level = (level + noise.below(17) as i32 - 8).clamp(0, max_sample);
            }
            (level + noise.below(3) as i32 - 1).clamp(0, max_sample) as u16
        })
        .collect()
}

fn reference(
    samples: &mut [u16],
    q0: usize,
    across: usize,
    along: usize,
    edge: DeblockEdge,
    bd: BitDepth,
) -> usize {
    if edge.is_none() {
        return 0;
    }
    let line = |src: &[u16], idx: usize| -> [u16; 16] {
        core::array::from_fn(|i| src[q0 + idx * along + i * across - REACH * across])
    };
    let (mn, mp, q_thr) = (
        edge.max_width_neg(),
        edge.max_width_pos(),
        i32::from(edge.q_thr()),
    );
    let width = deblock_filter_choice(
        &line(samples, 0),
        &line(samples, LINES - 1),
        &DeblockFilterChoice {
            boundary: REACH,
            q_thr,
            side_thr: i32::from(edge.side()),
            max_width_pos: mp,
            max_width_neg: mn,
            q_first: Q_FIRST,
        },
    )
    .unwrap();
    if width == 0 {
        return 0;
    }
    let (neg, pos) = (width.min(mn), width.min(mp));
    let params = DeblockSampleFilter {
        boundary: REACH,
        q_thr,
        max_width_neg: neg,
        max_width_pos: pos,
        q_thresh_mult: Q_THRESH_MULTS[neg.max(pos) - 1],
        w_mult_neg: W_MULT[neg - 1],
        w_mult_pos: W_MULT[pos - 1],
        prev_lossless: edge.prev_lossless(),
        curr_lossless: edge.curr_lossless(),
        bit_depth: bd,
    };
    for idx in 0..LINES {
        let mut vals = line(samples, idx);
        deblock_sample_filter(&mut vals, &params).unwrap();
        for (i, val) in vals.into_iter().enumerate() {
            samples[q0 + idx * along + i * across - REACH * across] = val;
        }
    }
    width
}

fn edge_bytes(edge: DeblockEdge) -> [u8; 8] {
    let ([q0, q1], [s0, s1]) = (edge.q_thr().to_le_bytes(), edge.side().to_le_bytes());
    [
        q0,
        q1,
        s0,
        s1,
        edge.max_width_neg() as u8,
        edge.max_width_pos() as u8,
        u8::from(edge.prev_lossless()),
        u8::from(edge.curr_lossless()),
    ]
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_vertical_band() {
    time_deblock::<true>();
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_horizontal_run() {
    time_deblock::<false>();
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_deblock_edges() {
    time_edges::<u8>(BitDepth::Eight);
    time_edges::<u16>(BitDepth::Ten);
}

fn time_edges<T: ReconSample>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    const STRIDE: usize = 32;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let block: [u16; STRIDE * STRIDE] = core::array::from_fn(|i| {
        let (col, row) = (i % STRIDE, i / STRIDE);
        ((64 + col / 8 + row / 8 + 4 * usize::from(col >= 8) + 4 * usize::from(row >= 8)) as u16)
            << (depth.bits() - 8)
    });
    let source = block.map(|v| T::try_from_u16(v).unwrap());
    let mk = |neg, pos, prev, curr| DeblockEdge::new(192, 24, neg, pos, prev, curr).unwrap();
    let uniform = [mk(8, 8, false, false); 8];
    let mixed = [
        (1, 1),
        (2, 3),
        (3, 3),
        (1, 3),
        (3, 4),
        (4, 6),
        (6, 8),
        (8, 8),
    ]
    .map(|(n, p)| mk(n, p, false, false));
    let lossless = core::array::from_fn(|i| mk(8, 8, i.is_multiple_of(2), !i.is_multiple_of(2)));
    let disabled = [DeblockEdge::NONE; 8];
    for (dir, across, along) in [("horizontal", STRIDE, 1), ("vertical", 1, STRIDE)] {
        let backend = resolved.without_avx512();
        #[cfg(target_arch = "x86_64")]
        let backend = if depth == BitDepth::Ten && resolved.avx512_token().is_some() {
            resolved
        } else {
            backend
        };
        let isa = backend.kind().as_str();
        let call = if across == STRIDE {
            deblock_horizontal_edges_with
        } else {
            deblock_vertical_edges_with
        };
        let first = REACH * across;
        for (kind, run) in [
            ("restore", &uniform),
            ("disabled", &disabled),
            ("mixed_restore", &mixed),
            ("lossless_restore", &lossless),
        ] {
            let restore = kind != "disabled";
            let label = format!("recon/deblock_{dir}_{kind}/32/{}bit", depth.bits());
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"stride":{STRIDE},"first":{first},"segments":8,"orientation":"{dir}","case":"{kind}","restore":{restore}}}"#,
                depth.bits(),
                size_of::<T>() * 8,
            );
            let (imp, src_kind) = if !restore {
                (format!("deblock.{kind}"), KernelSource::Control)
            } else if matches!(isa, "avx2" | "avx512") {
                (
                    format!("deblock.{dir}.native.{isa}"),
                    KernelSource::NativeSimd(isa),
                )
            } else {
                (
                    format!("deblock.{dir}.generic.{isa}"),
                    KernelSource::generic(isa),
                )
            };
            let hash = fingerprint(
                block
                    .iter()
                    .flat_map(|&v| v.to_le_bytes())
                    .chain(run.iter().copied().flat_map(edge_bytes)),
            );
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &desc,
                    input_fingerprint: hash,
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    implementation: &imp,
                    source: src_kind,
                    production_dispatch: true,
                },
                &mut { source },
                |out| {
                    if restore {
                        out.copy_from_slice(std::hint::black_box(&source)); // splot-copy-ok: Restore deblock input for each call.
                    }
                    call(backend, out, STRIDE, first, run, depth).unwrap();
                },
                |out, ()| {
                    let mut exp = block;
                    for (i, &edge) in run.iter().enumerate() {
                        reference(
                            &mut exp,
                            first + i * LINES * along,
                            across,
                            along,
                            edge,
                            depth,
                        );
                    }
                    assert!(out.iter().map(|&v| v.to_u16()).eq(exp));
                },
            );
        }
    }
}

fn time_deblock<const VERTICAL: bool>() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    let (op, stride, first, live) = if VERTICAL {
        ("vertical-band", 32, 32 + REACH, &[true, false, true][..])
    } else {
        ("horizontal-run", 48, 48 * REACH + 3, &[true][..])
    };
    let (across, along) = if VERTICAL { (1, stride) } else { (stride, 1) };
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let (backend, isa) = (
        resolved.without_avx512(),
        resolved.without_avx512().kind().as_str(),
    );
    for (depth, storage) in [(BitDepth::Eight, 8), (BitDepth::Ten, 16)] {
        for segments in [5, 9] {
            let (max, mut rng) = (i32::from(depth.max_sample()), Noise(0xc924_5241));
            let rows = if VERTICAL {
                segments * LINES + 2
            } else {
                2 * REACH + 2
            };
            let original = plane(&mut rng, stride * rows, max);
            let edges: Vec<_> = (0..segments * live.len())
                .map(|_| random_edge(&mut rng, max, REACH))
                .collect();
            let mut expected = original.clone();
            for seg in 0..segments {
                for (col, &active) in live.iter().enumerate() {
                    if active {
                        reference(
                            &mut expected,
                            first + LINES * (seg * along + col),
                            across,
                            along,
                            edges[seg * live.len() + col],
                            depth,
                        );
                    }
                }
            }
            assert_ne!(expected, original);
            let runs = (edges.as_slice(), segments, live.len());
            let workload = format!("recon/deblock-{op}/{}bit/{segments}", depth.bits());
            let descriptor = |work| {
                format!(
                    r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{storage},"stride":{stride},"first":{first},"segments":{segments},"live":{live:?},"timed_work":"{work}"}}"#,
                    depth.bits(),
                )
            };
            let hash = fingerprint(
                original
                    .iter()
                    .flat_map(|&n| n.to_le_bytes())
                    .chain(edges.iter().copied().flat_map(edge_bytes)),
            );
            let generic = format!("deblock.{op}.generic.{isa}");
            #[cfg(target_arch = "x86_64")]
            let native = format!("deblock.{op}.native.avx2");
            macro_rules! register {
                ($sample:ty, $name:literal, $id:expr, $source:expr, $work:literal, $want:ident, $run:expr) => {{
                    let src: Vec<_> = original.iter().map(|&v| v as $sample).collect();
                    let mut out = vec![0 as $sample; src.len()];
                    checked_case(
                        &format!("{workload}/{}", $name),
                        &Fixture {
                            workload_id: &workload, descriptor: &descriptor($work), input_fingerprint: hash,
                            requested_policy: policy.as_str(), resolved_backend: resolved.name(),
                            implementation: $id, source: $source, production_dispatch: false,
                        },
                        out.as_mut_slice(),
                        |out| {
                            out.copy_from_slice(std::hint::black_box(&src)); // splot-copy-ok: Restore the input band for each deblock call and its copy control.
                            $run(out);
                        },
                        |out, ()| assert!(out.iter().map(|&v| v.to_u16()).eq($want.iter().copied())),
                    );
                }};
            }
            macro_rules! run_depth {
                ($sample:ty) => {{
                    splot_core::with_simd!(backend, simd => register!(
                        $sample, "generic", &generic, KernelSource::generic(isa), "restore-and-filter", expected,
                        |out| if VERTICAL { band_lanes(simd, out, stride, first, runs, live, max as i16, ramp_step); }
                              else { run_with_simd::<_, _, false>(simd, out, stride, first, runs, max as i16, ramp_step); }
                    ));
                    register!($sample, "restore", "copy-only", KernelSource::Control, "restore", original, |_| ());
                }};
            }
            if depth == BitDepth::Eight {
                run_depth!(u8);
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = backend.avx2_token() {
                    register!(
                        u8,
                        "native",
                        &native,
                        KernelSource::NativeSimd("avx2"),
                        "restore-and-filter",
                        expected,
                        |out| if VERTICAL {
                            avx2_u8::band(token, out, stride, first, runs, live);
                        } else {
                            avx2_u8::horizontal_run(token, out, stride, first, &edges);
                        }
                    );
                }
            } else {
                run_depth!(u16);
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = backend.avx2_token() {
                    register!(
                        u16,
                        "native",
                        &native,
                        KernelSource::NativeSimd("avx2"),
                        "restore-and-filter",
                        expected,
                        |out| if VERTICAL {
                            let tokens = (token, None);
                            band_words_x86(tokens, out, stride, first, runs, live, max as i16);
                        } else {
                            words_avx2::<false>(token, out, stride, first, runs, max as i16);
                        }
                    );
                }
            }
        }
    }
}

fn check_edges(
    backend: SimdBackend,
    wide: &[u16],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    (vertical, bd): (bool, BitDepth),
    exp: &[u16],
) {
    let call = |buf: &mut [u16]| {
        if vertical {
            deblock_vertical_edges_with(backend, buf, stride, first, edges, bd).unwrap();
        } else {
            deblock_horizontal_edges_with(backend, buf, stride, first, edges, bd).unwrap();
        }
    };
    let mut act = wide.to_vec(); // splot-copy-ok: test working plane
    call(&mut act);
    assert_eq!(act, exp);
    if bd == BitDepth::Eight {
        let mut narrow: Vec<u8> = wide.iter().map(|&v| v as u8).collect();
        if vertical {
            deblock_vertical_edges_with(backend, &mut narrow, stride, first, edges, bd).unwrap();
        } else {
            deblock_horizontal_edges_with(backend, &mut narrow, stride, first, edges, bd).unwrap();
        }
        assert!(narrow.iter().map(|&v| u16::from(v)).eq(exp.iter().copied()));
    }
    if let Some(chunk) = edges.first_chunk::<SEGMENTS>() {
        let (mut port, mut ref_chunk) = (wide.to_vec(), wide.to_vec()); // splot-copy-ok: portable parity planes
        fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
            if vertical {
                portable_chunk::<_, u16, true>(simd, &mut port, stride, first, chunk, bd.max_sample() as i16, portable::ramp_step);
            } else {
                portable_chunk::<_, u16, false>(simd, &mut port, stride, first, chunk, bd.max_sample() as i16, portable::ramp_step);
            }
        });
        let (across, along) = if vertical { (1, stride) } else { (stride, 1) };
        for (idx, &edge) in chunk.iter().enumerate() {
            reference(
                &mut ref_chunk,
                first + idx * LINES * along,
                across,
                along,
                edge,
                bd,
            );
        }
        assert_eq!(port, ref_chunk);
    }
}

#[test]
fn edge_runs_patterns_packing_and_bounds_match_spec() {
    check_edge_runs(crate::test_backend());
    #[cfg(target_arch = "x86_64")]
    if let Ok(backend) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
        && backend.avx512_token().is_some()
    {
        check_edge_runs(backend);
    }
}

fn check_edge_runs(backend: SimdBackend) {
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let (max, mut widths) = (i32::from(bd.max_sample()), [0usize; REACH + 1]);
        let mut noise = Noise(0x517c_c1b7 ^ u64::from(bd.bits()));
        for pat in 0..8u8 {
            for count in [1, 3, 4, 5, 8, 9, 17] {
                for vertical in [true, false] {
                    let edges: Vec<_> = (0..count)
                        .map(|_| {
                            let pos = POS[noise.below(5) as usize];
                            random_edge(&mut noise, max, pos)
                        })
                        .collect();
                    let (stride, rows) = if vertical {
                        (28, count * LINES + 2)
                    } else {
                        (count * LINES + 6, 18)
                    };
                    let orig: Vec<u16> = match pat {
                        0 => vec![0; stride * rows],
                        1 => vec![max as u16; stride * rows],
                        2 => (0..stride * rows)
                            .map(|idx| if idx.is_multiple_of(2) { 0 } else { max as u16 })
                            .collect(),
                        _ => plane(&mut noise, stride * rows, max),
                    };
                    let first = if vertical {
                        stride + REACH + 2
                    } else {
                        REACH * stride + 2
                    };
                    let (across, along) = if vertical { (1, stride) } else { (stride, 1) };
                    let mut exp = orig.clone();
                    for (idx, &edge) in edges.iter().enumerate() {
                        widths[reference(
                            &mut exp,
                            first + idx * LINES * along,
                            across,
                            along,
                            edge,
                            bd,
                        )] += 1;
                    }
                    check_edges(backend, &orig, stride, first, &edges, (vertical, bd), &exp);
                    if vertical && pat < 4 && count >= 4 {
                        let grid: Vec<_> = (0..count * 4)
                            .map(|idx| {
                                if idx % 4 == 3 {
                                    DeblockEdge::NONE
                                } else {
                                    random_edge(&mut noise, max, 8)
                                }
                            })
                            .collect();
                        let (mut ref_b, mut band) = (orig.clone(), orig.clone());
                        for seg in 0..count {
                            for col in [0, 2] {
                                reference(
                                    &mut ref_b,
                                    first + LINES * col + seg * LINES * stride,
                                    1,
                                    stride,
                                    grid[col + seg * 4],
                                    bd,
                                );
                            }
                        }
                        deblock_vertical_edge_band_with(
                            backend,
                            &mut band,
                            stride,
                            first,
                            &grid,
                            (count, 4),
                            &[true, false, true],
                            bd,
                        )
                        .unwrap();
                        assert_eq!(band, ref_b);
                    }
                }
            }
        }
        assert!(WIDTHS.iter().all(|&width| widths[width] > 0));
    }

    assert_eq!(
        DeblockEdge::new(0, 9, 1, 1, false, false),
        Some(DeblockEdge::NONE)
    );
    for (q_thr, side, neg, pos) in [
        (9, 9, 2, 2),
        (9, 9, 4, 3),
        (9, 9, 5, 6),
        (MAX_Q_THR + 1, 9, 1, 1),
        (9, MAX_SIDE + 1, 1, 1),
        (-1, 9, 1, 1),
    ] {
        assert!(DeblockEdge::new(q_thr, side, neg, pos, false, false).is_none());
    }
    let edge = [DeblockEdge::new(9, 9, 1, 1, false, false).unwrap()];
    let mut words = [0u16; 640];
    let mut band = |stride, first, dims| {
        deblock_vertical_edge_band_with(
            backend,
            &mut words,
            stride,
            first,
            &[DeblockEdge::NONE; 16],
            dims,
            &[true, false],
            BitDepth::Ten,
        )
    };
    for dims in [
        (8, usize::MAX / 7),
        (8, usize::MAX),
        (usize::MAX, 2),
        (usize::MAX / 4, 2),
    ] {
        assert!(band(20, 8, dims).is_err());
    }
    for (stride, first) in [(usize::MAX, 8), (20, usize::MAX - 7), (usize::MAX / 31, 8)] {
        assert!(band(stride, first, (8, 2)).is_err());
    }
    assert!(band(20, 8, (0, usize::MAX)).is_ok());
    assert!(band(20, 8, (1, usize::MAX)).is_ok());
    assert_eq!(words, [0; 640]);
    let mut buf = vec![0u8; 640];
    deblock_vertical_edge_band_with(
        backend,
        &mut buf,
        20,
        8,
        &edge,
        (1, usize::MAX),
        &[true],
        BitDepth::Eight,
    )
    .unwrap();
    assert_eq!(buf, [0; 640]);
    for (stride, first, bd) in [
        (32, 7, BitDepth::Eight),
        (32, 25, BitDepth::Eight),
        (15, 8, BitDepth::Eight),
        (32, 8, BitDepth::Ten),
    ] {
        assert!(deblock_vertical_edges_with(backend, &mut buf, stride, first, &edge, bd).is_err());
    }
    for (stride, first) in [(32, 7 * 32), (32, 8 * 32 + 29), (32, 13 * 32), (2, 32)] {
        assert!(
            deblock_horizontal_edges_with(backend, &mut buf, stride, first, &edge, BitDepth::Eight)
                .is_err()
        );
    }
    baseline_simd!(simd => {
        let mut noise = Noise(0x5eed);
        let edges: [DeblockEdge; 16] = core::array::from_fn(|_| random_edge(&mut noise, 1023, 8));
        let pack = |field: fn(DeblockEdge) -> u16| u16x16::from_slice(simd, &edges.map(field));
        let mut out = [DeblockEdge::NONE; 16];
        DeblockEdge::from_words(simd, [pack(|e| e.q_thr() as u16), pack(|e| e.side() as u16), pack(|e| (e.max_width_pos() | e.max_width_neg() << 8) as u16), pack(|e| u16::from(e.prev_lossless()) | u16::from(e.curr_lossless()) << 1)], &mut out);
        assert_eq!(out, edges);
    });
}
