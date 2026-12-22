// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    BitDepth, PlaneId, PlaneRect, coefficient_scan_slice, dequantize_block_with, tx_class,
};

use super::{BlockEvidenceId, BlockEvidenceStatus as S};
use crate::bitstream::tile_payload::{
    CoeffBlock, CoefficientCoding, FrameQmSegmentScope, LumaCoeffBlock, evidence_dequant_params,
};
use crate::encoder_syntax::TxType;
use crate::tile::block_context::TxShape;

pub_enums! {
    /// The coefficient domain before inverse transforms.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockCoefficientDomain {
        /// Coefficients of the plane of the transform.
        Plane,
        /// One component of a cross-component transform of U and V.
        CrossComponent {
            /// `cctx_type` of the pair, not zero.
            mode: u8,
        },
    }
}
pub_structs! {
    /// A transform unit's identity within a captured coded frame.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct BlockTransformId {
        pub block: BlockEvidenceId, pub plane: PlaneId,
        /// Transform rectangle in samples of `plane`.
        pub coded: PlaneRect,
    }
    /// Geometry observed in the residual parser.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockTransformEvidence {
        pub id: BlockTransformId,
        /// Transform rectangle in luma samples.
        pub luma_coded: PlaneRect,
        /// Facts of a transform selected by id; `None` in other captures.
        pub details: Option<BlockTransformDetails>,
    }
    /// Transform facts recorded for a selected unit.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockTransformDetails {
        pub has_coefficients: bool,
        /// `PlaneTxType`; `None` without coefficients.
        pub plane_tx_type: Option<TxType>,
        pub lossless: bool,
    }
    /// The quantization matrix selected by AV2 § 7.14.4.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockCoefficientMatrix { pub level: usize, pub user_defined: bool }
    /// The resolved inputs to coefficient dequantization.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockCoefficientQuantization {
        /// Quantizer index of the block, before the adjustments for each plane.
        pub qindex: u32,
        /// DC quantizer (§ 7.14.2) in eighths, before the matrix weight.
        pub dc_quant: u32,
        /// AC quantizer (§ 7.14.2) in eighths, before the matrix weight.
        pub ac_quant: u32,
        /// Divisor of the dequantized value (§ 7.14.4).
        pub denominator: u32,
        pub bit_depth: BitDepth,
        pub matrix: Option<BlockCoefficientMatrix>,
    }
    /// The signaled secondary transform syntax for a luma transform.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockSecondaryTransform {
        /// `sec_tx_type`; 0 selects no secondary transform.
        pub sec_tx_type: u8,
        /// `most_probable_stx_set`; `None` when the block does not code it.
        pub most_probable_stx_set: Option<u8>,
    }
    /// Exact signed coefficient grids from one selected transform.
    #[derive(Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockTransformCoefficients {
        pub id: BlockTransformId,
        /// Grid width in coefficients, at most 32.
        pub width: usize,
        /// Grid height in coefficients, at most 32.
        pub height: usize,
        /// Decoded `Quant` values, where `y * width + x` is the index.
        pub quantized: Vec<i32>,
        /// `Dequant` values (§ 7.14.4) before the inverse transforms, with the index of `quantized`.
        pub dequantized: Vec<i32>,
        /// Grid index of each scan position; `None` without coefficients.
        pub scan: Option<&'static [u16]>,
        /// Number of coded scan positions: the first ones, or the last ones with `forward_scan`.
        pub eob: usize,
        pub domain: BlockCoefficientDomain,
        /// Inputs of the dequantization; `None` without coefficients.
        pub quantization: Option<BlockCoefficientQuantization>,
        /// The block uses trellis-coded quantization.
        pub use_tcq: bool,
        pub secondary: Option<BlockSecondaryTransform>,
        /// The block uses forward skip coding.
        pub forward_scan: bool,
        /// The parser derived the parity of the DC level from the other levels.
        pub dc_parity_hidden: bool,
    }
    pub(crate) struct TransformCoefficientContext<'a> {
        pub(crate) arena: &'a [i32], pub(crate) qindex: u32,
        pub(crate) segment_id: u8, pub(crate) bit_depth: BitDepth,
    }
    pub(crate) struct DecodedTransformUnit<'a> {
        pub(crate) plane: PlaneId, pub(crate) x: usize, pub(crate) y: usize, pub(crate) tx_size: u8,
        pub(crate) coeffs: &'a LumaCoeffBlock, pub(crate) cctx_u: Option<&'a LumaCoeffBlock>,
    }
}
impl BlockTransformId {
    pub_getters! {
        "Identifies a transform by its coding block, plane and native rectangle." #[must_use] const fn new(block: BlockEvidenceId, plane: PlaneId, coded: PlaneRect) -> Self => Self { block, plane, coded };
    }
}
impl DecodedTransformUnit<'_> {
    pub(crate) fn to_evidence(
        &self,
        block: BlockEvidenceId,
        subsampling: (bool, bool),
    ) -> Option<BlockTransformEvidence> {
        let shape = TxShape::from_tx_size(usize::from(self.tx_size))?;
        let (w, h) = (1 << shape.width_log2(), 1 << shape.height_log2());
        let coded = PlaneRect::new(self.x, self.y, w, h).ok()?;
        let luma_coded = if self.plane == PlaneId::Y {
            coded
        } else {
            let (sx, sy) = (usize::from(subsampling.0), usize::from(subsampling.1));
            PlaneRect::new(self.x << sx, self.y << sy, w << sx, h << sy).ok()?
        };
        Some(BlockTransformEvidence {
            id: BlockTransformId::new(block, self.plane, coded),
            luma_coded,
            details: None,
        })
    }
    pub(crate) fn details(&self) -> BlockTransformDetails {
        let has_coefficients = self.coeffs.eob() != 0;
        let plane_tx_type = has_coefficients
            .then(|| TxType::from_ordinal(self.coeffs.plane_tx_type()))
            .flatten();
        BlockTransformDetails {
            has_coefficients,
            plane_tx_type,
            lossless: self.coeffs.lossless(),
        }
    }
    pub(super) fn capture_coefficients(
        &self,
        id: BlockTransformId,
        ctx: &TransformCoefficientContext<'_>,
    ) -> Result<BlockTransformCoefficients, S> {
        let (width, height) = (id.coded.width().min(32), id.coded.height().min(32));
        let (mut quantized, mut dequantized) =
            (zero_grid(width * height)?, zero_grid(width * height)?);
        let eob = self.coeffs.eob();
        let cctx = self
            .cctx_u
            .and_then(|u| u.tool.cctx().filter(|&m| m != 0).map(|m| (u, m)));
        let domain = cctx.map_or(BlockCoefficientDomain::Plane, |(_, mode)| {
            BlockCoefficientDomain::CrossComponent { mode }
        });
        let (mut scan, mut quantization) = (None, None);
        if eob != 0 {
            let block = CoeffBlock::new(self.coeffs, ctx.arena).map_err(unavail)?;
            let scan_map = coefficient_scan_slice(width, height, tx_class(block.plane_tx_type()))
                .map_err(unavail)?;
            if block.scan_order() {
                let positions = scan_map.get(..block.quant.len()).ok_or(S::Unavailable)?;
                for (&v, &pos) in block.quant.iter().zip(positions) {
                    quantized[usize::from(pos)] = v;
                }
            } else {
                quantized
                    .get_mut(..block.quant.len())
                    .ok_or(S::Unavailable)?
                    .copy_from_slice(block.quant);
            }
            scan = Some(scan_map);
            let _seg = FrameQmSegmentScope::install(usize::from(ctx.segment_id));
            let tx_type = cctx.map_or_else(|| block.plane_tx_type(), |(u, _)| u.plane_tx_type());
            let params = evidence_dequant_params(
                ctx.qindex,
                id.plane,
                (id.coded.width(), id.coded.height()),
                tx_type,
                block.use_tcq(),
                ctx.bit_depth,
            );
            let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
                .map_err(unavail)?
                .backend();
            dequantize_block_with(backend, &params, &quantized, &mut dequantized)
                .map_err(unavail)?;
            quantization = Some(BlockCoefficientQuantization {
                qindex: ctx.qindex,
                dc_quant: params.dc_quant,
                ac_quant: params.ac_quant,
                denominator: params.dq_denom,
                bit_depth: params.bit_depth,
                matrix: params.qm.map(|q| BlockCoefficientMatrix {
                    level: q.seg_level,
                    user_defined: q.user.is_some(),
                }),
            });
        }
        Ok(BlockTransformCoefficients {
            id,
            width,
            height,
            quantized,
            dequantized,
            scan,
            eob,
            domain,
            quantization,
            use_tcq: self.coeffs.use_tcq(),
            secondary: self.coeffs.tool.ist().map(|i| BlockSecondaryTransform {
                sec_tx_type: i.sec_tx_type,
                most_probable_stx_set: i.most_probable_stx_set,
            }),
            forward_scan: self.coeffs.coding == CoefficientCoding::ForwardSkip,
            dc_parity_hidden: self.coeffs.coding == CoefficientCoding::HiddenDcParity,
        })
    }
}
fn unavail<T>(_: T) -> S {
    S::Unavailable
}
fn zero_grid(len: usize) -> Result<Vec<i32>, S> {
    let mut grid = Vec::new();
    grid.try_reserve_exact(len)
        .map_err(|_| S::AllocationFailed)?;
    grid.resize(len, 0);
    Ok(grid)
}
