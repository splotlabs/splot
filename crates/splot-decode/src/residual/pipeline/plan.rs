// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block-to-plane residual planning.

use splot_recon::{PlaneId, tx_size_index};

use crate::bitstream::tile_payload::SupportedChromaMode;
use crate::tile::block_context::{BlockCtx, BlockRect, PlaneBlock, TxShape};

use super::{
    CHROMA_PLANES, CHUNK_64_N4, IDTX, RectChromaPlan, RectLumaPlan, ResidualPlanError,
    ResidualPlanePlan, ResidualReconstructionPlan,
};

const MAX_RESIDUAL_BLOCK_AXIS_N4: usize = 64;
const MAX_RESIDUAL_CHUNKS: usize =
    (MAX_RESIDUAL_BLOCK_AXIS_N4 / CHUNK_64_N4) * (MAX_RESIDUAL_BLOCK_AXIS_N4 / CHUNK_64_N4);
pub const MAX_RESIDUAL_PLANES: usize = MAX_RESIDUAL_CHUNKS * (1 + CHROMA_PLANES.len());

pub_enums! {
    pub enum ResidualPlanInput {
        Rect {
            luma_plan: RectLumaPlan, chroma_plan: Option<RectChromaPlan>,
            luma_fsc_mode: bool, luma_lossless_tx_size: Option<usize>, lossless: bool,
        },
        Chroma { chroma_plan: RectChromaPlan, lossless_luma_fsc: bool },
    }
}

macro_rules! plan_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        plan_fns! { $($r)* }
    };
}

impl ResidualPlanePlan {
    plan_fns! {
        fn chroma(
            ctx: BlockCtx, reconstruction: ResidualReconstructionPlan, skip_fsc: bool, lossless_luma_fsc: bool,
        ) -> Result<Self, ResidualPlanError> => {
            let cb = ctx.plane_block(PlaneId::U);
            let mut plan = Self::new(cb, PlaneId::U, reconstruction, (cb.width4(), cb.height4()), (false, skip_fsc, false), None)?;
            plan.reconstruction_tx_type = lossless_luma_fsc.then_some(IDTX as u8);
            Ok(plan)
        };
        fn new(
            block: PlaneBlock, plane_id: PlaneId, reconstruction: ResidualReconstructionPlan,
            (rw4, rh4): (usize, usize), (fsc_mode, txb_skip_fsc_mode, defer_reconstruction): (bool, bool, bool),
            tx_size_override: Option<usize>,
        ) -> core::result::Result<Self, ResidualPlanError> => {
            let tx = block.tx();
            let tx_size = match tx_size_override {
                Some(ts) => ts,
                None => tx_size_index(tx.width_log2(), tx.height_log2()).map_err(|_| ResidualPlanError::InvalidGeometry)?,
            };
            Ok(Self {
                plane_id, tx_size: u8::try_from(tx_size).map_err(|_| ResidualPlanError::InvalidGeometry)?,
                x: block.x() as u32, y: block.y() as u32, tx, residual_width4: rw4 as u16, residual_height4: rh4 as u16,
                fsc_mode, txb_skip_fsc_mode, zero_corners: false, defer_reconstruction,
                tx_partitioned: tx.width4() != rw4 || tx.height4() != rh4, reconstruction_tx_type: None, reconstruction,
            })
        };
    }
}

plan_fns! {
    fn chroma_reconstruction(plan: RectChromaPlan) -> Result<ResidualReconstructionPlan, ResidualPlanError> => Ok(match plan {
        RectChromaPlan::Mode(SupportedChromaMode::Dc, None) => ResidualReconstructionPlan::Rect { use_tcq: false },
        RectChromaPlan::Mode(mode, dpcm) => ResidualReconstructionPlan::Chroma { mode, dpcm },
        RectChromaPlan::Directional { mode, angle_delta_uv, dpcm } => ResidualReconstructionPlan::ChromaDirectional { mode, angle_delta_uv, dpcm },
        RectChromaPlan::Cfl { params, cfl_ds_filter_index, sb_mib } => ResidualReconstructionPlan::ChromaCfl {
            params, cfl_ds_filter_index, sb_mib: u8::try_from(sb_mib).map_err(|_| ResidualPlanError::InvalidGeometry)?,
        },
    });
}

