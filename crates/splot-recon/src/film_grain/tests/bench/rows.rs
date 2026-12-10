// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::film_grain::{
    ChromaMix, NoiseParams, ScaleLut, ScaleTable, add_noise_row, chroma_index_row,
    scale::{add_luma_noise_row, add_wide_scale_noise_row, scale_index_row},
};

pub(super) fn guarded<T: Copy + std::fmt::Debug + Eq>(
    work: &Work,
    selection: Selection,
    label: &str,
    route: &str,
    want: &[T],
    guard: T,
    mut run: impl FnMut(&mut [T]) -> crate::Result<()>,
) {
    if !selected_case(label) {
        return;
    }
    let len = want.len();
    let mut dst = vec![guard; len + 2];
    let guarded_work = Work {
        id: work.id.clone(),
        descriptor: work.descriptor.clone(),
        input: fingerprint(
            work.input
                .to_le_bytes()
                .into_iter()
                .chain(format!("{guard:?}:{}", dst.len()).bytes()),
        ),
        production_dispatch: false,
    };
    guarded_work.measure(
        selection,
        label,
        route,
        &mut dst,
        |dst| run(black_box(&mut dst[1..=len])),
        |dst, result| {
            result.unwrap();
            assert_eq!(
                (dst[0], dst[len + 1]),
                (guard, guard),
                "{label}: output guards"
            );
            assert_eq!(&dst[1..=len], want, "{label}: output samples");
        },
    );
}

