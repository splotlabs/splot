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
        for (above, out, out_len) in [
            (false, &mut edges.left, &mut edges.left_len),
            (true, &mut edges.above, &mut edges.above_len),
        ] {
            let (avail, nom_len) = if above {
                (nom.y() > 0, nom.width())
            } else {
                (nom.x() > 0, nom.height())
            };
            if !avail {
                continue;
            }
            if nom_len > EDGE_CAP {
                return Err(ovf("workspace intra edge inline capacity"));
            }
            let actual = if above {
                let range = self.row_range(rc.y() - 1, rc.x(), rc.width())?;
                // splot-copy-ok: materialize bounded above-edge scratch for intra prediction
                out[..rc.width()].copy_from_slice(&self.samples[range]);
                rc.width()
            } else {
                let st = self.stride_samples();
                let col = self.band_row(rc.y(), rc.height())? * st + rc.x() - 1;
                for (idx, slot) in out[..rc.height()].iter_mut().enumerate() {
                    *slot = self.samples[col + idx * st];
                }
                rc.height()
            };
            if actual < nom_len {
                let fill = out[actual - 1];
                out[actual..nom_len].fill(fill);
            }
            *out_len = nom_len;
        }
        Ok(())
    }
}
