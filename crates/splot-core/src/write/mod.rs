// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Core AV2 bitstream writer primitives (`BitWriter`, `WriteError`, and OBU header/Annex B framing).

pub mod bit_writer;
pub mod error;
pub mod obu;
pub use bit_writer::BitWriter;
pub use error::{WriteError, WriteResult};
pub use obu::{write_annexb_obu, write_obu_header, write_obu_header_extension};
