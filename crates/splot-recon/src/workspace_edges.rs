// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Edge helpers for current-frame workspaces.

use super::CurrentFramePlane;
use crate::{IntraDcEdges, PlaneRect, ReconError, ReconSample, Result};

const CURRENT_FRAME_INTRA_EDGE_CAPACITY: usize = 64;

/// Owned edge samples read from a current-frame workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentFrameIntraEdges<T: ReconSample> {
    left: [T; CURRENT_FRAME_INTRA_EDGE_CAPACITY],
    left_len: usize,
    above: [T; CURRENT_FRAME_INTRA_EDGE_CAPACITY],
    above_len: usize,
}

impl<T: ReconSample> Default for CurrentFrameIntraEdges<T> {
    fn default() -> Self {
        Self {
            left: [T::default(); CURRENT_FRAME_INTRA_EDGE_CAPACITY],
            left_len: 0,
            above: [T::default(); CURRENT_FRAME_INTRA_EDGE_CAPACITY],
            above_len: 0,
        }
    }
}

impl<T: ReconSample> CurrentFrameIntraEdges<T> {
    /// Returns left edge samples when they were inside workspace storage.
    pub fn left_samples(&self) -> Option<&[T]> {
        (self.left_len != 0).then(|| &self.left[..self.left_len])
    }

    /// Returns above edge samples when they were inside workspace storage.
    pub fn above_samples(&self) -> Option<&[T]> {
        (self.above_len != 0).then(|| &self.above[..self.above_len])
    }

    /// Borrows the owned edges as DC prediction inputs.
    pub fn as_dc_edges(&self) -> IntraDcEdges<'_, T> {
        IntraDcEdges::new(self.left_samples(), self.above_samples())
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    pub(super) fn dc_edges_for_rect_into(
        &self,
        nominal: PlaneRect,
        edges: &mut CurrentFrameIntraEdges<T>,
    ) -> Result<()> {
        edges.left_len = 0;
        edges.above_len = 0;
        let rect = self.clamp_rect_to_storage(nominal)?;
        self.dc_edge_samples(nominal, rect, false, &mut edges.left, &mut edges.left_len)?;
        self.dc_edge_samples(nominal, rect, true, &mut edges.above, &mut edges.above_len)
    }

    fn dc_edge_samples(
        &self,
        nominal: PlaneRect,
        rect: PlaneRect,
        is_above: bool,
        samples: &mut [T; CURRENT_FRAME_INTRA_EDGE_CAPACITY],
        out_len: &mut usize,
    ) -> Result<()> {
        let available = if is_above {
            nominal.y() > 0
        } else {
            nominal.x() > 0
        };
        if !available {
            return Ok(());
        }
        let nominal_len = if is_above {
            nominal.width()
        } else {
            nominal.height()
        };
        if nominal_len > CURRENT_FRAME_INTRA_EDGE_CAPACITY {
            return Err(ReconError::ArithmeticOverflow {
                context: "workspace intra edge inline capacity",
            });
        }
        let actual_len = if is_above {
            let range = self.row_range(rect.y() - 1, rect.x(), rect.width())?;
            // splot-copy-ok: materialize bounded above-edge scratch for intra prediction
            samples[..rect.width()].copy_from_slice(&self.samples[range]);
            rect.width()
        } else {
            let row = self.band_row(rect.y(), rect.height())?;
            let column = row * self.stride_samples() + rect.x() - 1;
            let stride = self.stride_samples();
            for (index, slot) in samples[..rect.height()].iter_mut().enumerate() {
                *slot = self.samples[column + index * stride];
            }
            rect.height()
        };
        if actual_len < nominal_len {
            let last = samples[actual_len - 1];
            samples[actual_len..nominal_len].fill(last);
        }
        *out_len = nominal_len;
        Ok(())
    }
}
