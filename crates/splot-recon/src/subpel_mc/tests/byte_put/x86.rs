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
    preds: [&[i32]; 2],
    words: &[u16],
) {
    let ([first, _], [bw, bh], st, exp) =
        (blocks, case.dimensions, case.stride, case.pixels(pixels));
    let (isa, gen_id) = (
        backend.kind().as_str(),
        format!("subpel.byte-put.portable.{}", backend.kind().as_str()),
    );
    let mut stage = vec![0; block::stage_needed(first)];
    splot_core::with_simd!(backend, simd => case.measure(
        "byte-put", ("portable", &gen_id, false), KernelSource::generic(isa), (&exp, ()),
        |output| portable::run(simd, black_box(first), &mut Sink::Put { output, stride: st }, &mut stage),
    ));
    let Some(tok) = backend.avx2_token() else {
        case.measure(
            "byte-put",
            ("dispatch", &gen_id, true),
            KernelSource::generic(isa),
            (&exp, ()),
            |out| {
                eight_bit::put(
                    backend,
                    crate::wide_kernels::KernelSelection::default(),
                    black_box(first),
                    out,
                    st,
                );
            },
        );
        return;
    };
    assert!(
        blocks
            .iter()
            .all(|blk| eight_bit::fits(blk) && avx2::fits(blk))
    );
    exercise_sinks(
        case,
        preds[0],
        ("avx2", "avx2"),
        |sk| format!("subpel.{sk}.strips.avx2"),
        |sk| avx2::predict_on(tok, black_box(first), sk),
    );
    let chosen = avx2::selected_byte_put(tok, first, st)
        .expect("8x8 2d byte-put must select an AVX2 kernel");
    case.measure(
        "byte-put",
        ("dispatch", chosen.id, true),
        KernelSource::NativeSimd(chosen.isa),
        (&exp, true),
        |out| avx2::put(tok, black_box(first), out, st),
    );
    for entry in avx2::BYTE_PUT_KERNELS
        .iter()
        .filter(|ent| (ent.admits)(first))
    {
        case.measure(
            "byte-put",
            (entry.variant, entry.id, false),
            KernelSource::NativeSimd(entry.isa),
            (&exp, true),
            |out| (entry.call)(tok, black_box(first), out, st),
        );
    }
    let src = KernelSource::NativeSimd("avx2");
    assert!(
        blocks
            .iter()
            .all(|blk| block::is_cell(bw, bh, blk.horizontal, blk.vertical))
    );
    let cexp = case.compound_pixels(preds);
    case.measure(
        "compound-direct",
        ("cell", "subpel.compound.cell.avx2", false),
        src,
        (&cexp, true),
        |out| avx2::cell::compound(tok, black_box(blocks), bw, FORWARD, out, st),
    );
    let mut pred0 = vec![0; bw * bh];
    case.measure(
        "compound-direct",
        ("strips", "subpel.compound.strips.avx2", false),
        src,
        (&cexp, ()),
        |out| {
            avx2::compound_on(tok, black_box(blocks), FORWARD, &mut pred0, out, st);
        },
    );
    let (flt, [_, py]) = (InterpolationFilter::EightTap, case.phase);
    let starts = [[320, py], [320 + SECOND_X, py]];
    let clamped = MotionCase {
        label: &format!("subpel/8/{bw}x{bh}/2d-clamped"),
        direction: "2d-clamped",
        phase: starts[0],
        ..*case
    };
    let view = PlaneSlice::from_contiguous(first.source, SOURCE, SOURCE).unwrap();
    let wins = starts.map(|start| Window::new(flt, bw, bh, start));
    assert!(wins.iter().all(|win| win.origin(GEOMETRY, BOUNDS).is_none()
        && win.direct_padded_block(&view, BOUNDS).is_none()));
    let cpreds = starts.map(|[sx, sy]| {
        let mut params = full_pel_params(flt, bw, bh, 0, 0, SOURCE as i32, SOURCE as i32);
        (params.start_x, params.start_y) = (sx, sy);
        reference_subpel_compound(words, SOURCE, SOURCE, &params)
    });
    let wexp = clamped.compound_pixels(cpreds.each_ref().map(Vec::as_slice));
    clamped.measure(
        "cell-windows",
        ("avx2", "subpel.cell-windows.avx2", false),
        src,
        (&wexp, true),
        |out| {
            avx2::cell::compound_windows(
                tok,
                [&view; 2],
                black_box(&wins),
                [BOUNDS; 2],
                FORWARD,
                out,
                st,
            )
        },
    );
    let cells = [([0, 0], starts.map(|start| (start, BOUNDS)))];
    let key = (usize::from(flt.pass_index(u32::from(wins[0].w))), bw, None);
    clamped.measure(
        "cell-program",
        ("avx2", "subpel.cell-program.avx2", false),
        src,
        (&wexp, [[1, 0, 0, 0], [0; 4]]),
        |out| {
            avx2::cell::program(
                tok,
                &mut [Some(([&view; 2], out, st)), None],
                &key,
                black_box(&cells),
                (FORWARD, 255),
            )
        },
    );
    if let Some(v4) = crate::wide_kernels::test_support::native_avx512()
        && bw == 8
    {
        let src512 = KernelSource::NativeSimd("avx512");
        case.measure(
            "byte-put",
            ("avx512-cell", "subpel.byte-put.cell.avx512", false),
            src512,
            (&exp, true),
            |out| crate::avx512_v4::subpel_u8_put(v4, black_box(first), out, st),
        );
        case.measure(
            "compound-direct",
            ("avx512-cell", "subpel.compound.cell.avx512", false),
            src512,
            (&cexp, true),
            |out| {
                crate::avx512_v4::subpel_u8_compound_cell(v4, black_box(blocks), FORWARD, out, st)
            },
        );
        clamped.measure(
            "cell-windows",
            ("avx512", "subpel.cell-windows.avx512", false),
            src512,
            (&wexp, true),
            |out| {
                crate::avx512_v4::subpel_u8_compound_windows(
                    v4,
                    [&view; 2],
                    black_box(&wins),
                    [BOUNDS; 2],
                    FORWARD,
                    out,
                    st,
                )
            },
        );
        clamped.measure(
            "cell-program",
            ("avx512", "subpel.cell-program.avx512", false),
            src512,
            (&wexp, [[1, 0, 0, 0], [0; 4]]),
            |out| {
                crate::avx512_v4::subpel_u8_program(
                    v4,
                    &mut [Some(([&view; 2], out, st)), None],
                    &key,
                    black_box(&cells),
                    (FORWARD, 255),
                )
            },
        );
    }
}

