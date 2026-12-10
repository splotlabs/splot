// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::hint::black_box;

use super::{fixture, kernel_timing, samples};
use kernel_timing::{checked_case, fingerprint, selected_case};
use splot_core::simd::{ResolvedBackend, SimdPolicy};
use splot_recon::*;

const SEED: u32 = 0x9835_67ab;
const GUARD: u16 = 33;
const SOURCE_STRIDE: usize = 64;
const Y_ORIGIN: (usize, usize) = (4, 3);
const UV_ORIGIN: (usize, usize) = (3, 3);

type Host = (SimdPolicy, ResolvedBackend);

fn sample_fingerprint<T: ReconSample>(samples: &[T]) -> u64 {
    fingerprint(
        samples
            .iter()
            .flat_map(|sample| sample.to_u16().to_le_bytes()),
    )
}

fn reference_pixel(filter: &CdefBlockFilter, at: impl Fn(isize, isize) -> u16) -> u16 {
    let fetch = |dir: usize, k: usize, sign: isize| {
        let [dy, dx] = CDEF_DIRECTIONS[dir & 7][k];
        let value = at(sign * dx as isize, sign * dy as isize);
        CdefTap {
            value: i32::from(value),
            available: value != CDEF_UNAVAILABLE,
        }
    };
    cdef_filter_sample(
        &CdefSampleTaps {
            center: i32::from(at(0, 0)),
            primary: core::array::from_fn(|k| [fetch(filter.dir, k, -1), fetch(filter.dir, k, 1)]),
            secondary: core::array::from_fn(|k| {
                [-1, 1].map(|s| [fetch(filter.dir + 6, k, s), fetch(filter.dir + 2, k, s)])
            }),
        },
        filter.pri_str,
        filter.sec_str,
        filter.damping,
        filter.coeff_shift,
    ) as u16
}

fn compare<T: ReconSample>(label: &str, observed: &[T], expected: &[u16]) {
    assert_eq!(observed.len(), expected.len());
    for (i, (&got, &want)) in observed.iter().zip(expected).enumerate() {
        assert_eq!(got.to_u16(), want, "{label}, sample {i}");
    }
}

fn direction(depth: BitDepth, read: impl Fn(usize, usize) -> u16) -> (usize, i32) {
    cdef_direction_scalar(&core::array::from_fn(|y| {
        core::array::from_fn(|x| i32::from(read(x, y) >> (depth.bits() - 8)) - 128)
    }))
}

