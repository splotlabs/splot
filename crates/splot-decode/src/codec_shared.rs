// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Internal AV2 syntax, context, and reconstruction primitives shared between `splot-decode` and `splot-encode`. Not part of the stable public API. The encoder calls the `*_u16` functions, because a generic function would be compiled again in `splot-encode`.

pub use crate::bitstream::tile_payload;
pub mod filters {
    pub use crate::filters::{bru, ccso, cdef, deblock, gdf, wienerns_lr};
}
pub mod pipeline {
    pub use crate::pipeline::{
        deblock_quant_deltas, derive_visible_luma_rect, frame_engine, frame_ref_update_from_core,
        general_intra, inflight, is_key_or_switch, malformed_tile_payload,
    };
}
pub mod prediction {
    pub use crate::prediction::{chroma, inter, intra_edge};
}
pub mod reference {
    pub use crate::reference::buffer;
}
pub mod residual {
    pub use crate::residual::pipeline;
}
pub mod tile {
    pub use crate::tile::{
        SB_ROW_WINDOW_ABOVE_ROWS, SbRowWindow, block_context, frame_superblock_h4,
    };
}
