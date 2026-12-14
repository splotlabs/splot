// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame parsing, retained state, and lifecycle handoffs.

use std::sync::Arc;

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::film_grain::{
    FilmGrainModel, FilmGrainSlotUpdate, MAX_FILM_GRAIN, parse_film_grain_updates,
};
use splot_core::headers::frame::{
    FilmGrainConfig, FrameHeaderCore, FrameHeaderParseInput, FrameHeaderParseStatus, FrameType,
    ReferenceHeaderState, parse_frame_header_core,
};
use splot_core::headers::sequence::{
    ChromaFormatIdc, CroppingWindow, ProfileIdc, SequenceHeader, parse_sequence_header_reusing,
};
use splot_core::hls::MultiFrameHeaderRecord;
use splot_core::ivf::IvfHeader;
use splot_core::span::ByteOffset;
#[cfg(test)]
use splot_core::types::ObuType;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, TemporalLayerId};
#[cfg(test)]
use splot_recon::DecodedFrame;
use splot_recon::{PlaneRect, ReconError, SharedFrame};

use super::inflight::{PipelineFrameSlot, RefFrameSlot};
use super::{unsupported, unsupported_at, unsupported_feature_at};
use crate::bitstream::stream_plan::DecodeSourceIssue;
use crate::error::{DecodeError, Result};
use crate::filters::deblock;
use crate::prediction::inter;
use crate::reference::buffer as reference_buffer;
use crate::support::missing_capability_message;

pub_enums! {
    #[derive(Debug)]
    pub(crate) enum PipelineDecodedFrame { Eight(SharedFrame<u8>), Ten(SharedFrame<u16>) }
}

pub_structs! {
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct ActiveFilmGrain { pub(crate) model: Arc<FilmGrainModel>, pub(crate) grain_seed: u16 }
    #[doc(hidden)]
    pub struct PipelineFrame {
        pub(crate) frame: PipelineFrameSlot, pub(crate) display_grain: Option<ActiveFilmGrain>,
        pub(crate) output_effects: super::output_effects::FrameOutputEffects,
        pub(crate) frame_cdfs: inter::FrameCdfHandle, pub(crate) motion_field: inter::MotionFieldHandle,
        pub(crate) ccso_header: Option<Arc<FrameHeaderCore>>, pub(crate) ccso_grid: inter::CcsoGridHandle,
        pub(crate) segment_ids: inter::SegmentIdMapHandle, pub(crate) frame_rate: PipelineFrameRate,
        pub(crate) extended_layer_id: ExtendedLayerId, pub(crate) embedded_layer_id: EmbeddedLayerId,
        pub(crate) temporal_layer_id: TemporalLayerId, pub(crate) props: crate::DataProps,
        pub(crate) provenance: crate::PictureProvenance,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct PipelineFrameRate { pub(crate) numerator: u32, pub(crate) denominator: u32 }
    struct FilmGrainSlot { model: Arc<FilmGrainModel>, embedded_layer_id: EmbeddedLayerId, temporal_layer_id: TemporalLayerId }
    #[derive(Default)]
    pub(super) struct FilmGrainSlots {
        updates: Vec<FilmGrainSlotUpdate>, retired: Vec<Arc<FilmGrainModel>>,
        models: [Option<FilmGrainSlot>; MAX_FILM_GRAIN],
    }
}

impl PipelineFrameRate {
    pub(super) const ANNEX_B_DEFAULT: Self = Self {
        numerator: 1,
        denominator: 1,
    };
    pub(crate) const fn from_ivf_header(h: IvfHeader) -> Self {
        Self {
            numerator: h.timebase_denominator,
            denominator: h.timebase_numerator,
        }
    }
}

impl PipelineFrame {
    def_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(super) fn from_products(
            frame: PipelineFrameSlot, products: inter::FrameProducts, motion_field: inter::MotionFieldHandle,
            ccso_header: Option<Arc<FrameHeaderCore>>, display_grain: Option<ActiveFilmGrain>,
            output_effects: super::output_effects::FrameOutputEffects, fallback_rate: PipelineFrameRate,
            header: splot_core::obu::ObuHeader, props: crate::DataProps, provenance: crate::PictureProvenance,
        ) -> Self => {
            let frame_rate = output_effects.frame_rate(fallback_rate);
            Self {
                frame, display_grain, output_effects, frame_cdfs: products.frame_cdfs, motion_field, ccso_header,
                ccso_grid: products.ccso_grid, segment_ids: products.segment_ids, frame_rate,
                extended_layer_id: header.extended_layer_id, embedded_layer_id: header.embedded_layer_id,
                temporal_layer_id: header.temporal_layer_id, props, provenance,
            }
        };
        pub(crate) fn slot_eight(&self) -> Result<RefFrameSlot<u8>> => self.frame.eight().ok_or_else(|| mismatched_slot_storage(&self.frame));
        pub(crate) fn slot_ten(&self) -> Result<RefFrameSlot<u16>> => self.frame.ten().ok_or_else(|| mismatched_slot_storage(&self.frame));
        pub(crate) fn byte_len(&self) -> Result<usize> => Ok(splot_recon::visible_byte_len(self.frame.info())?);
        pub(crate) fn output_grain(&self, options: &crate::DecodeOptions) -> Option<&ActiveFilmGrain> => self.display_grain.as_ref().filter(|_| !options.skip_film_grain());
        pub(crate) fn validate_output_effects(&self) -> Result<()> => self.output_effects.validate_for_output();
        pub(crate) fn ready_frame(&self) -> Result<PipelineDecodedFrame> => self.frame.ready();
        #[cfg(feature = "block-evidence")]
        pub(crate) fn wait_ready_frame(&self) -> Result<PipelineDecodedFrame> => self.frame.wait_ready();
        pub(crate) fn wait_settled(&self) -> Result<()> => self.frame.wait_settled();
    }
}

