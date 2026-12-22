// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Stream facts through the public API, as an external crate uses it.
#![expect(clippy::unwrap_used, reason = "fails the test")]

use splot_parser::splot_core::obu::{
    ObuPayload, ParsedObu, PayloadStatus, dispatch_obu_payload_observed,
    read_obu_header_from_slice_observed,
};
use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::syntax::{
    RecordedScope, SyntaxEvent, SyntaxLimits, SyntaxRecorder, SyntaxTrace,
};
use splot_parser::splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};
use std::collections::BTreeSet;
mod common;

use common::{obu_type, units, vectors};
use splot_parser::{
    FrameBoundary, Obu, ObuFacts, Parser, SequenceReference, StructureFact, StructureKind,
    UnitReader,
};

const TD: [u8; 2] = [0x01, 0x08];

/// One line for each OBU that changes frame state: `unit layer type boundary output`.
fn frame_line(obu: &Obu<'_>, facts: &ObuFacts<'_>) -> Option<String> {
    let frame = facts.frame.as_ref()?;
    let boundary = match frame.boundary {
        Some(FrameBoundary::OpensNewUnit) => "new",
        Some(FrameBoundary::ContinuesUnit) => "more",
        Some(FrameBoundary::Ambiguous) => "unclear",
        None => "none",
    };
    let output = match frame.output {
        Some(true) => "shown",
        Some(false) => "hidden",
        None => "unknown",
    };
    let h = &obu.header;
    let (x, m) = (h.extended_layer_id.get(), h.embedded_layer_id.get());
    let (unit, ty) = (facts.temporal_unit, h.obu_type);
    Some(format!("{unit} {x}.{m} {ty:?} {boundary} {output}"))
}

fn frame_lines(parser: &mut Parser, stream: &[u8]) -> Vec<String> {
    let obus = parser.obus(stream, ByteOffset::new(0)).map(Result::unwrap);
    obus.filter_map(|(obu, facts)| {
        assert_eq!(facts.structure, []);
        frame_line(&obu, &facts)
    })
    .collect()
}

#[test]
fn frame_units_follow_the_coded_frames_and_not_the_obus() {
    let cases: [(&str, &[&str]); 5] = [
        (
            "syn-hidden-clk-ras-initial-tu-64x64.ivf",
            &["0 0.0 ClosedLoopKey new hidden", "0 0.0 RasFrame new shown"],
        ),
        (
            "syn-frame-sef-families-64x64.ivf",
            &[
                "0 0.0 ClosedLoopKey new shown",
                "1 0.0 OpenLoopKey new hidden",
                "1 0.0 RegularTileGroup new hidden",
                "1 0.0 RegularSef new shown",
                "2 0.0 LeadingTileGroup new hidden",
                "2 0.0 LeadingTileGroup new hidden",
                "2 0.0 LeadingTileGroup new shown",
                "3 0.0 LeadingSef new shown",
            ],
        ),
        (
            "syn-2tile-2group-intra-128x64-q80.ivf",
            &[
                "0 0.0 ClosedLoopKey new shown",
                "0 0.0 ClosedLoopKey more unknown",
            ],
        ),
        (
            "syn-bridge-celu-64x64.ivf",
            &[
                "0 0.0 ClosedLoopKey new shown",
                "1 0.0 BridgeFrame new hidden",
                "1 0.0 RegularTileGroup new shown",
            ],
        ),
        (
            "syn-mlayer2-derived-sef-8bit.obu",
            &[
                "0 0.0 ClosedLoopKey new shown",
                "0 0.1 RegularTileGroup new shown",
                "1 0.0 RegularTileGroup new hidden",
                "1 0.0 RegularSef new shown",
                "1 0.1 RegularSef new shown",
            ],
        ),
    ];
    for (name, expected) in cases {
        let mut parser = Parser::new();
        let stream = units(name).concat().concat();
        assert_eq!(frame_lines(&mut parser, &stream), expected, "{name}");
        assert_eq!(parser.end_temporal_unit().structure, [], "{name}");
    }
}

