// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples of a filter search behind one owner.
//!
//! The search decides parameters. It names a frame by the [`Stage`] of the
//! filter chain that left it, and gets squared errors and statistics back.

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_decode::codec_shared::CodecSample;
use splot_decode::codec_shared::filters::deblock::{DeblockFactsCache, DeblockPassScratch};
use splot_decode::codec_shared::pipeline::deblock_quant_deltas;
use splot_parallel::WorkerPool;
use splot_recon::{
    CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, Plane, PlaneId, PlaneRect, PlaneSlice,
    ReconSample,
};

use super::coding;
use super::weights::{UNIT_WEIGHT_Q8, VisualWeights};
use crate::encoder_syntax::{
    CcsoGrid, FilterRecorder, GdfFlags, GdfGrid, LrSampleMask, LrSourceBlock, LrUnit, LrUnitType,
    PcWienerClassMap, ReconFrame, RestorationSources, TileRecon, apply_loop_filters,
    apply_loop_restoration, frame_workspace, merge_tiles_with, recycle,
};
use crate::error::{Error, Result};
use crate::frame::{ByDepth, MixedDepths, by_depth, depth_methods};
use crate::kernels::ccso::{BO_BANDS, CcsoStats};
use crate::kernels::sse_rows;
use crate::kernels::wiener::{LumaAccumulator, WienerStats};
use crate::padded_source::{PaddedSource, Source};

mod ccso;
mod cdef;
mod gdf;
mod wiener;

pub(super) use cdef::CdefMeasure;
use gdf::GdfErrors;

/// Paired edge and wide band-only CCSO statistics for one row of CCSO units.
pub(super) type UnitRow = (Vec<CcsoStats>, Vec<CcsoStats<BO_BANDS>>);

/// A plane and the `(left, top, width, height)` to measure in it.
pub(super) type Region = (usize, (usize, usize, usize, usize));
/// The `cdef_idx`, `ccso_blk` and `use_gdf` that [`apply_loop_filters`] takes.
pub(super) type Choices<'a> = (&'a [Option<usize>], &'a [Vec<u8>], Option<GdfFlags<'a>>);

const PLANE_IDS: [PlaneId; 3] = [PlaneId::Y, PlaneId::U, PlaneId::V];
const WHOLE: (usize, usize, usize, usize) = (0, 0, usize::MAX, usize::MAX);
/// Each plane as one region.
pub(super) const PLANES: [Region; 3] = [(0, WHOLE), (1, WHOLE), (2, WHOLE)];
/// Single-plane sample buffer for isolated deblocking trials.
pub(super) type SinglePlaneScratch = ByDepth<Vec<u8>, Vec<u16>>;

/// Reusable per-worker scratch for isolated deblocking trials.
pub(super) struct DeblockTrialScratch {
    pass: DeblockPassScratch,
    plane_buf: SinglePlaneScratch,
    live: Vec<bool>,
}

/// The rectangles of a plane that a restored frame takes from `frame`.
pub(super) struct RestoredPart<'a> {
    pub(super) frame: &'a ReconFrame,
    pub(super) plane: usize,
    pub(super) rects: Vec<PlaneRect>,
}

/// The steps of the filter chain (§ 7.2) that leave a frame.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Stage {
    /// Tile coding.
    Recon,
    /// Deblocking.
    Deblocked,
    /// CDEF and CCSO.
    Filtered,
    /// Loop restoration, and GDF where a header enables it.
    Restored,
}

/// The source, the reconstruction, and the filtered frames that a search keeps.
pub(super) struct Frames<'a, T: ReconSample> {
    backend: Option<splot_core::simd::SimdBackend>,
    seq: &'a SequenceHeader,
    recorder: &'a FilterRecorder,
    source: [Option<PlaneSlice<'a, T>>; 3],
    workers: Option<&'a WorkerPool>,
    recon: DecodedFrame<T>,
    /// The kept frame of each stage after [`Stage::Recon`].
    kept: [Option<DecodedFrame<T>>; 3],
    /// Cached baseline visible SSE of [`Stage::Recon`] per plane.
    recon_sse: [std::sync::OnceLock<u64>; 3],
    /// Optional XPSNR spatial visual-sensitivity weights (`None` under PSNR).
    weights: Option<VisualWeights>,
}

/// The [`Frames`] of a frame in the sample type of the video.
pub(super) type FilterFrames<'a> = ByDepth<Frames<'a, u8>, Frames<'a, u16>>;

impl<'a> FilterFrames<'a> {
    pub(super) fn backend(&self) -> Option<splot_core::simd::SimdBackend> {
        match self {
            Self::Eight(frames) => frames.backend,
            Self::Ten(frames) => frames.backend,
        }
    }

    /// The frames before any filter: the `tiles` of the frame `core`, coded
    /// with `seq` and with the transforms of `recorder`, become one
    /// reconstruction.
    ///
    /// # Errors
    /// Returns [`Error::ReconSizeMismatch`] unless `source` has the planes and
    /// sizes of the reconstruction, and an error when it has another sample
    /// type.
    pub(super) fn new(
        seq: &'a SequenceHeader,
        recorder: &'a FilterRecorder,
        source: &'a Source,
        workers: Option<&'a WorkerPool>,
        (core, tiles): (&FrameHeaderCore, Vec<TileRecon>),
    ) -> Result<Self> {
        Ok(match source {
            Source::Eight(source) => {
                let tiles = tiles.into_iter().map(TileRecon::eight);
                Self::Eight(Frames::new(
                    (seq, recorder, workers),
                    source,
                    (core, tiles.collect()),
                )?)
            }
            Source::Ten(source) => {
                let tiles = tiles.into_iter().map(TileRecon::ten);
                Self::Ten(Frames::new(
                    (seq, recorder, workers),
                    source,
                    (core, tiles.collect()),
                )?)
            }
        })
    }

    /// Keeps `frame` as the one `stage` left.
    ///
    /// # Errors
    /// Returns an error when `frame` has another sample type.
    pub(super) fn keep(&mut self, stage: Stage, frame: ReconFrame) -> Result<()> {
        let pair = self.as_mut().zip(frame);
        by_depth!(pair.map_err(coding("filtered frame"))?, (frames, frame) => {
            frames.keep(stage, frame);
        });
        Ok(())
    }

    /// Takes the kept frame of `stage`, leaving `None` in its slot.
    pub(super) fn take(&mut self, stage: Stage) -> Option<ReconFrame> {
        match by_depth!(map self, frames => frames.take(stage)) {
            ByDepth::Eight(Some(frame)) => Some(ReconFrame::Eight(frame)),
            ByDepth::Ten(Some(frame)) => Some(ReconFrame::Ten(frame)),
            _ => None,
        }
    }

