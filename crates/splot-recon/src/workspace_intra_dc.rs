// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Current-frame workspace DC intra prediction helpers.

use super::{CurrentFrameIntraEdges, CurrentFrameWorkspace, block_rect};
use crate::{IntraRectBlockSize, PlaneId, ReconSample, Result};

impl<T: ReconSample> CurrentFrameWorkspace<T> {
    crate::pub_getters! {
        "Extracts left and above in-storage edges for a rectangular block."
        fn intra_dc_edges_for_rect(&self, plane: PlaneId, x: usize, y: usize, size: IntraRectBlockSize) -> Result<CurrentFrameIntraEdges<T>> => { let mut e = CurrentFrameIntraEdges::default(); self.intra_dc_edges_for_rect_into(plane, x, y, size, &mut e)?; Ok(e) };
        "`Self::intra_dc_edges_for_rect` into caller storage without moving sample arrays."
        fn intra_dc_edges_for_rect_into(&self, plane: PlaneId, x: usize, y: usize, size: IntraRectBlockSize, edges: &mut CurrentFrameIntraEdges<T>) -> Result<()> => self.plane(plane)?.dc_edges_for_rect_into(block_rect(x, y, size)?, edges);
    }
}
