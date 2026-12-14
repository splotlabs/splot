// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::tests::{coded_plane_dimensions, with_plane_ctx};
use super::*;
use splot_core::tables::conversion::{Q_FIRST, Q_THRESH_MULTS, W_MULT};
use splot_recon::{
    DeblockFilterChoice, DeblockSampleFilter, deblock_filter_choice, deblock_sample_filter,
};

macro_rules! t_items { ($($i:item)*) => { $($i)* }; }

t_items! {
#[expect(clippy::too_many_arguments)]
fn apply_tip_filter_edge<T: ReconSample>(
    ctx: &mut PlaneCtx<'_, T>, x: usize, y: usize, dx: usize, dy: usize, lanes: usize,
    q_thr: i32, side: i32, (max_neg, max_pos): (usize, usize), bit_depth: BitDepth,
) -> Result<(), DeblockError> {
    if q_thr == 0 || side == 0 { return Ok(()); }
    let gather = |ctx: &PlaneCtx<'_, T>, bx: usize, by: usize| -> [T; GATHER_HALF * 2] {
        let mut line = [T::default(); GATHER_HALF * 2];
        for (i, slot) in line.iter_mut().enumerate() {
            let off = i as isize - GATHER_HALF as isize;
            let fx = (bx as isize + off * dx as isize).clamp(0, ctx.width as isize - 1) as usize;
            let fy = (by as isize + off * dy as isize).clamp(0, ctx.height as isize - 1) as usize;
            *slot = ctx.samples[(fy - ctx.y_origin) * ctx.stride + fx];
        }
        line
    };
    let (s, t) = (gather(ctx, x, y), gather(ctx, x + dy * (MI_SIZE - 1), y + dx * (MI_SIZE - 1)));
    let width = deblock_filter_choice(&s, &t, &DeblockFilterChoice { boundary: GATHER_HALF, q_thr, side_thr: side, max_width_pos: max_pos, max_width_neg: max_neg, q_first: Q_FIRST })
        .map_err(|_| DeblockError::SampleFilter)?;
    if width == 0 { return Ok(()); }
    let (eff_neg, eff_pos) = (width.min(max_neg), width.min(max_pos));
    let params = DeblockSampleFilter {
        boundary: GATHER_HALF, q_thr, max_width_neg: eff_neg, max_width_pos: eff_pos,
        q_thresh_mult: Q_THRESH_MULTS[eff_neg.max(eff_pos) - 1], w_mult_neg: W_MULT[eff_neg - 1], w_mult_pos: W_MULT[eff_pos - 1],
        prev_lossless: false, curr_lossless: false, bit_depth,
    };
    for lane in 0..lanes {
        let (lx, ly) = (x + dy * lane, y + dx * lane);
        let mut line = gather(ctx, lx, ly);
        deblock_sample_filter(&mut line, &params).map_err(|_| DeblockError::SampleFilter)?;
        for off in -(eff_neg as isize)..(eff_pos as isize) {
            let (fx, fy) = (lx as isize + off * dx as isize, ly as isize + off * dy as isize);
            if fx >= 0 && fy >= ctx.y_origin as isize && (fx as usize) < ctx.width && (fy as usize) < ctx.height {
                ctx.samples[(fy as usize - ctx.y_origin) * ctx.stride + fx as usize] = line[(GATHER_HALF as isize + off) as usize];
            }
        }
    }
    Ok(())
}

fn per_edge_tip_plane<T: ReconSample>(ws: &mut CurrentFrameWorkspace<T>, plane: usize, luma_unit_size: usize, bit_depth: BitDepth) {
    let (sub, (q_thr, side)) = (usize::from(plane != 0), adaptive_strength(200, bit_depth));
    let unit = luma_unit_size >> sub;
    with_plane_ctx(ws, [PlaneId::Y, PlaneId::U, PlaneId::V][plane], |ctx| {
        let (width, height) = (ctx.width, ctx.height);
        let max_widths = deblock_filter_max_width(unit, plane != 0, false);
        for y in (0..height).step_by(MI_SIZE) {
            for x in (unit..width).step_by(unit) {
                apply_tip_filter_edge(ctx, x, y, 1, 0, (height - y).min(MI_SIZE), q_thr, side, max_widths, bit_depth).unwrap();
            }
        }
        for x in (0..width).step_by(MI_SIZE) {
            for y in (unit..height).step_by(unit) {
                let mw = deblock_filter_max_width(unit, plane != 0, y.is_multiple_of(64 >> sub));
                apply_tip_filter_edge(ctx, x, y, 0, 1, (width - x).min(MI_SIZE), q_thr, side, mw, bit_depth).unwrap();
            }
        }
    });
}

