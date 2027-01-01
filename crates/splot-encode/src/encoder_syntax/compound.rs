// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound and skip-mode inter leaves of the encoder facade (§ 5.20.7.6,
//! § 5.20.7.10, § 5.20.7.11): the compound type and weight of each block
//! (§ 5.20.7.16), optical flow and vector refinement (§ 5.20.7.17); local
//! warp stays off.

use splot_recon::InterpolationFilter;

use super::encoder_leaf::{EncoderCompoundMotion, EncoderMotion};
pub use super::encoder_leaf::{JMVD_AMVD_SCALE_MODES, JMVD_SCALE_MODES};
use super::samples::{InterIntraCosts, InterIntraQuery};
use super::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, MotionVector, Result, WarpModes, rule,
};
use crate::tile_writer::{InterMode, InterModes};
pub use splot_decode::encoder_syntax::{
    CompoundMode, CompoundModes, CompoundType, InterPrediction, MAX_CWP_NUM,
};

/// The compound types a block may code after its refinement (§ 5.20.7.16,
/// § 5.20.7.6); [`CompoundType::Average`] with `cwp = 0` is always codable.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CompoundTypes {
    /// [`CompoundType::DiffWeighted`] (`comp_group_idx` is read).
    pub masked: bool,
    /// [`CompoundType::Wedge`] (`comp_group_idx` is read and
    /// `Wedge_Bits` is not `0`).
    pub wedge: bool,
    /// [`CompoundType::Average`] with any `cwp` below [`MAX_CWP_NUM`]: the
    /// `cwpWeight` of `p0` in sixteenths for each `cwp` (§ 7.13.3.14).
    pub cwp: Option<[i16; MAX_CWP_NUM as usize]>,
}

/// The candidate failure of a prediction whose vectors the decoder cannot derive.
const UNDERIVED: &str = "a prediction whose vectors the decoder cannot derive";

/// Every [`CompoundMode`].
pub const COMPOUND_MODES: [CompoundMode; 6] = [
    CompoundMode::NearNear,
    CompoundMode::NearNew,
    CompoundMode::NewNear,
    CompoundMode::GlobalGlobal,
    CompoundMode::JointNew,
    CompoundMode::NewNew,
];

impl IntraTileSyntax {
    /// Whether `leaf` may code a compound block: an inter leaf of a
    /// `reference_select` frame that `is_comp_ref_allowed`.
    #[must_use]
    pub fn compound_allowed(&self, leaf: &LeafBlock) -> bool {
        self.compound_tool(leaf, |(reference_select, _)| reference_select)
    }

    /// Whether `leaf` may code a skip-mode block: an inter leaf of a
    /// `skip_mode_present` frame that `is_comp_ref_allowed`.
    #[must_use]
    pub fn skip_mode_allowed(&self, leaf: &LeafBlock) -> bool {
        if !self.compound_tool(leaf, |(_, skip_mode_present)| skip_mode_present) {
            return false;
        }
        if let Some(inter) = &self.inter
            && let Some(bru) = inter.tile.bru_ref()
            && inter
                .tile
                .skip_mode_pair(&leaf.frontier)
                .is_ok_and(|(r0, r1)| r0 == bru || r1 == bru)
        {
            return false;
        }
        true
    }

    /// The `(ref0, ref1)` reference list indices derived for skip mode at `leaf`.
    #[must_use]
    pub(crate) fn skip_mode_refs(&self, leaf: &LeafBlock) -> Option<(usize, usize)> {
        let (r0, r1) = self
            .inter
            .as_ref()?
            .tile
            .skip_mode_pair(&leaf.frontier)
            .ok()?;
        Some((usize::try_from(r0).ok()?, usize::try_from(r1).ok()?))
    }

    /// The reference pairs a compound block can code (§ 5.20.7.11).
    #[must_use]
    pub fn compound_pairs(&self) -> Vec<(usize, usize)> {
        self.inter.as_ref().map_or_else(Vec::new, |inter| {
            inter
                .tile
                .compound_pairs()
                .iter()
                .map(|&(first, second)| (first as usize, second as usize))
                .collect()
        })
    }

