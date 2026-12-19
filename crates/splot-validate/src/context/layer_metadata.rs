// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Layer metadata evidence from AV2 § 6.14 and § 7.3.8.11.

use super::*;
use splot_parser::EffectiveContentInterpretation;

/// Tracks effective CI from ordered AV2 OBU envelopes for one stream.
pub struct LayerMetadataTracker {
    parser: Parser,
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
        let mut parser = external_parser(&options);
        if options.has_external_hls() {
            parser.expect_external_configuration();
        }
        Self {
            parser,
            tu_index: 0,
            pending: false,
        }
    }

    /// Observes an OBU, returning the completed TU index when a global temporal delimiter closes a pending TU (`None` otherwise).
    pub fn observe(&mut self, obu: &ObuEnvelope<'_>) -> Option<u64> {
        self.parser.observe(obu);
        let header = &obu.header;
        if header.obu_type != ObuType::TemporalDelimiter || !header.extended_layer_id.is_global() {
            self.pending = true;
            return None;
        }
        let done = core::mem::take(&mut self.pending).then_some(self.tu_index);
        self.tu_index = self.tu_index.saturating_add(1);
        done
    }

    /// Completes the last pending TU at clean end of input.
    pub fn finish(&mut self) -> Option<u64> {
        self.parser.end_temporal_unit();
        core::mem::take(&mut self.pending).then_some(self.tu_index)
    }

    /// Returns CI evidence at the last completed temporal unit.
    #[must_use]
    pub fn content_interpretation(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> EffectiveContentInterpretation<'_> {
        self.parser.content_interpretation(xlayer, mlayer)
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
