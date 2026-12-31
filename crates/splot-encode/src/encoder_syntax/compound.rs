// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound and skip-mode inter leaves of the encoder facade (§ 5.20.7.6,
//! § 5.20.7.10, § 5.20.7.11): the compound type and weight of each block
//! (§ 5.20.7.16), optical flow and vector refinement (§ 5.20.7.17); local
//! warp stays off.

use splot_recon::InterpolationFilter;

use super::encoder_leaf::{EncoderCompoundMotion, EncoderMotion};
pub use super::encoder_leaf::{JMVD_AMVD_SCALE_MODES, JMVD_SCALE_MODES};
use super::{EncoderSyntaxError, IntraTileSyntax, LeafBlock, MotionVector, Result, rule};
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
        let (Ok(r0), Ok(r1)) = (i8::try_from(refs.0), i8::try_from(refs.1)) else {
            return Err(EncoderSyntaxError::Unsupported("compound reference index"));
        };
        self.inter_ref()?
            .tile
            .joint_base_list((r0, r1))
            .map(usize::from)
            .map_err(rule("joint base list"))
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

    fn compound_tool(&self, leaf: &LeafBlock, tool: impl Fn((bool, bool)) -> bool) -> bool {
        self.inter_allowed(leaf)
            && self
                .inter
                .as_ref()
                .is_some_and(|inter| tool(inter.tile.reads_compound_syntax(&leaf.frontier)))
    }
}
