// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    BitDepth, InterpolationFilter, blend_compound_average_weighted_sample,
    block::{Block, Sink, Window},
    full_pel_params, lcg, reference_subpel, reference_subpel_compound,
};
#[cfg(target_arch = "aarch64")]
use super::{eight_bit::neon, rows::Put};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
#[cfg(target_arch = "aarch64")]
use fearless_simd::Neon;
#[cfg(target_arch = "aarch64")]
use neon::dot::{FamilyInfo, family_info, for_each_registered};
use std::{fmt::Debug, hint::black_box, ops::BitXor};
#[cfg(target_arch = "x86_64")]
mod x86;

const SOURCE: usize = 64;
const BYTE_GUARD: u8 = 0xa5;
const FORWARD: i32 = 8;
const BOUNDS: [i32; 4] = [0, 0, SOURCE as i32 - 1, SOURCE as i32 - 1];
const GEOMETRY: [usize; 4] = [SOURCE, SOURCE, SOURCE, SOURCE * SOURCE];
const SECOND_X: i32 = 128;

fn guarded<T: Copy>(
    bw: usize,
    bh: usize,
    stride: usize,
    guard: T,
    samples: impl Iterator<Item = T>,
) -> Vec<T> {
    let mut out = vec![guard; 2 + bh * stride];
    out[1..]
        .chunks_mut(stride)
        .take(bh)
        .flat_map(|row| &mut row[..bw])
        .zip(samples)
        .for_each(|(dst, val)| *dst = val);
    out
}

struct MotionCase<'a> {
    label: &'a str,
    direction: &'a str,
    filter: &'a str,
    phase: [i32; 2],
    second_x: i32,
    forward: i32,
    dimensions: [usize; 2],
    stride: usize,
    signature: u64,
    policy: &'a str,
    backend: &'a str,
}

impl MotionCase<'_> {
    fn pixels(&self, pixels: &[u16]) -> Vec<u8> {
        let [bw, bh] = self.dimensions;
        guarded(
            bw,
            bh,
            self.stride,
            BYTE_GUARD,
            pixels.iter().map(|&v| u8::try_from(v).unwrap()),
        )
    }

    fn compound_pixels(&self, preds: [&[i32]; 2]) -> Vec<u8> {
        let ([bw, bh], fwd) = (self.dimensions, self.forward as i16);
        let iter = preds[0].iter().zip(preds[1]).map(|(&lhs, &rhs)| {
            u8::try_from(blend_compound_average_weighted_sample(
                lhs,
                rhs,
                BitDepth::Eight,
                fwd,
            ))
            .unwrap()
        });
        guarded(bw, bh, self.stride, BYTE_GUARD, iter)
    }

    #[cfg(target_arch = "aarch64")]
    fn check<T: Copy + Debug + Eq + From<u8> + BitXor<Output = T>, R: Debug + Eq>(
        &self,
        op: &str,
        (var, info, dispatch): (&str, FamilyInfo, bool),
        expected: (&[T], R),
        call: impl FnMut(&mut [T]) -> R,
    ) {
        self.measure(
            op,
            (var, &info.implementation(), dispatch),
            KernelSource::NativeSimd(info.isa),
            expected,
            call,
        );
    }

    fn measure<T: Copy + Debug + Eq + From<u8> + BitXor<Output = T>, R: Debug + Eq>(
        &self,
        op: &str,
        (var, imp, dispatch): (&str, &str, bool),
        source: KernelSource<'_>,
        (expected, result): (&[T], R),
        mut call: impl FnMut(&mut [T]) -> R,
    ) {
        let (wl, label) = (
            format!("{}/{op}", self.label),
            format!("{}/{op}/{var}", self.label),
        );
        if !crate::kernel_timing::selected_case(&label) {
            return;
        }
        let ([bw, bh], [px, py], st, guard) =
            (self.dimensions, self.phase, self.stride, expected[0]);
        let pair = op == "paired-put";
        let sec = pair || op.starts_with("compound-") || op.starts_with("cell-");
        let sec_s = if sec {
            format!(r#", "reference1_start_q10":[{},{py}]"#, px + self.second_x)
        } else {
            String::new()
        };
        let extra = match op {
            "byte-put" => String::new(),
            "bilinear-u8-u16" => {
                format!(r#", "operation":"{op}","source_type":"u8","destination_type":"u16""#)
            }
            _ if op.ends_with("-average") => format!(
                r#", "operation":"{op}","forward":{FORWARD},"pred0_order":"reverse-raster""#
            ),
            _ => format!(r#", "operation":"{op}","forward":{}{sec_s}"#, self.forward),
        };
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{bw},{bh}],"direction":"{}","filter":"{}","source_shape":[{SOURCE},{SOURCE}],"source_stride":{SOURCE},"start_q10":[{px},{py}],"destination_stride":{st},"destination_offset":1,"seed":193,"guard":{guard:?},"pixels_per_call":{}{extra}}}"#,
            self.direction,
            self.filter,
            bw * bh * (1 + usize::from(pair))
        );
        let fix = Fixture {
            workload_id: &wl,
            descriptor: &desc,
            input_fingerprint: self.signature,
            requested_policy: self.policy,
            resolved_backend: self.backend,
            implementation: imp,
            source,
            production_dispatch: dispatch,
        };
        let mut out = vec![guard; expected.len()];
        if std::env::var_os("SPLOT_KERNEL_VERIFY").is_some() {
            let (area, pl) = (bh * st, bh * st + 2);
            for (dst, want) in out.chunks_exact_mut(pl).zip(expected.chunks_exact(pl)) {
                for (dr, wr) in dst[1..=area]
                    .chunks_exact_mut(st)
                    .zip(want[1..=area].chunks_exact(st))
                {
                    for (dv, &wv) in dr[..bw].iter_mut().zip(&wr[..bw]) {
                        *dv = wv ^ T::from(1);
                    }
                }
            }
        }
        checked_case(
            &label,
            &fix,
            &mut out[..],
            |buf| call(&mut buf[1..]),
            |buf, act| {
                assert_eq!(act, result, "{label}");
                assert_eq!(buf, expected, "{label}");
            },
        );
    }
}