fn direction_and_blocks<T: ReconSample>(
    host: Host,
    depth: BitDepth,
    pad: &[u16; CDEF_PADDED_AREA],
) {
    let backend = host.1.backend();
    let bits = depth.bits();
    let shift = u32::from(bits - 8);
    let label = format!("recon/cdef_direction/8x8/{bits}bit");
    if selected_case(&label) {
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cdef-direction","bit_depth":{bits},"shape":[8,8],"source_stride":{CDEF_PADDED_SIDE},"source_offset":[2,2],"seed":{SEED},"cache_mode":"hot"}}"#
        );
        let route = format!("cdef.direction.fearless.{}", backend.kind());
        let case = fixture(host, &label, &descriptor, sample_fingerprint(pad), &route);
        checked_case(
            &label,
            &case,
            &mut (),
            |()| cdef_direction_padded_with(backend, black_box(pad), shift),
            |(), got| {
                assert_eq!(
                    got,
                    direction(depth, |x, y| pad[(y + 2) * CDEF_PADDED_SIDE + x + 2]),
                    "{label}"
                );
            },
        );
    }
    for (name, boundary, width, height, pri, sec) in [
        ("cdef_interior", false, 8, 8, 6, 2),
        ("cdef_boundary", true, 8, 8, 6, 2),
        ("cdef_boundary_primary", true, 4, 7, 6, 0),
        ("cdef_boundary_secondary", true, 4, 7, 0, 2),
    ] {
        let label = format!("recon/{name}/{width}x{height}/{bits}bit");
        if !selected_case(&label) {
            continue;
        }
        let mut pad = *pad;
        if boundary {
            pad[..2 * CDEF_PADDED_SIDE].fill(CDEF_UNAVAILABLE);
        }
        let filter = CdefBlockFilter {
            pri_str: pri << shift,
            sec_str: sec << shift,
            damping: 4 + shift as i32,
            dir: 3,
            coeff_shift: shift,
        };
        let stride = if width == 8 { 8 } else { 6 };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cdef-block","bit_depth":{bits},"storage":"{}","shape":[{width},{height}],"source_stride":{CDEF_PADDED_SIDE},"source_offset":[2,2],"output_stride":{stride},"output_offset":1,"initial_sample":{GUARD},"boundary":{boundary},"direction":3,"primary_strength":{},"secondary_strength":{},"damping":{},"seed":{SEED},"pixels_per_call":{},"cache_mode":"hot"}}"#,
            T::TYPE_NAME,
            filter.pri_str,
            filter.sec_str,
            filter.damping,
            width * height
        );
        let route = format!(
            "cdef.block.{}.{}",
            if boundary {
                "unavailable-taps"
            } else {
                "interior"
            },
            backend.kind()
        );
        let case = fixture(host, &label, &descriptor, sample_fingerprint(&pad), &route);
        let mut output = vec![T::try_from_u16(GUARD).unwrap(); stride * height + 2];
        let count = output.len() - 1;
        let call = if boundary {
            cdef_filter_block_boundary_to_valid_stride_with
        } else {
            cdef_filter_block_interior_to_valid_stride_with
        };
        checked_case(
            &label,
            &case,
            output.as_mut_slice(),
            |out| {
                call(
                    backend,
                    black_box(&pad),
                    width,
                    height,
                    &filter,
                    &mut out[1..count],
                    stride,
                )
            },
            |out, ok| {
                assert!(ok, "{label}");
                let mut expected = vec![GUARD; out.len()];
                for y in 0..height {
                    for x in 0..width {
                        expected[1 + y * stride + x] = reference_pixel(&filter, |dx, dy| {
                            pad[(y + 2).wrapping_add_signed(dy) * CDEF_PADDED_SIDE
                                + (x + 2).wrapping_add_signed(dx)]
                        });
                    }
                }
                compare(&label, out, &expected);
            },
        );
    }
}

fn chroma_pair<T: ReconSample>(host: Host, depth: BitDepth, pad: &[u16; CDEF_PADDED_AREA]) {
    let backend = host.1.backend();
    let bits = depth.bits();
    let shift = u32::from(bits - 8);
    let filter = CdefBlockFilter {
        pri_str: 6 << shift,
        sec_str: 2 << shift,
        damping: 4 + shift as i32,
        dir: 3,
        coeff_shift: shift,
    };
    let label = format!("recon/cdef_chroma_pair/4x4/{bits}bit");
    if selected_case(&label) {
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"cdef-chroma-pair","bit_depth":{bits},"storage":"u16","shape":[4,4,2],"source_stride":{CDEF_PAIR_STRIDE},"source_offset":[4,2],"output_stride":8,"output_offset":1,"initial_sample":{GUARD},"direction":3,"primary_strength":{},"secondary_strength":{},"damping":{},"seed":{SEED},"pixels_per_call":32,"cache_mode":"hot"}}"#,
            filter.pri_str, filter.sec_str, filter.damping
        );
        let route = format!("cdef.chroma-pair.fearless.{}", backend.kind());
        let case = fixture(host, &label, &descriptor, sample_fingerprint(pad), &route);
        let mut output = [GUARD; CDEF_PAIR_OUTPUT + 2];
        checked_case(
            &label,
            &case,
            &mut output,
            |out| {
                cdef_filter_block_chroma_pair_with(
                    backend,
                    black_box(pad),
                    4,
                    &filter,
                    out[1..1 + CDEF_PAIR_OUTPUT].as_mut_array().unwrap(),
                )
            },
            |out, ok| {
                assert!(ok, "{label}");
                let mut expected = [GUARD; CDEF_PAIR_OUTPUT + 2];
                for i in 0..CDEF_PAIR_OUTPUT {
                    let (y, x, plane) = (i / 8 + 2, (i % 8) / 2 + 2, i % 2);
                    expected[1 + i] = reference_pixel(&filter, |dx, dy| {
                        pad[y.wrapping_add_signed(dy) * CDEF_PAIR_STRIDE
                            + 2 * x.wrapping_add_signed(dx)
                            + plane]
                    });
                }
                compare(&label, out, &expected);
            },
        );
    }
    let label = format!("recon/cdef_publish_pair/4x4/{bits}bit");
    if !selected_case(&label) {
        return;
    }
    let words: [u16; CDEF_PAIR_OUTPUT] = pad[..CDEF_PAIR_OUTPUT].try_into().unwrap();
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"cdef-publish-pair","bit_depth":{bits},"storage":"{}","shape":[4,4,2],"source_stride":8,"output_stride":4,"output_offset":1,"initial_sample":{GUARD},"seed":{SEED},"pixels_per_call":32,"cache_mode":"hot"}}"#,
        T::TYPE_NAME
    );
    let route = format!("cdef.publish.{}.{}", backend.kind(), T::TYPE_NAME);
    let case = fixture(
        host,
        &label,
        &descriptor,
        sample_fingerprint(&words),
        &route,
    );
    let mut output = [[T::try_from_u16(GUARD).unwrap(); 18]; 2];
    checked_case(
        &label,
        &case,
        &mut output,
        |[u, v]| {
            cdef_publish_chroma_pair_with(
                backend,
                black_box(&words),
                [(&mut u[1..17], 4), (&mut v[1..17], 4)],
            )
        },
        |out, ok| {
            assert!(ok, "{label}");
            for (plane, samples) in out.iter().enumerate() {
                let mut expected = [GUARD; 18];
                for i in 0..16 {
                    expected[i + 1] = words[2 * i + plane];
                }
                compare(&label, samples, &expected);
            }
        },
    );
}

