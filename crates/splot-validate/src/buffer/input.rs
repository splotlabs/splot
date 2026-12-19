// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Collect model inputs at the validator's frame and metadata boundaries.

use super::{Group, ModelError, Parameters};
use crate::validator::streaming::run_session;
use crate::{
    StreamValidateError, ValidationCompletion, ValidationLimits, ValidationOptions,
    ValidationSession,
};
use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseStatus};
use splot_core::headers::sequence::{SequenceHeader, SequenceHeaderGeneral, Tier, TimingInfo};
use splot_core::level::level_rate_limits;
use splot_core::obu::{ObuPayload, ParsedObu, PayloadStatus};
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};
use splot_parser::{EffectiveContentInterpretation, FrameFacts, Obu, ObuFacts, Parser};
use std::io::Read;

struct Pending {
    general: SequenceHeaderGeneral,
    initial: u8,
    frame: u64,
    temporal: u8,
    random_access: bool,
    luma_samples: u64,
}

impl Pending {
    fn new(
        obu: &ObuEnvelope<'_>,
        core: &FrameHeaderCore,
        sequence: &SequenceHeader,
    ) -> Result<Self, ModelError> {
        use FrameHeaderParseStatus as S;
        if core.status.is_truncated_in_modeled_region() {
            return Err(ModelError::Malformed);
        }
        if !matches!(core.status, S::IntraHeaderComplete | S::InterHeaderComplete) {
            return Err(ModelError::UnavailableFrame);
        }
        if core.immediate_output_frame != Some(true) || core.show_existing_frame != Some(false) {
            return Err(ModelError::OutputOrder);
        }
        let general = sequence.general;
        if general.max_mlayer_id.get() != 0 {
            return Err(ModelError::Layer);
        }
        let initial = match general.seq_initial_display_delay_minus_1 {
            Some(delay) => delay,
            None => {
                sequence
                    .inter
                    .as_ref()
                    .ok_or(ModelError::MissingPresentation)?
                    .num_ref_frames
                    + 1
            }
        };
        let luma_samples = if core.frame_is_intra.ok_or(ModelError::Malformed)? {
            if core
                .intrabc
                .as_ref()
                .is_some_and(|p| p.allow_global_intrabc == Some(true))
            {
                return Err(ModelError::MissingPresentation);
            }
            let s = core.frame_size.as_ref().ok_or(ModelError::Malformed)?;
            u64::from(s.width) * u64::from(s.height)
        } else {
            u64::from(general.max_frame_width.get()) * u64::from(general.max_frame_height.get())
        };
        let ty = obu.header.obu_type;
        Ok(Self {
            general,
            initial,
            frame: obu.offset.get(),
            temporal: obu.header.temporal_layer_id.get(),
            random_access: matches!(
                ty,
                ObuType::ClosedLoopKey | ObuType::OpenLoopKey | ObuType::RasFrame
            ),
            luma_samples,
        })
    }

    fn parameters(
        &self,
        layer: ExtendedLayerId,
        clock: TimingInfo,
    ) -> Result<Parameters, ModelError> {
        let h = self.general;
        let (model, decode_tick) = (
            h.decoder_model_info.ok_or(ModelError::MissingTiming)?,
            h.num_units_in_decoding_tick
                .ok_or(ModelError::MissingTiming)?,
        );
        let ticks = clock
            .num_ticks_per_picture_minus_1
            .ok_or(ModelError::MissingPresentation)?;
        let limits = level_rate_limits(h.seq_level_idx.get()).ok_or(ModelError::NoRate)?;
        let kbps = match h.seq_tier {
            Tier::Main => limits.main_kbps,
            Tier::High => limits.high_kbps.ok_or(ModelError::NoRate)?,
        };
        let factor = h
            .seq_profile_idc
            .bitrate_factor_milli()
            .ok_or(ModelError::NoRate)?;
        if !(1..=90_000).contains(&model.decoder_buffer_delay) {
            return Err(ModelError::InvalidDelay);
        }
        Ok(Parameters {
            layer: layer.get(),
            bit_rate: u64::from(kbps) * u64::from(factor),
            decode_rate: limits.max_decode_rate,
            time_scale: clock.time_scale,
            decode_tick,
            display_interval: (u64::from(ticks) + 1) * u64::from(clock.num_units_in_display_tick),
            decoder_delay: model.decoder_buffer_delay,
            encoder_delay: model.encoder_buffer_delay,
            low_delay: model.low_delay_mode_flag,
            initial_display_delay_minus_1: self.initial,
        })
    }
}

pub(super) struct Observation {
    pub parameters: Parameters,
    pub group: Group,
}

#[derive(Default)]
struct Collector {
    /// Whether the current temporal unit has an OBU other than its delimiter.
    pending: bool,
    layer: Option<ExtendedLayerId>,
    frame: Option<Pending>,
    removal: Option<(u64, u32)>,
    coded_bits: u64,
    prefix_bits: u64,
    observations: Vec<Observation>,
}

