// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lists the temporal units of a raw stream or an IVF file at which a decoder can start.
//!
//! An IVF record can contain several temporal units. All of them have the timestamp of the
//! record, so the list names the record and the offset of the unit itself.
//!
//! `cargo run -p splot-parser --example index -- video.ivf`

use splot_parser::{Parser, UnitReader};
use std::error::Error;
use std::io::{self, Read, Write};

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: index <video.ivf>")?;
    index(std::fs::File::open(path)?, &mut io::stdout())
}

/// Writes one line for each unit whose random access points have all the objects that they use.
pub(crate) fn index(input: impl Read, out: &mut impl Write) -> Result<(), Box<dyn Error>> {
    let (mut reader, mut parser) = (UnitReader::new(input), Parser::new());
    while let Some(unit) = reader.next_unit()? {
        for obu in parser.obus(unit.bytes, unit.offset) {
            obu?;
        }
        let access = parser.end_temporal_unit().random_access;
        let Some(first) = access.first() else {
            continue;
        };
        if access.iter().any(|a| a.is_sufficient() != Some(true)) {
            continue;
        }
        write!(
            out,
            "unit {} at {}: {:?}",
            unit.index, unit.offset, first.kind
        )?;
        match unit.record {
            Some(record) => writeln!(out, ", record {}, pts {}", record.index, record.pts)?,
            None => writeln!(out)?,
        }
    }
    Ok(())
}