fn gather<T: ReconSample>(host: Host, depth: BitDepth, input: &[T], packed: bool, pair: bool) {
    let backend = host.1.backend();
    let bits = depth.bits();
    let (name, width, height, source_width, (x, y), w, h, step) = match (pair, packed) {
        (false, false) => ("cdef_gather", 32, 8, 44, Y_ORIGIN, 12, 12, 8),
        (false, true) => ("cdef_gather_bytes", 32, 8, 44, Y_ORIGIN, 12, 12, 8),
        (true, false) => ("cdef_gather_pair", 16, 4, 22, UV_ORIGIN, 8, 8, 4),
        (true, true) => ("cdef_gather_pair_bytes", 16, 4, 22, UV_ORIGIN, 8, 8, 4),
    };
    let label = format!("recon/{name}/{width}x{height}/{bits}bit");
    if !selected_case(&label) {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    let minpos = backend.avx2_token().is_some();
    #[cfg(not(target_arch = "x86_64"))]
    let minpos = false;
    let bounds = if minpos {
        "avx2.minpos".to_string()
    } else {
        format!("fearless.{}.reduced", backend.kind())
    };
    let route = format!("cdef.{name}.{bounds}.{}", T::TYPE_NAME);
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"{name}","bit_depth":{bits},"storage":"{}","shape":[{width},{height}],"source_stride":{SOURCE_STRIDE},"source_width":{source_width},"source_origin":[{x},{y}],"v_offset_samples":{},"packed":{packed},"initial_state":"zeroed reusable scratch","seed":{SEED},"cache_mode":"hot"}}"#,
        T::TYPE_NAME,
        if pair { 32 } else { 0 }
    );
    let case = fixture(host, &label, &descriptor, sample_fingerprint(input), &route);
    let sample = |delta: usize, col: usize, row: usize| {
        input[delta + (y + row - 2) * SOURCE_STRIDE + x + col - 2].to_u16()
    };
    if pair {
        checked_case(
            &label,
            &case,
            &mut CdefPairSegment::default(),
            |out| {
                if packed {
                    let bytes = T::u8_slice(input).unwrap();
                    out.gather_bytes_with(
                        backend,
                        bytes,
                        &bytes[32..],
                        source_width,
                        SOURCE_STRIDE,
                        (x, y),
                    )
                } else {
                    out.gather_with(
                        backend,
                        input,
                        &input[32..],
                        source_width,
                        SOURCE_STRIDE,
                        (x, y),
                    )
                }
            },
            |out, ok| {
                assert!(ok, "{label}");
                for b in 0..CDEF_SEGMENT_BLOCKS {
                    let mut lo = [u16::MAX; 2];
                    let mut hi = [0; 2];
                    for row in 0..h {
                        let packed_row = packed.then(|| out.packed_window_row(b, row).unwrap());
                        for col in 0..w {
                            for plane in 0..2 {
                                let expected = sample(32 * plane, step * b + col, row);
                                let lane = 2 * col + plane;
                                let got = packed_row.map_or_else(
                                    || out.block(b).unwrap()[row * CDEF_PAIR_SEGMENT_STRIDE + lane],
                                    |row| row[lane],
                                );
                                assert_eq!(
                                    got, expected,
                                    "{label}, block {b}, row {row}, lane {lane}"
                                );
                                lo[plane] = lo[plane].min(expected);
                                hi[plane] = hi[plane].max(expected);
                            }
                        }
                    }
                    assert_eq!(
                        out.range(b),
                        Some((hi[0] - lo[0]).max(hi[1] - lo[1])),
                        "{label}, block {b}"
                    );
                }
            },
        );
    } else {
        checked_case(
            &label,
            &case,
            &mut CdefLumaSegment::default(),
            |out| {
                if packed {
                    out.gather_bytes_with(
                        backend,
                        T::u8_slice(input).unwrap(),
                        source_width,
                        SOURCE_STRIDE,
                        (x, y),
                    )
                } else {
                    out.gather_with(backend, input, source_width, SOURCE_STRIDE, (x, y))
                }
            },
            |out, ok| {
                assert!(ok, "{label}");
                for b in 0..CDEF_SEGMENT_BLOCKS {
                    let (mut lo, mut hi) = (u16::MAX, 0);
                    for row in 0..h {
                        let packed_row = packed.then(|| out.packed_window_row(b, row).unwrap());
                        for col in 0..w {
                            let expected = sample(0, step * b + col, row);
                            let got = packed_row.map_or_else(
                                || out.block(b).unwrap()[row * CDEF_SEGMENT_STRIDE + col],
                                |row| row[col],
                            );
                            assert_eq!(
                                got, expected,
                                "{label}, block {b}, row {row}, column {col}"
                            );
                            lo = lo.min(expected);
                            hi = hi.max(expected);
                        }
                    }
                    assert_eq!(out.range(b), Some([lo, hi]), "{label}, block {b}");
                }
            },
        );
    }
}