impl Collector {
    fn observe(
        &mut self,
        parser: &Parser,
        obu: &Obu<'_>,
        facts: &ObuFacts<'_>,
    ) -> Result<(), ModelError> {
        let (layer, kind) = (obu.header.extended_layer_id, obu.header.obu_type);
        if !layer.is_global()
            && (*self.layer.get_or_insert(layer) != layer
                || obu.header.embedded_layer_id.get() != 0)
        {
            return Err(ModelError::Layer);
        }
        if kind != ObuType::TemporalDelimiter || !layer.is_global() {
            self.pending = true;
        } else if core::mem::take(&mut self.pending) {
            self.complete(parser)?;
        }
        let prefix = obu.prefix_span().len * 8;
        let add = |acc: u64, v: u64| acc.checked_add(v).ok_or(ModelError::Arithmetic);
        self.coded_bits = add(add(self.coded_bits, u64::from(obu.size) * 8)?, prefix)?;
        self.prefix_bits = add(self.prefix_bits, prefix)?;
        if matches!(
            kind,
            ObuType::Msdo | ObuType::AtlasSegment | ObuType::LayerConfigurationRecord
        ) {
            return Err(ModelError::Layer);
        }
        if kind.is_sef()
            || kind.is_tip_frame()
            || kind == ObuType::BridgeFrame
            || kind.is_leading_frame()
        {
            return Err(ModelError::OutputOrder);
        }
        if let Ok(ObuPayload {
            syntax: PayloadStatus::Parsed(ParsedObu::BufferRemovalTiming(timing)),
            tail: Some(Ok(())),
        }) = &facts.payload
        {
            if self.removal.is_some() || self.frame.is_some() {
                return Err(ModelError::OutputOrder);
            }
            let time = timing.extended_layer_time().ok_or(ModelError::Layer)?;
            self.removal = Some((obu.offset.get(), time));
        }
        if kind.is_tile_group()
            && let Some(core) = facts.frame.as_ref().and_then(FrameFacts::core)
        {
            if self.frame.is_some() {
                return Err(ModelError::OutputOrder);
            }
            let seq = parser
                .active_sequence(layer)
                .ok_or(ModelError::MissingTiming)?;
            self.frame = Some(Pending::new(obu, core, &seq.header)?);
        }
        Ok(())
    }

    fn complete(&mut self, parser: &Parser) -> Result<(), ModelError> {
        if self.observations.len() == 4096 {
            return Err(ModelError::Limit);
        }
        let frame = self.frame.take().ok_or(ModelError::OutputOrder)?;
        let layer = self.layer.ok_or(ModelError::Layer)?;
        let (timing, removal_time) = self.removal.take().ok_or(ModelError::MissingTiming)?;
        let EffectiveContentInterpretation::Signaled {
            origin,
            sequence_header: Some(seq),
            content,
            ..
        } = parser.content_interpretation(layer, EmbeddedLayerId::BASE)
        else {
            return Err(ModelError::MissingTiming);
        };
        let clock = content.timing_info.ok_or(ModelError::MissingTiming)?;
        self.observations.push(Observation {
            parameters: frame.parameters(layer, clock)?,
            group: Group {
                frame: frame.frame,
                timing,
                sequence: seq.get(),
                content: origin.get(),
                temporal: frame.temporal,
                embedded: 0,
                coded_bits: std::mem::take(&mut self.coded_bits),
                prefix_bits: std::mem::take(&mut self.prefix_bits),
                removal_time,
                random_access: frame.random_access,
                luma_samples: frame.luma_samples,
            },
        });
        Ok(())
    }
}

pub(super) fn collect(
    input: impl Read,
    limits: ValidationLimits,
    stop: impl FnMut() -> bool,
) -> Result<Vec<Observation>, ModelError> {
    use ValidationCompletion as C;
    let (mut collector, mut session, mut result) = (
        Collector::default(),
        ValidationSession::new(ValidationOptions::default(), 0),
        Ok(()),
    );
    match run_session(
        &mut session,
        TemporalUnitReader::with_max_unit_bytes(input, limits.max_unit_bytes),
        Some(limits),
        stop,
        |p, obu, f| {
            if result.is_ok() {
                result = collector.observe(p, obu, f);
            }
        },
    ) {
        C::Cancelled => return Err(ModelError::Cancelled),
        C::ObuLimit { .. } | C::InputError(StreamValidateError::UnitTooLarge { .. }) => {
            return Err(ModelError::Limit);
        }
        C::InputError(_) => return Err(ModelError::Read),
        C::MalformedInput => return Err(ModelError::Malformed),
        C::EndOfInput => {}
    }
    if session.counts().errors != 0 || session.coverage().malformed_units != 0 {
        return Err(ModelError::Malformed);
    }
    result?;
    if collector.frame.is_none() && collector.observations.is_empty() {
        return Err(ModelError::MissingTiming);
    }
    collector.complete(session.parser())?;
    Ok(collector.observations)
}
