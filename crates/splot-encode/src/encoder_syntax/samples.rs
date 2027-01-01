// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples of tile coding behind one owner.
//!
//! The decoder's kernels write every prediction into the reconstruction, so a
//! [`TransformBlock`] names it there and the block operations read it in place.
//!
//! [`TileSamples`] has the operations for one sample type, [`Samples`] for the
//! type of the video.

mod block_copy;
mod compound;
mod fast_intra;
mod inter;
mod reconstruct;
mod references;
mod saved;
mod source;

use block_copy::BlockCopy;
pub(crate) use compound::{
    CompoundBound, CompoundCosts, CompoundQuery, InterIntraCosts, InterIntraQuery,
};
use fast_intra::SourceDirections;
pub(crate) use fast_intra::{Direction, FastIntraBlock};
pub(super) use reconstruct::LeafContext;
pub(super) use references::Lists;
pub(crate) use references::ReferenceLuma;
pub(crate) use saved::Saved;
pub(crate) use source::{ChromaMoments, LumaRect};

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::simd::SimdBackend;
use splot_decode::codec_shared::pipeline::general_intra::GeneralIntraReconScratch;
use splot_decode::codec_shared::prediction::inter::block::interintra::InterIntraScratch;
use splot_decode::codec_shared::prediction::inter::block::intrabc::IntrabcReconCommand;
use splot_decode::codec_shared::prediction::inter::block::tip;
use splot_decode::codec_shared::prediction::inter::find_mv_stack::{
    TemporalMotionBlock, TemporalMvContext,
};
use splot_decode::codec_shared::prediction::inter::{
    InterReferenceState, InterResidualBlock, MotionVector, PlacedInterBlock, ReferenceMetadata, mc,
};
use splot_decode::codec_shared::residual::pipeline::ResidualPlanePlan;
use splot_decode::codec_shared::tile::block_context::FrameTileCtx;
use splot_decode::codec_shared::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, TileBlockDecodedState,
};
use splot_recon::PlaneId;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, FramePlaneSamples,
    OutputIndex, PixelFormat, PlanePool, PlaneRect, PlaneSize, ReconSample,
};

use super::intra::plane_id;
use super::{EncoderSyntaxError, IntraMode, Result, TransformBlock, rule, tx_log2};
use crate::frame::{ByDepth, by_depth, depth_methods};
use crate::intrabc::BvSearch;
use crate::kernels::{BlockDims, kernels, satd_with, sse_rows};
use crate::padded_source::{PaddedSource, Source};
use crate::rd::Lambda;

const NO_SOURCE: EncoderSyntaxError = EncoderSyntaxError::Samples("no source frame");
const NO_PLANE: EncoderSyntaxError = EncoderSyntaxError::Samples("no such source plane");
const OUTSIDE: EncoderSyntaxError = EncoderSyntaxError::Samples("block outside the frame storage");

/// Samples from the top left of a block on, and their stride.
type Strided<'a, T> = (&'a [T], usize);
/// A width and a height.
type Size = (usize, usize);

/// A whole reconstructed frame in the sample type of the video.
pub(crate) type ReconFrame = ByDepth<DecodedFrame<u8>, DecodedFrame<u16>>;
/// The reconstruction of one tile in the storage of its frame.
pub(crate) type TileRecon = ByDepth<CurrentFrameWorkspace<u8>, CurrentFrameWorkspace<u16>>;
/// The samples of one tile in the sample type of the video.
pub(crate) type Samples = ByDepth<TileSamples<u8>, TileSamples<u16>>;

impl Samples {
    /// Measures the following blocks against `source`.
    ///
    /// # Errors
    /// Returns an error when `source` has another sample type than the
    /// references of the tile.
    pub(crate) fn set_source(&mut self, source: &Source) -> Result<()> {
        let pair = self.as_mut().zip(source.as_ref());
        by_depth!(pair.map_err(rule("source"))?, (tile, source) => {
            tile.set_source(Arc::clone(source));
        });
        Ok(())
    }

    /// The reconstruction without the scratch buffers.
    pub(super) fn into_recon(self) -> TileRecon {
        by_depth!(map self, tile => tile.workspace)
    }

