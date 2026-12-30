// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use crate::{InverseTransform2d, transform_reference::reference_transform_2d};
use std::hint::black_box;

const GUARD: i32 = i32::MIN;
const SEED: u32 = 0x1745_aa06;
const ADD_SIDE: usize = 16;

pub(super) fn add_fingerprint<T: ReconSample>(coeffs: &[i32], initial: &[T], rows: &[i32]) -> u64 {
    fingerprint(
        coeffs
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .chain(initial.iter().flat_map(|p| p.to_u16().to_le_bytes()))
            .chain(rows.iter().flat_map(|v| v.to_le_bytes())),
    )
}

pub(super) fn checked_add<T: ReconSample>(
    label: &str,
    fixture: &Fixture<'_>,
    initial: &[T],
    (bw, stride, max): (usize, usize, u16),
    mut run_fn: impl FnMut(&mut [T]) -> bool,
    residual: impl FnOnce() -> Vec<i32>,
) {
    let mut output = vec![T::default(); initial.len()];
    let end = output.len() - 1;
    checked_case(
        label,
        fixture,
        &mut output[..],
        |dst| {
            dst.copy_from_slice(black_box(initial)); // splot-copy-ok: restore the guarded prediction before each in-place add
            run_fn(&mut dst[1..end])
        },
        |dst, added| {
            assert!(added, "{label}: transform declined");
            let mut exp: Vec<_> = initial.iter().map(|p| p.to_u16()).collect();
            crate::transform_reference::add_samples(&mut exp, (1, bw, stride), max, &residual());
            for (idx, (got, want)) in dst.iter().zip(exp).enumerate() {
                assert_eq!(got.to_u16(), want, "{label}, sample {idx}");
            }
        },
    );
}

fn scalar_residual(tx: Transform8, coefs: &[i32]) -> Vec<i32> {
    block_residual(tx, coefs, (tx.w, tx.h))
}

fn block_residual(tx: Transform8, coefs: &[i32], (w, h): (usize, usize)) -> Vec<i32> {
    let mut out = vec![0; tx.w * tx.h];
    let prm = InverseTransform2d {
        log2_width: w.ilog2(),
        log2_height: h.ilog2(),
        lossless: false,
        row_type: tx.row,
        col_type: tx.col,
        row_shift: tx.row_shift,
        col_shift: tx.col_shift,
        bit_depth: tx.bit_depth,
    };
    reference_transform_2d(&prm, coefs, &mut out);
    if (w, h) == (tx.w, tx.h) {
        return out;
    }
    let (sx, sy) = (w / tx.w, h / tx.h);
    (0..w * h)
        .map(|i| out[i / w / sy * tx.w + i % w / sx])
        .collect()
}

#[test]
fn signed_input_limit_matches_the_unpacked_transform() {
    let (_, backend) = crate::kernel_backend::policy_and_backend();
    let depth = BitDepth::Ten;
    let mut seed = 0x74ca_1319;
    let mut scratch = [[0; 1024]; 2];
    for log in 2..=5 {
        let w = 1usize << log;
        let shape = InverseTransformAdd::new(0, log, log, false).unwrap();
        let stride = w + 3;
        let size = (w - 1) * stride + w;
        let mut coeffs = vec![0; 3 * w];
        for v in [
            32_767, -32_768, 32_768, -32_769, 131_071, -131_072, 4681, -4682,
        ] {
            for at in [0, w - 1, w, 3 * w - 1] {
                coeffs[at] = v;
                for dq in [None, FlatDequant::new(192, 224, 4)] {
                    let scaled: Vec<_> = coeffs
                        .iter()
                        .enumerate()
                        .map(|(i, &q)| {
                            dq.map_or(q, |_| {
                                dequant_coefficient(q, if i == 0 { 192 } else { 224 }, 4, depth)
                            })
                        })
                        .collect();
                    let mut expected: Vec<u16> = (0..size + 2)
                        .map(|_| (crate::lcg_next(&mut seed) % 1024) as u16)
                        .collect();
                    let mut got = expected.clone();
                    let residual = scalar_residual(shape.transform8(None, depth), &scaled);
                    crate::transform_reference::add_samples(
                        &mut expected,
                        (1, w, stride),
                        1023,
                        &residual,
                    );
                    assert!(shape.add_with(
                        backend,
                        &coeffs,
                        (dq, depth),
                        &mut got[1..=size],
                        stride,
                        &mut scratch
                    ));
                    assert_eq!(got, expected, "w={w} lane={at} value={v} dq={dq:?}");
                }
                coeffs[at] = 0;
            }
        }
    }
}

