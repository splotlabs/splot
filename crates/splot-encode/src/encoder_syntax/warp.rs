// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warp leaves of the encoder facade: `WARPMV` and `WARP_NEWMV` with the
//! `LOCALWARP`, `EXTENDWARP` and `DELTAWARP` models (§ 5.20.7.11,
//! § 5.20.7.14, § 5.20.7.7). The decoder's § 7.12 warp stack and § 7.13.3
//! derivations build every model; the encoder only names the choice.

use splot_recon::{PlaneId, PlaneRect};

use super::encoder_leaf::{EncoderMotion, EncoderWarpMotion, EncoderWarpSource};
use super::{EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, rule};
pub use splot_decode::encoder_syntax::{MotionVector, WarpModel, WarpModes};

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
        let motion = EncoderMotion::Warp(EncoderWarpMotion {
            mvd: Some(MotionVector::default()),
            ..self.warp_choice(leaf, modes)?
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

    /// Writes into `out` the decoder's row-major luma prediction of `modes`
    /// at `leaf`, for a warp search. The prediction overwrites the leaf's
    /// luma samples and drops the planned leaf.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code or a leaf
    /// that leaves the frame storage.
    pub fn warp_prediction(
        &mut self,
        leaf: &LeafBlock,
        modes: WarpModes,
        out: &mut Vec<u16>,
    ) -> Result<()> {
        let motion = self.warp_motion(leaf, modes)?;
        self.clear_inter_plan();
        let (width, height) = leaf.dimensions()?;
        let rect = PlaneRect::new(leaf.frontier.c * 4, leaf.frontier.r * 4, width, height)
            .map_err(rule("warp prediction rect"))?;
        let outside = |_| EncoderSyntaxError::Unsupported("a warp leaf outside the frame");
        let size = self
            .recon
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("warp prediction plane"))?
            .storage_size();
        if rect.x() + width > size.width() || rect.y() + height > size.height() {
            return Err(EncoderSyntaxError::Unsupported(
                "a warp leaf outside the frame",
            ));
        }
        let state = self.inter.as_mut().ok_or(EncoderSyntaxError::Unsupported(
            "inter syntax in an intra frame",
        ))?;
        state
            .tile
            .predict_warp_luma(
                self.backend,
                &leaf.frontier,
                motion,
                &mut self.recon.workspace,
            )
            .map_err(rule("warp prediction"))?;
        out.clear();
        for row in self
            .recon
            .workspace
            .rect_rows(PlaneId::Y, rect)
            .map_err(outside)?
        {
            out.extend_from_slice(row);
        }
        Ok(())
    }

    /// The decoder's warp syntax of `modes` at `leaf`, its symbols checked.
    pub(super) fn warp_motion(
        &mut self,
        leaf: &LeafBlock,
        modes: WarpModes,
    ) -> Result<EncoderWarpMotion> {
        let mut motion = self.warp_choice(leaf, modes)?;
        if let Some(target) = modes.mv {
            let base = self.warp_base(leaf, modes)?;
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
    fn warp_choice(&self, leaf: &LeafBlock, modes: WarpModes) -> Result<EncoderWarpMotion> {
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
        let motion = EncoderWarpMotion {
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
        };
        let tile = &self.inter_ref()?.tile;
        let checked = tile
            .mode_symbols(&leaf.frontier, EncoderMotion::Warp(motion), &mut Vec::new())
            .and_then(|()| tile.warp_tail_symbols(&leaf.frontier, motion));
        checked
            .map_err(|_| EncoderSyntaxError::Unsupported("warp modes this block cannot code"))?;
        Ok(motion)
    }

    /// The decoder's list reference of index `ref_frame`.
    fn list_reference(&self, ref_frame: usize) -> Result<i8> {
        i8::try_from(ref_frame)
            .ok()
            .filter(|_| ref_frame < self.reference_count())
            .ok_or(EncoderSyntaxError::Unsupported("reference index"))
    }
}
