// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::inverse_transform_2d::{InverseTransform2d, tests::reference_transform_2d};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

const GUARD: i32 = i32::MIN;
const SEED: u32 = 0x1745_aa06;

fn scalar_residual(transform: Transform8, coefs: &[i32], out: &mut [i32]) {
    let params = InverseTransform2d {
        log2_width: transform.w.ilog2(),
        log2_height: transform.h.ilog2(),
        lossless: false,
        row_type: transform.row,
        col_type: transform.col,
        row_shift: transform.row_shift,
        col_shift: transform.col_shift,
        bit_depth: transform.bit_depth,
    };
    reference_transform_2d(&params, coefs, out, &mut [0; 1024]);
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_primary_residual() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let isa = backend.kind().as_str();
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        for (name, ty, ddt, log) in [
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
        ] {
            let shape = InverseTransformAdd::new(ty, log, log, ddt).unwrap();
            let transform = shape.transform8(None, depth);
            let side = transform.w;
            let workload = format!("transform/{}/{side}x{side}/direct-{name}", depth.bits());
            let generic = format!("transform.residual.i32.{isa}");
            let mut state = SEED;
            let coefs: Vec<i32> = (0..side * side)
                .map(|i| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    if i % 11 == 0 {
                        0
                    } else {
                        (state >> 23) as i32 - 256
                    }
                })
                .collect();
            let fixture = Fixture {
                workload_id: &workload,
                descriptor: &format!(
                    r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{side},{side}],"row":"{:?}","column":"{:?}","coefficient_count":{},"shifts":[{},{}],"seed":{SEED},"destination_offset":1,"guard":{GUARD},"pixels_per_call":{}}}"#,
                    depth.bits(),
                    transform.row,
                    transform.col,
                    coefs.len(),
                    transform.row_shift,
                    transform.col_shift,
                    side * side,
                ),
                input_fingerprint: fingerprint(coefs.iter().flat_map(|x| x.to_le_bytes())),
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                implementation: &generic,
                source: KernelSource::generic(isa),
                production_dispatch: false,
            };
            direct_case(
                "shared",
                &fixture,
                transform,
                &coefs,
                |coefs, out, scratch| {
                    run::<true>(backend, transform, (coefs, side, false), out, scratch)
                },
            );
            #[cfg(target_arch = "aarch64")]
            if let Some(neon) = backend.neon_token() {
                let fixture = Fixture {
                    implementation: "transform.residual.i16.neon",
                    source: KernelSource::NativeSimd("neon"),
                    ..fixture
                };
                direct_case(
                    "neon",
                    &fixture,
                    transform,
                    &coefs,
                    |coefs, out, scratch| {
                        neon::residual(neon, shape, (coefs, None), out, depth, scratch)
                    },
                );
            }
            #[cfg(target_arch = "x86_64")]
            if depth == BitDepth::Eight
                && let Some(avx2) = backend.avx2_token()
            {
                let fixture = Fixture {
                    implementation: "transform.residual.i16.avx2",
                    source: KernelSource::NativeSimd("avx2"),
                    ..fixture
                };
                direct_case(
                    "avx2",
                    &fixture,
                    transform,
                    &coefs,
                    |coefs, out, scratch| {
                        avx2::transform(
                            avx2,
                            &shape,
                            None,
                            coefs,
                            false,
                            avx2::Sink::Residual(out),
                            scratch,
                        );
                        true
                    },
                );
            }
        }
    }
}

