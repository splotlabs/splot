// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lists the positions in a raw stream or an IVF file at which a decoder can start a layer.
//!
//! An IVF record can contain several temporal units, and a unit can continue in the next record.
//! The list names the offset of each unit and the record in which it starts.
//!
//! `cargo run -p splot-parser --example index -- video.ivf`

use splot_parser::{Parser, UnitFacts, UnitReader};
use std::error::Error;
use std::io::{self, BufReader, Read, Write};

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: index <video.ivf>")?;
    index(BufReader::new(std::fs::File::open(path)?), &mut io::stdout())
}

/// Writes one line for each random access point that has all the objects that it uses.
pub(crate) fn index(input: impl Read, out: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let (mut reader, mut parser) = (UnitReader::new(input), Parser::new());
    let mut start = None::<String>;
    while let Some(unit) = reader.next_unit()? {
        for obu in parser.obus(unit.bytes, unit.offset) {
            if let Some(facts) = obu?.1.previous_unit {
                list(&start.take().unwrap_or_default(), &facts, out)?;
            }
            start.get_or_insert_with(|| match unit.record {
                Some(r) => format!("record {}, pts {}, offset {}", r.index, r.pts, unit.offset),
                None => format!("offset {}", unit.offset),
            });
        }
    }
    list(&start.unwrap_or_default(), &parser.end_temporal_unit(), out)
}

fn list(start: &str, facts: &UnitFacts, out: &mut impl Write) -> Result<(), Box<dyn Error>> {
    for point in &facts.random_access {
        if point.is_sufficient() == Some(true) {
            writeln!(out, "{start}: layer {} {:?}", point.layer.get(), point.kind)?;
        }
    }
    Ok(())
}
