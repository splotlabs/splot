// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block-to-plane residual planning.

use splot_recon::{PlaneId, tx_size_index};

use crate::bitstream::tile_payload::SupportedChromaMode;
use crate::tile::block_context::{BlockCtx, BlockRect, FrameTileCtx, TxShape};

use super::{
    CHROMA_PLANES, CHUNK_64_N4, GeneralIntraResidualPlan, IDTX, RectChromaPlan, RectLumaPlan,
    ResidualPlanError, ResidualPlanePlan, ResidualReconstructionPlan,
};

// AV2 § 9.2 caps a block axis at 64 4x4 units
// (`docs/spec/av2/1.0.0/09-additional-tables/09-02-conversion-tables.md`).
const MAX_RESIDUAL_BLOCK_AXIS_N4: usize = 64;
const MAX_RESIDUAL_CHUNKS_PER_AXIS: usize = MAX_RESIDUAL_BLOCK_AXIS_N4 / CHUNK_64_N4;
const MAX_RESIDUAL_CHUNKS: usize = MAX_RESIDUAL_CHUNKS_PER_AXIS * MAX_RESIDUAL_CHUNKS_PER_AXIS;
pub(super) const MAX_DEFERRED_CHROMA_PLANES: usize = MAX_RESIDUAL_CHUNKS * CHROMA_PLANES.len();
pub(super) const MAX_RESIDUAL_PLANES: usize = MAX_RESIDUAL_CHUNKS + MAX_DEFERRED_CHROMA_PLANES;

pub(crate) enum ResidualPlanInput {
    Rect {
        luma_plan: RectLumaPlan,
        chroma_plan: Option<RectChromaPlan>,
        luma_fsc_mode: bool,
        luma_lossless_tx_size: Option<usize>,
        lossless: bool,
    },
    Chroma {
        chroma_plan: RectChromaPlan,
        lossless_luma_fsc: bool,
        lossless: bool,
    },
}

impl ResidualPlanInput {
    pub(super) fn for_each_plane<E: From<ResidualPlanError>>(
        self,
        block_ctx: BlockCtx,
        sink: &mut impl FnMut(ResidualPlanePlan) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Rect {
                luma_plan,
                chroma_plan,
                luma_fsc_mode,
                luma_lossless_tx_size,
                lossless,
            } => plan_rect(
                sink,
                block_ctx,
                luma_plan,
                chroma_plan,
                luma_fsc_mode,
                luma_lossless_tx_size,
                lossless,
            ),
            Self::Chroma {
                chroma_plan,
                lossless_luma_fsc,
                lossless,
            } => plan_chroma(sink, block_ctx, chroma_plan, lossless_luma_fsc, lossless),
        }
    }
}

impl GeneralIntraResidualPlan {
    pub(super) fn take(
        spare: Option<Self>,
        capacity: usize,
        frame: FrameTileCtx,
    ) -> core::result::Result<Self, std::collections::TryReserveError> {
        let mut planes = spare.map(|plan| plan.planes).unwrap_or_default();
        planes.clear();
        planes.try_reserve(capacity)?;
        Ok(Self { planes, frame })
    }

    #[cfg(test)]
    pub(crate) fn rect(
        block_ctx: BlockCtx,
        luma_plan: RectLumaPlan,
        chroma_plan: Option<RectChromaPlan>,
        luma_fsc_mode: bool,
        luma_lossless_tx_size: Option<usize>,
        lossless: bool,
    ) -> core::result::Result<Self, ResidualPlanError> {
        Self::collect(
            None,
            block_ctx,
            ResidualPlanInput::Rect {
                luma_plan,
                chroma_plan,
                luma_fsc_mode,
                luma_lossless_tx_size,
                lossless,
            },
        )
    }

