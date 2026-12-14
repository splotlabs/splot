// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header loop-restoration and CCSO parameters (AV2 v1.0.0 § 5.18.7.11–12, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-11`).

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

/// `RESTORATION_TILESIZE_MAX` (AV2 v1.0.0 § 3, `docs/spec/av2/1.0.0/03-symbols.md`): maximum size of a loop-restoration tile. Exposed `pub(crate)` so the § 5.18.7.11 writer (`crate::write::frame_restoration`) can reproduce the same size-signaling base.
pub const RESTORATION_TILESIZE_MAX: u32 = 512;

const RESTORE_SWITCHABLE_TYPES: usize = 3;

/// Maximum `NumPlanes` (Y, U, V); bounds the per-plane loop-restoration scratch.
pub const MAX_LR_PLANES: usize = 3;

/// Planes a `ccso_params()` payload may carry.
pub const MAX_CCSO_PLANES: usize = 3;

/// `Decode_Num_Filter_Classes[8]` (AV2 § 5.18.7.11, mirror :7410): maps the f(3) `num_filter_classes_idx` to `NumFilterClasses`.
pub const DECODE_NUM_FILTER_CLASSES: [u8; 8] = [1, 2, 3, 4, 6, 8, 12, 16];

/// `CCSO_INPUT_INTERVAL` (AV2 § 3): number of CCSO edge classes (mirror :7572). Exposed `pub(crate)` so the § 5.18.7.12 writer (`crate::write::frame_restoration`) re-derives the same `maxEdgeInterval`.
pub const CCSO_INPUT_INTERVAL: u32 = 3;

/// `CCSO_BAND_NUM` (AV2 § 3): maximum number of bands allowed in CCSO.
pub const CCSO_BAND_NUM: u32 = 64;

/// The longest `ccso_offset_idx` table the § 5.18.7.12 syntax can code: `f(3)` lets `ccso_bo_only` reach `maxBand = 1 << 7` with `maxEdgeInterval = 1`.
pub const MAX_CCSO_OFFSETS: usize = 128;

/// One plane's `ccso_offset_idx` table, held inline.
pub type CcsoOffsets = crate::tile::InlineVec<u8, MAX_CCSO_OFFSETS>;

const CCSO_QUANT_SZ: [[u16; 4]; 4] = [
    [16, 8, 32, 0],
    [56, 40, 64, 128],
    [48, 24, 96, 192],
    [80, 112, 160, 256],
];

/// `quantStep = CCSO_Quant_Sz[scale_idx][quant_idx]` (AV2 § 5.18.7.12, mirror :7552), the CCSO quantization step. A step of `0` suppresses the `ccso_edge_clf` read. Out-of-range indices (which the f(2) reads can never produce in-band) map to `0` rather than panicking. Shared with the § 5.18.7.12 writer (`crate::write::frame_restoration`) so the edge-clf-suppression derivation never drifts between parser and writer.
pub fn ccso_quant_step(scale_idx: u8, quant_idx: u8) -> u16 {
    CCSO_QUANT_SZ
        .get(usize::from(scale_idx))
        .and_then(|row| row.get(usize::from(quant_idx)))
        .copied()
        .unwrap_or(0)
}

/// `FrameRestorationType[plane]` (AV2 § 5.18.7.11 / § 6.17.7.7, mirror semantics :5680-5688): the loop-restoration tool selected for a plane.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameRestorationType {
    /// `RESTORE_NONE` (0).
    #[default]
    None,
    /// `RESTORE_PC_WIENER` (1).
    PcWiener,
    /// `RESTORE_WIENER_NONSEP` (2).
    WienerNonsep,
    /// `RESTORE_SWITCHABLE` (3).
    Switchable,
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
    #[must_use]
    pub const fn to_tool(self) -> u8 {
        match self {
            Self::None => 0,
            Self::PcWiener => 1,
            Self::WienerNonsep => 2,
            Self::Switchable => 3,
        }
    }

    /// Returns a stable snake-case label for tools and JSON output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "restore_none",
            Self::PcWiener => "restore_pc_wiener",
            Self::WienerNonsep => "restore_wiener_nonsep",
            Self::Switchable => "restore_switchable",
        }
    }
}