#[cfg(target_arch = "aarch64")]
fn exercise_strips(
    case: &MotionCase<'_>,
    tok: Neon,
    block: &Block<'_, u8>,
    pixels: &[u16],
    preds: &[i32],
    extra: bool,
) {
    let (blk, st, bytes) = (black_box(block), case.stride, case.pixels(pixels));
    let job = &neon::Strip(
        blk,
        &mut Put::<u8> {
            output: crate::PlaneMut::new(&mut [], 0, 0, 0).unwrap(),
        },
    );
    let vert = blk.horizontal.is_none();
    let disp = if vert { "fallback-control" } else { "dispatch" };
    case.check(
        "byte-put",
        (disp, family_info(job), true),
        (&bytes, true),
        |out| neon::put(tok, black_box(blk), rows(out, st, case.dimensions)),
    );
    if vert {
        return;
    }
    for_each_registered!(job, |info, fam| {
        case.check(
            "byte-put",
            (info.variant, info, false),
            (&bytes, ()),
            |output| {
                let output = rows(output, st, case.dimensions);
                fam.run(tok, neon::Strip(blk, &mut Put { output }));
            },
        );
        if extra {
            exercise_sinks(
                case,
                preds,
                (info.variant, info.isa),
                |op| format!("subpel.{op}.strips.neon.{}", info.variant),
                |sink| {
                    super::eight_bit::with_byte_sink!(sink, blk.w, |out| fam
                        .run(tok, neon::Strip(blk, out)));
                },
            );
        }
    });
}