pub(super) fn bilinear(
    case: &MotionCase<'_>,
    backend: SimdBackend,
    input: &[u8],
    params: &SubpelPredictParams,
    pixels: &[u16],
) {
    let [bw, bh] = case.dimensions;
    let st = if bw == 8 { bw } else { case.stride };
    let case = MotionCase {
        stride: st,
        ..*case
    };
    let view = PlaneSlice::from_contiguous(input, SOURCE, SOURCE).unwrap();
    let exp = guarded(bw, bh, st, u16::MAX, pixels.iter().copied());
    let (samples, geom, phs) =
        search_window::prepare_bilinear_u8(&view, params, &exp[1..], st).unwrap();
    let (isa, gen_id) = (
        backend.kind().as_str(),
        format!("subpel.bilinear-u8-u16.generic.{}", backend.kind().as_str()),
    );
    splot_core::with_simd!(backend, simd => case.measure(
        "bilinear-u8-u16", ("portable", &gen_id, false), KernelSource::generic(isa), (&exp, ()),
        |out| search_window::generic::block(simd, black_box(samples), geom, phs, out, st),
    ));
    if let Some(tok) = backend.avx2_token() {
        case.measure(
            "bilinear-u8-u16",
            ("avx2", "subpel.bilinear-u8-u16.avx2", false),
            KernelSource::NativeSimd("avx2"),
            (&exp, ()),
            |out| {
                search_window::avx2::block(tok, black_box(samples), geom, phs, out, st);
            },
        );
    }
}
