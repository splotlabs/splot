// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound blocks that blend through a mask: the § 7.13.3.27 wedge, the
//! § 7.13.3.28 difference weight, and the § 7.13.3.14 implicit mask of a
//! COMPOUND_AVERAGE plane at the frame edge. A plane predicts both
//! references (`i16` at eight bits in `u8` frames, else `i32`) and blends
//! them with one kernel call; the luma difference-weight call also writes the
//! chroma mask.

use std::cell::Cell;

use splot_core::span::ByteOffset;
use splot_recon::{
    BitDepth, CurrentFrameSurface, PlaneId, PlaneRect, ReconError, ReconSample,
    blend_diff_weighted_u8_with, blend_diff_weighted_wide_with, blend_mask_u8_with,
    blend_mask_wide_with, subpel_predict_block_compound_intermediate_into_with,
    wedge_mask_into_with,
};

use super::super::mv_scaling::PlaneScaling;
use super::{
    CompoundBlend, CompoundMcBlock, compound_average_weights_are_uniform, grown, mc_planes,
    predict_compound_average_into, predict_plane, translational_compound_plane, write_plane,
};
use crate::Result;

/// The two predictors of a plane and the plane's mask, which the chroma
/// planes of a difference-weight block read from the luma call; buffers
/// only grow.
#[derive(Default)]
struct Scratch {
    preds: [Vec<i16>; 2],
    wide: [Vec<i32>; 2],
    mask: Vec<u8>,
}

std::thread_local! {
    static SCRATCH: Cell<Option<Scratch>> = const { Cell::new(None) };
}

fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    let mut scratch = SCRATCH.take().unwrap_or_default();
    let result = f(&mut scratch);
    SCRATCH.set(Some(scratch));
    result
}

