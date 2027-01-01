// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warp leaves of the encoder facade: `WARPMV` and `WARP_NEWMV` with the
//! `LOCALWARP`, `EXTENDWARP` and `DELTAWARP` models (§ 5.20.7.11,
//! § 5.20.7.14, § 5.20.7.7). The decoder's § 7.12 warp stack and § 7.13.3
//! derivations build every model; the encoder only names the choice.

use crate::symbol_encoder::SymbolSink;

use super::encoder_leaf::{EncoderMotion, EncoderWarpMotion, EncoderWarpSource, PlacedWarp};
use super::{EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, rule};
pub use splot_decode::encoder_syntax::{MotionVector, WarpModel, WarpModes};

const NO_WARP_MODES: EncoderSyntaxError =
    EncoderSyntaxError::Unsupported("warp modes this block cannot code");

/// The warp tools a leaf can code.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WarpOptions {
    /// `WARP_NEWMV`; a `force_integer_mv` frame codes `WARPMV` only.
    pub newmv: bool,
    /// [`WarpModel::Local`].
    pub local: bool,
    /// [`WarpModel::Extend`].
    pub extend: bool,
    /// `enable_six_param_warp_delta`.
    pub six_param: bool,
}

impl IntraTileSyntax {
    /// The warp tools `leaf` can code from list reference `ref_frame`;
    /// `None` where it codes no warp block.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a reference `leaf` cannot code.
    pub fn warp_options(&self, leaf: &LeafBlock, ref_frame: usize) -> Result<Option<WarpOptions>> {
        if !self.inter_allowed(leaf) {
            return Ok(None);
        }
        let ref_frame = self.list_reference(ref_frame)?;
        Ok(self
            .inter_ref()?
            .tile
            .warp_options(&leaf.frontier, ref_frame))
    }

    /// Explicit block precisions below frame precision that `WARP_NEWMV` at
    /// `leaf` can code, finest first; empty when warp `NEWMV` or `enable_flex_mvres` is off.
    pub(crate) fn warp_newmv_precisions(
        &self,
        leaf: &LeafBlock,
        ref_frame: usize,
    ) -> Result<Vec<u8>> {
        if !self
            .warp_options(leaf, ref_frame)?
            .is_some_and(|opts| opts.newmv)
        {
            return Ok(Vec::new());
        }
        self.newmv_precisions(leaf)
    }

    /// Predicts `modes` (`mv` already snapped) at `leaf` and fills `src` (`u16`)
    /// and `err` (`src - pred`, `i32`), returning `(satd, bit_depth_bits)` or
    /// `None` if `WarpShear` fails.
    #[inline(never)]
    pub(crate) fn warp_luma_error(
        &mut self,
        leaf: &LeafBlock,
        modes: WarpModes,
        base: MotionVector,
        src: &mut Vec<u16>,
        err: &mut Vec<i32>,
        tmp: &mut Vec<i32>,
    ) -> Result<Option<(u64, u8)>> {
        let (_, warp) = self.warp_trial(leaf, (modes, base))?;
        if warp
            .model()
            .1
            .is_some_and(|p| splot_recon::WarpShear::new(p).is_none())
        {
            return Ok(None);
        }
        let satd = self.warp_satd(leaf, &warp)?;
        let (w, h) = leaf.dimensions()?;
        let (x0, y0) = (leaf.frontier.c * 4, leaf.frontier.r * 4);
        self.samples.luma_values((x0, y0, w, h), src)?;
        err.resize(w * h, 0);
        let units = splot_decode::codec_shared::prediction::inter::inter_residual_units(
            &leaf.frontier,
            splot_core::headers::sequence::ChromaFormatIdc::Monochrome,
            false,
        )
        .map_err(rule("warp residual"))?;
        for &(plane, ux, uy, tx_size, fills_block) in &units {
            if plane != 0 {
                continue;
            }
            let (log2_w, log2_h) = super::tx_log2(tx_size)?;
            let (uw, uh) = (1usize << log2_w, 1usize << log2_h);
            let tx = super::TransformBlock {
                tx_type: super::TxType::DctDct,
                plane,
                x: ux,
                y: uy,
                tx_size,
                fills_block,
                ist: super::Ist::OFF,
                cctx: 0,
            };
            self.samples.block_residual(&tx, tmp)?;
            for row in 0..uh {
                let dst = (uy - y0 + row) * w + (ux - x0);
                err[dst..dst + uw].copy_from_slice(&tmp[row * uw..(row + 1) * uw]);
            }
        }
        Ok(Some((satd, self.samples.info().bit_depth().bits())))
    }

