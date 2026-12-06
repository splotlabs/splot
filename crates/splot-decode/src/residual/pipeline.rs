// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Runtime residual transform dispatch.

use splot_recon::{DpcmDirection, IntraCardinalDirection, IntraSmoothMode, PlaneId};

use crate::bitstream::tile_payload::{CflParams, LumaPalette, SupportedChromaMode};
use crate::tile::block_context::{BlockRect, FrameTileCtx, TxShape};

mod chroma_pair;
mod palette;
pub(crate) use palette::palette_color_index_context;
mod plan;
mod plane_execution;
mod reconstruct_dispatch;
mod transform_units;

#[cfg(test)]
use crate::bitstream::tile_payload::{
    GeneralIntraResidualError, LumaTransformTypeContext, PositionedLumaCoeffBlock,
};
#[cfg(test)]
use plan::MAX_RESIDUAL_PLANES;
pub(crate) use plan::ResidualPlanInput;
#[cfg(test)]
use plane_execution::{
    CctxRole, ParsedResidualPlane, ParsedResidualPlaneKind, ParsedTransformUnit,
    chroma_angle_delta_uv,
};
pub(crate) use plane_execution::{
    ParsedGeneralIntraResidual, ResidualParseError, ResidualPlaneArena,
};
#[cfg(test)]
use splot_core::tables::conversion::TX_WIDTH_LOG2;
#[cfg(test)]
use transform_units::tx_size_log2;

const CHROMA_PLANES: [PlaneId; 2] = [PlaneId::U, PlaneId::V];
const CHUNK_64_N4: usize = 16;
const TX_4X4: usize = 0;
const DCT_DCT: usize = 0;
const IDTX: usize = 9;

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct GeneralIntraResidualPlan {
    planes: Vec<ResidualPlanePlan>,
    frame: FrameTileCtx,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RectLumaPlan {
    Palette {
        palette: LumaPalette,
        use_tcq: bool,
    },
    Dc {
        use_tcq: bool,
    },
    Dip {
        mode: u8,
        transpose: bool,
        use_tcq: bool,
    },
    Middle {
        p_angle: u16,
        use_tcq: bool,
    },
    MiddleMrl {
        p_angle: u16,
        mrl_index: u8,
        above_mrl_index: u8,
        is_sb_boundary: bool,
        secondary_mrl: bool,
        use_tcq: bool,
    },
    OneSidedAboveMrl {
        p_angle: u16,
        mrl_index: u8,
        above_mrl_index: u8,
        secondary_mrl: bool,
        use_tcq: bool,
    },
    OneSidedLeftMrl {
        p_angle: u16,
        mrl_index: u8,
        above_mrl_index: u8,
        is_sb_boundary: bool,
        secondary_mrl: bool,
        use_tcq: bool,
    },
    CardinalMrl {
        direction: IntraCardinalDirection,
        mrl_index: u8,
        above_mrl_index: u8,
        secondary_mrl: bool,
        use_tcq: bool,
    },
    OneSidedAbove {
        p_angle: u16,
        use_tcq: bool,
    },
    OneSidedLeft {
        p_angle: u16,
        use_tcq: bool,
    },
    Cardinal {
        direction: IntraCardinalDirection,
        use_tcq: bool,
    },
    Paeth {
        use_tcq: bool,
    },
    Smooth {
        mode: IntraSmoothMode,
        use_tcq: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RectChromaPlan {
    Mode(SupportedChromaMode, Option<DpcmDirection>),
    Directional {
        mode: SupportedChromaMode,
        angle_delta_uv: i8,
        dpcm: Option<DpcmDirection>,
    },
    Cfl {
        params: CflParams,
        cfl_ds_filter_index: u8,
        sb_mib: usize,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum ResidualPlanError {
    #[error("residual plan geometry is inconsistent with the AV2 block-size domain")]
    InvalidGeometry,
    #[error("failed to allocate general-intra residual plan storage for the {plane:?} plane")]
    Allocation { plane: PlaneId },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ResidualPlanePlan {
    plane_id: PlaneId,
    rect: BlockRect,
    tx_size: u8,
    x: u32,
    y: u32,
    tx: TxShape,
    residual_width4: u16,
    residual_height4: u16,
    fsc_mode: bool,
    txb_skip_fsc_mode: bool,
    zero_corners: bool,
    defer_reconstruction: bool,
    reconstruction_tx_type: Option<u8>,
    reconstruction: ResidualReconstructionPlan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResidualReconstructionPlan {
    Luma(RectLumaPlan),
    Chroma {
        mode: SupportedChromaMode,
        dpcm: Option<DpcmDirection>,
    },
    ChromaDirectional {
        mode: SupportedChromaMode,
        angle_delta_uv: i8,
        dpcm: Option<DpcmDirection>,
    },
    ChromaOneSided(u16, Option<DpcmDirection>),
    ChromaMiddle(u16, Option<DpcmDirection>),
    ChromaCfl {
        params: CflParams,
        cfl_ds_filter_index: u8,
        sb_mib: u8,
    },
    Rect {
        use_tcq: bool,
    },
}

/// Deblock metadata recorder for residual reconstruction.
pub(crate) struct DeblockRecorder<'a> {
    pub(crate) needs: crate::filters::wienerns_lr::FilterRecordNeeds,
    pub(crate) blocks: &'a mut Vec<crate::filters::deblock::DeblockBlock>,
    pub(crate) chroma_blocks: &'a mut crate::filters::deblock::ChromaDeblockRecords,
    pub(crate) tx_skip_records:
        &'a mut Vec<crate::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord>,
    pub(crate) block_r: usize,
    pub(crate) block_c: usize,
    pub(crate) chroma_subsampling: (u32, u32),
    pub(crate) qindex: u16,
    pub(crate) lossless: bool,
}

impl DeblockRecorder<'_> {
    /// Records a chroma transform unit once for both planes: from its U
    /// unit, as V's has the same geometry ([`ChromaDeblockRecords`]).
    ///
    /// [`ChromaDeblockRecords`]: crate::filters::deblock::ChromaDeblockRecords
    pub(crate) fn record_chroma_unit(
        &mut self,
        plane_id: PlaneId,
        x: usize,
        y: usize,
        tx_size: usize,
    ) {
        if !self.needs.deblock || plane_id != PlaneId::U {
            return;
        }
        if let Some(record) = crate::filters::wienerns_lr::chroma_transform_deblock_block(
            x,
            y,
            tx_size,
            None,
            self.chroma_subsampling,
            self.qindex,
            self.lossless,
        ) {
            self.chroma_blocks.push(record);
        }
    }

    pub(crate) fn record_luma_unit(
        &mut self,
        r: usize,
        c: usize,
        n4w: usize,
        n4h: usize,
        luma_tx: usize,
        eob: usize,
    ) {
        if !self.needs.any() {
            return;
        }
        let luma = crate::filters::deblock::DeblockBlock {
            r: r as u16,
            c: c as u16,
            n4w: n4w as u8,
            n4h: n4h as u8,
            tx: luma_tx as u8,
            skip: false,
            lossless: self.lossless,
            qindex: self.qindex,
            prediction: crate::filters::deblock::DeblockPredictionUnit::new(
                self.block_r,
                self.block_c,
                luma_tx,
            ),
            sub_pu_size: None,
        };
        self.needs
            .record_luma(self.blocks, self.tx_skip_records, luma, eob);
    }
}

#[cfg(test)]
mod tests;