    /// Keeps the frame CDEF and CCSO left, with the samples of `parts` from their
    /// frames, as the one loop restoration left.
    ///
    /// # Errors
    /// Returns an error when a frame has another sample type or size.
    pub(super) fn assemble(&mut self, parts: &[RestoredPart<'_>]) -> Result<()> {
        match self {
            Self::Eight(frames) => frames.assemble(parts, |frame| frame.as_ref().eight()),
            Self::Ten(frames) => frames.assemble(parts, |frame| frame.as_ref().ten()),
        }
    }

    /// The frame `stage` left, without the others.
    pub(super) fn into_frame(self, stage: Stage) -> ReconFrame {
        by_depth!(map self, frames => frames.into_frame(stage))
    }

    /// Runs the filters of the frame `core` on the frame `from` left. Returns
    /// the squared error of the result as [`Frames::sse`], and the result if
    /// `keep`.
    #[inline(never)]
    pub(super) fn trial(
        &self,
        from: Stage,
        core: &FrameHeaderCore,
        choices: Choices<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
        measure: (&[Region], bool),
        weighted: bool,
    ) -> Result<(Vec<u64>, Option<ReconFrame>)> {
        Ok(match self {
            Self::Eight(frames) => {
                let (sse, frame) = frames.trial(from, core, choices, lr_on, measure, weighted)?;
                (sse, frame.map(ReconFrame::Eight))
            }
            Self::Ten(frames) => {
                let (sse, frame) = frames.trial(from, core, choices, lr_on, measure, weighted)?;
                (sse, frame.map(ReconFrame::Ten))
            }
        })
    }

    /// Reusable scratch for isolated deblocking trials matching the video's sample depth.
    pub(super) fn new_deblock_scratch(&self) -> DeblockTrialScratch {
        DeblockTrialScratch {
            pass: DeblockPassScratch::default(),
            plane_buf: match self {
                Self::Eight(_) => ByDepth::Eight(Vec::new()),
                Self::Ten(_) => ByDepth::Ten(Vec::new()),
            },
            live: Vec::new(),
        }
    }

    /// Runs a single-plane deblocking job (`(plane, pass0_delta, pass1_delta)`),
    /// returning `(pass0_sse, final_sse)` and running pass 1 in-place when
    /// `cached_pass0` is `None`.
    pub(super) fn deblock_plane_job(
        &self,
        core: &FrameHeaderCore,
        facts: &DeblockFactsCache,
        scratch: &mut DeblockTrialScratch,
        job: (usize, Option<i32>, Option<i32>),
        cached_pass0: Option<&SinglePlaneScratch>,
        need_v_sse: bool,
    ) -> Result<(u64, u64)> {
        let input = match cached_pass0 {
            Some(ByDepth::Eight(v)) => ByDepth::Eight(Some(v.as_slice())),
            Some(ByDepth::Ten(v)) => ByDepth::Ten(Some(v.as_slice())),
            None => match self {
                Self::Eight(_) => ByDepth::Eight(None),
                Self::Ten(_) => ByDepth::Ten(None),
            },
        };
        let triple = self
            .as_ref()
            .zip(scratch.plane_buf.as_mut())
            .and_then(|pair| pair.zip(input))
            .map_err(coding("deblock plane buffer"))?;
        by_depth!(triple, ((f, buf), input) => {
            f.deblock_plane_job(
                core,
                facts,
                (&mut scratch.pass, buf, &mut scratch.live),
                job,
                input,
                need_v_sse,
            )
        })
    }

    /// Runs pass 0 (vertical) on `plane`, returning optional visible SSE and
    /// the filtered plane buffer for reuse across horizontal-pass trials.
    pub(super) fn cache_deblock_pass0(
        &self,
        core: &FrameHeaderCore,
        facts: &DeblockFactsCache,
        plane: usize,
        df_delta_q: i32,
        measure_sse: bool,
    ) -> Result<(u64, Option<SinglePlaneScratch>)> {
        let mut scratch = self.new_deblock_scratch();
        let pair = self
            .as_ref()
            .zip(scratch.plane_buf.as_mut())
            .map_err(coding("deblock plane buffer"))?;
        let (sse, ok) = by_depth!(pair, (f, buf) => {
            f.cache_deblock_pass0(
                core,
                facts,
                (&mut scratch.pass, buf, &mut scratch.live),
                plane,
                df_delta_q,
                measure_sse,
            )?
        });
        Ok((sse, ok.then_some(scratch.plane_buf)))
    }

    /// Precomputes immutable § 7.17 deblocking facts for this frame.
    pub(super) fn prepare_deblock(
        &self,
        core: &FrameHeaderCore,
        allow_df_sub_pu: bool,
    ) -> Result<DeblockFactsCache> {
        by_depth!(self, frames => frames.prepare_deblock(core, allow_df_sub_pu))
    }

    pub(crate) fn add_luma_unit_masked(
        &self,
        blocks: &[LrSourceBlock],
        mask: Option<&LrSampleMask>,
        class: &dyn Fn(usize, usize) -> Option<u8>,
        accumulators: &mut [LumaAccumulator],
    ) -> Result<()> {
        by_depth!(self, frames => frames.add_luma_unit_masked(blocks, mask, class, accumulators))
    }

    pub(crate) fn chroma_unit_stats_masked(
        &self,
        blocks: &[LrSourceBlock],
        mask: Option<&LrSampleMask>,
        planes: [bool; 2],
    ) -> Result<[WienerStats; 2]> {
        by_depth!(self, frames => frames.chroma_unit_stats_masked(blocks, mask, planes))
    }

    depth_methods! {
        pub(super) fn info(&self) -> DecodedFrameInfo;
        pub(super) fn has(&self, stage: Stage) -> bool;
        pub(super) fn drop_after(&mut self, stage: Stage);
        pub(super) fn enable_xpsnr_weights(&mut self);
        pub(super) fn has_weights(&self) -> bool;
        pub(super) fn rect_weight_q8(&self, rect: (usize, usize, usize, usize)) -> u32;
        pub(super) fn sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64>;
        pub(super) fn recon_sse(&self) -> [u64; 3];
        pub(super) fn weighted_sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64>;
        pub(super) fn advance(
            &mut self,
            steps: (Stage, Stage),
            core: &FrameHeaderCore,
            choices: Choices<'_>,
            lr_on: &[(LrUnit, LrUnitType)]
        ) -> Result<()>;

        pub(crate) fn ccso_stats(
            &self,
            core: &FrameHeaderCore,
            row: (CcsoGrid, usize),
            planes: (usize, bool),
            ladder: &[(u8, u8, u8)]
        ) -> Result<UnitRow>;
        pub(crate) fn gdf_sums(
            &self,
            core: &FrameHeaderCore,
            grid: Option<GdfGrid>,
            flags: GdfFlags<'_>
        ) -> Result<(Vec<[u64; 5]>, GdfErrors)>;
        pub(crate) fn add_gdf(
            &mut self,
            core: &FrameHeaderCore,
            units: (Option<GdfGrid>, &[u8]),
            errors: &GdfErrors,
            scale_idx: u8
        ) -> Result<()>;

        pub(crate) fn pc_wiener_classes(&self, core: &FrameHeaderCore)
            -> Result<PcWienerClassMap>;
    }
}

impl<'a, T: ReconSample> Frames<'a, T> {
    /// [`FilterFrames::new`] for `tiles`, which are `None` where a tile has
    /// another sample type.
    fn new(
        (seq, recorder, workers): (
            &'a SequenceHeader,
            &'a FilterRecorder,
            Option<&'a WorkerPool>,
        ),
        source: &'a PaddedSource<T>,
        (core, tiles): (&FrameHeaderCore, Option<Vec<CurrentFrameWorkspace<T>>>),
    ) -> Result<Self> {
        let tiles = tiles.ok_or(MixedDepths).map_err(coding("tile merge"))?;
        let recon =
            merge_tiles_with(recorder.backend, core, tiles).map_err(coding("tile merge"))?;
        let source = source.views();
        let shown = PLANE_IDS.map(|id| recon.plane(id).map(Plane::visible_size));
        if source.map(|plane| plane.map(|plane| plane.visible_size())) != shown {
            return Err(Error::ReconSizeMismatch);
        }
        Ok(Self {
            backend: recorder.backend,
            seq,
            recorder,
            source,
            workers,
            recon,
            kept: [None, None, None],
            recon_sse: [const { std::sync::OnceLock::new() }; 3],
            weights: None,
        })
    }
}

impl<T: CodecSample> Frames<'_, T> {
    /// The frame `stage` left: the last kept one up to `stage`, since a stage
    /// without one changed nothing.
    fn frame(&self, stage: Stage) -> &DecodedFrame<T> {
        let kept = self.kept[..stage as usize].iter().flatten().next_back();
        kept.unwrap_or(&self.recon)
    }