/// Frame geometry inputs `lr_params()` consumes for the per-plane size signaling (§ 5.18.7.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LrGeometry {
    /// The frame `SbSize` (§ 5.18.2): selects the `BLOCK_256X256` / `BLOCK_128X128` arms of the luma/chroma size signaling.
    pub sb_size: SuperblockSize,
    /// `SubsamplingX` (§ 6.4.1): part of `Max(SubsamplingX, SubsamplingY)` for the chroma `LoopRestorationSize`.
    pub subsampling_x: u8,
    /// `SubsamplingY` (§ 6.4.1).
    pub subsampling_y: u8,
}

/// Retained frame-level Wiener-NS filter taps for one reference slot, per plane, from the decoder's § 7.23 reference buffer.
pub type SlotFrameFilterTaps = [crate::tile::InlineVec<WienerNsCoeffs, MAX_WIENER_NS_CLASSES>; 3];

impl LrGeometry {
    /// Derives the geometry from the frame `SbSize` and the sequence `chroma_format_idc` (AV2 § 6.4.1, mirror :340-346).
    #[must_use]
    pub const fn new(sb_size: SuperblockSize, chroma: ChromaFormatIdc) -> Self {
        let (subsampling_x, subsampling_y) = chroma.subsampling();
        Self {
            sb_size,
            subsampling_x: subsampling_x as u8,
            subsampling_y: subsampling_y as u8,
        }
    }
}

/// One plane's parsed `lr_params()` per-plane state (AV2 § 5.18.7.11).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LrPlaneParams {
    /// `FrameRestorationType[plane]` (selected via `tool_index ns(n)`).
    pub restoration_type: FrameRestorationType,
    /// `frame_filters_on[plane]`: whether the plane signals a frame-level Wiener filter.
    pub frame_filters_on: bool,
    /// `NumFilterClasses` derived from `num_filter_classes_idx` for a locally coded bank, or copied from the selected temporal reference; `None` when not available.
    pub num_filter_classes: Option<u8>,
    /// Resolved frame-level `FrameLrWienerNs[plane]` bank, either parsed by `read_wienerns_filter(plane, 0, 0, 1)` (§ 5.20.10.6) or copied from the selected reference frame by the § 5.18.7.11 temporal-prediction arm.
    pub frame_filter_bank: Option<WienerNsFrameFilterBank>,
    /// `rst_ref_pic_idx` when `temporal_pred_flag[plane]` copies the bank from a reference frame, `None` when the bank is coded or absent.
    pub rst_ref_pic_idx: Option<u8>,
}

/// Parsed `lr_params()` (AV2 v1.0.0 § 5.18.7.11) on the intra path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LrParams {
    /// `UsesLr`: any plane uses loop restoration.
    pub uses_lr: bool,
    /// Per-plane state, empty when restoration is disabled; bounded by `MAX_LR_PLANES`.
    pub planes: crate::tile::InlineVec<
        LrPlaneParams,
        { crate::headers::frame::restoration::MAX_LR_PLANES },
    >,
    /// `LoopRestorationSize[0..3]` derived per plane.
    pub loop_restoration_size: [u32; 3],
}

/// Parses `lr_params()` (AV2 v1.0.0 § 5.18.7.11) on the intra path.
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

/// Parses `lr_params()` for a non-switch inter path with `NumTotalRefs` already derived.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`] if the payload ends mid-field.
#[expect(clippy::too_many_arguments)]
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

