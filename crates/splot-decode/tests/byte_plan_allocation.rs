// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A malformed payload must not allocate a full plan for its valid OBU prefix.

use splot_core::annexb::ObuEnvelope;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_decode::{DecodeContext, DecodeError, DecodeOptions};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOCATOR: &StatsAlloc<std::alloc::System> = &INSTRUMENTED_SYSTEM;

#[test]
fn malformed_payload_keeps_the_envelope_memory_bound() {
    let alloc = |obus: usize, ivf: bool| {
        let mut bytes = [1u8, 8].repeat(obus);
        bytes.extend([10, 16]);
        if ivf {
            let mut file = Vec::new();
            write_ivf_header(&mut file, &IvfHeader::new(*b"AV02", 64, 64, 1, 1, 1)).unwrap();
            write_ivf_frame(&mut file, 0, &bytes).unwrap();
            bytes = file;
        }
        let reg = Region::new(ALLOCATOR);
        let res = DecodeContext::plan_bytes(&bytes, DecodeOptions::default());
        let used = reg.change().bytes_allocated;
        assert!(matches!(res, Err(DecodeError::MalformedSource { .. })));
        used
    };
    let (prefix, per_obu) = (4096, size_of::<ObuEnvelope<'_>>() + 4);
    for ivf in [false, true] {
        assert!(alloc(2 * prefix, ivf).saturating_sub(alloc(prefix, ivf)) <= prefix * per_obu);
    }
}