/// The predictors of one plane, `w` samples per row.
#[derive(Clone, Copy)]
enum Preds<'a> {
    Narrow([&'a [i16]; 2]),
    Wide([&'a [i32]; 2]),
}

/// Where a plane lies: its size and subsampling, the reference starts, and
/// the plane size of the frame (for the implicit mask).
pub(super) struct PlaneLayout {
    pub(super) plane: PlaneId,
    pub(super) size: (usize, usize),
    pub(super) sub: (u32, u32),
    pub(super) chroma_sub: (u32, u32),
    pub(super) scalings: [PlaneScaling; 2],
    pub(super) frame: (usize, usize),
}

/// Predicts a compound block without warp or motion grid and returns
/// `true`; returns `false` without writing for a warp block.
pub(super) fn predict<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    offset: ByteOffset,
) -> Result<bool> {
    if block.warp_params.iter().any(Option::is_some) {
        return Ok(false);
    }
    with_scratch(|scratch| predict_planes(backend, sink, block, offset, scratch)).map(|()| true)
}

fn predict_planes<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    sink: &mut CurrentFrameSurface<'_, '_, T>,
    block: &CompoundMcBlock<'_, T>,
    offset: ByteOffset,
    scratch: &mut Scratch,
) -> Result<()> {
    let info = sink.info();
    let bit_depth = info.bit_depth();
    let narrow = T::u8_slice(&[]).is_some() && bit_depth == BitDepth::Eight;
    let storage = info.storage_luma_size();
    let planes = mc_planes(info.pixel_format());
    for (plane, sub_x, sub_y) in planes {
        if plane != PlaneId::Y && !block.has_chroma {
            continue;
        }
        if plane != PlaneId::Y && block.sub8x8_chroma {
            predict_plane(
                backend,
                sink,
                block.reference0,
                plane,
                block.rect,
                block.mv0,
                block.interp,
                sub_x,
                sub_y,
                offset,
            )?;
            continue;
        }
        let translation = translational_compound_plane(info, block, plane, sub_x, sub_y, offset)?;
        let geometry = &translation.plane;
        let (w, h) = (geometry.block_w, geometry.block_h);
        let target = PlaneRect::new(geometry.plane_x, geometry.plane_y, w, h)?;
        let layout = PlaneLayout {
            plane,
            size: (w, h),
            sub: (sub_x, sub_y),
            chroma_sub: (planes[1].1, planes[1].2),
            scalings: geometry.scalings,
            frame: (
                storage.width().div_ceil(1 << sub_x),
                storage.height().div_ceil(1 << sub_y),
            ),
        };
        if let CompoundBlend::Average {
            implicit_mask,
            cwp_weight,
        } = block.blend
            && compound_average_weights_are_uniform(
                implicit_mask,
                cwp_weight,
                w,
                h,
                geometry.scalings,
                geometry.scalings,
                layout.frame,
            )
        {
            write_plane(backend, sink, plane, target, |output, stride| {
                Ok(predict_compound_average_into(
                    backend,
                    &translation.plane,
                    &translation.params,
                    cwp_weight,
                    None,
                    None,
                    output,
                    stride,
                )?)
            })?;
            continue;
        }
        let len = w * h;
        let views = geometry.views.iter().zip(&translation.params);
        let preds = if narrow {
            for (pred, (view, params)) in scratch.preds.iter_mut().zip(views) {
                subpel_predict_block_compound_intermediate_into_with(
                    backend,
                    view,
                    params,
                    None,
                    grown(pred, len),
                    w,
                )?;
            }
            Preds::Narrow([&scratch.preds[0][..len], &scratch.preds[1][..len]])
        } else {
            for (pred, (view, params)) in scratch.wide.iter_mut().zip(views) {
                subpel_predict_block_compound_intermediate_into_with(
                    backend,
                    view,
                    params,
                    None,
                    grown(pred, len),
                    w,
                )?;
            }
            Preds::Wide([&scratch.wide[0][..len], &scratch.wide[1][..len]])
        };
        let mask = &mut scratch.mask;
        write_plane(backend, sink, plane, target, |output, stride| {
            Ok(blend_plane(
                backend,
                block,
                &layout,
                preds,
                mask,
                (output, stride),
                bit_depth,
            )?)
        })?;
    }
    Ok(())
}

/// Blends a non-average plane of a warp compound block, whose `i32`
/// predictors the warp kernels made, into `output`.
pub(super) fn blend_warp_plane<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    block: &CompoundMcBlock<'_, T>,
    layout: &PlaneLayout,
    preds: [&[i32]; 2],
    output: (&mut [T], usize),
    bit_depth: BitDepth,
) -> splot_recon::Result<()> {
    with_scratch(|scratch| {
        let preds = Preds::Wide(preds);
        blend_plane(
            backend,
            block,
            layout,
            preds,
            &mut scratch.mask,
            output,
            bit_depth,
        )
    })
}