fn tip_runs_match_per_edge_filter<T: ReconSample>(bit_depth: BitDepth) {
    let filled = |width, height| {
        let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(width, height, bit_depth, PixelFormat::Yuv420).unwrap();
        let mut state = 0x2545_f491_u32;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let (pw, ph) = coded_plane_dimensions(&ws, plane).unwrap();
            for y in 0..ph {
                for x in 0..pw {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let sample = (100 + ((x / 4 + y / 4) % 3) as u16 * 3 + (state >> 29) as u16) << (bit_depth.bits() - 8);
                    ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(sample).unwrap()).unwrap();
                }
            }
        }
        ws
    };
    let samples = |ws: &CurrentFrameWorkspace<T>, plane| -> Vec<u16> {
        ws.plane([PlaneId::Y, PlaneId::U, PlaneId::V][plane]).unwrap().samples().iter().map(|&s| s.to_u16()).collect()
    };
    for (width, height) in [(64, 48), (46, 38), (40, 6), (6, 40)] {
        for luma_unit_size in [8, 16] {
            let mut actual = filled(width, height);
            let original = samples(&actual, 0);
            crate::test_support::with_auto_backend!(backend => deblock_tip_frame(backend, &mut actual, luma_unit_size, QuantizationParams::inferred_tip(200, 0, 0), 0, None, false, bit_depth)).unwrap();
            let mut expected = filled(width, height);
            for plane in 0..3 {
                per_edge_tip_plane(&mut expected, plane, luma_unit_size, bit_depth);
                assert_eq!(samples(&actual, plane), samples(&expected, plane), "{bit_depth:?} {width}x{height} unit {luma_unit_size} plane {plane}");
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

fn tip_chroma_qindex_is_unclamped_above_max_q<T: ReconSample>(bit_depth: BitDepth, max_q: u32, base: u16, outer: u16) {
    let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(32, 16, bit_depth, PixelFormat::Yuv420).unwrap();
    for plane in [PlaneId::U, PlaneId::V] {
        for y in 0..8 { for x in 0..16 { ws.set_reconstructed_sample(plane, x, y, T::try_from_u16(if x == 7 { base + outer } else { base }).unwrap()).unwrap(); } }
    }
    let ((_, clamped_side), (_, unclamped_side)) = (adaptive_strength(max_q, bit_depth), adaptive_strength(max_q + 40, bit_depth));
    assert!(clamped_side < i32::from(outer) && i32::from(outer) <= unclamped_side);
    let quant = QuantizationParams::inferred_tip(max_q, 20, -20);
    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(backend, &mut ws, 16, quant, 20, None, false, bit_depth)).unwrap();
    assert_ne!(ws.reconstructed_sample(PlaneId::U, 7, 4).unwrap().to_u16(), base + outer, "{bit_depth:?}: unclamped U side threshold must filter the edge");
    assert_eq!(ws.reconstructed_sample(PlaneId::V, 7, 4).unwrap().to_u16(), base + outer, "{bit_depth:?}: V at MaxQ must not filter an edge above its side threshold");

    let mut neg_ws = crate::pipeline::reconstruct::new_general_intra_workspace::<T>(32, 16, bit_depth, PixelFormat::Yuv420).unwrap();
    for y in 0..8 { for x in 0..16 { neg_ws.set_reconstructed_sample(PlaneId::U, x, y, T::try_from_u16(if x < 8 { base } else { base + 4 }).unwrap()).unwrap(); } }
    let neg_quant = QuantizationParams::inferred_tip(10, -20, 0);
    crate::test_support::with_auto_backend!(backend => deblock_tip_frame(backend, &mut neg_ws, 16, neg_quant, -10, None, false, bit_depth)).unwrap();
    assert_eq!((neg_ws.reconstructed_sample(PlaneId::U, 7, 4).unwrap().to_u16(), neg_ws.reconstructed_sample(PlaneId::U, 8, 4).unwrap().to_u16()), (base, base + 4));
}

#[test]
fn tip_deblocking_does_not_clamp_chroma_qindex_to_max_q() {
    tip_chroma_qindex_is_unclamped_above_max_q::<u8>(BitDepth::Eight, 255, 100, 46);
    tip_chroma_qindex_is_unclamped_above_max_q::<u16>(BitDepth::Ten, 303, 400, 185);
}
}