#[cfg(test)]
impl PipelineDecodedFrame {
    pub(crate) fn frame(&self) -> &DecodedFrame<u8> {
        match self {
            Self::Eight(frame) => frame,
            Self::Ten(_) => panic!("frame() called on a 10-bit frame"),
        }
    }
}

impl FilmGrainSlots {
    #[cfg(test)]
    pub(super) fn update_from_obus(
        &mut self,
        obus: &[ObuEnvelope<'_>],
        seq: &SequenceHeader,
    ) -> Result<()> {
        for env in obus {
            if env.header.obu_type == ObuType::FilmGrain {
                self.update_from_obu(*env, seq)?;
            }
        }
        Ok(())
    }

    def_fns! {
        pub(super) fn retire(mut self, grain: &mut Vec<Self>) => {
            for slot in &mut self.models { if let Some(s) = slot.take() { self.retired.push(s.model); } }
            if !self.retired.is_empty() || self.updates.capacity() != 0 { grain.push(self); }
        };
        pub(super) fn update_from_obu(&mut self, env: ObuEnvelope<'_>, seq: &SequenceHeader) -> Result<()> => {
            super::output_effects::OutputEffectState::check_layer_bounds(env, seq, "film grain OBU", true)?;
            let mut reader = BitReader::new(env.payload, env.payload_offset());
            let updates = parse_film_grain_updates(&mut reader, &mut self.updates).map_err(|_| {
                unsupported_feature_at("film_grain_obu_parse", env.offset, "runtime film-grain synthesis requires a fully parseable film_grain_obu", "5.14")
            })?;
            for upd in updates {
                let slot = self.models[usize::from(upd.slot)].get_or_insert_with(|| FilmGrainSlot {
                    model: self.retired.pop().unwrap_or_default(),
                    embedded_layer_id: env.header.embedded_layer_id,
                    temporal_layer_id: env.header.temporal_layer_id,
                });
                slot.embedded_layer_id = env.header.embedded_layer_id;
                slot.temporal_layer_id = env.header.temporal_layer_id;
                if *slot.model == upd.model { continue; }
                if Arc::strong_count(&slot.model) > 1 && let Some(sp) = self.retired.iter_mut().find(|m| Arc::strong_count(m) == 1) {
                    core::mem::swap(sp, &mut slot.model);
                }
                if let Some(model) = Arc::get_mut(&mut slot.model) { core::mem::swap(model, &mut upd.model); }
                else { let old = core::mem::replace(&mut slot.model, Arc::new(core::mem::take(&mut upd.model))); self.retired.push(old); }
            }
            Ok(())
        };
        pub(super) fn active_for_core(&self, env: ObuEnvelope<'_>, core: &FrameHeaderCore, seq: &SequenceHeader, off: ByteOffset) -> Result<Option<ActiveFilmGrain>> => {
            let Some(cfg) = film_grain_config_for_core(core).filter(|c| c.apply_grain) else { return Ok(None) };
            let err = |reason, msg, spec| unsupported_feature_at(reason, off, msg, spec);
            let fgm_id = cfg.fgm_id.ok_or_else(|| err("film_grain_config_missing_fgm_id", "apply_grain frames must carry fgm_id for load_grain_model", "5.18.10.1"))?;
            let grain_seed = cfg.grain_seed.ok_or_else(|| err("film_grain_config_missing_seed", "apply_grain frames must carry grain_seed for film-grain synthesis", "5.18.10.1"))?;
            let slot = self.models.get(usize::from(fgm_id)).and_then(Option::as_ref)
                .ok_or_else(|| err("film_grain_model_unavailable", "apply_grain references an fgm_id whose model slot is unavailable", "6.17.10.1"))?;
            if !seq.general.mlayer_dependency_map.depends_on(env.header.embedded_layer_id, slot.embedded_layer_id)
                || !seq.general.tlayer_dependency_map.depends_on(env.header.embedded_layer_id, env.header.temporal_layer_id, slot.temporal_layer_id)
            {
                return Err(DecodeError::MalformedSource {
                    issue: DecodeSourceIssue::frame_header_conformance(off, None, "6.17.10.1", format!("film grain model fgm_id {fgm_id} violates active layer dependency maps")),
                });
            }
            Ok(Some(ActiveFilmGrain { model: slot.model.clone(), grain_seed }))
        };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
enum SequenceProfileError {
    #[error("seq_profile_idc {profile_idc} is reserved by Annex A.2 Table A.1")]
    Reserved { profile_idc: u8 },
    #[error(
        "chroma_format_idc {chroma_format_idc} is not permitted for seq_profile_idc {profile_idc} by Annex A.2 Table A.1"
    )]
    ChromaFormatMismatch {
        profile_idc: u8,
        chroma_format_idc: u8,
    },
    #[error(
        "max_mlayer_id {max_mlayer_id} exceeds embedded layer limit for seq_profile_idc {profile_idc} in Annex A.2 Table A.3"
    )]
    EmbeddedLayerLimitExceeded { profile_idc: u8, max_mlayer_id: u8 },
}

