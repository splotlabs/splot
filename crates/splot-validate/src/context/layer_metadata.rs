// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Layer metadata evidence from AV2 § 6.14 and § 7.3.8.11.

use super::*;

/// Effective content interpretation for one embedded layer at a completed TU.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EffectiveContentInterpretation<'a> {
    /// The observed stream does not establish the layer's state.
    Unavailable,
    /// The layer uses the AV2 unspecified defaults.
    Unspecified {
        /// Header offset of the CLK or OLK that initialized this state.
        reset: ByteOffset,
        /// The source layers in order from the nearest source to the layer whose defaults were initialized.
        inherited_from: &'a [EmbeddedLayerId],
    },
    /// A CI OBU established the layer's parameters directly or by inheritance.
    Signaled {
        /// Header offset of the CLK or OLK that initialized this state.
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

#[derive(Debug)]
enum CiLayer {
    Unavailable,
    Unspecified(Vec<MId>),
    Signaled(Off, Vec<MId>, ContentInterpretation),
}

type CiEpoch = (Off, Option<Off>, Vec<CiLayer>);
type Rap = (Off, Option<Off>, MId, MLayerPresenceMap);

/// Tracks effective CI from ordered AV2 OBU envelopes for one stream.
pub struct LayerMetadataTracker {
    parser: Parser,
    unknown_inheritance: bool,
    active_ci: BTreeMap<XId, CiEpoch>,
    pending_ci: BTreeMap<(XId, MId), CiLayer>,
    pending_rap: BTreeMap<XId, Option<Rap>>,
    tu_index: u64,
    pending: bool,
}

impl LayerMetadataTracker {
    /// Creates an empty tracker with the supplied external HLS options.
    #[must_use]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "keeps the published signature"
    )]
    pub fn new(options: ValidationOptions) -> Self {
        Self {
            parser: external_parser(&options),
            unknown_inheritance: options.has_external_hls(),
            active_ci: BTreeMap::new(),
            pending_ci: BTreeMap::new(),
            pending_rap: BTreeMap::new(),
            tu_index: 0,
            pending: false,
        }
    }

    /// Observes an OBU, returning the completed TU index when a global temporal delimiter closes a pending TU (`None` otherwise).
    pub fn observe(&mut self, obu: &ObuEnvelope<'_>) -> Option<u64> {
        let (x, ty) = (obu.header.extended_layer_id, obu.header.obu_type);
        let facts = self.parser.observe(obu);
        if ty == ObuType::TemporalDelimiter && x.is_global() {
            let done = self.finish();
            self.tu_index = self.tu_index.saturating_add(1);
            return done;
        }
        self.pending = true;
        if x.is_global() {
            return None;
        }
        match ty {
            ObuType::ContentInterpretation => self.observe_ci(obu, &facts),
            ObuType::ClosedLoopKey | ObuType::OpenLoopKey => self.observe_rap(obu, &facts),
            _ => {}
        }
        None
    }

    fn observe_ci(&mut self, obu: &Env<'_>, facts: &ObuFacts<'_>) {
        let key = (obu.header.extended_layer_id, obu.header.embedded_layer_id);
        if let Ok(ObuPayload {
            syntax: PayloadStatus::Parsed(ParsedObu::ContentInterpretation(c)),
            tail: Some(Ok(())),
        }) = &facts.payload
        {
            match self.pending_ci.entry(key) {
                Entry::Vacant(e) => {
                    e.insert(CiLayer::Signaled(obu.offset, Vec::new(), *c));
                }
                Entry::Occupied(mut e) if matches!(e.get(), CiLayer::Signaled(_, _, v) if v.information_differs(c)) =>
                {
                    e.insert(CiLayer::Unavailable);
                }
                Entry::Occupied(_) => {}
            }
        } else {
            self.pending_ci.insert(key, CiLayer::Unavailable);
        }
    }

    fn observe_rap(&mut self, obu: &Env<'_>, facts: &ObuFacts<'_>) {
        if matches!(
            &facts.payload,
            Ok(ObuPayload {
                syntax: PayloadStatus::PrefixParsed {
                    prefix: FramePayloadPrefix::TileGroup(group),
                    ..
                },
                ..
            }) if !group.is_first_tile_group
        ) {
            return;
        }
        let x = obu.header.extended_layer_id;
        let rap = facts
            .sequence
            .and_then(SequenceReference::id)
            .and_then(|id| self.parser.sequence(x, id))
            .filter(|seq| {
                let (m, t) = (obu.header.embedded_layer_id, obu.header.temporal_layer_id);
                let mfh = facts.frame_header_prefix().map(|p| p.cur_mfh_id);
                seq.header.is_fully_parsed()
                    && mfh.is_some_and(|id| {
                        id.is_zero()
                            || self.parser.multi_frame_headers(x).is_some_and(|table| {
                                table.resolve_for_frame(id, &seq.header, m, t).is_ok()
                            })
                    })
            })
            .map(|seq| {
                let general = &seq.header.general;
                let presence = general.mlayer_dependency_map.presence_map();
                (obu.offset, seq.offset, general.max_mlayer_id, presence)
            });
        self.pending_rap.insert(x, rap);
    }

    /// Completes the last pending TU at clean end of input.
    pub fn finish(&mut self) -> Option<u64> {
        if !core::mem::take(&mut self.pending) {
            return None;
        }
        for (x, rap) in core::mem::take(&mut self.pending_rap) {
            if let Some(rap) = rap {
                let ep = self.resolve_ci(x, rap);
                self.active_ci.insert(x, ep);
            } else {
                self.active_ci.remove(&x);
            }
        }
        self.pending_ci.clear();
        Some(self.tu_index)
    }

    /// Returns CI evidence at the last completed temporal unit.
    #[must_use]
    pub fn content_interpretation(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> EffectiveContentInterpretation<'_> {
        let Some((reset, seq_off, layers)) = self.active_ci.get(&xlayer) else {
            return EffectiveContentInterpretation::Unavailable;
        };
        match layers.get(usize::from(mlayer.get())) {
            Some(CiLayer::Signaled(origin, chain, content)) => {
                EffectiveContentInterpretation::Signaled {
                    reset: *reset,
                    origin: *origin,
                    inherited_from: chain,
                    sequence_header: *seq_off,
                    content,
                }
            }
            Some(CiLayer::Unspecified(chain)) => EffectiveContentInterpretation::Unspecified {
                reset: *reset,
                inherited_from: chain,
            },
            Some(CiLayer::Unavailable) | None => EffectiveContentInterpretation::Unavailable,
        }
    }

    fn resolve_ci(&mut self, x: XId, (reset, seq_off, max_m, pres): Rap) -> CiEpoch {
        let decl =
            core::array::from_fn(|i| self.pending_ci.contains_key(&(x, MId::from_bits(i as u8))));
        let mut layers = Vec::new();
        for (i, src) in pres
            .content_interpretation_sources(decl)
            .into_iter()
            .enumerate()
            .take(usize::from(max_m.get()) + 1)
        {
            let val = if let Some(d) = self.pending_ci.remove(&(x, MId::from_bits(i as u8))) {
                d
            } else if self.unknown_inheritance {
                CiLayer::Unavailable
            } else if let Some(s) = src {
                let prepend =
                    |chain: &[MId]| core::iter::once(s).chain(chain.iter().copied()).collect();
                match &layers[usize::from(s.get())] {
                    CiLayer::Signaled(o, chain, c) => CiLayer::Signaled(*o, prepend(chain), *c),
                    CiLayer::Unavailable => CiLayer::Unavailable,
                    CiLayer::Unspecified(chain) => CiLayer::Unspecified(prepend(chain)),
                }
            } else {
                CiLayer::Unspecified(Vec::new())
            };
            layers.push(val);
        }
        (reset, seq_off, layers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};

    const CI_2FRAME: &[u8] = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf"
    );

    #[test]
    fn ci_tracking_resets_and_inheritance() {
        let (x, m0, m1, m2) = (
            XId::from_bits(0),
            MId::BASE,
            MId::from_bits(1),
            MId::from_bits(2),
        );
        let ivf = |b| match parse_bitstream_partial(b) {
            ParsedBitstream::Ivf(p) => p,
            ParsedBitstream::AnnexB(_) => panic!("IVF"),
        };
        let p = ivf(CI_2FRAME);
        let mut t = LayerMetadataTracker::new(Opt::default());
        for o in &p.frames[0].obus {
            assert_eq!(t.observe(o), None);
        }
        assert_eq!(
            t.content_interpretation(x, m0),
            EffectiveContentInterpretation::Unavailable
        );
        assert_eq!(t.observe(&p.frames[1].obus[0]), Some(1));
        assert!(
            matches!(t.content_interpretation(x, m0), EffectiveContentInterpretation::Signaled { reset, origin, inherited_from, .. } if reset.get() == 83 && origin.get() == 71 && inherited_from.is_empty())
        );
        assert_eq!(
            t.content_interpretation(GLOBAL_XLAYER_ID, m0),
            EffectiveContentInterpretation::Unavailable
        );

        let p2 = ivf(include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-2tile-2group-intra-128x64-q80.ivf"
        ));
        let mut t2 = LayerMetadataTracker::new(Opt::default());
        p2.frames[0].obus.iter().for_each(|o| {
            t2.observe(o);
        });
        assert_eq!(t2.finish(), Some(1));
        assert_eq!(
            t2.content_interpretation(x, m0),
            EffectiveContentInterpretation::Unspecified {
                reset: Off::new(60),
                inherited_from: &[]
            }
        );

        let p3 = ivf(include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-frame-olk-leading-64x64.ivf"
        ));
        let ci = parse_annex_b_obus(&CI_2FRAME[70..82]).unwrap()[0];
        let mut t3 = LayerMetadataTracker::new(Opt::default());
        p3.frames[0].obus[..2].iter().for_each(|o| {
            t3.observe(o);
        });
        t3.observe(&Env {
            offset: Off::new(69),
            ..ci
        });
        t3.observe(&p3.frames[0].obus[2]);
        for o in &p3.frames[1].obus[..3] {
            if t3.observe(o).is_some() {
                assert!(
                    matches!(t3.content_interpretation(x, m0), EffectiveContentInterpretation::Signaled { origin, .. } if origin.get() == 69)
                );
            }
        }
        assert_eq!(t3.observe(&p3.frames[1].obus[3]), Some(2));
        assert!(
            matches!(t3.content_interpretation(x, m0), EffectiveContentInterpretation::Unspecified { reset, .. } if reset.get() == 141)
        );

        let mut t4 = LayerMetadataTracker::new(Opt::default());
        for o in parse_annex_b_obus(include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-mlayer3-ci-default-priority.obu"
        ))
        .unwrap()
        {
            t4.observe(&o);
        }
        assert_eq!(t4.finish(), Some(1));
        assert!(
            matches!(t4.content_interpretation(x, m0), EffectiveContentInterpretation::Signaled { origin, content, .. } if origin == Off::new(35) && content.derived_color().code_points.color_primaries == 1)
        );
        assert_eq!(
            t4.content_interpretation(x, m1),
            EffectiveContentInterpretation::Unspecified {
                reset: Off::new(504),
                inherited_from: &[]
            }
        );
        assert_eq!(
            t4.content_interpretation(x, m2),
            EffectiveContentInterpretation::Unspecified {
                reset: Off::new(504),
                inherited_from: &[m1]
            }
        );

        let ml = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-mlayer2-reproducible-8bit.obu"
        );
        let bytes = [&ml[..33], &CI_2FRAME[70..82], &ml[33..525], &ml[..525]].concat();
        let obus = parse_annex_b_obus(&bytes).unwrap();
        let snap = crate::ExternalHlsObjects::from_annex_b(&CI_2FRAME[46..70]).unwrap();
        for external_hls in [ExternalHlsMode::Disabled, ExternalHlsMode::Objects(snap)] {
            let mut t5 = LayerMetadataTracker::new(Opt { external_hls });
            for o in &obus {
                if t5.observe(o).is_some() {
                    assert!(
                        matches!(t5.content_interpretation(x, m1), EffectiveContentInterpretation::Signaled { origin, inherited_from, .. } if origin.get() == 34 && inherited_from == [m0])
                    );
                }
            }
            assert!(t5.finish().is_some());
            assert!(
                matches!(t5.content_interpretation(x, m1), EffectiveContentInterpretation::Unspecified { reset, .. } if reset.get() == 572)
            );
        }
    }
}