fn mk_fix<'a>(
    (wl, desc, imp): (&'a str, &'a str, &'a str),
    fp: u64,
    src: KernelSource<'a>,
    (pol, res): (&'a str, &'a str),
) -> Fixture<'a> {
    Fixture {
        workload_id: wl,
        descriptor: desc,
        input_fingerprint: fp,
        requested_policy: pol,
        resolved_backend: res,
        implementation: imp,
        source: src,
        production_dispatch: false,
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_primary_residual() {
    let (pol, res) = crate::kernel_backend::policy_and_backend();
    let (be, isa, sel) = (
        res.without_avx512(),
        res.without_avx512().kind().as_str(),
        (pol.as_str(), res.name()),
    );
    let cases = [
        ("dct", 0, false, 2u32),
        ("dct", 0, false, 3),
        ("dct", 0, false, 4),
        ("dct", 0, false, 5),
        ("identity", 9, false, 3),
        ("adst", 3, false, 3),
        ("fdst", 6, false, 3),
        ("ddtx", 3, true, 3),
        ("fddt", 6, true, 3),
        ("mixed", 2, false, 4),
    ];
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        for (name, ty, ddt, log) in cases {
            let shape = *InverseTransformAdd::new(ty, log, log, ddt).unwrap();
            let tx = shape.transform8(None, depth);
            let side = tx.w;
            let (wl, gen_id) = (
                format!("transform/{}/{side}x{side}/direct-{name}", depth.bits()),
                format!("transform.residual.i32.{isa}"),
            );
            let mut st = SEED;
            let coefs: Vec<i32> = (0..side * side)
                .map(|i| {
                    st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if i % 11 == 0 {
                        0
                    } else {
                        (st >> 23) as i32 - 256
                    }
                })
                .collect();
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{side},{side}],"row":"{:?}","column":"{:?}","coefficient_count":{},"shifts":[{},{}],"seed":{SEED},"destination_offset":1,"guard":{GUARD},"pixels_per_call":{}}}"#,
                depth.bits(),
                tx.row,
                tx.col,
                coefs.len(),
                tx.row_shift,
                tx.col_shift,
                side * side
            );
            let fix = mk_fix(
                (&wl, &desc, &gen_id),
                fingerprint(coefs.iter().flat_map(|v| v.to_le_bytes())),
                KernelSource::generic(isa),
                sel,
            );
            direct_case("shared", &fix, tx, &coefs, |cs, out, scr| {
                run(be, tx, (cs, side, false), out, scr, true)
            });
            #[cfg(target_arch = "x86_64")]
            if depth == BitDepth::Eight
                && let Some(tok) = be.avx2_token()
            {
                let afix = Fixture {
                    implementation: "transform.residual.i16.avx2",
                    source: KernelSource::NativeSimd("avx2"),
                    ..fix
                };
                direct_case("avx2", &afix, tx, &coefs, |cs, out, scr| {
                    avx2::transform(tok, &shape, None, cs, false, avx2::Sink::Residual(out), scr);
                    true
                });
            }
            #[cfg(target_arch = "x86_64")]
            if side >= 16
                && let Some(v4) = res.avx512_v4()
            {
                let v4fix = Fixture {
                    implementation: if depth == BitDepth::Eight {
                        "transform.residual.i16.avx512"
                    } else {
                        "transform.residual.i32.avx512"
                    },
                    source: KernelSource::NativeSimd("avx512"),
                    ..fix
                };
                direct_case("avx512", &v4fix, tx, &coefs, |cs, out, scr| {
                    crate::avx512_v4::itx_residual(v4, &shape, None, cs, depth, out, scr)
                });
            }
        }
    }
}