#[test]
fn interleaved_extended_layers_keep_separate_state() {
    let units = units("syn-xlayer-independent-reset-8bit.obu");
    let layer = |obu: &[u8]| {
        let mut obus = splot_parser::Obus::new(obu, ByteOffset::new(0));
        obus.next().unwrap().unwrap().header.extended_layer_id
    };
    let mut interleaved = Vec::new();
    for unit in &units {
        let of = |x: u8| unit.iter().filter(move |o| layer(o).get() == x);
        interleaved.extend(of(31).flatten());
        let (mut a, mut b) = (of(3), of(7));
        loop {
            let (a, b) = (a.next(), b.next());
            interleaved.extend(a.into_iter().chain(b).flatten());
            if a.is_none() && b.is_none() {
                break;
            }
        }
    }
    let stream = units.concat().concat();
    assert_ne!(interleaved, stream);
    let sorted = |stream: &[u8]| {
        let mut lines = frame_lines(&mut Parser::new(), stream);
        lines.sort();
        lines
    };
    assert_eq!(sorted(&interleaved), sorted(&stream));
    assert_eq!(sorted(&stream).len(), 8);

    let mut parser = Parser::new();
    let mut seen = std::collections::HashSet::new();
    for (obu, facts) in parser
        .obus(&interleaved, ByteOffset::new(0))
        .map(Result::unwrap)
    {
        if let Some(frame) = &facts.frame {
            let first = seen.insert((facts.temporal_unit, obu.header.extended_layer_id));
            assert_eq!(frame.first_picture_in_tu, first);
        }
    }
}

#[test]
fn incomplete_frame_data_is_unclear_and_hides_the_reference_slots() {
    let units = units("syn-2frame-inter-64x64.ivf");
    let (mut parser, x) = (Parser::new(), ExtendedLayerId::from_bits(0));
    let unit = [units[0].concat(), vec![0x01, 0x10]].concat();
    let lines: Vec<_> = parser
        .obus(&unit, ByteOffset::new(0))
        .map(Result::unwrap)
        .filter_map(|(obu, facts)| Some((frame_line(&obu, &facts)?, facts.payload.is_err())))
        .collect();
    assert_eq!(
        lines,
        [
            ("0 0.0 ClosedLoopKey new shown".to_owned(), false),
            ("0 0.0 ClosedLoopKey unclear unknown".to_owned(), true),
        ]
    );
    let known = |p: &Parser| p.references(x).map(|r| !r.has_unknown_active_slots());
    assert_eq!(known(&parser), Some(true));
    frame_lines(&mut parser, &units[1].concat());
    assert_eq!(known(&parser), Some(false));
}

/// Sets the trailing bits of an OBU to zero.
fn without_trailing_bit(obu: &[u8]) -> Vec<u8> {
    let mut obu = obu.to_vec();
    let last = obu.last_mut().unwrap();
    *last &= *last - 1;
    obu
}

