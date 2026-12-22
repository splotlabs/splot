// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! State-aware non-intra frame-header control parsing (AV2 § 5.18.2).

use super::config::{parse_intrabc_params_with_reader, parse_screen_content_params_with_reader};
use super::filtering::{InterpolationFilter, read_interpolation_filter_with_reader};
use super::get_ref_frames::{
    GetRefFrames, GetRefFramesInput, RESTRICTED_OH, RESTRICTED_ORDER_HINT, RefIdxBuf, RefSlot,
    get_ref_frames, get_relative_dist,
};
use super::info::{
    FrameType, all_frames_mask, read_explicit_frame_dims, read_short_or_full_refresh_flags,
};
use super::ref_state::ReferenceHeaderState;
use super::size::{FrameSize, ceil_log2};
#[cfg(test)]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::{SequenceHeader, SequenceInterConfig, SuperblockSize};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
pub(crate) const NUM_REF_FRAMES: usize = 16;
const MAX_REF_MV_STACK_SIZE: u32 = 6;
/// `MOTION_MODES` (AV2 § 3).
pub const MOTION_MODES: usize = 5;
/// `INTERINTRA` (AV2 § 3).
pub const INTERINTRA: usize = 1;
/// `LOCALWARP` (AV2 § 3).
pub const LOCALWARP: usize = 2;
/// `DELTAWARP` (AV2 § 3).
pub const DELTAWARP: usize = 3;
/// `EXTENDWARP` (AV2 § 3).
pub const EXTENDWARP: usize = 4;
pub(super) const PRIMARY_REF_NONE: u8 = 7;
const PRIMARY_REF_CHOOSE: u8 = 8;
const REFINE_NONE: u32 = 0;
const REFINE_SWITCHABLE: u32 = 1;
const REFINE_ALL: u32 = 2;
const REFINE_AUTO: u8 = 3;
pub_enums! {
    /// `MV_PRECISION_*` (AV2 § 3 / § 5.18.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum MvPrecision {
        /// Steps of one luma sample.
        OnePel,
        /// Steps of 1/2 luma sample.
        HalfPel,
        /// Steps of 1/4 luma sample.
        QuarterPel,
        /// Steps of 1/8 luma sample.
        EighthPel,
    }
    /// `TIP_FRAME_*` (AV2 § 3 / § 5.18.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum TipFrameMode {
        /// `TIP_FRAME_DISABLED`: the frame has no interpolated frame.
        Disabled,
        /// `TIP_FRAME_AS_REF`: blocks can refer to the interpolated frame.
        AsRef,
        /// `TIP_FRAME_AS_OUTPUT`: the interpolated frame is the decoded frame.
        AsOutput,
        /// Undefined value, which the parser does not return.
        Other(u8),
    }
    /// Why the inter control-region parse stopped (coverage stop, never truncation).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum InterStop {
        /// A value needs reference slots or a multi-frame header that are not available.
        UnmodeledDerivation,
        /// The state of a reference slot is not known.
        PoisonedReferenceState,
        /// This part is complete, and the tile and quantizer syntax follows.
        ReachedSharedTail,
        /// The syntax ends early for `bru_inactive` or a bridge frame.
        BruInactiveOrBridgeReturn,
        /// The syntax ends early for `TIP_FRAME_AS_OUTPUT`.
        TipAsOutputReturn,
    }
}
enum_labels! {
    /// Returns a stable snake-case label.
    MvPrecision.label { Self::OnePel => "one_pel", Self::HalfPel => "half_pel", Self::QuarterPel => "quarter_pel", Self::EighthPel => "eighth_pel" }
    /// Returns a stable snake-case label.
    TipFrameMode.label { Self::Disabled => "disabled", Self::AsRef => "as_ref", Self::AsOutput => "as_output", Self::Other(_) => "other" }
    /// Returns a stable snake-case label.
    InterStop.label {
        Self::UnmodeledDerivation => "unmodeled_derivation", Self::PoisonedReferenceState => "poisoned_reference_state",
        Self::ReachedSharedTail => "reached_shared_tail", Self::BruInactiveOrBridgeReturn => "bru_inactive_or_bridge_return",
        Self::TipAsOutputReturn => "tip_as_output_return",
    }
}
pub_structs! {
    /// `TipGlobalMv` from the TIP-as-output frame-header arm (§ 5.18.2).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct TipGlobalMv {
        /// Vertical part.
        pub row: i32,
        /// Horizontal part.
        pub col: i32,
    }
    /// Parsed non-intra control region (AV2 § 5.18.2).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables of § 5.18.2"
    )]
    pub struct InterControl {
        /// Point where the parse stopped; `None` when the data ended earlier.
        pub stop: Option<InterStop>,
        pub signal_primary_ref_frame: Option<bool>, pub disable_cross_frame_cdf_init: Option<bool>,
        pub disable_cdf_update: Option<bool>,
        /// Index in `ref_frame_idx`; 7 for none and 8 when the decoder selects it.
        pub primary_ref_frame: Option<u8>,
        pub bridge_frame_overwrite_flag: Option<bool>, pub refresh_frame_flags: Option<u32>,
        pub explicit_ref_frame_map: Option<bool>,
        pub num_total_refs: Option<u32>,
        /// Reference slot for each reference, signaled or derived (§ 7.7).
        pub ref_frame_idx: RefIdxBuf,
        /// `OrderHints` for each reference.
        pub order_hints: RefIdxBuf,
        /// Signaled, default or reference frame size.
        pub frame_size: Option<FrameSize>,
        pub use_bru: Option<bool>, pub bru_ref: Option<u32>, pub bru_inactive: Option<bool>,
        pub use_ref_frame_mvs: Option<bool>, pub tmvp_sample_step_minus_1: Option<bool>,
        pub tip_frame_mode: Option<TipFrameMode>, pub allow_tip_hole_fill: Option<bool>,
        pub tip_global_wtd_index: Option<u8>,
        /// `TipGlobalMv`; `None` when the frame does not use TIP syntax.
        pub tip_global_mv: Option<TipGlobalMv>,
        /// Filter for the interpolated frame.
        pub tip_interpolation_filter: Option<InterpolationFilter>,
        pub allow_df_sub_pu: Option<bool>, pub apply_deblocking_filter_tip: Option<bool>,
        pub opfl_refine_type: Option<u32>,
        /// Value after the `change_drl` adjustment, or that of the sequence.
        pub max_drl_bits_minus_1: Option<u32>,
        pub mv_precision: Option<MvPrecision>,
        pub force_integer_mv: Option<bool>,
        /// Filter for all blocks, or [`InterpolationFilter::Switchable`].
        pub interpolation_filter: Option<InterpolationFilter>,
        pub frame_enabled_motion_modes: Option<[bool; MOTION_MODES]>,
        pub allow_screen_content_tools: Option<bool>, pub allow_intrabc: Option<bool>,
        pub max_bvp_drl_bits_minus_1: Option<u32>,
        /// A `ref_frame_idx` is not less than `NumRefFrames`.
        pub has_invalid_ref_frame_idx: bool,
    }
}
impl MvPrecision {
    /// Returns the AV2 Table 6.19 motion-vector precision code.
    pub const fn av2_code(self) -> u8 {
        match self {
            Self::OnePel => 3,
            Self::HalfPel => 4,
            Self::QuarterPel => 5,
            Self::EighthPel => 6,
        }
    }
}
impl TipGlobalMv {
    /// Global MV of `row` and `col`.
    pub const fn new(row: i32, col: i32) -> Self {
        Self { row, col }
    }
}
#[derive(Debug, Clone, Copy)]
pub(crate) struct InterFrameContext {
    pub obu_type: ObuType,
    pub obu_mlayer_id: EmbeddedLayerId,
    pub obu_tlayer_id: TemporalLayerId,
    pub frame_type: FrameType,
    pub is_bridge: bool,
    pub bridge_frame_ref_idx: Option<u32>,
    pub default_frame_size: Option<FrameSize>,
    pub order_hint: Option<u32>,
    pub ras_long_term_ref_mask: Option<u32>,
}
#[derive(Clone, Copy)]
struct InterParse<'a> {
    seq: &'a SequenceHeader,
    ctx: &'a InterFrameContext,
    refs: Option<&'a ReferenceHeaderState>,
}
/// `RefFrameWidth[idx]` / `RefFrameHeight[idx]` when slot `idx` is proven `RefValid`.
pub fn ref_dims(refs: Option<&ReferenceHeaderState>, idx: u32) -> Option<(u32, u32)> {
    let f = refs?.valid_facts(usize::try_from(idx).ok()?)?;
    Some((f.width, f.height))
}
fn ref_oh_to_spec(raw: u32) -> Option<i32> {
    if raw == RESTRICTED_ORDER_HINT {
        Some(RESTRICTED_OH)
    } else {
        i32::try_from(raw).ok()
    }
}
fn tip_ref_counts(
    refs: Option<&ReferenceHeaderState>,
    idxs: &[u32],
    cur_oh: u32,
) -> Option<(usize, usize)> {
    let (state, cur) = (refs?, ref_oh_to_spec(cur_oh)?);
    let (mut past, mut future) = (0usize, 0usize);
    for &idx in idxs {
        let hint = ref_oh_to_spec(state.valid_facts(usize::try_from(idx).ok()?)?.order_hint)?;
        if hint == RESTRICTED_OH {
            continue;
        }
        let d = get_relative_dist(cur, hint);
        past += usize::from(d > 0);
        future += usize::from(d < 0);
    }
    Some((past, future))
}
/// Whether a TIP frame over `ref_frame_idx` at `order_hint` codes `tip_global_wtd_index`.
pub fn tip_weight_coded(
    seq: &SequenceHeader,
    refs: Option<&ReferenceHeaderState>,
    (ref_frame_idx, order_hint): (&[u32], u32),
    as_output: bool,
    frame_opfl: u32,
) -> Option<bool> {
    let inter = &seq.inter;
    let (past, future) = tip_ref_counts(refs, ref_frame_idx, order_hint)?;
    let opfl = if as_output {
        tip_output_opfl_refine_type(inter)
    } else if inter.enable_opfl_refine == REFINE_AUTO {
        frame_opfl
    } else {
        u32::from(inter.enable_opfl_refine)
    };
    Some(tip_unequal_weighted_allowed(inter, past, future, opfl))
}
fn tip_unequal_weighted_allowed(
    inter: &SequenceInterConfig,
    past: usize,
    future: usize,
    opfl: u32,
) -> bool {
    !(past > 0 && future > 0 && inter.enable_tip_refinemv)
        || (opfl == REFINE_NONE && !inter.enable_refinemv)
}
#[cfg(test)]
pub(crate) fn parse_inter_control_into(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    ctx: &InterFrameContext,
    refs: Option<&ReferenceHeaderState>,
    size_ov: bool,
    c: &mut InterControl,
) -> Result<()> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_inter_control_into_with_reader(sr, seq, ctx, refs, size_ov, c)
    })
}
pub(crate) fn parse_inter_control_into_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    ctx: &InterFrameContext,
    refs: Option<&ReferenceHeaderState>,
    size_ov: bool,
    c: &mut InterControl,
) -> Result<()> {
    InterParse { seq, ctx, refs }.parse_control(sr, size_ov, c)
}
impl InterParse<'_> {
    fn parse_control<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        size_ov: bool,
        c: &mut InterControl,
    ) -> Result<()> {
        if self.ctx.is_bridge || self.ctx.frame_type == FrameType::Switch {
            let cond = "IsBridge || FrameType == SWITCH_FRAME";
            sr.inferred_u64("primary_ref_frame", cond, u64::from(PRIMARY_REF_NONE));
            sr.inferred_bool("disable_cross_frame_cdf_init", cond, false);
            (c.primary_ref_frame, c.disable_cross_frame_cdf_init) =
                (Some(PRIMARY_REF_NONE), Some(false));
        } else {
            let sig = sr.read_flag("signal_primary_ref_frame")?;
            c.signal_primary_ref_frame = Some(sig);
            c.disable_cross_frame_cdf_init = Some(sr.read_flag_or(
                !self.ctx.obu_type.is_tip_frame(),
                "disable_cross_frame_cdf_init",
                "is_tip_frame",
                false,
            )?);
            c.primary_ref_frame = Some(sr.read_bits_u8_or(
                sig,
                "primary_ref_frame",
                3,
                "!signal_primary_ref_frame",
                PRIMARY_REF_CHOOSE,
            )?);
        }
        if self.ctx.is_bridge {
            c.bridge_frame_overwrite_flag = Some(sr.read_flag("bridge_frame_overwrite_flag")?);
        }
        c.refresh_frame_flags = self.read_refresh_flags(sr, c)?;
        if c.refresh_frame_flags.is_none() {
            c.stop = Some(InterStop::UnmodeledDerivation);
            return Ok(());
        }
        self.parse_ref_region(sr, size_ov, c)
    }
    fn read_refresh_flags<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        c: &InterControl,
    ) -> Result<Option<u32>> {
        let inter = &self.seq.inter;
        let (n, short) = (
            u32::from(inter.num_ref_frames),
            inter.enable_short_refresh_frame_flags,
        );
        if self.ctx.is_bridge {
            if !c.bridge_frame_overwrite_flag.unwrap_or(false) {
                let mask = 1u32.wrapping_shl(self.ctx.bridge_frame_ref_idx.unwrap_or(0));
                sr.inferred_u64(
                    "refresh_frame_flags",
                    "IsBridge && !bridge_frame_overwrite_flag",
                    u64::from(mask),
                );
                return Ok(Some(mask));
            }
            return Ok(Some(read_short_or_full_refresh_flags(sr, n, short)?));
        }
        if self.ctx.obu_type == ObuType::RasFrame && self.seq.general.max_mlayer_id.get() == 0 {
            let Some(lt) = self.ctx.ras_long_term_ref_mask else {
                return Ok(None);
            };
            let mask = all_frames_mask(n) & !lt;
            sr.inferred_u64(
                "refresh_frame_flags",
                "obu_type == OBU_RAS_FRAME && max_mlayer_id == 0",
                u64::from(mask),
            );
            return Ok(Some(mask));
        }
        if self.ctx.frame_type == FrameType::Switch {
            return Ok(Some(sr.read_bits("refresh_frame_flags", n)?));
        }
        Ok(Some(read_short_or_full_refresh_flags(sr, n, short)?))
    }
    fn parse_ref_region<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        size_ov: bool,
        c: &mut InterControl,
    ) -> Result<()> {
        let (inter, scc) = (&self.seq.inter, &self.seq.screen_content);
        let (n_ref, is_tip) = (
            u32::from(inter.num_ref_frames),
            self.ctx.obu_type.is_tip_frame(),
        );
        let explicit = if self.ctx.frame_type == FrameType::Switch || self.ctx.is_bridge {
            sr.inferred_bool(
                "frame_explicit_ref_frame_map",
                "FrameType == SWITCH_FRAME || IsBridge",
                true,
            );
            true
        } else {
            sr.read_flag_or(
                inter.explicit_ref_frame_map,
                "frame_explicit_ref_frame_map",
                "!explicit_ref_frame_map",
                false,
            )?
        };
        c.explicit_ref_frame_map = Some(explicit);
        let mut n_refs = if self.ctx.is_bridge {
            sr.inferred_u64("num_total_refs", "IsBridge", 1);
            1
        } else if explicit {
            sr.read_bits("num_total_refs", 3)?
        } else if let Some(map) = self.derive_implicit_ref_map(false, None) {
            c.ref_frame_idx = map.ref_frame_idx;
            map.num_total_refs
        } else {
            c.stop = Some(InterStop::UnmodeledDerivation);
            return Ok(());
        };
        c.num_total_refs = Some(n_refs);
        let (idx_bits, bound) = (ceil_log2(n_ref), n_ref.min(NUM_REF_FRAMES as u32));
        if explicit || self.ctx.is_bridge {
            let mut idxs = RefIdxBuf::default();
            for i in 0..n_refs {
                let idx = if self.ctx.is_bridge {
                    self.ctx.bridge_frame_ref_idx.unwrap_or(0)
                } else {
                    sr.in_loop_item("ref", i as usize, |sr| {
                        sr.read_bits("ref_frame_idx", idx_bits)
                    })?
                };
                c.has_invalid_ref_frame_idx |= idx >= bound;
                idxs.push(idx);
            }
            c.ref_frame_idx = idxs;
        }
        if self.ctx.is_bridge {
            let (bw, bh) = read_explicit_frame_dims(
                sr,
                self.seq,
                "bridge_frame_width_minus_1",
                "bridge_frame_height_minus_1",
            )?;
            let Some((rw, rh)) = self
                .ctx
                .bridge_frame_ref_idx
                .and_then(|i| ref_dims(self.refs, i))
            else {
                c.stop = Some(InterStop::PoisonedReferenceState);
                return Ok(());
            };
            c.frame_size = Some(FrameSize::new(bw.min(rw), bh.min(rh)));
        } else if size_ov && self.ctx.frame_type != FrameType::Switch {
            c.frame_size = self.parse_frame_size_with_refs(sr, &c.ref_frame_idx)?;
        } else if size_ov {
            let (w, h) = read_explicit_frame_dims(
                sr,
                self.seq,
                "frame_width_minus_1",
                "frame_height_minus_1",
            )?;
            c.frame_size = Some(FrameSize::new(w, h));
        } else if let Some(size) = self.ctx.default_frame_size {
            c.frame_size = Some(size);
        } else {
            c.stop = Some(InterStop::UnmodeledDerivation);
            return Ok(());
        }
        if !explicit && !self.ctx.is_bridge {
            let Some(map) = self.derive_implicit_ref_map(true, c.frame_size) else {
                c.stop = Some(InterStop::UnmodeledDerivation);
                return Ok(());
            };
            (n_refs, c.num_total_refs, c.ref_frame_idx) = (
                map.num_total_refs,
                Some(map.num_total_refs),
                map.ref_frame_idx,
            );
        }
        c.order_hints = c
            .ref_frame_idx
            .iter()
            .take(n_refs as usize)
            .map(|&slot| {
                self.refs
                    .and_then(|s| s.slot_facts_or_default(slot as usize))
                    .map_or(RESTRICTED_ORDER_HINT, |f| f.order_hint)
            })
            .collect();
        if inter.enable_bru
            && self.ctx.frame_type == FrameType::Inter
            && !is_tip
            && !self.ctx.is_bridge
        {
            let use_bru = sr.read_flag("use_bru")?;
            c.use_bru = Some(use_bru);
            if use_bru {
                c.bru_ref = Some(sr.read_bits("bru_ref", ceil_log2(n_refs))?);
                c.bru_inactive = Some(sr.read_flag("bru_inactive")?);
            } else {
                sr.inferred_bool("bru_inactive", "!use_bru", false);
                c.bru_inactive = Some(false);
            }
        } else {
            sr.inferred_bool("use_bru", "!enable_bru || !regular_inter", false);
            sr.inferred_bool("bru_inactive", "!use_bru", false);
            (c.use_bru, c.bru_inactive) = (Some(false), Some(false));
        }
        let bru_inactive = c.bru_inactive.unwrap_or(false);
        let allow_mvs = self.ctx.frame_type != FrameType::Switch
            && inter.enable_ref_frame_mvs
            && !self.ctx.is_bridge
            && !bru_inactive;
        let use_mvs = sr.read_flag_or(
            allow_mvs,
            "use_ref_frame_mvs",
            "!allow_ref_frame_mvs",
            false,
        )?;
        c.use_ref_frame_mvs = Some(use_mvs);
        if use_mvs && n_refs > 1 && self.seq.frame_sb_size(false) != SuperblockSize::Block64x64 {
            c.tmvp_sample_step_minus_1 = Some(sr.read_flag("tmvp_sample_step_minus_1")?);
        }
        if inter.enable_tip && use_mvs && n_refs >= 2 && !bru_inactive {
            if self.parse_tip_block(sr, inter, is_tip, c)? {
                return Ok(());
            }
        } else {
            (
                c.tip_frame_mode,
                c.allow_tip_hole_fill,
                c.tip_global_wtd_index,
            ) = (Some(TipFrameMode::Disabled), Some(false), Some(0));
            if !bru_inactive && !self.ctx.is_bridge {
                c.opfl_refine_type =
                    Some(read_frame_opfl_refine_type(sr, inter.enable_opfl_refine)?);
            }
        }
        if bru_inactive || self.ctx.is_bridge {
            c.stop = Some(InterStop::BruInactiveOrBridgeReturn);
            return Ok(());
        }
        let scc_p = parse_screen_content_params_with_reader(
            sr,
            scc.seq_force_screen_content_tools,
            scc.seq_force_integer_mv,
        )?;
        c.allow_screen_content_tools = Some(scc_p.allow_screen_content_tools);
        let ibc = parse_intrabc_params_with_reader(sr, false, inter.allow_frame_max_bvp_drl_bits)?;
        (c.allow_intrabc, c.max_bvp_drl_bits_minus_1) =
            (Some(ibc.allow_intrabc), ibc.max_bvp_drl_bits_minus_1);
        let mut max_drl = inter.seq_max_drl_bits_minus_1;
        if inter.allow_frame_max_drl_bits && sr.read_flag("change_drl")? {
            let v = sr.read_ns("max_drl_bits_minus_1", MAX_REF_MV_STACK_SIZE - 2)?;
            max_drl = v + u32::from(v >= inter.seq_max_drl_bits_minus_1);
        }
        c.max_drl_bits_minus_1 = Some(max_drl);
        c.mv_precision = Some(if scc_p.force_integer_mv {
            sr.absent("use_qtr_precision_mv", "force_integer_mv");
            MvPrecision::OnePel
        } else if sr.read_flag("use_qtr_precision_mv")? {
            MvPrecision::QuarterPel
        } else if sr.read_flag("allow_high_precision_mv")? {
            MvPrecision::EighthPel
        } else {
            MvPrecision::HalfPel
        });
        c.force_integer_mv = Some(scc_p.force_integer_mv);
        c.interpolation_filter = Some(read_interpolation_filter_with_reader(sr)?);
        let mut modes = [false; MOTION_MODES];
        for (mode, en) in modes.iter_mut().enumerate().skip(INTERINTRA) {
            *en = if !inter.seq_frame_motion_modes_present_flag {
                inter.seq_enabled_motion_modes[mode]
            } else if inter.seq_enabled_motion_modes[mode] {
                sr.in_loop_item("mode", mode, |sr| {
                    sr.read_flag("frame_enabled_motion_modes")
                })?
            } else {
                false
            };
        }
        c.frame_enabled_motion_modes = Some(modes);
        c.disable_cdf_update = Some(sr.read_flag("disable_cdf_update")?);
        c.stop = Some(InterStop::ReachedSharedTail);
        Ok(())
    }
    fn parse_tip_block<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        inter: &SequenceInterConfig,
        is_tip: bool,
        c: &mut InterControl,
    ) -> Result<bool> {
        let mode = if is_tip && inter.enable_tip_output {
            TipFrameMode::AsOutput
        } else if sr.read_flag("use_tip_frame_as_ref")? {
            TipFrameMode::AsRef
        } else {
            TipFrameMode::Disabled
        };
        c.tip_frame_mode = Some(mode);
        if mode != TipFrameMode::AsOutput {
            c.tip_global_mv = Some(TipGlobalMv::default());
            c.tip_interpolation_filter = Some(InterpolationFilter::EighttapSharp);
        }
        let opfl = if mode == TipFrameMode::AsOutput {
            tip_output_opfl_refine_type(inter)
        } else {
            read_frame_opfl_refine_type(sr, inter.enable_opfl_refine)?
        };
        c.opfl_refine_type = Some(opfl);
        c.allow_tip_hole_fill = Some(sr.read_flag_or(
            mode != TipFrameMode::Disabled && inter.enable_tip_hole_fill,
            "allow_tip_hole_fill",
            "TipFrameMode == TIP_FRAME_DISABLED || !enable_tip_hole_fill",
            false,
        )?);
        if mode != TipFrameMode::Disabled {
            let Some((past, future)) = self
                .ctx
                .order_hint
                .and_then(|oh| tip_ref_counts(self.refs, &c.ref_frame_idx, oh))
            else {
                c.stop = Some(InterStop::PoisonedReferenceState);
                return Ok(true);
            };
            c.tip_global_wtd_index = Some(sr.read_bits_u8_or(
                tip_unequal_weighted_allowed(inter, past, future, opfl),
                "tip_global_wtd_index",
                3,
                "!tip_unequal_weighted_allowed",
                0,
            )?);
        } else {
            c.tip_global_wtd_index = Some(0);
        }
        if mode == TipFrameMode::AsOutput {
            c.tip_global_mv = Some(if sr.read_flag("tip_global_mv_zero")? {
                TipGlobalMv::default()
            } else {
                sr_lets! { sr; u8(4) row = "tip_global_mv_row_abs", u8(4) col = "tip_global_mv_col_abs", }
                TipGlobalMv {
                    row: read_tip_mv_sign(sr, "tip_global_mv_row_sign", i32::from(row))?,
                    col: read_tip_mv_sign(sr, "tip_global_mv_col_sign", i32::from(col))?,
                }
            });
            c.tip_interpolation_filter = Some(if sr.read_flag("tip_interpolation_filter_sharp")? {
                InterpolationFilter::EighttapSharp
            } else if sr.read_flag("tip_interpolation_filter_regular")? {
                InterpolationFilter::Eighttap
            } else {
                InterpolationFilter::EighttapSmooth
            });
            c.stop = Some(InterStop::TipAsOutputReturn);
            return Ok(true);
        }
        Ok(false)
    }
    fn parse_frame_size_with_refs<O: SyntaxObserver>(
        self,
        sr: &mut SyntaxReader<'_, '_, O>,
        idxs: &[u32],
    ) -> Result<Option<FrameSize>> {
        sr.in_struct("frame_size_with_refs", Some("5.18.4.3"), |sr| {
            for (i, &idx) in idxs.iter().enumerate() {
                if sr.in_loop_item("ref", i, |sr| sr.read_flag("found_ref"))? {
                    return Ok(ref_dims(self.refs, idx).map(|(w, h)| FrameSize::new(w, h)));
                }
            }
            let (w, h) = read_explicit_frame_dims(
                sr,
                self.seq,
                "frame_width_minus_1",
                "frame_height_minus_1",
            )?;
            Ok(Some(FrameSize::new(w, h)))
        })
    }
    fn derive_implicit_ref_map(
        self,
        check_res: bool,
        frame_size: Option<FrameSize>,
    ) -> Option<GetRefFrames> {
        derive_implicit_ref_map(self.seq, self.ctx, self.refs, check_res, frame_size)
    }
}
fn read_tip_mv_sign<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    name: &'static str,
    mag: i32,
) -> Result<i32> {
    Ok(if mag != 0 && sr.read_flag(name)? {
        -mag
    } else {
        mag
    })
}
fn read_frame_opfl_refine_type<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    enable: u8,
) -> Result<u32> {
    sr.in_struct("frame_opfl_refine_type", Some("5.18.3.2"), |sr| {
        if enable == REFINE_AUTO {
            if sr.read_bits("opfl_refine_type", 1)? != REFINE_SWITCHABLE {
                return Ok(if sr.read_bit("opfl_refine_all")? != 0 {
                    REFINE_ALL
                } else {
                    REFINE_NONE
                });
            }
            return Ok(REFINE_SWITCHABLE);
        }
        sr.inferred_u64(
            "opfl_refine_type",
            "enable_opfl_refine != REFINE_AUTO",
            u64::from(enable),
        );
        Ok(u32::from(enable))
    })
}
fn tip_output_opfl_refine_type(inter: &SequenceInterConfig) -> u32 {
    if !inter.enable_tip_refinemv || u32::from(inter.enable_opfl_refine) == REFINE_NONE {
        REFINE_NONE
    } else {
        REFINE_ALL
    }
}
fn derive_implicit_ref_map(
    seq: &SequenceHeader,
    ctx: &InterFrameContext,
    refs: Option<&ReferenceHeaderState>,
    check_res: bool,
    frame_size: Option<FrameSize>,
) -> Option<GetRefFrames> {
    let inter = &seq.inter;
    let n = usize::from(inter.num_ref_frames).min(NUM_REF_FRAMES);
    let state = refs.filter(|s| !s.has_unknown_slots_below(n))?;
    let allowed =
        ctx.ras_long_term_ref_mask.unwrap_or(u32::MAX) & state.allowed_frames.unwrap_or(u32::MAX);
    let g = &seq.general;
    let valid_count = (0..n)
        .filter(|&i| {
            ((allowed >> i) & 1) != 0
                && state.valid_facts(i).is_some_and(|f| {
                    g.mlayer_dependency_map
                        .depends_on(ctx.obu_mlayer_id, EmbeddedLayerId::from_bits(f.mlayer_id))
                        && g.tlayer_dependency_map.depends_on(
                            ctx.obu_mlayer_id,
                            ctx.obu_tlayer_id,
                            TemporalLayerId::from_bits(f.tlayer_id),
                        )
                })
        })
        .count();
    let cur_oh = if valid_count <= 1 {
        ctx.order_hint.unwrap_or(0)
    } else if check_res && frame_size.is_none() {
        return None;
    } else {
        ctx.order_hint?
    };
    let mut slots = [RefSlot::default(); NUM_REF_FRAMES];
    for (i, slot) in slots.iter_mut().enumerate().take(n) {
        if let Some(f) = state.valid_facts(i) {
            *slot = RefSlot {
                valid: true,
                order_hint: ref_oh_to_spec(f.order_hint).unwrap_or(i32::MAX),
                counter: state.counters[i],
                mlayer_id: f.mlayer_id,
                tlayer_id: f.tlayer_id,
                width: f.width,
                height: f.height,
                base_q_idx: f.base_q_idx,
            };
        }
    }
    let (frame_width, frame_height) = frame_size.map_or((0, 0), |fs| (fs.width, fs.height));
    Some(get_ref_frames(
        &GetRefFramesInput {
            num_ref_frames: u32::from(inter.num_ref_frames),
            slots,
            order_hint: i32::try_from(cur_oh).unwrap_or(i32::MAX),
            obu_mlayer_id: ctx.obu_mlayer_id.get(),
            obu_tlayer_id: ctx.obu_tlayer_id.get(),
            allowed_frames: allowed as i32,
            is_bridge: false,
            bridge_frame_ref_idx: 0,
            frame_width,
            frame_height,
            mlayer_dependency_map: Some(&g.mlayer_dependency_map),
            tlayer_dependency_map: Some(&g.tlayer_dependency_map),
        },
        check_res,
    ))
}
/// Derives pre-size implicit reference map (`get_ref_frames(0)`, § 5.18.2 / § 7.7).
pub fn derive_pre_size_implicit_refs(
    seq: &SequenceHeader,
    refs: Option<&ReferenceHeaderState>,
    order_hint: u32,
    obu_mlayer_id: EmbeddedLayerId,
    obu_tlayer_id: TemporalLayerId,
) -> Option<RefIdxBuf> {
    let ctx = InterFrameContext {
        obu_type: ObuType::RegularTileGroup,
        obu_mlayer_id,
        obu_tlayer_id,
        frame_type: FrameType::Inter,
        is_bridge: false,
        bridge_frame_ref_idx: None,
        default_frame_size: None,
        order_hint: Some(order_hint),
        ras_long_term_ref_mask: None,
    };
    derive_implicit_ref_map(seq, &ctx, refs, false, None).map(|m| m.ref_frame_idx)
}
#[cfg(test)]
#[path = "inter_tests.rs"]
mod tests;