impl ResidualPlanInput {
    plan_fns! {
        /// Visits luma and paired chroma plans in coding order. Plane U represents each chroma pair.
        pub fn for_each_plan[E: From<ResidualPlanError>](
            self, block_ctx: BlockCtx, planes: &mut impl FnMut(ResidualPlanePlan) -> Result<(), E>,
        ) -> Result<(), E> => {
            let (luma_plan, chroma_plan, luma_fsc_mode, luma_lossless_tx_size, lossless) = match self {
                Self::Chroma { chroma_plan, lossless_luma_fsc } =>
                    return planes(ResidualPlanePlan::chroma(block_ctx, chroma_reconstruction(chroma_plan)?, false, lossless_luma_fsc)?),
                Self::Rect { luma_plan, chroma_plan, luma_fsc_mode, luma_lossless_tx_size, lossless } =>
                    (luma_plan, chroma_plan, luma_fsc_mode, luma_lossless_tx_size, lossless),
            };
            let (luma_recon, chroma_recon) = (ResidualReconstructionPlan::Luma(luma_plan), chroma_plan.map(chroma_reconstruction).transpose()?);
            let block = block_ctx.block();
            if block.width4() > MAX_RESIDUAL_BLOCK_AXIS_N4 || block.height4() > MAX_RESIDUAL_BLOCK_AXIS_N4 {
                return Err(ResidualPlanError::InvalidGeometry.into());
            }
            let (w_chunks, h_chunks) = ((block.width4() >> 4).max(1), (block.height4() >> 4).max(1));
            let luma = |ctx: BlockCtx, first| ResidualPlanePlan::new(ctx.plane_block(PlaneId::Y), PlaneId::Y, luma_recon.for_luma_transform_row(first), (block.width4(), block.height4()), (luma_fsc_mode, luma_fsc_mode, false), luma_lossless_tx_size);
            if w_chunks == 1 && h_chunks == 1 {
                if block.row4() >= block_ctx.frame_mi_rows() || block.col4() >= block_ctx.frame_mi_cols() { return Ok(()); }
                planes(luma(block_ctx, true)?)?;
                if let Some(recon) = chroma_recon {
                    planes(ResidualPlanePlan::chroma(block_ctx, recon, luma_fsc_mode, false)?)?;
                }
                return Ok(());
            }
            let (sub_x, sub_y) = crate::tile::block_context::plane_subsampling(block_ctx.chroma(), PlaneId::U);
            let (dbl_w, dbl_h) = (sub_x != 0 && w_chunks > 1 && !lossless, sub_y != 0 && h_chunks > 1 && !lossless);
            let defer = matches!(chroma_recon, Some(ResidualReconstructionPlan::ChromaCfl { .. }));
            let cb = block_ctx.plane_block(PlaneId::U);
            for index in 0..MAX_RESIDUAL_CHUNKS {
                let (cx, cy) = ((index & 1) | ((index >> 1) & 2), ((index >> 1) & 1) | ((index >> 2) & 2));
                if cx >= w_chunks || cy >= h_chunks || block.row4() + cy * CHUNK_64_N4 >= block_ctx.frame_mi_rows() || block.col4() + cx * CHUNK_64_N4 >= block_ctx.frame_mi_cols() { continue; }
                let y_ctx = residual_chunk_ctx(block_ctx, cx, cy, 1, 1)?;
                planes(luma(y_ctx, cy == 0)?)?;
                if let Some(recon) = chroma_recon && (!dbl_w || cx.is_multiple_of(2)) && (!dbl_h || cy.is_multiple_of(2)) {
                    let c_ctx = residual_chunk_ctx(block_ctx, cx, cy, 1 + usize::from(dbl_w), 1 + usize::from(dbl_h))?;
                    planes(ResidualPlanePlan::new(c_ctx.plane_block(PlaneId::U), PlaneId::U, recon, (cb.width4(), cb.height4()), (false, luma_fsc_mode, defer), None)?)?;
                }
            }
            Ok(())
        };
    }
}

plan_fns! {
    fn residual_chunk_ctx(block_ctx: BlockCtx, cx: usize, cy: usize, cw: usize, ch: usize) -> core::result::Result<BlockCtx, ResidualPlanError> => {
        let block = residual_chunk_geometry(block_ctx.block(), cx, cy, cw, ch)?;
        let mut ctx = BlockCtx::from_frame(block, block_ctx.frame());
        if let Some(cref) = block_ctx.chroma_ref() {
            let cref = if cref.width4() == block_ctx.block().width4() && cref.height4() == block_ctx.block().height4() {
                residual_chunk_geometry(cref, cx, cy, cw, ch)?
            } else { cref };
            ctx = ctx.with_chroma_ref(cref);
        }
        Ok(ctx)
    };
    fn residual_chunk_geometry(block: BlockRect, cx: usize, cy: usize, cw: usize, ch: usize) -> core::result::Result<BlockRect, ResidualPlanError> => {
        let geo = |v: Option<usize>| v.ok_or(ResidualPlanError::InvalidGeometry);
        let (ox, oy) = (geo(cx.checked_mul(CHUNK_64_N4))?, geo(cy.checked_mul(CHUNK_64_N4))?);
        let w4 = geo(block.width4().checked_sub(ox))?.min(CHUNK_64_N4.saturating_mul(cw));
        let h4 = geo(block.height4().checked_sub(oy))?.min(CHUNK_64_N4.saturating_mul(ch));
        let (r4, c4) = (geo(block.row4().checked_add(oy))?, geo(block.col4().checked_add(ox))?);
        let tx = TxShape::from_luma_4x4(w4, h4).ok_or(ResidualPlanError::InvalidGeometry)?;
        Ok(BlockRect::new(r4, c4, tx))
    };
}

#[cfg(test)]
mod tests {

    use super::*;
    use splot_core::headers::sequence::ChromaFormatIdc;
    use splot_recon::BitDepth;

    /// The single-chunk planning path plans a block of at most 64x64 with
    /// its own context, which must be the context the chunk loop derives.
    #[test]
    fn single_chunk_context_is_the_block_context() {
        for (w4, h4) in [(1, 1), (1, 4), (4, 1), (2, 8), (16, 16), (16, 4), (8, 16)] {
            let tx = TxShape::from_luma_4x4(w4, h4).expect("block tx shape");
            let block = BlockRect::new(4, 8, tx);
            let chroma_tx = TxShape::from_luma_4x4(w4.max(2), h4.max(2)).expect("chroma shape");
            for block_ctx in [
                BlockCtx::new(block, 64, 64, BitDepth::Eight, ChromaFormatIdc::Yuv420)
                    .with_tile_bounds(0, 0, 64),
                BlockCtx::new(block, 64, 64, BitDepth::Ten, ChromaFormatIdc::Yuv420)
                    .with_chroma_ref(BlockRect::new(4, 8, chroma_tx)),
            ] {
                assert_eq!(residual_chunk_ctx(block_ctx, 0, 0, 1, 1), Ok(block_ctx));
            }
        }
    }
}
