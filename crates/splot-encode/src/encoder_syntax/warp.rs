// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warp leaves of the encoder facade: `WARPMV` and `WARP_NEWMV` with the
//! `LOCALWARP`, `EXTENDWARP` and `DELTAWARP` models (§ 5.20.7.11,
//! § 5.20.7.14, § 5.20.7.7). The decoder's § 7.12 warp stack and § 7.13.3
//! derivations build every model; the encoder only names the choice.

use splot_recon::{PlaneId, PlaneRect};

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

    /// Prices into `symbols` the mode syntax, the difference and the warp tail
    /// of `modes` at `leaf`, whose vector is `base`, its [`Self::warp_base`],
    /// plus its difference, puts the CDFs back and resolves the block.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub(crate) fn warp_trial(
        &mut self,
        leaf: &LeafBlock,
        (modes, base): (WarpModes, MotionVector),
        symbols: &mut impl SymbolSink,
    ) -> Result<PlacedWarp> {
        let mut motion = self.unchecked_warp_choice(leaf, modes)?;
        motion.mvd = modes.mv.map(|target| MotionVector {
            row: target.row - base.row,
            col: target.col - base.col,
        });
        let mark = self.journal.mark();
        let priced = self.price_warp(leaf, motion, symbols);
        self.journal.rollback(&mut self.cdfs, mark)?;
        priced?;
        self.inter_state()?
            .tile
            .place_warp(&leaf.frontier, motion)
            .map_err(rule("warp motion"))
    }

    /// Writes into `out` the decoder's row-major luma prediction of `warp`, a
    /// [`Self::warp_trial`] at `leaf`. It overwrites the leaf's luma samples
    /// and drops the planned leaf.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a leaf that leaves the frame storage.
    pub(crate) fn warp_prediction(
        &mut self,
        leaf: &LeafBlock,
        warp: &PlacedWarp,
        out: &mut Vec<u16>,
    ) -> Result<()> {
        self.clear_inter_plan();
        let (width, height) = leaf.dimensions()?;
        let rect = PlaneRect::new(leaf.frontier.c * 4, leaf.frontier.r * 4, width, height)
            .map_err(rule("warp prediction rect"))?;
        let outside = |_| EncoderSyntaxError::Unsupported("a warp leaf outside the frame");
        let size = self
            .samples
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("warp prediction plane"))?
            .storage_size();
        if rect.x() + width > size.width() || rect.y() + height > size.height() {
            return Err(EncoderSyntaxError::Unsupported(
                "a warp leaf outside the frame",
            ));
        }
        let state = self.inter.as_ref().ok_or(EncoderSyntaxError::Unsupported(
            "inter syntax in an intra frame",
        ))?;
        state
            .tile
            .predict_warp_luma(self.backend, warp, &mut self.samples.workspace)
            .map_err(rule("warp prediction"))?;
        out.clear();
        for row in self
            .samples
            .workspace
            .rect_rows(PlaneId::Y, rect)
            .map_err(outside)?
        {
            out.extend_from_slice(row);
        }
        Ok(())
    }

    /// Sends every symbol `warp` codes at `leaf` to `symbols`.
    fn price_warp(
        &mut self,
        leaf: &LeafBlock,
        warp: EncoderWarpMotion,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if self.leaf_segment_forces_globalmv() {
            return Err(NO_WARP_MODES);
        }
        let motion = EncoderMotion::Warp(warp);
        let mut coded = core::mem::take(&mut self.mode_symbols);
        let tile = &self.inter_ref()?.tile;
        tile.mode_symbols(&leaf.frontier, motion, &mut coded)
            .and_then(|()| tile.warp_tail(&leaf.frontier, warp, &mut coded))
            .map_err(|_| NO_WARP_MODES)?;
        let coding = tile.mvd_coding(motion).map_err(rule("warp difference"))?;
        for &(selector, value) in &coded {
            self.put(symbols, selector, usize::from(value))?;
        }
        self.mode_symbols = coded;
        super::mv::write_mvds(
            (&mut self.cdfs, &mut self.journal),
            coding,
            &motion.coded_mvds(),
            symbols,
        )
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
        let mut coded = core::mem::take(&mut self.mode_symbols);
        let tile = &self.inter_ref()?.tile;
        let checked = tile
            .mode_symbols(&leaf.frontier, EncoderMotion::Warp(motion), &mut coded)
            .and_then(|()| tile.warp_tail(&leaf.frontier, motion, &mut coded));
        self.mode_symbols = coded;
        checked.map(|()| motion).map_err(|_| NO_WARP_MODES)
    }

    /// The warp syntax of `modes` with a zero difference.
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

    /// The decoder's list reference of index `ref_frame`.
    fn list_reference(&self, ref_frame: usize) -> Result<i8> {
        i8::try_from(ref_frame)
            .ok()
            .filter(|_| ref_frame < self.reference_count())
            .ok_or(EncoderSyntaxError::Unsupported("reference index"))
    }
}
