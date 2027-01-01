// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(target_arch = "x86_64")]
use super::super::avx2 as native;
#[cfg(target_arch = "aarch64")]
use super::super::neon as native;
use super::super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use crate::subpel_mc::InterpolationFilter::{Bilinear, EightTap, EightTapSharp, EightTapSmooth};
use crate::subpel_mc::tests::{
    blend_compound_average_weighted_sample, full_pel_params, reference_subpel,
    reference_subpel_compound,
};
use crate::subpel_mc::{InterpolationFilter, portable};
use crate::{BitDepth, SubpelPredictParams};
use std::{fmt::Debug, hint::black_box};

const SIDE: usize = 64;
const WINDOW_TAIL: usize = 16;
const DEPTH: BitDepth = BitDepth::Ten;
const MAX: u16 = DEPTH.max_sample();
const WORD_GUARD: u16 = u16::MAX;
const PREP_GUARD: i32 = i32::MIN;
const SEED: u32 = 0xfe13_1aa0;
const WEIGHT: i16 = 11;
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const BOUNDS: [i32; 4] = [0, 0, SIDE as i32 - 1, SIDE as i32 - 1];
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const CLIP: (i32, u16) = (WEIGHT as i32, MAX);

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_word_interpolation() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let isa = backend.name();
    let mut seed = SEED;
    let padded: [u16; SIDE * SIDE + WINDOW_TAIL] = std::array::from_fn(|i| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        match i % 17 {
            0 => 0,
            1 => MAX,
            _ => ((seed >> 16) as u16) & MAX,
        }
    });
    let input = &padded[..SIDE * SIDE];
    let fix = Fixture {
        workload_id: "",
        descriptor: "",
        input_fingerprint: fingerprint(u16_bytes(input)),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "",
        source: KernelSource::generic(isa),
        production_dispatch: false,
    };
    register_prediction(
        "dispatch",
        &Fixture {
            source: KernelSource::Composite,
            production_dispatch: true,
            ..fix
        },
        input,
        "subpel.word.predict",
        (4, true),
        |blk, sink| block::kernels(resolved, blk, sink, None),
    );
    register_prediction(
        "shared",
        &fix,
        input,
        &format!("subpel.word.predict-staged.{isa}"),
        (4, true),
        |blk, sk| crate::subpel_mc::block::portable(backend, blk, sk, None),
    );
    register_pair(
        "shared",
        &fix,
        input,
        &format!("subpel.word.compound-u16.{isa}"),
        |blks, out, st, stg| {
            portable::compound_u16(backend, blks, i32::from(WEIGHT), MAX, stg, out, st);
        },
    );
    #[cfg(target_arch = "aarch64")]
    let native_tok = backend.neon_token().map(|tok| ("neon", tok));
    #[cfg(target_arch = "x86_64")]
    let native_tok = backend.avx2_token().map(|tok| ("avx2", tok));
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    if let Some((nisa, tok)) = native_tok {
        let nfix = Fixture {
            source: KernelSource::NativeSimd(nisa),
            ..fix
        };
        register_prediction(
            nisa,
            &nfix,
            input,
            &format!("subpel.word.predict-lanes.{nisa}"),
            (4, cfg!(not(target_arch = "x86_64"))),
            |blk, sk| native::predict(tok, blk, sk),
        );
        register_pair(
            nisa,
            &nfix,
            input,
            &format!("subpel.word.compound-cell.{nisa}"),
            |blks, out, st, _| native::compound_cell(tok, blks, CLIP, out, st),
        );
        for &case in CELL_CASES {
            let register = |samples: &[u16]| {
                register_cell_routes(
                    nisa,
                    case,
                    &nfix,
                    samples,
                    |vs, ws, out, st| {
                        native::compound_windows(tok, vs, ws, [BOUNDS; 2], CLIP, out, st)
                    },
                    |pls, sh, cells| native::program(tok, pls, sh, cells, CLIP),
                );
            };
            register(&padded);
            #[cfg(target_arch = "aarch64")]
            register(input);
        }
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = resolved.avx512_v4() {
        let v4fix = Fixture {
            source: KernelSource::NativeSimd("avx512"),
            ..fix
        };
        register_prediction(
            "avx512",
            &v4fix,
            input,
            "subpel.word.predict-lanes.avx512",
            (16, true),
            |blk, sk| assert!(crate::avx512_v4::subpel_u16_predict(v4, blk, sk)),
        );
    }
}

fn u16_bytes(s: &[u16]) -> impl Iterator<Item = u8> + '_ {
    s.iter().flat_map(|v| v.to_le_bytes())
}

