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
        let p = POS[noise.below(5) as usize];
        if p <= widest {
            break p;
        }
    };
    let neg = loop {
        let n = NEG[noise.below(6) as usize];
        if n <= pos {
            break n;
        }
    };
    let scale = (max_sample + 1) / 256;
    let lossless = noise.below(6);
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
    let line = |s: &[u16], idx: usize| -> [u16; 16] {
        core::array::from_fn(|i| s[q0 + idx * along + i * across - REACH * across])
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
    let p = DeblockSampleFilter {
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
        deblock_sample_filter(&mut vals, &p).unwrap();
        for (i, v) in vals.into_iter().enumerate() {
            samples[q0 + idx * along + i * across - REACH * across] = v;
        }
    }
    width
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

fn edge_bytes(edge: DeblockEdge) -> [u8; 8] {
    let [q0, q1] = edge.q_thr().to_le_bytes();
    let [s0, s1] = edge.side().to_le_bytes();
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
fn kernel_timing_deblock_edges() {
    time_edges::<u8>(BitDepth::Eight);
    time_edges::<u16>(BitDepth::Ten);
}

fn time_edges<T: ReconSample>(depth: BitDepth) {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    const STRIDE: usize = 32;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    let block: [u16; STRIDE * STRIDE] = core::array::from_fn(|i| {
        let (x, y) = (i % STRIDE, i / STRIDE);
        ((64 + x / 8 + y / 8 + 4 * usize::from(x >= 8) + 4 * usize::from(y >= 8)) as u16)
            << (depth.bits() - 8)
    });
    let source = block.map(|v| T::try_from_u16(v).unwrap());
    let edges = |n, p, l, r| DeblockEdge::new(192, 24, n, p, l, r).unwrap();
    let uniform = [edges(8, 8, false, false); 8];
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
    .map(|(n, p)| edges(n, p, false, false));
    let lossless = core::array::from_fn(|i| edges(8, 8, i % 2 == 0, i % 2 == 1));
    let disabled = [DeblockEdge::NONE; 8];
    for (direction, across, along) in [("horizontal", STRIDE, 1), ("vertical", 1, STRIDE)] {
        let call = if across == STRIDE {
            deblock_horizontal_edges_with
        } else {
            deblock_vertical_edges_with
        };
        let first = REACH * across;
        let native = isa == "avx2";
        for (kind, run) in [
            ("restore", &uniform),
            ("disabled", &disabled),
            ("mixed_restore", &mixed),
            ("lossless_restore", &lossless),
        ] {
            let restore = kind != "disabled";
            let label = format!("recon/deblock_{direction}_{kind}/32/{}bit", depth.bits());
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"stride":{STRIDE},"first":{first},"segments":8,"orientation":"{direction}","case":"{kind}","restore":{restore}}}"#,
                depth.bits(),
                size_of::<T>() * 8,
            );
            let (implementation, source_kind) = if !restore {
                (format!("deblock.{kind}"), KernelSource::Control)
            } else if native {
                (
                    format!("deblock.{direction}.native.avx2"),
                    KernelSource::NativeSimd("avx2"),
                )
            } else {
                (
                    format!("deblock.{direction}.generic.{isa}"),
                    KernelSource::generic(isa),
                )
            };
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &desc,
                    input_fingerprint: fingerprint(
                        block
                            .iter()
                            .flat_map(|&v| v.to_le_bytes())
                            .chain(run.iter().copied().flat_map(edge_bytes)),
                    ),
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    implementation: &implementation,
                    source: source_kind,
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
                    let mut expected = block;
                    for (i, &edge) in run.iter().enumerate() {
                        reference(
                            &mut expected,
                            first + i * LINES * along,
                            across,
                            along,
                            edge,
                            depth,
                        );
                    }
                    assert!(out.iter().map(|&v| v.to_u16()).eq(expected));
                },
            );
        }
    }
}

