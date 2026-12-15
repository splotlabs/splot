// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fuzzing-only harnesses for crate-private decoder frontiers (`CONF-TILE-PAYLOAD-DECODE-FUZZ`).

use splot_core::headers::tile_group::parse_tile_group_framing;
use splot_core::span::ByteOffset;
use splot_core::types::ObuType;

use crate::bitstream::tile_payload::{
    TileFrameFacts, TileGridFacts, TilePayloadBoundaryInput, plan_tile_payload_boundary,
};
use crate::{DecodeLimitThreshold, DecodeLimits};

const MI_STARTS: [u32; 2] = [0, 16];

/// Outcome from one tile-payload fuzzing harness call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TilePayloadFuzzOutcome {
    /// Boundary outcome when the tile-payload boundary accepted the input.
    pub boundary: Option<TilePayloadBoundaryFuzzOutcome>,
    /// Whether the harness reached a typed error.
    pub typed_error: bool,
}

/// Compact outcome from a successful tile-payload boundary plan.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TilePayloadBoundaryFuzzOutcome {
    /// Planned tile number.
    pub tile_num: u32,
    /// Number of bytes exposed to the future tile decoder.
    pub tile_bytes_len: usize,
    /// Planned `tileSize`.
    pub tile_size: u64,
}

/// Runs one bounded tile-payload fuzzing case.
#[must_use]
pub fn run_tile_payload_decode_fuzz_case(data: &[u8]) -> TilePayloadFuzzOutcome {
    let err = TilePayloadFuzzOutcome {
        boundary: None,
        typed_error: true,
    };
    let &[flags, len_seed, lim_seed, det_seed, ref rest @ ..] = data else {
        return err;
    };
    let mut good = [0x12u8, 0xFB];
    let payload: &[u8] = if flags & 4 == 0 {
        &rest[..usize::from(len_seed).min(128).min(rest.len())]
    } else {
        for c in rest.chunks_exact(2).take(usize::from(det_seed).min(8)) {
            good[usize::from(c[0]) % 2] = c[1];
        }
        &good
    };
    let max = DecodeLimitThreshold::Max;
    let limits = DecodeLimits::DEFAULT
        .with_max_tile_payload_bytes(max(1 + u64::from(lim_seed & 0x7f)))
        .with_max_tile_count(max(1 + u64::from((lim_seed >> 6) & 3)))
        .with_max_tile_partition_steps(max(1 + u64::from(lim_seed & 0x3f)))
        .with_max_luma_samples_per_frame(max(256));
    let (s, e, br) =
        [(0, 0, false), (0, 1, false), (1, 0, false), (0, 1, true)][usize::from((flags >> 3) & 3)];
    let framing = parse_tile_group_framing(payload, s, e, 1 + u32::from((flags >> 5) & 3), br);
    let obu_type = [ObuType::ClosedLoopKey, ObuType::RasFrame][usize::from(det_seed >> 7)];
    let frame = TileFrameFacts::new(
        obu_type,
        det_seed & 0x40 == 0,
        det_seed & 0x10 == 0,
        255,
        flags & 1 != 0,
    );
    let grid = TileGridFacts::new(1, 1, &MI_STARTS, &MI_STARTS);
    let input =
        TilePayloadBoundaryInput::new(payload, ByteOffset::new(128), &framing, grid, frame, limits);
    let Ok(plan) = plan_tile_payload_boundary(&input) else {
        return err;
    };
    let boundary = match (plan.work_units(), framing.tiles.as_slice()) {
        ([u], [d]) => plan
            .resolved_tile_bytes(u)
            .map(|b| TilePayloadBoundaryFuzzOutcome {
                tile_num: u.tile_num(),
                tile_bytes_len: b.len(),
                tile_size: d.tile_size,
            }),
        _ => None,
    };
    TilePayloadFuzzOutcome {
        boundary,
        typed_error: false,
    }
}