#[cfg(target_arch = "aarch64")]
#[test]
fn word_filter_phases_match_the_oracle() {
    let t = crate::test_backend().neon_token().unwrap();
    let input: Vec<_> = (0..SIDE * SIDE)
        .map(|i| ((i * 73 + i / SIDE * 29) as u16) & MAX)
        .collect();
    for flt in [EightTap, EightTapSmooth, EightTapSharp, Bilinear] {
        for [w, h] in [[4, 4], [4, 8], [8, 4], [8, 8]] {
            for phase in 1..256 {
                let p = params(
                    flt,
                    [w, h],
                    [12, 12],
                    [(phase % 16) << 6, (phase / 16) << 6],
                );
                let b = block(&input, &p);
                let mut out = [WORD_GUARD; 64];
                native::predict(
                    t,
                    &b,
                    &mut Sink::PutWide {
                        output: &mut out,
                        stride: w,
                        max: MAX,
                    },
                );
                assert_eq!(&out[..w * h], reference_subpel(&input, SIDE, SIDE, &p));
                assert!(out[w * h..].iter().all(|&v| v == WORD_GUARD));
                if w == h {
                    out.fill(WORD_GUARD);
                    let second = params(flt, [w, h], [21, 19], [576, 384]);
                    native::compound_cell(t, [&b, &block(&input, &second)], CLIP, &mut out, w);
                    assert_eq!(
                        &out[..w * h],
                        blend(prep(&input, &p).into_iter(), prep(&input, &second))
                    );
                    assert!(out[w * h..].iter().all(|&v| v == WORD_GUARD));
                }
            }
        }
    }
}

fn pos(prm: &SubpelPredictParams) -> [i32; 2] {
    [prm.start_x, prm.start_y]
}

fn params(
    flt: InterpolationFilter,
    [bw, bh]: [usize; 2],
    [px, py]: [i32; 2],
    [dx, dy]: [i32; 2],
) -> SubpelPredictParams {
    let mut prm = full_pel_params(flt, bw, bh, px, py, SIDE as i32, SIDE as i32);
    (prm.start_x, prm.start_y, prm.bit_depth) = (prm.start_x + dx, prm.start_y + dy, DEPTH);
    prm
}

fn block<'a>(input: &'a [u16], prm: &SubpelPredictParams) -> Block<'a, u16> {
    let lim = SIDE as i32 - 1;
    let win = Window::new(prm.interp, prm.w, prm.h, pos(prm));
    let org = win
        .origin([SIDE, SIDE, SIDE, input.len()], [0, 0, lim, lim])
        .unwrap();
    win.block(input, SIDE, org)
}

fn prep(input: &[u16], prm: &SubpelPredictParams) -> Vec<i32> {
    reference_subpel_compound(input, SIDE, SIDE, prm)
}

fn blend(first: impl Iterator<Item = i32>, second: Vec<i32>) -> Vec<u16> {
    first
        .zip(second)
        .map(|(p0, p1)| blend_compound_average_weighted_sample(p0, p1, DEPTH, WEIGHT))
        .collect()
}

