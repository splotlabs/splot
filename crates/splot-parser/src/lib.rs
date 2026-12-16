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

mod access;
mod content;
mod frame_unit;
mod framer;
mod info;
mod obus;
mod parser;
mod reader;
mod references;

pub use access::{AccessDependency, RandomAccess, RandomAccessKind};
pub use content::EffectiveContentInterpretation;
pub use frame_unit::{FrameBoundary, StructureFact, StructureKind};
pub use framer::{Framing, FramingError, TuFramer};
pub use info::StreamInfo;
pub use obus::{Obu, Obus};
pub use parser::{
    FrameFacts, ObuFacts, ParsedObus, Parser, SequenceReference, StoredSequenceHeader, UnitFacts,
};
pub use reader::{IvfRecord, Unit, UnitReader};
pub use splot_core;
