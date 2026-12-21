// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::film_grain::{
    ChromaMix, NoiseParams, ScaleLut, ScaleTable, add_noise_row, chroma_index_row,
    scale::{add_luma_noise_row, add_wide_scale_noise_row, scale_index_row},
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
    for (sample, &exp) in dst[1..=len].iter_mut().zip(want) {
        if exp == guard {
            *sample = T::default();
        }
    }
    let mut fixture = work.fixture(selection, implementation);
    fixture.input_fingerprint = fingerprint(
        work.input
            .to_le_bytes()
            .into_iter()
            .chain(dst.iter().flat_map(|&s| s.into().to_le_bytes())),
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
    len: usize,
) {
    let (max_val, storage, kind) = ((1 << depth) - 1, T::TYPE_NAME, selection.1.backend().kind());
    let params = NoiseParams {
        shift: 8,
        min: 0,
        max: max_val,
        extra_bits: depth - 8,
    };
    let mut rng = TestRng(u64::from(SEED));
    let mut make_samples = |count| -> Vec<T> {
        (0..count)
            .map(|idx| {
                T::try_from_u16(match idx % 5 {
                    0 => 0,
                    1 => max_val as u16,
                    _ => (rng.next() as u16) & max_val as u16,
                })
                .unwrap()
            })
            .collect()
    };
    let (src, luma) = (make_samples(len), make_samples((2 * len).saturating_sub(1)));
    let noise: Vec<i16> = (0..len)
        .map(|_| (rng.next() as i16 & max_val as i16) - (1 << (depth - 1)))
        .collect();
    let mix = ChromaMix {
        luma_mult: 23,
        mult: -19,
        offset: 7 << (depth - 8),
    };
    let indices = |sub: usize| -> Vec<i16> {
        (0..len)
            .map(|idx| {
                let at = idx << sub;
                let first = i32::from(luma[at].to_u16());
                let avg = if sub == 1 {
                    round2(
                        first + i32::from(luma[(at + 1).min(luma.len() - 1)].to_u16()),
                        1,
                    )
                } else {
                    first
                };
                (((avg * 23 - i32::from(src[idx].to_u16()) * 19) >> 6) + mix.offset)
                    .clamp(0, max_val) as i16
            })
            .collect()
    };
    let input_for = |luma: &[T]| {
        fingerprint(
            src.iter()
                .chain(luma)
                .flat_map(|v| v.to_u16().to_le_bytes())
                .chain(noise.iter().flat_map(|v| v.to_le_bytes())),
        )
    };
    let row_layout = |luma_len| {
        format!(
            r#""shape":[{len},1],"sample_type":"{storage}","strides_samples":[{len},{luma_len}],"input_offsets":[0,0],"output_offset":1,"guards":2,"pattern":"lcg","shift":8,"mix":[23,-19,{}],"mutable_state":"overwrite active output","pixels_per_call":{len}"#,
            mix.offset
        )
    };
    let (index, direct) = (indices(1), indices(0));
    for (geometry, sub, luma_slice, expected) in [
        ("420", 1, &luma[..], &index),
        ("444", 0, &luma[..len], &direct),
    ] {
        let work = Work::new(
            format!("film-grain/chroma-index/{depth}bit/{storage}/{geometry}/{len}"),
            depth,
            &row_layout(luma_slice.len()),
            input_for(luma_slice),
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
                    crate::KernelSelection::of(selection.1),
                    dst,
                    black_box(&src),
                    black_box(luma_slice),
                    black_box(sub),
                    Some(mix),
                    depth,
                )
            },
        );
    }
    let (input, layout, guard) = (
        input_for(&luma),
        row_layout(luma.len()),
        T::try_from_u16(T::MAX_VALUE).unwrap(),
    );
    for spec in ["flat", "bytes", "packed", "wide"] {
        if (spec == "packed" && depth == 8) || (timing && len < 64 && spec != "bytes") {
            continue;
        }
        let coarse: [i32; SCALING_LUT_LEN] = std::array::from_fn(|idx| {
            let pos = idx.min(255) as i32;
            match spec {
                "flat" => 99,
                "bytes" => (17 * pos + 31) % 256,
                "packed" => 80 + pos / 16,
                _ => 300 + 2 * pos,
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
            .map(|&idx| scale_lut(&coarse, i32::from(idx), depth) as i16)
            .collect();
        let case_input = fingerprint(
            input
                .to_le_bytes()
                .into_iter()
                .chain(coarse.iter().flat_map(|v| v.to_le_bytes()))
                .chain(index.iter().chain(&scale).flat_map(|v| v.to_le_bytes())),
        );
        let make = |op| {
            Work::new(
                format!("film-grain/{op}/{depth}bit/{storage}/{table}/{len}"),
                depth,
                &format!(r#"{layout},"table":"{table}""#),
                case_input,
            )
        };
        if table != "wide" {
            let source = if matches!(lut.table, ScaleTable::Flat(_)) {
                KernelSource::Scalar
            } else {
                KernelSource::generic(kind.as_str())
            };
            guarded(
                timing,
                &make("scale-index"),
                selection,
                (&format!("film-grain.scale-index.{table}.{kind}"), source),
                &scale,
                i16::MIN,
                |dst| {
                    scale_index_row(
                        simd,
                        crate::KernelSelection::of(selection.1),
                        dst,
                        black_box(&index),
                        black_box(&lut),
                    );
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
                .map(|(idx, (&val, &grain))| {
                    let sc = if chroma {
                        i32::from(scale[idx])
                    } else {
                        scale_lut(&coarse, i32::from(val.to_u16()), depth)
                    };
                    T::try_from_u16(
                        (i32::from(val.to_u16()) + round2(i32::from(grain) * sc, 8))
                            .clamp(0, max_val) as u16,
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
                (false, _) => apply_case!(format_args!("luma.{table}"), |dst| add_luma_noise_row(
                    simd,
                    crate::KernelSelection::of(selection.1),
                    dst,
                    black_box(&src),
                    black_box(&lut),
                    black_box(&noise),
                    params
                )),
                (
                    true,
                    ScaleTable::Wide {
                        planes,
                        coarse,
                        tail,
                    },
                ) => {
                    apply_case!("chroma.wide-table", |dst| add_wide_scale_noise_row(
                        simd,
                        crate::KernelSelection::of(selection.1),
                        dst,
                        black_box(&src),
                        Some(black_box(&index)),
                        black_box(&noise),
                        planes,
                        coarse,
                        *tail,
                        depth,
                        params
                    ));
                }
                (true, _) => apply_case!("chroma.noise", |dst| add_noise_row(
                    simd,
                    crate::KernelSelection::of(selection.1),
                    dst,
                    black_box(&src),
                    black_box(&scale),
                    black_box(&noise),
                    params
                )),
            }
        }
    }
}

#[test]
fn row_kernels_match_scalar_oracle_across_lengths_and_tables() {
    let selection = policy_and_backend();
    let kernels = crate::KernelSelection::of(selection.1);
    splot_core::with_simd!(selection.1.backend(), simd => {
        for len in [0, 1, 7, 15, 16, 17, 31, 32, 33, 63, 64, 65, 97, 1920] {
            scaling::<_, u8>(false, simd, selection, 8, len);
            if len != 1920 { scaling::<_, u16>(false, simd, selection, 8, len); }
            scaling::<_, u16>(false, simd, selection, 10, len);
        }
        let bad = NoiseParams { shift: 8, min: 0, max: 300, extra_bits: 0 };
        assert!(matches!(add_noise_row(simd, kernels, &mut [0; 4], &[0u8; 4], &[1; 4], &[1; 4], bad), Err(crate::ReconError::SampleValueUnsupportedStorage { .. })));
        assert!(matches!(chroma_index_row(simd, kernels, &mut [0; 4], &[0u8; 4], &[0u8; 6], 1, None, 8), Err(crate::ReconError::BufferLengthMismatch { .. })));
    });
}