fn time_deblock<const VERTICAL: bool>() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};

    let (operation, stride, first, live) = if VERTICAL {
        ("vertical-band", 32, 32 + REACH, &[true, false, true][..])
    } else {
        ("horizontal-run", 48, 48 * REACH + 3, &[true][..])
    };
    let (across, along) = if VERTICAL { (1, stride) } else { (stride, 1) };
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    for (depth, storage) in [(BitDepth::Eight, 8), (BitDepth::Ten, 16)] {
        for segments in [5, 9] {
            let max = i32::from(depth.max_sample());
            let mut rng = Noise(0xc924_5241);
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
            for segment in 0..segments {
                for (col, &active) in live.iter().enumerate() {
                    if active {
                        reference(
                            &mut expected,
                            first + LINES * (segment * along + col),
                            across,
                            along,
                            edges[segment * live.len() + col],
                            depth,
                        );
                    }
                }
            }
            assert_ne!(expected, original);
            let runs = (edges.as_slice(), segments, live.len());
            let workload = format!("recon/deblock-{operation}/{}bit/{segments}", depth.bits());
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
            macro_rules! register {
                ($sample:ty, $name:literal, $id:expr, $source:expr, $work:literal, $want:ident, $run:expr) => {{
                    let src: Vec<_> = original.iter().map(|&v| v as $sample).collect();
                    let mut out = vec![0 as $sample; src.len()];
                    checked_case(
                        &format!("{workload}/{}", $name),
                        &Fixture {
                            workload_id: &workload,
                            descriptor: &descriptor($work),
                            input_fingerprint: hash,
                            requested_policy: policy.as_str(),
                            resolved_backend: resolved.name(),
                            implementation: $id,
                            source: $source,
                            production_dispatch: false,
                        },
                        out.as_mut_slice(),
                        |out| {
                            out.copy_from_slice(std::hint::black_box(&src)); // splot-copy-ok: Restore the input band for each deblock call and its copy control.
                            $run(out);
                        },
                        |out, ()| {
                            assert!(out.iter().map(|&v| v.to_u16()).eq($want.iter().copied()))
                        },
                    );
                }};
            }
            let isa = backend.kind().as_str();
            let generic = format!("deblock.{operation}.generic.{isa}");
            macro_rules! portable {
                ($sample:ty) => {{
                    splot_core::with_simd!(backend, simd => register!(
                        $sample, "generic", &generic, KernelSource::generic(isa),
                        "restore-and-filter", expected,
                        |out| {
                            if VERTICAL {
                                band_lanes(simd, out, stride, first, runs, live, max as i16, ramp_step);
                            } else {
                                run_with_simd::<_, _, false>(simd, out, stride, first, runs, max as i16, ramp_step);
                            }
                        }
                    ));
                    register!($sample, "restore", "copy-only", KernelSource::Control,
                        "restore", original, |_| ());
                }};
            }
            #[cfg(target_arch = "x86_64")]
            let native = format!("deblock.{operation}.native.avx2");
            if depth == BitDepth::Eight {
                portable!(u8);
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = backend.avx2_token() {
                    register!(
                        u8,
                        "native",
                        &native,
                        KernelSource::NativeSimd("avx2"),
                        "restore-and-filter",
                        expected,
                        |out| {
                            if VERTICAL {
                                avx2_u8::band(token, out, stride, first, runs, live);
                            } else {
                                avx2_u8::horizontal_run(token, out, stride, first, &edges);
                            }
                        }
                    );
                }
            } else {
                portable!(u16);
                #[cfg(target_arch = "x86_64")]
                if let Some(token) = backend.avx2_token() {
                    register!(
                        u16,
                        "native",
                        &native,
                        KernelSource::NativeSimd("avx2"),
                        "restore-and-filter",
                        expected,
                        |out| {
                            if VERTICAL {
                                band_words_avx2(token, out, stride, first, runs, live, max as i16);
                            } else {
                                words_avx2::<false>(token, out, stride, first, runs, max as i16);
                            }
                        }
                    );
                }
            }
        }
    }
}

