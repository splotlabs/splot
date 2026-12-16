// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stream configuration and random access evidence, as an external crate uses them.
#![expect(clippy::unwrap_used)]

mod common;

use common::{obu_type, units};
use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};
use splot_parser::{
    AccessDependency as Needs, EffectiveContentInterpretation as Content, Parser, RandomAccess,
    RandomAccessKind as Kind, StreamInfo,
};

type Unit = Vec<Vec<u8>>;

const X0: ExtendedLayerId = ExtendedLayerId::from_bits(0);

const fn m(id: u8) -> EmbeddedLayerId {
    EmbeddedLayerId::from_bits(id)
}

/// Parses one unit. Returns the random access evidence and the layers whose configuration changed.
fn observe(parser: &mut Parser, unit: &[Vec<u8>]) -> (Vec<RandomAccess>, Vec<u8>) {
    let bytes = unit.concat();
    let access = parser
        .obus(&bytes, ByteOffset::new(1000))
        .filter_map(|item| item.unwrap().1.frame?.random_access)
        .collect();
    let end = parser.end_temporal_unit();
    (
        access,
        end.changed_layers
            .iter()
            .map(ExtendedLayerId::get)
            .collect(),
    )
}

fn without(unit: &Unit, ty: ObuType) -> Unit {
    let kept: Unit = unit.iter().filter(|o| obu_type(o) != ty).cloned().collect();
    assert_ne!(&kept, unit, "{ty:?}");
    kept
}

fn info(parser: &Parser, mlayer: u8) -> StreamInfo {
    *parser.stream_info(X0, m(mlayer)).unwrap()
}

#[test]
fn only_an_active_and_different_configuration_is_a_change() {
    let same = units("syn-2seq-compatible-intra-64x64.obu");
    let mut parser = Parser::new();
    assert_eq!(parser.stream_info(X0, m(0)), None);
    assert_eq!(observe(&mut parser, &same[0]).1, [0]);
    assert_eq!(observe(&mut parser, &same[1]).1, []);

    let cropped = units("syn-2seq-crop-intra-64x64.obu");
    let mut parser = Parser::new();
    let header = cropped[1]
        .iter()
        .find(|o| obu_type(o) == ObuType::SequenceHeader);
    let mut inactive = cropped[0].clone();
    inactive.push(header.unwrap().clone());
    assert_eq!(observe(&mut parser, &inactive).1, [0]);
    let full = info(&parser, 0);
    assert_eq!(full.visible_size(), Some((64, 64)));
    assert_eq!(observe(&mut parser, &cropped[0]).1, []);
    assert_eq!(observe(&mut parser, &cropped[1]).1, [0]);
    let visible = info(&parser, 0);
    assert_eq!(visible.visible_size(), Some((60, 60)));
    assert_eq!(visible.max_frame_width, full.max_frame_width);

    parser.reset();
    assert_eq!(parser.stream_info(X0, m(0)), None);
    assert_eq!(observe(&mut parser, &cropped[0]).1, [0]);
    assert_eq!(info(&parser, 0), full);
}

#[test]
fn embedded_layers_have_inherited_default_and_unknown_content() {
    let unit = &units("syn-mlayer3-ci-default-priority.obu")[0];
    let mut parser = Parser::new();
    observe(&mut parser, unit);
    assert!(matches!(
        parser.content_interpretation(X0, m(0)),
        Content::Signaled { inherited_from, .. } if inherited_from.is_empty()
    ));
    assert!(matches!(
        parser.content_interpretation(X0, m(2)),
        Content::Unspecified { inherited_from, .. } if inherited_from == [m(1)]
    ));
    assert_eq!(
        parser.content_interpretation(X0, m(3)),
        Content::Unavailable
    );
    assert_eq!(
        info(&parser, 0).color.unwrap().code_points.color_primaries,
        1
    );
    assert_eq!(info(&parser, 2).color, None);
    assert_eq!(parser.stream_info(X0, m(3)), None);

    let mut parser = Parser::new();
    parser.expect_external_configuration();
    observe(&mut parser, unit);
    assert!(matches!(
        parser.content_interpretation(X0, m(0)),
        Content::Signaled { .. }
    ));
    assert_eq!(
        parser.content_interpretation(X0, m(2)),
        Content::Unavailable
    );

    let inherits = units("syn-mlayer2-reproducible-8bit.obu");
    let source = units("syn-output-ci-2frame-64x64.ivf");
    let mut source = source[0].iter();
    let content = source.find(|o| obu_type(o) == ObuType::ContentInterpretation);
    let first_frame = inherits[0]
        .iter()
        .position(|o| obu_type(o) == ObuType::ClosedLoopKey);
    let mut unit = inherits[0].clone();
    unit.insert(first_frame.unwrap(), content.unwrap().clone());
    let mut parser = Parser::new();
    observe(&mut parser, &unit);
    assert!(matches!(
        parser.content_interpretation(X0, m(1)),
        Content::Signaled { inherited_from, .. } if inherited_from == [m(0)]
    ));
    let timing = info(&parser, 1).timing.unwrap();
    assert_eq!(
        (timing.time_scale, timing.num_units_in_display_tick),
        (30, 1)
    );

    assert_eq!(observe(&mut parser, &inherits[0]).1, [0]);
    assert_eq!(info(&parser, 1).timing, None);
}