    depth_methods! {
        pub(super) fn info(&self) -> DecodedFrameInfo;
        pub(super) fn reference_metadata(&self) -> &ReferenceMetadata;
        pub(crate) fn backend(&self) -> SimdBackend;

        pub(crate) fn block_sse(&self, tx: &TransformBlock) -> Result<u64>;
        pub(crate) fn whole_sse(&self, tx: &TransformBlock) -> Result<Option<u64>>;
        pub(crate) fn residual_sse(&self, tx: &TransformBlock, residual: &[i32]) -> Result<u64>;
        pub(crate) fn block_residual(&mut self, tx: &TransformBlock, out: &mut Vec<i32>)
            -> Result<()>;
        pub(crate) fn block_satd(&mut self, tx: &TransformBlock) -> Result<u64>;
        pub(crate) fn first_sample(&self, tx: &TransformBlock) -> Result<i32>;
        pub(crate) fn attenuated_cfl_satd(
            &mut self,
            tx: &TransformBlock,
            dc: i32,
            q8: u32
        ) -> Result<u64>;
        pub(crate) fn cfl_alpha_satds_for(
            &mut self,
            tx_u: &TransformBlock,
            tx_v: &TransformBlock,
            dc: (i32, i32),
            filter_sb: (u8, usize),
            has_edges: (bool, bool)
        ) -> Result<([u64; 17], [u64; 17])>;
        pub(crate) fn hash_block(&self, tx: &TransformBlock, state: &mut impl Hasher)
            -> Result<()>;
        pub(crate) fn copy_source(&mut self, tx: &TransformBlock) -> Result<()>;

        pub(crate) fn blocks_sse(&self, blocks: &[TransformBlock]) -> Result<u64>;
        pub(crate) fn blocks_satd(&mut self, blocks: &[TransformBlock]) -> Result<u64>;
        pub(crate) fn blocks_satd_by_plane(&mut self, blocks: &[TransformBlock]) -> Result<(u64, u64)>;
        pub(crate) fn quadrant_sse(&mut self, tx: &TransformBlock) -> Result<[u64; 4]>;
        pub(crate) fn unit_satds(&mut self, tx: &TransformBlock, each: impl FnMut(Size, u64))
            -> Result<()>;
        pub(crate) fn bit_depth(&self) -> BitDepth;
        pub(crate) fn stores_luma(&self, rect: LumaRect) -> Result<bool>;
        pub(crate) fn luma_satd(&self, rect: LumaRect) -> Result<u64>;

        pub(crate) fn luma_moments(&self, square: (usize, usize, usize))
            -> Result<[(u64, u64); 64]>;
        pub(crate) fn chroma_moments(&self, square: (usize, usize, usize))
            -> Result<Option<ChromaMoments>>;
        pub(crate) fn luma_line_variances(&self, rect: LumaRect) -> Result<[u64; 2]>;
        pub(crate) fn luma_projection_scores(&self, rect: LumaRect)
            -> Option<crate::kernels::PartitionProjection>;
        pub(crate) fn luma_values(&self, rect: LumaRect, out: &mut Vec<u16>) -> Result<()>;

        pub(crate) fn rank_directions(&self, block: &FastIntraBlock) -> Result<Option<SourceDirections>>;
        pub(crate) fn fast_intra_costs(
            &mut self,
            block: &FastIntraBlock,
            modes: &[IntraMode],
            sad: bool
        ) -> Result<[u64; 13]>;
        pub(crate) fn fast_dip_scores(&mut self, block: &FastIntraBlock) -> Result<[(u8, bool, u64); 12]>;

        pub(crate) fn bv_search(
            &self,
            search: &BvSearch,
            rect: LumaRect,
            valid: &dyn Fn([i32; 2]) -> bool,
            small: bool,
            price: Option<(&[MotionVector], Lambda)>
        ) -> Result<Option<BlockCopy>>;
        pub(crate) fn bv_search_morph(
            &self,
            search: &BvSearch,
            rect: LumaRect,
            valid: &dyn Fn([i32; 2]) -> bool,
            small: bool,
            price: Option<(&[MotionVector], Lambda)>
        ) -> Result<Option<BlockCopy>>;
        pub(crate) fn bv_step_search(
            &self,
            search: &BvSearch,
            rect: LumaRect,
            valid: &dyn Fn([i32; 2]) -> bool,
            price: (&[MotionVector], Lambda),
            seed: Option<[i32; 2]>
        ) -> Result<Option<BlockCopy>>;
        pub(crate) fn bv_has_exact_copy(
            &self,
            search: &BvSearch,
            rect: LumaRect,
            valid: &dyn Fn([i32; 2]) -> bool
        ) -> Result<bool>;
        pub(crate) fn bv_refine(
            &mut self,
            rect: LumaRect,
            valid: &dyn Fn([i32; 2]) -> bool,
            best: BlockCopy
        ) -> Result<BlockCopy>;
        pub(crate) fn bv_sse(&mut self, rect: LumaRect, mv: [i32; 2]) -> Result<Option<u64>>;

        pub(super) fn compound_costs(&mut self, lists: Lists<'_>, query: &CompoundQuery)
            -> crate::tile_writer::Result<CompoundCosts>;
        pub(super) fn single_interintra_costs(
            &mut self,
            lists: Lists<'_>,
            single: (usize, MotionVector, splot_recon::InterpolationFilter),
            query: &InterIntraQuery,
            forced: bool
        ) -> crate::tile_writer::Result<InterIntraCosts>;
        pub(super) fn warp_interintra_from_workspace(
            &mut self,
            query: &InterIntraQuery,
            forced: bool
        ) -> crate::tile_writer::Result<InterIntraCosts>;
        pub(super) fn bilinear_opfl_active(
            &mut self,
            lists: Lists<'_>,
            rect: LumaRect,
            refs: (usize, usize),
            mvs: [MotionVector; 2],
            distances: [i32; 2],
            min_sad_quarter: bool
        ) -> crate::tile_writer::Result<bool>;

        pub(super) fn reconstruct_unit(
            &mut self,
            plan: &ResidualPlanePlan,
            context: (FrameTileCtx, LeafContext),
            block_decoded: &TileBlockDecodedState,
            block: CoeffBlock<'_>,
            palette_map: Option<&[u8]>
        ) -> core::result::Result<(), GeneralIntraResidualError>;
        pub(super) fn reconstruct_chroma_pair(
            &mut self,
            plan: &ResidualPlanePlan,
            context: (FrameTileCtx, LeafContext),
            block_decoded: &TileBlockDecodedState,
            pair: [CoeffBlock<'_>; 2]
        ) -> core::result::Result<(), GeneralIntraResidualError>;
        pub(super) fn add_residual(
            &mut self,
            plan: &ResidualPlanePlan,
            context: (FrameTileCtx, LeafContext),
            blocks: &[CoeffBlock<'_>]
        ) -> core::result::Result<(), GeneralIntraResidualError>;

        pub(super) fn predict_inter_blend(
            &mut self,
            placed: &PlacedInterBlock,
            lists: Lists<'_>,
            edges: (&TileBlockDecodedState, bool)
        ) -> splot_decode::error::Result<()>;
        pub(super) fn predict_inter(&mut self, placed: &PlacedInterBlock, lists: Lists<'_>)
            -> splot_decode::error::Result<()>;
        pub(super) fn predict_refined(
            &mut self,
            placed: &PlacedInterBlock,
            lists: Lists<'_>,
            refinemv: (bool, bool),
            units: &mut mc::RefinedUnits,
            predict: bool
        ) -> splot_decode::error::Result<()>;
        pub(super) fn predict_tip(
            &mut self,
            placed: &PlacedInterBlock,
            lists: Lists<'_>,
            plan: (&tip::TipFramePlan, &TemporalMvContext, (i8, i8)),
            output: (&mut tip::TipReconstructScratch, &mut Vec<TemporalMotionBlock>),
            predict: bool
        ) -> splot_decode::error::Result<()>;
        pub(super) fn predict_copy(&mut self, command: &IntrabcReconCommand)
            -> splot_decode::error::Result<()>;
        pub(super) fn add_inter_residual(
            &mut self,
            blocks: &[InterResidualBlock],
            levels: &[i32],
            qindex: u32,
            use_ddt: bool
        ) -> splot_decode::error::Result<()>;
    }
}

/// The samples of one tile: its reconstruction, the frames it predicts from
/// and the frame it codes.
pub(crate) struct TileSamples<T: ReconSample> {
    workspace: CurrentFrameWorkspace<T>,
    scratch: GeneralIntraReconScratch<T>,
    backend: SimdBackend,
    references: Arc<InterReferenceState<T>>,
    interintra: InterIntraScratch<T>,
    /// The extended copy of a block that crosses the frame storage.
    clip: Vec<T>,
    /// A prediction that the frame does not keep.
    trial: Vec<T>,
    compound: compound::CompoundScratch<T>,
    /// `None` in a tile that measures nothing: a replay or a bridge frame.
    source: Option<Arc<PaddedSource<T>>>,
}

fn frame_info(
    ((width, height), chroma, bit_depth): ((usize, usize), ChromaFormatIdc, BitDepth),
) -> Result<DecodedFrameInfo> {
    let storage = (width.next_multiple_of(8), height.next_multiple_of(8));
    PlaneSize::new(width, height)
        .and_then(|size| {
            DecodedFrameInfo::new(
                OutputIndex::new(0),
                bit_depth,
                PixelFormat::from_av2_chroma_format_idc(chroma.get())?,
                size,
                PlaneRect::new(0, 0, width, height)?,
            )
        })
        .and_then(|info| info.with_storage_luma_size(PlaneSize::new(storage.0, storage.1)?))
        .map_err(rule("frame workspace"))
}

impl<T: ReconSample> TileSamples<T> {
    fn from_workspace(
        workspace: CurrentFrameWorkspace<T>,
        backend: SimdBackend,
        references: Arc<InterReferenceState<T>>,
    ) -> Self {
        Self {
            workspace,
            scratch: GeneralIntraReconScratch::default(),
            backend,
            references,
            interintra: InterIntraScratch::default(),
            clip: Vec::new(),
            trial: Vec::new(),
            compound: compound::CompoundScratch::default(),
            source: None,
        }
    }

    /// A frame of the decoder's geometry: `width x height` samples over
    /// `MiCols * 4 x MiRows * 4` storage that predicts from `references`,
    /// without a source.
    pub(super) fn new(
        storage: ((usize, usize), ChromaFormatIdc, BitDepth),
        backend: SimdBackend,
        references: Arc<InterReferenceState<T>>,
        pool: &Arc<PlanePool>,
    ) -> Result<Self> {
        let mut spare = FramePlaneSamples::default().with_pool(Some(pool));
        let info = frame_info(storage)?;
        let workspace = CurrentFrameWorkspace::new_recycled_for_frame(info, &mut spare, true)
            .map_err(rule("frame workspace"))?;
        Ok(Self::from_workspace(workspace, backend, references))
    }

    /// A minimal 1-row band for Pass-2 filter replay that preserves frame metadata
    /// without allocating or zeroing full-frame planes.
    pub(super) fn for_replay(
        storage: ((usize, usize), ChromaFormatIdc, BitDepth),
        backend: SimdBackend,
        references: Arc<InterReferenceState<T>>,
    ) -> Result<Self> {
        let info = frame_info(storage)?;
        let workspace =
            CurrentFrameWorkspace::new_band(info, 1, None).map_err(rule("replay workspace"))?;
        Ok(Self::from_workspace(workspace, backend, references))
    }

    fn set_source(&mut self, source: Arc<PaddedSource<T>>) {
        self.source = Some(source);
    }

    /// The SIMD backend of the tile.
    const fn backend(&self) -> SimdBackend {
        self.backend
    }

    /// The squared error of `tx` over the visible samples.
    pub(crate) fn block_sse(&self, tx: &TransformBlock) -> Result<u64> {
        let (source, size, shown) = shown(self.source.as_deref(), tx)?;
        visible_sse(
            self.backend,
            source,
            inside(&self.workspace, tx, shown)?,
            size,
            shown,
        )
    }

    /// [`Self::block_sse`] of a `tx` whose samples are all visible.
    pub(crate) fn whole_sse(&self, tx: &TransformBlock) -> Result<Option<u64>> {
        let (_, size, shown) = shown(self.source.as_deref(), tx)?;
        (size == shown).then(|| self.block_sse(tx)).transpose()
    }

    /// [`Self::block_sse`] of `tx` with the row-major `residual` added, which
    /// the frame does not keep.
    pub(crate) fn residual_sse(&self, tx: &TransformBlock, residual: &[i32]) -> Result<u64> {
        let (source, size, shown) = shown(self.source.as_deref(), tx)?;
        let samples = inside(&self.workspace, tx, shown)?;
        let max = self.workspace.info().bit_depth().max_sample();
        Ok(kernels().residual_sse(
            Some(self.backend),
            source,
            samples,
            residual,
            (dims(size)?, shown),
            max,
        ))
    }

    /// The row-major source less `tx` at the front of `out`; samples past the
    /// frame storage repeat its edge.
    pub(crate) fn block_residual(&mut self, tx: &TransformBlock, out: &mut Vec<i32>) -> Result<()> {
        let ((source, source_stride), size, _) = shown(self.source.as_deref(), tx)?;
        let (samples, stride) = extended(&self.workspace, &mut self.clip, tx, size)?;
        let out = front(out, size.0 * size.1);
        kernels().residual(
            Some(self.backend),
            (source, source_stride),
            (samples, stride),
            dims(size)?,
            out,
        );
        Ok(())
    }

    /// Bit depth of this frame.
    pub(crate) fn bit_depth(&self) -> BitDepth {
        self.workspace.info().bit_depth()
    }

    /// The SATD of `tx`; samples past the frame storage repeat its edge.
    pub(crate) fn block_satd(&mut self, tx: &TransformBlock) -> Result<u64> {
        let ((source, source_stride), size, _) = shown(self.source.as_deref(), tx)?;
        let (samples, stride) = extended(&self.workspace, &mut self.clip, tx, size)?;
        Ok(satd_with(
            Some(self.backend),
            (source, source_stride),
            (samples, stride),
            dims(size)?,
        ))
    }

    /// The top-left reconstructed/predicted sample of `tx`.
    pub(crate) fn first_sample(&self, tx: &TransformBlock) -> Result<i32> {
        let plane = self
            .workspace
            .plane(plane_id(tx.plane)?)
            .map_err(rule("first sample"))?;
        let stride = plane.stride_samples();
        let sample = plane
            .samples()
            .get(tx.y * stride + tx.x)
            .ok_or(OUTSIDE)?
            .to_u16();
        Ok(i32::from(sample))
    }

    /// SATD of `tx`'s prediction attenuated around `dc` by `512 - q8.min(255)`
    /// in a local scratch buffer without modifying frame workspace samples.
    pub(crate) fn attenuated_cfl_satd(
        &mut self,
        tx: &TransformBlock,
        dc: i32,
        q8: u32,
    ) -> Result<u64> {
        let ((source, source_stride), size, _) = shown(self.source.as_deref(), tx)?;
        let (samples, stride) = extended(&self.workspace, &mut self.clip, tx, size)?;
        let scale_q9 = 512i32 - i32::from(q8.min(255) as u8);
        let max_sample = i32::from(self.workspace.info().bit_depth().max_sample());
        let (w, h) = size;
        let out = front(&mut self.trial, w * h);
        for (y, row) in samples.chunks(stride).take(h).enumerate() {
            for (x, &s) in row[..w].iter().enumerate() {
                let pred = i32::from(s.to_u16());
                let att = (dc + (((pred - dc) * scale_q9 + 256) >> 9)).clamp(0, max_sample) as u16;
                out[y * w + x] = T::try_from_u16(att).unwrap_or_default();
            }
        }
        Ok(satd_with(
            Some(self.backend),
            (source, source_stride),
            (&self.trial[..w * h], w),
            dims(size)?,
        ))
    }

    /// Computes explicit CfL SATDs for `alpha in -8..=8` over `tx_u` and `tx_v`
    /// in a single Hadamard pass over `luma_diff = L_q3 - average_q3`.
    #[inline(never)]
    pub(crate) fn cfl_alpha_satds_for(
        &mut self,
        tx_u: &TransformBlock,
        tx_v: &TransformBlock,
        (dc_u, dc_v): (i32, i32),
        (cfl_ds_filter_index, sb_mib): (u8, usize),
        (has_above, has_left): (bool, bool),
    ) -> Result<([u64; 17], [u64; 17])> {
        let info = self.workspace.info();
        let (pf, bits) = (info.pixel_format(), info.bit_depth().bits());
        let max_sample = i32::from(info.bit_depth().max_sample());
        let (sub_x, sub_y) = (
            usize::from(pf.subsampling_x()),
            usize::from(pf.subsampling_y()),
        );
        let (w, h) = extent(tx_u)?;
        let (x, y) = (tx_u.x, tx_u.y);
        let filter = match cfl_ds_filter_index {
            0 | 3 => 0usize,
            1 => 1,
            _ => 2,
        };
        let luma_plane = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("CfL luma plane"))?;
        let (lw, lh) = (
            luma_plane.storage_size().width(),
            luma_plane.storage_size().height(),
        );
        let (luma, luma_stride) = (luma_plane.samples(), luma_plane.stride_samples());
        let sb_start = ((y << sub_y) / 4)
            .checked_div(sb_mib)
            .map_or(0, |r| r * sb_mib * 4);
        let min_y = sb_start.saturating_sub(1) as isize;
        let max_y = lh.saturating_sub(1);
        let max_x = lw.saturating_sub(1);
        let clamped_luma =
            |coord: usize, sub: usize, max: usize| (coord.min(max >> sub) << sub) as isize;
        let luma_q3 =
            |cx: usize, cy: usize, clamp_x: bool, clamp_y: bool, min_ref_y: isize| -> i32 {
                let lx = clamped_luma(cx, sub_x, max_x);
                let ly = clamped_luma(cy, sub_y, max_y);
                if sub_x == 0 && sub_y == 0 {
                    let ry = ly.max(min_ref_y).clamp(0, max_y as isize) as usize;
                    let rx = lx.clamp(0, max_x as isize) as usize;
                    return i32::from(luma[ry * luma_stride + rx].to_u16()) << 3;
                }
                let eff_dx = |dx: isize| if clamp_x { dx.max(0) } else { dx };
                let eff_dy = |dy: isize| if clamp_y { dy.max(0) } else { dy };
                if sub_y == 0 {
                    let ry = ly.max(min_ref_y).clamp(0, max_y as isize) as usize;
                    let mut sum = 0i32;
                    for (dx, w) in [-1isize, 0, 1]
                        .into_iter()
                        .zip(super::CFL_FILTERS_422[filter])
                    {
                        let rx = (lx + eff_dx(dx)).clamp(0, max_x as isize) as usize;
                        sum += w * i32::from(luma[ry * luma_stride + rx].to_u16());
                    }
                    return sum;
                }
                let mut sum = 0i32;
                for (dy, row_w) in [-1isize, 0, 1]
                    .into_iter()
                    .zip(super::CFL_FILTERS_420[filter])
                {
                    let ry = (ly + eff_dy(dy)).max(min_ref_y).clamp(0, max_y as isize) as usize;
                    for (dx, w) in [-1isize, 0, 1].into_iter().zip(row_w) {
                        let rx = (lx + eff_dx(dx)).clamp(0, max_x as isize) as usize;
                        sum += w * i32::from(luma[ry * luma_stride + rx].to_u16());
                    }
                }
                sum
            };
        let dc_step = |len: usize| if len > 32 { 2 } else { 1 };
        let (mut sum, mut count) = (0u32, 0u32);
        if has_above && y > 0 {
            for c in (0..w).step_by(dc_step(w)) {
                sum += luma_q3(x + c, y - 1, c == 0, false, min_y) as u32;
                count += 1;
            }
        }
        if has_left && x > 0 {
            for r in (0..h).step_by(dc_step(h)) {
                sum += luma_q3(x - 1, y + r, false, r == 0, 0) as u32;
                count += 1;
            }
        }
        let average_q3 = if count == 0 {
            i32::from(8u16 << (bits - 1))
        } else {
            let avg = splot_recon::math::approx_divide(sum, count)
                .map_err(rule("CfL average"))?
                .min((8u16 << bits).saturating_sub(1));
            i32::from(avg)
        };
        let mut luma_diff = [0i16; 64 * 64];
        let diff = luma_diff
            .get_mut(..w * h)
            .ok_or(EncoderSyntaxError::Unsupported("CfL block size"))?;
        for r in 0..h {
            let cy = y + r;
            let clamp_y = r == 0 || (clamped_luma(cy, sub_y, max_y) as usize).is_multiple_of(64);
            for c in 0..w {
                let cx = x + c;
                let clamp_x =
                    c == 0 || (clamped_luma(cx, sub_x, max_x) as usize).is_multiple_of(64);
                diff[r * w + c] = (luma_q3(cx, cy, clamp_x, clamp_y, 0) - average_q3) as i16;
            }
        }
        let ((u_src, u_stride), _, _) = shown(self.source.as_deref(), tx_u)?;
        let ((v_src, v_stride), _, _) = shown(self.source.as_deref(), tx_v)?;
        let (mut u_ac, mut v_ac) = ([0i16; 64 * 64], [0i16; 64 * 64]);
        for r in 0..h {
            for c in 0..w {
                u_ac[r * w + c] = (i32::from(u_src[r * u_stride + c].to_u16()) - dc_u) as i16;
                v_ac[r * w + c] = (i32::from(v_src[r * v_stride + c].to_u16()) - dc_v) as i16;
            }
        }
        Ok(crate::kernels::cfl::alpha_satds(
            Some(self.backend),
            (&u_ac[..w * h], dc_u),
            (&v_ac[..w * h], dc_v),
            &luma_diff[..w * h],
            (w, h),
            max_sample,
        ))
    }

    /// Feeds the samples of `tx` that the frame stores to `state`.
    pub(crate) fn hash_block(&self, tx: &TransformBlock, state: &mut impl Hasher) -> Result<()>
    where
        T: Hash,
    {
        let (samples, stride, (w, h)) = stored(&self.workspace, tx, extent(tx)?)?;
        for row in samples.chunks(stride).take(h) {
            T::hash_slice(&row[..w], state);
        }
        Ok(())
    }

    /// Overwrites `tx` with the source, as a residual coded without loss would.
    pub(crate) fn copy_source(&mut self, tx: &TransformBlock) -> Result<()> {
        let ((samples, stride), (w, h), _) = shown(self.source.as_deref(), tx)?;
        let rect = PlaneRect::new(tx.x, tx.y, w, h).map_err(rule("source copy"))?;
        self.workspace
            .write_rect_with(self.backend, plane_id(tx.plane)?, rect, samples, stride)
            .map_err(rule("source copy"))
    }

    /// The row-major samples of `tx`; samples past the frame storage repeat
    /// its edge.
    #[cfg(test)]
    pub(crate) fn copy(&self, tx: &TransformBlock) -> Result<Vec<T>> {
        let (w, h) = extent(tx)?;
        let mut clip = Vec::new();
        let (samples, stride) = extended(&self.workspace, &mut clip, tx, (w, h))?;
        let mut out = Vec::with_capacity(w * h);
        for row in samples.chunks(stride).take(h) {
            out.extend_from_slice(&row[..w]);
        }
        Ok(out)
    }
}

/// The strided source samples of `tx`, its size, and the visible part of it.
fn shown<'a, T: ReconSample>(
    source: Option<&'a PaddedSource<T>>,
    tx: &TransformBlock,
) -> Result<(Strided<'a, T>, Size, Size)> {
    let (source, size) = (source.ok_or(NO_SOURCE)?, extent(tx)?);
    let visible = source.visible_part(tx, size).ok_or(NO_PLANE)?;
    Ok((source.at(tx), size, visible))
}

/// The first `len` entries of `buffer`, which only grows.
pub(crate) fn front<T: Clone + Default>(buffer: &mut Vec<T>, len: usize) -> &mut [T] {
    if buffer.len() < len {
        buffer.resize(len, T::default());
    }
    &mut buffer[..len]
}

/// The width and height of `tx`.
fn extent(tx: &TransformBlock) -> Result<Size> {
    let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
    Ok((1 << log2_w, 1 << log2_h))
}

fn dims((w, h): Size) -> Result<BlockDims> {
    BlockDims::new(w, h).map_err(rule("block size"))
}

/// The squared error between two strided blocks of `size` over their `w x h`
/// visible samples.
fn visible_sse<T: ReconSample>(
    backend: SimdBackend,
    (source, source_stride): Strided<'_, T>,
    (samples, stride): Strided<'_, T>,
    size: Size,
    (w, h): Size,
) -> Result<u64> {
    if (w, h) == size {
        return Ok(kernels().sse(
            Some(backend),
            (source, source_stride),
            (samples, stride),
            dims(size)?,
        ));
    }
    Ok(sse_rows(
        Some(backend),
        source
            .chunks(source_stride)
            .zip(samples.chunks(stride))
            .take(h)
            .map(|(a, b)| (&a[..w], &b[..w])),
    ))
}

/// The samples from the top left of `tx` on, their stride, and the part of
/// `w x h` the frame stores there.
fn stored<'a, T: ReconSample>(
    workspace: &'a CurrentFrameWorkspace<T>,
    tx: &TransformBlock,
    (w, h): Size,
) -> Result<(&'a [T], usize, Size)> {
    let plane = workspace
        .plane(plane_id(tx.plane)?)
        .map_err(rule("block samples"))?;
    let (size, stride) = (plane.storage_size(), plane.stride_samples());
    let samples = plane.samples().get(tx.y * stride + tx.x..);
    let part = (
        w.min(size.width().saturating_sub(tx.x)),
        h.min(size.height().saturating_sub(tx.y)),
    );
    Ok((samples.ok_or(OUTSIDE)?, stride, part))
}

/// The samples of the `size` part of `tx` and their stride.
fn inside<'a, T: ReconSample>(
    workspace: &'a CurrentFrameWorkspace<T>,
    tx: &TransformBlock,
    size: Size,
) -> Result<Strided<'a, T>> {
    let (samples, stride, part) = stored(workspace, tx, size)?;
    (part == size).then_some((samples, stride)).ok_or(OUTSIDE)
}

