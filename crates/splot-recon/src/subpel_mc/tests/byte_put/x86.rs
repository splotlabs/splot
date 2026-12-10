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
        return;
    };
    assert!(blocks.iter().all(|b| eight_bit::fits(b) && avx2::fits(b)));
    assert!(avx2::admits_put_cell(first));
    let source = KernelSource::NativeSimd("avx2");
    case.measure(
        "byte-put",
        ("cell", "subpel.byte-put.cell.avx2", false),
        source,
        (&expected, true),
        |output| avx2::cell::put(token, black_box(first), w, output, stride),
    );
    case.measure(
        "byte-put",
        ("strips", "subpel.byte-put.strips.avx2", false),
        source,
        (&expected, ()),
        |output| avx2::put_on(token, black_box(first), output, stride),
    );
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