fn check_portable(
    orig: &[u16],
    stride: usize,
    first: usize,
    edges: &[DeblockEdge],
    vertical: bool,
    bd: BitDepth,
) {
    let max = bd.max_sample() as i16;
    #[cfg(target_arch = "x86_64")]
    let Some(simd) = fearless_simd::Level::baseline().as_sse4_2() else {
        return;
    };
    #[cfg(target_arch = "aarch64")]
    let Some(simd) = fearless_simd::Level::baseline().as_neon() else {
        return;
    };
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let simd = fearless_simd::Fallback::new();
    for (idx, chunk) in edges.as_chunks::<SEGMENTS>().0.iter().enumerate() {
        let start = if vertical {
            first + idx * LANES * stride
        } else {
            first + idx * LANES
        };
        let mut port = orig.to_vec(); // splot-copy-ok: per-path test copies
        let mut disp = orig.to_vec(); // splot-copy-ok: per-path test copies
        if vertical {
            portable_chunk::<_, u16, true>(
                simd,
                &mut port,
                stride,
                start,
                chunk,
                max,
                portable::ramp_step,
            );
            dispatch_u16_chunk::<true>(crate::test_backend(), &mut disp, stride, start, chunk, max);
        } else {
            portable_chunk::<_, u16, false>(
                simd,
                &mut port,
                stride,
                start,
                chunk,
                max,
                portable::ramp_step,
            );
            dispatch_u16_chunk::<false>(
                crate::test_backend(),
                &mut disp,
                stride,
                start,
                chunk,
                max,
            );
        }
        assert_eq!(port, disp);
        if bd == BitDepth::Eight {
            let mut narrow: Vec<u8> = orig.iter().map(|&v| v as u8).collect();
            if vertical {
                portable_chunk::<_, u8, true>(
                    simd,
                    &mut narrow,
                    stride,
                    start,
                    chunk,
                    max,
                    portable::ramp_step,
                );
            } else {
                portable_chunk::<_, u8, false>(
                    simd,
                    &mut narrow,
                    stride,
                    start,
                    chunk,
                    max,
                    portable::ramp_step,
                );
            }
            assert!(narrow.iter().zip(&port).all(|(&a, &b)| u16::from(a) == b));
        }
    }
}

fn check_runs(bd: BitDepth, seed: u64, widths: &mut [usize; REACH + 1]) {
    let (max, mut noise) = (i32::from(bd.max_sample()), Noise(seed));
    for n in [1, 2, 3, 4, 5, 7, 8, 9, 12, 16, 17, 23] {
        for vertical in [true, false] {
            let widest = POS[noise.below(5) as usize];
            let edges: Vec<_> = (0..n)
                .map(|_| random_edge(&mut noise, max, widest))
                .collect();
            let (stride, rows) = if vertical {
                (24 + noise.below(9) as usize, n * LINES + 2)
            } else {
                (n * LINES + 3 + noise.below(5) as usize, 18)
            };
            let mut orig = plane(&mut noise, stride * rows, max);
            if seed.is_multiple_of(4) {
                for v in &mut orig {
                    *v = if i32::from(*v) > max / 2 {
                        max as u16
                    } else {
                        0
                    };
                }
            }
            let first = if vertical {
                stride + REACH + noise.below((stride - 2 * REACH + 1) as u64) as usize
            } else {
                REACH * stride + noise.below((stride - n * LINES + 1) as u64) as usize
            };
            let mut exp = orig.clone();
            for (k, &e) in edges.iter().enumerate() {
                let (q0, ac, al) = if vertical {
                    (first + k * LINES * stride, 1, stride)
                } else {
                    (first + k * LINES, stride, 1)
                };
                widths[reference(&mut exp, q0, ac, al, e, bd)] += 1;
            }
            let mut wide = orig.clone();
            if vertical {
                deblock_vertical_edges::<u16>(&mut wide, stride, first, &edges, bd).unwrap();
            } else {
                deblock_horizontal_edges::<u16>(&mut wide, stride, first, &edges, bd).unwrap();
            }
            assert_eq!(wide, exp);
            if vertical {
                let es = 4;
                let grid: Vec<_> = (0..n * es)
                    .map(|at| match at % es {
                        0 => edges[at / es],
                        3 => DeblockEdge::NONE,
                        _ => random_edge(&mut noise, max, 8),
                    })
                    .collect();
                let room = (stride - REACH - first % stride) / LINES + 1;
                let live = &[true, false, true][..room.min(3)];
                let mut ref_band = orig.clone();
                for k in 0..n {
                    for (col, _) in live.iter().enumerate().filter(|(_, l)| **l) {
                        reference(
                            &mut ref_band,
                            first + LINES * col + k * LINES * stride,
                            1,
                            stride,
                            grid[col + k * es],
                            bd,
                        );
                    }
                }
                let mut band = orig.clone();
                deblock_vertical_edge_band_with(
                    crate::test_backend(),
                    &mut band,
                    stride,
                    first,
                    &grid,
                    (n, es),
                    live,
                    bd,
                )
                .unwrap();
                assert_eq!(band, ref_band);
                if bd == BitDepth::Eight {
                    let mut narrow: Vec<u8> = orig.iter().map(|&v| v as u8).collect();
                    deblock_vertical_edge_band_with(
                        crate::test_backend(),
                        &mut narrow,
                        stride,
                        first,
                        &grid,
                        (n, es),
                        live,
                        bd,
                    )
                    .unwrap();
                    assert!(
                        narrow
                            .iter()
                            .map(|&v| u16::from(v))
                            .eq(ref_band.iter().copied())
                    );
                }
            }
            if bd == BitDepth::Eight {
                let mut narrow: Vec<u8> = orig.iter().map(|&v| v as u8).collect();
                if vertical {
                    deblock_vertical_edges::<u8>(&mut narrow, stride, first, &edges, bd).unwrap();
                } else {
                    deblock_horizontal_edges::<u8>(&mut narrow, stride, first, &edges, bd).unwrap();
                }
                assert!(narrow.iter().map(|&v| u16::from(v)).eq(exp.iter().copied()));
            }
            check_portable(&orig, stride, first, &edges, vertical, bd);
        }
    }
}