    /// The motion vectors the decoder derives for `prediction` at `leaf`;
    /// the second is zero for a single-reference block.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a prediction `leaf`
    /// cannot code, including one whose vectors the decoder cannot derive.
    pub fn inter_mvs(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
    ) -> Result<[MotionVector; 2]> {
        self.inter_mvs_with_prec(leaf, prediction, None)
    }

    pub(crate) fn inter_mvs_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<[MotionVector; 2]> {
        let motion = self.motion_with_prec(leaf, prediction, compound_precision)?;
        let tile = &mut self.inter_state()?.tile;
        tile.motion_vectors(&leaf.frontier, motion)
            .map_err(|_| EncoderSyntaxError::Unsupported(UNDERIVED))
    }

    /// Luma prediction SATD of `prediction` at `leaf` with optional compound block precision.
    pub(crate) fn luma_prediction_satd_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<u64> {
        let motion = self.allowed_motion_with_prec(leaf, prediction, compound_precision)?;
        let tile = &mut self.inter_state()?.tile;
        let key = tile
            .score_key(&leaf.frontier, motion)
            .map_err(rule("inter prediction"))?;
        let kept = key.as_ref().and_then(|key| tile.score(key));
        if let Some(satd) = kept
            && !cfg!(debug_assertions)
        {
            return Ok(satd);
        }
        let blocks = self.predict_luma(leaf, motion)?;
        let satd = self.samples.blocks_satd(&blocks)?;
        debug_assert_eq!(kept.unwrap_or(satd), satd, "{motion:?}");
        if let Some(key) = key {
            self.inter_state()?.tile.keep_score(key, satd);
        }
        Ok(satd)
    }

