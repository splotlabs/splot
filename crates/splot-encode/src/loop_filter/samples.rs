// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The samples of a filter search behind one owner.
//!
//! The search decides parameters. It names a frame by the [`Stage`] of the
//! filter chain that left it, and gets squared errors and statistics back.

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_decode::codec_shared::CodecSample;
use splot_parallel::WorkerPool;
use splot_recon::{
    CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, Plane, PlaneId, PlaneRect, PlaneSlice,
    ReconSample,
};

use super::ccso::UnitRow;
use super::coding;
use crate::encoder_syntax::{
    CcsoGrid, FilterRecorder, GdfFlags, GdfGrid, LrSourceBlock, LrUnit, LrUnitType,
    PcWienerClassMap, ReconFrame, RestorationSources, TileRecon, apply_loop_filters,
    apply_loop_restoration, frame_workspace, merge_tiles_with, recycle,
};
use crate::error::{Error, Result};
use crate::frame::{ByDepth, MixedDepths, by_depth, depth_methods};
use crate::kernels::sse_rows;
use crate::kernels::wiener::{LumaAccumulator, WienerStats};
use crate::padded_source::{PaddedSource, Source};

mod ccso;
mod gdf;
mod wiener;

use gdf::GdfErrors;

/// A plane and the `(left, top, width, height)` to measure in it.
pub(super) type Region = (usize, (usize, usize, usize, usize));
/// The `cdef_idx`, `ccso_blk` and `use_gdf` that [`apply_loop_filters`] takes.
pub(super) type Choices<'a> = (&'a [Option<usize>], &'a [Vec<u8>], Option<GdfFlags<'a>>);

const PLANE_IDS: [PlaneId; 3] = [PlaneId::Y, PlaneId::U, PlaneId::V];
const WHOLE: (usize, usize, usize, usize) = (0, 0, usize::MAX, usize::MAX);
/// Each plane as one region.
pub(super) const PLANES: [Region; 3] = [(0, WHOLE), (1, WHOLE), (2, WHOLE)];

/// The rectangles of a plane that a restored frame takes from `frame`.
pub(super) struct RestoredPart<F> {
    pub(super) frame: F,
    pub(super) plane: usize,
    pub(super) rects: Vec<PlaneRect>,
}

impl<F> RestoredPart<F> {
    /// The part with the frame that `typed` gives, or `None` without one.
    fn typed<T>(self, typed: impl FnOnce(F) -> Option<T>) -> Option<RestoredPart<T>> {
        Some(RestoredPart {
            frame: typed(self.frame)?,
            plane: self.plane,
            rects: self.rects,
        })
    }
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

    /// Keeps the frame CDEF and CCSO left, with the samples of `parts` from their
    /// frames, as the one loop restoration left.
    ///
    /// # Errors
    /// Returns an error when a frame has another sample type or size.
    pub(super) fn assemble(&mut self, parts: Vec<RestoredPart<&ReconFrame>>) -> Result<()> {
        let parts = parts.into_iter();
        match self {
            Self::Eight(frames) => {
                let parts = parts.map(|part| part.typed(|frame| frame.as_ref().eight()));
                frames.assemble(parts.collect())
            }
            Self::Ten(frames) => {
                let parts = parts.map(|part| part.typed(|frame| frame.as_ref().ten()));
                frames.assemble(parts.collect())
            }
        }
    }

    /// The frame `stage` left, without the others.
    pub(super) fn into_frame(self, stage: Stage) -> ReconFrame {
        by_depth!(map self, frames => frames.into_frame(stage))
    }

    /// Runs the filters of the frame `core` on the frame `from` left. Returns
    /// the squared error of the result as [`Frames::sse`], and the result if
    /// `keep`.
    pub(super) fn trial(
        &self,
        from: Stage,
        core: &FrameHeaderCore,
        choices: Choices<'_>,
        lr_on: &[(LrUnit, LrUnitType)],
        measure: (&[Region], bool),
    ) -> Result<(Vec<u64>, Option<ReconFrame>)> {
        Ok(match self {
            Self::Eight(frames) => {
                let (sse, frame) = frames.trial(from, core, choices, lr_on, measure)?;
                (sse, frame.map(ReconFrame::Eight))
            }
            Self::Ten(frames) => {
                let (sse, frame) = frames.trial(from, core, choices, lr_on, measure)?;
                (sse, frame.map(ReconFrame::Ten))
            }
        })
    }

    depth_methods! {
        pub(super) fn info(&self) -> DecodedFrameInfo;
        pub(super) fn has(&self, stage: Stage) -> bool;
        pub(super) fn drop_after(&mut self, stage: Stage);
        pub(super) fn sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64>;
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
        pub(crate) fn add_luma_unit(
            &self,
            blocks: &[LrSourceBlock],
            class: &dyn Fn(usize, usize) -> Option<u8>,
            accumulators: &mut [LumaAccumulator]
        ) -> Result<()>;
        pub(crate) fn chroma_unit_stats(&self, blocks: &[LrSourceBlock], planes: [bool; 2])
            -> Result<[WienerStats; 2]>;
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
            Stage::Recon => self.recon = frame,
            _ => self.kept[stage as usize - 1] = Some(frame),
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

    /// The squared error of the frame `stage` left over the visible part of
    /// each region; `0` in a plane the frame does not have.
    fn sse(&self, stage: Stage, regions: &[Region]) -> Vec<u64> {
        self.measure(self.frame(stage), regions)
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
    ) -> Result<(Vec<u64>, Option<DecodedFrame<T>>)> {
        let frame = self.run(from, core, choices, lr_on)?;
        let sse = self.measure(&frame, regions);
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

    /// [`FilterFrames::assemble`] for `parts`, which are `None` where a frame has another
    /// sample type.
    fn assemble(&mut self, parts: Option<Vec<RestoredPart<&DecodedFrame<T>>>>) -> Result<()> {
        let parts = parts.ok_or(MixedDepths).map_err(coding("restored frame"))?;
        let filtered = self.frame(Stage::Filtered);
        let (backend, mut workspace) = frame_workspace(self.backend, filtered, &self.recorder.pool)
            .map_err(coding("restored frame"))?;
        for part in parts {
            let id = PLANE_IDS[part.plane];
            let Some(plane) = part.frame.plane(id) else {
                continue;
            };
            for rect in part.rects {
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

    fn measure(&self, frame: &DecodedFrame<T>, regions: &[Region]) -> Vec<u64> {
        let sse = |&(plane, rect): &Region| {
            let coded = frame.plane(PLANE_IDS[plane]);
            let pair = self.source[plane].zip(coded);
            pair.map_or(0, |(source, coded)| {
                plane_sse(self.backend, source, coded, rect)
            })
        };
        regions.iter().map(sse).collect()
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