/// The `w x h` samples of `tx` and their stride: in the frame, or in `clip`
/// for a block that crosses the storage, with the last column and row repeated.
#[inline]
fn extended<'a, T: ReconSample>(
    workspace: &'a CurrentFrameWorkspace<T>,
    clip: &'a mut Vec<T>,
    tx: &TransformBlock,
    (w, h): Size,
) -> Result<Strided<'a, T>> {
    let (samples, stride, part) = stored(workspace, tx, (w, h))?;
    if part == (w, h) {
        return Ok((samples, stride));
    }
    repeat_edges((samples, stride), part, clip, (w, h))
}

/// The `stored_w x stored_h` samples in `clip`, repeated to `w x h`.
#[cold]
fn repeat_edges<'a, T: ReconSample>(
    (samples, stride): Strided<'_, T>,
    (stored_w, stored_h): Size,
    clip: &'a mut Vec<T>,
    (w, h): Size,
) -> Result<Strided<'a, T>> {
    if stored_w == 0 || stored_h == 0 {
        return Err(OUTSIDE);
    }
    clip.clear();
    for y in 0..h {
        let row = &samples[y.min(stored_h - 1) * stride..][..stored_w];
        clip.extend_from_slice(row);
        clip.resize((y + 1) * w, row[stored_w - 1]);
    }
    Ok((clip, w))
}