    #[cfg(test)]
    pub(crate) fn chroma(
        block_ctx: BlockCtx,
        chroma_plan: RectChromaPlan,
        lossless_luma_fsc: bool,
    ) -> core::result::Result<Self, ResidualPlanError> {
        Self::collect(
            None,
            block_ctx,
            ResidualPlanInput::Chroma {
                chroma_plan,
                lossless_luma_fsc,
                lossless: lossless_luma_fsc,
            },
        )
    }

    pub(crate) fn collect(
        spare: Option<Self>,
        block_ctx: BlockCtx,
        input: ResidualPlanInput,
    ) -> Result<Self, ResidualPlanError> {
        let mut plan = Self::take(spare, MAX_RESIDUAL_PLANES, block_ctx.frame()).map_err(|_| {
            ResidualPlanError::Allocation {
                plane: match input {
                    ResidualPlanInput::Rect { .. } => PlaneId::Y,
                    ResidualPlanInput::Chroma { .. } => PlaneId::U,
                },
            }
        })?;
        input.for_each_plane(block_ctx, &mut |plane| {
            plan.planes.push(plane);
            Ok::<(), ResidualPlanError>(())
        })?;
        Ok(plan)
    }

    /// The planned transform blocks in syntax order as
    /// `(plane, x, y, tx_size, tx_fills_residual_block)`, positions in plane samples.
    pub(crate) fn transform_blocks(
        &self,
    ) -> impl Iterator<Item = (usize, usize, usize, usize, bool)> + '_ {
        self.planes.iter().map(|plane| {
            (
                plane.plane_id.index(),
                plane.x as usize,
                plane.y as usize,
                usize::from(plane.tx_size),
                plane.tx_fills_residual_block(),
            )
        })
    }
}

/// [`ResidualPlanInput::Chroma`] into `sink`, in syntax order.
fn plan_chroma<E: From<ResidualPlanError>>(
    sink: &mut impl FnMut(ResidualPlanePlan) -> Result<(), E>,
    block_ctx: BlockCtx,
    chroma_plan: RectChromaPlan,
    lossless_luma_fsc: bool,
    lossless: bool,
) -> Result<(), E> {
    let chroma_block = block_ctx.plane_block(PlaneId::U);
    let mut sink = |mut plane: ResidualPlanePlan| {
        if lossless_luma_fsc {
            plane.reconstruction_tx_type = Some(IDTX as u8);
        }
        sink(plane)
    };
    push_chroma_plans(
        &mut sink,
        block_ctx,
        chroma_reconstruction(chroma_plan)?,
        chroma_block.width4(),
        chroma_block.height4(),
        false,
        false,
        lossless,
    )
}

fn chroma_reconstruction(
    plan: RectChromaPlan,
) -> Result<ResidualReconstructionPlan, ResidualPlanError> {
    Ok(match plan {
        RectChromaPlan::Mode(SupportedChromaMode::Dc, None) => {
            ResidualReconstructionPlan::Rect { use_tcq: false }
        }
        RectChromaPlan::Mode(mode, dpcm) => ResidualReconstructionPlan::Chroma { mode, dpcm },
        RectChromaPlan::Directional {
            mode,
            angle_delta_uv,
            dpcm,
        } => ResidualReconstructionPlan::ChromaDirectional {
            mode,
            angle_delta_uv,
            dpcm,
        },
        RectChromaPlan::Cfl {
            params,
            cfl_ds_filter_index,
            sb_mib,
        } => ResidualReconstructionPlan::ChromaCfl {
            params,
            cfl_ds_filter_index,
            sb_mib: u8::try_from(sb_mib).map_err(|_| ResidualPlanError::InvalidGeometry)?,
        },
    })
}