    /// The vector a difference of `modes` at `leaf` adds to: the DRL
    /// candidate of a `WARP_NEWMV` at its precision, the candidate vector of a
    /// `WARPMV` at the frame precision.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn warp_base(&mut self, leaf: &LeafBlock, modes: WarpModes) -> Result<MotionVector> {
        let motion = self.warp_choice(leaf, modes)?;
        self.warp_choice_base(leaf, motion)
    }

    /// [`Self::warp_base`] of the checked `motion`.
    fn warp_choice_base(
        &mut self,
        leaf: &LeafBlock,
        motion: EncoderWarpMotion,
    ) -> Result<MotionVector> {
        let motion = EncoderMotion::Warp(EncoderWarpMotion {
            mvd: Some(MotionVector::default()),
            ..motion
        });
        let tile = &mut self.inter_state()?.tile;
        Ok(tile
            .motion_vectors(&leaf.frontier, motion)
            .map_err(rule("warp vector"))?[0])
    }

    /// The difference step of `modes` in `1/8` samples: the frame step of a
    /// `WARPMV`, the step of its block precision of a `WARP_NEWMV`.
    #[must_use]
    pub fn warp_step(&self, modes: &WarpModes) -> i32 {
        let precision = match modes.model {
            WarpModel::Candidate => None,
            _ => modes.precision,
        };
        1 << super::MV_PRECISION_EIGHTH_PEL
            .saturating_sub(precision.unwrap_or_else(|| self.mv_precision()))
    }

    /// The warp syntax of `modes` at `leaf`, whose vector is `base`, its
    /// [`Self::warp_base`], plus its difference, and the block it resolves to.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub(crate) fn warp_trial(
        &mut self,
        leaf: &LeafBlock,
        (modes, base): (WarpModes, MotionVector),
    ) -> Result<(EncoderWarpMotion, PlacedWarp)> {
        if self.leaf_segment_forces_globalmv() {
            return Err(NO_WARP_MODES);
        }
        let mut motion = self.unchecked_warp_choice(leaf, modes)?;
        motion.mvd = modes.mv.map(|target| MotionVector {
            row: target.row - base.row,
            col: target.col - base.col,
        });
        let tile = &mut self.inter_state()?.tile;
        let placed = tile.place_warp(&leaf.frontier, motion);
        Ok((motion, placed.map_err(rule("warp motion"))?))
    }

    /// The luma SATD of the decoder's prediction of `warp`, a
    /// [`Self::warp_trial`] at `leaf`. The prediction overwrites the leaf's
    /// luma samples and drops the planned leaf.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a leaf that leaves the frame storage.
    pub(crate) fn warp_satd(&mut self, leaf: &LeafBlock, warp: &PlacedWarp) -> Result<u64> {
        self.clear_inter_plan();
        let (width, height) = leaf.dimensions()?;
        let rect = (leaf.frontier.c * 4, leaf.frontier.r * 4, width, height);
        if !self.samples.stores_luma(rect)? {
            return Err(EncoderSyntaxError::Unsupported(
                "a warp leaf outside the frame",
            ));
        }
        let inter = self.inter.as_ref().ok_or(EncoderSyntaxError::Unsupported(
            "inter syntax in an intra frame",
        ))?;
        self.samples
            .predict_inter(warp.block(), inter.tile.lists())
            .map_err(rule("warp prediction"))?;
        self.samples.luma_satd(rect)
    }

    /// Prices into `symbols` every symbol that `warp`, a [`Self::warp_trial`],
    /// codes at `leaf`, and puts the CDFs back.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub(crate) fn price_warp(
        &mut self,
        leaf: &LeafBlock,
        warp: EncoderWarpMotion,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let motion = EncoderMotion::Warp(warp);
        let tile = &self.inter_ref()?.tile;
        let coded = tile
            .mode_symbols(&leaf.frontier, motion)
            .and_then(|mut coded| {
                tile.warp_tail(&leaf.frontier, warp, &mut coded.list)?;
                Ok(coded)
            })
            .map_err(|_| NO_WARP_MODES)?;
        let coding = tile.mvd_coding(motion).map_err(rule("warp difference"))?;
        let mark = self.journal.mark();
        let priced = self.put_mode_elements(symbols, coded).and_then(|()| {
            super::mv::write_mvds(
                (&mut self.cdfs, &mut self.journal),
                coding,
                &motion.coded_mvds(),
                symbols,
            )
        });
        self.journal.rollback(&mut self.cdfs, mark)?;
        priced
    }

    /// The decoder's warp syntax of `modes` at `leaf`, its symbols checked.
    pub(super) fn warp_motion(
        &mut self,
        leaf: &LeafBlock,
        modes: WarpModes,
    ) -> Result<EncoderWarpMotion> {
        let mut motion = self.warp_choice(leaf, modes)?;
        if let Some(target) = modes.mv {
            let base = self.warp_choice_base(leaf, motion)?;
            let step = self.warp_step(&modes);
            let mvd = MotionVector {
                row: target.row - base.row,
                col: target.col - base.col,
            };
            if mvd.row % step != 0 || mvd.col % step != 0 {
                return Err(EncoderSyntaxError::Unsupported(
                    "a warp vector off the precision lattice",
                ));
            }
            motion.mvd = Some(mvd);
        }
        Ok(motion)
    }

    /// The warp syntax of `modes` with a zero difference, checked against the
    /// decoder's reads.
    fn warp_choice(&mut self, leaf: &LeafBlock, modes: WarpModes) -> Result<EncoderWarpMotion> {
        let motion = self.unchecked_warp_choice(leaf, modes)?;
        let tile = &self.inter_ref()?.tile;
        tile.mode_symbols(&leaf.frontier, EncoderMotion::Warp(motion))
            .and_then(|mut coded| {
                let checked = tile.warp_tail(&leaf.frontier, motion, &mut coded.list);
                tile.keep_symbols(coded);
                checked
            })
            .map(|()| motion)
            .map_err(|_| NO_WARP_MODES)
    }

    fn unchecked_warp_choice(
        &self,
        leaf: &LeafBlock,
        modes: WarpModes,
    ) -> Result<EncoderWarpMotion> {
        if !self.inter_allowed(leaf) {
            return Err(EncoderSyntaxError::Unsupported("a warp block here"));
        }
        let source = match modes.model {
            WarpModel::Candidate => EncoderWarpSource::Candidate,
            WarpModel::Local => EncoderWarpSource::Local,
            WarpModel::Extend => EncoderWarpSource::Extend,
            WarpModel::Delta {
                high_precision,
                values,
            } => EncoderWarpSource::Delta {
                high_precision,
                values,
            },
        };
        let newmv = modes.model != WarpModel::Candidate;
        Ok(EncoderWarpMotion {
            ref_frame: self.list_reference(modes.ref_frame)?,
            source,
            ref_mv_idx: modes.drl,
            ref_warp_idx: modes.warp_idx,
            mvd: (newmv || modes.mv.is_some()).then_some(MotionVector::default()),
            precision: modes.precision,
            interintra: modes
                .interintra
                .map(super::inter::interintra_prediction)
                .transpose()?,
        })
    }

    fn list_reference(&self, ref_frame: usize) -> Result<i8> {
        i8::try_from(ref_frame)
            .ok()
            .filter(|_| ref_frame < self.reference_count())
            .ok_or(EncoderSyntaxError::Unsupported("reference index"))
    }
}