    fn info(&self) -> DecodedFrameInfo {
        self.recon.info()
    }

    /// Whether `stage` has a frame of its own.
    fn has(&self, stage: Stage) -> bool {
        stage == Stage::Recon || self.kept[stage as usize - 1].is_some()
    }

    /// Keeps `frame` as the one `stage` left.
    fn keep(&mut self, stage: Stage, frame: DecodedFrame<T>) {
        match stage {
            Stage::Recon => {
                self.recon = frame;
                self.recon_sse = [const { std::sync::OnceLock::new() }; 3];
            }
            _ => self.kept[stage as usize - 1] = Some(frame),
        }
    }

    fn take(&mut self, stage: Stage) -> Option<DecodedFrame<T>> {
        match stage {
            Stage::Recon => None,
            _ => self.kept[stage as usize - 1].take(),
        }
    }

    #[inline(never)]
    fn enable_xpsnr_weights(&mut self) {
        self.weights = self.source[0]
            .and_then(|luma| VisualWeights::new(self.backend, luma, self.recon.info().bit_depth()));
        self.recon_sse = [const { std::sync::OnceLock::new() }; 3];
    }

    fn has_weights(&self) -> bool {
        self.weights.is_some()
    }

    fn rect_weight_q8(&self, rect: (usize, usize, usize, usize)) -> u32 {
        self.weights
            .as_ref()
            .map_or(UNIT_WEIGHT_Q8, |w| w.rect_weight_q8(rect))
    }

    fn plane_sub(&self, plane: usize) -> (u8, u8) {
        if plane == 0 {
            (0, 0)
        } else {
            let fmt = self.recon.info().pixel_format();
            (fmt.subsampling_x(), fmt.subsampling_y())
        }
    }

    /// Drops the frames of the stages after `stage`.
    fn drop_after(&mut self, stage: Stage) {
        for frame in self.kept[stage as usize..]
            .iter_mut()
            .filter_map(Option::take)
        {
            recycle(frame, &self.recorder.pool);
        }
    }

    /// The frame `stage` left. The others give their storage back.
    fn into_frame(self, stage: Stage) -> DecodedFrame<T> {
        let mut left = self.recon;
        for (after, frame) in self.kept.into_iter().enumerate() {
            let Some(mut spare) = frame else { continue };
            if after < stage as usize {
                core::mem::swap(&mut left, &mut spare);
            }
            recycle(spare, &self.recorder.pool);
        }
        left
    }

    fn prepare_deblock(
        &self,
        core: &FrameHeaderCore,
        allow_df_sub_pu: bool,
    ) -> Result<DeblockFactsCache> {
        self.recorder
            .deblock_facts_cache(self.seq, core, allow_df_sub_pu)
            .map_err(coding("deblock facts"))
    }

    fn recon_sse(&self) -> [u64; 3] {
        core::array::from_fn(|plane| {
            let (Some(source), Some(recon_plane)) = (
                self.source.get(plane).copied().flatten(),
                PLANE_IDS.get(plane).and_then(|&id| self.recon.plane(id)),
            ) else {
                return 0;
            };
            *self.recon_sse[plane].get_or_init(|| {
                self.weights.as_ref().map_or_else(
                    || plane_sse(self.backend, source, recon_plane, WHOLE),
                    |w| {
                        w.plane_sse(
                            self.backend,
                            source,
                            recon_plane.as_plane_ref(),
                            self.plane_sub(plane),
                        )
                    },
                )
            })
        })
    }

    fn deblock_geometry(&self, facts: &DeblockFactsCache, plane: usize) -> (usize, usize, usize) {
        let pixel_format = self.recon.info().pixel_format();
        let (sub_x, sub_y) = if plane == 0 {
            (0, 0)
        } else {
            (
                usize::from(pixel_format.subsampling_x()),
                usize::from(pixel_format.subsampling_y()),
            )
        };
        let (mi_rows, mi_cols) = facts.mi_size();
        let (storage_w, storage_h) = ((mi_cols * 4) >> sub_x, (mi_rows * 4) >> sub_y);
        (storage_w, storage_h, storage_w.max(16))
    }

