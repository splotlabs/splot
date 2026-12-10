// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::tests::{coded_plane_dimensions, with_plane_ctx};
use super::*;

/// Filters the TIP unit edges of one 4:2:0 plane edge by edge, in the old
/// order: each row of 4-line vertical edges, then each column of 4-column
/// horizontal edges.
fn per_edge_tip_plane<T: ReconSample>(
    ws: &mut CurrentFrameWorkspace<T>,
    plane: usize,
    luma_unit_size: usize,
    bit_depth: BitDepth,
) {
    let sub = usize::from(plane != 0);
    let unit = luma_unit_size >> sub;
    let (q_thr, side) = adaptive_strength(200, bit_depth);
    with_plane_ctx(ws, plane_index_to_id(plane), |ctx| {
        let (width, height) = (ctx.width, ctx.height);
        let max_widths = deblock_filter_max_width(unit, plane != 0, false);
        for y in (0..height).step_by(MI_SIZE) {
            for x in (unit..width).step_by(unit) {
                let lanes = (height - y).min(MI_SIZE);
                apply_tip_filter_edge(ctx, x, y, 1, 0, lanes, q_thr, side, max_widths, bit_depth)
                    .unwrap();
            }
        }
        for x in (0..width).step_by(MI_SIZE) {
            for y in (unit..height).step_by(unit) {
                let max_widths =
                    deblock_filter_max_width(unit, plane != 0, y.is_multiple_of(64 >> sub));
                let lanes = (width - x).min(MI_SIZE);
                apply_tip_filter_edge(ctx, x, y, 0, 1, lanes, q_thr, side, max_widths, bit_depth)
                    .unwrap();
            }
        }
    });
}

/// TIP deblocking runs match the per-edge filter for both sample types and
/// unit sizes, for edges near the plane border, partial last edges, and
/// planes too short or too narrow for one full edge.
fn tip_runs_match_per_edge_filter<T: ReconSample>(bit_depth: BitDepth) {
    let filled = |width, height| {
        let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(
            width,
            height,
            bit_depth,
            PixelFormat::Yuv420,
        )
        .unwrap();
        let mut state = 0x2545_f491_u32;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let (plane_width, plane_height) = coded_plane_dimensions(&ws, plane).unwrap();
            for y in 0..plane_height {
                for x in 0..plane_width {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let unit = ((x / 4 + y / 4) % 3) as u16 * 3;
                    let sample = (100 + unit + (state >> 29) as u16) << (bit_depth.bits() - 8);
                    ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(sample).unwrap())
                        .unwrap();
                }
            }
        }
        ws
    };
    let samples = |ws: &CurrentFrameWorkspace<T>, plane| -> Vec<u16> {
        let samples = ws.plane(plane_index_to_id(plane)).unwrap().samples();
        samples.iter().map(|&sample| sample.to_u16()).collect()
    };
    for (width, height) in [(64, 48), (46, 38), (40, 6), (6, 40)] {
        for luma_unit_size in [8, 16] {
            let mut actual = filled(width, height);
            let original = samples(&actual, 0);
            crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
                backend,
                &mut actual,
                luma_unit_size,
                QuantizationParams::inferred_tip(200, 0, 0),
                0,
                None,
                false,
                bit_depth,
            ))
            .unwrap();
            let mut expected = filled(width, height);
            for plane in 0..3 {
                per_edge_tip_plane(&mut expected, plane, luma_unit_size, bit_depth);
                assert_eq!(
                    samples(&actual, plane),
                    samples(&expected, plane),
                    "{bit_depth:?} {width}x{height} unit {luma_unit_size} plane {plane}"
                );
            }
            assert_ne!(samples(&actual, 0), original);
        }
    }
}

#[test]
fn tip_deblocking_runs_match_per_edge_filter() {
    tip_runs_match_per_edge_filter::<u8>(BitDepth::Eight);
    tip_runs_match_per_edge_filter::<u16>(BitDepth::Ten);
}

fn tip_chroma_qindex_is_unclamped_above_max_q<T: ReconSample>(
    bit_depth: BitDepth,
    max_q: u32,
    base: u16,
    outer: u16,
) {
    let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(
        32,
        16,
        bit_depth,
        PixelFormat::Yuv420,
    )
    .unwrap();
    for plane in [PlaneId::U, PlaneId::V] {
        for y in 0..8 {
            for x in 0..16 {
                let sample = if x == 7 { base + outer } else { base };
                ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(sample).unwrap())
                    .unwrap();
            }
        }
    }
    let (_, clamped_side) = adaptive_strength(max_q, bit_depth);
    let (_, unclamped_side) = adaptive_strength(max_q + 40, bit_depth);
    assert!(clamped_side < i32::from(outer) && i32::from(outer) <= unclamped_side);

    let quant = QuantizationParams::inferred_tip(max_q, 20, -20);
    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
        backend, &mut ws, 16, quant, 20, None, false, bit_depth,
    ))
    .unwrap();

    assert_ne!(
        ws.reconstructed_sample(PlaneId::U, 7, 4).unwrap().to_u16(),
        base + outer,
        "{bit_depth:?}: unclamped U side threshold must filter the edge"
    );
    assert_eq!(
        ws.reconstructed_sample(PlaneId::V, 7, 4).unwrap().to_u16(),
        base + outer,
        "{bit_depth:?}: V at MaxQ must not filter an edge above its side threshold"
    );

    let mut neg_ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(
        32,
        16,
        bit_depth,
        PixelFormat::Yuv420,
    )
    .unwrap();
    for y in 0..8 {
        for x in 0..16 {
            let sample = if x < 8 { base } else { base + 4 };
            neg_ws
                .set_reconstructed_sample(PlaneId::U, x, y, T::try_from_u16(sample).unwrap())
                .unwrap();
        }
    }
    let neg_quant = QuantizationParams::inferred_tip(10, -20, 0);
    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(
        backend, &mut neg_ws, 16, neg_quant, -10, None, false, bit_depth,
    ))
    .unwrap();
    assert_eq!(
        neg_ws
            .reconstructed_sample(PlaneId::U, 7, 4)
            .unwrap()
            .to_u16(),
        base
    );
    assert_eq!(
        neg_ws
            .reconstructed_sample(PlaneId::U, 8, 4)
            .unwrap()
            .to_u16(),
        base + 4
    );
}

#[test]
fn tip_deblocking_does_not_clamp_chroma_qindex_to_max_q() {
    tip_chroma_qindex_is_unclamped_above_max_q::<u8>(BitDepth::Eight, 255, 100, 46);
    tip_chroma_qindex_is_unclamped_above_max_q::<u16>(BitDepth::Ten, 303, 400, 185);
}
