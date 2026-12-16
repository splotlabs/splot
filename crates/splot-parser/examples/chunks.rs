// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Finds the temporal units of a raw stream that arrives in pieces of any size, for example from
//! a socket. The application owns the buffer, and the limit of the framer also limits it.
//!
//! `cargo run -p splot-parser --example chunks < stream.obu`

use splot_parser::splot_core::span::ByteOffset;
use splot_parser::{Framing, TuFramer};
use std::error::Error;
use std::io::{self, Read, Write as _};

const MAX_UNIT_BYTES: usize = 4 << 20;

fn main() -> Result<(), Box<dyn Error>> {
    let mut out = io::stdout();
    each_unit(io::stdin(), 4096, |offset, unit| {
        writeln!(out, "{offset}: {} bytes", unit.len())
    })
}

/// Calls `visit` with the offset and the bytes of each temporal unit.
pub(crate) fn each_unit(
    mut input: impl Read,
    chunk_bytes: usize,
    mut visit: impl FnMut(ByteOffset, &[u8]) -> io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let mut framer = TuFramer::with_max_unit_bytes(MAX_UNIT_BYTES);
    let (mut buffer, mut offset, mut ended) = (Vec::new(), ByteOffset::new(0), false);
    loop {
        match framer.frame(&buffer, ended)? {
            Framing::Unit { len } => {
                visit(offset, &buffer[..len])?;
                buffer.drain(..len);
                offset = offset.saturating_add(len as u64);
            }
            Framing::NeedMore { .. } => {
                let held = buffer.len();
                buffer.resize(held + chunk_bytes, 0);
                let result = input.read(&mut buffer[held..]);
                buffer.truncate(held + result.as_ref().map_or(0, |&received| received));
                ended = match result {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
                    result => result? == 0,
                };
            }
            Framing::End => return Ok(()),
        }
    }
}
