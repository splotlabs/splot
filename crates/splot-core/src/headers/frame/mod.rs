// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header activation-prefix and state-aware core parsers.
//!
//! AV2 v1.0.0 § 5.18 (`docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18`).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::SequenceHeaderId;
use crate::hls::MfhId;
use crate::syntax::{NoopObserver, SyntaxObserver, SyntaxReader};
use crate::types::ObuType;

mod config;
mod encoder_bridge;
mod encoder_input;
mod encoder_inter_stream;
mod encoder_multistream;
mod encoder_stream;
mod filtering;
mod get_ref_frames;
pub(crate) mod global_motion;
mod info;
mod inter;
mod inter_shared_tail;
mod quant;
mod restoration;
mod segmentation;
mod size;
mod tail;
mod tiling;

pub use config::IntrabcParams;
#[cfg(test)]
pub(crate) use config::{parse_intrabc_params_full, parse_screen_content_params_full};
pub use encoder_bridge::{BridgeFrameParams, build_bridge_frame_header, encode_bridge_frame_obu};
pub use encoder_input::{
    MinimalIntraCoreError, MinimalIntraIvfError, MinimalIntraSequenceHeaderError,
    MinimalIntraTileGroupError, build_minimal_intra_clk_core, build_minimal_intra_sequence_header,
    encode_minimal_intra_clk_annexb_obu, encode_minimal_intra_clk_ivf,
    encode_minimal_intra_clk_ivf_with_base_q_idx,
    encode_minimal_intra_clk_temporal_unit_with_base_q_idx,
    encode_minimal_intra_clk_tile_group_obu, encode_minimal_intra_sequence_header_obu,
    encode_padding_obu, encode_padding_obu_in_xlayer, encode_temporal_delimiter_obu,
};
pub use encoder_inter_stream::{
    BruFrameParams, EncodedFrameHeader, InterFrameParams, MAX_FILM_GRAIN_POINTS, MetadataObuScope,
    ObuLayerScope, ShowExistingFrameOptions, SwitchFrameParams, build_inter_frame_header,
    build_intra_only_frame_header, build_open_loop_key_frame_header, build_tip_output_frame_header,
    encode_buffer_removal_timing_obu, encode_content_interpretation_obu, encode_film_grain_obu,
    encode_film_grain_slot_obu, encode_inter_frame_obu, encode_inter_frame_obu_with_bru,
    encode_local_lcr_obu, encode_local_ops_obu, encode_metadata_obu, encode_multi_frame_header_obu,
    encode_quantizer_matrix_obu, encode_show_existing_frame_obu,
    encode_show_existing_frame_obu_in_xlayer, encode_single_atlas_obu, encode_tip_output_frame_obu,
    tile_group_ranges,
};
pub use encoder_multistream::{
    MultistreamDescriptor, MultistreamSubStreamInfo, build_msdo, encode_global_lcr_obu,
    encode_global_ops_obus, encode_msdo_obu, encode_multistream_atlas_obu,
};
pub use encoder_stream::{
    EncoderHeaderError, EncoderSegmentation, EncoderStreamParams, EncoderToolFlags, FrameFilmGrain,
    FrameFilterParams, FrameGdf, FrameTiles, FrameWienerNs, KeyFrameTxParams, SegmentQmLevels,
    SeqTiles, build_encoder_sequence_header, build_hidden_key_frame_header, build_key_frame_header,
    encode_key_frame_temporal_unit,
};
pub(crate) use filtering::gdf_per_block_is_coded;
pub use filtering::{
    CdefParams, CdefStrengthSet, CdefStrengthSets, CoreSeqFilterView, DeblockingFilterParams,
    GdfGeometry, GdfParams, InterpolationFilter, MAX_CDEF_STRENGTH_SETS, MfhDeblockingView,
    gdf_block_size, parse_cdef_params, parse_deblocking_filter_params, parse_gdf_params,
    read_interpolation_filter,
};
pub use get_ref_frames::{
    RESTRICTED_OH, RESTRICTED_ORDER_HINT, RefIdxBuf, ReferenceOrder, ReferenceOrderEntry,
    get_relative_dist,
};
pub use global_motion::{
    GlobalMotionInput, GlobalMotionParams, GlobalMotionRef, GlobalMotionReferenceState,
    GlobalMotionStop, GmType, REFS_PER_FRAME, SavedGlobalMotionOrderHints, SavedGlobalMotionParams,
    decode_signed_subexp_with_ref, decode_subexp, decode_unsigned_subexp_with_ref,
    inverse_recenter, parse_global_motion_params, read_global_param, scale_warp_model,
};
pub use info::{
    CoreSeqInterView, CoreSeqView, FrameHeaderCore, FrameHeaderParseInput, FrameHeaderParseStatus,
    FrameReferenceStateView, FrameType, MfhFrameView, SefTrailingBits, parse_frame_header_core,
    parse_frame_header_core_observed,
};
pub(crate) use info::{init_core_from_prefix, parse_core_body, parse_core_body_in_layers};
pub use inter::{
    DELTAWARP, EXTENDWARP, INTERINTRA, InterControl, InterStop, LOCALWARP, MOTION_MODES,
    MvPrecision, TipFrameMode, TipGlobalMv,
};
pub(crate) use quant::get_qindex_ignore_delta_q;
pub use quant::{
    CoreSeqQuantView, DeltaQParams, LosslessInfo, MAX_PIC_QM_NUM, QmSetLevels, QuantizationParams,
    SetupQmParams, get_qindex, parse_delta_q_params, parse_lossless_info,
    parse_quantization_params, parse_setup_qm_params, read_delta_q,
};
pub use restoration::{
    CCSO_BAND_NUM, CcsoOffsets, CcsoParams, CcsoPlaneParams, CoreSeqCcsoView,
    CoreSeqRestorationView, DECODE_NUM_FILTER_CLASSES, FrameRestorationType, LrGeometry, LrParams,
    LrPlaneParams, LrTemporalReferenceView, MAX_CCSO_OFFSETS, MAX_WIENER_NS_CLASSES,
    SlotFrameFilterTaps, WienerNsCoeffs, WienerNsFrameFilterBank, WienerNsFrameFilterClass,
    ccso_quant_step, parse_ccso_params, parse_lr_params, parse_lr_params_for_inter,
    wiener_ns_coeff_range, wiener_ns_tap_present, write_frame_wiener_ns_filter,
};
/// The § 5.18.7.11 / § 5.18.7.12 helpers and constants the
/// [`crate::write::frame_restoration`] writer shares with the parser so the two never drift:
/// the size-signaling base/default and the `indexToTool` table.
pub(crate) use restoration::{
    CCSO_INPUT_INTERVAL, RESTORATION_TILESIZE_MAX, default_restoration_size, lr_plane_tool_table,
};
pub use segmentation::{CoreSeqSegView, MfhSegView, SegmentationParams, parse_segmentation_params};
#[cfg(test)]
pub(crate) use size::parse_frame_size;
pub use size::{FrameSize, ceil_log2, floor_log2};
pub use tail::{
    FilmGrainConfig, FrameHeaderTail, FrameTailInput, TxMode, parse_film_grain_config,
    parse_intra_tail, read_tx_mode,
};
pub(crate) use tiling::uniform_eligible;
pub use tiling::{CoreSeqTileView, TileInfo, parse_tile_info};

