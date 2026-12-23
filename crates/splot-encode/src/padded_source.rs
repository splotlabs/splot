// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Edge-replicated source planes shared across frame coding, mode decision,
//! motion search, and palette search.

use crate::encoder_syntax::{CodedSample, IntraTileSyntax, TransformBlock};
use crate::frame::{SourceFrame, SourcePlanes};
use crate::hme::Plane;
use crate::kernels::{BlockDims, kernels};
use crate::tile_writer::TileWriterError;
use splot_recon::{PixelFormat, PlaneSize, PlaneSlice, ReconSample};
use std::sync::Arc;

/// Source planes extended by edge replication to cover every coded block;
/// the chroma planes of a monochrome source stay empty.
pub(crate) struct PaddedSource<T = CodedSample> {
    /// Without padding of their own: the extended samples are part of the plane.
    planes: [Arc<Plane<T>>; 3],
    visible: [Option<PlaneSize>; 3],
    subsampling: (u8, u8),
}

impl PaddedSource {
    /// `source` extended over every superblock that starts in the frame of `syntax`.
    pub(crate) fn for_tile(
        source: &SourceFrame,
        format: PixelFormat,
        syntax: &IntraTileSyntax,
    ) -> Arc<Self> {
        let ((rows, cols), sb4) = (syntax.mi_dimensions(), syntax.superblock_size4());
        Arc::new(Self::new(
            source,
            format,
            (cols + sb4) * 4,
            (rows + sb4) * 4,
        ))
    }

    pub(crate) fn new(
        source: &SourceFrame,
        format: PixelFormat,
        width: usize,
        height: usize,
    ) -> Self {
        let sizes = source.plane_sizes();
        let (sub_x, sub_y) = (format.subsampling_x(), format.subsampling_y());
        let (sub_x_u, sub_y_u) = (usize::from(sub_x), usize::from(sub_y));
        let strides = [
            width,
            width.div_ceil(1 << sub_x_u),
            width.div_ceil(1 << sub_x_u),
        ];
        let heights = [height, height.div_ceil(1 << sub_y_u)];
        let extents = core::array::from_fn(|plane| (strides[plane], heights[plane.min(1)]));
        Self {
            planes: match source.planes() {
                SourcePlanes::Eight(planes) => padded(source.views(planes), extents),
                SourcePlanes::Ten(planes) => padded(source.views(planes), extents),
            },
            visible: core::array::from_fn(|p| sizes.get(p).copied()),
            subsampling: (sub_x, sub_y),
        }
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
            let plane = &self.planes[p];
            PlaneSlice::from_strided(plane.samples(), plane.stride, size.width(), size.height())
                .ok()
        })
    }

    /// The luma plane, its stride, and its padded `(width, height)`.
    pub(crate) fn luma(&self) -> (&[T], usize, usize, usize) {
        let plane = &self.planes[0];
        (plane.samples(), plane.stride, plane.width, plane.height)
    }

    /// The plane of [`Self::luma`], which the motion search shares.
    pub(crate) fn luma_plane(&self) -> &Arc<Plane<T>> {
        &self.planes[0]
    }

    /// The source samples at the top-left of `tx` and their stride.
    pub(crate) fn at(&self, tx: &TransformBlock) -> (&[T], usize) {
        let plane = &self.planes[tx.plane];
        let samples = &plane.samples()[tx.y * plane.stride + tx.x..];
        (samples, plane.stride)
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
    core::array::from_fn(|plane| {
        let Some(view) = views[plane] else {
            return Arc::new(Plane::from_samples(Vec::new(), 0));
        };
        let (width, height) = extents[plane];
        let mut out = Vec::with_capacity(width * height);
        for y in 0..height {
            let row = view.row(y);
            out.extend(row.iter().map(|&sample| T::from(sample)));
            out.resize(out.len() + width - row.len(), T::from(row[row.len() - 1]));
        }
        Arc::new(Plane::from_samples(out, width))
    })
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
