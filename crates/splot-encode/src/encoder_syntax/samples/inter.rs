// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The operations on inter predictions, which stay in the reconstruction
//! until the next one overwrites them.

use splot_recon::{PlaneId, ReconSample};

use super::{
    LumaRect, NO_SOURCE, OUTSIDE, Result, Strided, TileSamples, TransformBlock, dims, extended,
    kernels, rule, satd_with, shown,
};

impl<T: ReconSample> TileSamples<T> {
    /// The summed [`Self::block_sse`] of `blocks`.
    pub(crate) fn blocks_sse(&self, blocks: &[TransformBlock]) -> Result<u64> {
        blocks.iter().map(|tx| self.block_sse(tx)).sum()
    }

    /// The summed [`Self::block_satd`] of `blocks`.
    pub(crate) fn blocks_satd(&mut self, blocks: &[TransformBlock]) -> Result<u64> {
        blocks.iter().map(|tx| self.block_satd(tx)).sum()
    }

    /// Summed [`Self::block_satd`] of `blocks`, split into `(luma, chroma)`.
    pub(crate) fn blocks_satd_by_plane(&mut self, blocks: &[TransformBlock]) -> Result<(u64, u64)> {
        let (mut luma, mut chroma) = (0u64, 0u64);
        for tx in blocks {
            let satd = self.block_satd(tx)?;
            if tx.plane == 0 {
                luma += satd;
            } else {
                chroma += satd;
            }
        }
        Ok((luma, chroma))
    }

    /// The squared error of each quadrant of `tx`, in raster order; samples
    /// past the edge of the source or of the frame storage repeat it.
    pub(crate) fn quadrant_sse(&mut self, tx: &TransformBlock) -> Result<[u64; 4]> {
        let ((source, source_stride), (w, h), _) = shown(self.source.as_deref(), tx)?;
        let (samples, stride) = extended(&self.workspace, &mut self.clip, tx, (w, h))?;
        let quadrant = dims((w / 2, h / 2))?;
        Ok(core::array::from_fn(|i| {
            let (x, y) = (i % 2 * w / 2, i / 2 * h / 2);
            let (source, samples) = (&source[y * source_stride + x..], &samples[y * stride + x..]);
            kernels().sse(
                Some(self.backend),
                (source, source_stride),
                (samples, stride),
                quadrant,
            )
        }))
    }

    /// Gives `each` the position and the SATD of every 8x8 unit of `tx`,
    /// whose sides are at least 8. The sum is [`Self::block_satd`].
    pub(crate) fn unit_satds(
        &mut self,
        tx: &TransformBlock,
        mut each: impl FnMut((usize, usize), u64),
    ) -> Result<()> {
        let ((source, source_stride), (w, h), _) = shown(self.source.as_deref(), tx)?;
        let (samples, stride) = extended(&self.workspace, &mut self.clip, tx, (w, h))?;
        crate::kernels::encode_simd!(Some(self.backend), simd => {
            for y in (0..h).step_by(8) {
                for x in (0..w).step_by(8) {
                    let source = &source[y * source_stride + x..];
                    let samples = &samples[y * stride + x..];
                    let cost = crate::kernels::satd8x8_with(simd, (source, source_stride), (samples, stride));
                    each((tx.x + x, tx.y + y), cost);
                }
            }
        });
        Ok(())
    }

    /// Whether the frame stores the whole luma `rect`.
    pub(crate) fn stores_luma(&self, rect: LumaRect) -> Result<bool> {
        Ok(self.stored_luma(rect)?.is_some())
    }

    /// The SATD of the luma `rect`, which the frame stores.
    pub(crate) fn luma_satd(&self, rect: LumaRect) -> Result<u64> {
        let (samples, stride) = self.stored_luma(rect)?.ok_or(OUTSIDE)?;
        let (source, source_stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let (x, y, w, h) = rect;
        let source = &source[y * source_stride + x..];
        Ok(satd_with(
            Some(self.backend),
            (source, source_stride),
            (samples, stride),
            dims((w, h))?,
        ))
    }

    /// The samples from the top left of the luma rectangle on and their
    /// stride, `None` where the frame does not store all of it.
    fn stored_luma(&self, (x, y, w, h): LumaRect) -> Result<Option<Strided<'_, T>>> {
        let plane = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("luma samples"))?;
        let (size, stride) = (plane.storage_size(), plane.stride_samples());
        let stored = x + w <= size.width() && y + h <= size.height();
        Ok(stored.then(|| (&plane.samples()[y * stride + x..], stride)))
    }
}
