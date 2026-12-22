// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Framing through the public API, as an external crate uses it.
#![expect(clippy::unwrap_used, clippy::panic, reason = "fails the test")]

use proptest::prelude::*;
use splot_parser::splot_core::error::Error;
use splot_parser::splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_parser::splot_core::span::{ByteOffset, ByteSpan};
use splot_parser::splot_core::stream_reader::TemporalUnitReader;
use splot_parser::splot_core::types::ObuType;
use splot_parser::{Framing, FramingError, Obus, TuFramer, UnitReader};
use std::path::Path;

const TD: [u8; 2] = [0x01, 0x08];
const TD_EXT: [u8; 3] = [0x02, 0x88, 0x1F];
const SEQ: [u8; 3] = [0x02, 0x04, 0xAB];
const RESERVED: [u8; 4] = [0x03, 0x7C, 1, 2];
const CAP: usize = 16;

fn at(offset: u64) -> ByteOffset {
    ByteOffset::new(offset)
}

/// Units as `(offset, bytes)`, and the error that ended the stream.
type Units = (Vec<(u64, Vec<u8>)>, Option<String>);

/// Gives one byte for each read. At the end, `fails` gives an error.
struct Source<'a> {
    data: &'a [u8],
    fails: bool,
}

impl std::io::Read for Source<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.fails && self.data.is_empty() {
            return Err(std::io::Error::other("failed"));
        }
        let len = out.len().min(1);
        self.data.read(&mut out[..len])
    }
}

fn read_units(data: &[u8]) -> Units {
    let source = Source { data, fails: false };
    let mut reader = UnitReader::with_max_unit_bytes(source, CAP);
    let mut units = Vec::new();
    loop {
        match reader.next_unit() {
            Ok(Some(unit)) => units.push((unit.offset.get(), unit.bytes.to_vec())),
            Ok(None) => return (units, None),
            Err(e) => {
                let prefix = reader.valid_prefix().unwrap();
                assert_eq!(
                    (prefix.index, prefix.bytes.len()),
                    (units.len(), e.valid_len())
                );
                assert!(reader.next_unit().unwrap().is_none());
                return (units, Some(format!("{e} after {}", e.valid_len())));
            }
        }
    }
}

/// Feeds `data` in pieces that end at `cuts`, as a caller with a sliding buffer does.
fn frame_chunks(data: &[u8], cuts: impl IntoIterator<Item = usize>) -> Units {
    let (mut framer, mut pending, mut fed) = (TuFramer::with_max_unit_bytes(CAP), Vec::new(), 0);
    framer.reset(at(100));
    let mut units = Vec::new();
    for cut in cuts.into_iter().chain([data.len()]) {
        pending.extend_from_slice(&data[fed..cut]);
        fed = cut;
        loop {
            let offset = framer.offset().get();
            match framer.frame(&pending, fed == data.len()) {
                Ok(Framing::Unit { len }) => {
                    units.push((offset, pending.drain(..len).collect()));
                }
                Ok(Framing::NeedMore { len }) => {
                    assert!(fed < data.len() && len > pending.len());
                    break;
                }
                Ok(Framing::End) => return (units, None),
                Err(e) => {
                    let again = framer.frame(&pending, fed == data.len()).unwrap_err();
                    assert_eq!(again.to_string(), e.to_string());
                    return (units, Some(format!("{e} after {}", e.valid_len())));
                }
            }
        }
        assert!(pending.len() <= CAP + 10, "retained {}", pending.len());
    }
    panic!("the last call must return an end or an error");
}

/// Feeds exactly the number of bytes that the framer asks for.
fn frame_on_demand(data: &[u8], offset: u64) -> Units {
    let (mut framer, mut start, mut end) = (TuFramer::with_max_unit_bytes(CAP), 0, 0);
    framer.reset(at(offset));
    let mut units = Vec::new();
    loop {
        let offset = framer.offset().get();
        match framer.frame(&data[start..end], end == data.len()) {
            Ok(Framing::Unit { len }) => {
                units.push((offset, data[start..start + len].to_vec()));
                start += len;
            }
            Ok(Framing::NeedMore { len }) => end = (start + len).min(data.len()),
            Ok(Framing::End) => return (units, None),
            Err(e) => return (units, Some(format!("{e} after {}", e.valid_len()))),
        }
    }
}