fn segment_output<'a, T>(
    [luma, u, v]: &'a mut [Vec<T>; 3],
    uv: &'a CdefPairSegment,
) -> CdefSegmentOutput<'a, T> {
    (
        (&mut luma[1..321], 40),
        Some((uv, [(&mut u[1..81], 20), (&mut v[1..81], 20)])),
    )
}

fn segment<T: ReconSample>(
    host: Host,
    depth: BitDepth,
    input: &[T],
    packed: bool,
    spread: Option<u16>,
) {
    let backend = host.1.backend();
    let bits = depth.bits();
    let label = if let Some(spread) = spread {
        format!("recon/cdef_segment_rebased/{bits}bit/spread{spread}/32x8")
    } else if packed {
        format!("recon/cdef_segment_bytes/32x8/{bits}bit")
    } else {
        format!("recon/cdef_segment/32x8/{bits}bit")
    };
    if !selected_case(&label) {
        return;
    }
    let strengths = CdefStrengths {
        y_pri: 6,
        y_sec: 2,
        uv_pri: 3,
        uv_sec: 1,
        damping: 4,
        coeff_shift: u32::from(bits - 8),
        uv_dir: CDEF_UV_DIR[1][1],
    };
    let unit = CdefUnitFilters::new(&strengths);
    let (mut y, mut uv) = (CdefLumaSegment::default(), CdefPairSegment::default());
    let mode = if packed {
        let bytes = T::u8_slice(input).unwrap();
        assert!(unit.luma_bytes_suffice() && unit.chroma_bytes_suffice());
        assert!(y.gather_bytes_with(backend, bytes, 44, SOURCE_STRIDE, Y_ORIGIN));
        assert!(uv.gather_bytes_with(backend, bytes, &bytes[32..], 22, SOURCE_STRIDE, UV_ORIGIN));
        assert!(y.block(0).is_none() && uv.block(0).is_none());
        "packed"
    } else {
        assert!(y.gather_with(backend, input, 44, SOURCE_STRIDE, Y_ORIGIN));
        assert!(uv.gather_with(backend, input, &input[32..], 22, SOURCE_STRIDE, UV_ORIGIN));
        "padded"
    };
    let pattern = spread.map_or_else(
        || "full-range".to_string(),
        |spread| format!("400-plus-{spread}"),
    );
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"cdef-segment","bit_depth":{bits},"storage":"{}","shape":[32,8],"chroma_shape":[16,4,2],"source_stride":{SOURCE_STRIDE},"luma_origin":[4,3],"chroma_origin":[3,3],"v_offset_samples":32,"output_strides":[40,20,20],"output_offsets":[1,1,1],"initial_sample":{GUARD},"luma_strengths":[6,2],"chroma_strengths":[3,1],"base_damping":4,"enabled_blocks":4,"fill_flat":true,"initial_state":"prepared tap windows","pattern":"{pattern}","seed":{SEED},"pixels_per_call":384,"cache_mode":"hot"}}"#,
        T::TYPE_NAME
    );
    let mut output = [320, 80, 80].map(|n| vec![T::try_from_u16(GUARD).unwrap(); n + 2]);
    let blocks = [CdefSegmentBlock {
        luma: true,
        chroma: true,
    }; CDEF_SEGMENT_BLOCKS];
    let mut routes = Vec::new();
    assert!(
        cdef_filter_segment_trace_with(
            backend,
            &y,
            &unit,
            blocks,
            [true; 3],
            segment_output(&mut output.clone(), &uv),
            &mut |route| routes.push(route)
        ),
        "{label}"
    );
    routes.sort_unstable();
    routes.dedup();
    let route = format!(
        "cdef.segment.{}.{mode}.{}",
        backend.kind(),
        routes.join(".")
    );
    let workload = format!("recon/cdef_segment/32x8/{bits}bit/{pattern}");
    let case = fixture(
        host,
        &workload,
        &descriptor,
        sample_fingerprint(input),
        &route,
    );
    checked_case(
        &label,
        &case,
        &mut output,
        |out| {
            cdef_filter_segment_with(
                backend,
                black_box(&y),
                &unit,
                blocks,
                [true; 3],
                segment_output(out, &uv),
            )
        },
        |out, ok| {
            assert!(ok, "{label}");
            let mut expected = [322, 82, 82].map(|len| vec![GUARD; len]);
            let sample = |plane: usize, x: usize, y: usize| {
                input[if plane == 2 { 32 } else { 0 } + y * SOURCE_STRIDE + x].to_u16()
            };
            for block in 0..CDEF_SEGMENT_BLOCKS {
                let (dir, var) = direction(depth, |x, y| {
                    sample(0, Y_ORIGIN.0 + 8 * block + x, Y_ORIGIN.1 + y)
                });
                let [luma, chroma] = strengths.filters(dir, var);
                for (plane, (width, height, stride, (x0, y0), filter)) in [
                    (8, 8, 40, Y_ORIGIN, luma),
                    (4, 4, 20, UV_ORIGIN, chroma),
                    (4, 4, 20, UV_ORIGIN, chroma),
                ]
                .into_iter()
                .enumerate()
                {
                    if filter.pri_str == 0 && filter.sec_str == 0 {
                        continue;
                    }
                    for y in 0..height {
                        for x in 0..width {
                            let sx = x0 + width * block + x;
                            let sy = y0 + y;
                            expected[plane][1 + y * stride + width * block + x] =
                                reference_pixel(&filter, |dx, dy| {
                                    sample(
                                        plane,
                                        sx.wrapping_add_signed(dx),
                                        sy.wrapping_add_signed(dy),
                                    )
                                });
                        }
                    }
                }
            }
            for (out, expected) in out.iter().zip(expected) {
                compare(&label, out, &expected);
            }
        },
    );
}

pub(super) fn run<T: ReconSample>(host: Host, depth: BitDepth) {
    let input = samples::<T>(SOURCE_STRIDE * 64, depth);
    let pad = std::array::from_fn(|i| input[i].to_u16());
    direction_and_blocks::<T>(host, depth, &pad);
    chroma_pair::<T>(host, depth, &pad);
    gather(host, depth, &input, false, false);
    gather(host, depth, &input, false, true);
    segment(host, depth, &input, false, None);
    if T::u8_slice(&input).is_some() {
        gather(host, depth, &input, true, false);
        gather(host, depth, &input, true, true);
        segment(host, depth, &input, true, None);
    } else {
        for spread in [127, 255] {
            let rebased: Vec<_> = input
                .iter()
                .enumerate()
                .map(|(i, &sample)| {
                    let value = match i % 4 {
                        0 => 0,
                        1 => spread,
                        _ => sample.to_u16() & spread,
                    };
                    T::try_from_u16(400 + value).unwrap()
                })
                .collect();
            segment(host, depth, &rebased, false, Some(spread));
        }
    }
}