impl ResidualPlanePlan {
    #[expect(clippy::too_many_arguments)]
    fn new(
        block_ctx: BlockCtx,
        plane_id: PlaneId,
        reconstruction: ResidualReconstructionPlan,
        residual_width4: usize,
        residual_height4: usize,
        fsc_mode: bool,
        txb_skip_fsc_mode: bool,
        tx_size_override: Option<usize>,
        defer_reconstruction: bool,
    ) -> core::result::Result<Self, ResidualPlanError> {
        let (rect, rect_tx) = block_ctx.plane_geometry(plane_id);
        let block = block_ctx.frame().plane_block(rect, rect_tx, plane_id);
        let tx = block.tx();
        let tx_size = match tx_size_override {
            Some(tx_size) => tx_size,
            None => tx_size_index(tx.width_log2(), tx.height_log2())
                .map_err(|_| ResidualPlanError::InvalidGeometry)?,
        };
        Ok(Self {
            plane_id,
            rect,
            tx_size: u8::try_from(tx_size).map_err(|_| ResidualPlanError::InvalidGeometry)?,
            x: block.x() as u32,
            y: block.y() as u32,
            tx,
            residual_width4: residual_width4 as u16,
            residual_height4: residual_height4 as u16,
            fsc_mode,
            txb_skip_fsc_mode,
            zero_corners: false,
            defer_reconstruction,
            reconstruction_tx_type: None,
            reconstruction,
        })
    }
}