    fn stage_deblock_plane(
        recon_plane: &Plane<T>,
        input: Option<&[T]>,
        (storage_w, storage_h, stride): (usize, usize, usize),
        plane_buf: &mut Vec<T>,
    ) -> Result<()> {
        let len = stride * storage_h;
        plane_buf.resize(len, T::default());
        if let Some(cached) = input {
            if cached.len() != len {
                return Err(Error::Unsupported {
                    what: "deblock cached vertical plane size mismatch",
                });
            }
            plane_buf.copy_from_slice(cached); // splot-copy-ok: stage single-plane deblock trial buffer
        } else {
            let recon_stride = recon_plane.stride_samples();
            let recon_size = recon_plane.storage_size();
            let copy_w = storage_w.min(recon_size.width());
            let copy_h = storage_h.min(recon_size.height());
            if copy_w < storage_w || copy_h < storage_h {
                plane_buf.fill(T::default());
            }
            let recon_samples = recon_plane.samples();
            for y in 0..copy_h {
                let src_row = &recon_samples[y * recon_stride..y * recon_stride + copy_w];
                let dst_row = &mut plane_buf[y * stride..y * stride + copy_w];
                dst_row.copy_from_slice(src_row); // splot-copy-ok: stage single-plane deblock trial buffer
            }
        }
        Ok(())
    }

    fn deblock_full_buf_sse(
        &self,
        source: PlaneSlice<'_, T>,
        plane_buf: &[T],
        stride: usize,
        plane: usize,
    ) -> Result<u64> {
        let (vis_w, vis_h) = (source.width(), source.height());
        if let Some(weights) = &self.weights {
            let coded =
                PlaneSlice::from_strided(plane_buf, stride, vis_w, vis_h).map_err(|_| {
                    Error::Unsupported {
                        what: "deblock plane slice bounds",
                    }
                })?;
            return Ok(weights.plane_sse(self.backend, source, coded, self.plane_sub(plane)));
        }
        Ok(sse_rows(
            self.backend,
            (0..vis_h).map(|y| {
                let coded = &plane_buf[y * stride..y * stride + vis_w];
                let original = source.row(y).get(..vis_w).unwrap_or(&[]);
                (coded, original)
            }),
        ))
    }

