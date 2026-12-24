// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Edge-replicated source planes shared across frame coding, mode decision,
//! motion search, and palette search.

use crate::encoder_syntax::{IntraTileSyntax, TransformBlock};
use crate::frame::{ByDepth, SourceFrame, SourcePlanes, depth_methods};
use crate::hme::Plane;
use crate::kernels::{BlockDims, kernels};
use crate::tile_writer::TileWriterError;
use splot_recon::{PixelFormat, PlaneSize, PlaneSlice, ReconSample};
use std::sync::Arc;

/// A shared luma plane in the sample type of the video.
pub(crate) type LumaPlane = ByDepth<Arc<Plane<u8>>, Arc<Plane<u16>>>;

/// The [`PaddedSource`] of a frame in the sample type of the video.
pub(crate) type Source = ByDepth<Arc<PaddedSource<u8>>, Arc<PaddedSource<u16>>>;

/// Source planes extended by edge replication to cover every coded block;
/// the chroma planes of a monochrome source stay empty.
pub(crate) struct PaddedSource<T> {
    planes: [Arc<Plane<T>>; 3],
    luma: LumaPlane,
    visible: [Option<PlaneSize>; 3],
    subsampling: (u8, u8),
}

impl Source {
    /// `source` extended over every superblock that starts in the frame of `syntax`.
    pub(crate) fn for_tile(
        source: &SourceFrame,
        format: PixelFormat,
        syntax: &IntraTileSyntax,
    ) -> Self {
        let ((rows, cols), sb4) = (syntax.mi_dimensions(), syntax.superblock_size4());
        Self::new(source, format, (cols + sb4) * 4, (rows + sb4) * 4)
    }

    pub(crate) fn new(
        source: &SourceFrame,
        format: PixelFormat,
        width: usize,
        height: usize,
    ) -> Self {
        let sizes = source.plane_sizes();
        let (sub_x, sub_y) = (format.subsampling_x(), format.subsampling_y());
        let chroma = (width.div_ceil(1 << sub_x), height.div_ceil(1 << sub_y));
        let extents = [(width, height), chroma, chroma];
        let (planes, luma) = match source.planes() {
            SourcePlanes::Eight(planes) => {
                let views = source.views(planes);
                let luma = Arc::new(extended(views[0], extents[0], |sample| sample));
                (padded(views, extents), ByDepth::Eight(luma))
            }
            SourcePlanes::Ten(planes) => {
                let planes = padded(source.views(planes), extents);
                let luma = Arc::clone(&planes[0]);
                (planes, ByDepth::Ten(luma))
            }
        };
        Self::Ten(Arc::new(PaddedSource {
            planes,
            luma,
            visible: core::array::from_fn(|p| sizes.get(p).copied()),
            subsampling: (sub_x, sub_y),
        }))
    }

    /// The source of the same samples whose shared luma has `u16` samples.
    #[cfg(test)]
    pub(crate) fn with_words(self) -> Self {
        let mut source = Arc::into_inner(self.ten().unwrap()).unwrap();
        source.luma = ByDepth::Ten(Arc::clone(&source.planes[0]));
        Self::Ten(Arc::new(source))
    }

    depth_methods! {
        pub(crate) fn shared_luma(&self) -> LumaPlane;
        pub(crate) fn subsampling(&self) -> (u8, u8);
        pub(crate) fn visible_luma(&self)
            -> core::result::Result<(usize, usize), TileWriterError>;
    }
}

impl<T: ReconSample> PaddedSource<T> {
    /// Chroma horizontal and vertical subsampling shifts `(sub_x, sub_y)`.
    pub(crate) const fn subsampling(&self) -> (u8, u8) {
        self.subsampling
    }

    /// The view of each plane the source has. Its samples include the padding.
    pub(crate) fn views(&self) -> [Option<PlaneSlice<'_, T>>; 3] {
        core::array::from_fn(|p| {
            let size = self.visible[p]?;
            PlaneSlice::from_strided(
                self.planes[p].samples(),
                self.planes[p].stride,
                size.width(),
                size.height(),
            )
            .ok()
        })
    }

