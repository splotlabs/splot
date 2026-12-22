// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.4.x sequence-header child config structures and parsers.
#![expect(
    missing_docs,
    reason = "the names without a description are syntax elements of §§ 5.4.2 to 5.4.10"
)]

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::segment::{SegmentInfo, parse_seg_info_with_reader};
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tile::{TileParams, TileParamsInput, parse_tile_layout_with_reader};
const MOTION_MODES: usize = 5;
const INTERINTRA: usize = 1;
const DELTAWARP: usize = 3;
const MAX_REF_MV_STACK_SIZE: u32 = 6;
const MAX_REF_BV_STACK_SIZE: u32 = 4;
const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
const SELECT_INTEGER_MV: u8 = 2;
/// Largest `NumRefFrames` a sequence header can signal (AV2 § 5.5.2).
pub const MAX_REF_FRAMES: usize = 16;
pub_enums! {
    /// Sequence superblock size, derived per `get_seq_sb_size()` (AV2 § 5.18.7.6).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SuperblockSize {
        /// 64x64 luma samples.
        Block64x64,
        /// 128x128 luma samples.
        Block128x128,
        /// 256x256 luma samples.
        Block256x256,
    }
    /// DRL reordering mode (AV2 § 5.4.6).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub enum DrlReorder {
        /// `disable_drl_reorder` is 1.
        #[default] Disabled,
        /// `constrain_drl_reorder` is 1.
        Constraint,
        /// Both flags are 0.
        Always,
    }
    /// `CdefOnSkipTxfm` mode (AV2 § 5.4.10).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub enum CdefOnSkipTxfm {
        /// Each frame signals `cdef_on_skip_txfm_frame_enable`.
        #[default] Adaptive,
        /// CDEF filters skipped transform blocks in all frames.
        AlwaysOn,
        /// CDEF does not filter skipped transform blocks.
        Disabled,
    }
}
pub_structs! {
    /// `sequence_partition_config()` (AV2 § 5.4.3 / § 6.4.3).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SequencePartitionConfig {
        pub use_256x256_superblock: bool, pub use_128x128_superblock: bool, pub enable_sdp: bool,
        pub enable_extended_sdp: bool, pub enable_ext_partitions: bool,
        pub enable_uneven_4way_partitions: bool, pub reduce_pb_aspect_ratio: bool,
        /// `MaxPbAspectRatio`: 2, 4 or 8.
        pub max_pb_aspect_ratio: u32,
    }
    /// `sequence_segment_config()` (AV2 § 5.4.4 / § 6.4.4).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SequenceSegmentConfig {
        pub enable_ext_seg: bool,
        /// `MaxSegments`: 16 with `enable_ext_seg`, or 8.
        pub max_segments: u8,
        pub seq_seg_info_present_flag: bool, pub seq_allow_seg_info_change: Option<bool>,
        /// `None` without `seq_seg_info_present_flag`.
        pub segment_info: Option<SegmentInfo>,
    }
    /// `sequence_intra_config()` (AV2 § 5.4.5 / § 6.4.5).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SequenceIntraConfig {
        pub enable_dip: bool, pub enable_intra_edge_filter: bool, pub enable_mrls: bool,
        pub enable_cfl_intra: bool, pub cfl_ds_filter_index: u8,
        pub enable_mhccp: bool, pub enable_ibp: bool,
    }
    /// `sequence_inter_config()` (AV2 § 5.4.6 / § 6.4.6).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct SequenceInterConfig {
        pub seq_enabled_motion_modes: [bool; MOTION_MODES],
        pub seq_frame_motion_modes_present_flag: bool, pub enable_six_param_warp_delta: bool,
        pub enable_masked_compound: bool, pub enable_ref_frame_mvs: bool,
        pub reduced_ref_frame_mvs_mode: bool,
        pub order_hint_bits: u8,
        pub enable_refmvbank: bool,
        /// Mode from `disable_drl_reorder` and `constrain_drl_reorder`.
        pub drl_reorder: DrlReorder,
        pub explicit_ref_frame_map: bool,
        pub num_ref_frames: u8,
        pub long_term_frame_id_bits: u8, pub seq_max_drl_bits_minus_1: u32,
        pub allow_frame_max_drl_bits: bool, pub seq_max_bvp_drl_bits_minus_1: u32,
        pub allow_frame_max_bvp_drl_bits: bool, pub num_same_ref_compound: u8, pub enable_tip: bool,
        pub enable_tip_output: bool, pub enable_tip_hole_fill: bool, pub enable_mv_traj: bool,
        pub enable_bawp: bool, pub enable_cwp: bool, pub enable_imp_msk_bld: bool,
        pub enable_df_sub_pu: bool, pub enable_tip_explicit_qp: bool, pub enable_opfl_refine: u8,
        pub enable_refinemv: bool, pub enable_tip_refinemv: bool, pub enable_bru: bool,
        pub enable_adaptive_mvd: bool, pub enable_mvd_sign_derive: bool,
        pub enable_flex_mvres: bool, pub enable_global_motion: bool,
        pub enable_short_refresh_frame_flags: bool,
    }
    /// `sequence_scc_config()` (AV2 § 5.4.7 / § 6.4.7).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SequenceSccConfig {
        pub seq_force_screen_content_tools: u8, pub seq_force_integer_mv: u8,
    }
    /// `sequence_transform_quant_entropy_config()` (AV2 § 5.4.8 / § 6.4.8).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct SequenceTqEntropyConfig {
        pub enable_fsc: bool, pub enable_idtx_intra: bool, pub enable_intra_ist: bool,
        pub enable_inter_ist: bool, pub enable_chroma_dctonly: bool, pub enable_inter_ddt: bool,
        pub reduced_tx_part_set: bool, pub enable_cctx: bool, pub enable_tcq: bool,
        pub choose_tcq_per_frame: bool, pub enable_parity_hiding: bool, pub enable_avg_cdf: bool,
        pub avg_cdf_type: u8, pub separate_uv_delta_q: bool, pub equal_ac_dc_q: bool,
        pub base_y_dc_delta_q: u8, pub y_dc_delta_q_enabled: bool,
        pub base_uv_dc_delta_q: u8, pub uv_dc_delta_q_enabled: bool,
        pub base_uv_ac_delta_q: u8, pub uv_ac_delta_q_enabled: bool,
    }
    /// `sequence_filter_config()` (AV2 § 5.4.10 / § 6.4.10).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct SequenceFilterConfig {
        pub disable_loopfilters_across_tiles: bool, pub enable_cdef: bool, pub enable_gdf: bool,
        pub gdf_unit_matches_sb_size: bool, pub enable_restoration: bool,
        /// `lr_tools_disable[0][RESTORE_PC_WIENER]`.
        pub lr_pc_wiener_disabled: bool,
        /// `lr_tools_disable[0][RESTORE_WIENER_NONSEP]`.
        pub lr_wiener_nonsep_disabled: bool,
        /// `lr_tools_disable[1][RESTORE_PC_WIENER]`.
        pub lr_uv_pc_wiener_disabled: bool,
        pub lr_tools_uv_present: bool,
        /// `lr_tools_disable[1][RESTORE_WIENER_NONSEP]`.
        pub lr_uv_wiener_nonsep_disabled: bool,
        pub enable_ccso: bool, pub ccso_unit_matches_sb_size: bool,
        pub cdef_on_skip_txfm: CdefOnSkipTxfm,
        pub df_par_bits_minus_2: u8,
    }
    /// `sequence_tile_config()` (AV2 § 5.4.2 / § 6.4.2).
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct SequenceTileConfig {
        pub seq_tile_info_present_flag: bool, pub allow_tile_info_change: Option<bool>,
        /// Tile layout; `None` when it is not signaled or the level is reserved.
        pub params: Option<TileParams>,
        /// First superblock column of each tile column; empty without `params`.
        pub seq_sb_col_starts: std::sync::Arc<[u32]>,
        /// First superblock row of each tile row; empty without `params`.
        pub seq_sb_row_starts: std::sync::Arc<[u32]>,
    }
}
impl SequencePartitionConfig {
    /// Returns `get_seq_sb_size()` (AV2 § 5.18.7.6).
    #[inline]
    pub const fn seq_sb_size(&self) -> SuperblockSize {
        if self.use_256x256_superblock {
            SuperblockSize::Block256x256
        } else if self.use_128x128_superblock {
            SuperblockSize::Block128x128
        } else {
            SuperblockSize::Block64x64
        }
    }
    /// Derives frame `SbSize` (AV2 § 5.18.2).
    #[inline]
    pub const fn frame_sb_size(&self, frame_is_intra: bool) -> SuperblockSize {
        if self.use_256x256_superblock && frame_is_intra {
            SuperblockSize::Block128x128
        } else {
            self.seq_sb_size()
        }
    }
}
impl SequenceFilterConfig {
    /// Returns `lr_tools_disable[is_chroma][tool]` for `tool` in `{1, 2}`.
    #[inline]
    pub const fn lr_tool_disabled(&self, is_chroma: bool, tool: usize) -> bool {
        match (is_chroma, tool) {
            (false, 1) => self.lr_pc_wiener_disabled,
            (false, 2) => self.lr_wiener_nonsep_disabled,
            (true, 1) => self.lr_uv_pc_wiener_disabled,
            (true, 2) => self.lr_uv_wiener_nonsep_disabled,
            _ => false,
        }
    }
}
impl SequenceTileConfig {
    /// Returns the owning Feature ID when tile info is present on a reserved level.
    pub const fn unimplemented_at(&self) -> Option<&'static str> {
        if self.seq_tile_info_present_flag && self.params.is_none() {
            Some("AV2-5.4.2-SEQUENCE-TILE-CONFIG")
        } else {
            None
        }
    }
}
noop_parsers! {
    /// Parses `sequence_partition_config()` (AV2 § 5.4.3).
    parse_sequence_partition_config(monochrome: bool, single_picture: bool) -> SequencePartitionConfig => parse_sequence_partition_config_with_reader;
    /// Parses `sequence_segment_config()` (AV2 § 5.4.4).
    parse_sequence_segment_config() -> SequenceSegmentConfig => parse_sequence_segment_config_with_reader;
    /// Parses `sequence_intra_config()` (AV2 § 5.4.5).
    parse_sequence_intra_config(monochrome: bool) -> SequenceIntraConfig => parse_sequence_intra_config_with_reader;
    /// Parses `sequence_inter_config()` (AV2 § 5.4.6).
    parse_sequence_inter_config(single_picture: bool) -> SequenceInterConfig => parse_sequence_inter_config_with_reader;
    /// Parses `sequence_scc_config()` (AV2 § 5.4.7).
    parse_sequence_scc_config(single_picture: bool) -> SequenceSccConfig => parse_sequence_scc_config_with_reader;
    /// Parses `sequence_transform_quant_entropy_config()` (AV2 § 5.4.8).
    parse_sequence_transform_quant_entropy_config(monochrome: bool, single_picture: bool) -> SequenceTqEntropyConfig => parse_sequence_transform_quant_entropy_config_with_reader;
    /// Parses `sequence_filter_config()` (AV2 § 5.4.10).
    parse_sequence_filter_config(single_picture: bool, seq_sb_size: SuperblockSize) -> SequenceFilterConfig => parse_sequence_filter_config_with_reader;
}
/// Parses `sequence_tile_config()` (AV2 § 5.4.2).
///
/// # Errors
/// Returns descriptor errors or [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_sequence_tile_config(
    reader: &mut BitReader<'_>,
    tile_params_input: TileParamsInput,
) -> Result<SequenceTileConfig> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_sequence_tile_config_with_reader(sr, tile_params_input, None)
    })
}
pub(crate) fn parse_sequence_partition_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    monochrome: bool,
    single_picture: bool,
) -> Result<SequencePartitionConfig> {
    sr.in_struct("sequence_partition_config", Some("5.4.3"), |sr| {
        let mut c = SequencePartitionConfig::default();
        sr_flags! { sr, c; use_256x256_superblock }
        sr_flag_or! { sr, c.use_128x128_superblock, !c.use_256x256_superblock, "use_256x256_superblock", false }
        sr_flag_or! { sr, c.enable_sdp, !monochrome, "monochrome", false }
        sr_flag_or! { sr, c.enable_extended_sdp, c.enable_sdp && !single_picture, "!(enable_sdp && !single_picture_header_flag)", false }
        sr_flags! { sr, c; enable_ext_partitions }
        sr_flag_or! { sr, c.enable_uneven_4way_partitions, c.enable_ext_partitions, "!enable_ext_partitions", false }
        sr_flags! { sr, c; reduce_pb_aspect_ratio }
        c.max_pb_aspect_ratio = if c.reduce_pb_aspect_ratio {
            1u32 << (u32::from(sr.read_bits_u8("max_pb_aspect_ratio_log2_minus_1", 1)?) + 1)
        } else {
            sr.absent("max_pb_aspect_ratio_log2_minus_1", "!reduce_pb_aspect_ratio");
            8
        };
        Ok(c)
    })
}
pub(crate) fn parse_sequence_segment_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<SequenceSegmentConfig> {
    sr.in_struct("sequence_segment_config", Some("5.4.4"), |sr| {
        let enable_ext_seg = sr.read_flag("enable_ext_seg")?;
        let max_segments = if enable_ext_seg { 16 } else { 8 };
        let seq_seg_info_present_flag = sr.read_flag("seq_seg_info_present_flag")?;
        let (seq_allow_seg_info_change, segment_info) = if seq_seg_info_present_flag {
            let allow = sr.read_flag("seq_allow_seg_info_change")?;
            (
                Some(allow),
                Some(parse_seg_info_with_reader(sr, max_segments)?),
            )
        } else {
            sr.absent("seq_allow_seg_info_change", "!seq_seg_info_present_flag");
            (None, None)
        };
        Ok(SequenceSegmentConfig {
            enable_ext_seg,
            max_segments,
            seq_seg_info_present_flag,
            seq_allow_seg_info_change,
            segment_info,
        })
    })
}
pub(crate) fn parse_sequence_intra_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    monochrome: bool,
) -> Result<SequenceIntraConfig> {
    sr.in_struct("sequence_intra_config", Some("5.4.5"), |sr| {
        let mut c = SequenceIntraConfig::default();
        sr_flags!(sr, c; enable_dip, enable_intra_edge_filter, enable_mrls, enable_cfl_intra);
        c.cfl_ds_filter_index =
            sr.read_bits_u8_or(!monochrome, "cfl_ds_filter_index", 2, "monochrome", 0)?;
        sr_flags!(sr, c; enable_mhccp, enable_ibp);
        Ok(c)
    })
}
fn read_two_flag_mode<O: SyntaxObserver, T>(
    sr: &mut SyntaxReader<'_, '_, O>,
    first: &'static str,
    second: &'static str,
    on_first: T,
    on_second: T,
    on_neither: T,
) -> Result<T> {
    if sr.read_flag(first)? {
        sr.absent(second, first);
        Ok(on_first)
    } else if sr.read_flag(second)? {
        Ok(on_second)
    } else {
        Ok(on_neither)
    }
}
fn read_drl_reorder<O: SyntaxObserver>(sr: &mut SyntaxReader<'_, '_, O>) -> Result<DrlReorder> {
    read_two_flag_mode(
        sr,
        "disable_drl_reorder",
        "constrain_drl_reorder",
        DrlReorder::Disabled,
        DrlReorder::Constraint,
        DrlReorder::Always,
    )
}
pub(crate) fn parse_sequence_inter_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    single_picture: bool,
) -> Result<SequenceInterConfig> {
    sr.in_struct("sequence_inter_config", Some("5.4.6"), |sr| {
        let mut c = SequenceInterConfig { num_ref_frames: 2, ..SequenceInterConfig::default() };
        if single_picture {
            sr_flags!(sr, c; enable_refmvbank);
            c.drl_reorder = read_drl_reorder(sr)?;
            c.seq_max_bvp_drl_bits_minus_1 =
                sr.read_ns("seq_max_bvp_drl_bits_minus_1", MAX_REF_BV_STACK_SIZE - 1)?;
            sr_flags!(sr, c; allow_frame_max_bvp_drl_bits, enable_bawp);
            return Ok(c);
        }
        let mut motion_mode_enabled = false;
        for mode in INTERINTRA..MOTION_MODES {
            let enabled = sr.in_loop_item("mode", mode, |sr| sr.read_flag("seq_enabled_motion_modes"))?;
            c.seq_enabled_motion_modes[mode] = enabled;
            motion_mode_enabled |= enabled;
        }
        sr_flag_or! { sr, c.seq_frame_motion_modes_present_flag, motion_mode_enabled, "!motion_mode_enabled", false }
        sr_flag_or! { sr, c.enable_six_param_warp_delta, c.seq_enabled_motion_modes[DELTAWARP], "!seq_enabled_motion_modes[DELTAWARP]", false }
        sr_flags! { sr, c; enable_masked_compound, enable_ref_frame_mvs }
        sr_flag_or! { sr, c.reduced_ref_frame_mvs_mode, c.enable_ref_frame_mvs, "!enable_ref_frame_mvs", false }
        c.order_hint_bits = sr.read_bits_u8("order_hint_bits_minus_1", 4)? + 1;
        sr_flags! { sr, c; enable_refmvbank }
        c.drl_reorder = read_drl_reorder(sr)?;
        sr_flags! { sr, c; explicit_ref_frame_map }
        c.num_ref_frames = if sr.read_flag("explicit_num_ref_frames")? {
            sr.read_bits_u8("num_ref_frames_minus_1", 4)? + 1
        } else {
            sr.inferred_u64("num_ref_frames_minus_1", "!explicit_num_ref_frames", 7);
            8
        };
        sr_u8! { sr, c.long_term_frame_id_bits, 3 }
        c.seq_max_drl_bits_minus_1 = sr.read_ns("seq_max_drl_bits_minus_1", MAX_REF_MV_STACK_SIZE - 1)?;
        sr_flags! { sr, c; allow_frame_max_drl_bits }
        c.seq_max_bvp_drl_bits_minus_1 = sr.read_ns("seq_max_bvp_drl_bits_minus_1", MAX_REF_BV_STACK_SIZE - 1)?;
        sr_flags! { sr, c; allow_frame_max_bvp_drl_bits }
        sr_u8! { sr, c.num_same_ref_compound, 2 }
        sr_flags! { sr, c; enable_tip }
        if c.enable_tip {
            c.enable_tip_output = !sr.read_flag("disable_tip_output")?;
            sr_flags! { sr, c; enable_tip_hole_fill }
        } else {
            sr.inferred_bools("!enable_tip", &[("disable_tip_output", true), ("enable_tip_hole_fill", false)]);
        }
        sr_flags! { sr, c; enable_mv_traj, enable_bawp, enable_cwp, enable_imp_msk_bld, enable_df_sub_pu }
        sr_flag_or! { sr, c.enable_tip_explicit_qp, c.enable_tip_output && c.enable_df_sub_pu, "!(EnableTipOutput && enable_df_sub_pu)", false }
        sr_u8! { sr, c.enable_opfl_refine, 2 }
        sr_flags! { sr, c; enable_refinemv }
        sr_flag_or! { sr, c.enable_tip_refinemv, c.enable_tip && (c.enable_opfl_refine != 0 || c.enable_refinemv), "!(enable_tip && (enable_opfl_refine != 0 || enable_refinemv))", false }
        sr_flags! { sr, c; enable_bru, enable_adaptive_mvd, enable_mvd_sign_derive, enable_flex_mvres, enable_global_motion, enable_short_refresh_frame_flags }
        Ok(c)
    })
}
pub(crate) fn parse_sequence_scc_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    single_picture: bool,
) -> Result<SequenceSccConfig> {
    sr.in_struct("sequence_scc_config", Some("5.4.7"), |sr| {
        if single_picture {
            sr.inferred_u64s(
                "single_picture_header_flag",
                &[
                    (
                        "seq_force_screen_content_tools",
                        u64::from(SELECT_SCREEN_CONTENT_TOOLS),
                    ),
                    ("seq_force_integer_mv", u64::from(SELECT_INTEGER_MV)),
                ],
            );
            return Ok(SequenceSccConfig {
                seq_force_screen_content_tools: SELECT_SCREEN_CONTENT_TOOLS,
                seq_force_integer_mv: SELECT_INTEGER_MV,
            });
        }
        let choose_scc = sr.read_flag("seq_choose_screen_content_tools")?;
        let seq_force_screen_content_tools = sr.read_bits_u8_or(
            !choose_scc,
            "seq_force_screen_content_tools",
            1,
            "seq_choose_screen_content_tools",
            SELECT_SCREEN_CONTENT_TOOLS,
        )?;
        let seq_force_integer_mv = if seq_force_screen_content_tools > 0 {
            let choose_imv = sr.read_flag("seq_choose_integer_mv")?;
            sr.read_bits_u8_or(
                !choose_imv,
                "seq_force_integer_mv",
                1,
                "seq_choose_integer_mv",
                SELECT_INTEGER_MV,
            )?
        } else {
            sr.inferred_u64(
                "seq_force_integer_mv",
                "seq_force_screen_content_tools == 0",
                u64::from(SELECT_INTEGER_MV),
            );
            SELECT_INTEGER_MV
        };
        Ok(SequenceSccConfig {
            seq_force_screen_content_tools,
            seq_force_integer_mv,
        })
    })
}
pub(crate) fn parse_sequence_transform_quant_entropy_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    monochrome: bool,
    single_picture: bool,
) -> Result<SequenceTqEntropyConfig> {
    sr.in_struct("sequence_transform_quant_entropy_config", Some("5.4.8"), |sr| {
        let mut c = SequenceTqEntropyConfig::default();
        sr_flags! { sr, c; enable_fsc }
        sr_flag_or! { sr, c.enable_idtx_intra, !c.enable_fsc, "enable_fsc", true }
        sr_flags! { sr, c; enable_intra_ist, enable_inter_ist }
        sr_flag_or! { sr, c.enable_chroma_dctonly, !monochrome, "monochrome", false }
        sr_flag_or! { sr, c.enable_inter_ddt, !single_picture, "single_picture_header_flag", false }
        sr_flags! { sr, c; reduced_tx_part_set }
        sr_flag_or! { sr, c.enable_cctx, !monochrome, "monochrome", false }
        sr_flags! { sr, c; enable_tcq }
        sr_flag_or! { sr, c.choose_tcq_per_frame, c.enable_tcq && !single_picture, "!(enable_tcq && !single_picture_header_flag)", false }
        sr_flag_or! { sr, c.enable_parity_hiding, !c.enable_tcq || c.choose_tcq_per_frame, "enable_tcq && !choose_tcq_per_frame", false }
        if single_picture {
            sr.inferred_bool("enable_avg_cdf", "single_picture_header_flag", true);
            sr.inferred_u64("avg_cdf_type", "single_picture_header_flag", 1);
            (c.enable_avg_cdf, c.avg_cdf_type) = (true, 1);
        } else {
            sr_flags!(sr, c; enable_avg_cdf);
            c.avg_cdf_type = sr.read_bits_u8_or(c.enable_avg_cdf, "avg_cdf_type", 1, "!enable_avg_cdf", 0)?;
        }
        sr_flag_or!(sr, c.separate_uv_delta_q, !monochrome, "monochrome", false);
        sr_flags!(sr, c; equal_ac_dc_q);
        if !c.equal_ac_dc_q {
            sr_u8!(sr, c.base_y_dc_delta_q, 5);
            sr_flags!(sr, c; y_dc_delta_q_enabled);
        } else {
            sr.inferred_u64("base_y_dc_delta_q", "equal_ac_dc_q", 0);
            sr.inferred_bool("y_dc_delta_q_enabled", "equal_ac_dc_q", false);
        }
        if !monochrome {
            if !c.equal_ac_dc_q {
                sr_u8!(sr, c.base_uv_dc_delta_q, 5);
                sr_flags!(sr, c; uv_dc_delta_q_enabled);
            }
            sr_u8!(sr, c.base_uv_ac_delta_q, 5);
            sr_flags!(sr, c; uv_ac_delta_q_enabled);
            if c.equal_ac_dc_q {
                c.base_uv_dc_delta_q = c.base_uv_ac_delta_q;
                sr.inferred_u64("base_uv_dc_delta_q", "equal_ac_dc_q", u64::from(c.base_uv_dc_delta_q));
            }
        }
        Ok(c)
    })
}
pub(crate) fn parse_sequence_filter_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    single_picture: bool,
    seq_sb_size: SuperblockSize,
) -> Result<SequenceFilterConfig> {
    sr.in_struct("sequence_filter_config", Some("5.4.10"), |sr| {
        let mut c = SequenceFilterConfig::default();
        sr_flags! { sr, c; disable_loopfilters_across_tiles, enable_cdef, enable_gdf }
        sr_flag_or! { sr, c.gdf_unit_matches_sb_size, c.enable_gdf && seq_sb_size == SuperblockSize::Block64x64, "!(enable_gdf && SeqSbSize == BLOCK_64X64)", false }
        sr_flags! { sr, c; enable_restoration }
        c.lr_uv_pc_wiener_disabled = c.enable_restoration;
        if c.enable_restoration {
            c.lr_pc_wiener_disabled = sr.read_flag("lr_tools_disable[0][RESTORE_PC_WIENER]")?;
            c.lr_wiener_nonsep_disabled = sr.read_flag("lr_tools_disable[0][RESTORE_WIENER_NONSEP]")?;
            sr_flags!(sr, c; lr_tools_uv_present);
            c.lr_uv_wiener_nonsep_disabled = sr.read_flag_or(
                c.lr_tools_uv_present,
                "lr_tools_disable[1][RESTORE_WIENER_NONSEP]",
                "!lr_tools_uv_present",
                c.lr_wiener_nonsep_disabled,
            )?;
        }
        sr_flags!(sr, c; enable_ccso);
        sr_flag_or!(sr, c.ccso_unit_matches_sb_size, c.enable_ccso, "!enable_ccso", false);
        c.cdef_on_skip_txfm = if single_picture {
            sr.absent("cdef_on_skip_txfm_always_on", "single_picture_header_flag");
            CdefOnSkipTxfm::Adaptive
        } else {
            read_two_flag_mode(
                sr,
                "cdef_on_skip_txfm_always_on",
                "cdef_on_skip_txfm_disabled",
                CdefOnSkipTxfm::AlwaysOn,
                CdefOnSkipTxfm::Disabled,
                CdefOnSkipTxfm::Adaptive,
            )?
        };
        sr_u8!(sr, c.df_par_bits_minus_2, 2);
        Ok(c)
    })
}
pub(crate) fn parse_sequence_tile_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    tile_params_input: TileParamsInput,
    previous: Option<&SequenceTileConfig>,
) -> Result<SequenceTileConfig> {
    sr.in_struct("sequence_tile_config", Some("5.4.2"), |sr| {
        if !sr.read_flag("seq_tile_info_present_flag")? {
            sr.absent("allow_tile_info_change", "!seq_tile_info_present_flag");
            return Ok(SequenceTileConfig::default());
        }
        let allow_tile_info_change = sr.read_flag("allow_tile_info_change")?;
        let (params, cols, rows) = match parse_tile_layout_with_reader(sr, tile_params_input) {
            Ok(l) => (Some(l.params), l.sb_col_starts, l.sb_row_starts),
            Err(Error::Unimplemented { .. }) => (
                None,
                crate::tile::TileStarts::default(),
                crate::tile::TileStarts::default(),
            ),
            Err(e) => return Err(e),
        };
        let starts = |v: &[u32], prior: Option<&std::sync::Arc<[u32]>>| {
            prior
                .filter(|old| old.as_ref() == v)
                .cloned()
                .unwrap_or_else(|| std::sync::Arc::from(v))
        };
        Ok(SequenceTileConfig {
            seq_tile_info_present_flag: true,
            allow_tile_info_change: Some(allow_tile_info_change),
            params,
            seq_sb_col_starts: starts(&cols, previous.map(|p| &p.seq_sb_col_starts)),
            seq_sb_row_starts: starts(&rows, previous.map(|p| &p.seq_sb_row_starts)),
        })
    })
}