#[test]
fn random_access_names_the_process_and_the_missing_objects() {
    let access = |name: &str| {
        let (mut parser, mut found) = (Parser::new(), Vec::new());
        for (index, unit) in units(name).iter().enumerate() {
            for a in observe(&mut parser, unit).0 {
                assert_eq!(a.unit_offset.get(), 1001);
                found.push((index, a.kind, a.is_sufficient(), a.missing));
            }
        }
        found
    };
    let closed = (0, Kind::ClosedLoopKey, Some(true), vec![]);
    assert_eq!(
        access("syn-frame-olk-leading-64x64.ivf"),
        [closed.clone(), (1, Kind::OpenLoopKey, Some(true), vec![])]
    );
    assert_eq!(
        access("syn-hidden-clk-ras-initial-tu-64x64.ivf"),
        std::slice::from_ref(&closed)
    );
    let ras = access("syn-frame-ras-64x64.ivf");
    assert_eq!(ras[0], closed);
    for (_, kind, sufficient, missing) in &ras[1..] {
        assert_eq!((*kind, *sufficient), (Kind::RasFrame, Some(false)));
        assert_eq!(missing, &[Needs::LongTermFrame(0)]);
    }
    assert_eq!(ras.len(), 4);

    let cases = [
        (
            "syn-2frame-mfh-inter-64x64-q160.ivf",
            ObuType::MultiFrameHeader,
            false,
        ),
        (
            "syn-2frame-lcr-inter-64x64-q160.ivf",
            ObuType::LayerConfigurationRecord,
            true,
        ),
        ("syn-filmgrain-intra-64x64.ivf", ObuType::FilmGrain, true),
    ];
    for (name, ty, complete) in cases {
        let unit = &units(name)[0];
        let (mut parser, bare) = (Parser::new(), without(unit, ty));
        let first = &observe(&mut parser, &bare).0[0];
        assert!(
            matches!(
                (ty, &first.missing[..]),
                (ObuType::MultiFrameHeader, [Needs::MultiFrameHeader(_)])
                    | (
                        ObuType::LayerConfigurationRecord,
                        [Needs::LayerConfigurationRecord(_)]
                    )
                    | (ObuType::FilmGrain, [Needs::FilmGrainModel(_)])
            ),
            "{name}: {first:?}"
        );
        assert_eq!(
            (first.complete, first.is_sufficient()),
            (complete, Some(false)),
            "{name}"
        );
        assert_eq!(observe(&mut parser, unit).0[0].missing, []);
        let later = &observe(&mut parser, &bare).0[0];
        assert_eq!(
            (&later.missing, later.complete),
            (&first.missing, true),
            "{name}"
        );
    }
}

#[test]
fn random_access_distinguishes_missing_external_and_unreadable_headers() {
    let unit = &units("syn-2seq-crop-intra-64x64.obu")[1];
    let bare = without(unit, ObuType::SequenceHeader);
    let needs = vec![Needs::SequenceHeader(0)];
    let mut parser = Parser::new();
    let unknown = &observe(&mut parser, &bare).0[0];
    assert_eq!((&unknown.missing, unknown.complete), (&needs, false));
    assert_eq!(parser.stream_info(X0, m(0)), None);

    observe(&mut parser, unit);
    let header = parser.active_sequence(X0).unwrap().header.clone();
    let earlier = &observe(&mut parser, &bare).0[0];
    assert_eq!((&earlier.missing, earlier.complete), (&needs, true));

    parser.reset();
    parser.provide_sequence_header(X0, header);
    let (external, changed) = observe(&mut parser, &bare);
    assert_eq!(
        (external[0].is_sufficient(), changed),
        (Some(true), vec![0])
    );
    assert_eq!(info(&parser, 0).visible_size(), Some((60, 60)));

    let mut broken = unit.clone();
    let frame = broken.last_mut().unwrap();
    frame.truncate(5);
    frame[0] = 4;
    let malformed = &observe(&mut Parser::new(), &broken).0[0];
    assert_eq!(malformed.kind, Kind::ClosedLoopKey);
    assert_eq!(
        (&malformed.missing[..], malformed.is_sufficient()),
        (&[][..], None)
    );
}