    /// The luma plane, its stride, and its padded `(width, height)`.
    pub(crate) fn luma(&self) -> (&[T], usize, usize, usize) {
        let y = &self.planes[0];
        (y.samples(), y.stride, y.width, y.height)
    }

    /// The padded luma plane in the sample type of the video.
    pub(crate) fn shared_luma(&self) -> LumaPlane {
        self.luma.clone()
    }

    /// The source samples at the top-left of `tx` and their stride.
    pub(crate) fn at(&self, tx: &TransformBlock) -> (&[T], usize) {
        let plane = &self.planes[tx.plane];
        (&plane.samples()[tx.y * plane.stride + tx.x..], plane.stride)
    }

    /// The visible luma width and height.
    pub(crate) fn visible_luma(&self) -> core::result::Result<(usize, usize), TileWriterError> {
        self.visible[0]
            .map(|size| (size.width(), size.height()))
            .ok_or(TileWriterError::Unsupported("plane index"))
    }

    /// The part of the `w x h` samples of `tx` that the source shows.
    pub(crate) fn visible_part(
        &self,
        tx: &TransformBlock,
        (w, h): (usize, usize),
    ) -> Option<(usize, usize)> {
        let size = self.visible.get(tx.plane).copied().flatten()?;
        Some((
            w.min(size.width().saturating_sub(tx.x)),
            h.min(size.height().saturating_sub(tx.y)),
        ))
    }
}

/// The planes of `views` extended by edge replication to the widths and
/// heights `extents`, in a sample type that holds every sample of theirs.
fn padded<S: ReconSample, T: ReconSample + From<S>>(
    views: [Option<PlaneSlice<'_, S>>; 3],
    extents: [(usize, usize); 3],
) -> [Arc<Plane<T>>; 3] {
    core::array::from_fn(|p| Arc::new(extended(views[p], extents[p], T::from)))
}

/// `view` extended by edge replication to `width x height` samples; an empty
/// plane without a view.
fn extended<S: ReconSample, T: ReconSample>(
    view: Option<PlaneSlice<'_, S>>,
    (width, height): (usize, usize),
    convert: impl Fn(S) -> T,
) -> Plane<T> {
    let Some(view) = view else {
        return Plane::packed(Vec::new(), 0, 0);
    };
    let mut out = Vec::with_capacity(width * height);
    for y in 0..height {
        let row = view.row(y);
        out.extend(row.iter().map(|&sample| convert(sample)));
        out.resize(out.len() + width - row.len(), convert(row[row.len() - 1]));
    }
    Plane::packed(out, width, height)
}

/// The AC-energy loss of the strided `recon` against the strided `source`,
/// blocks of `dims` with sides at most 64, in squared-error units at `psy_rd`
/// percent: the AC energy is the SATD against zero less the SAD (the Hadamard
/// DC terms). White noise of deviation `a` over `n` samples has about
/// `6.4 * n * a` on 8x8 tiles and half that on the 4x4 tiles of a block with a
/// side under 8, which the loss doubles, so 100% charges a flat recon of noise
/// its own squared error at every block shape.
pub(crate) fn ac_energy_loss<T: ReconSample>(
    source: (&[T], usize),
    recon: (&[T], usize),
    dims: BlockDims,
    psy_rd: u8,
) -> u64 {
    const ZERO: [u16; 64 * 64] = [0; 64 * 64];
    let w = dims.width();
    let ac = |(block, stride): (&[T], usize)| {
        let satd = kernels().satd(block, stride, &ZERO, w, dims);
        satd.saturating_sub(u64::from(kernels().sad(block, stride, &ZERO, w, dims)))
    };
    let tile_gain = if w.min(dims.height()) < 8 { 2 } else { 1 };
    let loss = ac(source).abs_diff(ac(recon)) * tile_gain;
    u64::from(psy_rd) * loss * loss / (41 * (w * dims.height()) as u64 * 100)
}