fn direct_case(
    name: &str,
    fix: &Fixture<'_>,
    tx: Transform8,
    coefs: &[i32],
    mut run_fn: impl FnMut(&[i32], &mut [i32], &mut [i32; 1024]) -> bool,
) {
    let label = format!("{}/{name}", fix.workload_id);
    if !selected_case(&label) {
        return;
    }
    let (area, mut dst, mut scr) = (coefs.len(), vec![GUARD; coefs.len() + 2], [0; 1024]);
    checked_case(
        &label,
        fix,
        &mut dst[..],
        |buf| {
            assert!(
                run_fn(black_box(coefs), &mut buf[1..=area], &mut scr),
                "{label}: direct transform declined"
            );
        },
        |buf, ()| {
            assert_eq!([buf[0], buf[area + 1]], [GUARD; 2], "{label}");
            assert_eq!(buf[1..=area], scalar_residual(tx, coefs), "{label}");
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn kernel_timing_word_recovery() {
    const SIDE: usize = 32;
    const AREA: usize = SIDE * SIDE;
    let (pol, res) = crate::kernel_backend::policy_and_backend();
    let (be, depth) = (res.without_avx512(), BitDepth::Ten);
    let (shape, qz) = (
        *InverseTransformAdd::new(0, 5, 5, false).unwrap(),
        FlatDequant::new(192, 224, 4),
    );
    let tx = shape.transform8(qz, depth);
    for (name, level) in [("input-decline", 8192), ("row-decline", 3500)] {
        let label = format!("transform/10/32x32/recovery/{name}");
        if !selected_case(&label) {
            continue;
        }
        let (quant, mut scr) = ([level; AREA], [[0; AREA]; 2]);
        let initial: [u16; AREA + 2] = std::array::from_fn(|i| (i * 43 % 1024) as u16);
        let mut dst = initial;
        let rows_done = {
            #[cfg(target_arch = "aarch64")]
            {
                let Some(tok) = be.neon_token() else { continue };
                let coded = neon::add_words(
                    tok,
                    shape,
                    (&quant, SIDE, qz),
                    (&mut dst[1..=AREA], SIDE, depth),
                    &mut scr[1],
                )
                .expect_err("the native word transform must decline");
                assert_eq!(
                    coded,
                    if name == "row-decline" { SIDE } else { 0 },
                    "{label}"
                );
                if coded > 0 {
                    neon::wide_rows(tok, shape, coded, &mut scr, depth);
                }
                coded > 0
            }
            #[cfg(target_arch = "x86_64")]
            {
                let Some(tok) = be.avx2_token() else { continue };
                assert!(
                    !avx2::transform_words(
                        tok,
                        &shape,
                        qz,
                        &quant,
                        false,
                        (&mut dst[1..=AREA], SIDE, depth),
                        &mut scr[0]
                    ),
                    "{label}: native transform accepted"
                );
                false
            }
        };
        assert_eq!(
            dst, initial,
            "{label}: the declined pass changed the prediction"
        );
        let deq: Vec<_> = quant
            .iter()
            .enumerate()
            .map(|(i, &qv)| dequant_coefficient(qv, if i == 0 { 192 } else { 224 }, 4, depth))
            .collect();
        assert_eq!(
            deq.iter().all(|&dv| i16::try_from(dv).is_ok()),
            name == "row-decline"
        );
        let (stage, isa) = (
            if rows_done { "columns" } else { "rows-columns" },
            be.kind().as_str(),
        );
        let imp = format!("transform.run-add.{stage}.u16.{isa}");
        let desc = format!(
            r#"{{"version":1,"parity":true,"shape":[32,32],"bit_depth":10,"row":"Dct","column":"Dct","level":{level},"coefficient_count":1024,"staged_rows":{rows_done},"dc_quant":192,"ac_quant":224,"dq_denom":4,"destination_offset":1,"mutable_state":"restore prediction","pixels_per_call":1024,"blocks_per_call":1}}"#
        );
        let fp = add_fingerprint(&quant, &initial, if rows_done { &scr[0] } else { &[] });
        let fix = mk_fix(
            (&label, &desc, &imp),
            fp,
            KernelSource::generic(isa),
            (pol.as_str(), res.name()),
        );
        checked_add(
            &label,
            &fix,
            &initial,
            (SIDE, SIDE, depth.max_sample()),
            |buf| {
                shape.run_add(
                    be,
                    tx,
                    (black_box(&quant), SIDE, rows_done),
                    buf,
                    SIDE,
                    &mut scr,
                )
            },
            || scalar_residual(tx, &deq),
        );
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_direct_add() {
    let (_, res) = crate::kernel_backend::policy_and_backend();
    let (be, shape) = (
        res.without_avx512(),
        *InverseTransformAdd::new(0, 4, 4, false).unwrap(),
    );
    let coefs: [i32; ADD_SIDE * ADD_SIDE] = std::array::from_fn(|i| (i * 43 % 251) as i32 - 125);
    let isa = be.kind().as_str();
    let gid = format!("transform.run-add.{isa}");
    let gsrc = KernelSource::generic(isa);
    let w8 = (
        shape,
        BitDepth::Eight,
        "direct-add",
        &coefs[..],
        None,
        ADD_SIDE,
    );
    let w10 = (
        shape,
        BitDepth::Ten,
        "direct-add",
        &coefs[..],
        None,
        ADD_SIDE,
    );
    let tx8 = shape.transform8(None, BitDepth::Eight);
    let tx10 = shape.transform8(None, BitDepth::Ten);
    add_workload::<u8>("shared", w8, (&gid, gsrc), |q, d, s| {
        shape.run_add(be, tx8, (q, ADD_SIDE, false), d, ADD_SIDE, s)
    });
    add_workload::<u16>("shared", w10, (&gid, gsrc), |q, d, s| {
        shape.run_add(be, tx10, (q, ADD_SIDE, false), d, ADD_SIDE, s)
    });
    #[cfg(target_arch = "aarch64")]
    if let Some(tok) = be.neon_token() {
        let ns = KernelSource::NativeSimd("neon");
        add_workload::<u8>("neon", w8, ("transform.neon.add", ns), |q, d, s| {
            neon::add(tok, shape, (q, ADD_SIDE, None), (d, ADD_SIDE), &mut s[0]);
            true
        });
        add_workload::<u16>("neon", w10, ("transform.neon.add-words", ns), |q, d, s| {
            neon::add_words(
                tok,
                shape,
                (q, ADD_SIDE, None),
                (d, ADD_SIDE, BitDepth::Ten),
                &mut s[1],
            )
            .is_ok()
        });
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(tok) = be.avx2_token() {
        let avs = KernelSource::NativeSimd("avx2");
        add_workload::<u8>(
            "avx2",
            w8,
            ("transform.avx2.transform-add", avs),
            |q, d, s| {
                avx2::transform(
                    tok,
                    &shape,
                    None,
                    q,
                    false,
                    avx2::Sink::Add {
                        dst: d,
                        stride: ADD_SIDE,
                    },
                    &mut s[0],
                );
                true
            },
        );
        add_workload::<u16>(
            "avx2",
            w10,
            ("transform.avx2.transform-words", avs),
            |q, d, s| {
                avx2::transform_words(
                    tok,
                    &shape,
                    None,
                    q,
                    false,
                    (d, ADD_SIDE, BitDepth::Ten),
                    &mut s[0],
                )
            },
        );
    }
}

type AddWork<'a> = (
    InverseTransformAdd,
    BitDepth,
    &'static str,
    &'a [i32],
    Option<i32>,
    usize,
);

fn add_workload<T: ReconSample>(
    name: &str,
    (shape, depth, var, coefs, bound_res, st): AddWork<'_>,
    (imp, src): (&str, KernelSource<'_>),
    mut run_fn: impl FnMut(&[i32], &mut [T], &mut InverseTransformAddScratch) -> bool,
) {
    let (bw, bh) = (shape.w(), shape.h());
    let (wl, label) = (
        format!("transform/{}/{bw}x{bh}/{var}", depth.bits()),
        format!("transform/{}/{bw}x{bh}/{var}/{name}", depth.bits()),
    );
    if !selected_case(&label) {
        return;
    }
    let (pol, res) = crate::kernel_backend::policy_and_backend();
    let tx = shape.transform8(None, depth);
    let init: Vec<T> = (0..st * bh + 2)
        .map(|i| T::try_from_u16((i * 61) as u16 & depth.max_sample()).unwrap())
        .collect();
    let extra = match (var, bound_res) {
        ("direct-add", _) => String::new(),
        (_, Some(val)) => format!(r#","destination_stride":{st},"bound_residual":{val}"#),
        (_, None) => format!(r#","destination_stride":{st}"#),
    };
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{bw},{bh}],"row":"dct","column":"dct","coefficient_count":{},"sample_bytes":{},"destination_offset":1,"mutable_state":"restore prediction","pixels_per_call":{},"blocks_per_call":1{extra}}}"#,
        depth.bits(),
        coefs.len(),
        size_of::<T>(),
        bw * bh
    );
    let mut fix = mk_fix(
        (&wl, &desc, imp),
        add_fingerprint(coefs, &init, bound_res.as_slice()),
        src,
        (pol.as_str(), res.name()),
    );
    fix.production_dispatch = matches!(src, KernelSource::Composite);
    let mut scr = [[0; 1024]; 2];
    checked_add(
        &label,
        &fix,
        &init,
        (bw, st, depth.max_sample()),
        |dst| run_fn(black_box(coefs), dst, &mut scr),
        || block_residual(tx, coefs, (bw, bh)),
    );
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_neon_small_flat_add() {
    let (_, res) = crate::kernel_backend::policy_and_backend();
    let be = res.without_avx512();
    let Some(tok) = be.neon_token() else { return };
    let (ns, gs) = (
        KernelSource::NativeSimd("neon"),
        KernelSource::generic(be.kind().as_str()),
    );
    let small: [i32; 32] = std::array::from_fn(|i| (i * 43 % 251) as i32 - 125);
    let dc = [1024];
    for (lw, var, coefs) in [
        (2, "direct-small-add", small.as_slice()),
        (3, "direct-flat-add", dc.as_slice()),
    ] {
        let shape = *InverseTransformAdd::new(0, lw, 3, false).unwrap();
        let (bd, st) = (BitDepth::Eight, shape.w() + 3);
        let (work, tx) = (
            (shape, bd, var, coefs, None, st),
            shape.transform8(None, bd),
        );
        add_workload::<u8>("shared", work, ("transform.run-add.neon", gs), |q, d, s| {
            shape.run_add(be, tx, (q, shape.w(), false), d, st, s)
        });
        if coefs.len() == 1 {
            add_workload("neon", work, ("transform.neon.add-flat", ns), |q, d, _| {
                neon::add_flat(tok, shape, (q[0], None), (d, st));
                true
            });
        } else {
            add_workload("neon", work, ("transform.neon.add-small", ns), |q, d, _| {
                neon::add_small(tok, shape, (q, None), (d, st));
                true
            });
        }
    }
    for lw in [2, 3] {
        let shape = *InverseTransformAdd::new(0, lw, 3, false).unwrap();
        let (bd, st) = (BitDepth::Ten, shape.w() + 3);
        let val = shape.flat_residual(&dc, None, bd).unwrap();
        let work = (shape, bd, "direct-flat-words", dc.as_slice(), Some(val), st);
        add_workload(
            "shared",
            work,
            ("transform.constant-add.words.neon", gs),
            |_, d, _| {
                crate::reconstruct::add_constant_u16_rows_with(
                    be,
                    d,
                    (0, st, shape.w(), shape.h()),
                    black_box(val),
                    bd.max_sample(),
                );
                true
            },
        );
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_scaled_add() {
    fn register<T: ReconSample>(be: SimdBackend, work: AddWork<'_>) {
        let (shape, bd, _, _, _, st) = work;
        let tx = shape.transform8(None, bd);
        let generic = KernelSource::generic(be.kind().as_str());
        add_workload::<T>(
            "shared",
            work,
            ("transform.run-add.neon", generic),
            |q, d, s| shape.run_add(be, tx, (q, shape.adj_w(), false), d, st, s),
        );
        add_workload::<T>(
            "dispatch",
            work,
            ("transform.add-scaled", KernelSource::Composite),
            |q, d, s| shape.add_with(be, q, (None, bd), d, st, s),
        );
    }
    let (_, be) = crate::kernel_backend::policy_and_backend();
    let Some(t) = be.neon_token() else { return };
    let ns = KernelSource::NativeSimd("neon");
    for (lw, lh) in [
        (6, 2),
        (2, 6),
        (6, 3),
        (3, 6),
        (6, 4),
        (4, 6),
        (6, 5),
        (5, 6),
        (6, 6),
    ] {
        let shape = *InverseTransformAdd::new(0, lw, lh, false).unwrap();
        let st = shape.w() + 3;
        let n = shape.adj_w() * shape.adj_h();
        let coefs: Vec<_> = (0..n).map(|i| (i * 43 % 251) as i32 - 125).collect();
        let work = |bd| (shape, bd, "scaled-add", coefs.as_slice(), None, st);
        let (byte, word) = (BitDepth::Eight, BitDepth::Ten);
        register::<u8>(be, work(byte));
        register::<u16>(be, work(word));
        add_workload(
            "neon",
            work(byte),
            ("transform.neon.add-scaled", ns),
            |q, d, s| {
                neon::add_scaled(t, shape, (q, None), (d, st), s);
                true
            },
        );
        add_workload(
            "neon",
            work(word),
            ("transform.neon.add-scaled-words", ns),
            |q, d, s| neon::add_scaled_words(t, shape, (q, None), (d, st, word), s).is_ok(),
        );
    }
}
