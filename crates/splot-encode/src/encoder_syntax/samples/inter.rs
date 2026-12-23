// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The operations on inter predictions, which stay in the reconstruction
//! until the next one overwrites them.

use splot_recon::PlaneId;

use super::{
    BlockDims, NO_SOURCE, OUTSIDE, Result, Strided, TileSamples, TransformBlock, dims, extended,
    kernels, rule, shown,
};

/// The left, top, width and height of a luma rectangle.
type Rect = (usize, usize, usize, usize);

impl TileSamples {
    /// The summed [`Self::block_sse`] of `blocks`.
    pub(crate) fn blocks_sse(&self, blocks: &[TransformBlock]) -> Result<u64> {
        blocks.iter().map(|tx| self.block_sse(tx)).sum()
    }

    /// The summed [`Self::block_satd`] of `blocks`.
    pub(crate) fn blocks_satd(&mut self, blocks: &[TransformBlock]) -> Result<u64> {
        blocks.iter().map(|tx| self.block_satd(tx)).sum()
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
            kernels().sse(source, source_stride, samples, stride, quadrant)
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
        for y in (0..h).step_by(8) {
            for x in (0..w).step_by(8) {
                let source = &source[y * source_stride + x..];
                let samples = &samples[y * stride + x..];
                let unit = BlockDims::SQUARE_8;
                let satd = kernels().satd(source, source_stride, samples, stride, unit);
                each((tx.x + x, tx.y + y), satd);
            }
        }
        Ok(())
    }

    /// Whether the frame stores the whole luma `rect`.
    pub(crate) fn stores_luma(&self, rect: Rect) -> Result<bool> {
        Ok(self.stored_luma(rect)?.is_some())
    }

    /// The SATD of the luma `rect`, which the frame stores.
    pub(crate) fn luma_satd(&self, rect: Rect) -> Result<u64> {
        let (samples, stride) = self.stored_luma(rect)?.ok_or(OUTSIDE)?;
        let (source, source_stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let (x, y, w, h) = rect;
        let source = &source[y * source_stride + x..];
        Ok(kernels().satd(source, source_stride, samples, stride, dims((w, h))?))
    }

    /// The samples from the top left of the luma rectangle on and their
    /// stride, `None` where the frame does not store all of it.
    fn stored_luma(&self, (x, y, w, h): Rect) -> Result<Option<Strided<'_>>> {
        let plane = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("luma samples"))?;
        let (size, stride) = (plane.storage_size(), plane.stride_samples());
        let stored = x + w <= size.width() && y + h <= size.height();
        Ok(stored.then(|| (&plane.samples()[y * stride + x..], stride)))
    }
}