fn exercise_sinks(
    case: &MotionCase<'_>,
    preds: &[i32],
    (var, isa): (&str, &str),
    imp: impl Fn(&str) -> String,
    mut run: impl FnMut(&mut Sink<'_>),
) {
    let ([bw, bh], stride) = (case.dimensions, case.stride);
    let narrow = |&val: &i32| i16::try_from(val).unwrap();
    let pred0: Vec<_> = preds.iter().rev().copied().collect();
    let pred0_n: Vec<_> = pred0.iter().map(narrow).collect();
    let avg = case.compound_pixels([&pred0, preds]);
    let nar = MotionCase {
        signature: fingerprint(
            case.signature
                .to_le_bytes()
                .into_iter()
                .chain(fingerprint(pred0_n.iter().flat_map(|v| v.to_le_bytes())).to_le_bytes()),
        ),
        ..*case
    };
    macro_rules! sc {
        ($fx:expr, $nm:literal, $exp:expr, |$out:ident| $sk:expr) => {
            $fx.measure(
                $nm,
                (var, &imp($nm), false),
                KernelSource::NativeSimd(isa),
                (&$exp, ()),
                |$out| run(&mut $sk),
            );
        };
    }
    sc!(
        case,
        "narrow-prep",
        guarded(bw, bh, stride, i16::MIN, preds.iter().map(narrow)),
        |output| Sink::PrepNarrow {
            output: rows(output, stride, [bw, bh])
        }
    );
    sc!(nar, "narrow-average", avg, |output| Sink::AverageNarrow {
        pred0: &pred0_n,
        forward: FORWARD,
        output: rows(output, stride, [bw, bh]),
    });
}

#[cfg(target_arch = "aarch64")]
fn exercise_compound<const CELL: bool>(
    case: &MotionCase<'_>,
    tok: Neon,
    blocks: [&Block<'_, u8>; 2],
    preds: [&[i32]; 2],
    windows: [Window; 2],
) {
    let (blks, st, exp) = (black_box(blocks), case.stride, case.compound_pixels(preds));
    let job = &neon::Compound::<CELL, 1>(
        [blks],
        FORWARD,
        [crate::PlaneMut::new(&mut [], 0, 0, 0).unwrap()],
    );
    let op = if CELL {
        "compound-cell"
    } else {
        "compound-strips"
    };
    case.check(
        op,
        ("dispatch", family_info(job), true),
        (&exp, true),
        |out| {
            if CELL {
                neon::compound_cell(tok, [blks], FORWARD, [rows(out, st, case.dimensions)])
            } else {
                neon::compound_strips(tok, [blks], FORWARD, [rows(out, st, case.dimensions)])
            }
        },
    );
    for_each_registered!(job, |info, fam| {
        case.check(op, (info.variant, info, false), (&exp, ()), |out| {
            let out = rows(out, st, case.dimensions);
            fam.run(tok, neon::Compound::<CELL, 1>([blks], FORWARD, [out]));
        });
    });
    if !CELL {
        return;
    }
    let ([bw, _], src, [px, py]) = (case.dimensions, blks[0].source, case.phase);
    let (wins, refs) = ([&windows[0], &windows[1]], [(src, GEOMETRY); 2]);
    let wjob = &neon::Windows(
        refs,
        wins,
        [BOUNDS; 2],
        FORWARD,
        crate::PlaneMut::new(&mut [], 0, 0, 0).unwrap(),
    );
    for_each_registered!(wjob, |info, fam| {
        case.check(
            "cell-windows",
            (info.variant, info, false),
            (&exp, true),
            |out| {
                fam.run(
                    tok,
                    neon::Windows(
                        refs,
                        wins,
                        [BOUNDS; 2],
                        FORWARD,
                        rows(out, st, case.dimensions),
                    ),
                )
            },
        );
    });
    let placements = [px, px + case.second_x].map(|x| ([x, py], BOUNDS));
    let cells = [([0, 0], placements)];
    let prog = neon::Program {
        planes: [None, None],
        geometry: [GEOMETRY; 2],
        filter: usize::from(InterpolationFilter::EightTap.pass_index(bw as u32)),
        frame: None,
        cells: &cells,
        forward: FORWARD,
    };
    let mut adm = [[0; 4]; 2];
    let pjob = &neon::Programs(neon::Program { ..prog }, bw, &mut adm);
    for_each_registered!(pjob, |info, fam| {
        case.check(
            "cell-program",
            (info.variant, info, false),
            (&exp, [[1, 0, 0, 0], [0; 4]]),
            |out| {
                let (mut wr, height) = ([[0; 4]; 2], (out.len() - bw) / st + 1);
                let pr = neon::Program {
                    planes: [Some(([src; 2], rows(out, st, [bw, height]))), None],
                    ..prog
                };
                fam.run(tok, neon::Programs(pr, bw, &mut wr));
                wr
            },
        );
    });
}

#[cfg(target_arch = "aarch64")]
fn exercise_pair(
    case: &MotionCase<'_>,
    tok: Neon,
    blocks: [&Block<'_, u8>; 2],
    pixels: [&[u16]; 2],
) {
    let (st, [first, second]) = (case.stride, pixels.map(|pl| case.pixels(pl)));
    let (split, exp, [lhs, rhs]) = (first.len() - 1, [first, second].concat(), black_box(blocks));
    let job = &neon::Strips([
        neon::Strip(
            lhs,
            &mut Put {
                output: crate::PlaneMut::new(&mut [], 0, 0, 0).unwrap(),
            },
        ),
        neon::Strip(
            rhs,
            &mut Put {
                output: crate::PlaneMut::new(&mut [], 0, 0, 0).unwrap(),
            },
        ),
    ]);
    for_each_registered!(job, |info, fam| {
        case.check(
            "paired-put",
            (info.variant, info, false),
            (&exp, ()),
            |out| {
                let (p0, p1) = out.split_at_mut(split);
                fam.run(
                    tok,
                    neon::Strips([
                        neon::Strip(
                            lhs,
                            &mut Put {
                                output: rows(p0, st, case.dimensions),
                            },
                        ),
                        neon::Strip(
                            rhs,
                            &mut Put {
                                output: rows(&mut p1[1..], st, case.dimensions),
                            },
                        ),
                    ]),
                );
            },
        );
    });
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_byte_put() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    #[cfg(target_arch = "aarch64")]
    let tok = resolved.backend().neon_token().unwrap();
    let mut seed = 193;
    let input: [u8; SOURCE * SOURCE] = std::array::from_fn(|i| match i % 16 {
        0 => 0,
        1 => 255,
        _ => lcg(&mut seed) as u8,
    });
    let (words, signature) = (input.map(u16::from), fingerprint(input.iter().copied()));
    let mk_blk = |bw, bh, flt, start| {
        let win = Window::new(flt, bw, bh, start);
        win.block(&input, SOURCE, win.origin(GEOMETRY, BOUNDS).unwrap())
    };
    let cases = [
        (
            "horizontal",
            InterpolationFilter::EightTap,
            "EightTap",
            [320, 0],
        ),
        ("2d", InterpolationFilter::EightTap, "EightTap", [320, 640]),
        (
            "horizontal-sharp",
            InterpolationFilter::EightTapSharp,
            "EightTapSharp",
            [320, 0],
        ),
        (
            "2d-bilinear",
            InterpolationFilter::Bilinear,
            "Bilinear",
            [320, 640],
        ),
        (
            "vertical",
            InterpolationFilter::EightTap,
            "EightTap",
            [0, 640],
        ),
        #[cfg(target_arch = "aarch64")]
        ("fullpel", InterpolationFilter::EightTap, "EightTap", [0, 0]),
    ];
    for (bw, bh) in [(4, 4), (8, 8), (16, 16), (32, 16)] {
        for (dir, flt, fname, [dx, dy]) in cases {
            if (dx == 0 && bw != 16) || (flt != InterpolationFilter::EightTap && bw < 8) {
                continue;
            }
            #[cfg(target_arch = "x86_64")]
            if !(bw == 8 && dir == "2d" || (bw == 8 || bw == 16) && dir == "2d-bilinear") {
                continue;
            }
            let mut params = full_pel_params(flt, bw, bh, 12, 12, SOURCE as i32, SOURCE as i32);
            (params.start_x, params.start_y) = (params.start_x + dx, params.start_y + dy);
            let blk = mk_blk(bw, bh, flt, [params.start_x, params.start_y]);
            let case = MotionCase {
                label: &format!("subpel/8/{bw}x{bh}/{dir}"),
                direction: dir,
                filter: fname,
                phase: [params.start_x, params.start_y],
                second_x: if dir == "fullpel" { 1024 } else { SECOND_X },
                forward: FORWARD,
                dimensions: [bw, bh],
                stride: bw + 3,
                signature,
                policy: policy.as_str(),
                backend: resolved.name(),
            };
            #[cfg(target_arch = "aarch64")]
            if dir == "fullpel" {
                let first = reference_subpel_compound(&words, SOURCE, SOURCE, &params);
                params.start_x += case.second_x;
                let oth = mk_blk(bw, bh, flt, [params.start_x, params.start_y]);
                let second = reference_subpel_compound(&words, SOURCE, SOURCE, &params);
                let blks = black_box([&blk, &oth]);
                assert!(
                    blks.iter()
                        .all(|b| b.horizontal.is_none() && b.vertical.is_none())
                );
                for forward in [8, 12, 20] {
                    let lbl = format!("{}/weight-{forward}", case.label);
                    let sub = MotionCase {
                        label: &lbl,
                        forward,
                        ..case
                    };
                    let exp = sub.compound_pixels([&first, &second]);
                    sub.measure(
                        "compound-fullpel",
                        ("neon", "subpel.compound.fullpel.neon", false),
                        KernelSource::NativeSimd("neon"),
                        (&exp, true),
                        |out| {
                            neon::compound_fullpel(
                                tok,
                                blks,
                                forward,
                                rows(out, sub.stride, sub.dimensions),
                            )
                        },
                    );
                }
                continue;
            }
            let pixels = reference_subpel(&words, SOURCE, SOURCE, &params);
            #[cfg(target_arch = "x86_64")]
            if flt == InterpolationFilter::Bilinear {
                x86::bilinear(&case, resolved.backend(), &input, &params, &pixels);
                continue;
            }
            let preds = reference_subpel_compound(&words, SOURCE, SOURCE, &params);
            #[cfg(target_arch = "aarch64")]
            exercise_strips(
                &case,
                tok,
                &blk,
                &pixels,
                &preds,
                (bw, flt, dy) == (16, InterpolationFilter::EightTap, 0)
                    || (bw, flt, dy) == (8, InterpolationFilter::EightTap, 640),
            );
            if dx != 0 && flt == InterpolationFilter::EightTap {
                params.start_x += SECOND_X;
                let oth = mk_blk(bw, bh, flt, [params.start_x, params.start_y]);
                let opreds = reference_subpel_compound(&words, SOURCE, SOURCE, &params);
                let (blks, pair) = ([&blk, &oth], [preds.as_slice(), opreds.as_slice()]);
                #[cfg(target_arch = "x86_64")]
                x86::cells(&case, resolved.backend(), blks, &pixels, pair, &words);
                #[cfg(target_arch = "aarch64")]
                {
                    let wins = [case.phase, [params.start_x, params.start_y]]
                        .map(|st| Window::new(flt, bw, bh, st));
                    let cell = blks
                        .iter()
                        .all(|b| super::block::is_cell(b.w, b.h, b.horizontal, b.vertical));
                    assert!(
                        bw != 4 || cell,
                        "The 4x4 fixture must admit both cell inputs."
                    );
                    if cell {
                        exercise_compound::<true>(&case, tok, blks, pair, wins);
                    } else {
                        exercise_compound::<false>(&case, tok, blks, pair, wins);
                    }
                    if bw == 16 {
                        let opx = reference_subpel(&words, SOURCE, SOURCE, &params);
                        exercise_pair(&case, tok, blks, [&pixels, &opx]);
                    }
                }
            }
        }
    }
}

/// The `w` x `h` rows of `output`, `stride` apart.
fn rows<T>(output: &mut [T], stride: usize, [w, h]: [usize; 2]) -> crate::PlaneMut<'_, T> {
    crate::PlaneMut::new(output, stride, w, h).unwrap()
}