#[test]
fn a_malformed_payload_end_keeps_the_syntax_and_does_not_change_the_state() {
    let mut unit = units("syn-output-mfh-64x64.ivf").remove(0);
    let references = |unit: &[Vec<u8>]| {
        let (stream, mut parser) = (unit.concat(), Parser::new());
        let obus = parser.obus(&stream, ByteOffset::new(0)).map(Result::unwrap);
        obus.filter(|(obu, _)| obu.header.obu_type != ObuType::TemporalDelimiter)
            .map(|(_, facts)| {
                let Ok(ObuPayload { syntax, tail }) = &facts.payload else {
                    panic!("the syntax must stay available");
                };
                let parsed = matches!(
                    syntax,
                    PayloadStatus::Parsed(_) | PayloadStatus::PrefixParsed { .. }
                );
                assert!(parsed);
                (facts.sequence, matches!(tail, Some(Err(_))))
            })
            .collect::<Vec<_>>()
    };
    let types: Vec<_> = unit.iter().map(|o| obu_type(o)).collect();
    let (sequence, mfh) = (
        types.iter().position(|&t| t == ObuType::SequenceHeader),
        types.iter().position(|&t| t == ObuType::MultiFrameHeader),
    );
    let (sequence, mfh) = (sequence.unwrap(), mfh.unwrap());
    assert!(
        references(&unit)
            .iter()
            .all(|r| matches!(r, (Some(SequenceReference::Available(_)), false)))
    );

    let good = std::mem::take(&mut unit[mfh]);
    unit[mfh] = without_trailing_bit(&good);
    let bad_mfh = references(&unit);
    assert!(matches!(
        bad_mfh[mfh - 1],
        (Some(SequenceReference::Available(_)), true)
    ));
    assert!(matches!(
        bad_mfh.last(),
        Some((
            Some(SequenceReference::MultiFrameHeaderUnavailable(_)),
            false
        ))
    ));

    unit[mfh] = good;
    unit[sequence] = without_trailing_bit(&unit[sequence]);
    let bad_sequence = references(&unit);
    assert_eq!(bad_sequence[sequence - 1], (None, true));
    assert_eq!(
        bad_sequence.last(),
        Some(&(Some(SequenceReference::Unavailable(0)), false))
    );
}

#[test]
fn structure_departures_keep_every_obu_and_its_offset() {
    let mut unit = units("syn-output-ci-2frame-64x64.ivf").remove(0);
    let ci = unit
        .iter()
        .position(|o| obu_type(o) == ObuType::ContentInterpretation)
        .unwrap();
    unit.insert(ci, unit[ci].clone());
    let second = 1000 + unit[..=ci].concat().len() as u64 + 1;
    let fact = |offset, kind| StructureFact {
        offset: ByteOffset::new(offset),
        kind,
    };
    let (stream, mut parser) = (unit.concat(), Parser::new());
    let found: Vec<_> = parser
        .obus(&stream, ByteOffset::new(1000))
        .map(Result::unwrap)
        .filter(|(obu, _)| obu.header.obu_type == ObuType::ContentInterpretation)
        .map(|(_, facts)| {
            assert!(matches!(
                facts.payload,
                Ok(ObuPayload {
                    syntax: PayloadStatus::Parsed(ParsedObu::ContentInterpretation(_)),
                    tail: Some(Ok(()))
                })
            ));
            facts.structure
        })
        .collect();
    let repeated = fact(second, StructureKind::RepeatedContentInterpretation);
    assert_eq!(found, [vec![], vec![repeated]]);
    assert_eq!(parser.end_temporal_unit().structure, []);

    let incomplete = unit[..=ci].concat();
    let start = second - unit[ci].len() as u64;
    let last = parser.obus(&incomplete, ByteOffset::new(1000)).count();
    assert_eq!(last, ci + 1);
    let missing = fact(start, StructureKind::MissingCodedFrame);
    assert_eq!(parser.end_temporal_unit().structure, [missing]);
    assert_eq!(parser.end_temporal_unit().structure, []);
}