fn register_prediction(
    var: &str,
    base: &Fixture<'_>,
    input: &[u16],
    pred_id: &str,
    (min_width, wide_sinks): (usize, bool),
    mut predict: impl FnMut(&Block<'_, u16>, &mut Sink<'_>),
) {
    for (dir, shape, flt, ph) in [
        ("horizontal", [4, 8], EightTapSmooth, [320, 0]),
        ("vertical", [8, 8], EightTap, [0, 640]),
        ("horizontal", [16, 8], EightTapSmooth, [320, 0]),
        ("vertical", [16, 8], EightTap, [0, 640]),
        ("horizontal-bilinear", [4, 8], Bilinear, [320, 0]),
        ("horizontal-bilinear", [8, 8], Bilinear, [320, 0]),
        ("horizontal", [8, 8], EightTap, [320, 0]),
        ("horizontal-sharp", [8, 8], EightTapSharp, [320, 0]),
        ("vertical-bilinear", [4, 8], Bilinear, [0, 640]),
        ("vertical", [4, 4], EightTap, [0, 640]),
        ("vertical", [4, 8], EightTap, [0, 640]),
        ("vertical-sharp", [4, 8], EightTapSharp, [0, 640]),
        ("vertical-bilinear", [8, 8], Bilinear, [0, 640]),
        ("vertical-smooth", [8, 8], EightTapSmooth, [0, 640]),
        ("vertical-sharp", [8, 8], EightTapSharp, [0, 640]),
        ("bilinear", [4, 8], Bilinear, [384, 640]),
        ("two-pass", [4, 4], EightTap, [320, 640]),
        ("two-pass", [4, 8], EightTap, [320, 640]),
        ("two-pass", [8, 4], EightTap, [320, 640]),
        ("two-pass", [8, 8], EightTap, [320, 640]),
        ("two-pass", [16, 8], EightTap, [320, 640]),
        ("two-pass", [16, 16], EightTapSharp, [320, 640]),
        ("smooth", [8, 8], EightTapSmooth, [320, 640]),
        ("smooth", [8, 16], EightTapSmooth, [320, 512]),
        ("sharp", [4, 8], EightTapSharp, [320, 640]),
        ("sharp", [8, 8], EightTapSharp, [320, 640]),
        ("sharp", [32, 32], EightTapSharp, [320, 640]),
        ("horizontal-bilinear", [32, 16], Bilinear, [320, 0]),
        ("vertical-bilinear", [32, 16], Bilinear, [0, 640]),
        ("bilinear", [32, 16], Bilinear, [384, 640]),
    ] {
        if shape[0] < min_width {
            continue;
        }
        let ([bw, bh], prm) = (shape, params(flt, shape, [12, 12], ph));
        let (blk, wl) = (
            block(input, &prm),
            format!("subpel/10/{bw}x{bh}/{dir}/word"),
        );
        let fix = Fixture {
            implementation: pred_id,
            ..*base
        };
        let first = SubpelPredictParams {
            start_x: prm.start_x + 2048,
            start_y: prm.start_y + 1088,
            ..prm
        };
        let case = WordCase(var, &wl, shape, flt);
        let p = [pos(&prm)];
        case.check(
            "put",
            &fix,
            &p,
            WORD_GUARD,
            None,
            |output, stride| {
                predict(
                    black_box(&blk),
                    &mut Sink::PutWide {
                        output,
                        stride,
                        max: MAX,
                    },
                );
            },
            || (reference_subpel(input, SIDE, SIDE, &prm), ()),
        );
        if wide_sinks {
            case.check(
                "prep",
                &fix,
                &p,
                PREP_GUARD,
                None,
                |output, stride| {
                    predict(
                        black_box(&blk),
                        &mut Sink::Prep {
                            output,
                            stride,
                            max: MAX,
                        },
                    );
                },
                || (prep(input, &prm), ()),
            );
        }
        let narrow = |v: i32| (v - crate::subpel_mc::COMPOUND_BIAS_10BIT) as i16;
        case.check(
            "prep-narrow",
            &fix,
            &p,
            i16::MIN,
            None,
            |output, stride| predict(black_box(&blk), &mut Sink::PrepNarrow { output, stride }),
            || (prep(input, &prm).into_iter().map(narrow).collect(), ()),
        );
        macro_rules! average {
            ($name:literal, $sink:ident, $pack:expr) => {
                if selected_case(&format!(concat!("{}/", $name, "/{}"), wl, var)) {
                    let first_samples = prep(input, &first);
                    let p0 = $pack(&first_samples);
                    let fp = fingerprint(
                        u16_bytes(input).chain(p0.iter().flat_map(|v| v.to_le_bytes())),
                    );
                    let afix = Fixture {
                        input_fingerprint: fp,
                        ..fix
                    };
                    case.check(
                        $name,
                        &afix,
                        &[pos(&first), p[0]],
                        WORD_GUARD,
                        Some(WEIGHT),
                        |output, stride| {
                            predict(
                                black_box(&blk),
                                &mut Sink::$sink {
                                    pred0: black_box(&p0),
                                    forward: i32::from(WEIGHT),
                                    output,
                                    stride,
                                    max: MAX,
                                },
                            )
                        },
                        || (blend(first_samples.iter().copied(), prep(input, &prm)), ()),
                    );
                }
            };
        }
        if wide_sinks {
            average!("average-weighted", AverageWide, std::convert::identity);
        }
        average!(
            "average-weighted-narrow",
            AverageWideNarrow,
            |p: &[i32]| p.iter().copied().map(narrow).collect::<Vec<_>>()
        );
    }
}

