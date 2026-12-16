// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Content interpretation parameters of the embedded layers (AV2 § 6.14 and § 7.3.8.11).

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::sequence::{MAX_NUM_MLAYERS, MLayerPresenceMap};
use splot_core::obu::{ObuPayload, ParsedObu, PayloadStatus};
use splot_core::span::ByteOffset;
use splot_core::types::EmbeddedLayerId;

/// The content interpretation of one embedded layer after a complete temporal unit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EffectiveContentInterpretation<'a> {
    /// The observed stream does not establish the layer's state.
    Unavailable,
    /// The layer uses the AV2 unspecified defaults.
    Unspecified {
        /// Header offset of the CLK or OLK, or of the RAS frame at the start, that initialized
        /// this state.
        reset: ByteOffset,
        /// The source layers in order from the nearest source to the layer whose defaults were initialized.
        inherited_from: &'a [EmbeddedLayerId],
    },
    /// A CI OBU established the layer's parameters directly or by inheritance.
    Signaled {
        /// Header offset of the CLK or OLK, or of the RAS frame at the start, that initialized
        /// this state.
        reset: ByteOffset,
        /// Header offset of the CI OBU that supplied the parameters.
        origin: ByteOffset,
        /// The source layers in order from the nearest source to the origin.
        inherited_from: &'a [EmbeddedLayerId],
        /// Header offset of the activated sequence header.
        sequence_header: Option<ByteOffset>,
        /// The parsed syntax of the source CI OBU.
        content: &'a ContentInterpretation,
    },
}

#[derive(Debug, Clone)]
enum LayerContent {
    Unavailable,
    Unspecified(Vec<EmbeddedLayerId>),
    Signaled(ByteOffset, Vec<EmbeddedLayerId>, ContentInterpretation),
}

/// The frame that initializes the parameters at the end of its temporal unit.
#[derive(Debug)]
pub(crate) struct ContentReset {
    pub(crate) offset: ByteOffset,
    pub(crate) sequence_header: Option<ByteOffset>,
    pub(crate) max_mlayer: EmbeddedLayerId,
    pub(crate) presence: MLayerPresenceMap,
}

/// What the last initializing frame in the current temporal unit does.
#[derive(Debug, Default)]
enum PendingReset {
    #[default]
    Absent,
    WithoutHeader,
    Usable(ContentReset),
}

/// The state of one extended layer.
#[derive(Debug, Default)]
pub(crate) struct ContentState {
    declared: [Option<LayerContent>; MAX_NUM_MLAYERS],
    reset: PendingReset,
    active: Option<(ContentReset, Vec<LayerContent>)>,
}

impl ContentState {
    pub(crate) fn declare(&mut self, obu: &ObuEnvelope<'_>, payload: Option<&ObuPayload<'_>>) {
        let slot = &mut self.declared[usize::from(obu.header.embedded_layer_id.get())];
        let Some(ObuPayload {
            syntax: PayloadStatus::Parsed(ParsedObu::ContentInterpretation(content)),
            tail: Some(Ok(())),
        }) = payload
        else {
            *slot = Some(LayerContent::Unavailable);
            return;
        };
        match slot {
            None => *slot = Some(LayerContent::Signaled(obu.offset, Vec::new(), *content)),
            Some(LayerContent::Signaled(_, _, first)) if first.information_differs(content) => {
                *slot = Some(LayerContent::Unavailable);
            }
            Some(_) => {}
        }
    }

    pub(crate) fn reset(&mut self, reset: Option<ContentReset>) {
        self.reset = reset.map_or(PendingReset::WithoutHeader, PendingReset::Usable);
    }

    pub(crate) const fn is_uninitialized(&self) -> bool {
        self.active.is_none() && matches!(self.reset, PendingReset::Absent)
    }

    /// Applies the resets and the OBUs of a complete temporal unit.
    pub(crate) fn end_temporal_unit(&mut self, external: bool) {
        let declared = core::mem::take(&mut self.declared);
        match core::mem::take(&mut self.reset) {
            PendingReset::Absent => {}
            PendingReset::WithoutHeader => self.active = None,
            PendingReset::Usable(reset) => {
                let layers = resolve(&reset, declared, external);
                self.active = Some((reset, layers));
            }
        }
    }

    pub(crate) fn effective(&self, mlayer: EmbeddedLayerId) -> EffectiveContentInterpretation<'_> {
        let Some((reset, layers)) = &self.active else {
            return EffectiveContentInterpretation::Unavailable;
        };
        match layers.get(usize::from(mlayer.get())) {
            Some(LayerContent::Signaled(origin, chain, content)) => {
                EffectiveContentInterpretation::Signaled {
                    reset: reset.offset,
                    origin: *origin,
                    inherited_from: chain,
                    sequence_header: reset.sequence_header,
                    content,
                }
            }
            Some(LayerContent::Unspecified(chain)) => EffectiveContentInterpretation::Unspecified {
                reset: reset.offset,
                inherited_from: chain,
            },
            Some(LayerContent::Unavailable) | None => EffectiveContentInterpretation::Unavailable,
        }
    }
}

fn resolve(
    reset: &ContentReset,
    mut declared: [Option<LayerContent>; MAX_NUM_MLAYERS],
    external: bool,
) -> Vec<LayerContent> {
    let present = core::array::from_fn(|i| declared[i].is_some());
    let sources = reset.presence.content_interpretation_sources(present);
    let mut layers: Vec<LayerContent> = Vec::new();
    let count = usize::from(reset.max_mlayer.get()) + 1;
    for (own, source) in declared.iter_mut().zip(sources).take(count) {
        let content = match (own.take(), source) {
            (Some(content), _) => content,
            (None, _) if external => LayerContent::Unavailable,
            (None, None) => LayerContent::Unspecified(Vec::new()),
            (None, Some(source)) => {
                let mut content = layers[usize::from(source.get())].clone();
                if let LayerContent::Signaled(_, chain, _) | LayerContent::Unspecified(chain) =
                    &mut content
                {
                    chain.insert(0, source);
                }
                content
            }
        };
        layers.push(content);
    }
    layers
}