#[test]
fn suffix_metadata_ends_a_frame_unit_and_cannot_start_one() {
    let mut unit = units("syn-multi-tile-group-intra-256x128.ivf").remove(0);
    let first = unit
        .iter()
        .position(|o| obu_type(o) == ObuType::ClosedLoopKey);
    let first = first.unwrap();
    let suffix = vec![0x02, 0x20, 0x80];
    assert_eq!(obu_type(&suffix), ObuType::MetadataShort);
    let run = |unit: &[Vec<u8>]| {
        let (mut parser, bytes) = (Parser::new(), unit.concat());
        let items = parser.obus(&bytes, ByteOffset::new(0)).map(Result::unwrap);
        let (boundaries, structure): (Vec<_>, Vec<_>) = items
            .map(|(_, facts)| (facts.frame.and_then(|f| f.boundary), facts.structure))
            .unzip();
        let kinds: Vec<_> = structure.concat().iter().map(|f| f.kind).collect();
        (boundaries.into_iter().flatten().collect::<Vec<_>>(), kinds)
    };
    let (new, more) = (FrameBoundary::OpensNewUnit, FrameBoundary::ContinuesUnit);
    let (boundaries, kinds) = run(&unit[..first + 2]);
    assert_eq!((&boundaries[..], &kinds[..]), (&[new, more][..], &[][..]));

    unit.insert(first + 1, suffix.clone());
    let (boundaries, kinds) = run(&unit[..first + 3]);
    assert_eq!(boundaries, [new, new]);
    assert_eq!(kinds, [StructureKind::MissingFirstTileGroup]);

    unit.swap(first, first + 1);
    let (boundaries, kinds) = run(&unit[..first + 3]);
    assert_eq!(boundaries, [new, more]);
    assert_eq!(kinds, [StructureKind::EarlySuffixMetadata]);
}

#[test]
fn an_error_ends_the_unit_after_its_valid_obus() {
    let mut parser = Parser::new();
    assert!(parser.obus(&[], ByteOffset::new(7)).next().is_none());
    let unit = [&TD[..], &[0x03, 0x7C, 1, 2], &[0x09, 0x04, 0xAB]].concat();
    let mut obus = parser.obus(&unit, ByteOffset::new(50));
    obus.next().unwrap().unwrap();
    let (obu, facts) = obus.next().unwrap().unwrap();
    assert_eq!(obu.payload.as_ptr(), unit[4..].as_ptr());
    assert!(matches!(
        facts.payload,
        Ok(ObuPayload {
            syntax: PayloadStatus::Opaque([1, 2]),
            tail: None
        })
    ));
    let error = obus.next().unwrap().unwrap_err();
    assert!(error.to_string().contains("57"), "{error}");
    assert_eq!(obus.offset(), ByteOffset::new(56));
    assert!(obus.next().is_none());
}

#[test]
fn delimiters_and_sequence_headers_can_come_from_outside_the_stream() {
    let name = "syn-frame-sef-families-64x64.ivf";
    let full = units(name);
    let x = ExtendedLayerId::from_bits(0);
    let mut reference = Parser::new();
    let expected = frame_lines(&mut reference, &full.concat().concat());
    let header = reference.active_sequence(x).unwrap().header.clone();

    let bare: Vec<Vec<u8>> = full
        .iter()
        .map(|unit| {
            let frames = unit.iter().filter(|o| {
                !matches!(
                    obu_type(o),
                    ObuType::TemporalDelimiter | ObuType::SequenceHeader
                )
            });
            frames.flatten().copied().collect()
        })
        .collect();
    let mut parser = Parser::new();
    let run = |parser: &mut Parser| {
        let mut lines = Vec::new();
        for unit in &bare {
            lines.extend(frame_lines(parser, unit));
            assert_eq!(parser.end_temporal_unit().structure, []);
        }
        lines
    };
    let unknown = run(&mut parser);
    assert!(unknown[0].ends_with("new unknown"), "{unknown:?}");
    assert!(parser.active_sequence(x).is_none());

    parser.reset();
    parser.provide_sequence_header(x, header);
    assert_eq!(run(&mut parser), expected);
    assert_eq!(parser.active_sequence(x).unwrap().offset, None);

    parser.reset();
    assert_eq!(run(&mut parser), unknown);
}

