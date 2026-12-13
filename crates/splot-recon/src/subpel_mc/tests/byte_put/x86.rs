// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::PlaneSlice;
use crate::subpel_mc::{
    SubpelPredictParams,
    block::{self, Sink},
    eight_bit::{self, avx2},
    portable, search_window,
};
use splot_core::simd::SimdBackend;

pub(super) fn cells(
    case: &MotionCase<'_>,
    backend: SimdBackend,
    blocks: [&Block<'_, u8>; 2],
    pixels: &[u16],
    predictions: [&[i32]; 2],
    words: &[u16],
) {
    let [first, _] = blocks;
    let [w, h] = case.dimensions;
    let stride = case.stride;
    let expected = case.pixels(pixels);
    let isa = backend.kind().as_str();
    let generic = format!("subpel.byte-put.portable.{isa}");
    let mut stage = vec![0; block::stage_needed(first)];
    splot_core::with_simd!(backend, simd => case.measure(
        "byte-put",
        ("portable", &generic, false),
        KernelSource::generic(isa),
        (&expected, ()),
        |output| portable::run(simd, black_box(first), &mut Sink::Put { output, stride }, &mut stage),
    ));
    let Some(token) = backend.avx2_token() else {
        case.measure(
            "byte-put",
            ("dispatch", &generic, true),
            KernelSource::generic(isa),
            (&expected, ()),
            |output| eight_bit::put(backend, black_box(first), output, stride),
        );
        return;
    };
    assert!(blocks.iter().all(|b| eight_bit::fits(b) && avx2::fits(b)));
    exercise_sinks(
        case,
        pixels,
        predictions[0],
        ("avx2", "avx2"),
        |sink| format!("subpel.{sink}.strips.avx2"),
        |sink| avx2::predict_on(token, black_box(first), sink),
    );
    let chosen = avx2::selected_byte_put(token, first, stride)
        .expect("8x8 2d byte-put must select an AVX2 kernel");
    case.measure(
        "byte-put",
        ("dispatch", chosen.id, true),
        KernelSource::NativeSimd(chosen.isa),
        (&expected, true),
        |output| avx2::put(token, black_box(first), output, stride),
    );
    for entry in avx2::BYTE_PUT_KERNELS {
        if (entry.admits)(first) {
            case.measure(
                "byte-put",
                (entry.variant, entry.id, false),
                KernelSource::NativeSimd(entry.isa),
                (&expected, true),
                |output| (entry.call)(token, black_box(first), output, stride),
            );
        }
    }
    let source = KernelSource::NativeSimd("avx2");
    assert!(
        blocks
            .iter()
            .all(|b| block::is_cell(w, h, b.horizontal, b.vertical))
    );
    let expected = case.compound_pixels(predictions);
    case.measure(
        "compound-direct",
        ("cell", "subpel.compound.cell.avx2", false),
        source,
        (&expected, true),
        |output| avx2::cell::compound(token, black_box(blocks), w, FORWARD, output, stride),
    );
    let mut pred0 = vec![0; w * h];
    case.measure(
        "compound-direct",
        ("strips", "subpel.compound.strips.avx2", false),
        source,
        (&expected, ()),
        |output| {
            avx2::compound_on(
                token,
                black_box(blocks),
                FORWARD,
                &mut pred0,
                output,
                stride,
            );
        },
    );
    clamped_cells(case, token, first.source, words);
}

fn clamped_cells(case: &MotionCase<'_>, token: fearless_simd::Avx2, input: &[u8], words: &[u16]) {
    let [w, h] = case.dimensions;
    let filter = InterpolationFilter::EightTap;
    let [_, y] = case.phase;
    let starts = [[320, y], [320 + SECOND_X, y]];
    let case = MotionCase {
        label: &format!("subpel/8/{w}x{h}/2d-clamped"),
        direction: "2d-clamped",
        phase: starts[0],
        ..*case
    };
    let view = PlaneSlice::from_contiguous(input, SOURCE, SOURCE).unwrap();
    let windows = starts.map(|start| Window::new(filter, w, h, start));
    assert!(
        windows
            .iter()
            .all(|window| window.origin(GEOMETRY, BOUNDS).is_none()
                && window.direct_padded_block(&view, BOUNDS).is_none())
    );
    let predictions = starts.map(|[x, y]| {
        let mut p = full_pel_params(filter, w, h, 0, 0, SOURCE as i32, SOURCE as i32);
        p.start_x = x;
        p.start_y = y;
        reference_subpel_compound(words, SOURCE, SOURCE, &p)
    });
    let expected = case.compound_pixels(predictions.each_ref().map(Vec::as_slice));
    let stride = case.stride;
    let source = KernelSource::NativeSimd("avx2");
    case.measure(
        "cell-windows",
        ("avx2", "subpel.cell-windows.avx2", false),
        source,
        (&expected, true),
        |output| {
            avx2::cell::compound_windows(
                token,
                [&view; 2],
                black_box(&windows),
                [BOUNDS; 2],
                FORWARD,
                output,
                stride,
            )
        },
    );
    let cells = [([0, 0], starts.map(|start| (start, BOUNDS)))];
    case.measure(
        "cell-program",
        ("avx2", "subpel.cell-program.avx2", false),
        source,
        (&expected, [[1, 0, 0, 0], [0; 4]]),
        |output| {
            avx2::cell::program(
                token,
                &mut [Some((&[view; 2], output, stride)), None],
                (usize::from(filter.pass_index(u32::from(windows[0].w))), w),
                black_box(&cells),
                (FORWARD, 255),
            )
        },
    );
}

pub(super) fn bilinear(
    case: &MotionCase<'_>,
    backend: SimdBackend,
    input: &[u8],
    params: &SubpelPredictParams,
    pixels: &[u16],
) {
    let [w, h] = case.dimensions;
    let stride = if w == 8 { w } else { case.stride };
    let case = MotionCase { stride, ..*case };
    let view = PlaneSlice::from_contiguous(input, SOURCE, SOURCE).unwrap();
    let expected = guarded(w, h, stride, u16::MAX, pixels.iter().copied());
    let (samples, geometry, phases) =
        search_window::prepare_bilinear_u8(&view, params, &expected[1..], stride).unwrap();
    let isa = backend.kind().as_str();
    let generic = format!("subpel.bilinear-u8-u16.generic.{isa}");
    splot_core::with_simd!(backend, simd => case.measure(
        "bilinear-u8-u16",
        ("portable", &generic, false),
        KernelSource::generic(isa),
        (&expected, ()),
        |output| search_window::generic::block(simd, black_box(samples), geometry, phases, output, stride),
    ));
    if let Some(token) = backend.avx2_token() {
        case.measure(
            "bilinear-u8-u16",
            ("avx2", "subpel.bilinear-u8-u16.avx2", false),
            KernelSource::NativeSimd("avx2"),
            (&expected, ()),
            |output| {
                search_window::avx2::block(
                    token,
                    black_box(samples),
                    geometry,
                    phases,
                    output,
                    stride,
                );
            },
        );
    }
}