#[cfg(test)]
pub(crate) fn parse_frame_core(
    env: ObuEnvelope<'_>,
    seq: &SequenceHeader,
) -> Result<FrameHeaderCore> {
    parse_frame_core_with_reference(env, seq, None, true, None)
}

def_fns! {
    pub(crate) fn effective_allow_screen_content_tools(core: &FrameHeaderCore) -> bool =>
        core.allow_screen_content_tools.or_else(|| core.inter.as_ref().and_then(|i| i.allow_screen_content_tools)).unwrap_or(false);
    #[doc(hidden)]
    pub fn deblock_quant_deltas(seq: &SequenceHeader, core: &FrameHeaderCore) -> deblock::DeblockQuantDeltas =>
        match (core.quantization_params, seq.transform_quant_entropy) {
            (Some(q), Some(_)) => deblock::DeblockQuantDeltas::from_frame_quant(q, seq.base_uv_ac_delta_q()),
            _ => deblock::DeblockQuantDeltas::ZERO,
        };
    fn mismatched_slot_storage(frame: &PipelineFrameSlot) -> DecodeError => match frame {
        PipelineFrameSlot::Eight(_) => unsupported("unsupported_8bit_reference_for_10bit_decode", None, "inter decode pipeline requires reference frames to match the active 10-bit storage"),
        PipelineFrameSlot::Ten(_) => unsupported("unsupported_10bit_reference_retention", None, missing_capability_message!("reference.retention bit_depth=10")),
    };
    fn film_grain_config_for_core(core: &FrameHeaderCore) -> Option<FilmGrainConfig> => core.intra_tail.as_ref().map(|t| t.film_grain)
        .or(core.sef_film_grain).or_else(|| core.inter.as_ref().and_then(|i| i.tip_film_grain))
        .or(core.bridge_film_grain).or_else(|| core.inter_tail.as_ref().map(|t| t.film_grain));
    pub(crate) fn parse_sequence(env: ObuEnvelope<'_>) -> Result<SequenceHeader> => parse_sequence_reusing(env, None);
    pub(super) fn parse_sequence_reusing(env: ObuEnvelope<'_>, prev: Option<&SequenceHeader>) -> Result<SequenceHeader> => {
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        parse_sequence_header_reusing(&mut reader, prev).map_err(|e| DecodeError::MalformedSource {
            issue: DecodeSourceIssue::sequence_header_parse(env.offset, "5.4.1", e.to_string()),
        })
    };
    pub(super) fn validate_sequence(seq: &SequenceHeader, off: ByteOffset) -> Result<()> => {
        let g = &seq.general;
        if !seq.is_fully_parsed() { return Err(unsupported_at("sequence_header_not_fully_parsed", off, "decode runtime requires a fully parsed sequence header")); }
        let perr = |e: SequenceProfileError| DecodeError::MalformedSource { issue: DecodeSourceIssue::sequence_header_conformance(off, "A.2", e.to_string()) };
        validate_profile_chroma(g.seq_profile_idc, g.chroma_format_idc).map_err(perr)?;
        validate_profile_max_mlayer(g.seq_profile_idc, g.max_mlayer_id).map_err(perr)?;
        if seq.intra.is_none() { return Err(unsupported_at("missing_sequence_intra_config", off, "decode runtime requires a fully parsed sequence intra config")); }
        Ok(())
    };
    #[doc(hidden)]
    pub fn derive_visible_luma_rect(seq: &SequenceHeader, w: u32, h: u32) -> Result<PlaneRect> => {
        let g = &seq.general;
        Ok(derive_visible_luma_rect_from_offsets(g.cropping_window, g.max_frame_width.get(), g.max_frame_height.get(), w, h)?)
    };
    fn derive_visible_luma_rect_from_offsets(crop: CroppingWindow, max_w: u32, max_h: u32, fw: u32, fh: u32) -> splot_recon::Result<PlaneRect> => {
        let (fw, fh, mw, mh) = (u64::from(fw), u64::from(fh), u64::from(max_w), u64::from(max_h));
        let (left, right) = (u64::from(crop.left) * fw / mw, fw - u64::from(crop.right) * fw / mw);
        let (top, bottom) = (u64::from(crop.top) * fh / mh, fh - u64::from(crop.bottom) * fh / mh);
        let extent = |end: u64, start: u64, field| end.checked_sub(start).filter(|&v| v != 0).ok_or(ReconError::ZeroDimension { field }).and_then(crop_usize);
        PlaneRect::new(crop_usize(left)?, crop_usize(top)?, extent(right, left, "visible width")?, extent(bottom, top, "visible height")?)
    };
    fn crop_usize(val: u64) -> splot_recon::Result<usize> =>
        usize::try_from(val).map_err(|_| ReconError::ArithmeticOverflow { context: "sequence crop window" });
    fn validate_profile_max_mlayer(profile: ProfileIdc, max_m: EmbeddedLayerId) -> core::result::Result<(), SequenceProfileError> => {
        let profile_idc = profile.get();
        let max_allowed = match profile_idc { 0 => Some(0), 1 | 3 | 4 => Some(1), 2 => Some(2), _ => None };
        if let Some(lim) = max_allowed && max_m.get() > lim {
            return Err(SequenceProfileError::EmbeddedLayerLimitExceeded { profile_idc, max_mlayer_id: max_m.get() });
        }
        Ok(())
    };
    fn validate_profile_chroma(profile: ProfileIdc, chroma: ChromaFormatIdc) -> core::result::Result<(), SequenceProfileError> => {
        let profile_idc = profile.get();
        if profile.is_reserved() { return Err(SequenceProfileError::Reserved { profile_idc }); }
        if profile.allows_chroma(chroma) { Ok(()) } else { Err(SequenceProfileError::ChromaFormatMismatch { profile_idc, chroma_format_idc: chroma.get() }) }
    };
    pub(crate) fn parse_frame_core_with_reference(
        env: ObuEnvelope<'_>, seq: &SequenceHeader, mfh_record: Option<&MultiFrameHeaderRecord>,
        first_picture_in_tu: bool, reference_state: Option<&ReferenceHeaderState>,
    ) -> Result<FrameHeaderCore> => {
        super::output_effects::OutputEffectState::check_layer_bounds(env, seq, "frame OBU", true)?;
        let mut reader = BitReader::new(env.payload, env.payload_offset());
        if reader.read_bit().map_err(|_| unsupported_at("tile_group_prefix_parse", env.offset, "decode runtime requires a parseable first tile-group prefix"))? == 0 {
            return Err(unsupported_at("non_first_tile_group", env.offset, "decode runtime requires the frame header in the first tile group"));
        }
        let input = FrameHeaderParseInput {
            obu_type: env.header.obu_type, obu_mlayer_id: env.header.embedded_layer_id,
            obu_tlayer_id: env.header.temporal_layer_id, first_picture_in_tu,
            active_sequence: Some(seq), mfh_record, reference_state,
        };
        parse_frame_header_core(&mut reader, &input).map_err(|_| unsupported_at("frame_header_parse", env.offset, "decode runtime requires a fully parseable closed-loop-key frame header"))
    };
    /// AV2 § 5.18.2 `keyFrame` (from the OBU type, not `FrameType`) or `FrameType == SWITCH_FRAME`; consumed by the § 7.23 `RefValid` update.
    #[doc(hidden)]
    pub fn is_key_or_switch(core: &FrameHeaderCore) -> bool => core.is_key_frame || core.frame_type == Some(FrameType::Switch);
    #[doc(hidden)]
    pub fn frame_ref_update_from_core(
        core: &FrameHeaderCore, off: ByteOffset, mlayer: EmbeddedLayerId, tlayer: TemporalLayerId,
    ) -> Result<reference_buffer::FrameRefUpdate<'_>> => {
        let req = |reason, msg| unsupported_at(reason, off, msg);
        let refresh_frame_flags = core.refresh_frame_flags.ok_or_else(|| req("missing_refresh_frame_flags", "multi-frame decode requires a parsed refresh_frame_flags for the §7.23 update"))?;
        let sz = core.frame_size.ok_or_else(|| req("missing_frame_size_for_ref_update", "multi-frame decode requires a parsed frame size for the §7.23 update"))?;
        let quant = core.quantization_params.ok_or_else(|| req("missing_base_q_for_ref_update", "multi-frame decode requires a parsed base_q_idx for the §7.23 update"))?;
        let order_hint = core.display_order_hint().ok_or_else(|| req("missing_order_hint_for_ref_update", "the § 7.23 reference update requires a derived OrderHint"))?;
        let order_hint_lsb = core.order_hint_lsb.ok_or_else(|| req("missing_order_hint_lsb_for_ref_update", "the § 7.23 reference update requires OrderHintLsbs"))?;
        let (num_total_refs, saved_oh, saved_gm_params) = core.saved_global_motion_state();
        let (mut lr_counts, mut lr_banks) = ([0; 3], [None; 3]);
        if let Some(lr) = &core.lr_params {
            for (p, params) in lr.planes.iter().enumerate() {
                if params.frame_filters_on {
                    let bank = params.frame_filter_bank.as_ref();
                    lr_banks[p] = bank;
                    lr_counts[p] = bank.map_or_else(|| params.num_filter_classes.unwrap_or(1), |b| b.classes.len() as u8);
                }
            }
        }
        Ok(reference_buffer::FrameRefUpdate {
            refresh_frame_flags,
            facts: splot_core::headers::frame::RefSlotFacts {
                order_hint, order_hint_lsb, width: sz.width, height: sz.height,
                base_q_idx: quant.base_q_idx, delta_q_u_ac: quant.delta_q_u_ac, delta_q_v_ac: quant.delta_q_v_ac,
                implicit_output_frame: core.implicit_output_frame == Some(true),
                immediate_output_frame: core.immediate_output_frame == Some(true),
                frame_type: core.frame_type.unwrap_or(FrameType::Key),
                long_term_id: core.long_term_id.and_then(|id| u32::try_from(id).ok()),
                lr_frame_filter_class_counts: lr_counts, mlayer_id: mlayer.get(), tlayer_id: tlayer.get(), num_total_refs,
            },
            saved_gm: (saved_oh, saved_gm_params), lr_banks,
        })
    };
    pub(super) fn ensure_intra_header_complete(core: &FrameHeaderCore, off: ByteOffset) -> Result<()> =>
        if core.status != FrameHeaderParseStatus::IntraHeaderComplete {
            Err(unsupported_at("incomplete_frame_header", off, "decode runtime requires a complete intra frame header"))
        } else { Ok(()) };
}