    /// Plans the inter leaf `leaf` under `prediction` with optional compound block precision.
    pub(crate) fn plan_inter_leaf_into_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        partition: super::TxPartition,
        compound_precision: Option<u8>,
        blocks: &mut Vec<super::TransformBlock>,
    ) -> Result<()> {
        let split = self.partitioned_tx_size(leaf, partition)?;
        let motion = self.allowed_motion_with_prec(leaf, prediction, compound_precision)?;
        self.plan_motion_leaf(leaf, (motion, None), (partition, split), blocks)
    }

    /// Prices mode and difference syntax of `prediction` with optional compound block precision.
    pub(crate) fn price_inter_modes_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
        symbols: &mut crate::rd::coeff_rate::RateSink,
    ) -> Result<()> {
        let motion = self.motion_with_prec(leaf, prediction, compound_precision)?;
        self.price_motion(leaf, motion, symbols)
    }

    /// Every `NEAR_NEARMV` DRL index pair of reference pair `refs` that
    /// `leaf` can code, in DRL order of the first list, then the second,
    /// with the vectors that [`Self::inter_mvs`] derives for it. With equal
    /// references the second index is larger than the first, or the last one.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] in an intra frame.
    pub fn near_near_mvs(
        &mut self,
        leaf: &LeafBlock,
        refs: (usize, usize),
    ) -> Result<Vec<([usize; 2], [MotionVector; 2])>> {
        let drls = self.drl_count();
        let least = |first: usize| {
            if refs.0 == refs.1 {
                (first + 1).min(drls.saturating_sub(1))
            } else {
                0
            }
        };
        let checked = CompoundModes {
            refs,
            mode: CompoundMode::NearNear,
            drl: [0, least(0)],
            mvs: [MotionVector::default(); 2],
            jmvd_scale_mode: 0,
            amvd: false,
            filter: InterpolationFilter::EightTap,
            optflow: false,
            refinemv: false,
            local_warp: false,
            blend: CompoundType::default(),
        };
        let mut coded = Vec::with_capacity(drls * drls);
        let Ok(motion) = self.compound_choice(leaf, &checked) else {
            return Ok(coded);
        };
        let tile = &mut self.inter_state()?.tile;
        let mut near = Vec::with_capacity(drls);
        for index in 0..drls {
            let motion = EncoderMotion::Compound(EncoderCompoundMotion {
                independent_idx: Some([index; 2]),
                ..motion
            });
            let Ok(mvs) = tile.motion_vectors(&leaf.frontier, motion) else {
                return Ok(coded);
            };
            near.push(mvs);
        }
        for (first, [mv, _]) in near.iter().enumerate() {
            for (second, [_, other]) in near.iter().enumerate().skip(least(first)) {
                coded.push(([first, second], [*mv, *other]));
            }
        }
        Ok(coded)
    }

    /// The base vector of each list of `modes` that codes a difference at
    /// `leaf`: its vector is this plus a multiple of [`Self::mv_step`] per
    /// component. `JOINT_NEWMV` codes the difference of one list only.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for modes `leaf` cannot
    /// code, including modes whose vectors the decoder cannot derive.
    pub fn compound_bases(
        &mut self,
        leaf: &LeafBlock,
        modes: &CompoundModes,
    ) -> Result<[Option<MotionVector>; 2]> {
        self.compound_bases_with_prec(leaf, modes, None)
    }

    /// [`Self::compound_bases`] with an explicit compound block `precision`.
    pub(crate) fn compound_bases_with_prec(
        &mut self,
        leaf: &LeafBlock,
        modes: &CompoundModes,
        precision: Option<u8>,
    ) -> Result<[Option<MotionVector>; 2]> {
        let motion = self.compound_choice_with_prec(leaf, modes, precision)?;
        let tile = &mut self.inter_state()?.tile;
        let underived = |_| EncoderSyntaxError::Unsupported(UNDERIVED);
        let lists = tile.coded_lists(&motion).map_err(underived)?;
        let base = tile
            .motion_vectors(&leaf.frontier, EncoderMotion::Compound(motion))
            .map_err(underived)?;
        Ok([0, 1].map(|list| lists[list].then(|| base[list])))
    }

    /// The explicit block precisions a compound `NEWMV` at `leaf` can code,
    /// finest first; empty when compound or `enable_flex_mvres` is inactive.
    pub(crate) fn compound_newmv_precisions(&self, leaf: &LeafBlock) -> Result<Vec<u8>> {
        if !self.compound_allowed(leaf) {
            return Ok(Vec::new());
        }
        self.newmv_precisions(leaf)
    }

    /// Difference step in `1/8` samples for an optional block `precision`.
    #[must_use]
    pub(crate) fn compound_step(&self, precision: Option<u8>) -> i32 {
        1 << super::MV_PRECISION_EIGHTH_PEL
            .saturating_sub(precision.unwrap_or_else(|| self.mv_precision()))
    }

    /// The § 7.12.2.4 `base_list` (`0` or `1`) of `JOINT_NEWMV` for `refs`.
    pub(crate) fn compound_joint_base_list(&self, refs: (usize, usize)) -> Result<usize> {
        let (base_list, ..) = self.compound_joint_projection(refs)?;
        Ok(base_list)
    }

    /// `(base_list, first_dist, second_dist)` for § 5.20.7.13 `JOINT_NEWMV`
    /// motion vector projection over `refs`.
    pub(crate) fn compound_joint_projection(
        &self,
        refs: (usize, usize),
    ) -> Result<(usize, i8, i8)> {
        let (Ok(r0), Ok(r1)) = (i8::try_from(refs.0), i8::try_from(refs.1)) else {
            return Err(EncoderSyntaxError::Unsupported("compound reference index"));
        };
        self.inter_ref()?
            .tile
            .joint_projection_hints((r0, r1), &self.samples.reference_metadata().header_state)
            .map_err(rule("joint projection"))
    }

    pub(super) fn motion_with_prec(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Result<EncoderMotion> {
        Ok(match prediction {
            InterPrediction::Single(modes) => {
                EncoderMotion::Single(self.single_motion(leaf, modes)?)
            }
            InterPrediction::Compound(modes) => {
                let mut motion =
                    self.compound_choice_with_prec(leaf, &modes, compound_precision)?;
                if motion.y_mode.has_newmv() {
                    let step = self.compound_step(motion.precision);
                    let tile = &mut self.inter_state()?.tile;
                    motion.mvd = tile
                        .compound_mvd(&leaf.frontier, motion, modes.mvs)
                        .map_err(rule("motion vector"))?;
                    let amvd = |d: i32| d == 0 || super::AMVD_STEPS.contains(&d.abs());
                    let off_lattice = |d: &MotionVector| {
                        if motion.use_amvd {
                            !amvd(d.row) || !amvd(d.col)
                        } else {
                            d.row % step != 0 || d.col % step != 0
                        }
                    };
                    if motion.mvd.iter().any(off_lattice) {
                        return Err(EncoderSyntaxError::Unsupported(
                            "a NEWMV vector off the precision lattice",
                        ));
                    }
                }
                EncoderMotion::Compound(motion)
            }
            InterPrediction::Warp(modes) => EncoderMotion::Warp(self.warp_motion(leaf, modes)?),
            InterPrediction::SkipMode { drl } => {
                if !self.skip_mode_allowed(leaf) || drl >= self.drl_count() {
                    return Err(EncoderSyntaxError::Unsupported("a skip-mode block here"));
                }
                let tile = &self.inter_ref()?.tile;
                EncoderMotion::Compound(EncoderCompoundMotion {
                    ref_frames: tile
                        .skip_mode_pair(&leaf.frontier)
                        .map_err(rule("skip-mode references"))?,
                    y_mode: CompoundMode::NearNear,
                    skip_mode: true,
                    ref_mv_idx: drl,
                    independent_idx: None,
                    mvd: [MotionVector::default(); 2],
                    jmvd_scale_mode: 0,
                    use_amvd: false,
                    precision: None,
                    interp: InterpolationFilter::EightTapSharp,
                    use_optflow: false,
                    local_warp: false,
                    use_refinemv: false,
                    blend: CompoundType::default(),
                })
            }
        })
    }

    /// The compound syntax of `modes` at `leaf` with zero differences,
    /// checked against the decoder's reads.
    fn compound_choice(
        &mut self,
        leaf: &LeafBlock,
        modes: &CompoundModes,
    ) -> Result<EncoderCompoundMotion> {
        self.compound_choice_with_prec(leaf, modes, None)
    }

    fn compound_choice_with_prec(
        &mut self,
        leaf: &LeafBlock,
        modes: &CompoundModes,
        precision: Option<u8>,
    ) -> Result<EncoderCompoundMotion> {
        let pair = (modes.refs.0, modes.refs.1);
        let coded = i8::try_from(pair.0).and_then(|first| Ok((first, i8::try_from(pair.1)?)));
        let codes = |pair| {
            self.inter
                .as_ref()
                .is_some_and(|inter| inter.tile.codes_pair(pair))
        };
        if !self.compound_allowed(leaf) || !coded.is_ok_and(codes) {
            return Err(EncoderSyntaxError::Unsupported("a compound block here"));
        }
        let y_mode = modes.mode;
        let second_drl = !modes.optflow && y_mode.has_second_drl();
        let motion = EncoderCompoundMotion {
            ref_frames: (pair.0 as i8, pair.1 as i8),
            y_mode,
            skip_mode: false,
            ref_mv_idx: if second_drl || !y_mode.reads_drl_idx() {
                0
            } else {
                modes.drl[0]
            },
            independent_idx: second_drl.then_some(modes.drl),
            mvd: [MotionVector::default(); 2],
            jmvd_scale_mode: if y_mode == CompoundMode::JointNew {
                modes.jmvd_scale_mode
            } else {
                0
            },
            use_amvd: modes.amvd && y_mode.has_newmv(),
            precision: precision.filter(|_| y_mode.has_newmv() && !modes.amvd),
            interp: modes.filter,
            use_optflow: modes.optflow,
            local_warp: modes.local_warp,
            use_refinemv: modes.refinemv,
            blend: modes.blend,
        };
        let tile = &self.inter_ref()?.tile;
        let coded = tile
            .mode_symbols(&leaf.frontier, EncoderMotion::Compound(motion))
            .map_err(|_| {
                EncoderSyntaxError::Unsupported("compound modes this block cannot code")
            })?;
        tile.keep_symbols(coded);
        Ok(motion)
    }

    /// Whether the compound block `modes` at `leaf` reads `use_optflow`,
    /// whether it reads `use_refinemv` with the `use_optflow` of `modes`, and
    /// whether the decoder refines it with optical flow (§ 5.20.7.6,
    /// § 5.20.7.17).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn compound_refinements(
        &mut self,
        leaf: &LeafBlock,
        modes: CompoundModes,
    ) -> Result<(bool, bool, bool)> {
        let (reads_optflow, reads_rmv, use_optflow, _) =
            self.compound_refinement_detail(leaf, modes)?;
        Ok((reads_optflow, reads_rmv, use_optflow))
    }

    /// Bilinear `SAD(p0, p1)` and § 7.13.3.8 non-zero OPFL delta check for
    /// `leaf` using the tile's order-hint distances and reusable scratch.
    pub(crate) fn opfl_bilinear_active(
        &mut self,
        leaf: &LeafBlock,
        refs: (usize, usize),
        mvs: [MotionVector; 2],
        min_sad_quarter: bool,
    ) -> crate::tile_writer::Result<bool> {
        let (w, h) = leaf.dimensions()?;
        let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
        let inter = self.inter.as_ref().ok_or(super::inter::INTRA_FRAME)?;
        let (cur_oh, h0, h1) = (
            inter.tile.current_order_hint,
            inter.tile.order_hints.get(refs.0).copied().flatten(),
            inter.tile.order_hints.get(refs.1).copied().flatten(),
        );
        let (Some(h0), Some(h1)) = (h0, h1) else {
            return Ok(false);
        };
        if h0 == splot_core::headers::frame::RESTRICTED_ORDER_HINT
            || h1 == splot_core::headers::frame::RESTRICTED_ORDER_HINT
        {
            return Ok(false);
        }
        let (Ok(cur), Ok(o0), Ok(o1)) =
            (i32::try_from(cur_oh), i32::try_from(h0), i32::try_from(h1))
        else {
            return Ok(false);
        };
        let (d0, d1) = (
            splot_core::headers::frame::get_relative_dist(cur, o0),
            splot_core::headers::frame::get_relative_dist(cur, o1),
        );
        if (d0 <= 0) == (d1 <= 0) {
            return Ok(false);
        }
        self.samples.bilinear_opfl_active(
            inter.tile.lists(),
            rect,
            refs,
            mvs,
            [d0, d1],
            min_sad_quarter,
        )
    }

    /// Detailed refinement flags `(reads_optflow, reads_refinemv, use_optflow,
    /// use_refinemv)` including inferred `use_refinemv` (§ 5.20.7.17).
    pub(crate) fn compound_refinement_detail(
        &mut self,
        leaf: &LeafBlock,
        modes: CompoundModes,
    ) -> Result<(bool, bool, bool, bool)> {
        let plain = CompoundModes {
            optflow: false,
            refinemv: false,
            blend: CompoundType::default(),
            ..modes
        };
        let motion = EncoderCompoundMotion {
            use_optflow: modes.optflow,
            ..self.compound_choice(leaf, &plain)?
        };
        let refinement = self
            .inter_ref()?
            .tile
            .compound_refinement(&leaf.frontier, motion)
            .map_err(|_| EncoderSyntaxError::Unsupported("use_optflow on this block"))?;
        Ok((
            refinement.reads_optflow,
            refinement.refinemv_selector.is_some(),
            refinement.use_optflow,
            refinement.use_refinemv(),
        ))
    }

    /// The compound types the block `modes` at `leaf` may code with its
    /// `use_optflow` and `use_refinemv`; its own type is ignored.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub fn compound_types(
        &mut self,
        leaf: &LeafBlock,
        modes: CompoundModes,
    ) -> Result<CompoundTypes> {
        let motion = self.compound_choice(
            leaf,
            &CompoundModes {
                blend: CompoundType::default(),
                ..modes
            },
        )?;
        let reads = self
            .inter_ref()?
            .tile
            .compound_refinement(&leaf.frontier, motion)
            .map_err(rule("compound type"))?
            .type_reads;
        let masked = reads.group_idx_ctx.is_some();
        Ok(CompoundTypes {
            masked,
            wedge: masked && reads.wedge,
            cwp: reads.cwp_weights(),
        })
    }

    /// Whether `enable_imp_msk_bld` is enabled for the frame.
    #[must_use]
    pub fn implicit_mask_enabled(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| inter.tile.implicit_mask())
    }

    /// Tile storage luma dimensions `(width, height)` in samples.
    #[must_use]
    pub(crate) fn storage_luma_size(&self) -> (usize, usize) {
        let size = self.samples.info().storage_luma_size();
        (size.width(), size.height())
    }

    /// Cached Q8 symbol bit costs of all blend candidates of `modes` at `leaf`
    /// without mutating CDFs or allocating.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for modes `leaf` cannot code.
    pub(crate) fn compound_blend_costs(
        &mut self,
        leaf: &LeafBlock,
        modes: CompoundModes,
    ) -> Result<super::encoder_leaf::CompoundBlendBits> {
        let motion = self.compound_choice(
            leaf,
            &CompoundModes {
                blend: CompoundType::default(),
                ..modes
            },
        )?;
        let refinement = self
            .inter_ref()?
            .tile
            .compound_refinement(&leaf.frontier, motion)
            .map_err(rule("compound type"))?;
        let reads = refinement.type_reads;
        let optflow_ctx = refinement.reads_optflow.then(|| {
            splot_decode::codec_shared::prediction::inter::block::compound_path::use_optflow_ctx(
                motion.y_mode,
            )
        });
        let inter = self
            .inter
            .as_ref()
            .ok_or(EncoderSyntaxError::Unsupported("not an inter frame"))?;
        let bits = inter
            .tile
            .compound_blend_bits(&mut self.cdfs, reads, optflow_ctx)
            .map_err(rule("compound blend bits"))?;
        #[cfg(test)]
        debug_assert_eq!(
            bits.average as u64,
            inter
                .tile
                .compound_type_bits(&mut self.cdfs, motion, reads)
                .map_err(rule("compound type bits"))?
                .0
        );
        Ok(bits)
    }

    /// Tile border availability `(avail_up, avail_left)` for `interintra`
    /// (§ 7.13.3.30).
    #[must_use]
    pub fn interintra_availability(&self, leaf: &LeafBlock) -> (bool, bool) {
        let (tile_rows, tile_cols) = self.tile_ranges();
        (
            leaf.frontier.r > tile_rows.start,
            leaf.frontier.c > tile_cols.start,
        )
    }

    /// Whether a `WARPMV` candidate at `leaf` reads `warp_inter_intra`, and
    /// whether it reads `wedge_interintra` (§ 5.20.7.15).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] outside an inter frame.
    pub fn warp_interintra_reads(&self, leaf: &LeafBlock) -> Result<(bool, bool)> {
        let _ = self.inter_ref()?;
        Ok(super::encoder_leaf::EncoderInterTile::warp_interintra_reads(&leaf.frontier))
    }

    /// Closed-form `interintra` smooth and wedge winners for a single-ref
    /// [`InterModes`] or a [`WarpModes`], strictly beating plain inter (or
    /// unconstrained when `forced`).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when the block cannot code `interintra`
    /// or lacks its references or source.
    pub(crate) fn interintra_costs(
        &mut self,
        leaf: &LeafBlock,
        prediction: InterPrediction,
        lambda: crate::rd::Lambda,
        search_wedge: bool,
        forced: bool,
    ) -> crate::tile_writer::Result<InterIntraCosts> {
        let (w, h) = leaf.dimensions()?;
        let rect = (leaf.col4() * 4, leaf.row4() * 4, w, h);
        let (avail_up, avail_left) = self.interintra_availability(leaf);
        let sb_mask = self.sb_size4.saturating_sub(1);
        let (col4, row4) = (leaf.col4() & sb_mask, leaf.row4() & sb_mask);
        let (w4, h4) = ((w / 4).max(1), (h / 4).max(1));
        let has_above_right = self
            .recon
            .block_decoded
            .count_top_right_avail(0, col4, row4, w4)
            > 0;
        let has_below_left = self
            .recon
            .block_decoded
            .count_bottom_left_avail(0, col4, row4, h4)
            > 0;
        let enable_ibp = self.tools.enable_ibp;
        match prediction {
            InterPrediction::Single(modes) => {
                let clean = InterModes {
                    interintra: None,
                    bawp: None,
                    ..modes
                };
                let [mv, _] = self.inter_mvs(leaf, InterPrediction::Single(clean))?;
                let sign_penalty = if clean.mode == InterMode::New
                    && !clean.amvd
                    && let Some((_, mut ctx)) = self.mv_rate()
                {
                    let pred = self.single_mvs(leaf, clean.ref_frame)?;
                    let base = pred.near.get(clean.drl).copied().unwrap_or_default();
                    let nnz = usize::from(mv.row != base.row) + usize::from(mv.col != base.col);
                    ctx.motion_simple = true;
                    let prec = clean.precision.unwrap_or(ctx.frame_precision);
                    super::mv_rate::MvRateLut::sign_derive_discount_q8(ctx, prec, 1, nnz)
                } else {
                    0
                };
                let (bits, reads_wedge, lists) = {
                    let inter = self
                        .inter
                        .as_ref()
                        .ok_or(EncoderSyntaxError::Unsupported("not an inter frame"))?;
                    let (bits, reads_wedge) = inter
                        .tile
                        .interintra_blend_bits(&mut self.cdfs, &leaf.frontier, false, search_wedge)
                        .map_err(rule("interintra bits"))?
                        .ok_or(EncoderSyntaxError::Unsupported("interintra not read"))?;
                    (bits, reads_wedge, inter.tile.lists())
                };
                let query = InterIntraQuery {
                    rect,
                    avail_up,
                    avail_left,
                    has_above_right,
                    has_below_left,
                    enable_ibp,
                    search_wedge,
                    reads_wedge,
                    sign_penalty,
                    lambda,
                    bits,
                };
                self.samples.single_interintra_costs(
                    lists,
                    (clean.ref_frame, mv, clean.filter),
                    &query,
                    forced,
                )
            }
            InterPrediction::Warp(warp) => {
                let clean = WarpModes {
                    interintra: None,
                    ..warp
                };
                let (bits, reads_wedge) = {
                    let inter = self
                        .inter
                        .as_ref()
                        .ok_or(EncoderSyntaxError::Unsupported("not an inter frame"))?;
                    inter
                        .tile
                        .interintra_blend_bits(&mut self.cdfs, &leaf.frontier, true, search_wedge)
                        .map_err(rule("warp interintra bits"))?
                        .ok_or(EncoderSyntaxError::Unsupported("warp interintra not read"))?
                };
                let query = InterIntraQuery {
                    rect,
                    avail_up,
                    avail_left,
                    has_above_right,
                    has_below_left,
                    enable_ibp,
                    search_wedge,
                    reads_wedge,
                    sign_penalty: 0,
                    lambda,
                    bits,
                };
                let warp_motion = self.warp_motion(leaf, clean)?;
                {
                    let inter = self
                        .inter
                        .as_mut()
                        .ok_or(EncoderSyntaxError::Unsupported("not an inter frame"))?;
                    inter
                        .tile
                        .predict(
                            &leaf.frontier,
                            EncoderMotion::Warp(warp_motion),
                            &mut self.samples,
                            (&self.recon.block_decoded, false),
                        )
                        .map_err(rule("warp interintra predict"))?;
                }
                self.samples.warp_interintra_from_workspace(&query, forced)
            }
            _ => Err(EncoderSyntaxError::Unsupported("interintra only for single or warp").into()),
        }
    }

    fn compound_tool(&self, leaf: &LeafBlock, tool: impl Fn((bool, bool)) -> bool) -> bool {
        self.inter_allowed(leaf)
            && self
                .inter
                .as_ref()
                .is_some_and(|inter| tool(inter.tile.reads_compound_syntax(&leaf.frontier)))
    }
}
