// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::block::{Block, Sink, TAPS, is_cell, stage_len};
use super::super::{NUM_FILTER_TYPES, portable};

mod registered;

const STRIDE: usize = 160;
const ROWS: usize = 48;

#[test]
fn word_lanes_predict_and_compound_match_portable() {
    let mut selections = vec![crate::wide_kernels::KernelSelection::default()];
    #[cfg(target_arch = "x86_64")]
    if let Some(_v4) = crate::wide_kernels::test_support::native_avx512()
        && let Ok(res) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
    {
        selections.push(crate::wide_kernels::KernelSelection::of(res));
    }
    for kernels in selections {
        check_word_lanes(kernels);
    }
}

fn check_word_lanes(kernels: crate::wide_kernels::KernelSelection) {
    let be = crate::test_backend();
    let maxes: &[u16] = if cfg!(target_arch = "x86_64") {
        &[1023]
    } else {
        &[1023, 4095]
    };
    let shapes = [
        (4, 2),
        (4, 8),
        (8, 4),
        (8, 8),
        (12, 3),
        (16, 4),
        (20, 4),
        (32, 8),
        (64, 4),
        (128, 2),
    ];
    for &max in maxes {
        let pls = [
            vec![0u16; STRIDE * ROWS],
            vec![max; STRIDE * ROWS],
            (0..STRIDE * ROWS)
                .map(|i| max * u16::from((i + i / STRIDE).is_multiple_of(2)))
                .collect(),
            (0..STRIDE * ROWS)
                .map(|i| ((i * 73 + i / STRIDE * 29) % (usize::from(max) + 1)) as u16)
                .collect(),
        ];
        for (pi, plane) in pls.iter().enumerate() {
            for (ci, &(bw, bh)) in shapes.iter().enumerate() {
                for (hp, vp) in [(0, 0), (1, 15), (8, 8), (7, 0), (0, 9)] {
                    let (flt, st) = ((pi + ci + hp) % NUM_FILTER_TYPES, bw + 3);
                    let src_st = if bw == 16 && hp == 1 { 17 } else { STRIDE };
                    let origin = if src_st == 17 {
                        2 * src_st
                    } else {
                        5 + ci + (ci % 3) * STRIDE
                    };
                    let blk = Block {
                        source: plane,
                        stride: src_st,
                        origin,
                        w: bw,
                        h: bh,
                        horizontal: TAPS[flt][hp].as_ref(),
                        vertical: TAPS[flt][vp].as_ref(),
                    };
                    let slen = stage_len(
                        bh + blk.vertical.map_or(0, |t| t.span() - 1),
                        bw,
                        blk.vertical,
                    );
                    let run = |nat: bool, sink: &mut Sink<'_>| {
                        let mut stg = vec![0x5a5au16 as i16; slen];
                        if !nat || !super::predict(be, kernels, &blk, sink) {
                            assert!(!nat || (blk.horizontal.is_none() && blk.vertical.is_none()));
                            portable::predict(be, &blk, sink, &mut stg);
                        }
                    };
                    macro_rules! eq_sink {
                        ($init:expr, |$out:ident| $mk:expr) => {{
                            let (mut exp, mut act) = (vec![$init; st * bh], vec![$init; st * bh]);
                            {
                                let $out = &mut exp;
                                run(false, &mut $mk);
                            }
                            {
                                let $out = &mut act;
                                run(true, &mut $mk);
                            }
                            assert_eq!(exp, act);
                            exp
                        }};
                    }
                    eq_sink!(0xa5a5u16, |output| Sink::PutWide {
                        output,
                        stride: st,
                        max
                    });
                    let p0 = eq_sink!(i32::MIN, |output| Sink::Prep { output, stride: st });
                    assert!(!super::predict(
                        be,
                        kernels,
                        &blk,
                        &mut Sink::Put {
                            output: &mut vec![0u8; st * bh],
                            stride: st
                        }
                    ));
                    let pred0: Vec<i32> = (0..bw * bh)
                        .map(|i| p0[(bw * bh - 1 - i) / bw * st + (bw * bh - 1 - i) % bw])
                        .collect();
                    for fwd in [0, 8, 11, 16] {
                        eq_sink!(0xa5a5u16, |output| Sink::AverageWide {
                            pred0: &pred0,
                            forward: fwd,
                            output,
                            stride: st,
                            max
                        });
                    }
                    if max == 1023 {
                        let p0_n =
                            eq_sink!(i16::MIN, |output| Sink::PrepNarrow { output, stride: st });
                        for r in 0..bh {
                            for c in 0..bw {
                                assert_eq!(
                                    i32::from(p0_n[r * st + c]),
                                    p0[r * st + c] - super::super::COMPOUND_BIAS_10BIT
                                );
                            }
                        }
                        let pred0_n: Vec<i16> = pred0
                            .iter()
                            .map(|&v| (v - super::super::COMPOUND_BIAS_10BIT) as i16)
                            .collect();
                        for fwd in [0, 8, 11, 16] {
                            eq_sink!(0xa5a5u16, |output| Sink::AverageWideNarrow {
                                pred0: &pred0_n,
                                forward: fwd,
                                output,
                                stride: st,
                                max
                            });
                        }
                    }
                    if blk.stride == STRIDE && (bw * bh <= 64 || (bw == 32 && bh == 8)) {
                        let b1 = Block {
                            source: &pls[(pi + 1) % 4],
                            origin: 7 + ci + 4 * STRIDE,
                            ..blk
                        };
                        let cell = [&blk, &b1]
                            .iter()
                            .all(|bk| is_cell(bw, bh, bk.horizontal, bk.vertical));
                        let (mut c0, mut c1, mut stg) = (
                            vec![0xa5a5; st * bh],
                            vec![0xa5a5; st * bh],
                            vec![0i16; stage_len(bh + 7, bw, blk.vertical)],
                        );
                        portable::compound_u16(be, [&blk, &b1], 11, max, &mut stg, &mut c0, st);
                        let taken =
                            super::compound(be, kernels, [&blk, &b1], (11, max), &mut c1, st);
                        assert_eq!(taken, cell);
                        if taken {
                            assert_eq!(c0, c1);
                        }
                    }
                }
            }
        }
    }
}