pub(super) fn scaling<S: Simd, T: ReconSample + std::fmt::Debug + Eq>(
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
            .map(|_| T::try_from_u16((rng.next() as u16) & max as u16).unwrap())
            .collect::<Vec<_>>()
    };
    let src = samples(n);
    let luma = samples(2 * n - 1);
    let noise: Vec<i16> = (0..n)
        .map(|_| (rng.next() as i16 & max as i16) - (1 << (depth - 1)))
        .collect();
    let mix = ChromaMix {
        luma_mult: 23,
        mult: -19,
        offset: 7 << (depth - 8),
    };
    let index: Vec<i16> = (0..n)
        .map(|i| {
            let a = i32::from(luma[2 * i].to_u16());
            let b = i32::from(luma[(2 * i + 1).min(luma.len() - 1)].to_u16());
            (((round2(a + b, 1) * 23 - i32::from(src[i].to_u16()) * 19) >> 6) + mix.offset)
                .clamp(0, max) as i16
        })
        .collect();
    let input = fingerprint(
        src.iter()
            .chain(&luma)
            .flat_map(|x| x.to_u16().to_le_bytes())
            .chain(noise.iter().flat_map(|x| x.to_le_bytes())),
    );
    let layout = format!(
        r#""shape":[{n},1],"sample_type":"{storage}","strides_samples":[{n},{}],"input_offsets":[0,0],"output_offset":1,"guards":2,"pattern":"lcg","shift":8,"mix":[23,-19,{}],"mutable_state":"overwrite active output","samples_per_call":{n}"#,
        luma.len(),
        mix.offset
    );
    let label = format!("film-grain/chroma-index/{depth}bit/{storage}/420/{n}");
    let work = Work::new(label.clone(), depth, &layout, input);
    guarded(
        &work,
        selection,
        &label,
        &format!("film-grain.chroma-index.{kind}"),
        &index,
        i16::MIN,
        |dst| {
            chroma_index_row(
                simd,
                dst,
                black_box(&src),
                black_box(&luma),
                1,
                Some(mix),
                depth,
            )
        },
    );
    let guard = T::try_from_u16(T::MAX_VALUE).unwrap();
    for spec in ["flat", "bytes", "packed", "wide"] {
        if (spec == "packed" && depth == 8) || (n < 64 && spec != "bytes") {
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
        let lut_bytes: Vec<u8> = match &lut.table {
            ScaleTable::Flat(value) => vec![*value],
            ScaleTable::Bytes { table, packed } => {
                let mut bytes = table.to_vec();
                if let Some(p) = packed {
                    bytes.extend(p.bytes);
                    bytes.extend(p.min_s.to_le_bytes());
                    bytes.extend(p.min_d.to_le_bytes());
                    bytes.push(p.s_bits);
                }
                bytes
            }
            ScaleTable::Wide { planes, tail } => planes
                .iter()
                .flatten()
                .copied()
                .chain(tail.to_le_bytes())
                .collect(),
        };
        let input = fingerprint(
            input
                .to_le_bytes()
                .into_iter()
                .chain(coarse.iter().flat_map(|x| x.to_le_bytes()))
                .chain(lut_bytes)
                .chain(index.iter().chain(&scale).flat_map(|v| v.to_le_bytes())),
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
            let work = make("scale-index");
            guarded(
                &work,
                selection,
                &work.id,
                &format!("film-grain.scale-index.{table}.{kind}"),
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
            for native in [false, true] {
                let mode = if native { "native" } else { "portable" };
                let label = format!("{}/{mode}", work.id);
                if !selected_case(&label) {
                    continue;
                }
                #[cfg(target_arch = "x86_64")]
                if native && let Some(wide) = crate::KernelSelection::of(selection.1).wide() {
                    macro_rules! wide_row {
                        ($src:expr,$cast:ident,$grain:ident,$luma:ident) => {
                            if chroma && !matches!(&lut.table, ScaleTable::Wide { .. }) {
                                guarded(
                                    &work,
                                    selection,
                                    &label,
                                    concat!("film-grain.", stringify!($grain), ".avx512"),
                                    &expected,
                                    guard,
                                    |dst| {
                                        (wide.$grain)(
                                            T::$cast(dst).unwrap(),
                                            black_box($src),
                                            black_box(&scale),
                                            black_box(&noise),
                                            params,
                                        )
                                    },
                                );
                                continue;
                            }
                            if !chroma && let ScaleTable::Bytes { table, .. } = &lut.table {
                                guarded(
                                    &work,
                                    selection,
                                    &label,
                                    concat!("film-grain.", stringify!($luma), ".avx512"),
                                    &expected,
                                    guard,
                                    |dst| {
                                        (wide.$luma)(
                                            T::$cast(dst).unwrap(),
                                            black_box($src),
                                            black_box(table),
                                            black_box(&noise),
                                            params,
                                        )
                                    },
                                );
                                continue;
                            }
                        };
                    }
                    if let Some(bytes) = T::u8_slice(&src) {
                        wide_row!(bytes, u8_slice_mut, grain_u8, luma_grain_u8);
                    } else if let Some(words) = T::u16_slice(&src) {
                        wide_row!(words, u16_slice_mut, grain_u16, luma_grain_u16);
                    }
                }
                if !chroma {
                    guarded(
                        &work,
                        selection,
                        &label,
                        &format!("film-grain.luma.{table}.{kind}"),
                        &expected,
                        guard,
                        |dst| {
                            add_luma_noise_row(
                                simd,
                                dst,
                                black_box(&src),
                                black_box(&lut),
                                black_box(&noise),
                                params,
                            )
                        },
                    );
                } else if let ScaleTable::Wide { planes, tail } = &lut.table {
                    guarded(
                        &work,
                        selection,
                        &label,
                        &format!("film-grain.chroma.wide-table.{kind}"),
                        &expected,
                        guard,
                        |dst| {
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
                        },
                    );
                } else {
                    guarded(
                        &work,
                        selection,
                        &label,
                        &format!("film-grain.chroma.noise.{kind}"),
                        &expected,
                        guard,
                        |dst| {
                            add_noise_row::<_, _, false>(
                                simd,
                                dst,
                                black_box(&src),
                                black_box(&scale),
                                black_box(&noise),
                                params,
                            )
                        },
                    );
                }
            }
        }
    }
}