fn direct_case(
    name: &str,
    fixture: &Fixture<'_>,
    transform: Transform8,
    coefs: &[i32],
    mut run: impl FnMut(&[i32], &mut [i32], &mut [i32; 1024]) -> bool,
) {
    let label = format!("{}/{name}", fixture.workload_id);
    if !selected_case(&label) {
        return;
    }
    let area = coefs.len();
    let mut dst = vec![GUARD; area + 2];
    let mut scratch = [0; 1024];
    checked_case(
        &label,
        fixture,
        &mut dst[..],
        |dst| {
            let succeeded = run(black_box(coefs), &mut dst[1..=area], &mut scratch);
            assert!(succeeded, "{label}: direct transform declined");
        },
        |dst, ()| {
            let mut expected = vec![GUARD; area + 2];
            scalar_residual(transform, coefs, &mut expected[1..=area]);
            assert_eq!(dst, expected, "{label}");
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn kernel_timing_word_recovery() {
    const SIDE: usize = 32;
    const AREA: usize = SIDE * SIDE;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let depth = BitDepth::Ten;
    let shape = InverseTransformAdd::new(0, 5, 5, false).unwrap();
    let quantizers = FlatDequant::new(192, 224, 4);
    let transform = shape.transform8(quantizers, depth);
    for (name, level) in [("input-decline", 8192), ("row-decline", 3500)] {
        let label = format!("transform/10/32x32/recovery/{name}");
        if !selected_case(&label) {
            continue;
        }
        let quant = [level; AREA];
        let mut scratch = [[0; AREA]; 2];
        let initial: [u16; AREA + 2] = std::array::from_fn(|i| (i * 43 % 1024) as u16);
        let mut dst = initial;
        let rows_done = {
            #[cfg(target_arch = "aarch64")]
            {
                let Some(neon) = backend.neon_token() else {
                    continue;
                };
                let coded = neon::add_words(
                    neon,
                    shape,
                    (&quant, SIDE, quantizers),
                    (&mut dst[1..=AREA], SIDE, depth),
                    &mut scratch[1],
                )
                .expect_err("the native word transform must decline");
                assert_eq!(
                    coded,
                    if name == "row-decline" { SIDE } else { 0 },
                    "{label}"
                );
                if coded > 0 {
                    neon::wide_rows(neon, shape, coded, &mut scratch, depth);
                }
                coded > 0
            }
            #[cfg(target_arch = "x86_64")]
            {
                let Some(avx2) = backend.avx2_token() else {
                    continue;
                };
                assert!(
                    !avx2::transform_words(
                        avx2,
                        &shape,
                        quantizers,
                        &quant,
                        false,
                        (&mut dst[1..=AREA], SIDE, depth),
                        &mut scratch[0]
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
        let dequant: Vec<_> = quant
            .iter()
            .enumerate()
            .map(|(i, &q)| dequant_coefficient(q, if i == 0 { 192 } else { 224 }, 4, depth))
            .collect();
        assert_eq!(
            dequant.iter().all(|&d| i16::try_from(d).is_ok()),
            name == "row-decline"
        );
        let stage = if rows_done { "columns" } else { "rows-columns" };
        let isa = backend.kind().as_str();
        let implementation = format!("transform.run-add.{stage}.u16.{isa}");
        let desc = format!(
            r#"{{"version":1,"parity":true,"shape":[32,32],"bit_depth":10,"row":"Dct","column":"Dct","level":{level},"coefficient_count":1024,"staged_rows":{rows_done},"dc_quant":192,"ac_quant":224,"dq_denom":4,"destination_offset":1,"mutable_state":"restore prediction","pixels_per_call":1024,"blocks_per_call":1}}"#
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &desc,
            input_fingerprint: fingerprint(
                quant
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .chain(initial.iter().flat_map(|x| x.to_le_bytes()))
                    .chain(
                        scratch[0]
                            .iter()
                            .take(if rows_done { AREA } else { 0 })
                            .flat_map(|x| x.to_le_bytes()),
                    ),
            ),
            implementation: &implementation,
            source: KernelSource::generic(isa),
            requested_policy: policy.as_str(),
            resolved_backend: resolved.name(),
            production_dispatch: false,
        };
        checked_case(
            &label,
            &fixture,
            &mut dst,
            |dst| {
                dst.copy_from_slice(black_box(&initial));
                shape.run_add(
                    backend,
                    transform,
                    (black_box(&quant), SIDE, rows_done),
                    &mut dst[1..=AREA],
                    SIDE,
                    &mut scratch,
                )
            },
            |dst, added| {
                assert!(added, "{label}: shared transform declined");
                let mut residual = [0; AREA];
                scalar_residual(transform, &dequant, &mut residual);
                let mut expected = initial;
                for (p, r) in expected[1..=AREA].iter_mut().zip(residual) {
                    *p = (i32::from(*p) + r).clamp(0, 1023) as u16;
                }
                assert_eq!(dst, &expected, "{label}");
            },
        );
    }
}

const ADD_SIDE: usize = 16;

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_direct_add() {
    let (_, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let shape = InverseTransformAdd::new(0, 4, 4, false).unwrap();
    shared_add::<u8>(backend, shape, BitDepth::Eight);
    shared_add::<u16>(backend, shape, BitDepth::Ten);
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = backend.neon_token() {
        let source = KernelSource::NativeSimd("neon");
        add_case(
            "neon",
            shape,
            BitDepth::Eight,
            ("transform.neon.add", source),
            |q, dst, scratch| {
                neon::add(
                    neon,
                    shape,
                    (q, ADD_SIDE, None),
                    (dst, ADD_SIDE),
                    &mut scratch[0],
                );
                true
            },
        );
        add_case(
            "neon",
            shape,
            BitDepth::Ten,
            ("transform.neon.add-words", source),
            |q, dst, scratch| {
                neon::add_words(
                    neon,
                    shape,
                    (q, ADD_SIDE, None),
                    (dst, ADD_SIDE, BitDepth::Ten),
                    &mut scratch[1],
                )
                .is_ok()
            },
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(avx2) = backend.avx2_token() {
        let source = KernelSource::NativeSimd("avx2");
        add_case(
            "avx2",
            shape,
            BitDepth::Eight,
            ("transform.avx2.transform-add", source),
            |q, dst, scratch| {
                avx2::transform(
                    avx2,
                    &shape,
                    None,
                    q,
                    false,
                    avx2::Sink::Add {
                        dst,
                        stride: ADD_SIDE,
                    },
                    &mut scratch[0],
                );
                true
            },
        );
        add_case(
            "avx2",
            shape,
            BitDepth::Ten,
            ("transform.avx2.transform-words", source),
            |q, dst, scratch| {
                avx2::transform_words(
                    avx2,
                    &shape,
                    None,
                    q,
                    false,
                    (dst, ADD_SIDE, BitDepth::Ten),
                    &mut scratch[0],
                )
            },
        );
    }
}

fn shared_add<T: ReconSample>(backend: SimdBackend, shape: InverseTransformAdd, depth: BitDepth) {
    let transform = shape.transform8(None, depth);
    let isa = backend.kind().as_str();
    let id = format!("transform.run-add.{isa}");
    add_case::<T>(
        "shared",
        shape,
        depth,
        (&id, KernelSource::generic(isa)),
        |q, dst, scratch| {
            shape.run_add(
                backend,
                transform,
                (q, ADD_SIDE, false),
                dst,
                ADD_SIDE,
                scratch,
            )
        },
    );
}

fn add_case<T: ReconSample>(
    name: &str,
    shape: InverseTransformAdd,
    depth: BitDepth,
    (implementation, source): (&str, KernelSource<'_>),
    mut run: impl FnMut(&[i32], &mut [T], &mut InverseTransformAddScratch) -> bool,
) {
    const AREA: usize = ADD_SIDE * ADD_SIDE;
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let transform = shape.transform8(None, depth);
    let coefs: [i32; AREA] = std::array::from_fn(|i| (i * 43 % 251) as i32 - 125);
    let initial: [T; AREA + 2] =
        std::array::from_fn(|i| T::try_from_u16((i * 61) as u16 & depth.max_sample()).unwrap());
    let workload = format!("transform/{}/16x16/direct-add", depth.bits());
    let label = format!("{workload}/{name}");
    if !selected_case(&label) {
        return;
    }
    let desc = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[16,16],"row":"dct","column":"dct","coefficient_count":256,"sample_bytes":{},"destination_offset":1,"mutable_state":"restore prediction","pixels_per_call":256,"blocks_per_call":1}}"#,
        depth.bits(),
        size_of::<T>()
    );
    let fixture = Fixture {
        workload_id: &workload,
        descriptor: &desc,
        input_fingerprint: fingerprint(
            coefs
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .chain(initial.iter().flat_map(|x| x.to_u16().to_le_bytes())),
        ),
        implementation,
        source,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        production_dispatch: false,
    };
    let mut scratch = [[0; 1024]; 2];
    let mut output = initial;
    checked_case(
        &label,
        &fixture,
        &mut output,
        |dst| {
            dst.copy_from_slice(black_box(&initial));
            run(black_box(&coefs), &mut dst[1..=AREA], &mut scratch)
        },
        |dst, added| {
            assert!(added, "{label}: transform declined");
            let mut residual = [0; AREA];
            scalar_residual(transform, &coefs, &mut residual);
            let mut expected = initial;
            for (p, r) in expected[1..=AREA].iter_mut().zip(residual) {
                *p = T::try_from_u16(
                    (i32::from(p.to_u16()) + r).clamp(0, i32::from(depth.max_sample())) as u16,
                )
                .unwrap();
            }
            for (i, (got, want)) in dst.iter().zip(expected).enumerate() {
                assert_eq!(got.to_u16(), want.to_u16(), "{label}, sample {i}");
            }
        },
    );
}