#[cfg(test)]
mod sequence_profile_tests {
    use super::*;
    use crate::DecodeSourceIssueKind;
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};

    const INTRA_FIXTURE: &[u8] =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-intra-64x64-10bit.ivf");
    const PROFILE31_FIXTURE: &[u8] = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-profile31-mono-intra-16x16.ivf"
    );
    const ALL_CHROMA: [ChromaFormatIdc; 4] = [
        ChromaFormatIdc::Monochrome,
        ChromaFormatIdc::Yuv420,
        ChromaFormatIdc::Yuv422,
        ChromaFormatIdc::Yuv444,
    ];

    #[test]
    fn profile_chroma_table_reserved_and_truncated_sequence_checks() {
        let p31 = crate::prediction::inter::test_support::fixture_sequence_and_key_core(
            PROFILE31_FIXTURE,
        )
        .0;
        assert_eq!(
            (p31.general.seq_profile_idc, p31.general.chroma_format_idc),
            (ProfileIdc::Configurable, ChromaFormatIdc::Monochrome)
        );
        validate_sequence(&p31, ByteOffset::new(47)).unwrap();

        let (base, mut core) =
            crate::prediction::inter::test_support::fixture_sequence_and_key_core(INTRA_FIXTURE);
        for chroma in ALL_CHROMA {
            let mut s = base.clone();
            (s.general.seq_profile_idc, s.general.chroma_format_idc) =
                (ProfileIdc::Configurable, chroma);
            validate_sequence(&s, ByteOffset::new(47)).unwrap();
        }
        for profile_idc in 0_u8..=4 {
            for chroma in ALL_CHROMA {
                let ok = match profile_idc {
                    0..=2 => matches!(
                        chroma,
                        ChromaFormatIdc::Monochrome | ChromaFormatIdc::Yuv420
                    ),
                    3 => !matches!(chroma, ChromaFormatIdc::Yuv444),
                    _ => !matches!(chroma, ChromaFormatIdc::Yuv422),
                };
                assert_eq!(
                    validate_profile_chroma(ProfileIdc::from_bits(profile_idc), chroma).is_ok(),
                    ok
                );
            }
        }
        for profile_idc in 5_u8..=30 {
            for chroma in ALL_CHROMA {
                assert_eq!(
                    validate_profile_chroma(ProfileIdc::from_bits(profile_idc), chroma)
                        .unwrap_err(),
                    SequenceProfileError::Reserved { profile_idc }
                );
            }
        }
        for (pid, chroma, needle) in [
            (
                ProfileIdc::from_bits(5),
                base.general.chroma_format_idc,
                "seq_profile_idc 5 is reserved",
            ),
            (
                ProfileIdc::Main420Ip0,
                ChromaFormatIdc::Yuv444,
                "chroma_format_idc 2",
            ),
        ] {
            let mut s = base.clone();
            (s.general.seq_profile_idc, s.general.chroma_format_idc) = (pid, chroma);
            assert!(matches!(
                validate_sequence(&s, ByteOffset::new(47)).unwrap_err(),
                DecodeError::MalformedSource { issue }
                    if issue.kind() == DecodeSourceIssueKind::SequenceHeaderConformanceError
                        && issue.spec_section() == Some("A.2")
                        && issue.offset() == Some(ByteOffset::new(47))
                        && issue.message().contains(needle)
            ));
        }

        let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(INTRA_FIXTURE) else {
            panic!("fixture is IVF");
        };
        let env = *parsed
            .frames
            .iter()
            .flat_map(|f| &f.obus)
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        assert!(matches!(
            parse_sequence(ObuEnvelope { payload: &env.payload[..1], ..env }).unwrap_err(),
            DecodeError::MalformedSource { issue }
                if issue.kind() == DecodeSourceIssueKind::SequenceHeaderParseError
                    && issue.spec_section() == Some("5.4.1")
                    && issue.offset() == Some(env.offset)
        ));

        core.status = FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: "AV2-5.18-FRAME-HEADER",
        };
        assert!(matches!(
            ensure_intra_header_complete(&core, ByteOffset::new(74)),
            Err(DecodeError::UnsupportedFeature { unsupported })
                if unsupported.reason() == "incomplete_frame_header"
                    && unsupported.spec_section() == "7.1"
                    && unsupported.byte_offset() == Some(ByteOffset::new(74))
        ));
    }
}