fn streams() -> Vec<Vec<u8>> {
    let unit = [&TD[..], &SEQ, &RESERVED].concat();
    let valid = [&unit[..], &TD_EXT, &SEQ, &TD, &unit].concat();
    let tails: [&[u8]; 9] = [
        &[],
        &[0x80],
        &[0x05, 0x08],
        &[0x05],
        &[0x00],
        &[0x01, 0x88],
        &[0x80; 8],
        &[0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
        &[0x7F, 0x04],
    ];
    let mut out: Vec<_> = tails
        .iter()
        .flat_map(|tail| [[&valid, *tail].concat(), tail.to_vec()])
        .collect();
    out.push([&SEQ[..], &unit].concat());
    out.push([&RESERVED[..], &RESERVED, &unit, &TD].concat());
    out.push([&unit[..], &[0x06, 0x04, 0, 0, 0, 0, 0]].concat());
    out.push([&unit[..], &[0x07, 0x04, 0, 0, 0, 0, 0, 0]].concat());
    out
}

#[test]
fn obus_partition_a_unit_at_a_nonzero_offset() {
    let data = [&TD[..], &TD_EXT, &RESERVED, &[0x83, 0x00, 0x04, 1, 2]].concat();
    let mut end = at(1000);
    let mut types = Vec::new();
    for obu in Obus::new(&data, end) {
        let obu = obu.unwrap();
        for span in [obu.prefix_span(), obu.header_span(), obu.payload_span()] {
            assert_eq!(span.start, end);
            end = span.end();
        }
        let payload = obu.payload_span();
        assert_eq!(payload.len, obu.payload.len() as u64);
        let start = (payload.start.get() - 1000) as usize;
        assert!(std::ptr::eq(
            obu.payload,
            &raw const data[start..start + payload.len as usize]
        ));
        types.push((
            obu.header.obu_type,
            obu.header.extended_layer_id.get(),
            obu.prefix_span().len,
        ));
    }
    assert_eq!(end, at(1000 + data.len() as u64));
    let reserved = ObuType::from_raw(31);
    assert_eq!(
        types,
        [
            (ObuType::TemporalDelimiter, 31, 1),
            (ObuType::TemporalDelimiter, 31, 1),
            (reserved, 0, 1),
            (ObuType::SequenceHeader, 0, 2)
        ]
    );
}

#[test]
fn obus_keep_the_valid_prefix_before_an_error() {
    assert!(Obus::new(&[], at(7)).next().is_none());
    let data = [&TD[..], &SEQ, &[0x05, 0x08]].concat();
    let mut obus = Obus::new(&data, at(50));
    assert_eq!(obus.by_ref().take(2).flatten().count(), 2);
    let error = obus.next().unwrap().unwrap_err();
    assert_eq!(
        error,
        Error::ObuPayloadOutOfRange {
            offset: at(56),
            size: 5,
            remaining: 1
        }
    );
    assert!(obus.next().is_none());
    assert_eq!(obus.offset(), at(55));
}

#[test]
fn every_chunking_gives_the_same_units_and_errors() {
    for data in streams() {
        let whole = frame_chunks(&data, []);
        assert_eq!(frame_chunks(&data, 0..data.len()), whole, "{data:x?}");
        assert_eq!(frame_on_demand(&data, 100), whole, "{data:x?}");
        assert_eq!(read_units(&data), frame_on_demand(&data, 0), "{data:x?}");
        for cut in 0..data.len() {
            assert_eq!(frame_chunks(&data, [cut]), whole, "{data:x?} at {cut}");
        }
        let mut end = 100;
        for (offset, bytes) in &whole.0 {
            assert_eq!(*offset, end);
            end += bytes.len() as u64;
        }
        assert_eq!(whole.1.is_none(), end == 100 + data.len() as u64);
    }
}

#[test]
fn delimiters_start_units_and_the_last_unit_needs_the_end_of_input() {
    let mut framer = TuFramer::default();
    let two = [&TD[..], &SEQ, &TD].concat();
    assert_eq!(framer.frame(&two, false).unwrap(), Framing::Unit { len: 5 });
    assert_eq!(
        framer.frame(&two[5..], false).unwrap(),
        Framing::NeedMore { len: 3 }
    );
    assert_eq!(
        framer.frame(&two[5..], true).unwrap(),
        Framing::Unit { len: 2 }
    );
    for _ in 0..2 {
        assert_eq!(framer.frame(&[], true).unwrap(), Framing::End);
    }
    assert_eq!(framer.offset(), at(7));
}

#[test]
fn reserved_obus_before_the_first_delimiter_stay_in_its_unit() {
    let unit = [&RESERVED[..], &TD, &SEQ, &RESERVED].concat();
    let stream = [&unit[..], &TD].concat();
    let (units, error) = frame_on_demand(&stream, 100);
    let second = 100 + unit.len() as u64;
    assert_eq!(
        (units, error),
        (vec![(100, unit.clone()), (second, TD.to_vec())], None)
    );
    let mut reader = UnitReader::new(&stream[..]);
    assert_eq!(reader.next_unit().unwrap().unwrap().bytes, unit);
    assert_eq!(reader.next_unit().unwrap().unwrap().bytes, TD);
    assert!(reader.next_unit().unwrap().is_none());
    let mut parser = splot_parser::Parser::new();
    let facts = parser.obus(&stream, at(0)).map(|item| item.unwrap().1);
    let units: Vec<_> = facts
        .map(|f| (f.temporal_unit, f.previous_unit.is_some()))
        .collect();
    let first = (0, false);
    assert_eq!(units, [first, first, first, first, (1, true)]);
}

#[test]
fn reset_forgets_the_partial_unit() {
    let mut framer = TuFramer::default();
    let partial = [&TD[..], &SEQ, &[0x05]].concat();
    assert_eq!(
        framer.frame(&partial, false).unwrap(),
        Framing::NeedMore { len: 7 }
    );
    framer.reset(at(500));
    let next = [&TD[..], &RESERVED].concat();
    assert_eq!(framer.frame(&next, true).unwrap(), Framing::Unit { len: 6 });
    assert_eq!(framer.offset(), at(506));
}

#[test]
fn errors_name_the_failure_and_the_valid_bytes() {
    let fail = |tail: &[u8], end| {
        let data = [&TD[..], &SEQ, tail].concat();
        let mut framer = TuFramer::with_max_unit_bytes(CAP);
        framer.reset(at(10));
        let error = framer.frame(&data, end).unwrap_err();
        assert_eq!(error.valid_len(), 5);
        error
    };
    for (tail, offset) in [(&[0x80; 8][..], 22), (&[0x00], 15), (&[0x01, 0x88], 17)] {
        let error = fail(tail, false);
        assert!(
            matches!(error, FramingError::Malformed { source, .. } if source.byte_offset() == Some(at(offset))),
            "{error:?}"
        );
    }
    for tail in [&[0x80][..], &[0x05, 0x04, 0xAB], &[0x05, 0x84]] {
        assert!(matches!(fail(tail, true), FramingError::Truncated { .. }));
    }
    for size in [&[0x0B, 0x04][..], &[0xFF, 0xFF, 0xFF, 0xFF, 0x0F, 0x04]] {
        let error = fail(size, false);
        assert!(
            matches!(error, FramingError::UnitTooLarge { offset, declared, cap: CAP, .. } if offset == at(10) && declared > CAP as u64),
            "{error:?}"
        );
    }
}

/// A rescan of the pending bytes at each call needs about 10^12 steps here.
#[test]
fn fragmented_input_is_scanned_once() {
    let obus = 1 << 20;
    let data = [&TD[..], &[0x01, 0x7C].repeat(obus), &TD].concat();
    let mut framer = TuFramer::default();
    for end in 0..data.len() {
        let framing = framer.frame(&data[..end], false).unwrap();
        assert!(matches!(framing, Framing::NeedMore { .. }));
    }
    assert_eq!(
        framer.frame(&data, false).unwrap(),
        Framing::Unit {
            len: data.len() - 2
        }
    );
}

fn ivf(records: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let header = IvfHeader::new(*b"AV02", 16, 16, 24, 1, records.len() as u32);
    write_ivf_header(&mut out, &header).unwrap();
    for (pts, record) in (40..).zip(records) {
        write_ivf_frame(&mut out, pts, record).unwrap();
    }
    out
}

#[test]
fn reader_separates_ivf_records_from_units() {
    let two = [&TD[..], &SEQ, &TD, &RESERVED].concat();
    let bad = [&TD[..], &SEQ, &[0x05, 0x04]].concat();
    let file = ivf(&[&two, &bad, &TD, &[]]);
    let mut reader = UnitReader::new(&file[..]);
    for (index, offset, len) in [(0, 44, 5), (1, 49, 6)] {
        let unit = reader.next_unit().unwrap().unwrap();
        let record = unit.record.unwrap();
        assert_eq!((unit.index, unit.offset), (index, at(offset)));
        assert_eq!(unit.bytes, &file[offset as usize..][..len]);
        assert_eq!((record.index, record.pts), (0, 40));
        assert_eq!((record.offset, record.len), (at(44), 11));
    }
    let error = reader.next_unit().unwrap_err();
    assert!(
        matches!(&error, FramingError::Truncated { source, .. } if source.byte_offset() == Some(at(44 + 11 + 12 + 6))),
        "{error:?}"
    );
    let prefix = reader.valid_prefix().unwrap();
    assert_eq!(
        (prefix.index, prefix.offset, prefix.bytes.len()),
        (2, at(67), 5)
    );
    let unit = reader.next_unit().unwrap().unwrap();
    assert_eq!((unit.index, unit.bytes), (3, &TD[..]));
    assert_eq!(unit.record.map(|r| (r.index, r.pts)), Some((2, 42)));
    assert!(reader.valid_prefix().is_none());
    assert!(reader.next_unit().unwrap().is_none());
    assert_eq!(reader.ivf_header().unwrap().fourcc, *b"AV02");
}

#[test]
fn reader_ends_a_raw_stream_at_an_error() {
    let data = [&TD[..], &SEQ, &TD, &SEQ, &[0x00], &TD].concat();
    let mut reader = UnitReader::new(&data[..]);
    assert_eq!(reader.next_unit().unwrap().unwrap().bytes.len(), 5);
    let error = reader.next_unit().unwrap_err();
    assert!(matches!(
        error,
        FramingError::Malformed { valid_len: 5, .. }
    ));
    let spans: Vec<ByteSpan> = reader
        .valid_prefix()
        .unwrap()
        .obus()
        .map(|obu| obu.unwrap().prefix_span())
        .collect();
    assert_eq!(spans, [ByteSpan::new(at(5), 1), ByteSpan::new(at(7), 1)]);
    assert!(reader.next_unit().unwrap().is_none());

    let (data, fails) = (&data[..9], true);
    let mut reader = UnitReader::new(Source { data, fails });
    assert_eq!(reader.next_unit().unwrap().unwrap().bytes.len(), 5);
    assert!(matches!(reader.next_unit(), Err(FramingError::Io(_))));
    assert!(reader.next_unit().unwrap().is_none());

    let mut reader = UnitReader::with_max_unit_bytes(data, 4);
    let error = reader.next_unit().unwrap_err();
    assert!(matches!(error, FramingError::UnitTooLarge { cap: 4, .. }));
    assert!(reader.next_unit().unwrap().is_none());
}

#[test]
fn reader_agrees_with_the_core_reader_on_conformance_vectors() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/vectors/valid");
    let mut units = 0;
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "raw") {
            continue; // Decoded samples, not a bitstream.
        }
        let data = std::fs::read(path).unwrap();
        let mut core = TemporalUnitReader::new(&data[..]);
        let mut reader = UnitReader::new(&data[..]);
        while let Some(expected) = core.next_temporal_unit().unwrap() {
            let mut offset = expected.offset;
            while offset < expected.offset.saturating_add(expected.bytes.len() as u64) {
                let unit = reader.next_unit().unwrap().unwrap();
                assert_eq!(unit.offset, offset);
                assert_eq!(
                    unit.bytes,
                    &data[offset.get() as usize..][..unit.bytes.len()]
                );
                assert_eq!(unit.record.map(|r| r.pts), expected.pts);
                offset = offset.saturating_add(unit.bytes.len() as u64);
                units += 1;
            }
        }
        assert!(reader.next_unit().unwrap().is_none());
    }
    assert!(units > 500);
}

proptest! {
    #[test]
    fn random_streams_and_chunkings_agree(
        pieces in proptest::collection::vec(0usize..8, 0..12),
        noise in proptest::collection::vec(any::<u8>(), 0..6),
        cuts in proptest::collection::vec(any::<proptest::sample::Index>(), 0..12),
    ) {
        let blocks: [&[u8]; 8] =
            [&TD, &TD_EXT, &SEQ, &RESERVED, &[0x81, 0x00, 0x7C], &TD, &noise, &SEQ];
        let data = pieces.iter().map(|&i| blocks[i]).collect::<Vec<_>>().concat();
        let mut cuts: Vec<_> = cuts.iter().map(|cut| cut.index(data.len() + 1)).collect();
        cuts.sort_unstable();
        let whole = frame_chunks(&data, []);
        prop_assert_eq!(frame_chunks(&data, cuts), whole.clone());
        prop_assert_eq!(frame_on_demand(&data, 100), whole);
        prop_assert_eq!(read_units(&data), frame_on_demand(&data, 0));
    }
}