#[cfg(test)]
impl Samples {
    /// A monochrome tile that measures against the luma `plane`, `width`
    /// samples wide.
    pub(crate) fn with_luma(plane: &[u16], width: usize, bit_depth: BitDepth) -> Self {
        let height = plane.len() / width;
        let mut config = crate::Config::new(width as u32, height as u32);
        (config.chroma, config.bit_depth) = (PixelFormat::Monochrome, bit_depth);
        let planes = [plane.to_vec(), Vec::new(), Vec::new()];
        let frame = crate::SourceFrame::new(&config, 0, planes).unwrap();
        let mut samples = tests::tile((width, height), ChromaFormatIdc::Monochrome, bit_depth);
        let padded = Source::new(&frame, config.chroma, width, height);
        samples.set_source(&padded).unwrap();
        samples
    }

    pub(crate) fn source(&self) -> Source {
        by_depth!(map self, tile => Arc::clone(tile.source.as_ref().unwrap()))
    }

    /// The stored width and height of `plane` in the reconstruction.
    fn stored(&self, plane: PlaneId) -> Size {
        let size = by_depth!(self, tile => tile.workspace.plane(plane).unwrap().storage_size());
        (size.width(), size.height())
    }

    /// Writes all stored samples of `plane` in the reconstruction.
    pub(crate) fn write_plane(&mut self, plane: PlaneId, samples: &[u16]) {
        let (width, height) = self.stored(plane);
        let whole = PlaneRect::new(0, 0, width, height).unwrap();
        by_depth!(self, tile => {
            let samples = samples.iter().map(|&s| ReconSample::try_from_u16(s).unwrap());
            let samples: Vec<_> = samples.collect();
            tile.workspace
                .write_rect_with(tile.backend, plane, whole, &samples, width)
                .unwrap();
        });
    }

