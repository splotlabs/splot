// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Runs the examples on small streams.
#![expect(clippy::unwrap_used, reason = "a failure must stop the test")]

#[expect(dead_code, reason = "the tests do not call `main`")]
#[path = "../examples/chunks.rs"]
mod chunks;
#[expect(dead_code, reason = "other tests use the other helpers")]
mod common;
#[expect(dead_code, reason = "the tests do not call `main`")]
#[path = "../examples/index.rs"]
mod index;
#[expect(dead_code, reason = "the tests do not call `main`")]
#[path = "../examples/unit.rs"]
mod unit;

use splot_parser::splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_parser::splot_core::span::ByteOffset;

#[test]
fn a_sample_is_described_at_its_offset() {
    let sample = common::units("syn-output-ci-2frame-64x64.ivf")[0].concat();
    let mut out = Vec::new();
    unit::describe(&sample, ByteOffset::new(5000), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.starts_with("5001: TemporalDelimiter, 0 payload bytes\n"),
        "{text}"
    );
    assert!(
        text.contains("frame type Some(Key), order hint Some(0)"),
        "{text}"
    );
    assert!(
        text.contains("layer 0: Some((64, 64)), 8 bits, timing Some("),
        "{text}"
    );
}

#[test]
fn the_units_do_not_depend_on_the_chunks() {
    let units = common::units("syn-2seq-crop-intra-64x64.obu");
    let units: Vec<_> = units.iter().map(|obus| obus.concat()).collect();
    let stream = units.concat();
    for chunk in [1, 7, stream.len()] {
        let mut found = Vec::new();
        chunks::each_unit(&stream[..], chunk, |offset, unit| {
            found.push((offset.get(), unit.to_vec()));
            Ok(())
        })
        .unwrap();
        let second = units[0].len() as u64;
        assert_eq!(found, [(0, units[0].clone()), (second, units[1].clone())]);
    }
}

#[test]
fn the_index_has_units_that_share_a_record_or_continue_in_the_next() {
    let obus = common::units("syn-frame-olk-leading-64x64.ivf");
    let units: Vec<_> = obus.iter().map(|obus| obus.concat()).collect();
    let (mut file, mut out) = (Vec::new(), Vec::new());
    write_ivf_header(&mut file, &IvfHeader::new(*b"AV02", 64, 64, 30, 1, 2)).unwrap();
    write_ivf_frame(&mut file, 0, &units[..2].concat()).unwrap();
    write_ivf_frame(&mut file, 7, &obus[0][..2].concat()).unwrap();
    write_ivf_frame(&mut file, 8, &obus[0][2..].concat()).unwrap();
    let (first, second) = (44, 44 + units[0].len());
    let third = second + units[1].len() + 12;
    index::index(&file[..], &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        format!(
            "record 0, pts 0, offset {first}: layer 0 ClosedLoopKey\n\
             record 0, pts 0, offset {second}: layer 0 OpenLoopKey\n\
             record 1, pts 7, offset {third}: layer 0 ClosedLoopKey\n"
        )
    );
}