/// Makes the mask of the plane and blends `preds` with it into `output`. The
/// luma plane of a difference-weight block makes the chroma mask in `mask`
/// instead, which its chroma planes then read.
fn blend_plane<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    block: &CompoundMcBlock<'_, T>,
    layout: &PlaneLayout,
    preds: Preds<'_>,
    mask: &mut Vec<u8>,
    (output, stride): (&mut [T], usize),
    bit_depth: BitDepth,
) -> splot_recon::Result<()> {
    let ((w, h), (sub_x, sub_y)) = (layout.size, layout.sub);
    let len = w * h;
    if T::u8_slice(&[]).is_some() && bit_depth != BitDepth::Eight {
        return Err(unsupported::<T>(bit_depth));
    }
    let luma_diff = match block.blend {
        CompoundBlend::DiffWeighted { inverse } if layout.plane == PlaneId::Y => Some(inverse),
        CompoundBlend::Wedge { index, sign } if layout.plane != PlaneId::V => {
            let (luma, wedge) = ((block.rect.luma_w, block.rect.luma_h), (index.into(), sign));
            wedge_mask_into_with(
                backend,
                grown(mask, len),
                (w, h),
                luma,
                wedge,
                (sub_x, sub_y),
            )?;
            None
        }
        CompoundBlend::Average { .. } if layout.plane != PlaneId::V => {
            implicit_mask_map(grown(mask, len), w, layout.scalings, layout.frame);
            None
        }
        CompoundBlend::DiffWeighted { .. }
        | CompoundBlend::Wedge { .. }
        | CompoundBlend::Average { .. } => None,
    };
    if let Some(inverse) = luma_diff {
        let chroma = block.has_chroma && !block.sub8x8_chroma;
        let chroma_mask = chroma.then(|| {
            let sub @ (chroma_x, chroma_y) = layout.chroma_sub;
            let cw = w >> chroma_x;
            (grown(mask, cw * (h >> chroma_y)), cw, sub)
        });
        return match preds {
            Preds::Narrow(preds) => {
                let output = T::u8_slice_mut(output).ok_or(unsupported::<T>(bit_depth))?;
                blend_diff_weighted_u8_with(
                    backend,
                    output,
                    stride,
                    preds,
                    (w, h),
                    inverse,
                    chroma_mask,
                );
                Ok(())
            }
            Preds::Wide(preds) => {
                blend_diff_weighted_wide_with(
                    backend,
                    output,
                    stride,
                    preds,
                    (w, h),
                    (inverse, bit_depth),
                    chroma_mask,
                );
                Ok(())
            }
        };
    }
    let mask = mask.get(..len).ok_or(ReconError::BufferLengthMismatch {
        expected: len,
        actual: mask.len(),
    })?;
    match preds {
        Preds::Narrow(preds) => {
            let output = T::u8_slice_mut(output).ok_or(unsupported::<T>(bit_depth))?;
            blend_mask_u8_with(backend, output, stride, preds, mask, (w, h));
        }
        Preds::Wide(preds) => {
            blend_mask_wide_with(backend, output, stride, preds, mask, (w, h), bit_depth);
        }
    }
    Ok(())
}

const fn unsupported<T: ReconSample>(bit_depth: BitDepth) -> ReconError {
    ReconError::SampleTypeUnsupportedBitDepth {
        sample_type: T::TYPE_NAME,
        bit_depth,
    }
}

/// The § 7.13.3.14 `get_mask` of each sample times 32, row by row: 64 where
/// only reference 0 reads inside the `frame` plane, 0 where only reference 1
/// does, else 32. The references are unscaled, so each reads a run of
/// columns of a row inside the frame: the first row of each band of rows
/// that the same references read is four fills, and the band copies it.
fn implicit_mask_map(
    mask: &mut [u8],
    w: usize,
    scalings: [PlaneScaling; 2],
    (frame_w, frame_h): (usize, usize),
) {
    let starts = scalings.map(|scaling| (scaling.start_x >> 10, scaling.start_y >> 10));
    let (w, rows) = (w.max(1), mask.len() / w.max(1));
    let inside = |row: usize| starts.map(|(_, y)| (0..frame_h as i32).contains(&(y + row as i32)));
    let mut row = 0;
    while row < rows {
        let band = inside(row);
        let end = (row + 1..rows)
            .find(|&next| inside(next) != band)
            .unwrap_or(rows);
        let [run0, run1] = [0, 1].map(|reference| {
            let x = starts[reference].0;
            let first = (-x).clamp(0, w as i32) as usize;
            first..(frame_w as i32 - x).clamp(0, w as i32) as usize * usize::from(band[reference])
        });
        let both = run0.start.max(run1.start)..run0.end.min(run1.end);
        let weights = &mut mask[row * w..(row + 1) * w];
        weights.fill(32);
        for (run, weight) in [(run0, 64), (run1, 0), (both, 32)] {
            weights.get_mut(run).unwrap_or_default().fill(weight);
        }
        let mut filled = row + 1;
        while filled < end {
            let count = (filled - row).min(end - filled);
            mask.copy_within(row * w..(row + count) * w, filled * w);
            filled += count;
        }
        row = end;
    }
}

#[cfg(test)]
#[path = "compound_mask_tests.rs"]
mod tests;