/// Checks that the spec section of each scope has the names of the scope and of its elements.
fn check_names(trace: SyntaxTrace, seen: &mut BTreeSet<(String, String)>) {
    const SPEC: &str = include_str!("../../../docs/spec/av2/1.0.0/05-syntax-structures.md");
    let mut sections = vec!["5.2.1".to_owned()];
    for event in trace.events {
        let name = match event {
            SyntaxEvent::EnterScope(RecordedScope::Structure { name, spec_section }) => {
                sections.push(spec_section.unwrap().into_owned());
                name
            }
            SyntaxEvent::EnterScope(_) => {
                sections.push(sections.last().unwrap().clone());
                continue;
            }
            SyntaxEvent::ExitScope => {
                sections.pop();
                continue;
            }
            SyntaxEvent::FieldRead(field) => field.name,
            SyntaxEvent::FieldAbsent(field) => field.name,
            _ => continue,
        };
        let section = sections.last().unwrap();
        if seen.insert((section.clone(), name.to_string())) {
            let (_, text) = SPEC.split_once(&format!("# § {section} ")).unwrap();
            let text = text.split("# § ").next().unwrap();
            let mut words = text.split(|c: char| !c.is_alphanumeric() && c != '_');
            let found = words.any(|word| Some(word) == name.split('[').next());
            assert!(found, "{name} is not in § {section}");
        }
    }
}

#[test]
fn generated_payloads_give_names_of_the_spec() {
    let (mut names, mut state) = (BTreeSet::new(), 1_u64);
    for _ in 0..1 << 14 {
        let mut random = || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            state.to_be_bytes()
        };
        let [extended_layer, obu_type, mask, ..] = random();
        let payload: Vec<u8> = (0..256).map(|_| random()[0] & mask).collect();
        let header = [
            0x80 | obu_type & 0x7C,
            if extended_layer & 1 == 0 { 0 } else { 31 },
        ];
        let mut recorder = SyntaxRecorder::new(SyntaxLimits::new(1 << 20, 64));
        let start = ByteOffset::new(0);
        let header = read_obu_header_from_slice_observed(&header, start, &mut recorder).unwrap();
        let _ = dispatch_obu_payload_observed(header, &payload, start, &mut recorder);
        check_names(recorder.finish(), &mut names);
    }
    assert!(names.len() > 500);
}

#[test]
fn syntax_observation_does_not_change_the_facts() {
    let (mut traced_frames, mut changes) = (0, 0);
    let mut names = BTreeSet::new();
    for folder in ["valid", "invalid"] {
        let mut files: Vec<_> = std::fs::read_dir(vectors().join(folder))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "ivf" || e == "obu"))
            .collect();
        files.sort();
        for path in files {
            let mut reader = UnitReader::new(std::fs::File::open(&path).unwrap());
            let (mut plain, mut traced) = (Parser::new(), Parser::new());
            while let Ok(Some(unit)) = reader.next_unit() {
                for obu in unit.obus().map_while(Result::ok) {
                    let facts = plain.observe(&obu);
                    let mut recorder = SyntaxRecorder::new(SyntaxLimits::new(1 << 20, 64));
                    let observed = traced.observe_syntax(&obu, &mut recorder);
                    let name = path.display();
                    assert_eq!(format!("{observed:?}"), format!("{facts:?}"), "{name}");
                    let trace = recorder.finish();
                    if let Some(core) = facts.frame.as_ref().and_then(|f| f.core()) {
                        let tile_bit = u64::from(obu.header.obu_type.is_tile_group());
                        let end = trace.fields_read().fold(0, |end, field| {
                            assert_eq!(field.span.start_bit, end, "{name}: {}", field.name);
                            field.span.end_bit()
                        });
                        assert_eq!(end, core.consumed_bits + tile_bit, "{name}");
                        traced_frames += 1;
                    }
                    check_names(trace, &mut names);
                }
                let [end, traced_end] = [&mut plain, &mut traced].map(Parser::end_temporal_unit);
                assert_eq!(format!("{traced_end:?}"), format!("{end:?}"));
                for x in end.changed_layers.iter() {
                    let info = plain.stream_info(x, EmbeddedLayerId::BASE);
                    assert_eq!(traced.stream_info(x, EmbeddedLayerId::BASE), info);
                    changes += 1;
                }
            }
        }
    }
    assert!(traced_frames > 100 && changes > 100);
}