#[cfg(test)]
mod crop_tests {
    use super::*;

    #[test]
    fn crop_window_scaling_and_nonpositive_rejection() {
        assert_eq!(
            derive_visible_luma_rect_from_offsets(
                CroppingWindow {
                    left: 2,
                    right: 4,
                    top: 6,
                    bottom: 8
                },
                64,
                64,
                64,
                64,
            )
            .unwrap(),
            PlaneRect::new(2, 6, 58, 50).unwrap()
        );
        assert_eq!(
            derive_visible_luma_rect_from_offsets(
                CroppingWindow {
                    left: 3,
                    right: 5,
                    top: 7,
                    bottom: 9
                },
                128,
                128,
                64,
                64,
            )
            .unwrap(),
            PlaneRect::new(1, 3, 61, 57).unwrap()
        );
        assert!(matches!(
            derive_visible_luma_rect_from_offsets(
                CroppingWindow {
                    left: 3,
                    right: 1,
                    top: 0,
                    bottom: 0
                },
                4,
                4,
                4,
                4,
            ),
            Err(ReconError::ZeroDimension {
                field: "visible width"
            })
        ));
    }
}

#[cfg(test)]
mod film_grain_layer_tests {
    use super::*;
    use crate::DecodeSourceIssueKind;
    use crate::prediction::inter::test_support::fixture_sequence_and_key_core;
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::bitio::BitReader;
    use splot_core::headers::sequence::parse_sequence_header;
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};

    const FGM_FIXTURE: &[u8] =
        include_bytes!("../../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");

    fn fgm_obus() -> (ObuEnvelope<'static>, ObuEnvelope<'static>) {
        let ParsedBitstream::Ivf(p) = parse_bitstream_partial(FGM_FIXTURE) else {
            panic!("fixture is IVF");
        };
        let find = |t| {
            *p.frames
                .iter()
                .flat_map(|f| &f.obus)
                .find(|o| o.header.obu_type == t)
                .unwrap()
        };
        (find(ObuType::FilmGrain), find(ObuType::ClosedLoopKey))
    }

    #[test]
    fn grain_snapshot_reuse_and_layer_dependency_enforcement() {
        let (seq, core) = fixture_sequence_and_key_core(FGM_FIXTURE);
        let (obu, frame_obu) = fgm_obus();
        let mut slots = FilmGrainSlots::default();
        let snap = |s: &FilmGrainSlots| {
            s.active_for_core(obu, &core, &seq, obu.offset)
                .unwrap()
                .unwrap()
        };
        slots.update_from_obu(obu, &seq).unwrap();
        let first = snap(&slots);
        let original = (*first.model).clone();
        let mut bytes = obu.payload.to_vec();
        let trail_bit = bytes
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, &b)| (b != 0).then(|| i * 8 + (7 - b.trailing_zeros() as usize)))
            .unwrap();
        let target = trail_bit - 1 - usize::from(obu.header.obu_type.is_extensible_obu());
        bytes[target / 8] ^= 1u8 << (7 - (target % 8));
        slots
            .update_from_obu(
                ObuEnvelope {
                    payload: &bytes,
                    ..obu
                },
                &seq,
            )
            .unwrap();
        let second = snap(&slots);
        assert!(*second.model != original && *first.model == original);
        let addr = Arc::as_ptr(&first.model);
        drop(first);
        assert!(
            slots
                .update_from_obu(
                    ObuEnvelope {
                        payload: &bytes[..bytes.len() / 2],
                        ..obu
                    },
                    &seq
                )
                .is_err()
        );
        assert_eq!(snap(&slots), second);
        slots.update_from_obu(obu, &seq).unwrap();
        let third = snap(&slots);
        assert!(
            *third.model == original
                && Arc::as_ptr(&third.model) == addr
                && *second.model != original
        );
        let mut retired = Vec::new();
        slots.retire(&mut retired);
        let mut slots = retired.pop().unwrap();
        assert!(
            slots.active_for_core(obu, &core, &seq, obu.offset).is_err()
                && *third.model == original
        );
        drop(third);
        slots.update_from_obu(obu, &seq).unwrap();
        assert_eq!(Arc::as_ptr(&snap(&slots).model), addr);

        let sparse_obu_bytes: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-tlayer4-sparse-dependencies.obu"
        );
        let sparse_obu = parse_annex_b_obus(sparse_obu_bytes)
            .unwrap()
            .into_iter()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let sparse_seq = parse_sequence_header(&mut BitReader::new(
            sparse_obu.payload,
            sparse_obu.payload_offset(),
        ))
        .unwrap();
        let mut tseq = seq.clone();
        (
            tseq.general.max_tlayer_id,
            tseq.general.tlayer_dependency_map,
        ) = (
            sparse_seq.general.max_tlayer_id,
            sparse_seq.general.tlayer_dependency_map,
        );
        let (mut fg, mut fr) = (obu, frame_obu);
        fg.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        let mut tslots = FilmGrainSlots::default();
        tslots.update_from_obus(&[fg], &tseq).unwrap();
        fr.header.temporal_layer_id = TemporalLayerId::from_bits(1);
        assert!(
            tslots
                .active_for_core(fr, &core, &tseq, fr.offset)
                .unwrap()
                .is_some()
        );
        fr.header.temporal_layer_id = TemporalLayerId::from_bits(2);
        assert!(matches!(
            tslots.active_for_core(fr, &core, &tseq, fr.offset),
            Err(DecodeError::MalformedSource { issue })
                if issue.kind() == DecodeSourceIssueKind::FrameHeaderConformanceError
                    && issue.spec_section() == Some("6.17.10.1")
                    && issue.message().contains("violates active layer dependency maps")
        ));

        let mut mseq = seq;
        let ml1 = EmbeddedLayerId::from_bits(1);
        mseq.general.max_mlayer_id = ml1;
        mseq.general.mlayer_dependency_map =
            splot_core::headers::sequence::MLayerDependencyMap::default_for(ml1);
        mseq.general.tlayer_dependency_map =
            splot_core::headers::sequence::TLayerDependencyMap::default_for(
                mseq.general.max_tlayer_id,
                ml1,
            );
        let (mut fg, mut fr) = (obu, frame_obu);
        fg.header.embedded_layer_id = EmbeddedLayerId::from_bits(2);
        assert!(matches!(
            FilmGrainSlots::default().update_from_obus(&[fg], &mseq),
            Err(DecodeError::MalformedSource { issue })
                if issue.kind() == DecodeSourceIssueKind::FrameHeaderConformanceError
                    && issue.spec_section() == Some("6.2.2")
                    && issue.message().contains("exceeds max_mlayer_id")
        ));
        fg.header.embedded_layer_id = ml1;
        let mut mslots = FilmGrainSlots::default();
        mslots.update_from_obus(&[fg], &mseq).unwrap();
        fr.header.embedded_layer_id = ml1;
        assert!(
            mslots
                .active_for_core(fr, &core, &mseq, fr.offset)
                .unwrap()
                .is_some()
        );
        fr.header.embedded_layer_id = EmbeddedLayerId::BASE;
        assert!(matches!(
            mslots.active_for_core(fr, &core, &mseq, fr.offset),
            Err(DecodeError::MalformedSource { issue })
                if issue.kind() == DecodeSourceIssueKind::FrameHeaderConformanceError
                    && issue.spec_section() == Some("6.17.10.1")
                    && issue.message().contains("violates active layer dependency maps")
        ));
    }
}
