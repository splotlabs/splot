// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Validates a raw Annex B stream one temporal unit at a time and prints each finding at once.
//! The session reports malformed framing, so it also gets the bytes that are not a unit.
//!
//! `cargo run -p splot-validate --example incremental -- stream.obu`

use splot_validate::splot_parser::splot_core::span::ByteOffset;
use splot_validate::splot_parser::{Framing, TuFramer};
use splot_validate::{ValidationOptions, ValidationSession};
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: incremental <stream.obu>")?;
    let data = std::fs::read(path)?;
    let mut framer = TuFramer::default();
    let mut session = ValidationSession::new(ValidationOptions::default(), 100);
    let mut start = 0;
    while start < data.len() {
        let rest = &data[start..];
        let len = match framer.frame(rest, true) {
            Ok(Framing::Unit { len }) => len,
            _ => rest.len(),
        };
        let checked = session.check_unit(&rest[..len], ByteOffset::new(start as u64));
        for finding in session.take_findings() {
            println!("{finding}");
        }
        checked?;
        start += len;
    }
    session.finish();
    for finding in session.take_findings() {
        println!("{finding}");
    }
    let (counts, coverage) = (session.counts(), session.coverage());
    println!(
        "{} OBUs, {} errors, {} warnings",
        coverage.checked_obus, counts.errors, counts.warnings
    );
    Ok(())
}