    fn deblock_single_pass_sse(
        &self,
        (source, recon_plane): (PlaneSlice<'_, T>, &Plane<T>),
        (plane_buf, stride): (&[T], usize),
        (plane, pass): (usize, usize),
        live: &[bool],
    ) -> Result<u64> {
        let base_sse = *self.recon_sse[plane].get_or_init(|| {
            self.weights.as_ref().map_or_else(
                || plane_sse(self.backend, source, recon_plane, WHOLE),
                |w| {
                    w.plane_sse(
                        self.backend,
                        source,
                        recon_plane.as_plane_ref(),
                        self.plane_sub(plane),
                    )
                },
            )
        });
        let (vis_w, vis_h) = (source.width(), source.height());
        match (live.iter().position(|&b| b), live.iter().rposition(|&b| b)) {
            (None, _) | (_, None) => Ok(base_sse),
            (Some(first), Some(last)) => {
                if self.weights.is_some() {
                    return self.deblock_full_buf_sse(source, plane_buf, stride, plane);
                }
                let (x0, x1, y0, y1) = if pass == 0 {
                    (
                        (first * 4).saturating_sub(8).min(vis_w),
                        (last * 4 + 8).min(vis_w),
                        0,
                        vis_h,
                    )
                } else {
                    (
                        0,
                        vis_w,
                        ((1 + first) * 4).saturating_sub(8).min(vis_h),
                        ((1 + last) * 4 + 8).min(vis_h),
                    )
                };
                if (x1 - x0) * (y1 - y0) * 2 < vis_w * vis_h {
                    let band_new = sse_rows(
                        self.backend,
                        (y0..y1).map(|y| {
                            let coded = &plane_buf[y * stride + x0..y * stride + x1];
                            let original = source.row(y).get(x0..x1).unwrap_or(&[]);
                            (coded, original)
                        }),
                    );
                    let band_old = plane_sse(
                        self.backend,
                        source,
                        recon_plane,
                        (x0, y0, x1 - x0, y1 - y0),
                    );
                    Ok(base_sse.saturating_sub(band_old) + band_new)
                } else {
                    self.deblock_full_buf_sse(source, plane_buf, stride, plane)
                }
            }
        }
    }

    fn run_deblock_pass(
        &self,
        core: &FrameHeaderCore,
        facts: &DeblockFactsCache,
        (scratch, plane_buf, live): (&mut DeblockPassScratch, &mut [T], &mut Vec<bool>),
        (plane, pass, df_delta_q): (usize, usize, i32),
        (storage_w, storage_h, stride): (usize, usize, usize),
    ) -> Result<()> {
        let backend = self.backend.ok_or(Error::Unsupported {
            what: "SIMD backend",
        })?;
        let info = self.recon.info();
        let quant_delta = deblock_quant_deltas(self.seq, core).ac_delta(plane);
        T::deblock_plane_pass(
            backend,
            facts,
            scratch,
            (
                plane,
                pass,
                df_delta_q,
                quant_delta,
                info.bit_depth(),
                info.pixel_format(),
            ),
            (plane_buf, stride, storage_w, storage_h),
            live,
        )
        .map_err(coding("deblock plane pass"))
    }

    fn deblock_plane_job(
        &self,
        core: &FrameHeaderCore,
        facts: &DeblockFactsCache,
        (scratch, plane_buf, live): (&mut DeblockPassScratch, &mut Vec<T>, &mut Vec<bool>),
        (plane, pass0, pass1): (usize, Option<i32>, Option<i32>),
        cached_pass0: Option<&[T]>,
        need_v_sse: bool,
    ) -> Result<(u64, u64)> {
        let (Some(source), Some(recon_plane)) = (
            self.source.get(plane).copied().flatten(),
            PLANE_IDS.get(plane).and_then(|&id| self.recon.plane(id)),
        ) else {
            return Ok((0, 0));
        };
        let geom @ (_, _, stride) = self.deblock_geometry(facts, plane);
        match (pass0, pass1) {
            (Some(dv), Some(dh)) => {
                if let Some(cached) = cached_pass0 {
                    Self::stage_deblock_plane(recon_plane, Some(cached), geom, plane_buf)?;
                    self.run_deblock_pass(
                        core,
                        facts,
                        (scratch, plane_buf, live),
                        (plane, 1, dh),
                        geom,
                    )?;
                    Ok((
                        0,
                        self.deblock_full_buf_sse(source, plane_buf, stride, plane)?,
                    ))
                } else {
                    Self::stage_deblock_plane(recon_plane, None, geom, plane_buf)?;
                    self.run_deblock_pass(
                        core,
                        facts,
                        (scratch, plane_buf, live),
                        (plane, 0, dv),
                        geom,
                    )?;
                    let pass0_live = live.iter().any(|&b| b);
                    let v_sse = if need_v_sse {
                        self.deblock_single_pass_sse(
                            (source, recon_plane),
                            (plane_buf, stride),
                            (plane, 0),
                            live,
                        )?
                    } else {
                        0
                    };
                    self.run_deblock_pass(
                        core,
                        facts,
                        (scratch, plane_buf, live),
                        (plane, 1, dh),
                        geom,
                    )?;
                    let pass1_live = live.iter().any(|&b| b);
                    let vh_sse = if !pass0_live {
                        self.deblock_single_pass_sse(
                            (source, recon_plane),
                            (plane_buf, stride),
                            (plane, 1),
                            live,
                        )?
                    } else if !pass1_live && need_v_sse {
                        v_sse
                    } else {
                        self.deblock_full_buf_sse(source, plane_buf, stride, plane)?
                    };
                    Ok((v_sse, vh_sse))
                }
            }
            (Some(delta), None) | (None, Some(delta)) => {
                let pass = usize::from(pass0.is_none());
                Self::stage_deblock_plane(recon_plane, None, geom, plane_buf)?;
                self.run_deblock_pass(
                    core,
                    facts,
                    (scratch, plane_buf, live),
                    (plane, pass, delta),
                    geom,
                )?;
                let sse = self.deblock_single_pass_sse(
                    (source, recon_plane),
                    (plane_buf, stride),
                    (plane, pass),
                    live,
                )?;
                Ok((if pass == 0 { sse } else { 0 }, sse))
            }
            (None, None) => Ok((0, 0)),
        }
    }

    fn cache_deblock_pass0(
        &self,
        core: &FrameHeaderCore,
        facts: &DeblockFactsCache,
        (scratch, plane_buf, live): (&mut DeblockPassScratch, &mut Vec<T>, &mut Vec<bool>),
        plane: usize,
        df_delta_q: i32,
        measure_sse: bool,
    ) -> Result<(u64, bool)> {
        let (Some(source), Some(recon_plane)) = (
            self.source.get(plane).copied().flatten(),
            PLANE_IDS.get(plane).and_then(|&id| self.recon.plane(id)),
        ) else {
            return Ok((0, false));
        };
        let geom @ (_, _, stride) = self.deblock_geometry(facts, plane);
        Self::stage_deblock_plane(recon_plane, None, geom, plane_buf)?;
        self.run_deblock_pass(
            core,
            facts,
            (scratch, plane_buf, live),
            (plane, 0, df_delta_q),
            geom,
        )?;
        let sse = if measure_sse {
            self.deblock_single_pass_sse(
                (source, recon_plane),
                (plane_buf, stride),
                (plane, 0),
                live,
            )?
        } else {
            0
        };
        Ok((sse, true))
    }

    /// The squared error of the frame `stage` left over the visible part of
    /// each region; `0` in a plane the frame does not have.
    fn sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64> {
        self.measure(self.frame(stage), regions, false)
    }

    fn weighted_sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64> {
        self.measure(self.frame(stage), regions, true)
    }

    /// Runs the filters of the frame `core` on the frame `from` left. Returns
    /// the squared error of the result as [`Self::sse`], and the result if
    /// `keep`.
    fn trial(
        &self,
        from: Stage,
        core: &FrameHeaderCore,
        choices: Choices<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
        (regions, keep): (&[Region], bool),
        weighted: bool,
    ) -> Result<(Vec<u64>, Option<DecodedFrame<T>>)> {
        let frame = self.run(from, core, choices, lr_on)?;
        let sse = self.measure(&frame, regions, weighted);
        if keep {
            return Ok((sse, Some(frame)));
        }
        recycle(frame, &self.recorder.pool);
        Ok((sse, None))
    }

    /// Runs the filters of the frame `core` on the frame `from` left, and
    /// keeps the result as the one `to` left.
    fn advance(
        &mut self,
        (from, to): (Stage, Stage),
        core: &FrameHeaderCore,
        choices: Choices<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
    ) -> Result<()> {
        let frame = self.run(from, core, choices, lr_on)?;
        self.keep(to, frame);
        Ok(())
    }

    /// [`FilterFrames::assemble`]; `typed` gives the frame of a part, or `None` if it
    /// has another sample type.
    fn assemble(
        &mut self,
        parts: &[RestoredPart<'_>],
        typed: fn(&ReconFrame) -> Option<&DecodedFrame<T>>,
    ) -> Result<()> {
        let filtered = self.frame(Stage::Filtered);
        let (backend, mut workspace) = frame_workspace(self.backend, filtered, &self.recorder.pool)
            .map_err(coding("restored frame"))?;
        for part in parts {
            let frame = typed(part.frame).ok_or(MixedDepths);
            let frame = frame.map_err(coding("restored frame"))?;
            let id = PLANE_IDS[part.plane];
            let Some(plane) = frame.plane(id) else {
                continue;
            };
            for &rect in &part.rects {
                let stride = plane.stride_samples();
                let samples = plane.samples().get(rect.y() * stride + rect.x()..);
                workspace
                    .write_rect_with(backend, id, rect, samples.unwrap_or(&[]), stride)
                    .map_err(coding("restored frame"))?;
            }
        }
        let frame = workspace
            .freeze(backend)
            .map_err(coding("restored frame"))?;
        self.keep(Stage::Restored, frame);
        Ok(())
    }

    /// The frame `from` left, filtered as `core` codes. After
    /// [`Stage::Filtered`] only loop restoration is left, which reads the rows
    /// past a stripe from the deblocked frame (§ 7.20.2).
    fn run(
        &self,
        from: Stage,
        core: &FrameHeaderCore,
        choices: Choices<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
    ) -> Result<DecodedFrame<T>> {
        let (seq, recorder, frame) = (self.seq, self.recorder, self.frame(from));
        if from == Stage::Filtered {
            let sources = RestorationSources {
                deblocked: self.frame(Stage::Deblocked),
                filtered: frame,
            };
            return apply_loop_restoration(seq, core, recorder, sources, lr_on, self.workers)
                .map_err(coding("loop restoration"));
        }
        apply_loop_filters(seq, core, recorder, frame, choices, lr_on, self.workers)
            .map_err(coding("loop filters"))
    }

    #[inline(never)]
    fn measure(&self, frame: &DecodedFrame<T>, regions: &[Region], weighted: bool) -> Vec<u64> {
        let weights = weighted.then_some(self.weights.as_ref()).flatten();
        regions
            .iter()
            .map(|&(plane, rect)| {
                let coded = frame.plane(PLANE_IDS[plane]);
                let pair = self.source[plane].zip(coded);
                pair.map_or(0, |(source, coded)| match weights {
                    Some(w) => {
                        let sub = self.plane_sub(plane);
                        w.region_sse((source.width(), source.height()), rect, sub, &|r| {
                            plane_sse(self.backend, source, coded, r)
                        })
                    }
                    None => plane_sse(self.backend, source, coded, rect),
                })
            })
            .collect()
    }
}

/// SSE of each visible plane of `frame` against `source`, which must have the
/// same planes and sizes.
pub(crate) fn frame_sse<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    source: [Option<PlaneSlice<'_, T>>; 3],
    frame: &DecodedFrame<T>,
) -> Result<[u64; 3]> {
    let mut sse = [0; 3];
    let planes = PLANE_IDS.map(|id| frame.plane(id));
    for (sse, pair) in sse.iter_mut().zip(source.into_iter().zip(planes)) {
        match pair {
            (Some(source), Some(plane)) if source.visible_size() == plane.visible_size() => {
                *sse = plane_sse(backend, source, plane, WHOLE);
            }
            (None, None) => {}
            _ => return Err(Error::ReconSizeMismatch),
        }
    }
    Ok(sse)
}

/// SSE of `plane` against `source` over the visible part of
/// `(left, top, width, height)`.
pub(super) fn plane_sse<T: ReconSample>(
    backend: Option<splot_core::simd::SimdBackend>,
    source: PlaneSlice<'_, T>,
    plane: &Plane<T>,
    (left, top, width, height): (usize, usize, usize, usize),
) -> u64 {
    let right = left.saturating_add(width).min(source.width());
    let bottom = top.saturating_add(height).min(source.height());
    let stride = plane.stride_samples();
    sse_rows(
        backend,
        (top..bottom).map(|row| {
            let coded = plane
                .samples()
                .get(row * stride + left..row * stride + right);
            let original = source.row(row).get(left..right);
            (coded.unwrap_or(&[]), original.unwrap_or(&[]))
        }),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::config::Config;
    use crate::encoder_syntax::{BruMode, frame_workspace, tile_count};
    use crate::frame::{ByDepth, SourceFrame};
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use splot_core::headers::frame::{DeblockingFilterParams, FrameType, InterControl};
    use splot_core::headers::sequence::{
        BitDepthIdc, CdefOnSkipTxfm, ChromaFormatIdc, SuperblockSize,
    };
    use splot_decode::codec_shared::filters::deblock::DeblockSubPuSize;
    use splot_decode::codec_shared::filters::wienerns_lr::FilterRecordNeeds;
    use splot_decode::codec_shared::residual::pipeline::DeblockRecorder;
    use splot_recon::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize};

    pub(super) struct CaseSpec {
        pub(super) width: usize,
        pub(super) height: usize,
        pub(super) bit_depth: BitDepthIdc,
        pub(super) chroma: ChromaFormatIdc,
        pub(super) tiled: bool,
        pub(super) across: bool,
        pub(super) bru: bool,
        pub(super) sub_pu: bool,
        pub(super) lossless: bool,
    }

    pub(super) struct BuiltCase {
        pub(super) seq: SequenceHeader,
        pub(super) core: FrameHeaderCore,
        pub(super) recorder: FilterRecorder,
        pub(super) source: SourceFrame,
        pub(super) padded: Source,
        pub(super) recon: ByDepth<DecodedFrame<u8>, DecodedFrame<u16>>,
    }

    fn build_recon_depth<T: ReconSample>(
        info: DecodedFrameInfo,
        bit_depth: BitDepth,
    ) -> DecodedFrame<T> {
        let max = usize::from(bit_depth.max_sample());
        let mut ws = CurrentFrameWorkspace::<T>::new(info, T::default()).unwrap();
        for (p, id) in PLANE_IDS.into_iter().enumerate() {
            let Ok(pl) = ws.plane(id) else { continue };
            let st = pl.storage_size();
            for y in 0..st.height() {
                for x in 0..st.width() {
                    let block_bias = if (x / 8 + y / 8) % 2 == 0 { 16 } else { -16 };
                    let edge_step = if (x / 4 + y / 4) % 2 == 0 { 9 } else { -9 };
                    let v =
                        (128 + block_bias + edge_step + ((x * 3 + y * 5 + p * 7) % 19) as isize)
                            << (bit_depth.bits() - 8);
                    ws.set_reconstructed_sample(
                        id,
                        x,
                        y,
                        T::try_from_u16(v.clamp(0, max as isize) as u16).unwrap(),
                    )
                    .unwrap();
                }
            }
        }
        ws.freeze(crate::test_simd_backend()).unwrap()
    }

    fn build_source_and_recon(
        config: &Config,
        width: usize,
        height: usize,
    ) -> (
        SourceFrame,
        Source,
        ByDepth<DecodedFrame<u8>, DecodedFrame<u16>>,
    ) {
        let bit_depth = config.bit_depth;
        let max = usize::from(bit_depth.max_sample());
        let sizes = config.plane_sizes().unwrap();
        let src_planes = core::array::from_fn(|p| {
            let Some(sz) = sizes.get(p) else {
                return Vec::new();
            };
            (0..sz.height())
                .flat_map(|y| {
                    (0..sz.width()).map(move |x| {
                        let v = ((x * 13 + y * 29 + p * 47) % 180 + 30) << (bit_depth.bits() - 8);
                        (v.min(max)) as u16
                    })
                })
                .collect()
        });
        let source = SourceFrame::new(config, 0, src_planes).unwrap();
        let storage = (width.next_multiple_of(8), height.next_multiple_of(8));
        let padded = Source::new(&source, config.chroma, storage.0, storage.1);
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bit_depth,
            config.chroma,
            PlaneSize::new(width, height).unwrap(),
            PlaneRect::new(0, 0, width, height).unwrap(),
        )
        .unwrap()
        .with_storage_luma_size(PlaneSize::new(storage.0, storage.1).unwrap())
        .unwrap();
        let recon = match bit_depth {
            BitDepth::Eight => ByDepth::Eight(build_recon_depth::<u8>(info, bit_depth)),
            BitDepth::Ten => ByDepth::Ten(build_recon_depth::<u16>(info, bit_depth)),
        };
        (source, padded, recon)
    }

    pub(super) fn build_case(spec: &CaseSpec) -> BuiltCase {
        let bit_depth = match spec.bit_depth {
            BitDepthIdc::Eight => BitDepth::Eight,
            BitDepthIdc::Ten => BitDepth::Ten,
        };
        let pixel_format = PixelFormat::from_av2_chroma_format_idc(spec.chroma.get()).unwrap();
        let mut config = Config::new(spec.width as u32, spec.height as u32);
        config.bit_depth = bit_depth;
        config.chroma = pixel_format;
        let mut seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: spec.width as u32,
            height: spec.height as u32,
            bit_depth: spec.bit_depth,
            chroma: spec.chroma,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                cdef: true,
                cdef_on_skip_txfm: CdefOnSkipTxfm::Adaptive,
                df_sub_pu: spec.sub_pu,
                bru: spec.bru,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        seq.filter.disable_loopfilters_across_tiles = spec.across;
        let tiles = FrameTiles {
            cols_log2: u8::from(spec.tiled),
            rows_log2: u8::from(spec.tiled),
            ..FrameTiles::default()
        };
        let mut core = build_key_frame_header(
            &seq,
            140,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &tiles,
        )
        .unwrap();
        if let Some(q) = core.quantization_params.as_mut() {
            q.delta_q_u_ac = 4;
            q.delta_q_v_ac = -3;
        }
        if spec.bru || spec.sub_pu {
            core.frame_is_intra = Some(false);
            core.frame_type = Some(FrameType::Inter);
            let mut inter = InterControl::default();
            inter.use_bru = Some(spec.bru);
            core.inter = Some(inter);
        }
        if spec.lossless
            && let Some(info) = core.lossless_info.as_mut()
        {
            info.has_lossless_segment = true;
            info.lossless_array[1] = true;
        }
        let mut recorder = FilterRecorder::new(&seq, &core).unwrap();
        let (mi_rows, mi_cols) = (
            spec.height.next_multiple_of(8) / 4,
            spec.width.next_multiple_of(8) / 4,
        );
        let sub = (
            u32::from(pixel_format.subsampling_x()),
            u32::from(pixel_format.subsampling_y()),
        );
        if spec.bru {
            for r in (0..mi_rows).step_by(16) {
                for c in (0..mi_cols).step_by(16) {
                    let mode = match (r / 16, c / 16) {
                        (0, 0) => BruMode::Active,
                        (0 | 1, 1) | (1, 0) => BruMode::Support,
                        _ => BruMode::Inactive,
                    };
                    recorder.record_bru_mode(r, c, mode);
                }
            }
        }
        {
            let (blocks, chroma_blocks, tx_skip) = recorder.test_records_mut();
            let step = if spec.sub_pu { 4 } else { 2 };
            for r in (0..mi_rows).step_by(step) {
                for c in (0..mi_cols).step_by(step) {
                    let bru_active = !spec.bru || (r / 16 == 0 && c / 16 == 0);
                    let qindex = if ((r / 2) + (c / 2)) % 2 == 0 {
                        120
                    } else {
                        210
                    };
                    let luma_lossless = spec.lossless && r < 4 && c < 4;
                    let chroma_lossless = spec.lossless && r < 8 && c < 4;
                    let tx_w = step.min(mi_cols - c);
                    let tx_h = step.min(mi_rows - r);
                    let luma_tx = match (tx_w, tx_h) {
                        (4, 4) => 2,
                        (2, 2) => 1,
                        _ => 0,
                    };
                    let mut dr = DeblockRecorder {
                        needs: FilterRecordNeeds::ALL,
                        blocks,
                        chroma_blocks,
                        tx_skip_records: tx_skip,
                        block_r: r,
                        block_c: c,
                        chroma_subsampling: sub,
                        qindex,
                        lossless: luma_lossless,
                    };
                    for tr in (r..r + tx_h).step_by(2) {
                        for tc in (c..c + tx_w).step_by(2) {
                            let rw = (r + tx_h - tr).min(2);
                            let rh = (c + tx_w - tc).min(2);
                            let tx = usize::from(rw == 2 && rh == 2);
                            let eob = usize::from(((tr + tc) / 2) % 3 != 0);
                            dr.record_luma_unit(tr, tc, rw, rh, tx, eob);
                            if (!bru_active || (!spec.bru && (r / 2 + c / 2) % 3 == 0))
                                && let Some(last) = dr.tx_skip_records.last_mut()
                            {
                                last.skip_flag = true;
                            }
                        }
                    }
                    if spec.sub_pu
                        && let Some(last) = dr.blocks.last_mut()
                    {
                        last.sub_pu_size = Some(DeblockSubPuSize::square(8));
                    }
                    if spec.chroma != ChromaFormatIdc::Monochrome {
                        let cw = (tx_w * 4) >> sub.0;
                        let ch = (tx_h * 4) >> sub.1;
                        let cx = (c * 4) >> sub.0;
                        let cy = (r * 4) >> sub.1;
                        let c_tx = usize::from(cw >= 8 && ch >= 8);
                        let mut cr = DeblockRecorder {
                            lossless: chroma_lossless,
                            ..dr
                        };
                        let step_x = if c_tx == 1 { 8 } else { 4 };
                        let step_y = if c_tx == 1 { 8 } else { 4 };
                        for y in (cy..cy + ch).step_by(step_y) {
                            for x in (cx..cx + cw).step_by(step_x) {
                                cr.record_chroma_unit(PlaneId::U, x, y, c_tx);
                            }
                        }
                        if spec.sub_pu
                            && let Some(last) = chroma_blocks.last_mut()
                        {
                            last.sub_pu_size = Some(DeblockSubPuSize::square(8));
                        }
                    }
                    let _ = luma_tx;
                }
            }
        }
        let (source, padded, recon) = build_source_and_recon(&config, spec.width, spec.height);
        BuiltCase {
            seq,
            core,
            recorder,
            source,
            padded,
            recon,
        }
    }

    pub(super) fn make_filter_frames(case: &BuiltCase) -> FilterFrames<'_> {
        let backend = Some(crate::test_simd_backend());
        let n = tile_count(&case.core);
        let tiles: Vec<TileRecon> = (0..n)
            .map(|_| match &case.recon {
                ByDepth::Eight(f) => {
                    TileRecon::Eight(frame_workspace(backend, f, &case.recorder.pool).unwrap().1)
                }
                ByDepth::Ten(f) => {
                    TileRecon::Ten(frame_workspace(backend, f, &case.recorder.pool).unwrap().1)
                }
            })
            .collect();
        FilterFrames::new(
            &case.seq,
            &case.recorder,
            &case.padded,
            None,
            (&case.core, tiles),
        )
        .unwrap()
    }