#[test]
fn edge_runs_and_still_chunks_match_spec_primitives() {
    for bd in [BitDepth::Eight, BitDepth::Ten] {
        let mut widths = [0; REACH + 1];
        for seed in 1..400 {
            check_runs(bd, seed, &mut widths);
        }
        assert!(WIDTHS.iter().all(|&w| widths[w] > 20), "{widths:?}");

        let (max, scale) = (
            i32::from(bd.max_sample()),
            if bd == BitDepth::Eight { 1 } else { 4 },
        );
        for stepped in [0, 1, 16] {
            for vertical in [true, false] {
                let (mut noise, count) = (Noise(0x57111 + stepped as u64), 16);
                let edges: Vec<_> = (0..count)
                    .map(|_| random_edge(&mut noise, max, 8))
                    .collect();
                let (stride, rows, first) = if vertical {
                    (40, count * LINES + 2, 40 + 16)
                } else {
                    (count * LINES + 20, 18, REACH * (count * LINES + 20) + 8)
                };
                let orig: Vec<u16> = (0..stride * rows)
                    .map(|i| {
                        let (x, y) = (i % stride, i / stride);
                        let (ac, al) = if vertical {
                            (x as i32 - 16, y)
                        } else {
                            (y as i32 - REACH as i32, x)
                        };
                        let step = if al / LINES < stepped && ac >= 0 {
                            9
                        } else {
                            0
                        };
                        ((100 + step + (al % 2) as i32) * scale) as u16
                    })
                    .collect();
                let mut exp = orig.clone();
                for (k, &e) in edges.iter().enumerate() {
                    let (q0, ac, al) = if vertical {
                        (first + k * LINES * stride, 1, stride)
                    } else {
                        (first + k * LINES, stride, 1)
                    };
                    reference(&mut exp, q0, ac, al, e, bd);
                }
                let mut wide = orig.clone();
                if vertical {
                    deblock_vertical_edges::<u16>(&mut wide, stride, first, &edges, bd).unwrap();
                } else {
                    deblock_horizontal_edges::<u16>(&mut wide, stride, first, &edges, bd).unwrap();
                }
                assert_eq!(wide, exp);
                if bd == BitDepth::Eight {
                    let mut narrow: Vec<u8> = orig.iter().map(|&v| v as u8).collect();
                    if vertical {
                        deblock_vertical_edges::<u8>(&mut narrow, stride, first, &edges, bd)
                            .unwrap();
                    } else {
                        deblock_horizontal_edges::<u8>(&mut narrow, stride, first, &edges, bd)
                            .unwrap();
                    }
                    assert!(narrow.iter().map(|&v| u16::from(v)).eq(exp.iter().copied()));
                }
            }
        }
    }
}