/// A prefix-only parse of the AV2 frame header (AV2 v1.0.0 § 5.18.1 / § 5.18.2).
///
/// Only the activation/reference fields are modeled. The `is_*` flags are derived
/// from `obu_type` (AV2 § 5.18.2), and `seq_header_id_in_frame_header` keeps the raw
/// `uvlc` value so an out-of-range id can be reported distinctly from an absent one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameHeaderPrefix {
    /// The OBU type whose payload carried this frame header.
    pub obu_type: ObuType,
    /// `isFirst`: this prefix is only produced for the first-header path
    /// (`frame_header_info()`), so it is always `true`.
    pub is_first: bool,
    /// `keyFrame`: `obu_type` is `OBU_CLOSED_LOOP_KEY` or `OBU_OPEN_LOOP_KEY`.
    pub is_key_frame: bool,
    /// `IsBridge`: `obu_type` is `OBU_BRIDGE_FRAME`.
    pub is_bridge: bool,
    /// `IsRegular`: derived from `obu_type` per AV2 § 5.18.2.
    pub is_regular: bool,
    /// `startCVS`: `obu_type == OBU_CLOSED_LOOP_KEY && FirstPictureInTU`
    /// (AV2 § 5.18.2). `FirstPictureInTU` is decoder state the caller supplies.
    /// `None` only when the carried type is `OBU_CLOSED_LOOP_KEY` *and* the caller
    /// withheld `FirstPictureInTU` (the stateless dispatch front door): startCVS is
    /// then unknown rather than fabricated `false`. For every non-CLK type
    /// the derivation does not consult `FirstPictureInTU`, so it is always
    /// `Some(false)` regardless of the input.
    pub starts_cvs: Option<bool>,
    /// `cur_mfh_id` (inferred `0` for bridge frames). The raw value may be out of
    /// range; gate on [`MfhId::in_range`].
    pub cur_mfh_id: MfhId,
    /// `seq_header_id_in_frame_header` raw `uvlc` value, present only when
    /// `cur_mfh_id == 0`. May be out of range (`>= MAX_SEQ_NUM`).
    pub seq_header_id_in_frame_header: Option<u32>,
    /// The directly referenced sequence header when `cur_mfh_id == 0` and
    /// `seq_header_id_in_frame_header` is in range. `None` when out of range or when
    /// `cur_mfh_id > 0` (the validator resolves that path through the MFH record).
    pub referenced_sequence_header_id: Option<SequenceHeaderId>,
    /// Bits consumed by this prefix parse (not the whole frame header).
    pub consumed_bits: u64,
}

