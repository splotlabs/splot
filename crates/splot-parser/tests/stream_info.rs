// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stream configuration and random access evidence, as an external crate uses them.
#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use common::{obu_type, units};
use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType,
};
use splot_parser::{
    AccessDependency as Needs, EffectiveContentInterpretation as Content, Obus, Parser,
    RandomAccess, RandomAccessKind as Kind, StreamInfo,
};

type Unit = Vec<Vec<u8>>;

const X0: ExtendedLayerId = ExtendedLayerId::from_bits(0);

const fn m(id: u8) -> EmbeddedLayerId {
    EmbeddedLayerId::from_bits(id)
}

/// Parses one unit. Returns the random access evidence and the layers whose configuration changed.
fn observe(parser: &mut Parser, unit: &[Vec<u8>]) -> (Vec<RandomAccess>, Vec<u8>) {
    let bytes = unit.concat();
    for obu in parser.obus(&bytes, ByteOffset::new(1000)) {
        obu.unwrap();
    }
    let end = parser.end_temporal_unit();
    (
        end.random_access,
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

/// The unit with a content interpretation before its first frame of type `frame`.
fn with_content(unit: &Unit, frame: ObuType) -> Unit {
    let source = &units("syn-output-ci-2frame-64x64.ivf")[0];
    let find = |unit: &Unit, ty| unit.iter().position(|o| obu_type(o) == ty).unwrap();
    let mut unit = unit.clone();
    let content = source[find(source, ObuType::ContentInterpretation)].clone();
    unit.insert(find(&unit, frame), content);
    unit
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
    let mut parser = Parser::new();
    observe(
        &mut parser,
        &with_content(&inherits[0], ObuType::ClosedLoopKey),
    );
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
fn content_starts_at_the_end_of_its_unit_and_ends_at_an_open_loop_key() {
    let signaled = |parser: &Parser| {
        let content = parser.content_interpretation(X0, m(0));
        matches!(content, Content::Signaled { .. })
    };
    let inter = units("syn-output-ci-2frame-64x64.ivf");
    let mut parser = Parser::new();
    for obu in parser.obus(&inter[0].concat(), ByteOffset::new(0)) {
        obu.unwrap();
    }
    assert!(!signaled(&parser));
    parser.end_temporal_unit();
    observe(&mut parser, &inter[1]);
    assert!(signaled(&parser));
    assert_eq!(
        parser.content_interpretation(GLOBAL_XLAYER_ID, m(0)),
        Content::Unavailable
    );

    let open = units("syn-frame-olk-leading-64x64.ivf");
    let mut parser = Parser::new();
    observe(&mut parser, &with_content(&open[0], ObuType::ClosedLoopKey));
    assert!(signaled(&parser));
    observe(&mut parser, &open[1]);
    assert!(matches!(
        parser.content_interpretation(X0, m(0)),
        Content::Unspecified { .. }
    ));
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
            "syn-atlas-mode-1.obu",
            ObuType::LayerConfigurationRecord,
            true,
        ),
        ("syn-atlas-mode-1.obu", ObuType::AtlasSegment, true),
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
                    | (ObuType::AtlasSegment, [Needs::AtlasSegment(_)])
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

#[test]
fn an_out_of_range_multi_frame_header_id_is_not_a_missing_object() {
    let mut unit = units("syn-2seq-crop-intra-64x64.obu")[1].clone();
    let first = ObuType::ClosedLoopKey.raw() << 2;
    for id in 255..511u32 {
        let first_tile_group_and_uvlc = (1 << 31) | ((id + 1) << 14);
        unit.push([&[5, first][..], &first_tile_group_and_uvlc.to_be_bytes()].concat());
    }
    let access = &observe(&mut Parser::new(), &unit).0[0];
    assert_eq!((&access.missing[..], access.complete), (&[][..], false));
}

#[test]
fn random_access_covers_the_records_and_all_frames_of_the_unit() {
    let unit = &units("syn-xlayer3-7-9-shared-global-parent.obu")[0];
    let is_global = |obu: &&Vec<u8>| {
        let header = Obus::new(obu, ByteOffset::new(0)).next().unwrap().unwrap();
        header.header.extended_layer_id.is_global()
            && obu_type(obu) == ObuType::LayerConfigurationRecord
    };
    let missing = |unit: &[Vec<u8>]| {
        let access = observe(&mut Parser::new(), unit).0;
        let list = access.into_iter().map(|a| (a.layer.get(), a.missing));
        list.collect::<Vec<_>>()
    };
    assert_eq!(missing(unit), [(3, vec![]), (7, vec![]), (9, vec![])]);
    let bare: Unit = unit.iter().filter(|o| !is_global(o)).cloned().collect();
    let parent = || vec![Needs::LayerConfigurationRecord(1)];
    assert_eq!(
        missing(&bare),
        [(3, parent()), (7, parent()), (9, parent())]
    );

    let complete = &units("syn-2frame-mfh-inter-64x64-q160.ivf")[0];
    let mut twice = units("syn-2seq-compatible-intra-64x64.obu")[0].clone();
    assert_eq!(missing(&twice), [(0, vec![])]);
    twice.push(complete.last().unwrap().clone());
    assert!(matches!(
        &missing(&twice)[..],
        [(0, missing)] if matches!(missing[..], [Needs::MultiFrameHeader(_)])
    ));
}

#[test]
fn a_start_at_a_ras_frame_uses_the_content_interpretation_of_its_unit() {
    let ras = units("syn-frame-ras-64x64.ivf");
    let find = |unit: &Unit, ty| unit.iter().position(|o| obu_type(o) == ty);
    let header = find(&ras[0], ObuType::SequenceHeader).unwrap();
    let unit = ras
        .iter()
        .find(|unit| find(unit, ObuType::RasFrame).is_some());
    let mut unit = with_content(unit.unwrap(), ObuType::RasFrame);
    if find(&unit, ObuType::SequenceHeader).is_none() {
        unit.insert(1, ras[0][header].clone());
    }
    let mut parser = Parser::new();
    let access = observe(&mut parser, &unit).0;
    assert_eq!(access[0].kind, Kind::RasFrame);
    assert!(info(&parser, 0).timing.is_some());

    let mut parser = Parser::new();
    observe(&mut parser, &ras[0]);
    assert_eq!(observe(&mut parser, &unit).1, []);
    assert_eq!(info(&parser, 0).timing, None);
}
