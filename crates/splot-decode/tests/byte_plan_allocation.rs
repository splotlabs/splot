// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A malformed payload must not allocate a full plan for its valid OBU prefix.
//! Run this check in its own test binary because the allocator is process-wide.

#![expect(clippy::unwrap_used)]

use splot_core::annexb::ObuEnvelope;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_decode::{DecodeContext, DecodeError, DecodeOptions};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

const MARKER: [u8; 2] = [1, 8];

fn allocated_for_prefix(obus: usize, ivf: bool) -> usize {
    let mut bytes = MARKER.repeat(obus);
    bytes.extend([10, 16]); // The final OBU declares more bytes than remain.
    if ivf {
        let mut file = Vec::new();
        write_ivf_header(&mut file, &IvfHeader::new(*b"AV02", 64, 64, 1, 1, 1)).unwrap();
        write_ivf_frame(&mut file, 0, &bytes).unwrap();
        bytes = file;
    }
    let region = Region::new(ALLOCATOR);
    let result = DecodeContext::plan_bytes(&bytes, DecodeOptions::default());
    let allocated = region.change().bytes_allocated;
    assert!(matches!(result, Err(DecodeError::MalformedSource { .. })));
    allocated
}

#[test]
fn malformed_payload_keeps_the_envelope_memory_bound() {
    // The original parser retained envelopes and could grow an IVF payload buffer
    // to the next power of two. The error message has a fixed allocation cost.
    let prefix = 4096;
    let per_obu = size_of::<ObuEnvelope<'_>>() + 2 * MARKER.len();
    for ivf in [false, true] {
        let small = allocated_for_prefix(prefix, ivf);
        let large = allocated_for_prefix(2 * prefix, ivf);
        assert!(large.saturating_sub(small) <= prefix * per_obu);
    }
}