const FRACTIONAL: [[i32; 2]; 2] = [[320, 640], [192, 384]];
type CellCase = (&'static str, usize, InterpolationFilter, [[i32; 2]; 2]);
const CELL_CASES: &[CellCase] = &[
    ("integer", 4, EightTap, [[0, 0]; 2]),
    ("integer", 8, EightTap, [[0, 0]; 2]),
    ("fractional", 4, EightTap, FRACTIONAL),
    ("fractional", 8, EightTap, FRACTIONAL),
    ("sharp", 8, EightTapSharp, FRACTIONAL),
    ("smooth", 8, EightTapSmooth, [[320, 640], [192, 512]]),
    ("horizontal", 4, EightTap, [[320, 0], [192, 0]]),
    ("vertical", 4, EightTap, [[0, 640], [0, 384]]),
    ("horizontal", 8, EightTapSharp, [[320, 0], [192, 0]]),
    ("vertical", 8, EightTapSharp, [[0, 640], [0, 384]]),
    ("vertical-regular", 8, EightTap, [[0, 640], [0, 384]]),
    ("short", 8, EightTapSmooth, [[320, 0], [0, 384]]),
    ("mixed", 8, EightTapSmooth, [[64, 640], [192, 64]]),
    ("bilinear", 4, Bilinear, [[320, 640], [0, 384]]),
    ("bilinear", 8, Bilinear, [[320, 640], [0, 384]]),
];

fn register_pair(
    var: &str,
    base: &Fixture<'_>,
    input: &[u16],
    pair_id: &str,
    mut pair: impl FnMut([&Block<'_, u16>; 2], &mut [u16], usize, &mut [i16]),
) {
    for &(ph, size, flt, offs) in CELL_CASES {
        let shape = [size; 2];
        let (lhs, rhs) = (
            params(flt, shape, [12, 12], offs[0]),
            params(flt, shape, [16, 20], offs[1]),
        );
        let blks = [block(input, &lhs), block(input, &rhs)];
        assert!(
            blks.iter()
                .all(|blk| is_cell(blk.w, blk.h, blk.horizontal, blk.vertical))
        );
        let lens = blks.each_ref().map(block::stage_needed);
        let mut stg = vec![0; lens[0].max(lens[1])];
        let wl = format!("subpel/10/{size}x{size}/word-compound-cell/{ph}");
        WordCase(var, &wl, shape, flt).check(
            "",
            &Fixture {
                implementation: pair_id,
                ..*base
            },
            &[pos(&lhs), pos(&rhs)],
            WORD_GUARD,
            Some(WEIGHT),
            |out, st| pair(black_box(blks.each_ref()), out, st, &mut stg),
            || (blend(prep(input, &lhs).into_iter(), prep(input, &rhs)), ()),
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn register_cell_routes(
    var: &str,
    (ph, size, flt, [a, b]): CellCase,
    base: &Fixture<'_>,
    input: &[u16],
    mut window: impl FnMut([&PlaneSlice<'_, u16>; 2], &[Window; 2], &mut [u16], usize) -> bool,
    mut program: impl FnMut(&mut [Option<Plane<'_, '_, u16>>; 2], &Shape, &[Cell]) -> Written,
) {
    let tight = input.len() == SIDE * SIDE;
    let with_interior = !tight && matches!(ph, "fractional" | "sharp");
    let input = if with_interior {
        &input[..SIDE * SIDE]
    } else {
        input
    };
    let view = PlaneSlice::from_strided(input, SIDE, SIDE, SIDE).unwrap();
    let samples = |[lhs, rhs]: &[SubpelPredictParams; 2]| {
        blend(prep(input, lhs).into_iter(), prep(input, rhs))
    };
    let rhs = if with_interior {
        [16, 20]
    } else {
        [SIDE as i32 - 2; 2]
    };
    let clamped = [
        params(flt, [size; 2], [-2, 12], a),
        params(flt, [size; 2], rhs, b),
    ];
    let wins = clamped.map(|prm| Window::new(flt, size, size, pos(&prm)));
    assert!(wins[0].origin(view.geometry(), BOUNDS).is_none());
    assert_eq!(
        wins[1].origin(view.geometry(), BOUNDS).is_some(),
        with_interior
    );
    let mut label = format!("subpel/10/{size}x{size}/word-compound-windows/clamped");
    if tight {
        label.push_str("-tight");
    }
    if ph != "fractional" {
        label.push('-');
        label.push_str(ph);
    }
    WordCase(var, &label, [size; 2], flt).check(
        "",
        &Fixture {
            implementation: &format!("subpel.word.compound-windows.{var}"),
            input_fingerprint: fingerprint(u16_bytes(input)),
            ..*base
        },
        &clamped.each_ref().map(pos),
        WORD_GUARD,
        Some(WEIGHT),
        |out, st| window([&view; 2], black_box(&wins), out, st),
        || (samples(&clamped), true),
    );
    if !with_interior {
        return;
    }
    let interior = [
        params(flt, [size; 2], [8, 12], [576, 384]),
        params(flt, [size; 2], [16, 20], [128, 512]),
    ];
    let starts = [clamped, interior].map(|pr| pr.each_ref().map(pos));
    let cells = [
        ([0, 0], starts[0].map(|st| (st, BOUNDS))),
        ([0, size as u32], starts[1].map(|st| (st, BOUNDS))),
    ];
    let cell_bytes = cells
        .iter()
        .flat_map(|(cp, ..)| cp.iter().flat_map(|v| v.to_le_bytes()));
    let fp = fingerprint(u16_bytes(input).chain(cell_bytes));
    let frame = (size == 4).then_some((SIDE, SIDE));
    let key = (usize::from(flt.pass_index(size as u32)), size, frame);
    WordCase(
        var,
        if frame.is_some() {
            "subpel/10/8x4/word-compound-program/two-cells-masked"
        } else if flt == EightTapSharp {
            "subpel/10/16x8/word-compound-program/two-cells-sharp"
        } else {
            "subpel/10/16x8/word-compound-program/two-cells"
        },
        [2 * size, size],
        flt,
    )
    .check(
        "",
        &Fixture {
            implementation: &format!("subpel.word.compound-program.{var}"),
            input_fingerprint: fp,
            ..*base
        },
        starts.as_flattened(),
        WORD_GUARD,
        Some(WEIGHT),
        |out, st| {
            program(
                &mut [Some(([&view; 2], out, st)), None],
                &key,
                black_box(&cells),
            )
        },
        || {
            let (mut lhs, rhs) = (samples(&clamped), samples(&interior));
            if frame.is_some() {
                let second = samples(&[clamped[1]; 2]);
                for (row, only) in lhs.chunks_exact_mut(size).zip(second.chunks_exact(size)) {
                    [row[0], row[1]] = [only[0], only[1]];
                }
            }
            let px = lhs
                .chunks_exact(size)
                .zip(rhs.chunks_exact(size))
                .flat_map(|(r0, r1)| r0.iter().chain(r1).copied())
                .collect();
            (px, [[3, 0, 0, 0], [0; 4]])
        },
    );
}

struct WordCase<'a>(&'a str, &'a str, [usize; 2], InterpolationFilter);

impl WordCase<'_> {
    fn check<O: Copy + Eq + Debug + Into<i32>, R: Eq + Debug>(
        &self,
        sink: &str,
        fix: &Fixture<'_>,
        positions: &[[i32; 2]],
        guard: O,
        weight: Option<i16>,
        mut run: impl FnMut(&mut [O], usize) -> R,
        expected: impl FnOnce() -> (Vec<O>, R),
    ) {
        let with_sink = (!sink.is_empty()).then(|| format!("{}/{sink}", self.1));
        let wl = with_sink.as_deref().unwrap_or(self.1);
        let label = format!("{wl}/{}", self.0);
        if !selected_case(&label) {
            return;
        }
        let ([bw, bh], st) = (self.2, self.2[0] + 3);
        let area = bh * st;
        let wt_s = weight.map_or_else(String::new, |wt| format!(r#","forward_weight":{wt}"#));
        let pos_s = if let [one] = positions {
            format!("{one:?}")
        } else {
            format!("{positions:?}")
        };
        let sk_s = if sink.is_empty() {
            String::new()
        } else {
            format!(r#","sink":"{sink}""#)
        };
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":10,"shape":[{bw},{bh}],"source_shape":[{SIDE},{SIDE}],"source_stride":{SIDE},"filter":"{:?}","positions_q10":{pos_s},"destination_stride":{st},"destination_offset":1,"seed":{SEED},"guard":{},"pixels_per_call":{}{sk_s}{wt_s}}}"#,
            self.3,
            guard.into(),
            bw * bh
        );
        let case_fix = Fixture {
            workload_id: wl,
            descriptor: &desc,
            ..*fix
        };
        checked_case(
            &label,
            &case_fix,
            &mut vec![guard; area + 2][..],
            |dst| run(&mut dst[1..], st),
            |dst, res| {
                let (pixels, exp_res) = expected();
                assert_eq!((res, dst[0]), (exp_res, guard), "{label}");
                let mut dense = pixels.into_iter();
                for (idx, &act) in dst[1..].iter().enumerate() {
                    let want = if idx < area && idx % st < bw {
                        dense.next().unwrap()
                    } else {
                        guard
                    };
                    assert_eq!(act, want, "{label}: storage offset {}", idx + 1);
                }
            },
        );
    }
}
