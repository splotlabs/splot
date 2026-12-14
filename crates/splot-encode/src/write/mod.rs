// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 OBU, frame-header, and tile-group bitstream writers owned by `splot-encode`.

pub mod atlas_segment;
pub mod buffer_removal_timing;
pub mod content_interpretation;
pub mod dispatch;
pub mod film_grain;
pub mod frame_config;
pub mod frame_filters;
pub mod frame_header;
pub mod frame_header_core;
pub mod frame_quant;
pub mod frame_restoration;
pub mod frame_segmentation;
pub mod frame_tail;
pub mod frame_tiling;
pub mod global_motion;
pub mod layer_config_record;
pub mod metadata;
pub mod msdo;
pub mod multi_frame_header;
pub mod operating_point_set;
pub mod quantizer_matrix;
pub mod roundtrip;
pub mod segment;
pub mod seq_config;
pub mod seq_header;
pub mod seq_tile;
pub mod tile_group;

#[cfg(test)]
pub(crate) mod test_bits;
#[cfg(test)]
pub(crate) mod test_support;

pub use atlas_segment::write_atlas_segment;
pub use buffer_removal_timing::write_buffer_removal_timing;
pub use content_interpretation::write_content_interpretation;
pub use dispatch::{write_complete_obu, write_obu_payload};
pub use film_grain::write_film_grain;
pub use frame_config::{write_frame_size, write_intrabc_params, write_screen_content_params};
pub use frame_filters::{write_cdef_params, write_deblocking_filter_params, write_gdf_params};
pub use frame_header::write_frame_header_prefix;
pub use frame_header_core::write_frame_header_core;
pub use frame_quant::{
    write_delta_q_params, write_lossless_info, write_quantization_params, write_read_delta_q,
    write_setup_qm_params,
};
pub use frame_restoration::{
    LrReferenceFilters, write_ccso_params, write_ccso_plane_params, write_lr_params,
    write_lr_params_for_inter,
};
pub use frame_segmentation::{write_inter_segmentation_params, write_segmentation_params};
pub use frame_tail::{write_film_grain_config, write_intra_tail, write_tx_mode};
pub use frame_tiling::write_tile_info;
pub use layer_config_record::write_layer_config_record;
pub use metadata::{
    write_metadata_group_obu, write_metadata_group_obu_flat, write_metadata_payload,
    write_metadata_short_obu, write_metadata_unit,
};
pub use msdo::write_msdo;
pub use multi_frame_header::write_multi_frame_header;
pub use operating_point_set::write_operating_point_set;
pub use quantizer_matrix::{write_quantizer_matrix, write_quantizer_matrix_compact};
pub use roundtrip::{RoundtripOutcome, recover_roundtrip_passthrough, roundtrip_obu};
pub use segment::write_seg_info;
pub use seq_config::{
    write_sequence_inter_config, write_sequence_intra_config, write_sequence_partition_config,
    write_sequence_scc_config, write_sequence_segment_config,
    write_sequence_transform_quant_entropy_config,
};
pub use seq_header::{
    write_cropping_window, write_dependency_maps, write_sequence_decoder_model_info,
    write_sequence_header_general,
};
pub use seq_tile::{
    write_sequence_filter_config, write_sequence_header, write_sequence_tile_config,
};
pub use splot_core::write::{
    BitWriter, WriteError, WriteResult, bit_writer, error, obu, write_annexb_obu, write_obu_header,
    write_obu_header_extension,
};
pub use tile_group::{
    write_tile_group_continuation_obu, write_tile_group_obu, write_tile_group_payload,
    write_tile_group_structure, write_tile_group_structure_with_bru,
};

#[doc(hidden)]
pub fn write_aggregate_info_fields(
    writer: &mut BitWriter,
    config_idc: u8,
    aggregate_level_idx: u8,
    max_tier_flag: bool,
    max_interop: u8,
) -> WriteResult<()> {
    writer.write_bits_u8(config_idc, 6)?;
    writer.write_bits_u8(aggregate_level_idx, 5)?;
    writer.write_flag(max_tier_flag)?;
    writer.write_bits_u8(max_interop, 4)
}