/// Returns `true` if `obu_type` is `keyFrame` per AV2 § 5.18.2.
#[must_use]
pub(crate) fn derive_key_frame(obu_type: ObuType) -> bool {
    matches!(obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey)
}

/// Returns `IsRegular` per AV2 § 5.18.2.
#[must_use]
pub(crate) fn derive_is_regular(obu_type: ObuType) -> bool {
    matches!(
        obu_type,
        ObuType::OpenLoopKey
            | ObuType::RegularTileGroup
            | ObuType::RegularTip
            | ObuType::RegularSef
            | ObuType::Switch
            | ObuType::RasFrame
            | ObuType::BridgeFrame
    )
}

/// Parses the `frame_header_info()` activation prefix (AV2 v1.0.0 § 5.18.2).
///
/// `obu_type` is the OBU whose payload this frame header belongs to, and
/// `first_picture_in_tu` is the decoder-state `FirstPictureInTU` used only to derive
/// `startCVS`. Pass `Some(known)` on a stateful path that tracks `FirstPictureInTU`;
/// pass `None` on the stateless dispatch front door that does not. Per AV2 § 5.18.2,
/// `startCVS = obu_type == OBU_CLOSED_LOOP_KEY && FirstPictureInTU`, so the derivation
/// consults the input *only* for `OBU_CLOSED_LOOP_KEY`: a non-CLK type is always
/// `Some(false)`, and a CLK with a withheld input is `None` (unknown, not a
/// fabricated `false`). The parser reads `cur_mfh_id` (unless this is a bridge frame,
/// where it is inferred `0`) and, when `cur_mfh_id == 0`, `seq_header_id_in_frame_header`.
/// It stops immediately afterward.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or
/// [`Error::InvalidUvlc`](crate::error::Error::InvalidUvlc) if the payload ends or is
/// malformed before the activation fields can be read.
pub fn parse_frame_header_prefix(
    reader: &mut BitReader<'_>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
) -> Result<FrameHeaderPrefix> {
    let mut noop = NoopObserver;
    let mut sr = SyntaxReader::new(reader, &mut noop);
    parse_frame_header_prefix_with_reader(&mut sr, obu_type, first_picture_in_tu)
}

/// Parses the AV2 frame-header activation prefix (AV2 v1.0.0 § 5.18.1 / § 5.18.2)
/// while reporting syntax fields and bit spans to `observer`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or
/// [`Error::InvalidUvlc`](crate::error::Error::InvalidUvlc).
pub fn parse_frame_header_prefix_observed(
    reader: &mut BitReader<'_>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
    observer: &mut dyn SyntaxObserver,
) -> Result<FrameHeaderPrefix> {
    let mut observer = observer;
    let mut sr = SyntaxReader::new(reader, &mut observer);
    parse_frame_header_prefix_with_reader(&mut sr, obu_type, first_picture_in_tu)
}

