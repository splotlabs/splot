// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Supported-subset AV2 Tile/Saved/Frame CDF lifecycle boundary.

#[cfg(test)]
use super::SavedCdfSubset;
use super::{FrameCdfSubset, TileCdfSavePolicy, TileCdfSubset, TileCdfWorkUnitBoundary};

impl FrameCdfSubset {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn frame_end_updated(frame: &Self, saved: Option<SavedCdfSubset>) -> Self {
        let mut rows = saved.map_or_else(|| frame.rows.clone(), |s| s.rows);
        rows.scale_counts_for_frame_end_update();
        Self { rows }
    }
    crate_getters! {
        pub(crate) fn reset_output_from(&mut self, frame: &Self) => self.rows.clone_from(&frame.rows);
        pub(crate) fn transfer_saved_tile(&mut self, tile: &mut TileCdfWorkUnitBoundary) -> bool {
            if !tile.save_policy().copy_cdf { return false; }
            core::mem::swap(&mut self.rows, &mut tile.tile_cdfs_mut().rows);
            self.scale_saved_counts();
            true
        }
        fn scale_saved_counts(&mut self) {
            self.rows.scale_counts_for_frame_end_update();
            #[cfg(any(debug_assertions, fuzzing))]
            assert!(self.rows.rows_valid(), "a saved CDF row left the § 8.2.6 invariants");
        }
    }
    /// Sets `self` to the saved CDFs at frame end, folded in tile order and scaled (§ 7.23).
    pub fn fold_frame_end<'a>(
        &mut self,
        frame: &Self,
        tiles: impl IntoIterator<Item = (u32, &'a TileCdfSubset, TileCdfSavePolicy)>,
    ) {
        let mut saved = false;
        for (tile_num, tile, policy) in tiles {
            if policy.copy_cdf {
                self.rows.clone_from(&tile.rows);
                saved = true;
            } else if policy.avg_cdf {
                if !saved {
                    self.rows.clone_from(&frame.rows);
                    saved = true;
                }
                self.rows
                    .avg_from_tile(tile_num, &tile.rows, policy.num_log2);
            }
        }
        if !saved {
            self.rows.clone_from(&frame.rows);
        }
        self.scale_saved_counts();
    }
}

#[cfg(test)]
impl SavedCdfSubset {
    pub(crate) fn apply_completed_tile(
        slot: &mut Option<SavedCdfSubset>,
        frame: &FrameCdfSubset,
        tile_num: u32,
        tile: &TileCdfSubset,
        policy: TileCdfSavePolicy,
    ) {
        if policy.copy_cdf {
            *slot = Some(SavedCdfSubset {
                rows: tile.rows.clone(),
            });
        } else if policy.avg_cdf {
            slot.get_or_insert_with(|| SavedCdfSubset::from_frame(frame))
                .rows
                .avg_from_tile(tile_num, &tile.rows, policy.num_log2);
        }
    }
}
