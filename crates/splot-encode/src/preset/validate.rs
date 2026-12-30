// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::table::ranges;
use super::{Levels, PresetError, PresetIntegerRange, PresetParams};
use splot_recon::BitDepth;

/// The trellis multiplier without [`PresetParams::tcq_own_step`] in percent of the RDOQ one.
pub(crate) const TCQ_LAMBDA_PERCENT: u64 = 80;
/// The largest `delta_q` of a frame, an `su(7)` (§ 5.18.6.3).
const MAX_FRAME_DELTA_Q: i8 = 63;

impl PresetParams {
    /// Whether a lossless encode refuses the override `name=value`: a
    /// non-zero `segmentation`, `quant_matrices` or plane quantizer delta,
    /// which has no lossless meaning.
    pub(crate) fn lossless_refuses(name: &str, value: &str) -> bool {
        matches!(
            name,
            "segmentation" | "quant_matrices" | "y_dc_delta_q" | "u_delta_q" | "v_delta_q"
        ) && value != "0"
    }

    /// Switches off every search that a lossless frame forbids (§ 5.18.2
    /// `CodedLossless`: TCQ, parity hiding, delta-q, the loop filters) or that
    /// changes the coded samples (RDOQ, the temporal filter, TIP output), and
    /// the tools whose lossless forms are a later search (IST, CCTX, DDT,
    /// inter-frame IntraBC) or need a lossless field (FSC, IDTX, transform
    /// types, palette, IntraBC).
    #[cfg(test)]
    pub(crate) fn set_lossless(&mut self) {
        self.set_lossless_with(|_| {});
    }