#[doc(hidden)]
pub fn write_seq_ptl_fields(
    writer: &mut BitWriter,
    profile_idc: u8,
    level_idx: u8,
    tier_flag: bool,
    mlayer_count: u8,
    reserved_2bits: u8,
) -> WriteResult<()> {
    writer.write_bits_u8(profile_idc, 5)?;
    writer.write_bits_u8(level_idx, 5)?;
    writer.write_flag(tier_flag)?;
    writer.write_bits_u8(mlayer_count, 3)?;
    writer.write_bits_u8(reserved_2bits, 2)
}

pub(super) mod guard {
    pub use splot_core::write::{WriteError, WriteResult};

    macro_rules! non_canonical_guard {
        ($variant:ident, $err:ident, $reject:ident $(, $ensure:ident)?) => {
            #[inline]
            pub(in crate::write) const fn $err(what: &'static str) -> WriteError {
                WriteError::$variant { what }
            }
            #[inline]
            pub(in crate::write) fn $reject(cond: bool, what: &'static str) -> WriteResult<()> {
                if cond { Err($err(what)) } else { Ok(()) }
            }
            $(
                #[inline]
                pub(in crate::write) fn $ensure(cond: bool, what: &'static str) -> WriteResult<()> {
                    $reject(!cond, what)
                }
            )?
        };
    }

    non_canonical_guard!(NonCanonicalSequenceValue, err_seq, reject_seq, ensure_seq);
    non_canonical_guard!(NonCanonicalMsdo, err_msdo, reject_msdo);
    non_canonical_guard!(NonCanonicalAtlasSegment, err_atlas, reject_atlas);
    non_canonical_guard!(
        NonCanonicalLayerConfigRecord,
        err_lcr,
        reject_lcr,
        ensure_lcr
    );
    non_canonical_guard!(NonCanonicalFilmGrain, err_fg, reject_fg);
    non_canonical_guard!(NonCanonicalFrameHeader, err_fh, reject_fh, ensure_fh);
    non_canonical_guard!(NonCanonicalTileGroup, err_tg, reject_tg);
    non_canonical_guard!(NonCanonicalMetadata, err_meta, reject_meta, ensure_meta);
    non_canonical_guard!(NonCanonicalBufferRemovalTiming, err_brt, reject_brt);
    non_canonical_guard!(
        NonCanonicalOperatingPointSet,
        err_ops,
        reject_ops,
        ensure_ops
    );
    non_canonical_guard!(NonCanonicalMultiFrameHeader, err_mfh, reject_mfh);
    non_canonical_guard!(NonCanonicalContentInterpretation, err_ci, reject_ci);
    non_canonical_guard!(NonCanonicalQuantizationMatrix, err_qm, reject_qm);
}

pub(in crate::write) trait SeqBitWriterExt {
    fn write_flag_if_seq(&mut self, cond: bool, val: bool, what: &'static str) -> WriteResult<()>;
    fn write_flag_or_seq(
        &mut self,
        cond: bool,
        val: bool,
        default: bool,
        what: &'static str,
    ) -> WriteResult<()>;
    fn write_bits_u8_or_seq(
        &mut self,
        cond: bool,
        val: u8,
        n: u32,
        default: u8,
        what: &'static str,
    ) -> WriteResult<()>;
}

impl SeqBitWriterExt for BitWriter {
    fn write_flag_if_seq(&mut self, cond: bool, val: bool, what: &'static str) -> WriteResult<()> {
        self.write_flag_or_seq(cond, val, false, what)
    }

    fn write_flag_or_seq(
        &mut self,
        cond: bool,
        val: bool,
        default: bool,
        what: &'static str,
    ) -> WriteResult<()> {
        if cond {
            self.write_flag(val)
        } else {
            guard::reject_seq(val != default, what)
        }
    }

    fn write_bits_u8_or_seq(
        &mut self,
        cond: bool,
        val: u8,
        n: u32,
        default: u8,
        what: &'static str,
    ) -> WriteResult<()> {
        if cond {
            self.write_bits_u8(val, n)
        } else {
            guard::reject_seq(val != default, what)
        }
    }
}
