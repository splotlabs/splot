// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Parses one temporal unit whose boundaries the application already knows, for example one
//! sample of a container. The OBUs and their payloads borrow the bytes of the application.
//!
//! `cargo run -p splot-parser --example unit -- sample.obu`

use splot_parser::splot_core::span::ByteOffset;
use splot_parser::splot_core::types::EmbeddedLayerId;
use splot_parser::{FrameFacts, Parser};
use std::error::Error;
use std::io::{self, Write};

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: unit <sample.obu>")?;
    describe(&std::fs::read(path)?, ByteOffset::new(0), &mut io::stdout())
}

/// Describes the unit, whose first byte is at `offset` of its file or stream.
pub(crate) fn describe(
    sample: &[u8],
    offset: ByteOffset,
    out: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    let mut parser = Parser::new();
    for item in parser.obus(sample, offset) {
        let (obu, facts) = item?;
        let (kind, at, len) = (obu.header.obu_type, obu.offset.get(), obu.payload.len());
        writeln!(out, "{at}: {kind:?}, {len} payload bytes")?;
        if let Some(header) = facts.frame.as_ref().and_then(FrameFacts::core) {
            let (kind, hint) = (header.frame_type, header.order_hint);
            writeln!(out, "  frame type {kind:?}, order hint {hint:?}")?;
        }
    }
    for layer in parser.end_temporal_unit().changed_layers.iter() {
        if let Some(info) = parser.stream_info(layer, EmbeddedLayerId::from_bits(0)) {
            let (id, size) = (layer.get(), info.visible_size());
            let (depth, timing) = (info.bit_depth.bit_depth(), info.timing);
            writeln!(out, "layer {id}: {size:?}, {depth} bits, timing {timing:?}")?;
        }
    }
    Ok(())
}