pub(crate) fn parse_frame_header_prefix_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
) -> Result<FrameHeaderPrefix> {
    let start_bits = sr.consumed_bits();

    let is_key_frame = derive_key_frame(obu_type);
    let is_bridge = obu_type == ObuType::BridgeFrame;
    let is_regular = derive_is_regular(obu_type);
    let starts_cvs = if obu_type == ObuType::ClosedLoopKey {
        first_picture_in_tu
    } else {
        Some(false)
    };

    let cur_mfh_id = if is_bridge {
        sr.inferred_u64("cur_mfh_id", "IsBridge", 0);
        MfhId::zero()
    } else {
        MfhId::from_raw(sr.read_uvlc("cur_mfh_id")?)
    };

    let (seq_header_id_in_frame_header, referenced_sequence_header_id) = if cur_mfh_id.is_zero() {
        let raw = sr.read_uvlc("seq_header_id_in_frame_header")?;
        (Some(raw), SequenceHeaderId::try_new(raw))
    } else {
        sr.absent("seq_header_id_in_frame_header", "cur_mfh_id != 0");
        (None, None)
    };

    Ok(FrameHeaderPrefix {
        obu_type,
        is_first: true,
        is_key_frame,
        is_bridge,
        is_regular,
        starts_cvs,
        cur_mfh_id,
        seq_header_id_in_frame_header,
        referenced_sequence_header_id,
        consumed_bits: sr.consumed_bits().saturating_sub(start_bits),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::span::ByteOffset;

    use crate::test_bits::Bits;

    #[test]
    fn frame_header_prefix_reads_cur_mfh_id_zero_and_seq_header_id() {
        let mut bits = Bits::default();
        bits.uvlc(0); // cur_mfh_id == 0 -> direct sequence-header reference
        bits.uvlc(1); // seq_header_id_in_frame_header
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)).unwrap();
        assert!(prefix.is_first);
        assert!(prefix.is_key_frame);
        assert!(!prefix.is_bridge);
        assert_eq!(prefix.starts_cvs, Some(true)); // CLK + FirstPictureInTU
        assert!(prefix.cur_mfh_id.is_zero());
        assert_eq!(prefix.seq_header_id_in_frame_header, Some(1));
        assert_eq!(
            prefix.referenced_sequence_header_id,
            SequenceHeaderId::try_new(1)
        );
    }

    #[test]
    fn frame_header_prefix_clk_not_first_picture_does_not_start_cvs() {
        let mut bits = Bits::default();
        bits.uvlc(0);
        bits.uvlc(0);
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(false)).unwrap();
        assert_eq!(prefix.starts_cvs, Some(false));
    }

    #[test]
    fn frame_header_prefix_clk_unknown_first_picture_leaves_start_cvs_none() {
        let mut bits = Bits::default();
        bits.uvlc(0);
        bits.uvlc(0);
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix = parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, None).unwrap();
        assert_eq!(prefix.starts_cvs, None);
    }

    #[test]
    fn frame_header_prefix_non_clk_unknown_first_picture_is_some_false() {
        let mut bits = Bits::default();
        bits.uvlc(0);
        bits.uvlc(0);
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix = parse_frame_header_prefix(&mut reader, ObuType::OpenLoopKey, None).unwrap();
        assert_eq!(prefix.starts_cvs, Some(false));
    }

    #[test]
    fn frame_header_prefix_reads_nonzero_cur_mfh_id() {
        let mut bits = Bits::default();
        bits.uvlc(2); // cur_mfh_id == 2 -> sequence header resolved via MFH record
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::RegularTileGroup, Some(false)).unwrap();
        assert!(!prefix.is_key_frame);
        assert!(prefix.is_regular);
        assert_eq!(prefix.starts_cvs, Some(false)); // not a CLK
        assert_eq!(prefix.cur_mfh_id.get(), 2);
        assert!(prefix.cur_mfh_id.in_range());
        assert_eq!(prefix.seq_header_id_in_frame_header, None);
        assert_eq!(prefix.referenced_sequence_header_id, None);
    }

    #[test]
    fn frame_header_prefix_bridge_infers_cur_mfh_id_zero() {
        let mut bits = Bits::default();
        bits.uvlc(3); // seq_header_id_in_frame_header (cur_mfh_id inferred 0)
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::BridgeFrame, Some(true)).unwrap();
        assert!(prefix.is_bridge);
        assert!(prefix.is_regular);
        assert!(!prefix.is_key_frame);
        assert_eq!(prefix.starts_cvs, Some(false)); // bridge frame is not a CLK
        assert!(prefix.cur_mfh_id.is_zero());
        assert_eq!(prefix.seq_header_id_in_frame_header, Some(3));
    }

    #[test]
    fn frame_header_prefix_out_of_range_seq_header_id_is_surfaced_raw() {
        let mut bits = Bits::default();
        bits.uvlc(0); // cur_mfh_id == 0
        bits.uvlc(16); // seq_header_id_in_frame_header == MAX_SEQ_NUM -> out of range
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let prefix =
            parse_frame_header_prefix(&mut reader, ObuType::OpenLoopKey, Some(true)).unwrap();
        assert_eq!(prefix.seq_header_id_in_frame_header, Some(16));
        assert_eq!(prefix.referenced_sequence_header_id, None);
    }

    #[test]
    fn frame_header_prefix_eof_is_structured_error() {
        let mut reader = BitReader::new(&[], ByteOffset::new(0));
        assert!(matches!(
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)),
            Err(Error::UnexpectedEof { .. })
        ));

        let mut bits = Bits::default();
        bits.uvlc(0); // cur_mfh_id == 0
        let data = bits.into_bytes();
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        assert!(matches!(
            parse_frame_header_prefix(&mut reader, ObuType::ClosedLoopKey, Some(true)),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::span::ByteOffset;
    use proptest::prelude::*;

    proptest! {
        /// The frame-header prefix parser must never panic on arbitrary input.
        #[test]
        fn parse_frame_header_prefix_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            raw_type in 0u8..=31,
            first_picture in any::<Option<bool>>(),
        ) {
            let obu_type = ObuType::from_raw(raw_type);
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_frame_header_prefix(&mut reader, obu_type, first_picture);
        }
    }
}