    pub(super) fn run_full_frame_sse(
        case: &BuiltCase,
        core: &FrameHeaderCore,
        cdef_indices: &[Option<usize>],
    ) -> [u64; 3] {
        let backend = Some(crate::test_simd_backend());
        match (case.source.depth_views(), &case.recon) {
            (ByDepth::Eight(src), ByDepth::Eight(f)) => {
                let filtered = apply_loop_filters(
                    &case.seq,
                    core,
                    &case.recorder,
                    f,
                    (cdef_indices, &[], None),
                    &[],
                    None,
                )
                .unwrap();
                frame_sse(backend, src, &filtered).unwrap()
            }
            (ByDepth::Ten(src), ByDepth::Ten(f)) => {
                let filtered = apply_loop_filters(
                    &case.seq,
                    core,
                    &case.recorder,
                    f,
                    (cdef_indices, &[], None),
                    &[],
                    None,
                )
                .unwrap();
                frame_sse(backend, src, &filtered).unwrap()
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn deblock_plane_sse_matches_apply_loop_filters_exact_sse() {
        let cases = [
            CaseSpec {
                width: 33,
                height: 23,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv420,
                tiled: false,
                across: false,
                bru: false,
                sub_pu: false,
                lossless: false,
            },
            CaseSpec {
                width: 130,
                height: 130,
                bit_depth: BitDepthIdc::Ten,
                chroma: ChromaFormatIdc::Yuv422,
                tiled: true,
                across: true,
                bru: false,
                sub_pu: false,
                lossless: false,
            },
            CaseSpec {
                width: 192,
                height: 192,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv444,
                tiled: false,
                across: false,
                bru: true,
                sub_pu: true,
                lossless: false,
            },
            CaseSpec {
                width: 65,
                height: 33,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Monochrome,
                tiled: false,
                across: false,
                bru: false,
                sub_pu: false,
                lossless: false,
            },
        ];
        for (idx, spec) in cases.iter().enumerate() {
            let case = build_case(spec);
            assert_eq!(case.recorder.has_sub_pu_edges(), spec.sub_pu, "case {idx}");
            let frames = make_filter_frames(&case);
            assert_eq!(
                frames.recon_sse().to_vec(),
                frames.sse(Stage::Recon, &PLANES)
            );
            let facts = frames.prepare_deblock(&case.core, spec.sub_pu).unwrap();
            let mut scratch = frames.new_deblock_scratch();

            let mut oracle_core = case.core.clone();
            let (dv, dh) = (3, -5);
            let (yv_sse, yv) = frames
                .cache_deblock_pass0(&case.core, &facts, 0, dv, true)
                .unwrap();
            oracle_core.deblocking_filter_params = Some(DeblockingFilterParams {
                allow_df_sub_pu: spec.sub_pu,
                apply_deblocking_filter: [true, false, false, false],
                df_delta_q_present: [true; 4],
                df_delta_q: [dv, 0, 0, 0],
            });
            assert_eq!(
                yv_sse,
                run_full_frame_sse(&case, &oracle_core, &[])[0],
                "case {idx} Y V-only"
            );

            let (_, yvh_sse) = frames
                .deblock_plane_job(
                    &case.core,
                    &facts,
                    &mut scratch,
                    (0, Some(dv), Some(dh)),
                    yv.as_ref(),
                    false,
                )
                .unwrap();
            let (yv_inplace, yvh_inplace) = frames
                .deblock_plane_job(
                    &case.core,
                    &facts,
                    &mut scratch,
                    (0, Some(dv), Some(dh)),
                    None,
                    true,
                )
                .unwrap();
            oracle_core.deblocking_filter_params = Some(DeblockingFilterParams {
                allow_df_sub_pu: spec.sub_pu,
                apply_deblocking_filter: [true, true, false, false],
                df_delta_q_present: [true; 4],
                df_delta_q: [dv, dh, 0, 0],
            });
            let expected_yvh = run_full_frame_sse(&case, &oracle_core, &[])[0];
            assert_eq!(yvh_sse, expected_yvh, "case {idx} Y V+H cached");
            assert_eq!(yv_inplace, yv_sse, "case {idx} Y V in-place");
            assert_eq!(yvh_inplace, expected_yvh, "case {idx} Y V+H in-place");

            let (_, yh_sse) = frames
                .deblock_plane_job(
                    &case.core,
                    &facts,
                    &mut scratch,
                    (0, None, Some(dh)),
                    None,
                    false,
                )
                .unwrap();
            oracle_core.deblocking_filter_params = Some(DeblockingFilterParams {
                allow_df_sub_pu: spec.sub_pu,
                apply_deblocking_filter: [false, true, false, false],
                df_delta_q_present: [true; 4],
                df_delta_q: [0, dh, 0, 0],
            });
            assert_eq!(
                yh_sse,
                run_full_frame_sse(&case, &oracle_core, &[])[0],
                "case {idx} Y H-only"
            );

            if spec.chroma != ChromaFormatIdc::Monochrome {
                for (plane, dc) in [(1usize, -4), (2usize, 3)] {
                    let (_, cvh_sse) = frames
                        .deblock_plane_job(
                            &case.core,
                            &facts,
                            &mut scratch,
                            (plane, Some(dc), Some(dc)),
                            None,
                            false,
                        )
                        .unwrap();
                    let mut apply = [true, false, false, false];
                    apply[plane + 1] = true;
                    let mut deltas = [0; 4];
                    deltas[plane + 1] = dc;
                    oracle_core.deblocking_filter_params = Some(DeblockingFilterParams {
                        allow_df_sub_pu: spec.sub_pu,
                        apply_deblocking_filter: apply,
                        df_delta_q_present: [true; 4],
                        df_delta_q: deltas,
                    });
                    assert_eq!(
                        cvh_sse,
                        run_full_frame_sse(&case, &oracle_core, &[])[plane],
                        "case {idx} plane {plane}"
                    );
                }
            }
        }
    }
}
