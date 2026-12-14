// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-core` — AV2 bitstream model and panic-free parsing foundation.

#[macro_use]
mod macros;
pub mod annexb;
pub mod bitio;
pub mod coefficient;
pub mod error;
pub mod headers;
pub mod hls;
pub mod hls_state;
pub mod ivf;
pub mod leb128;
pub mod level;
pub mod math;
pub mod obu;
pub mod segment;
pub mod simd;
pub mod span;
pub mod stream;
pub mod stream_reader;
pub mod symbol;
pub mod syntax;
pub mod tables;
/// Shared MSB-first bit-writer test helper (test-only; see `test_bits::Bits`).
#[cfg(test)]
mod test_bits;
#[cfg(test)]
mod test_support;
pub mod tile;
pub mod types;
#[cfg(any(test, feature = "bitstream-writer"))]
pub mod write;
pub use error::{Error, Result};
#[cfg(test)]
#[path = "../../../tests/perf/kernel_timing.rs"]
mod kernel_timing;
