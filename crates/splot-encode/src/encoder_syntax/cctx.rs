// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Cross-chroma transforms (CCTX, § 5.20.7.27, § 7.14.6) of the encoder facade.

use splot_recon::{CCTX_MTX, PlaneId};

use super::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, TransformBlock, block_eob, rule,
    tx_log2,
};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::general_intra_residual::cctx::cctx_pair_residuals_with;
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    CoeffBlock, LumaCoeffBlock, TransformTool, is_cctx_geometry_allowed,
};

pub(super) fn check_cctx_pair(u: &TransformBlock, v: &TransformBlock) -> Result<()> {
    if (u.plane, v.plane) != (1, 2)
        || (u.x, u.y, u.tx_size, u.tx_type) != (v.x, v.y, v.tx_size, v.tx_type)
    {
        return Err(EncoderSyntaxError::Unsupported("CCTX chroma pair"));
    }
    Ok(())
}

impl IntraTileSyntax {
    /// Whether U block `tx` with `eob` codes `cctx_type` (§ 5.20.7.27).
    #[must_use]
    pub fn cctx_coded(&self, tx: &TransformBlock, eob: usize) -> bool {
        self.tools.enable_cctx
            && !self.tools.lossless
            && tx.plane == 1
            && self.cctx_leaf
            && eob > 0
            && (self.leaf_is_inter() || eob != 1)
    }

    /// Frozen `TileCdfSelector::CctxType` symbol costs in 1/256 bit.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] if the tile's `CctxType` row is unavailable.
    pub(crate) fn cctx_type_costs(&mut self) -> Result<[u32; 7]> {
        self.without_cdf_journal(|syntax| {
            let row = syntax.tile_row(TileCdfSelector::CctxType)?;
            let max = crate::rd::coeff_rate::clamp_rate(crate::rd::Bits::IMPOSSIBLE);
            let mut costs = [max; 7];
            if !crate::rd::fill_row_costs_n::<7>(row, &mut costs, max) {
                for (s, slot) in costs.iter_mut().enumerate() {
                    *slot = crate::rd::coeff_rate::clamp_rate(crate::rd::symbol_cost(row, s));
                }
            }
            Ok(costs)
        })
    }

    /// Sends the `cctx_type` of U block `tx` with `eob` to `put` as `(CDF row,
    /// value)`; nothing when the decoder does not read it.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a `cctx_type` the block
    /// cannot code, and the first error of `put`.
    pub fn code_cctx_type<E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        eob: usize,
        put: impl FnOnce(&mut [u16], usize) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        if !self.cctx_coded(tx, eob) {
            if tx.cctx != 0 {
                return Err(EncoderSyntaxError::Unsupported("CCTX for this block and eob").into());
            }
            return Ok(());
        }
        if usize::from(tx.cctx) > CCTX_MTX.len() {
            return Err(EncoderSyntaxError::Unsupported("CCTX type").into());
        }
        put(self.tile_row(TileCdfSelector::CctxType)?, tx.cctx.into())
    }

    /// The row-major residuals of chroma blocks `u` (with its `cctx`) and `v` of
    /// one position coded as `levels`, with the decoder's dequantization,
    /// inverse cross-chroma transform and inverse transform.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a `cctx` of `0` or blocks the decoder
    /// cannot pair.
    pub fn cctx_residuals(
        &self,
        [u, v]: [&TransformBlock; 2],
        levels: [&[i32]; 2],
    ) -> Result<[Vec<i32>; 2]> {
        check_cctx_pair(u, v)?;
        let block = |tx: &TransformBlock, levels: &[i32], tool| -> Result<LumaCoeffBlock> {
            let nonzero = crate::kernels::rdoq::raster_end(self.backend, levels);
            Ok(LumaCoeffBlock {
                eob: block_eob(self.backend, tx, levels)? as u16,
                quant_start: 0,
                quant_len: nonzero as u16,
                zero_tail: (levels.len() - nonzero) as u16,
                tool,
                ..LumaCoeffBlock::empty(tx.tx_type as usize, false)
            })
        };
        let u_block = block(u, levels[0], TransformTool::Cctx(u.cctx))?;
        let v_block = block(v, levels[1], TransformTool::None)?;
        let _quant = self.tools.quant_scopes(usize::from(self.leaf_segment()));
        cctx_pair_residuals_with(
            self.backend,
            [
                CoeffBlock::new(&u_block, levels[0]).map_err(rule("CCTX block"))?,
                CoeffBlock::new(&v_block, levels[1]).map_err(rule("CCTX block"))?,
            ],
            self.tools.qindex,
            tx_log2(u.tx_size)?,
            u.cctx.into(),
            self.uses_ddt(),
            self.tools.bit_depth,
        )
        .map_err(rule("CCTX reconstruction"))
    }

    /// Records whether the chroma of `leaf` may code CCTX (§ 5.20.7.27
    /// `is_cctx_allowed` geometry), for the leaf just planned.
    pub(super) fn plan_cctx(&mut self, leaf: &LeafBlock) {
        let (block_ctx, _) = self.block_ctx(leaf);
        let (sub_x, sub_y) = self.chroma.subsampling();
        let plane = block_ctx.plane_block(PlaneId::U);
        self.cctx_leaf = leaf.has_chroma()
            && is_cctx_geometry_allowed(sub_x && sub_y, plane.width4() * 4, plane.height4() * 4);
    }
}
