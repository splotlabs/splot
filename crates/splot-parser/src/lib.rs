// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-parser` — reusable AV2 elementary stream parsing (AV2 Annex B).
//!
//! The caller owns the bytes. [`Obus`] iterates the OBUs of a temporal unit whose end the caller
//! already knows, for example one container sample. [`TuFramer`] finds the end of the next
//! temporal unit in a stream that arrives in arbitrary pieces. [`UnitReader`] does both for a
//! [`std::io::Read`] source that holds a raw stream or an IVF file. [`Parser`] adds the payload
//! syntax and the stream state that gives it a meaning: the active configuration as
//! [`StreamInfo`], the coded frame units, and the units at which decoding can start as
//! [`RandomAccess`].
//!
//! This crate reports structure. It does not decide conformance, and it does not decode.
//!
//! # Dependency
//!
//! The crate is not on crates.io. Pin a revision of the repository:
//!
//! ```toml
//! [dependencies]
//! splot-parser = { git = "https://github.com/splotlabs/splot", rev = "<commit>" }
//! ```
//!
//! [`splot_core`] is a re-export, so that an application needs no other Splot crate for the types
//! of the headers.
//!
//! # Bytes, offsets and time
//!
//! - Nothing copies a payload. [`Obus`], [`Obu`] and [`ObuFacts`] borrow the bytes of the caller,
//!   and [`Unit`] borrows the buffer of its reader until the next read. [`Parser`] keeps only
//!   parsed headers.
//! - An offset is the position in the stream or file. The caller gives the offset of the first
//!   byte of a unit, and all other offsets are relative to the same origin.
//! - The parser has no clock. [`IvfRecord::pts`] is the timestamp of the record in units of
//!   [`IvfRecord::header`]. One record can contain several temporal units, and a temporal unit can
//!   have a number of displayed pictures that is not one. [`StreamInfo::timing`] is the
//!   signaled timing, not a measured frame rate.
//!
//! # Boundaries
//!
//! When a container already gives complete temporal units, use [`Parser::obus`] for each one and
//! then [`Parser::end_temporal_unit`]. Without this call, only the next temporal delimiter ends
//! the unit, and the facts of the unit arrive with it in [`ObuFacts::previous_unit`]. For other
//! input, [`TuFramer`] finds the units in the buffer of the caller.
//!
//! # Unknown values
//!
//! An absent value means that the stream did not show it, and not that it has the default.
//! Examples are [`StreamInfo::color`], a frame header without its sequence header, and
//! [`RandomAccess::is_sufficient`]. Configuration from outside the stream comes in through
//! [`Parser::provide_sequence_header`] and [`Parser::expect_external_configuration`].
//!
//! # Limits
//!
//! [`TuFramer::with_max_unit_bytes`] and [`UnitReader::with_max_unit_bytes`] limit the size of a
//! unit before the application buffers it. The state of [`Parser`] does not grow with the length
//! of the stream. Malformed syntax is a fact in [`ObuFacts::payload`], and the parser continues.
//!
//! # Details on request
//!
//! [`Parser::observe`] reads the fields that later OBUs need. [`Parser::observe_syntax`] gives
//! the same facts, and it also reports each syntax element with its position to an observer.
//!
//! # End of the stream and seeks
//!
//! Give [`TuFramer::frame`] the end of the input, so that it returns the last unit, and call
//! [`Parser::end_temporal_unit`] one more time. To seek in a raw stream, read from a
//! [`Unit::offset`], and call [`TuFramer::reset`] with it and [`Parser::reset`]. Then the parser
//! knows only what the stream repeats, and it reports the next random access point in the same
//! way as at the start. In an IVF file, the input of the framer must end at the end of the
//! record, which is [`IvfRecord::len`] bytes after [`IvfRecord::offset`].
//!
//! # Examples
//!
//! The folder `examples` has complete programs: `unit` parses one borrowed unit, `chunks` frames
//! a stream that arrives in pieces, and `index` lists the random access points of a file.

mod access;
mod content;
mod frame_unit;
mod framer;
mod hdr;
mod info;
mod obus;
mod parser;
mod reader;
mod references;

pub use access::{AccessDependency, RandomAccess, RandomAccessKind};
pub use content::EffectiveContentInterpretation;
pub use frame_unit::{FrameBoundary, StructureFact, StructureKind};
pub use framer::{Framing, FramingError, TuFramer};
pub use hdr::{HdrDeclaration, HdrMetadata, HdrOrigin, HdrStatus, HdrUncertainty};
pub use info::StreamInfo;
pub use obus::{Obu, Obus};
pub use parser::{
    FrameFacts, ObuFacts, ParsedObus, Parser, SequenceReference, StoredSequenceHeader, UnitFacts,
};
pub use reader::{IvfRecord, Unit, UnitReader};
pub use splot_core;
