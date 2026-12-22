// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header loop-restoration and CCSO parameters (AV2 v1.0.0 § 5.18.7.11–12).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::frame::size::ceil_log2;
use crate::headers::sequence::{
    ChromaFormatIdc, SequenceFilterConfig, SequenceHeader, SuperblockSize,
};
use crate::syntax::{SyntaxObserver, SyntaxReader};
mod wienerns;
pub(crate) use wienerns::MAX_WIENER_DICTIONARY_SLOTS;
use wienerns::parse_frame_wiener_ns_filter;
#[cfg(any(test, feature = "bitstream-writer"))]
pub use wienerns::write_frame_wiener_ns_filter;
pub use wienerns::{
    MAX_WIENER_NS_CLASSES, WienerNsCoeffs, WienerNsFrameFilterBank, WienerNsFrameFilterClass,
    wiener_ns_coeff_range, wiener_ns_tap_present,
};
/// `RESTORATION_TILESIZE_MAX` (AV2 § 3).
pub const RESTORATION_TILESIZE_MAX: u32 = 512;
const RESTORE_SWITCHABLE_TYPES: usize = 3;
/// Maximum `NumPlanes` (Y, U, V) for loop-restoration scratch.
pub const MAX_LR_PLANES: usize = 3;
/// Planes a `ccso_params()` payload may carry.
pub const MAX_CCSO_PLANES: usize = 3;
/// `Decode_Num_Filter_Classes[8]` (AV2 § 5.18.7.11).
pub const DECODE_NUM_FILTER_CLASSES: [u8; 8] = [1, 2, 3, 4, 6, 8, 12, 16];
/// `CCSO_INPUT_INTERVAL` (AV2 § 3).
pub const CCSO_INPUT_INTERVAL: u32 = 3;
/// `CCSO_BAND_NUM` (AV2 § 3).
pub const CCSO_BAND_NUM: u32 = 64;
/// Maximum `ccso_offset_idx` entries coded by § 5.18.7.12.
pub const MAX_CCSO_OFFSETS: usize = 128;
/// One plane's `ccso_offset_idx` table, held inline.
pub type CcsoOffsets = crate::tile::InlineVec<u8, MAX_CCSO_OFFSETS>;
/// Retained frame-level Wiener-NS filter taps for one reference slot, per plane.
pub type SlotFrameFilterTaps = [crate::tile::InlineVec<WienerNsCoeffs, MAX_WIENER_NS_CLASSES>; 3];
const CCSO_QUANT_SZ: [[u16; 4]; 4] = [
    [16, 8, 32, 0],
    [56, 40, 64, 128],
    [48, 24, 96, 192],
    [80, 112, 160, 256],
];
/// `quantStep = CCSO_Quant_Sz[scale_idx][quant_idx]` (AV2 § 5.18.7.12).
pub fn ccso_quant_step(scale_idx: u8, quant_idx: u8) -> u16 {
    CCSO_QUANT_SZ
        .get(usize::from(scale_idx))
        .and_then(|r| r.get(usize::from(quant_idx)))
        .copied()
        .unwrap_or(0)
}
pub_enums! {
    /// `FrameRestorationType[plane]` (AV2 § 5.18.7.11).
    #[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FrameRestorationType {
        /// `RESTORE_NONE`: no filter.
        #[default] None,
        /// `RESTORE_PC_WIENER`: fixed filters that the sample classes select.
        PcWiener,
        /// `RESTORE_WIENER_NONSEP`: filters with signaled coefficients.
        WienerNonsep,
        /// `RESTORE_SWITCHABLE`: each restoration unit selects its type.
        Switchable,
    }
}
enum_labels! {
    /// Returns a stable snake-case label.
    FrameRestorationType.label {
        Self::None => "restore_none", Self::PcWiener => "restore_pc_wiener",
        Self::WienerNonsep => "restore_wiener_nonsep", Self::Switchable => "restore_switchable",
    }
}
impl FrameRestorationType {
    const fn from_tool(tool: u8) -> Self {
        match tool {
            1 => Self::PcWiener,
            2 => Self::WienerNonsep,
            3 => Self::Switchable,
            _ => Self::None,
        }
    }
    #[cfg(any(test, feature = "bitstream-writer"))]
    #[doc(hidden)]
    pub const fn to_tool(self) -> u8 {
        self as u8
    }
}
pub_structs! {
    /// Frame geometry inputs for `lr_params()` (§ 5.18.7.11).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct LrGeometry {
        /// Superblock size of the frame.
        pub sb_size: SuperblockSize,
        /// 1 when chroma has half the horizontal resolution, or 0.
        pub subsampling_x: u8,
        /// 1 when chroma has half the vertical resolution, or 0.
        pub subsampling_y: u8,
    }
    /// One plane's parsed `lr_params()` state (AV2 § 5.18.7.11).
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct LrPlaneParams {
        /// Filter types that the units of the plane can use.
        pub restoration_type: FrameRestorationType,
        /// The frame header supplies filters for all units of the plane.
        pub frame_filters_on: bool,
        /// `NumFilterClasses`; `None` for chroma or without frame filters.
        pub num_filter_classes: Option<u8>,
        /// Signaled or copied filters; `None` when they are not available.
        pub frame_filter_bank: Option<WienerNsFrameFilterBank>,
        /// Index in `ref_frame_idx` of the frame that supplies the filters; `None` for signaled filters.
        pub rst_ref_pic_idx: Option<u8>,
    }
    /// Parsed `lr_params()` (AV2 § 5.18.7.11).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct LrParams {
        /// `UsesLr`: at least one plane uses restoration.
        pub uses_lr: bool,
        /// One entry for each plane; empty when the sequence or a lossless frame disables restoration.
        pub planes: crate::tile::InlineVec<LrPlaneParams, MAX_LR_PLANES>,
        /// `LoopRestorationSize` for Y, U and V in samples.
        pub loop_restoration_size: [u32; 3],
    }
    /// One plane's parsed `ccso_params()` state (AV2 § 5.18.7.12).
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.7.12")]
    pub struct CcsoPlaneParams {
        pub ccso_planes: bool, pub reuse_ccso: bool, pub sb_reuse_ccso: bool,
        pub ccso_ref_idx: Option<u32>, pub ccso_bo_only: Option<bool>,
        pub ccso_scale_idx: Option<u8>, pub ccso_quant_idx: Option<u8>,
        pub ccso_ext_filter: Option<u8>, pub ccso_edge_clf: Option<bool>,
        pub ccso_max_band_log2: Option<u8>, pub ccso_offset_idx: CcsoOffsets,
    }
    /// Parsed `ccso_params()` (AV2 § 5.18.7.12).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct CcsoParams {
        /// `None` when the sequence or a lossless frame disables CCSO.
        pub ccso_frame_flag: Option<bool>,
        /// One entry for each plane; empty when CCSO is off.
        pub planes: crate::tile::InlineVec<CcsoPlaneParams, MAX_CCSO_PLANES>,
    }
}
impl LrGeometry {
    /// Derives LR geometry from `sb_size` and `chroma` (AV2 § 6.4.1).
    pub const fn new(sb_size: SuperblockSize, chroma: ChromaFormatIdc) -> Self {
        let (sx, sy) = chroma.subsampling();
        Self {
            sb_size,
            subsampling_x: sx as u8,
            subsampling_y: sy as u8,
        }
    }
}
/// Parses `lr_params()` (AV2 § 5.18.7.11) on the intra path.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_lr_params(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
) -> Result<LrParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_lr_params_with_reader(sr, coded_lossless, num_planes, filter, geometry)
    })
}
pub(crate) fn parse_lr_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
) -> Result<LrParams> {
    parse_lr_params_for_inter_with_reader(
        sr,
        coded_lossless,
        num_planes,
        filter,
        geometry,
        0,
        [0; 3],
        &[&[], &[], &[]],
        &[],
        None,
    )
}
/// Parses `lr_params()` for a non-switch inter path with `NumTotalRefs` derived.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
#[expect(clippy::too_many_arguments, reason = "the inputs of the AV2 syntax")]
pub fn parse_lr_params_for_inter(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
    num_ref_frames: u32,
    reference_filter_counts: [usize; 3],
    reference_filter_taps: &[&[Option<&[i16]>]; 3],
    ref_frame_idx: &[u32],
    reference_state: Option<&super::ReferenceHeaderState>,
) -> Result<LrParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_lr_params_for_inter_with_reader(
            sr,
            coded_lossless,
            num_planes,
            filter,
            geometry,
            num_ref_frames,
            reference_filter_counts,
            reference_filter_taps,
            ref_frame_idx,
            reference_state,
        )
    })
}
#[expect(clippy::too_many_arguments, reason = "the inputs of the AV2 syntax")]
pub(crate) fn parse_lr_params_for_inter_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    num_planes: u8,
    filter: &SequenceFilterConfig,
    geometry: LrGeometry,
    num_ref_frames: u32,
    reference_filter_counts: [usize; 3],
    reference_filter_taps: &[&[Option<&[i16]>]; 3],
    ref_frame_idx: &[u32],
    reference_state: Option<&super::ReferenceHeaderState>,
) -> Result<LrParams> {
    sr.in_struct("lr_params", Some("5.18.7.11"), |sr| {
        if coded_lossless || !filter.enable_restoration {
            return Ok(LrParams {
                uses_lr: false,
                planes: crate::tile::InlineVec::default(),
                loop_restoration_size: default_restoration_size(geometry),
            });
        }
        let (mut uses_luma_lr, mut uses_chroma_lr) = (false, false);
        let mut planes = crate::tile::InlineVec::default();
        for plane in 0..usize::from(num_planes) {
            let (index_to_tool, n) = lr_plane_tool_table(filter, plane > 0);
            let plane_params = sr.in_loop_item("plane", plane, |sr| {
                let tool_index = sr.read_ns("tool_index", n)?;
                let restoration_type = FrameRestorationType::from_tool(
                    index_to_tool.get(tool_index as usize).copied().unwrap_or(0),
                );
                if restoration_type != FrameRestorationType::None {
                    *(if plane == 0 {
                        &mut uses_luma_lr
                    } else {
                        &mut uses_chroma_lr
                    }) = true;
                }
                let mut p = LrPlaneParams {
                    restoration_type,
                    ..LrPlaneParams::default()
                };
                if matches!(
                    restoration_type,
                    FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
                ) {
                    p.frame_filters_on = sr.read_flag("frame_filters_on")?;
                    if p.frame_filters_on {
                        if num_ref_frames > 0 && sr.read_flag("temporal_pred_flag")? {
                            let idx = if num_ref_frames > 1 {
                                sr.read_bits("rst_ref_pic_idx", ceil_log2(num_ref_frames))? as u8
                            } else {
                                0
                            };
                            p.rst_ref_pic_idx = Some(idx);
                        } else if plane == 0 {
                            let idx = sr.read_bits_u8("num_filter_classes_idx", 3)?;
                            p.num_filter_classes =
                                Some(DECODE_NUM_FILTER_CLASSES[usize::from(idx)]);
                        }
                    }
                }
                Ok(p)
            })?;
            planes.push(plane_params).ok_or(Error::Unimplemented {
                feature: "lr_params_plane_count",
            })?;
        }
        let max_sub = u32::from(geometry.subsampling_x.max(geometry.subsampling_y));
        let mut lr_size = [
            RESTORATION_TILESIZE_MAX >> 3,
            RESTORATION_TILESIZE_MAX >> (3 + max_sub),
            0,
        ];
        if uses_luma_lr {
            lr_size[0] = RESTORATION_TILESIZE_MAX
                >> read_lr_size_shift(
                    sr,
                    geometry.sb_size,
                    "lr_luma_use_half_size",
                    "lr_luma_use_max_size",
                    "lr_luma_use_quarter_size",
                )?;
        }
        if uses_chroma_lr {
            lr_size[1] = (RESTORATION_TILESIZE_MAX >> max_sub)
                >> read_lr_size_shift(
                    sr,
                    geometry.sb_size,
                    "lr_chroma_use_half_size",
                    "lr_chroma_use_max_size",
                    "lr_chroma_use_quarter_size",
                )?;
        }
        lr_size[2] = lr_size[1];
        for (plane, pp) in planes.iter_mut().enumerate() {
            if !pp.frame_filters_on {
                continue;
            }
            if let Some(ref_idx) = pp.rst_ref_pic_idx {
                copy_temporal_frame_filter(
                    pp,
                    plane,
                    usize::from(ref_idx),
                    ref_frame_idx,
                    reference_state,
                );
            } else {
                let classes = pp.num_filter_classes.unwrap_or(1);
                let num_ref = reference_filter_counts.get(plane).copied().unwrap_or(0);
                let taps = reference_filter_taps.get(plane).copied().unwrap_or(&[]);
                pp.frame_filter_bank = Some(sr.in_loop_item("plane", plane, |sr| {
                    parse_frame_wiener_ns_filter(sr, plane, classes, num_ref, taps, filter)
                })?);
            }
        }
        Ok(LrParams {
            uses_lr: uses_luma_lr || uses_chroma_lr,
            planes,
            loop_restoration_size: lr_size,
        })
    })
}
fn copy_temporal_frame_filter(
    pp: &mut LrPlaneParams,
    plane: usize,
    ref_index: usize,
    ref_frame_idx: &[u32],
    reference_state: Option<&super::ReferenceHeaderState>,
) {
    let Some(state) = reference_state else { return };
    let Some(slot) = ref_frame_idx
        .get(ref_index)
        .and_then(|&s| usize::try_from(s).ok())
    else {
        return;
    };
    let Some(facts) = state.valid_facts(slot) else {
        return;
    };
    let counts = facts.lr_frame_filter_class_counts;
    let ref_plane = if counts.get(plane).copied().unwrap_or(0) > 0 {
        plane
    } else if plane == 1 || plane == 2 {
        3 - plane
    } else {
        return;
    };
    let class_count = counts.get(ref_plane).copied().unwrap_or(0);
    if class_count == 0 {
        return;
    }
    if plane == 0 {
        pp.num_filter_classes = Some(class_count);
    }
    let n = usize::from(class_count);
    let Some(classes) = state
        .lr_filter_taps(slot)
        .and_then(|pl| pl.get(ref_plane))
        .filter(|cls| cls.len() >= n)
        .and_then(|cls| {
            crate::tile::InlineVec::from_iter_checked(cls.iter().take(n).enumerate().map(
                |(i, &coeffs)| WienerNsFrameFilterClass {
                    match_index: u8::try_from(i).unwrap_or_default(),
                    merged: true,
                    coeffs,
                    ..WienerNsFrameFilterClass::default()
                },
            ))
        })
    else {
        return;
    };
    pp.frame_filter_bank = Some(WienerNsFrameFilterBank { classes });
}
fn read_lr_size_shift<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    sb_size: SuperblockSize,
    half: &'static str,
    max: &'static str,
    quarter: &'static str,
) -> Result<u32> {
    if sr.read_flag(half)? {
        Ok(1)
    } else if sb_size == SuperblockSize::Block256x256 || sr.read_flag(max)? {
        Ok(0)
    } else if sb_size == SuperblockSize::Block128x128 || sr.read_flag(quarter)? {
        Ok(2)
    } else {
        Ok(3)
    }
}
/// Reconstructs the per-plane `indexToTool` selection table (AV2 § 5.18.7.11).
pub fn lr_plane_tool_table(
    filter: &SequenceFilterConfig,
    is_chroma: bool,
) -> ([u8; RESTORE_SWITCHABLE_TYPES + 1], u32) {
    let mut table = [0u8; RESTORE_SWITCHABLE_TYPES + 1];
    let mut count = 1usize;
    for i in 1..RESTORE_SWITCHABLE_TYPES {
        if !filter.lr_tool_disabled(is_chroma, i) {
            table[count] = i as u8;
            count += 1;
        }
    }
    table[count] = RESTORE_SWITCHABLE_TYPES as u8;
    (table, count as u32 + u32::from(count > 2))
}
/// Default `LoopRestorationSize` when restoration is disabled (AV2 § 5.18.7.11).
pub const fn default_restoration_size(geometry: LrGeometry) -> [u32; 3] {
    let max_sub = if geometry.subsampling_x > geometry.subsampling_y {
        geometry.subsampling_x as u32
    } else {
        geometry.subsampling_y as u32
    };
    let chroma = RESTORATION_TILESIZE_MAX >> (3 + max_sub);
    [RESTORATION_TILESIZE_MAX >> 3, chroma, chroma]
}
/// Parses `ccso_params()` (AV2 § 5.18.7.12) on the intra path.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
pub fn parse_ccso_params(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> Result<CcsoParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_ccso_params_with_reader(sr, coded_lossless, seq)
    })
}
pub(crate) fn parse_ccso_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
) -> Result<CcsoParams> {
    parse_ccso_params_with_references(sr, coded_lossless, seq, None)
}
#[cfg(test)]
pub(super) fn parse_ccso_params_for_inter(
    reader: &mut BitReader<'_>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    num_ref_frames: u32,
) -> Result<CcsoParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_ccso_params_for_inter_with_reader(sr, coded_lossless, seq, num_ref_frames)
    })
}
pub(super) fn parse_ccso_params_for_inter_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    num_ref_frames: u32,
) -> Result<CcsoParams> {
    parse_ccso_params_with_references(sr, coded_lossless, seq, Some(num_ref_frames))
}
fn parse_ccso_params_with_references<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
    seq: &SequenceHeader,
    inter_num_ref_frames: Option<u32>,
) -> Result<CcsoParams> {
    let filter = &seq.filter;
    let num_planes = seq.num_planes();
    sr.in_struct("ccso_params", Some("5.18.7.12"), |sr| {
        if coded_lossless || !filter.enable_ccso {
            return Ok(CcsoParams {
                ccso_frame_flag: None,
                planes: crate::tile::InlineVec::default(),
            });
        }
        let flag = sr.read_flag_or(
            !seq.general.single_picture_header_flag,
            "ccso_frame_flag",
            "single_picture_header_flag",
            true,
        )?;
        if !flag {
            return Ok(CcsoParams {
                ccso_frame_flag: Some(false),
                planes: crate::tile::InlineVec::default(),
            });
        }
        let mut planes = crate::tile::InlineVec::default();
        for plane in 0..usize::from(num_planes) {
            let pp = sr.in_loop_item("plane", plane, |sr| {
                let ccso_planes = sr.read_flag("ccso_planes")?;
                let mut p = CcsoPlaneParams {
                    ccso_planes,
                    ..Default::default()
                };
                if !ccso_planes {
                    return Ok(p);
                }
                if let Some(nref) = inter_num_ref_frames {
                    sr_flags!(sr, p; reuse_ccso, sb_reuse_ccso);
                    if p.reuse_ccso || p.sb_reuse_ccso {
                        p.ccso_ref_idx = Some(if nref > 1 {
                            sr.read_bits("ccso_ref_idx", ceil_log2(nref))?
                        } else {
                            sr.inferred_u64("ccso_ref_idx", "NumTotalRefs <= 1", 0);
                            0
                        });
                    }
                    if p.reuse_ccso {
                        return Ok(p);
                    }
                }
                let bo = sr.read_flag("ccso_bo_only")?;
                let scale = sr.read_bits_u8("ccso_scale_idx", 2)?;
                let (quant, ext, edge) = if bo {
                    sr.inferred_u64s(
                        "ccso_bo_only",
                        &[("ccso_quant_idx", 0), ("ccso_ext_filter", 0)],
                    );
                    sr.inferred_bool("ccso_edge_clf", "ccso_bo_only", false);
                    (0u8, 0u8, false)
                } else {
                    let q = sr.read_bits_u8("ccso_quant_idx", 2)?;
                    let e = sr.read_bits_u8("ccso_ext_filter", 3)?;
                    let edge = sr.read_flag_or(
                        ccso_quant_step(scale, q) != 0,
                        "ccso_edge_clf",
                        "quantStep == 0",
                        false,
                    )?;
                    (q, e, edge)
                };
                let band_log2 = sr.read_bits_u8("ccso_max_band_log2", 2 + u32::from(bo))?;
                let max_edge = if bo {
                    1u32
                } else {
                    CCSO_INPUT_INTERVAL - u32::from(edge)
                };
                for idx in 0..(max_edge * max_edge * (1u32 << u32::from(band_log2))) as usize {
                    let val =
                        sr.in_loop_item("offset", idx, |sr| sr.read_tu("ccso_offset_idx", 7))?;
                    p.ccso_offset_idx
                        .push(val as u8)
                        .ok_or(Error::Unimplemented {
                            feature: "ccso_offset_idx_count",
                        })?;
                }
                (
                    p.ccso_bo_only,
                    p.ccso_scale_idx,
                    p.ccso_quant_idx,
                    p.ccso_ext_filter,
                    p.ccso_edge_clf,
                    p.ccso_max_band_log2,
                ) = (
                    Some(bo),
                    Some(scale),
                    Some(quant),
                    Some(ext),
                    Some(edge),
                    Some(band_log2),
                );
                Ok(p)
            })?;
            planes.push(pp).ok_or(Error::Unimplemented {
                feature: "ccso_params_plane_count",
            })?;
        }
        Ok(CcsoParams {
            ccso_frame_flag: Some(true),
            planes,
        })
    })
}
#[cfg(test)]
mod tests {
    use super::super::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
    use super::*;
    use crate::test_bits::{bits_bytes, parse_bits, reader_at_zero, tbits};
    use crate::test_support::base_seq;
    fn lr_cfg(no_luma_pc: bool) -> SequenceFilterConfig {
        SequenceFilterConfig {
            enable_restoration: true,
            lr_pc_wiener_disabled: no_luma_pc,
            lr_uv_pc_wiener_disabled: true,
            ..SequenceFilterConfig::default()
        }
    }
    fn geom_128() -> LrGeometry {
        LrGeometry::new(SuperblockSize::Block128x128, ChromaFormatIdc::Yuv420)
    }
    fn slot_taps(planes: [&[&[i16]]; 3]) -> SlotFrameFilterTaps {
        planes.map(|classes| {
            let mut bank = crate::tile::InlineVec::default();
            bank.extend_within(classes.iter().map(|coeffs| {
                let mut c = WienerNsCoeffs::default();
                c.extend_within(coeffs.iter().copied());
                c
            }));
            bank
        })
    }
    #[test]
    fn lr_frame_filters_on_parses_wienerns_bank() {
        let p = parse_bits(
            |b| tbits! { b; ns(1, 2), bit(1), f(1, 3), ns(0, 2), ns(0, 2), raw("1011") },
            |r| parse_lr_params(r, false, 3, &lr_cfg(true), geom_128()),
        )
        .unwrap();
        let bank = p.planes[0].frame_filter_bank.as_ref().unwrap();
        assert_eq!(
            (
                p.planes[0].restoration_type,
                p.planes[0].frame_filters_on,
                p.planes[0].num_filter_classes,
                p.uses_lr,
                p.loop_restoration_size[0],
                bank.classes.len(),
                bank.classes[0].match_index,
                bank.classes[1].match_index
            ),
            (
                FrameRestorationType::WienerNonsep,
                true,
                Some(2),
                true,
                256,
                2,
                0,
                1
            )
        );
        assert!(
            bank.classes
                .iter()
                .all(|c| c.merged && c.coeffs.as_ref() == [0; 16].as_slice())
        );
    }
    #[test]
    fn frame_restoration_lr_modes_temporal_and_eof_cases() {
        let mut r = reader_at_zero(&[]);
        let p = parse_lr_params(&mut r, true, 3, &lr_cfg(false), geom_128()).unwrap();
        assert!(!p.uses_lr && p.planes.is_empty() && r.consumed_bits() == 0);
        let mut off = lr_cfg(false);
        off.enable_restoration = false;
        let mut r = reader_at_zero(&[]);
        assert!(
            !parse_lr_params(&mut r, false, 3, &off, geom_128())
                .unwrap()
                .uses_lr
                && r.consumed_bits() == 0
        );
        let p = parse_bits(
            |b| tbits! { b; ns(0, 4), ns(0, 2), ns(0, 2) },
            |r| parse_lr_params(r, false, 3, &lr_cfg(false), geom_128()),
        )
        .unwrap();
        assert_eq!(
            (p.uses_lr, p.planes.len(), p.loop_restoration_size),
            (false, 3, [64, 32, 32])
        );
        assert!(p.planes.iter().all(|pl| pl.restoration_type == FrameRestorationType::None && !pl.frame_filters_on));
        let p = parse_bits(
            |b| tbits! { b; ns(1, 4), ns(0, 2), ns(0, 2), bit(1) },
            |r| parse_lr_params(r, false, 3, &lr_cfg(false), geom_128()),
        )
        .unwrap();
        assert_eq!(
            (
                p.uses_lr,
                p.planes[0].restoration_type,
                p.planes[0].frame_filters_on,
                p.loop_restoration_size[0]
            ),
            (true, FrameRestorationType::PcWiener, false, 256)
        );
        let p = parse_bits(
            |b| tbits! { b; ns(1, 2), raw("10"), f(1, 3), ns(0, 2), ns(0, 2), raw("1011") },
            |r| {
                parse_lr_params_for_inter(
                    r,
                    false,
                    3,
                    &lr_cfg(true),
                    geom_128(),
                    1,
                    [0; 3],
                    &[&[], &[], &[]],
                    &[0],
                    None,
                )
            },
        )
        .unwrap();
        assert_eq!(
            (
                p.planes[0].frame_filters_on,
                p.planes[0].num_filter_classes,
                p.planes[0].frame_filter_bank.is_some()
            ),
            (true, Some(2), true)
        );
        assert!(matches!(
            parse_bits(
                |b| tbits! { b; ns(1, 2), raw("10"), f(0, 3), ns(0, 2), ns(0, 2), raw("11") },
                |r| parse_lr_params_for_inter(
                    r,
                    false,
                    3,
                    &lr_cfg(true),
                    geom_128(),
                    1,
                    [1, 0, 0],
                    &[&[None], &[], &[]],
                    &[0],
                    None
                )
            ),
            Err(Error::Unimplemented {
                feature: "lr_temporal_reference_filter_match"
            })
        ));
        let mut st = ReferenceHeaderState::empty(2);
        for (slot, counts) in [(0, [1, 0, 0]), (1, [2, 0, 0])] {
            let mut f = RefSlotFacts::minimal(64, 64, slot as u32);
            f.lr_frame_filter_class_counts = counts;
            st.slots[slot] = RefSlotState::Valid(f);
        }
        st.lr_frame_filter_taps = Some(std::sync::Arc::from([
            slot_taps([&[&[1; 16]], &[], &[]]),
            slot_taps([&[&[3; 16], &[7; 16]], &[], &[]]),
        ]));
        let p = parse_bits(
            |b| tbits! { b; ns(1, 2), raw("11"), f(1, 1), ns(0, 2), ns(0, 2), bit(1) },
            |r| {
                parse_lr_params_for_inter(
                    r,
                    false,
                    3,
                    &lr_cfg(true),
                    geom_128(),
                    2,
                    [0; 3],
                    &[&[], &[], &[]],
                    &[0, 1],
                    Some(&st),
                )
            },
        )
        .unwrap();
        let bank = p.planes[0].frame_filter_bank.as_ref().unwrap();
        assert_eq!(
            (
                p.planes[0].frame_filters_on,
                p.planes[0].num_filter_classes,
                bank.classes[0].coeffs.as_ref(),
                bank.classes[1].coeffs.as_ref()
            ),
            (true, Some(2), [3; 16].as_slice(), [7; 16].as_slice())
        );
        let mut st_alt = ReferenceHeaderState::empty(1);
        let mut f = RefSlotFacts::minimal(64, 64, 0);
        f.lr_frame_filter_class_counts = [2, 0, 1];
        st_alt.slots[0] = RefSlotState::Valid(f);
        st_alt.lr_frame_filter_taps =
            Some(std::sync::Arc::from([slot_taps([&[], &[], &[&[9; 8]]])]));
        let (mut chroma, mut luma) = (
            LrPlaneParams {
                restoration_type: FrameRestorationType::WienerNonsep,
                frame_filters_on: true,
                ..Default::default()
            },
            LrPlaneParams {
                restoration_type: FrameRestorationType::WienerNonsep,
                frame_filters_on: true,
                ..Default::default()
            },
        );
        copy_temporal_frame_filter(&mut chroma, 1, 0, &[0], Some(&st_alt));
        copy_temporal_frame_filter(&mut luma, 0, 0, &[0], Some(&st_alt));
        assert_eq!(
            (
                chroma.frame_filter_bank.as_ref().unwrap().classes[0]
                    .coeffs
                    .as_ref(),
                luma.num_filter_classes,
                luma.frame_filter_bank.is_none()
            ),
            ([9; 8].as_slice(), Some(2), true)
        );
        assert!(matches!(
            parse_lr_params(
                &mut reader_at_zero(&[]),
                false,
                3,
                &lr_cfg(false),
                geom_128()
            ),
            Err(Error::UnexpectedEof { .. })
        ));
        let g256 = LrGeometry::new(SuperblockSize::Block256x256, ChromaFormatIdc::Yuv420);
        assert_eq!(
            parse_bits(
                |b| tbits! { b; ns(1, 4), ns(0, 2), ns(0, 2), bit(0) },
                |r| parse_lr_params(r, false, 3, &lr_cfg(false), g256)
            )
            .unwrap()
            .loop_restoration_size[0],
            512
        );
        let gmono = LrGeometry::new(SuperblockSize::Block128x128, ChromaFormatIdc::Monochrome);
        assert_eq!(
            parse_bits(
                |b| b.ns(0, 4),
                |r| parse_lr_params(r, false, 1, &lr_cfg(false), gmono)
            )
            .unwrap()
            .planes
            .len(),
            1
        );
    }
    #[test]
    fn ccso_unit_cases() {
        let mut seq = base_seq();
        seq.filter.enable_ccso = true;
        let mut no_ccso = seq.clone();
        no_ccso.filter.enable_ccso = false;
        let mut sp = seq.clone();
        sp.general.single_picture_header_flag = true;
        assert_eq!(
            parse_ccso_params(&mut reader_at_zero(&[]), true, &seq)
                .unwrap()
                .ccso_frame_flag,
            None
        );
        assert_eq!(
            parse_ccso_params(&mut reader_at_zero(&[]), false, &no_ccso)
                .unwrap()
                .ccso_frame_flag,
            None
        );
        assert_eq!(
            parse_bits(|b| b.bit(0), |r| parse_ccso_params(r, false, &seq))
                .unwrap()
                .ccso_frame_flag,
            Some(false)
        );
        assert_eq!(
            parse_bits(|b| b.raw("000"), |r| parse_ccso_params(r, false, &sp))
                .unwrap()
                .ccso_frame_flag,
            Some(true)
        );
        assert_eq!(parse_bits(|b| tbits! { b; raw("111"), f(0, 2), f(2, 3), tu(0, 7), tu(1, 7), tu(2, 7), tu(7, 7), raw("00") }, |r| parse_ccso_params(r, false, &seq)).unwrap().planes[0].ccso_offset_idx[..], [0, 1, 2, 7]);
        assert!(
            !parse_bits(
                |b| tbits! { b; raw("11001"), f(1, 2), f(0, 3), tu(2, 7), raw("00") },
                |r| parse_ccso_params_for_inter(r, false, &seq, 1)
            )
            .unwrap()
            .planes[0]
                .reuse_ccso
        );
        let p = parse_bits(
            |b| b.raw("111000"),
            |r| parse_ccso_params_for_inter(r, false, &seq, 1),
        )
        .unwrap();
        assert_eq!(
            (
                p.planes[0].reuse_ccso,
                p.planes[0].sb_reuse_ccso,
                p.planes[0].ccso_ref_idx
            ),
            (true, false, Some(0))
        );
        let p = parse_bits(
            |b| tbits! { b; raw("1111"), f(2, 2), raw("00") },
            |r| parse_ccso_params_for_inter(r, false, &seq, 3),
        )
        .unwrap();
        assert_eq!(
            (p.planes[0].sb_reuse_ccso, p.planes[0].ccso_ref_idx),
            (true, Some(2))
        );
        let mut exp_bits = 0u64;
        let d_ext = bits_bytes(|b| {
            tbits! { b; raw("110"), f(0, 2), f(0, 2), f(1, 3), bit(1), f(0, 2) }
            for _ in 0..4 {
                b.tu(0, 7);
            }
            b.raw("00");
            exp_bits = b.bit_len() as u64;
        });
        let mut r = reader_at_zero(&d_ext);
        let p = parse_ccso_params(&mut r, false, &seq).unwrap();
        assert_eq!(
            (
                p.planes[0].ccso_ext_filter,
                p.planes[0].ccso_edge_clf,
                p.planes[0].ccso_offset_idx.len(),
                r.consumed_bits()
            ),
            (Some(1), Some(true), 4, exp_bits)
        );
        let p = parse_bits(
            |b| {
                tbits! { b; raw("110"), f(0, 2), f(3, 2), f(0, 3), f(0, 2) }
                for _ in 0..9 {
                    b.tu(0, 7);
                }
                b.raw("00");
            },
            |r| parse_ccso_params(r, false, &seq),
        )
        .unwrap();
        assert_eq!(
            (p.planes[0].ccso_edge_clf, &p.planes[0].ccso_offset_idx[..]),
            (Some(false), [0u8; 9].as_slice())
        );
        assert!(matches!(
            parse_ccso_params(&mut reader_at_zero(&[]), false, &seq),
            Err(Error::UnexpectedEof { .. })
        ));
        let d_eof = bits_bytes(|b| tbits! { b; f(0, 3), raw("11110") });
        let mut r = reader_at_zero(&d_eof);
        r.read_bits(3).unwrap();
        assert!(matches!(
            parse_ccso_params_for_inter(&mut r, false, &seq, 3),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::sequence::{ChromaFormatIdc, SuperblockSize};
    use crate::test_bits::reader_at_zero;
    use crate::test_support::base_seq;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn restoration_parsers_never_panic(
            data in proptest::collection::vec(any::<u8>(), 0..256),
            flags in any::<(bool, bool, bool, bool, bool, bool, bool)>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            sb_size in prop_oneof![Just(SuperblockSize::Block64x64), Just(SuperblockSize::Block128x128), Just(SuperblockSize::Block256x256)],
            chroma in prop_oneof![Just(ChromaFormatIdc::Yuv420), Just(ChromaFormatIdc::Monochrome), Just(ChromaFormatIdc::Yuv444), Just(ChromaFormatIdc::Yuv422)],
        ) {
            let (lossless, enable_lr, no_pc, no_ns, no_uv_ns, enable_ccso, sp) = flags;
            let filter = SequenceFilterConfig {
                enable_restoration: enable_lr, lr_pc_wiener_disabled: no_pc,
                lr_wiener_nonsep_disabled: no_ns, lr_uv_pc_wiener_disabled: enable_lr,
                lr_uv_wiener_nonsep_disabled: no_uv_ns, ..SequenceFilterConfig::default()
            };
            let _ = parse_lr_params(&mut reader_at_zero(&data), lossless, num_planes, &filter, LrGeometry::new(sb_size, chroma));
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = sp;
            seq.general.chroma_format_idc = chroma;
            seq.filter.enable_ccso = enable_ccso;
            let _ = parse_ccso_params(&mut reader_at_zero(&data), lossless, &seq);
        }
    }
}
