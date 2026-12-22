// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header activation-prefix and state-aware core parsers.

use crate::error::Result;
use crate::headers::sequence::SequenceHeaderId;
use crate::hls::MfhId;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::ObuType;
mod config;
mod filtering;
pub mod get_ref_frames;
pub mod global_motion;
pub mod info;
pub mod inter;
pub mod inter_shared_tail;
mod quant;
pub mod ref_state;
pub mod restoration;
mod segmentation;
pub mod size;
mod tail;
mod tiling;
pub use config::IntrabcParams;
#[cfg(any(test, feature = "bitstream-writer"))]
#[doc(hidden)]
pub use config::{parse_intrabc_params_full, parse_screen_content_params_full};
pub use filtering::{
    CdefParams, CdefStrengthSet, CdefStrengthSets, DeblockingFilterParams, GdfGeometry, GdfParams,
    InterpolationFilter, MAX_CDEF_STRENGTH_SETS, gdf_block_size, gdf_per_block_is_coded,
    parse_cdef_params, parse_deblocking_filter_params, parse_gdf_params, read_interpolation_filter,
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
    FrameHeaderCore, FrameHeaderParseInput, FrameHeaderParseStatus, FrameType, SefTrailingBits,
    init_core_from_prefix, parse_core_body, parse_core_body_in_layers, parse_core_body_observed,
    parse_frame_header_core, parse_frame_header_core_observed,
};
pub use inter::{
    DELTAWARP, EXTENDWARP, INTERINTRA, InterControl, InterStop, LOCALWARP, MOTION_MODES,
    MvPrecision, TipFrameMode, TipGlobalMv,
};
pub use inter_shared_tail::chosen_primary_is_none;
pub use quant::{
    DeltaQParams, LosslessInfo, MAX_PIC_QM_NUM, QmSetLevels, QuantizationParams, SetupQmParams,
    get_qindex, get_qindex_ignore_delta_q, parse_delta_q_params, parse_lossless_info,
    parse_quantization_params, parse_setup_qm_params, read_delta_q,
};
pub use ref_state::{
    IDENTITY_GLOBAL_MOTION, RefSlotFacts, RefSlotState, ReferenceHeaderState, is_key_or_switch,
};
#[cfg(any(test, feature = "bitstream-writer"))]
pub use restoration::write_frame_wiener_ns_filter;
pub use restoration::{
    CCSO_BAND_NUM, CCSO_INPUT_INTERVAL, CcsoOffsets, CcsoParams, CcsoPlaneParams,
    DECODE_NUM_FILTER_CLASSES, FrameRestorationType, LrGeometry, LrParams, LrPlaneParams,
    MAX_CCSO_OFFSETS, MAX_WIENER_NS_CLASSES, RESTORATION_TILESIZE_MAX, SlotFrameFilterTaps,
    WienerNsCoeffs, WienerNsFrameFilterBank, WienerNsFrameFilterClass, ccso_quant_step,
    default_restoration_size, lr_plane_tool_table, parse_ccso_params, parse_lr_params,
    parse_lr_params_for_inter, wiener_ns_coeff_range, wiener_ns_tap_present,
};
pub use segmentation::{SegmentationParams, parse_segmentation_params};
#[cfg(any(test, feature = "bitstream-writer"))]
#[doc(hidden)]
pub use size::parse_frame_size;
pub use size::{FrameSize, ceil_log2, floor_log2, floor_log2_u32};
pub use tail::{
    FilmGrainConfig, FrameHeaderTail, FrameTailInput, TxMode, parse_film_grain_config,
    parse_intra_tail, read_tx_mode,
};
pub use tiling::{TileInfo, parse_tile_info, uniform_eligible};
pub_structs! {
    /// Prefix-only parse of the AV2 frame header (AV2 § 5.18.1 / § 5.18.2).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FrameHeaderPrefix {
        /// Type of the OBU that contains the header.
        pub obu_type: ObuType,
        /// Always `true`: a copy of a frame header is not parsed again.
        pub is_first: bool,
        /// Closed-loop or open-loop key frame.
        pub is_key_frame: bool,
        /// The OBU is an `OBU_BRIDGE_FRAME`.
        pub is_bridge: bool,
        /// The OBU is not a leading one, and not a closed-loop key frame.
        pub is_regular: bool,
        /// Closed-loop key frame at the start of a temporal unit; `None` when the position is not known.
        pub starts_cvs: Option<bool>,
        /// Multi-frame header for the frame; 0 for none.
        pub cur_mfh_id: MfhId,
        /// Sequence header for the frame; `None` with a multi-frame header.
        pub seq_header_id_in_frame_header: Option<u32>,
        /// `None` with a multi-frame header, or when the ID is out of range.
        pub referenced_sequence_header_id: Option<SequenceHeaderId>,
        /// Payload bits that the parser read.
        pub consumed_bits: u64,
    }
}
/// Returns `true` if `obu_type` is `keyFrame` per AV2 § 5.18.2.
#[doc(hidden)]
#[must_use]
pub fn derive_key_frame(obu_type: ObuType) -> bool {
    matches!(obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey)
}
/// Returns `IsRegular` per AV2 § 5.18.2.
#[doc(hidden)]
#[must_use]
pub const fn derive_is_regular(obu_type: ObuType) -> bool {
    obu_type.is_regular_frame()
}
noop_parsers! {
    /// Parses the `frame_header_info()` activation prefix (AV2 § 5.18.2).
    parse_frame_header_prefix(
        obu_type: ObuType,
        first_picture_in_tu: Option<bool>,
    ) -> FrameHeaderPrefix => parse_frame_header_prefix_with_reader;
}
pub(crate) fn parse_frame_header_prefix_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    obu_type: ObuType,
    first_picture_in_tu: Option<bool>,
) -> Result<FrameHeaderPrefix> {
    let start_bits = sr.consumed_bits();
    let is_bridge = obu_type == ObuType::BridgeFrame;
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
        is_key_frame: derive_key_frame(obu_type),
        is_bridge,
        is_regular: derive_is_regular(obu_type),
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
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    #[test]
    fn frame_header_prefix_reads_cur_mfh_id_zero_and_seq_header_id() {
        let d = bits_bytes(|b| {
            tbits! { b; uvlc(0), uvlc(1) }
        });
        let p =
            parse_frame_header_prefix(&mut reader_at_zero(&d), ObuType::ClosedLoopKey, Some(true))
                .unwrap();
        assert_eq!(
            (
                p.is_first,
                p.is_key_frame,
                p.is_bridge,
                p.starts_cvs,
                p.cur_mfh_id.is_zero(),
                p.seq_header_id_in_frame_header,
                p.referenced_sequence_header_id
            ),
            (
                true,
                true,
                false,
                Some(true),
                true,
                Some(1),
                SequenceHeaderId::try_new(1)
            )
        );
    }
    #[test]
    fn frame_header_prefix_variants_and_bounds() {
        let z0 = bits_bytes(|b| {
            tbits! { b; uvlc(0), uvlc(0) }
        });
        for (ty, first, exp_cvs) in [
            (ObuType::ClosedLoopKey, Some(false), Some(false)),
            (ObuType::ClosedLoopKey, None, None),
            (ObuType::OpenLoopKey, None, Some(false)),
        ] {
            assert_eq!(
                parse_frame_header_prefix(&mut reader_at_zero(&z0), ty, first)
                    .unwrap()
                    .starts_cvs,
                exp_cvs
            );
        }
        let m2 = bits_bytes(|b| {
            b.uvlc(2);
        });
        let p = parse_frame_header_prefix(
            &mut reader_at_zero(&m2),
            ObuType::RegularTileGroup,
            Some(false),
        )
        .unwrap();
        assert_eq!(
            (
                p.is_key_frame,
                p.is_regular,
                p.starts_cvs,
                p.cur_mfh_id.get(),
                p.cur_mfh_id.in_range(),
                p.seq_header_id_in_frame_header,
                p.referenced_sequence_header_id
            ),
            (false, true, Some(false), 2, true, None, None)
        );
        let br = bits_bytes(|b| {
            b.uvlc(3);
        });
        let p =
            parse_frame_header_prefix(&mut reader_at_zero(&br), ObuType::BridgeFrame, Some(true))
                .unwrap();
        assert_eq!(
            (
                p.is_bridge,
                p.is_regular,
                p.is_key_frame,
                p.starts_cvs,
                p.cur_mfh_id.is_zero(),
                p.seq_header_id_in_frame_header
            ),
            (true, true, false, Some(false), true, Some(3))
        );
        let oor = bits_bytes(|b| {
            tbits! { b; uvlc(0), uvlc(16) }
        });
        let p =
            parse_frame_header_prefix(&mut reader_at_zero(&oor), ObuType::OpenLoopKey, Some(true))
                .unwrap();
        assert_eq!(
            (
                p.seq_header_id_in_frame_header,
                p.referenced_sequence_header_id
            ),
            (Some(16), None)
        );
    }
    #[test]
    fn frame_header_prefix_eof_is_structured_error() {
        for data in [
            &[][..],
            &bits_bytes(|b| {
                b.uvlc(0);
            }),
        ] {
            assert!(matches!(
                parse_frame_header_prefix(
                    &mut reader_at_zero(data),
                    ObuType::ClosedLoopKey,
                    Some(true)
                ),
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_frame_header_prefix_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            raw_type in 0u8..=31,
            first_picture in any::<Option<bool>>(),
        ) {
            let _ = parse_frame_header_prefix(&mut reader_at_zero(&data), ObuType::from_raw(raw_type), first_picture);
        }
    }
}
