// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Supported-subset AV2 Tile/Saved/Frame CDF lifecycle boundary.

use splot_core::simd::SimdBackend;

use super::{FrameCdfSubset, TileCdfSavePolicy, TileCdfSubset, TileCdfWorkUnitBoundary};

impl FrameCdfSubset {
    crate_getters! {
        pub(crate) fn reset_output_from(&mut self, frame: &Self) => self.rows.clone_from(&frame.rows);
        pub(crate) fn transfer_saved_tile(&mut self, backend: SimdBackend, tile: &mut TileCdfWorkUnitBoundary) -> bool {
            if !tile.save_policy().copy_cdf { return false; }
            core::mem::swap(&mut self.rows, &mut tile.tile_cdfs_mut().rows);
            splot_core::with_simd!(backend, simd => self.scale_saved_counts(simd));
            true
        }
        fn scale_saved_counts(&mut self, simd: impl fearless_simd::Simd) {
            self.rows.scale_counts_for_frame_end_update(simd);
            #[cfg(any(debug_assertions, fuzzing))]
            assert!(self.rows.rows_valid(), "a saved CDF row left the § 8.2.6 invariants");
        }
    }
    /// Sets `self` to the saved CDFs at frame end, folded in tile order and scaled (§ 7.23).
    pub fn fold_frame_end<'a>(
        &mut self,
        backend: SimdBackend,
        frame: &Self,
        tiles: impl IntoIterator<Item = (u32, &'a TileCdfSubset, TileCdfSavePolicy)>,
    ) {
        splot_core::with_simd!(backend, simd => {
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
                        .average::<false, _>(simd, &tile.rows, tile_num, policy.num_log2);
                }
            }
            if !saved {
                self.rows.clone_from(&frame.rows);
            }
            self.scale_saved_counts(simd);
        });
    }
}