    /// [`TileSamples::copy`] in words.
    pub(crate) fn copy(&self, tx: &TransformBlock) -> Result<Vec<u16>> {
        by_depth!(self, tile => {
            Ok(tile.copy(tx)?.into_iter().map(ReconSample::to_u16).collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::encoder_syntax::{Ist, TxType};
    use crate::frame::{SourceFrame, sample_type};
    use crate::kernels::{EncoderKernels as _, ScalarKernels};
    use crate::test_support::Rng;
    use splot_decode::codec_shared::reference::buffer::RuntimeReferenceBuffer;
    use std::hash::DefaultHasher;

    /// The references of a tile that has none.
    fn no_references<T: ReconSample>() -> Arc<InterReferenceState<T>> {
        let slots = RuntimeReferenceBuffer::new(1).unwrap();
        let references = slots.state_from(|_, _| unreachable!("an empty slot"));
        Arc::new(references.unwrap())
    }

    /// The samples of a tile without reference frames.
    pub(super) fn tile(size: Size, chroma: ChromaFormatIdc, bit_depth: BitDepth) -> Samples {
        let backend = crate::test_simd_backend();
        by_depth!(map sample_type(bit_depth), () => {
            TileSamples::new((size, chroma, bit_depth), backend, no_references(), &Arc::default()).unwrap()
        })
    }

    /// The `w x h` samples from `(x, y)` on; `(right, bottom)` limits the
    /// coordinates, so samples past it repeat its edge.
    fn block(
        (samples, stride): (&[u16], usize),
        (x, y, w, h): (usize, usize, usize, usize),
        (right, bottom): (usize, usize),
    ) -> Vec<u16> {
        (y..y + h)
            .flat_map(|y| (x..x + w).map(move |x| (x, y)))
            .map(|(x, y)| samples[y.min(bottom - 1) * stride + x.min(right - 1)])
            .collect()
    }

    /// Samples of `bit_depth` in rows of `width`: 8 random rows after 8 rows
    /// of only the least and the greatest sample.
    fn noise(rng: &mut Rng, bit_depth: BitDepth, (width, height): Size) -> Vec<u16> {
        let max = u64::from(bit_depth.max_sample());
        let samples = (0..width * height).map(|i| match i / width / 8 % 2 {
            0 => rng.below(2) * max,
            _ => rng.below(max + 1),
        });
        samples.map(|sample| sample as u16).collect()
    }

    #[cfg(debug_assertions)]
    #[test]
    fn shared_chroma_cell_compares_only_the_predicted_samples() {
        let mut samples = tile((8, 8), ChromaFormatIdc::Yuv420, BitDepth::Eight);
        let mut state = TileBlockDecodedState::default();
        state.reset(3, 1, 1, 16, 2, 2).unwrap();
        state.set_block(0, 0, 0, 2, 1);
        state.set_block(1, 0, 0, 1, 1);
        let mut coded = |u: &[u16]| {
            samples.write_plane(PlaneId::U, u);
            samples.save_coded((0, 0, 8, 8), &state, [0, 0]).unwrap()
        };
        let empty = coded(&[0; 16]);
        for at in 0..16 {
            let mut u = [0; 16];
            u[at] = 1;
            assert_eq!(coded(&u) != empty, at < 8, "U sample {at}");
        }
    }

    /// A source of another sample type than the references is an error.
    #[test]
    fn a_source_of_another_type_is_refused() {
        let depths = [BitDepth::Eight, BitDepth::Ten];
        for (tile_depth, depth) in depths.into_iter().flat_map(|d| depths.map(|e| (d, e))) {
            let mut tile = tile((64, 64), ChromaFormatIdc::Monochrome, tile_depth);
            let source = Samples::with_luma(&[1; 64 * 64], 64, depth).source();
            assert_eq!(tile.set_source(&source).is_ok(), tile_depth == depth);
        }
    }

    /// Every block operation equals the scalar computation on a copied and
    /// edge-extended block, for each transform size at each place in a frame
    /// whose edge crosses 8x8 blocks.
    #[test]
    fn block_operations_match_extended_copies() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            check_block_operations(bit_depth);
        }
    }

    fn check_block_operations(bit_depth: BitDepth) {
        let mut rng = Rng::new(7);
        let max = i32::from(bit_depth.max_sample());
        for (chroma, idc, (width, height)) in [
            (PixelFormat::Yuv420, ChromaFormatIdc::Yuv420, (76, 70)),
            (PixelFormat::Yuv420, ChromaFormatIdc::Yuv420, (37, 27)),
            (PixelFormat::Yuv422, ChromaFormatIdc::Yuv422, (35, 22)),
            (PixelFormat::Yuv444, ChromaFormatIdc::Yuv444, (33, 18)),
            (
                PixelFormat::Monochrome,
                ChromaFormatIdc::Monochrome,
                (21, 38),
            ),
        ] {
            let mut config = Config::new(width, height);
            (config.chroma, config.bit_depth) = (chroma, bit_depth);
            let sizes = config.plane_sizes().unwrap();
            let planes: [Vec<u16>; 3] = core::array::from_fn(|p| {
                let size = sizes
                    .get(p)
                    .map_or((0, 0), |size| (size.width(), size.height()));
                noise(&mut rng, bit_depth, size)
            });
            let frame = SourceFrame::new(&config, 0, planes.clone()).unwrap();
            let (width, height) = (width as usize, height as usize);
            let mut tile = tile((width, height), idc, bit_depth);
            let padded = Source::new(&frame, chroma, width + 135, height + 135);
            tile.set_source(&padded).unwrap();
            for (p, visible) in sizes.iter().enumerate() {
                let plane = plane_id(p).unwrap();
                let (width, height) = tile.stored(plane);
                let frame_recon = noise(&mut rng, bit_depth, (width, height));
                tile.write_plane(plane, &frame_recon);
                let shown = (visible.width(), visible.height());
                for (tx_size, y, x) in (0..25).flat_map(|size| {
                    let rows = (0..height).step_by(4);
                    rows.flat_map(move |y| (0..width).step_by(4).map(move |x| (size, y, x)))
                }) {
                    let tx = TransformBlock {
                        tx_type: TxType::DctDct,
                        plane: p,
                        x,
                        y,
                        tx_size,
                        fills_block: true,
                        ist: Ist::OFF,
                        cctx: 0,
                    };
                    let (w, h) = extent(&tx).unwrap();
                    let size = dims((w, h)).unwrap();
                    let source = block((&planes[p], shown.0), (x, y, w, h), shown);
                    let recon = block((&frame_recon, width), (x, y, w, h), (width, height));
                    let sse = |samples: &[u16]| -> u64 {
                        (0..w * h)
                            .filter(|i| x + i % w < shown.0 && y + i / w < shown.1)
                            .map(|i| u64::from(source[i].abs_diff(samples[i])).pow(2))
                            .sum()
                    };
                    assert_eq!(tile.copy(&tx).unwrap(), recon, "{tx:?}");
                    assert_eq!(tile.block_sse(&tx).unwrap(), sse(&recon), "{tx:?}");
                    if w.min(h) >= 8 {
                        let mut quadrants = [0; 4];
                        for (i, (a, b)) in source.iter().zip(&recon).enumerate() {
                            let at = usize::from(i % w >= w / 2) + 2 * usize::from(i / w >= h / 2);
                            quadrants[at] += u64::from(a.abs_diff(*b)).pow(2);
                        }
                        assert_eq!(tile.quadrant_sse(&tx).unwrap(), quadrants, "{tx:?}");
                        let mut units = Vec::new();
                        tile.unit_satds(&tx, |at, satd| units.push((at, satd)))
                            .unwrap();
                        let expected = (0..w * h / 64).map(|i| {
                            let (dx, dy) = (i % (w / 8) * 8, i / (w / 8) * 8);
                            let [a, b] = [&source, &recon].map(|block| &block[dy * w + dx..]);
                            let satd = ScalarKernels.satd(a, w, b, w, BlockDims::SQUARE_8);
                            ((x + dx, y + dy), satd)
                        });
                        assert!(units.into_iter().eq(expected), "{tx:?}");
                    }
                    if p == 0 && x + w <= width && y + h <= height {
                        let satd = tile.block_satd(&tx).unwrap();
                        assert_eq!(tile.luma_satd((x, y, w, h)).unwrap(), satd, "{tx:?}");
                    }
                    assert_eq!(
                        tile.block_satd(&tx).unwrap(),
                        ScalarKernels.satd(&source, w, &recon, w, size),
                        "{tx:?}"
                    );
                    let change: Vec<i32> =
                        (0..w * h).map(|_| rng.below(1400) as i32 - 700).collect();
                    let trial: Vec<u16> = (recon.iter().zip(&change))
                        .map(|(&sample, change)| (i32::from(sample) + change).clamp(0, max) as u16)
                        .collect();
                    assert_eq!(
                        tile.residual_sse(&tx, &change).unwrap(),
                        sse(&trial),
                        "{tx:?}"
                    );
                    let mut residual = Vec::new();
                    tile.block_residual(&tx, &mut residual).unwrap();
                    let less = source.iter().zip(&recon);
                    let less: Vec<i32> = less.map(|(&a, &b)| i32::from(a) - i32::from(b)).collect();
                    assert_eq!(residual, less, "{tx:?}");
                    let hash = |tile: &Samples| {
                        let mut state = DefaultHasher::new();
                        tile.hash_block(&tx, &mut state).unwrap();
                        state.finish()
                    };
                    let before = hash(&tile);
                    tile.copy_source(&tx).unwrap();
                    assert_eq!(tile.copy(&tx).unwrap(), source, "{tx:?}");
                    assert_ne!(hash(&tile), before, "{tx:?}");
                    tile.write_plane(plane, &frame_recon);
                    assert_eq!(hash(&tile), before, "{tx:?}");
                }
            }
        }
    }
}