#[expect(clippy::too_many_arguments)]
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
        let mut uses_luma_lr = false;
        let mut uses_chroma_lr = false;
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
            planes
                .push(plane_params)
                .ok_or(crate::error::Error::Unimplemented {
                    feature: "lr_params_plane_count",
                })?;
        }
        let uses_lr = uses_luma_lr || uses_chroma_lr;
        let max_subsampling = u32::from(geometry.subsampling_x.max(geometry.subsampling_y));
        let mut loop_restoration_size = [
            RESTORATION_TILESIZE_MAX >> 3,
            RESTORATION_TILESIZE_MAX >> (3 + max_subsampling),
            0,
        ];
        if uses_luma_lr {
            let shift = read_lr_size_shift(
                sr,
                geometry.sb_size,
                "lr_use_half_size",
                "lr_use_max_size",
                "lr_use_quarter_size",
            )?;
            loop_restoration_size[0] = RESTORATION_TILESIZE_MAX >> shift;
        }
        if uses_chroma_lr {
            let shift = read_lr_size_shift(
                sr,
                geometry.sb_size,
                "lr_uv_use_half_size",
                "lr_uv_use_max_size",
                "lr_uv_use_quarter_size",
            )?;
            loop_restoration_size[1] = (RESTORATION_TILESIZE_MAX >> max_subsampling) >> shift;
        }
        loop_restoration_size[2] = loop_restoration_size[1];
        for (plane, plane_params) in planes.iter_mut().enumerate() {
            if !plane_params.frame_filters_on {
                continue;
            }
            if let Some(ref_idx) = plane_params.rst_ref_pic_idx {
                copy_temporal_frame_filter(
                    plane_params,
                    plane,
                    usize::from(ref_idx),
                    ref_frame_idx,
                    reference_state,
                );
            } else {
                let classes = plane_params.num_filter_classes.unwrap_or(1);
                let num_ref_filters = reference_filter_counts.get(plane).copied().unwrap_or(0);
                let ref_taps = reference_filter_taps.get(plane).copied().unwrap_or(&[]);
                plane_params.frame_filter_bank = Some(sr.in_loop_item("plane", plane, |sr| {
                    parse_frame_wiener_ns_filter(
                        sr,
                        plane,
                        classes,
                        num_ref_filters,
                        ref_taps,
                        filter,
                    )
                })?);
            }
        }
        Ok(LrParams {
            uses_lr,
            planes,
            loop_restoration_size,
        })
    })
}

fn copy_temporal_frame_filter(
    plane_params: &mut LrPlaneParams,
    plane: usize,
    reference_index: usize,
    ref_frame_idx: &[u32],
    reference_state: Option<&super::ReferenceHeaderState>,
) {
    let Some(state) = reference_state else {
        return;
    };
    let Some(slot) = ref_frame_idx
        .get(reference_index)
        .and_then(|&slot| usize::try_from(slot).ok())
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
        plane_params.num_filter_classes = Some(class_count);
    }
    let class_count = usize::from(class_count);
    let Some(classes) = state
        .lr_filter_taps(slot)
        .and_then(|planes| planes.get(ref_plane))
        .filter(|classes| classes.len() >= class_count)
        .and_then(|classes| {
            crate::tile::InlineVec::from_iter_checked(
                classes
                    .iter()
                    .take(class_count)
                    .enumerate()
                    .map(|(index, &coeffs)| WienerNsFrameFilterClass {
                        match_index: u8::try_from(index).unwrap_or_default(),
                        merged: true,
                        coeffs,
                        ..WienerNsFrameFilterClass::default()
                    }),
            )
        })
    else {
        return;
    };
    plane_params.frame_filter_bank = Some(WienerNsFrameFilterBank { classes });
}

