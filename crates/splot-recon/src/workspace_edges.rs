// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Edge helpers for current-frame workspaces.

use super::CurrentFramePlane;
use crate::{PlaneRect, ReconSample, Result, error::ovf};

const EDGE_CAP: usize = 64;

/// Owned edge samples read from a current-frame workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CurrentFrameIntraEdges<T: ReconSample> {
    left: [T; EDGE_CAP],
    left_len: usize,
    above: [T; EDGE_CAP],
    above_len: usize,
}
impl<T: ReconSample> Default for CurrentFrameIntraEdges<T> {
    fn default() -> Self {
        Self {
            left: [T::default(); EDGE_CAP],
            left_len: 0,
            above: [T::default(); EDGE_CAP],
            above_len: 0,
        }
    }
}
impl<T: ReconSample> CurrentFrameIntraEdges<T> {
    crate::pub_getters! {
        "Returns left edge samples when they were inside workspace storage." fn left_samples(&self) -> Option<&[T]> => (self.left_len != 0).then(|| &self.left[..self.left_len]);
        "Returns above edge samples when they were inside workspace storage." fn above_samples(&self) -> Option<&[T]> => (self.above_len != 0).then(|| &self.above[..self.above_len]);
    }
}

impl<T: ReconSample> CurrentFramePlane<T> {
    pub(super) fn dc_edges_for_rect_into(
        &self,
        nom: PlaneRect,
        edges: &mut CurrentFrameIntraEdges<T>,
    ) -> Result<()> {
        (edges.left_len, edges.above_len) = (0, 0);
        let rc = self.clamp_rect_to_storage(nom)?;
        let capacity = || ovf("workspace intra edge inline capacity");
        if nom.x() > 0 {
            let out = edges.left.get_mut(..nom.height()).ok_or_else(capacity)?;
            let (stride, last) = (self.stride_samples(), rc.height() - 1);
            let col = self.band_row(rc.y(), rc.height())? * stride + rc.x() - 1;
            let rows = &self.samples[col..];
            let rows = &rows[..=last * stride];
            let (words, []) = out.as_chunks_mut::<4>() else {
                return Err(capacity());
            };
            if rc.height() == nom.height() {
                for (i, word) in words.iter_mut().enumerate() {
                    let start = 4 * i * stride;
                    *word = splot_core::simd::lanes_from_fn(|k| rows[start + k * stride]);
                }
            } else {
                for (i, word) in words.iter_mut().enumerate() {
                    let start = i * 4;
                    *word =
                        splot_core::simd::lanes_from_fn(|k| rows[(start + k).min(last) * stride]);
                }
            }
            edges.left_len = nom.height();
        }
        if nom.y() > 0 {
            let w = nom.width();
            let dst = edges.above.get_mut(..w).ok_or_else(capacity)?;
            let (top, pad) = dst.split_at_mut(rc.width());
            let range = self.row_range(rc.y() - 1, rc.x(), rc.width())?;
            // splot-copy-ok: materialize bounded above-edge scratch for intra prediction
            top.copy_from_slice(&self.samples[range]);
            pad.fill(top[rc.width() - 1]);
            edges.above_len = w;
        }
        Ok(())
    }
}
