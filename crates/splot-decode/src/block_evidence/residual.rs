// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    DctWeights, DequantBlockParams, InverseTransform2dOuter, PlaneRect, coefficient_scan_slice,
    tx_class,
};

use super::{
    BlockCoefficientQuantization, BlockEvidenceStatus, DecodeStage, StageEvidence,
    StageEvidenceStatus, operands::Selection,
};
use crate::bitstream::tile_payload::CoeffBlock;

/// One raster position in the primary luma coefficient grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResidualCoefficient {
    /// Signed decoded level, including implicit zeros.
    pub quantized: i32,
    /// Signed § 7.14.4 value before rectangular scaling.
    pub dequantized: i32,
}

/// One input to the selected vertical dot product.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResidualRow {
    /// Signed horizontal result after Round2 and clipping to BitDepth + 8 signed bits.
    pub value: i32,
    /// Vertical matrix weight for this row.
    pub weight: i32,
}

/// One luma residual before reconstruction. No source pixels or encoder decisions are implied.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResidualEvidence {
    /// The decoder skipped the residual for this plane rectangle.
    Skipped(PlaneRect),
    /// Two primary inverse DCT passes with no secondary or cross-component transform.
    Dct(DctEvidence),
}

/// Inputs and intermediates of the § 7.15.4.1 matrix transform for a single luma point.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct DctEvidence {
    /// Full native transform rectangle.
    pub block: PlaneRect,
    /// Inputs to inverse quantization.
    pub quantization: BlockCoefficientQuantization,
    /// Whether the block uses trellis-coded quantization.
    pub use_tcq: bool,
    /// Coded extent in scan order.
    pub eob: usize,
    /// Scan position to raster offset.
    pub scan: &'static [u16],
    /// Full raster grid, indexed by row times width plus column.
    pub coefficients: Vec<ResidualCoefficient>,
    /// Apply Round2(2896 × dequantized, 12) before the horizontal pass.
    pub rescale: bool,
    /// Horizontal dot product weights in column order for the selected x.
    pub horizontal: Vec<i32>,
    /// Round2 shift for the horizontal dot products.
    pub row_shift: u8,
    /// Inputs to the vertical pass in row order for the selected y.
    pub vertical: Vec<ResidualRow>,
    /// Round2 shift for the vertical dot product before clipping to BitDepth + 1 signed bits.
    pub col_shift: u8,
    /// Signed output before prediction addition.
    pub result: i32,
}

impl ResidualEvidence {
    pub(super) fn matches(&self, stage: &StageEvidence) -> bool {
        let (status, sample) = match self {
            Self::Skipped(_) => (StageEvidenceStatus::Skipped, 0),
            Self::Dct(dct) => (StageEvidenceStatus::Applied, dct.result),
        };
        stage.stage == DecodeStage::Residual && stage.status == status && stage.samples == [sample]
    }
}

impl Selection<'_> {
    pub(crate) fn skip_residual(self, area: PlaneRect) {
        self.store(
            |state| &mut state.residual,
            |_| Ok(ResidualEvidence::Skipped(area)),
        );
    }

    pub(crate) fn dct(
        self,
        block: PlaneRect,
        coeffs: CoeffBlock<'_>,
        (qindex, params): (u32, &DequantBlockParams),
        transform: InverseTransform2dOuter,
        weights: &DctWeights,
        (dequant, rows, result): (&[i32], &[i32], i32),
    ) {
        let (width, height) = (block.width(), block.height());
        let x = self.point.x() - block.x();
        self.store(
            |state| &mut state.residual,
            |budget| {
                let scan = coefficient_scan_slice(width, height, tx_class(coeffs.plane_tx_type()))
                    .map_err(|_| BlockEvidenceStatus::Unavailable)?;
                let coefficients =
                    budget.collect(dequant.iter().enumerate().map(|(i, &dequantized)| {
                        ResidualCoefficient {
                            quantized: coeffs.quant.get(i).copied().unwrap_or(0),
                            dequantized,
                        }
                    }))?;
                let horizontal = budget.collect(weights.horizontal[..width].iter().copied())?;
                let vertical = budget.collect(
                    rows[..width * height]
                        .chunks_exact(width)
                        .zip(weights.vertical)
                        .map(|(row, weight)| ResidualRow {
                            value: row[x],
                            weight,
                        }),
                )?;
                Ok(ResidualEvidence::Dct(DctEvidence {
                    block,
                    quantization: BlockCoefficientQuantization {
                        qindex,
                        dc_quant: params.dc_quant,
                        ac_quant: params.ac_quant,
                        denominator: params.dq_denom,
                        bit_depth: params.bit_depth,
                        matrix: None,
                    },
                    use_tcq: coeffs.use_tcq(),
                    eob: coeffs.eob(),
                    scan,
                    coefficients,
                    rescale: weights.rescale,
                    horizontal,
                    vertical,
                    row_shift: transform.row_shift,
                    col_shift: transform.col_shift,
                    result,
                }))
            },
        );
    }
}