fn read_lr_size_shift<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    sb_size: SuperblockSize,
    half_name: &'static str,
    max_name: &'static str,
    quarter_name: &'static str,
) -> Result<u32> {
    if sr.read_flag(half_name)? {
        Ok(1)
    } else if sb_size == SuperblockSize::Block256x256 || sr.read_flag(max_name)? {
        Ok(0)
    } else if sb_size == SuperblockSize::Block128x128 || sr.read_flag(quarter_name)? {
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
    let mut index_to_tool = [0u8; RESTORE_SWITCHABLE_TYPES + 1];
    let mut tools_count = 1usize; // indexToTool[0] = RESTORE_NONE.
    for i in 1..RESTORE_SWITCHABLE_TYPES {
        if !filter.lr_tool_disabled(is_chroma, i) {
            index_to_tool[tools_count] = i as u8;
            tools_count += 1;
        }
    }
    index_to_tool[tools_count] = RESTORE_SWITCHABLE_TYPES as u8;
    let allow_switchable = tools_count > 2;
    let n = tools_count as u32 + u32::from(allow_switchable);
    (index_to_tool, n)
}

/// `LoopRestorationSize` when restoration is disabled or before any signalling (AV2 § 5.18.7.11, mirror :7281-7285): the default unit sizes. Exposed `pub(crate)` so the § 5.18.7.11 writer (`crate::write::frame_restoration`) validates the disabled-arm size.
pub const fn default_restoration_size(geometry: LrGeometry) -> [u32; 3] {
    let max_subsampling = if geometry.subsampling_x > geometry.subsampling_y {
        geometry.subsampling_x as u32
    } else {
        geometry.subsampling_y as u32
    };
    let chroma = RESTORATION_TILESIZE_MAX >> (3 + max_subsampling);
    [RESTORATION_TILESIZE_MAX >> 3, chroma, chroma]
}

/// One plane's parsed `ccso_params()` state (AV2 § 5.18.7.12).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CcsoPlaneParams {
    /// `ccso_planes[plane]`: whether CCSO is enabled for the plane.
    pub ccso_planes: bool,
    /// `reuse_ccso[plane]` (inter frames): the plane's filter parameters are copied from a reference frame instead of coded.
    pub reuse_ccso: bool,
    /// `sb_reuse_ccso[plane]` (inter frames): the per-superblock `ccso_blk` enables are copied from a reference frame instead of coded (§ 5.20.10.2).
    pub sb_reuse_ccso: bool,
    /// `ccso_ref_idx[plane]` (inter frames): index into `ref_frame_idx[]` for `reuse_ccso` or `sb_reuse_ccso`; inferred as `0` when there is one total ref.
    pub ccso_ref_idx: Option<u32>,
    /// `ccso_bo_only[plane]`: a smaller set of CCSO parameters is present.
    pub ccso_bo_only: Option<bool>,
    /// `ccso_scale_idx[plane]` (`f(2)`).
    pub ccso_scale_idx: Option<u8>,
    /// `ccso_quant_idx[plane]` (`f(2)`; `0` when `ccso_bo_only`).
    pub ccso_quant_idx: Option<u8>,
    /// `ccso_ext_filter[plane]` (`f(3)`; `0` when `ccso_bo_only`). § 6.17.7.8 forbids `7`.
    pub ccso_ext_filter: Option<u8>,
    /// `ccso_edge_clf[plane]` (`f(1)` when `quantStep != 0`, else `0`).
    pub ccso_edge_clf: Option<bool>,
    /// `ccso_max_band_log2[plane]` (`f(2 + ccso_bo_only)`). § 6.17.7.8 bounds `1 << ccso_max_band_log2 <= CCSO_BAND_NUM`.
    pub ccso_max_band_log2: Option<u8>,
    /// The per-plane `ccso_offset_idx` values (§ 5.18.7.12, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-12`), each a `tu(7)` value in `0..=7`, read in `(d0, d1, band)` iteration order over `0 <= d0, d1 < maxEdgeInterval` and `0 <= band < maxBand` (so the length is `maxEdgeInterval * maxEdgeInterval * maxBand`). Empty when `ccso_planes[plane] == 0` (no offsets are coded). These were previously read and discarded; they are surfaced so the § 5.18.7.12 writer can reproduce them byte-exactly.
    pub ccso_offset_idx: CcsoOffsets,
}

/// Parsed `ccso_params()` (AV2 v1.0.0 § 5.18.7.12) on the intra path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcsoParams {
    /// `ccso_frame_flag`: `1` for a single picture (no bit), else read; `None` when CCSO is disabled (the early return leaves all `ccso_planes` `0`).
    pub ccso_frame_flag: Option<bool>,
    /// Per-plane parsed state (`NumPlanes` entries; empty when CCSO is disabled or the frame flag is `0`).
    pub planes: crate::tile::InlineVec<CcsoPlaneParams, MAX_CCSO_PLANES>,
}