    /// Reports each field the lossless policy sets, including fields that already match.
    pub(crate) fn set_lossless_with(&mut self, mut forced: impl FnMut(&'static str)) {
        macro_rules! force {
            ($($field:ident = $value:expr;)*) => {
                $(self.$field = $value; forced(stringify!($field));)*
            };
        }
        force! {
            rdoq = false;
            rdoq_every_type = false;
            parity_hiding = false;
            tcq = Levels::all(false);
            tcq_search_trellis = false;
            tcq_type_trellis = false;
            tx_type_depth = Levels::all(u8::from(self.lossless_inter_tx > 0));
            tx_partition_search = Levels::all(false);
            inter_tx_split = 0;
            tpl_delta_q = 0;
            tpl_pyramid = false;
            xpsnr_aq = 0;
            segmentation = 0;
            quant_matrices = 0;
            tf_frames = Levels::all(0);
            tf_strength = Levels::all(0);
            tip_output = 0;
            intra_ist_trials = 0;
            intra_ist_mode_trials = 0;
            inter_ist_trials = 0;
            inter_ddt = false;
            cctx = false;
            fsc = self.lossless_fsc == 2;
            idtx_intra = self.lossless_fsc > 0;
            palette = self.lossless_palette;
            intrabc = self.lossless_intrabc;
            intrabc_inter = false;
            y_dc_delta_q = 0;
            u_delta_q = 0;
            v_delta_q = 0;
            auto_tiles = false;
        }
        if self.lossless_inter_tx > 0 {
            force! { tx_type_model_keep = Levels::all(0); }
        }
    }

    /// Whether frames with TCQ code their own quantizer step. It needs TCQ in
    /// every frame: with TCQ in the reference frames only, the larger step
    /// lowers the luma quality that all other frames predict from.
    pub(crate) fn tcq_own_step(&self) -> bool {
        self.tcq.values().iter().all(|&on| on)
    }

    /// The steps that a frame with TCQ adds to `base_q_idx` at the same lambda:
    /// TCQ has a lower distortion than a scalar quantizer of the same step.
    pub(crate) fn tcq_qindex_offset(&self, bit_depth: BitDepth) -> u16 {
        match bit_depth {
            _ if !self.tcq_own_step() => 0,
            BitDepth::Eight => 2,
            BitDepth::Ten => 4,
        }
    }

    /// The steps of the TCQ `offset` of a frame that chroma takes. TCQ codes luma
    /// only, so no lower distortion pays for a larger chroma step, and chroma takes
    /// half of it. The rows that favor chroma with `chroma_lambda_pct` keep 2 steps:
    /// with less, luma loses more there than chroma gains.
    fn tcq_chroma_steps(&self, offset: u16) -> u16 {
        if self.chroma_lambda_pct < 80 {
            offset.min(2)
        } else {
            offset / 2
        }
    }

    /// The chroma delta of all frames, which takes the steps of
    /// [`Self::tcq_qindex_offset`] back that chroma does not take.
    pub(crate) fn base_uv_delta_q(&self, bit_depth: BitDepth) -> i8 {
        let offset = self.tcq_qindex_offset(bit_depth);
        -((offset - self.tcq_chroma_steps(offset)) as i8)
    }

    /// The plane quantizer deltas of a frame that adds `tcq_offset` to `base_q_idx`,
    /// of which chroma takes [`Self::tcq_chroma_steps`].
    pub(crate) fn frame_delta_q(&self, bit_depth: BitDepth, tcq_offset: u16) -> [i8; 3] {
        let [y, u, v] = self.plane_delta_q();
        let back = tcq_offset - self.tcq_chroma_steps(tcq_offset);
        let uv = self.base_uv_delta_q(bit_depth) + back as i8;
        let [u, v] = [u, v].map(|delta| (delta - uv).min(MAX_FRAME_DELTA_Q));
        [y, u, v]
    }

    /// `[y_dc_delta_q, u_delta_q, v_delta_q]`, the plane quantizer deltas of the row.
    pub(crate) const fn plane_delta_q(&self) -> [i8; 3] {
        [self.y_dc_delta_q, self.u_delta_q, self.v_delta_q]
    }

    pub(crate) fn ref_slots(&self) -> u8 {
        match self.num_ref_frames {
            0 => 8,
            slots => slots,
        }
    }

    /// Capacity for every tail and switch position. Each bisection holds a
    /// hidden frame in addition to the newest shown frame and any RAS key.
    /// The three columns cover temporal layers 1, 2 and 3 in both output
    /// modes. Higher layers cannot replace lower ones, so size 13 can need
    /// more slots than 14. Restricted switches add a layer-0 plan under
    /// repacking. See `accepted_slot_counts_cover_short_and_full_plans`.
    pub(crate) fn required_slots(&self, size: u8) -> u8 {
        let pinned = u8::from(self.switch_type == 1);
        if self.max_tlayer_id == 0 || size == 1 {
            return 1 + size.ilog2() as u8 + pinned;
        }

        let slots = match size {
            2..=3 => [3, 3, 3],
            4..=6 => [5, 4, 4],
            7..=12 => [6, 7, 8],
            13 => [6, 8, 13],
            14..=26 => [7, 8, 11],
            27 => [7, 9, 11],
            _ => [8, 9, 11],
        }[usize::from(self.max_tlayer_id - 1)];
        if self.switch_type != 2 || self.implicit_output {
            return slots + pinned;
        }
        slots
            + match (self.max_tlayer_id, size) {
                (3, 13) => 3,
                (3, 7..) => 2,
                (2, 7..) if self.sef_repeat => 2,
                _ => 1,
            }
    }

    /// Checks the ranges the encoder supports, per field and across fields;
    /// every [`super::PRESETS`] row passes, a row with overrides may not.
    ///
    /// # Errors
    /// Returns [`PresetError::OutOfRange`] for the first field outside its range.
    pub fn validate(&self) -> core::result::Result<(), PresetError> {
        let check = |field, value: u8, range: PresetIntegerRange, bound: &str| {
            let PresetIntegerRange { min, max } = range;
            if (min..=max).contains(&i32::from(value)) {
                Ok(())
            } else {
                Err(PresetError::OutOfRange {
                    field,
                    value: value.into(),
                    allowed: format!("{min}..={max}{bound}"),
                })
            }
        };
        macro_rules! check {
            ($field:ident) => {
                check(stringify!($field), self.$field, ranges::$field, "")
            };
        }
        check!(max_block_log2)?;
        if self.intrabc_morph && !self.bawp {
            return Err(PresetError::OutOfRange {
                field: "intrabc_morph",
                value: 1,
                allowed: "0 without bawp (morph_pred needs enable_bawp)".to_owned(),
            });
        }
        if self.intrabc_inter && !self.intrabc_local {
            return Err(PresetError::OutOfRange {
                field: "intrabc_inter",
                value: 1,
                allowed: "0 without intrabc_local (inter frames code only the local area)"
                    .to_owned(),
            });
        }
        if i32::from(self.sb256_min_height) < ranges::sb256_min_height.min {
            return Err(PresetError::OutOfRange {
                field: "sb256_min_height",
                value: self.sb256_min_height,
                allowed: format!(
                    "{}..={}",
                    ranges::sb256_min_height.min,
                    ranges::sb256_min_height.max
                ),
            });
        }
        for &min in self.min_block_log2.values() {
            check(
                "min_block_log2",
                min,
                PresetIntegerRange::new(ranges::min_block_log2.min, self.max_block_log2.into()),
                " (max_block_log2)",
            )?;
        }
        for &modes in self.intra_modes.values() {
            check("intra_modes", modes, ranges::intra_modes, "")?;
        }
        for &budget in self.mds0_budgets.values().as_flattened() {
            check("mds0_budgets", budget, ranges::mds0_budgets, " per class")?;
        }
        for &level in self.skip_early_breakout.values() {
            check(
                "skip_early_breakout",
                level,
                ranges::skip_early_breakout,
                "",
            )?;
        }
        for &level in self.fast_md.values() {
            check("fast_md", level, ranges::fast_md, "")?;
        }
        check!(subpel_depth)?;
        for &level in self.fast_me.values() {
            check("fast_me", level, ranges::fast_me, "")?;
        }
        check!(loop_filter_search)?;
        for &level in self.fast_filter_search.values() {
            check("fast_filter_search", level, ranges::fast_filter_search, "")?;
        }
        check!(mini_gop_size)?;
        check(
            "bitrate_mini_gop_size",
            self.bitrate_mini_gop_size,
            PresetIntegerRange::new(ranges::bitrate_mini_gop_size.min, self.mini_gop_size.into()),
            " (..mini_gop_size)",
        )?;
        check(
            "lookahead_frames",
            self.lookahead_frames,
            PresetIntegerRange::new(self.mini_gop_size.into(), ranges::lookahead_frames.max),
            " (mini_gop_size..)",
        )?;
        check!(drl_bits)?;
        check!(intrabc_drl)?;
        check!(mrl_modes)?;
        check!(lossless_inter_tx)?;
        check!(lossless_fsc)?;
        check!(reduced_tx_set)?;
        check!(tx_eob_skip)?;
        check!(intra_ist_trials)?;
        check!(intra_ist_mode_trials)?;
        check!(inter_ist_trials)?;
        if !matches!(self.max_pb_aspect_ratio, 0 | 2 | 4) {
            return Err(PresetError::OutOfRange {
                field: "max_pb_aspect_ratio",
                value: self.max_pb_aspect_ratio.into(),
                allowed: "0, 2 or 4 (MaxPbAspectRatio, § 5.4.3)".to_owned(),
            });
        }
        check(
            "ccso_unit_sb",
            u8::from(self.ccso_unit_sb),
            PresetIntegerRange::new(0, i32::from(self.ccso_candidates > 0)),
            " (1 needs ccso_candidates: § 5.4.10 codes ccso_unit_matches_sb_size with enable_ccso)",
        )?;
        check(
            "gdf_unit_sb",
            u8::from(self.gdf_unit_sb),
            PresetIntegerRange::new(
                0,
                i32::from(self.gdf_candidates > 0 && self.max_block_log2 <= 6),
            ),
            " (1 needs gdf_candidates and 64x64 superblocks, max_block_log2 at most 6: \
             § 5.4.10 codes gdf_unit_matches_sb_size with enable_gdf at BLOCK_64X64)",
        )?;
        check!(tpl_delta_q)?;
        check!(xpsnr_aq)?;
        check(
            "segmentation",
            self.segmentation,
            PresetIntegerRange::new(0, ranges::segmentation.max * i32::from(self.xpsnr_aq > 0)),
            " (1 and 2 need xpsnr_aq, the activity of the map)",
        )?;
        check!(chroma_lambda_pct)?;
        check!(lambda_pct)?;
        for &frames in self.tf_frames.values() {
            check("tf_frames", frames, ranges::tf_frames, "")?;
        }
        for &floor in self.hme_depth_floor.values() {
            check("hme_depth_floor", floor, ranges::hme_depth_floor, "")?;
        }
        for &level in self.fast_partition.values() {
            check("fast_partition", level, ranges::fast_partition, "")?;
        }
        check!(delta_q_res)?;
        check!(interp_filter_search)?;
        check!(ext_partitions)?;
        check!(sdp_chroma_search)?;
        check!(extended_sdp)?;
        check!(wiener_ns_classes)?;
        check!(gdf_candidates)?;
        check!(cdef_strengths)?;
        check!(ccso_candidates)?;
        check!(ccso_bo_band_log2)?;
        check!(ccso_reuse)?;
        check!(lr_unit_sizes)?;
        check!(lr_chroma_unit_sizes)?;
        check!(deblock_offset_bits)?;
        check!(cdef_pairs)?;
        check(
            "cdef_on_skip_mode",
            self.cdef_on_skip_mode,
            PresetIntegerRange::new(
                ranges::cdef_on_skip_mode.min,
                if self.cdef_on_skip {
                    1
                } else {
                    ranges::cdef_on_skip_mode.max
                },
            ),
            " (2, CDEF_ON_SKIP_TXFM_DISABLED, refuses cdef_on_skip: § 5.4.10)",
        )?;
        check!(compound_refs)?;
        check!(jmvd_scales)?;
        check!(interintra_search)?;
        check!(warp_interintra)?;
        check!(bawp_search)?;
        check!(tip)?;
        check!(cdf_update_tile)?;
        check!(long_term_id_bits)?;
        check!(max_tlayer_id)?;
        check!(layer_records)?;
        check!(num_ref_frames)?;
        check!(switch_frames)?;
        if self.open_loop_key > 0
            && (self.long_term_id_bits > 0 || self.max_tlayer_id > 0 && !self.implicit_output)
        {
            return Err(PresetError::OutOfRange {
                field: "open_loop_key",
                value: self.open_loop_key.into(),
                allowed: "0 with long_term_id_bits > 0 or temporal layers without implicit_output (§ 7.3.6)".into(),
            });
        }
        check(
            "switch_type",
            self.switch_type,
            PresetIntegerRange::new(0, if self.switch_frames > 0 { 2 } else { 0 }),
            " (above 0 needs switch_frames > 0)",
        )?;
        if self.switch_type == 1 && self.long_term_id_bits == 0 {
            return Err(PresetError::OutOfRange {
                field: "switch_type",
                value: 1,
                allowed: "0 or 2 when long_term_id_bits = 0 (RAS needs the key frame's id)".into(),
            });
        }
        for size in [self.mini_gop_size, self.bitrate_mini_gop_size] {
            if self.sef_repeat && matches!((self.max_tlayer_id, size), (2.., 3) | (3, 5 | 6)) {
                let max = size.ilog2();
                return Err(PresetError::OutOfRange {
                    field: "max_tlayer_id",
                    value: self.max_tlayer_id.into(),
                    allowed: format!("0..={max} with sef_repeat and a mini-GOP of {size}"),
                });
            }
            let required = self.required_slots(size);
            if self.ref_slots() < required {
                return Err(PresetError::OutOfRange {
                    field: "num_ref_frames",
                    value: self.num_ref_frames.into(),
                    allowed: format!(
                        "{required}..=16 for a mini-GOP of {size} (0 selects 8 slots)"
                    ),
                });
            }
        }
        check!(explicit_refs)?;
        check!(seq_tile_info)?;
        check!(tip_output)?;
        check!(tip_output_search)?;
        check!(quant_matrices)?;
        check(
            "tip_refinemv",
            u8::from(self.tip_refinemv),
            PresetIntegerRange::new(
                0,
                i32::from(self.opfl || self.opfl_refine_choose || self.refinemv),
            ),
            " (1 needs opfl, opfl_refine_choose, or refinemv)",
        )?;
        check!(warp)?;
        check!(compound_types)?;
        check!(global_motion)
    }
}

/// The largest [`PresetParams::compound_types`]; tests also take
/// [`crate::mode_decision::FORCED_COMPOUND_TYPES`].
#[cfg(not(test))]
pub(super) const MAX_COMPOUND_TYPES: u8 = 2;
#[cfg(test)]
pub(super) const MAX_COMPOUND_TYPES: u8 = crate::mode_decision::FORCED_COMPOUND_TYPES;
