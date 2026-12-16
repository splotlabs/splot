// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-parser` — reusable AV2 elementary stream parsing (AV2 Annex B).
//!
//! The caller owns the bytes. [`Obus`] iterates the OBUs of a temporal unit whose end the caller
//! already knows, for example one container sample. [`TuFramer`] finds the end of the next
//! temporal unit in a stream that arrives in arbitrary pieces. [`UnitReader`] does both for a
//! [`std::io::Read`] source that holds a raw stream or an IVF file.
//!
//! This crate reports structure. It does not decide conformance, and it does not decode.

mod framer;
mod obus;
mod reader;

pub use framer::{Framing, FramingError, TuFramer};
pub use obus::{Obu, Obus};
pub use reader::{IvfRecord, Unit, UnitReader};
pub use splot_core;
