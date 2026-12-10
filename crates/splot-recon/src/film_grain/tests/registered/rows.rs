// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::film_grain::{
    ChromaMix, NoiseParams, ScaleLut, ScaleTable, add_noise_row, chroma_index_row,
    scale::{add_luma_noise_row, add_wide_scale_noise_row, luma_scale_row, scale_index_row},
};

pub(super) fn guarded<T: Copy + Default + std::fmt::Debug + Eq + Into<i64>>(
    timing: bool,
    work: &Work,
    selection: Selection,
    implementation: (&str, KernelSource<'_>),
    want: &[T],
    guard: T,
    mut run: impl FnMut(&mut [T]) -> crate::Result<()>,
) {
    let label = &work.id;
    if timing && !selected_case(label) {
        return;
    }
    let len = want.len();
    let mut dst = vec![guard; len + 2];
    for (sample, &want) in dst[1..=len].iter_mut().zip(want) {
        if want == guard {
            *sample = T::default();
        }
    }
    let mut fixture = work.fixture(selection, implementation);
    fixture.input_fingerprint = fingerprint(
        work.input
            .to_le_bytes()
            .into_iter()
            .chain(dst.iter().flat_map(|&sample| sample.into().to_le_bytes())),
    );
    let mut run = |dst: &mut Vec<T>| run(black_box(&mut dst[1..=len]));
    let check = |dst: &Vec<T>, result: crate::Result<()>| {
        result.unwrap();
        assert_eq!(
            (dst[0], dst[len + 1]),
            (guard, guard),
            "{label}: output guards"
        );
        assert_eq!(&dst[1..=len], want, "{label}: output samples");
    };
    if timing {
        checked_case(label, &fixture, &mut dst, run, check);
    } else {
        let result = run(&mut dst);
        check(&dst, result);
    }
}

pub(super) fn scaling<S: Simd, T: ReconSample + std::fmt::Debug + Eq + Into<i64>>(
    timing: bool,
    simd: S,
    selection: Selection,
    depth: u8,
    n: usize,
) {
    let max = (1 << depth) - 1;
    let storage = T::TYPE_NAME;
    let kind = selection.1.backend().kind();
    let params = NoiseParams {
        shift: 8,
        min: 0,
        max,
        extra_bits: depth - 8,
    };
    let mut rng = TestRng(u64::from(SEED));
    let mut samples = |len| {
        (0..len)
            .map(|i| {
                T::try_from_u16(match i % 5 {
                    0 => 0,
                    1 => max as u16,
                    _ => (rng.next() as u16) & max as u16,
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let src = samples(n);
    let luma = samples((2 * n).saturating_sub(1));
    let noise: Vec<i16> = (0..n)
        .map(|_| (rng.next() as i16 & max as i16) - (1 << (depth - 1)))
        .collect();
    let mix = ChromaMix {
        luma_mult: 23,
        mult: -19,
        offset: 7 << (depth - 8),
    };
    let indices = |sub: usize| -> Vec<i16> {
        (0..n)
            .map(|i| {
                let at = i << sub;
                let a = i32::from(luma[at].to_u16());
                let average = if sub == 1 {
                    let b = i32::from(luma[(at + 1).min(luma.len() - 1)].to_u16());
                    round2(a + b, 1)
                } else {
                    a
                };
                (((average * 23 - i32::from(src[i].to_u16()) * 19) >> 6) + mix.offset).clamp(0, max)
                    as i16
            })
            .collect()
    };
    let input_for = |luma: &[T]| {
        fingerprint(
            src.iter()
                .chain(luma)
                .flat_map(|x| x.to_u16().to_le_bytes())
                .chain(noise.iter().flat_map(|x| x.to_le_bytes())),
        )
    };
    let row_layout = |luma_len| {
        format!(
            r#""shape":[{n},1],"sample_type":"{storage}","strides_samples":[{n},{luma_len}],"input_offsets":[0,0],"output_offset":1,"guards":2,"pattern":"lcg","shift":8,"mix":[23,-19,{}],"mutable_state":"overwrite active output","pixels_per_call":{n}"#,
            mix.offset
        )
    };
    let index = indices(1);
    let direct = indices(0);
    for (geometry, sub, luma, expected) in [
        ("420", 1, &luma[..], &index),
        ("444", 0, &luma[..n], &direct),
    ] {
        let work = Work::new(
            format!("film-grain/chroma-index/{depth}bit/{storage}/{geometry}/{n}"),
            depth,
            &row_layout(luma.len()),
            input_for(luma),
        );
        guarded(
            timing,
            &work,
            selection,
            (
                &format!("film-grain.chroma-index.{storage}.{kind}"),
                KernelSource::generic(kind.as_str()),
            ),
            expected,
            i16::MIN,
            |dst| {
                chroma_index_row(
                    simd,
                    dst,
                    black_box(&src),
                    black_box(luma),
                    black_box(sub),
                    Some(mix),
                    depth,
                )
            },
        );
    }
    let input = input_for(&luma);
    let layout = row_layout(luma.len());
    let guard = T::try_from_u16(T::MAX_VALUE).unwrap();
    for spec in ["flat", "bytes", "packed", "wide"] {
        if (spec == "packed" && depth == 8) || (timing && n < 64 && spec != "bytes") {
            continue;
        }
        let coarse: [i32; SCALING_LUT_LEN] = std::array::from_fn(|i| {
            let i = i.min(255) as i32;
            match spec {
                "flat" => 99,
                "bytes" => (17 * i + 31) % 256,
                "packed" => 80 + i / 16,
                _ => 300 + 2 * i,
            }
        });
        let lut = ScaleLut::new(&coarse, depth);
        let table = match &lut.table {
            ScaleTable::Flat(_) => "flat",
            ScaleTable::Bytes { packed: None, .. } => "bytes",
            ScaleTable::Bytes {
                packed: Some(_), ..
            } => "packed",
            ScaleTable::Wide { .. } => "wide",
        };
        assert_eq!(table, spec);
        let scale: Vec<_> = index
            .iter()
            .map(|&i| scale_lut(&coarse, i32::from(i), depth) as i16)
            .collect();
        let input = fingerprint(
            input
                .to_le_bytes()
                .into_iter()
                .chain(coarse.iter().flat_map(|x| x.to_le_bytes()))
                .chain(index.iter().chain(&scale).flat_map(|x| x.to_le_bytes())),
        );
        let make = |op| {
            Work::new(
                format!("film-grain/{op}/{depth}bit/{storage}/{table}/{n}"),
                depth,
                &format!(r#"{layout},"table":"{table}""#),
                input,
            )
        };
        if table != "wide" {
            if !timing {
                let mut got = vec![i16::MIN; n];
                luma_scale_row(simd, &mut got, &src, &lut);
                let want: Vec<_> = src
                    .iter()
                    .map(|v| scale_lut(&coarse, i32::from(v.to_u16()), depth) as i16)
                    .collect();
                assert_eq!(got, want);
            }
            let work = make("scale-index");
            guarded(
                timing,
                &work,
                selection,
                (
                    &format!("film-grain.scale-index.{table}.{kind}"),
                    if matches!(lut.table, ScaleTable::Flat(_)) {
                        KernelSource::Scalar
                    } else {
                        KernelSource::generic(kind.as_str())
                    },
                ),
                &scale,
                i16::MIN,
                |dst| {
                    scale_index_row(simd, dst, black_box(&index), black_box(&lut));
                    Ok(())
                },
            );
        }
        for chroma in [false, true] {
            let work = make(if chroma { "apply-chroma" } else { "apply-luma" });
            let expected: Vec<T> = src
                .iter()
                .zip(&noise)
                .enumerate()
                .map(|(i, (&v, &g))| {
                    let s = if chroma {
                        i32::from(scale[i])
                    } else {
                        scale_lut(&coarse, i32::from(v.to_u16()), depth)
                    };
                    T::try_from_u16(
                        (i32::from(v.to_u16()) + round2(i32::from(g) * s, 8)).clamp(0, max) as u16,
                    )
                    .unwrap()
                })
                .collect();
            macro_rules! apply_case {
                ($operation:expr, $run:expr) => {
                    guarded(
                        timing,
                        &work,
                        selection,
                        (
                            &format!("film-grain.{}.{storage}.{kind}", $operation),
                            KernelSource::generic(kind.as_str()),
                        ),
                        &expected,
                        guard,
                        $run,
                    )
                };
            }
            match (chroma, &lut.table) {
                (false, _) => apply_case!(format_args!("luma.{table}"), |dst| {
                    add_luma_noise_row(
                        simd,
                        dst,
                        black_box(&src),
                        black_box(&lut),
                        black_box(&noise),
                        params,
                    )
                }),
                (true, ScaleTable::Wide { planes, tail }) => {
                    apply_case!("chroma.wide-table", |dst| {
                        add_wide_scale_noise_row(
                            simd,
                            dst,
                            black_box(&src),
                            Some(black_box(&index)),
                            black_box(&noise),
                            planes,
                            *tail,
                            depth,
                            params,
                        )
                    });
                }
                (true, _) => apply_case!("chroma.noise", |dst| {
                    add_noise_row(
                        simd,
                        dst,
                        black_box(&src),
                        black_box(&scale),
                        black_box(&noise),
                        params,
                    )
                }),
            }
        }
    }
}

#[test]
fn row_kernels_match_scalar_oracle_across_lengths_and_tables() {
    let selection = policy_and_backend();
    splot_core::with_simd!(selection.1.backend(), simd => {
        for len in [0, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 97] {
            scaling::<_, u8>(false, simd, selection, 8, len);
            scaling::<_, u16>(false, simd, selection, 8, len);
            scaling::<_, u16>(false, simd, selection, 10, len);
        }
        let mut bytes = [0; 4];
        let bad = NoiseParams { shift: 8, min: 0, max: 300, extra_bits: 0 };
        assert!(matches!(
            add_noise_row(simd, &mut bytes, &[0u8; 4], &[1; 4], &[1; 4], bad),
            Err(crate::ReconError::SampleValueUnsupportedStorage { .. })
        ));
        assert!(matches!(
            chroma_index_row(simd, &mut [0; 4], &[0u8; 4], &[0u8; 6], 1, None, 8),
            Err(crate::ReconError::BufferLengthMismatch { .. })
        ));
    });
}