/// Parses `ccso_params()` (AV2 v1.0.0 § 5.18.7.12) on the intra path.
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
    let filter = seq.filter.as_ref().ok_or(Error::Unimplemented {
        feature: "AV2-5.4.10-SEQUENCE-FILTER-CONFIG",
    })?;
    let num_planes = seq.num_planes();
    sr.in_struct("ccso_params", Some("5.18.7.12"), |sr| {
        if coded_lossless || !filter.enable_ccso {
            return Ok(CcsoParams {
                ccso_frame_flag: None,
                planes: crate::tile::InlineVec::default(),
            });
        }
        let ccso_frame_flag = sr.read_flag_or(
            !seq.general.single_picture_header_flag,
            "ccso_frame_flag",
            "single_picture_header_flag",
            true,
        )?;
        if !ccso_frame_flag {
            return Ok(CcsoParams {
                ccso_frame_flag: Some(false),
                planes: crate::tile::InlineVec::default(),
            });
        }
        let mut planes = crate::tile::InlineVec::default();
        for plane in 0..usize::from(num_planes) {
            let plane_params = sr.in_loop_item("plane", plane, |sr| {
                let ccso_planes = sr.read_flag("ccso_planes")?;
                let mut plane_params = CcsoPlaneParams {
                    ccso_planes,
                    ..Default::default()
                };
                if ccso_planes {
                    let mut reuse_ccso = false;
                    if let Some(num_ref_frames) = inter_num_ref_frames {
                        reuse_ccso = sr.read_flag("reuse_ccso")?;
                        let sb_reuse_ccso = sr.read_flag("sb_reuse_ccso")?;
                        plane_params.reuse_ccso = reuse_ccso;
                        plane_params.sb_reuse_ccso = sb_reuse_ccso;
                        if reuse_ccso || sb_reuse_ccso {
                            plane_params.ccso_ref_idx = if num_ref_frames > 1 {
                                let n = ceil_log2(num_ref_frames);
                                Some(sr.read_bits("ccso_ref_idx", n)?)
                            } else {
                                sr.inferred_u64("ccso_ref_idx", "NumTotalRefs <= 1", 0);
                                Some(0)
                            };
                        }
                    }
                    if reuse_ccso {
                        return Ok(plane_params);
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
                    let offset_count =
                        (max_edge * max_edge * (1u32 << u32::from(band_log2))) as usize;
                    for idx in 0..offset_count {
                        let val =
                            sr.in_loop_item("offset", idx, |sr| sr.read_tu("ccso_offset_idx", 7))?;
                        plane_params.ccso_offset_idx.push(val as u8).ok_or(
                            crate::error::Error::Unimplemented {
                                feature: "ccso_offset_idx_count",
                            },
                        )?;
                    }
                    plane_params.ccso_bo_only = Some(bo);
                    plane_params.ccso_scale_idx = Some(scale);
                    plane_params.ccso_quant_idx = Some(quant);
                    plane_params.ccso_ext_filter = Some(ext);
                    plane_params.ccso_edge_clf = Some(edge);
                    plane_params.ccso_max_band_log2 = Some(band_log2);
                }
                Ok(plane_params)
            })?;
            planes
                .push(plane_params)
                .ok_or(crate::error::Error::Unimplemented {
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
        assert_eq!(
            (
                p.planes[0].restoration_type,
                p.planes[0].frame_filters_on,
                p.planes[0].num_filter_classes,
                p.uses_lr,
                p.loop_restoration_size[0]
            ),
            (FrameRestorationType::WienerNonsep, true, Some(2), true, 256)
        );
        let bank = p.planes[0].frame_filter_bank.as_ref().unwrap();
        assert_eq!(
            (
                bank.classes.len(),
                bank.classes[0].match_index,
                bank.classes[1].match_index
            ),
            (2, 0, 1)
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
                |r| {
                    parse_lr_params_for_inter(
                        r,
                        false,
                        3,
                        &lr_cfg(true),
                        geom_128(),
                        1,
                        [1, 0, 0],
                        &[&[None], &[], &[]],
                        &[0],
                        None,
                    )
                }
            ),
            Err(crate::error::Error::Unimplemented {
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
            (p.planes[0].frame_filters_on, p.planes[0].num_filter_classes),
            (true, Some(2))
        );
        assert_eq!(
            (
                bank.classes[0].coeffs.as_ref(),
                bank.classes[1].coeffs.as_ref()
            ),
            ([3; 16].as_slice(), [7; 16].as_slice())
        );

        let mut st_alt = ReferenceHeaderState::empty(1);
        let mut f = RefSlotFacts::minimal(64, 64, 0);
        f.lr_frame_filter_class_counts = [2, 0, 1];
        st_alt.slots[0] = RefSlotState::Valid(f);
        st_alt.lr_frame_filter_taps =
            Some(std::sync::Arc::from([slot_taps([&[], &[], &[&[9; 8]]])]));
        let mk_pl = || LrPlaneParams {
            restoration_type: FrameRestorationType::WienerNonsep,
            frame_filters_on: true,
            num_filter_classes: None,
            frame_filter_bank: None,
            rst_ref_pic_idx: None,
        };
        let (mut chroma, mut luma) = (mk_pl(), mk_pl());
        copy_temporal_frame_filter(&mut chroma, 1, 0, &[0], Some(&st_alt));
        copy_temporal_frame_filter(&mut luma, 0, 0, &[0], Some(&st_alt));
        assert_eq!(
            chroma.frame_filter_bank.as_ref().unwrap().classes[0]
                .coeffs
                .as_ref(),
            [9; 8].as_slice()
        );
        assert_eq!(
            (luma.num_filter_classes, luma.frame_filter_bank.is_none()),
            (Some(2), true)
        );

        assert!(matches!(
            parse_lr_params(
                &mut reader_at_zero(&[]),
                false,
                3,
                &lr_cfg(false),
                geom_128()
            ),
            Err(crate::error::Error::UnexpectedEof { .. })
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
        seq.filter.as_mut().unwrap().enable_ccso = true;
        let mut no_ccso = seq.clone();
        no_ccso.filter.as_mut().unwrap().enable_ccso = false;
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
            parse_bits(
                |b| {
                    b.bit(0);
                },
                |r| parse_ccso_params(r, false, &seq)
            )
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
        assert_eq!(
            parse_bits(|b| tbits! { b; raw("111"), f(0, 2), f(2, 3), tu(0, 7), tu(1, 7), tu(2, 7), tu(7, 7), raw("00") }, |r| parse_ccso_params(r, false, &seq)).unwrap().planes[0].ccso_offset_idx[..],
            [0, 1, 2, 7]
        );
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
            Err(crate::error::Error::UnexpectedEof { .. })
        ));
        let d_eof = bits_bytes(|b| tbits! { b; f(0, 3), raw("11110") });
        let mut r = reader_at_zero(&d_eof);
        r.read_bits(3).unwrap();
        assert!(matches!(
            parse_ccso_params_for_inter(&mut r, false, &seq, 3),
            Err(crate::error::Error::UnexpectedEof { .. })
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
                enable_restoration: enable_lr,
                lr_pc_wiener_disabled: no_pc,
                lr_wiener_nonsep_disabled: no_ns,
                lr_uv_pc_wiener_disabled: enable_lr,
                lr_uv_wiener_nonsep_disabled: no_uv_ns,
                ..SequenceFilterConfig::default()
            };
            let _ = parse_lr_params(&mut reader_at_zero(&data), lossless, num_planes, &filter, LrGeometry::new(sb_size, chroma));
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = sp;
            seq.general.chroma_format_idc = chroma;
            seq.filter.as_mut().unwrap().enable_ccso = enable_ccso;
            let _ = parse_ccso_params(&mut reader_at_zero(&data), lossless, &seq);
        }
    }
}