/// [`ResidualPlanInput::Rect`] into `planes`, in syntax order.
fn plan_rect<E: From<ResidualPlanError>>(
    planes: &mut impl FnMut(ResidualPlanePlan) -> Result<(), E>,
    block_ctx: BlockCtx,
    luma_plan: RectLumaPlan,
    chroma_plan: Option<RectChromaPlan>,
    luma_fsc_mode: bool,
    luma_lossless_tx_size: Option<usize>,
    lossless: bool,
) -> Result<(), E> {
    let luma_reconstruction = ResidualReconstructionPlan::Luma(luma_plan);
    let chroma_reconstruction = chroma_plan.map(chroma_reconstruction).transpose()?;
    let block = block_ctx.block();
    let width_chunks = (block.width4() >> 4).max(1);
    let height_chunks = (block.height4() >> 4).max(1);
    if block.width4() > MAX_RESIDUAL_BLOCK_AXIS_N4 || block.height4() > MAX_RESIDUAL_BLOCK_AXIS_N4 {
        return Err(ResidualPlanError::InvalidGeometry.into());
    }
    let (sub_x, sub_y) = block_ctx.chroma().subsampling(PlaneId::U);
    let double_chroma_w = sub_x != 0 && width_chunks > 1 && !lossless;
    let double_chroma_h = sub_y != 0 && height_chunks > 1 && !lossless;
    let defer_chroma_reconstruction = chroma_reconstruction
        .is_some_and(chroma_depends_on_complete_luma)
        && (width_chunks > 1 || height_chunks > 1);
    let chroma_block = block_ctx.plane_block(PlaneId::U);
    if width_chunks == 1 && height_chunks == 1 {
        if block.row4() < block_ctx.frame_mi_rows() && block.col4() < block_ctx.frame_mi_cols() {
            planes(ResidualPlanePlan::new(
                block_ctx,
                PlaneId::Y,
                luma_reconstruction.for_luma_transform_row(true),
                block.width4(),
                block.height4(),
                luma_fsc_mode,
                luma_fsc_mode,
                luma_lossless_tx_size,
                false,
            )?)?;
            if let Some(reconstruction) = chroma_reconstruction {
                push_chroma_plans(
                    planes,
                    block_ctx,
                    reconstruction,
                    chroma_block.width4(),
                    chroma_block.height4(),
                    luma_fsc_mode,
                    false,
                    lossless,
                )?;
            }
        }
        return Ok(());
    }

    for start_chunk_y in (0..height_chunks).step_by(2) {
        for start_chunk_x in (0..width_chunks).step_by(2) {
            for chunk_y in start_chunk_y..(start_chunk_y + 2).min(height_chunks) {
                for chunk_x in start_chunk_x..(start_chunk_x + 2).min(width_chunks) {
                    if block.row4() + chunk_y * CHUNK_64_N4 >= block_ctx.frame_mi_rows()
                        || block.col4() + chunk_x * CHUNK_64_N4 >= block_ctx.frame_mi_cols()
                    {
                        continue;
                    }
                    let chunk_luma_reconstruction =
                        luma_reconstruction.for_luma_transform_row(chunk_y == 0);
                    planes(ResidualPlanePlan::new(
                        residual_chunk_ctx(block_ctx, chunk_x, chunk_y, 1, 1)?,
                        PlaneId::Y,
                        chunk_luma_reconstruction,
                        block.width4(),
                        block.height4(),
                        luma_fsc_mode,
                        luma_fsc_mode,
                        luma_lossless_tx_size,
                        false,
                    )?)?;
                    if let Some(reconstruction) = chroma_reconstruction
                        && (!double_chroma_w || chunk_x.is_multiple_of(2))
                        && (!double_chroma_h || chunk_y.is_multiple_of(2))
                    {
                        let chunk_width = if double_chroma_w { 2 } else { 1 };
                        let chunk_height = if double_chroma_h { 2 } else { 1 };
                        let chroma_ctx = residual_chunk_ctx(
                            block_ctx,
                            chunk_x,
                            chunk_y,
                            chunk_width,
                            chunk_height,
                        )?;
                        push_chroma_plans(
                            planes,
                            chroma_ctx,
                            reconstruction,
                            chroma_block.width4(),
                            chroma_block.height4(),
                            luma_fsc_mode,
                            defer_chroma_reconstruction,
                            lossless,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

const fn chroma_depends_on_complete_luma(reconstruction: ResidualReconstructionPlan) -> bool {
    matches!(reconstruction, ResidualReconstructionPlan::ChromaCfl { .. })
}

fn residual_chunk_ctx(
    block_ctx: BlockCtx,
    chunk_x: usize,
    chunk_y: usize,
    chunk_width: usize,
    chunk_height: usize,
) -> core::result::Result<BlockCtx, ResidualPlanError> {
    let block = block_ctx.block();
    let (block, tx) = residual_chunk_geometry(block, chunk_x, chunk_y, chunk_width, chunk_height)?;
    let mut chunk_ctx = BlockCtx::from_frame(block, tx, block_ctx.frame());
    if let Some((chroma_ref, chroma_tx)) = block_ctx.chroma_ref() {
        let (chroma_ref, chroma_tx) = if chroma_ref.width4() == block_ctx.block().width4()
            && chroma_ref.height4() == block_ctx.block().height4()
        {
            residual_chunk_geometry(chroma_ref, chunk_x, chunk_y, chunk_width, chunk_height)?
        } else {
            (chroma_ref, chroma_tx)
        };
        chunk_ctx = chunk_ctx.with_chroma_ref(chroma_ref, chroma_tx);
    }
    Ok(chunk_ctx)
}

fn residual_chunk_geometry(
    block: BlockRect,
    chunk_x: usize,
    chunk_y: usize,
    chunk_width: usize,
    chunk_height: usize,
) -> core::result::Result<(BlockRect, TxShape), ResidualPlanError> {
    let offset_x4 = chunk_x
        .checked_mul(CHUNK_64_N4)
        .ok_or(ResidualPlanError::InvalidGeometry)?;
    let offset_y4 = chunk_y
        .checked_mul(CHUNK_64_N4)
        .ok_or(ResidualPlanError::InvalidGeometry)?;
    let width4 = block
        .width4()
        .checked_sub(offset_x4)
        .ok_or(ResidualPlanError::InvalidGeometry)?
        .min(CHUNK_64_N4.saturating_mul(chunk_width));
    let height4 = block
        .height4()
        .checked_sub(offset_y4)
        .ok_or(ResidualPlanError::InvalidGeometry)?
        .min(CHUNK_64_N4.saturating_mul(chunk_height));
    let row4 = block
        .row4()
        .checked_add(offset_y4)
        .ok_or(ResidualPlanError::InvalidGeometry)?;
    let col4 = block
        .col4()
        .checked_add(offset_x4)
        .ok_or(ResidualPlanError::InvalidGeometry)?;
    let tx = TxShape::from_luma_4x4(width4, height4).ok_or(ResidualPlanError::InvalidGeometry)?;
    Ok((BlockRect::new(row4, col4, width4, height4), tx))
}

#[expect(clippy::too_many_arguments)]
fn push_chroma_plans<E: From<ResidualPlanError>>(
    planes: &mut impl FnMut(ResidualPlanePlan) -> Result<(), E>,
    block_ctx: BlockCtx,
    reconstruction: ResidualReconstructionPlan,
    residual_width4: usize,
    residual_height4: usize,
    txb_skip_fsc_mode: bool,
    defer_reconstruction: bool,
    lossless: bool,
) -> Result<(), E> {
    let mut u = ResidualPlanePlan::new(
        block_ctx,
        PlaneId::U,
        reconstruction,
        residual_width4,
        residual_height4,
        false,
        txb_skip_fsc_mode,
        None,
        defer_reconstruction,
    )?;
    if !lossless
        && let ResidualReconstructionPlan::ChromaDirectional {
            mode,
            angle_delta_uv,
            dpcm,
        } = u.reconstruction
    {
        u.reconstruction = resolve_chroma_directional(mode, angle_delta_uv, dpcm, u.tx);
    }
    planes(u)?;
    planes(ResidualPlanePlan {
        plane_id: PlaneId::V,
        ..u
    })
}

pub(super) fn resolve_chroma_directional(
    mode: SupportedChromaMode,
    angle_delta_uv: i8,
    dpcm: Option<splot_recon::DpcmDirection>,
    tx: TxShape,
) -> ResidualReconstructionPlan {
    let Some(base) = mode.directional_base_angle() else {
        return ResidualReconstructionPlan::Chroma { mode, dpcm };
    };
    let nominal = base + i32::from(angle_delta_uv) * 3;
    let unit_w = 1usize << tx.width_log2();
    let unit_h = 1usize << tx.height_log2();
    let mapped = crate::pipeline::general_intra::wide_angle_mapped_p_angle(unit_w, unit_h, nominal);
    let Ok(p_angle) = u16::try_from(mapped) else {
        return ResidualReconstructionPlan::Chroma { mode, dpcm };
    };
    match p_angle {
        1..=89 | 181..=270 => ResidualReconstructionPlan::ChromaOneSided(p_angle, dpcm),
        91..=179 => ResidualReconstructionPlan::ChromaMiddle(p_angle, dpcm),
        _ => ResidualReconstructionPlan::Chroma { mode, dpcm },
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::tile::block_context::ChromaSampling;
    use splot_recon::BitDepth;

    /// The single-chunk planning path plans a block of at most 64x64 with
    /// its own context, which must be the context the chunk loop derives.
    #[test]
    fn single_chunk_context_is_the_block_context() {
        for (w4, h4) in [(1, 1), (1, 4), (4, 1), (2, 8), (16, 16), (16, 4), (8, 16)] {
            let block = BlockRect::new(4, 8, w4, h4);
            let tx = TxShape::from_luma_4x4(w4, h4).expect("block tx shape");
            let chroma_tx = TxShape::from_luma_4x4(w4.max(2), h4.max(2)).expect("chroma shape");
            for block_ctx in [
                BlockCtx::new(block, tx, 64, 64, BitDepth::Eight, ChromaSampling::Yuv420)
                    .with_tile_bounds(0, 0, 64),
                BlockCtx::new(block, tx, 64, 64, BitDepth::Ten, ChromaSampling::Yuv420)
                    .with_chroma_ref(BlockRect::new(4, 8, w4.max(2), h4.max(2)), chroma_tx),
            ] {
                assert_eq!(residual_chunk_ctx(block_ctx, 0, 0, 1, 1), Ok(block_ctx));
            }
        }
    }
}