#[test]
fn small_step_packing_bounds_and_from_words_invariants() {
    for (&neg, &pos) in NEG.iter().flat_map(|n| POS.iter().map(move |p| (n, p))) {
        if neg > pos {
            continue;
        }
        for (a, b) in (-8..=8).flat_map(|a| (-2..=2).map(move |b| (a, b))) {
            if i32::abs(a + 3 * b) > 2 {
                continue;
            }
            let mut line = [512u16; 16];
            (line[REACH], line[REACH + 1]) = ((512 + b) as u16, (512 - a) as u16);
            let before = line;
            let p = DeblockSampleFilter {
                boundary: REACH,
                q_thr: 700,
                max_width_neg: neg,
                max_width_pos: pos,
                q_thresh_mult: Q_THRESH_MULTS[neg.max(pos) - 1],
                w_mult_neg: W_MULT[neg - 1],
                w_mult_pos: W_MULT[pos - 1],
                prev_lossless: false,
                curr_lossless: false,
                bit_depth: BitDepth::Ten,
            };
            deblock_sample_filter(&mut line, &p).unwrap();
            assert_eq!(line, before);
        }
    }

    assert_eq!(
        DeblockEdge::new(0, 9, 1, 1, false, false),
        Some(DeblockEdge::NONE)
    );
    assert_eq!(
        DeblockEdge::new(9, 0, 3, 3, false, false),
        Some(DeblockEdge::NONE)
    );
    for bad in [
        (9, 9, 2, 2),
        (9, 9, 4, 3),
        (9, 9, 5, 6),
        (MAX_Q_THR + 1, 9, 1, 1),
        (9, MAX_SIDE + 1, 1, 1),
        (-1, 9, 1, 1),
    ] {
        assert!(DeblockEdge::new(bad.0, bad.1, bad.2, bad.3, false, false).is_none());
    }
    let e = DeblockEdge::new(120, 52, 6, 8, true, false).unwrap();
    assert_eq!(
        (
            e.q_thr(),
            e.side(),
            e.max_width_neg(),
            e.max_width_pos(),
            e.prev_lossless(),
            e.curr_lossless()
        ),
        (120, 52, 6, 8, true, false)
    );

    let edge = [DeblockEdge::new(9, 9, 1, 1, false, false).unwrap()];
    let (mut s8, mut s16) = (vec![0u8; 32 * 20], vec![0u16; 32 * 20]);
    assert!(deblock_vertical_edges(&mut s8, 32, 8, &edge, BitDepth::Eight).is_ok());
    assert!(deblock_vertical_edges(&mut s16, 32, 8, &edge, BitDepth::Ten).is_ok());
    assert!(deblock_horizontal_edges(&mut s8, 32, 8 * 32, &edge, BitDepth::Eight).is_ok());
    for (st, first, bd) in [
        (32, 7, BitDepth::Eight),
        (32, 25, BitDepth::Eight),
        (15, 8, BitDepth::Eight),
        (32, 32 * 17 + 8, BitDepth::Eight),
        (32, 8, BitDepth::Ten),
    ] {
        assert!(deblock_vertical_edges(&mut s8, st, first, &edge, bd).is_err());
    }
    for (st, first) in [(32, 7 * 32), (32, 8 * 32 + 29), (32, 13 * 32), (2, 32)] {
        assert!(deblock_horizontal_edges(&mut s8, st, first, &edge, BitDepth::Eight).is_err());
    }

    baseline_simd!(simd => {
        let mut noise = Noise(0x5eed);
        for _ in 0..64 {
            let edges: [DeblockEdge; 16] = core::array::from_fn(|_| random_edge(&mut noise, 1023, 8));
            let f = |w: fn(DeblockEdge) -> u16| u16x16::from_slice(simd, &edges.map(w));
            let mut out = [DeblockEdge::NONE; 16];
            DeblockEdge::from_words(
                simd,
                [
                    f(|e| e.q_thr() as u16),
                    f(|e| e.side() as u16),
                    f(|e| (e.max_width_pos() | e.max_width_neg() << 8) as u16),
                    f(|e| u16::from(e.prev_lossless()) | u16::from(e.curr_lossless()) << 1),
                ],
                &mut out,
            );
            assert_eq!(out, edges);
        }
        let over = u16x16::splat(simd, 0xffff);
        let mut cl = [DeblockEdge::NONE; 16];
        DeblockEdge::from_words(simd, [over, over, u16x16::splat(simd, 0x0808), over], &mut cl);
        assert_eq!((cl[0].q_thr(), cl[0].side(), cl[0].max_width_pos(), cl[0].max_width_neg(), cl[0].prev_lossless() && cl[0].curr_lossless()), (700, 4095, 8, 8, true));
    });
}
