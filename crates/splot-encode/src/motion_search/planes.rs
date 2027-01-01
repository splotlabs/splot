// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The luma planes that a [`super::MotionSearch`] reads, in the sample type of
//! the video, and the operations on them. An operation gives the cost of one
//! block, so the search itself does not know the sample type.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSlice, ReconError, ReconSample, SubpelPredictParams,
    subpel_predict_block_strided_into_with,
};

use super::FULL;
use crate::encoder_syntax::{MotionVector, ReferenceLuma, front};
use crate::hme::Plane;
use crate::kernels::bilinear::{
    fast_bilinear_predict, fast_bilinear_sad, half_sample_sads, rounded_average,
};
use crate::kernels::motion::sad8x8;
use crate::kernels::{BlockDims, match_gain, sad_row_with, sad_with, satd_with, scaled_sad};
use crate::screen::{InterHashIndex, SourceHashTables};
use crate::tile_writer::{Result, TileWriterError};

/// Coarse pyramid levels below full resolution.
pub(super) const MAX_LEVEL: usize = 2;
/// Reference samples kept past each frame edge at full resolution: a 64-sample
/// block plus margin. A vector whose block reaches further out is not
/// searched, so a 128-sample leaf near a frame edge searches fewer vectors.
pub(super) const EDGE: usize = 80;
/// `1 << SCALE_SUBPEL_BITS`: unscaled § 7.13.3.18 step per sample.
const SCALE_ONE: i32 = 1 << 10;

/// The `left, top, width, height` of a luma block.
pub(super) type Rect = (usize, usize, usize, usize);
/// Samples from the top left of a block on, and their stride.
type Strided<'a, T> = (&'a [T], usize);

/// Which samples of a reference an operation reads; they differ only in a
/// frame that changes the brightness, see [`matched`].
#[derive(Clone, Copy)]
pub(super) enum View {
    /// The samples that the decoder predicts from.
    Decoded,
    /// The samples with the brightness of the source.
    Search,
}

/// A padded plane and its padding.
type PaddedLuma<T> = OnceLock<(usize, Arc<Plane<T>>)>;

/// What all frames that read one reference share. Only the luma of the sample
/// type of the video is set.
#[derive(Default)]
pub(crate) struct MotionRefSlotCache {
    pub(super) eight: PaddedLuma<u8>,
    pub(super) ten: PaddedLuma<u16>,
    pub(crate) source_hashes: OnceLock<Arc<SourceHashTables>>,
    /// The squared error of the reference against its source in all planes.
    pub(crate) source_error: OnceLock<u64>,
}

/// A reference with the mean brightness of the source, and its Q12
/// gain.
type Matched<T> = (Plane<T>, u32);

/// Full-resolution luma plane with optional half- and quarter-resolution levels.
pub(super) struct Pyramid<T> {
    full: Arc<Plane<T>>,
    /// What the vector search reads instead of `full` in a frame that changes
    /// the brightness; see [`matched`].
    matched: Option<Matched<T>>,
    coarse: Option<[Plane<T>; MAX_LEVEL]>,
    scaled: bool,
}

impl<T: ReconSample> Pyramid<T> {
    pub(super) fn build(
        backend: Option<SimdBackend>,
        full: Arc<Plane<T>>,
        build_coarse: bool,
        scaled: bool,
    ) -> Self {
        Self::with_matched(backend, (full, None), build_coarse, scaled)
    }

    fn with_matched(
        backend: Option<SimdBackend>,
        (full, matched): (Arc<Plane<T>>, Option<Matched<T>>),
        build_coarse: bool,
        scaled: bool,
    ) -> Self {
        let coarse = build_coarse.then(|| {
            let read = matched.as_ref().map_or(&*full, |(plane, _)| plane);
            let half_pad = (full.pad >> 1) + 4;
            let quarter_pad = (full.pad >> 2) + 4;
            crate::kernels::encode_simd!(backend,simd => {
                let half = read.halved(simd, half_pad);
                let quarter = half.halved(simd, quarter_pad);
                [half, quarter]
            })
        });
        Self {
            full,
            matched,
            coarse,
            scaled,
        }
    }

    pub(super) fn is_matched(&self) -> bool {
        self.matched.is_some()
    }

    pub(super) fn scaled(&self) -> bool {
        self.scaled
    }

    pub(super) fn level(&self, level: usize) -> Option<&Plane<T>> {
        match level {
            0 => Some(self.matched.as_ref().map_or(&self.full, |(plane, _)| plane)),
            1..=MAX_LEVEL => self.coarse.as_ref().map(|levels| &levels[level - 1]),
            _ => None,
        }
    }

    pub(super) fn max_level(&self) -> usize {
        if self.coarse.is_some() { MAX_LEVEL } else { 0 }
    }
}

/// A list reference and its vector.
type List = (usize, MotionVector);
/// What a prediction holds: a list and its filter, or no filter for
/// [`SearchPlanes::fill_bilinear`].
type Key = (List, Option<InterpolationFilter>);
/// The samples of a reference with its padding, and the padding; `None` for a
/// scaled reference.
pub(super) type Padded<'a, T> = Option<(PlaneSlice<'a, T>, usize)>;
/// The samples of one block, in the vector of the sample type of the video.
type Samples = (Vec<u8>, Vec<u16>);

/// The buffers that the measures of one thread reuse.
#[derive(Default)]
struct Predictions {
    /// [`SearchPlanes::id`] and the block of `kept`.
    of: (u64, Rect),
    /// The last predictions from one list, the latest first.
    kept: [(Option<Key>, Samples); 4],
    /// The average of two predictions, or a prediction that is not kept.
    other: Samples,
    /// Uncached probe currently in `other` and promoted winner in `kept[3]`.
    probed: Option<Key>,
    winner: Option<Key>,
}

thread_local! {
    /// Tiles share one search across threads.
    static PREDICTIONS: RefCell<Predictions> = RefCell::default();
}

/// Runs `f` on this thread's prediction buffers, or on new ones if they are
/// in use.
fn with_predictions<R>(f: impl FnOnce(&mut Predictions) -> R) -> R {
    PREDICTIONS.with(|cell| match cell.try_borrow_mut() {
        Ok(mut buffers) => f(&mut buffers),
        Err(_) => f(&mut Predictions::default()),
    })
}

/// Keeps the last uncached subpel probe in the tail slot while clearing any
/// previous uncached winner when an already-cached or integer vector wins.
pub(super) fn promote_probe(uncached: bool) {
    with_predictions(|p| {
        if uncached && let Some(key) = p.probed.take() {
            let last = p.kept.len() - 1;
            p.kept[last].0 = None;
            core::mem::swap(&mut p.other, &mut p.kept[last].1);
            p.winner = Some(key);
        } else {
            p.probed = None;
            p.winner = None;
        }
    });
}

/// Publishes the promoted subpel winner into `kept[0]`.
pub(super) fn commit_probe() {
    with_predictions(|p| {
        if let Some(key) = p.winner.take() {
            let last = p.kept.len() - 1;
            p.kept[last].0 = Some(key);
            p.kept.rotate_right(1);
        }
        p.probed = None;
    });
}

/// The number of a new search.
pub(super) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[inline]
fn block_sad<T: ReconSample>(
    backend: Option<SimdBackend>,
    source: Strided<T>,
    pred: Strided<T>,
    dims: BlockDims,
) -> u32 {
    if dims == BlockDims::SQUARE_8 {
        sad8x8(backend, source, pred, [0])[0]
    } else {
        sad_with(backend, source, pred, dims)
    }
}

fn block_dims((_, _, width, height): Rect) -> Result<BlockDims> {
    BlockDims::new(width, height).map_err(TileWriterError::Kernel)
}

/// One block of the source at one pyramid level and the reference plane that
/// its vectors of whole samples read.
pub(super) struct BlockMatch<'a, T> {
    backend: Option<SimdBackend>,
    source: Strided<'a, T>,
    reference: &'a Plane<T>,
    /// The step between the rows of the reference that the SAD compares.
    stride: usize,
    corner: (i32, i32),
    pub(super) size: (usize, usize),
    /// The compared rows only.
    dims: BlockDims,
}

impl<'a, T: ReconSample> BlockMatch<'a, T> {
    /// The reference samples at the vector `(dx, dy)`; `None` past the padding.
    #[inline]
    fn moved(&self, (dx, dy): (i32, i32)) -> Option<&'a [T]> {
        let ((x, y), (width, height)) = (self.corner, self.size);
        self.reference.block(x + dx, y + dy, width, height)
    }

    /// The SAD of the compared rows at `vector`; `None` past the padding.
    #[inline]
    pub(super) fn sad(&self, vector: (i32, i32)) -> Option<u32> {
        let moved = self.moved(vector)?;
        Some(block_sad(
            self.backend,
            self.source,
            (moved, self.stride),
            self.dims,
        ))
    }

    /// The SADs one sample to the left and to the right of `(dx, dy)`; `None`
    /// past the padding and for a block that is not compared as 8x8 samples.
    #[inline]
    pub(super) fn side_sads(&self, (dx, dy): (i32, i32)) -> Option<[u32; 2]> {
        if self.dims != BlockDims::SQUARE_8 {
            return None;
        }
        let ((x, y), (width, height)) = (self.corner, self.size);
        let moved = (self.reference).block(x + dx - 1, y + dy, width + 2, height)?;
        Some(sad8x8(
            self.backend,
            self.source,
            (moved, self.stride),
            [0, 2],
        ))
    }

    /// The SADs at the vectors `(x, dy)`, `(x + 1, dy)`, .., as many as `sads`
    /// holds: the first `x` inside the padding, and the values from there on.
    pub(super) fn row_sads<'s>(
        &self,
        (x, dy): (i32, i32),
        sads: &'s mut [u32],
    ) -> Option<(i32, &'s [u32])> {
        let inside = self.reference.columns(self.size.0);
        let first = x.max(inside.start - self.corner.0);
        let end = (x + sads.len() as i32).min(inside.end - self.corner.0);
        let sads = &mut sads[..usize::try_from(end - first).ok()?];
        let (moved, stride) = (self.moved((first, dy))?, self.stride);
        match (self.dims, &mut *sads) {
            (BlockDims::SQUARE_8, [a]) => {
                [*a] = sad8x8(self.backend, self.source, (moved, stride), [0]);
            }
            (BlockDims::SQUARE_8, [a, b]) => {
                [*a, *b] = sad8x8(self.backend, self.source, (moved, stride), [0, 1]);
            }
            (dims, out) => sad_row_with(self.backend, self.source, (moved, stride), dims, out),
        }
        Some((first, sads))
    }
}

/// `reference` scaled to the mean brightness of the `width x height` samples of
/// `source`, when that takes a tenth off the error without motion, measured on
/// every fourth row: a fade does, a pan that changes the mean does not. The SAD
/// of a vector is then about the content and not about the brightness.
pub(super) fn matched<T: ReconSample>(
    backend: SimdBackend,
    source: &Plane<T>,
    reference: &Plane<T>,
    (width, height): (usize, usize),
) -> Option<Matched<T>> {
    let rows = (0..height)
        .step_by(4)
        .map(|y| (&source.row(y)[..width], &reference.row(y)[..width]));
    let gain = match_gain(backend, rows)?;
    Some((reference.scaled(backend, gain), gain))
}

/// The source of a frame and its list references.
pub(super) struct SearchPlanes<T> {
    pub(super) backend: Option<SimdBackend>,
    /// Tells this search from the others in this process.
    pub(super) id: u64,
    pub(super) references: Vec<Pyramid<T>>,
    pub(super) source: Pyramid<T>,
}

impl<T: ReconSample> SearchPlanes<T> {
    /// The planes for a frame that shows `visible` samples of `source` and
    /// predicts from `decoded`. `caches` holds one entry for each list
    /// reference. A reference gets `pad` samples of padding, and one of another
    /// size is resampled to the size of the frame. With `match_brightness` the
    /// search reads the others with the brightness of the source; see [`matched`].
    pub(super) fn new(
        selected: SimdBackend,
        decoded: &ReferenceLuma<'_, T>,
        (source, visible): (Arc<Plane<T>>, (usize, usize)),
        caches: &[Option<Arc<MotionRefSlotCache>>],
        (pad, build_coarse, match_brightness): (usize, bool, bool),
        luma: fn(&MotionRefSlotCache) -> &PaddedLuma<T>,
    ) -> Result<Self> {
        let backend = Some(selected);
        let build = |full: Arc<Plane<T>>| {
            let matched = match_brightness
                .then(|| matched(selected, &source, &full, visible))
                .flatten();
            Pyramid::with_matched(backend, (full, matched), build_coarse, false)
        };
        let reference = |(ref_frame, cache): (usize, &Option<Arc<MotionRefSlotCache>>)| {
            let cache = cache.as_deref().map(luma);
            decoded.read(ref_frame, |view, params| {
                if (params.step_x, params.step_y) != (SCALE_ONE, SCALE_ONE)
                    || view.width() < visible.0
                    || view.height() < visible.1
                {
                    let resampled = resample_scaled_reference(selected, view, params, visible)?;
                    return Ok(Pyramid::build(
                        backend,
                        Arc::new(resampled),
                        build_coarse,
                        true,
                    ));
                }
                let cached = cache.and_then(OnceLock::get);
                if let Some((_, full)) = cached.filter(|(padding, _)| *padding == pad) {
                    return Ok(build(Arc::clone(full)));
                }
                let full = Arc::new(Plane::build(view.width(), view.height(), pad, |y, out| {
                    out.copy_from_slice(view.row(y));
                }));
                if let Some(cache) = cache {
                    let _ = cache.set((pad, Arc::clone(&full)));
                }
                Ok(build(full))
            })?
        };
        Ok(Self {
            id: next_id(),
            backend,
            references: caches
                .iter()
                .enumerate()
                .map(reference)
                .collect::<Result<_>>()?,
            source: Pyramid::build(backend, source, build_coarse, false),
        })
    }

    /// The index of the source over the hashes that `caches` holds for the
    /// unscaled references; see [`InterHashIndex::build`].
    pub(super) fn hash_index(
        &self,
        caches: &[Option<Arc<MotionRefSlotCache>>],
        search_4x4: bool,
        fast: bool,
        grad_bit_depth: Option<BitDepth>,
    ) -> Option<InterHashIndex> {
        let tables = self.references.iter().zip(caches).map(|(r, cache)| {
            let cache = cache.as_ref().filter(|_| !r.scaled)?;
            cache.source_hashes.get().cloned()
        });
        InterHashIndex::build_with(
            self.backend,
            &*self.source.full,
            tables,
            search_4x4,
            fast,
            grad_bit_depth,
        )
    }

    /// [`InterHashIndex::search`] of `block` in list reference `ref_frame`.
    pub(super) fn hash_search(
        &self,
        index: &InterHashIndex,
        ref_frame: usize,
        block: Rect,
        rate: &impl Fn(i32, i32) -> u64,
    ) -> Option<((i32, i32), u64, u32)> {
        let reference = &self.references.get(ref_frame)?.full;
        index.search(&*self.source.full, &**reference, ref_frame, block, rate)
    }

    /// The source from `block` on.
    fn source_at(&self, (left, top, width, height): Rect) -> Result<Strided<'_, T>> {
        let source = &self.source.full;
        let samples = source.block(left as i32, top as i32, width, height);
        let samples = samples.ok_or(TileWriterError::Unsupported(
            "source block outside the plane",
        ))?;
        Ok((samples, source.stride))
    }

    /// The samples of list reference `reference` that a vector of whole samples
    /// gives `block`, as the decoder has them or as the search reads them;
    /// `None` past the padding and when the reference is scaled.
    pub(super) fn samples_at(
        &self,
        reference: usize,
        (dx, dy): (i32, i32),
        (x, y, width, height): Rect,
        view: View,
    ) -> Option<Strided<'_, T>> {
        let reference = self.references.get(reference).filter(|r| !r.scaled)?;
        let reference = match view {
            View::Decoded => &reference.full,
            View::Search => reference.level(0)?,
        };
        let samples = reference.block(x as i32 + dx, y as i32 + dy, width, height)?;
        Some((samples, reference.stride))
    }

    /// The match of `block` at pyramid `level` that compares every `step`-th
    /// row; `None` for a level without planes and a block outside the source.
    pub(super) fn block_match(
        &self,
        ref_frame: usize,
        level: usize,
        (left, top, width, height): Rect,
        step: usize,
    ) -> Option<BlockMatch<'_, T>> {
        let reference = self.references.get(ref_frame)?.level(level)?;
        let source = self.source.level(level)?;
        let corner = ((left >> level) as i32, (top >> level) as i32);
        let mut size = (width >> level, height >> level);
        let max_w = (reference.width + reference.pad).saturating_sub(corner.0.max(0) as usize);
        let max_h = (reference.height + reference.pad).saturating_sub(corner.1.max(0) as usize);
        while size.0 >= 8 && size.0 > max_w {
            size.0 >>= 1;
        }
        while size.1 >= 8 * step.max(1) && size.1 > max_h {
            size.1 >>= 1;
        }
        let samples = source.block(corner.0, corner.1, size.0, size.1)?;
        Some(BlockMatch {
            backend: self.backend,
            source: (samples, source.stride * step),
            reference,
            stride: reference.stride * step,
            corner,
            size,
            dims: BlockDims::new(size.0, size.1 / step).ok()?,
        })
    }

    /// The SAD of `block` at the zero vector of an unscaled reference 0.
    pub(super) fn zero_sad(&self, block: Rect) -> Option<u64> {
        self.whole_sad((0, (0, 0)), block, View::Decoded)
    }

    /// The SAD of `block` at a full-sample vector; `None` when the reference is
    /// scaled or lacks the samples.
    pub(super) fn whole_sad(
        &self,
        (reference, vector): (usize, (i32, i32)),
        block: Rect,
        view: View,
    ) -> Option<u64> {
        let reference = self.samples_at(reference, vector, block, view)?;
        let source = self.source_at(block).ok()?;
        let sad = block_sad(self.backend, source, reference, block_dims(block).ok()?);
        Some(u64::from(sad))
    }

    /// The samples that the bilinear prediction of `block` with `mv` reads, and
    /// the phase of `mv` in eighths of a sample.
    fn bilinear_samples(
        &self,
        ref_frame: usize,
        (left, top, width, height): Rect,
        mv: MotionVector,
        view: View,
    ) -> Option<(Strided<'_, T>, (u32, u32))> {
        let whole = (mv.col.div_euclid(FULL), mv.row.div_euclid(FULL));
        let (xf, yf) = (mv.col.rem_euclid(FULL), mv.row.rem_euclid(FULL));
        let (width, height) = (width + usize::from(xf != 0), height + usize::from(yf != 0));
        let samples = self.samples_at(ref_frame, whole, (left, top, width, height), view)?;
        Some((samples, (xf as u32, yf as u32)))
    }

    /// The SAD of every `step`-th row of `block` against its bilinear prediction
    /// with `mv` from the samples of [`View::Search`], times `step`. A `step` of 2 needs at least 16 rows; a sum of 0
    /// is checked on all rows.
    pub(super) fn vector_sad(
        &self,
        decoded: &ReferenceLuma<'_, T>,
        ref_frame: usize,
        block: Rect,
        mv: MotionVector,
        step: usize,
    ) -> Result<u64> {
        let (_, _, width, height) = block;
        let (source, stride) = self.source_at(block)?;
        if let Some(((pred, pred_stride), phase)) =
            self.bilinear_samples(ref_frame, block, mv, View::Search)
        {
            let decimate = step == 2 && height >= 16 && height.is_multiple_of(2);
            let step = if decimate { 2 } else { 1 };
            let mut sad = 0u64;
            for col in (0..width).step_by(64) {
                let strip_w = (width - col).min(64);
                let dims =
                    BlockDims::new(strip_w, height / step).map_err(TileWriterError::Kernel)?;
                let (s_col, p_col) = (&source[col..], &pred[col..]);
                sad += if phase == (0, 0) {
                    let rows = (p_col, pred_stride * step);
                    u64::from(block_sad(self.backend, (s_col, stride * step), rows, dims))
                        * step as u64
                } else {
                    fast_bilinear_sad(
                        self.backend,
                        (s_col, stride),
                        (p_col, pred_stride),
                        dims,
                        phase,
                        step,
                    )
                };
            }
            if decimate && sad == 0 {
                return self.vector_sad(decoded, ref_frame, block, mv, 1);
            }
            return Ok(sad);
        }
        let dims = block_dims(block)?;
        let motion = (mv, InterpolationFilter::Bilinear);
        with_predictions(|Predictions { other, .. }| {
            let predicted = T::depth_vec(&mut other.0, &mut other.1);
            let from = (ref_frame, &self.padded(ref_frame)?);
            let n = Self::predict_into(decoded, from, block, motion, predicted)?;
            let predicted = &mut predicted[..n];
            let reference = self.references.get(ref_frame);
            if let Some(&(_, gain)) = reference.and_then(|r| r.matched.as_ref()) {
                let rows = source
                    .chunks(stride)
                    .zip(predicted.chunks(width))
                    .map(|(row, pred)| (&row[..width], pred));
                return Ok(scaled_sad(self.backend, rows, gain));
            }
            let sad = sad_with(self.backend, (source, stride), (predicted, width), dims);
            Ok(u64::from(sad))
        })
    }

    /// [`Self::vector_sad`] half a sample before and after the whole-sample
    /// vector `mv`, above and below it if `vertical`. `None` past the padding
    /// and for a sum of 0 that needs all rows.
    pub(super) fn half_sads(
        &self,
        ref_frame: usize,
        block: Rect,
        mv: MotionVector,
        vertical: bool,
        step: usize,
    ) -> Option<[u64; 2]> {
        let (left, top, width, height) = block;
        let (source, stride) = self.source_at(block).ok()?;
        let (across, down) = (usize::from(!vertical), usize::from(vertical));
        let first = (mv.col / FULL - across as i32, mv.row / FULL - down as i32);
        let window = (left, top, width + 2 * across, height + 2 * down);
        let (pred, pred_stride) = self.samples_at(ref_frame, first, window, View::Search)?;
        let decimate = step == 2 && height >= 16 && height.is_multiple_of(2);
        let step = if decimate { 2 } else { 1 };
        let beside = if vertical { pred_stride } else { 1 };
        let mut sads = [0u64; 2];
        for col in (0..width).step_by(64) {
            let strip_w = (width - col).min(64);
            let dims = BlockDims::new(strip_w, height / step).ok()?;
            let part = half_sample_sads(
                self.backend,
                (&source[col..], stride),
                (&pred[col..], pred_stride),
                dims,
                beside,
                step,
            );
            sads[0] += part[0];
            sads[1] += part[1];
        }
        (!(decimate && sads.contains(&0))).then_some(sads)
    }

    /// The SATD of `block` against the row-major `predicted`.
    fn satd(&self, block: Rect, predicted: &[T]) -> Result<u64> {
        let (source, stride) = self.source_at(block)?;
        Ok(satd_with(
            self.backend,
            (source, stride),
            (predicted, block.2),
            block_dims(block)?,
        ))
    }

    /// The SATD of `block` at a vector of whole samples; `None` for another
    /// vector, past the padding, and when the reference is scaled.
    pub(super) fn integer_satd(
        &self,
        ref_frame: usize,
        block: Rect,
        mv: MotionVector,
    ) -> Option<u64> {
        if (mv.row | mv.col) & (FULL - 1) != 0 {
            return None;
        }
        let whole = (mv.col / FULL, mv.row / FULL);
        let (pred, pred_stride) = self.samples_at(ref_frame, whole, block, View::Decoded)?;
        let (source, stride) = self.source_at(block).ok()?;
        let dims = block_dims(block).ok()?;
        Some(satd_with(
            self.backend,
            (source, stride),
            (pred, pred_stride),
            dims,
        ))
    }

    /// What [`Self::predict_into`] reads of `ref_frame`.
    pub(super) fn padded(&self, ref_frame: usize) -> Result<Padded<'_, T>> {
        let reference = self.references.get(ref_frame).filter(|r| !r.scaled);
        Ok(reference.map(|r| r.full.padded()).transpose()?)
    }

    /// [`ReferenceLuma::predict_into`]. The copies of the edge samples around an unscaled reference
    /// are what the decoder reads there.
    pub(super) fn predict_into(
        decoded: &ReferenceLuma<'_, T>,
        (ref_frame, padded): (usize, &Padded<'_, T>),
        block: Rect,
        motion: (MotionVector, InterpolationFilter),
        predicted: &mut Vec<T>,
    ) -> Result<usize> {
        let Some((view, pad)) = padded else {
            return Ok(decoded.predict_into(ref_frame, block, motion, predicted)?);
        };
        let ((x, y, w, h), (mv, interp)) = (block, motion);
        let (backend, bit_depth) = decoded.kernel();
        let start =
            |at: usize, mv: i32| (at + pad) as i32 * SCALE_ONE + mv * (SCALE_ONE / FULL) + 32;
        let params = SubpelPredictParams {
            interp,
            w,
            h,
            start_x: start(x, mv.col),
            start_y: start(y, mv.row),
            step_x: SCALE_ONE,
            step_y: SCALE_ONE,
            first_x: 0,
            first_y: 0,
            last_x: view.width() as i32 - 1,
            last_y: view.height() as i32 - 1,
            bit_depth,
        };
        let out = front(predicted, w * h);
        subpel_predict_block_strided_into_with(backend, view, &params, out, w)?;
        Ok(w * h)
    }

    /// The SATD of `block` against the decoder's prediction with `filter` from
    /// the one or two `(reference, vector)` of `lists`; two lists take the
    /// rounded average.
    pub(super) fn decoded_satd(
        &self,
        decoded: &ReferenceLuma<'_, T>,
        lists: &[List],
        filter: InterpolationFilter,
        block: Rect,
    ) -> Result<u64> {
        let predict = |(ref_frame, mv), out: &mut _| {
            let from = (ref_frame, &self.padded(ref_frame)?);
            Self::predict_into(decoded, from, block, (mv, filter), out)?;
            Ok(true)
        };
        let satd = self.predicted_satd(lists, Some(filter), block, true, predict)?;
        Ok(satd
            .ok_or(TileWriterError::Unsupported("one or two prediction lists"))?
            .0)
    }

    /// [`Self::decoded_satd`] of one list that reads `padded`. A miss predicts
    /// into `other` without evicting `kept` and returns `true` in the second
    /// tuple field.
    pub(super) fn probe_satd(
        &self,
        (decoded, padded): (&ReferenceLuma<'_, T>, &Padded<'_, T>),
        list: List,
        filter: InterpolationFilter,
        block: Rect,
    ) -> Result<(u64, bool)> {
        let predict = |(ref_frame, mv), out: &mut _| {
            Self::predict_into(decoded, (ref_frame, padded), block, (mv, filter), out)?;
            Ok(true)
        };
        let satd = self.predicted_satd(&[list], Some(filter), block, false, predict)?;
        satd.ok_or(TileWriterError::Unsupported("one or two prediction lists"))
    }

    /// The SATD of `block` against what `predict` writes for each of `lists`;
    /// two lists take the rounded average. A prediction that this thread still
    /// has is not made again. `None` when `predict` gives `false`.
    fn predicted_satd(
        &self,
        lists: &[List],
        filter: Option<InterpolationFilter>,
        block: Rect,
        cache: bool,
        predict: impl Fn(List, &mut Vec<T>) -> Result<bool>,
    ) -> Result<Option<(u64, bool)>> {
        with_predictions(|p| {
            if p.of != (self.id, block) {
                p.of = (self.id, block);
                for (key, _) in &mut p.kept {
                    *key = None;
                }
                p.probed = None;
                p.winner = None;
            }
            let n = block.2 * block.3;
            if !cache && let [list] = *lists {
                let key = Some((list, filter));
                if let Some((_, (eight, ten))) = p.kept.iter_mut().find(|(k, _)| *k == key) {
                    p.probed = None;
                    return self
                        .satd(block, &T::depth_vec(eight, ten)[..n])
                        .map(|s| Some((s, false)));
                }
                let out = T::depth_vec(&mut p.other.0, &mut p.other.1);
                if !predict(list, out)? {
                    return Ok(None);
                }
                p.probed = key;
                return self.satd(block, &out[..n]).map(|s| Some((s, true)));
            }
            for &list in lists {
                let key = Some((list, filter));
                let known = p.kept.iter().position(|(known, _)| *known == key);
                let last = known.unwrap_or(p.kept.len() - 1);
                p.kept[..=last].rotate_right(1);
                if known.is_none() {
                    let (known, (eight, ten)) = &mut p.kept[0];
                    *known = None;
                    if !predict(list, T::depth_vec(eight, ten))? {
                        return Ok(None);
                    }
                    *known = key;
                }
            }
            let [p0, p1, ..] = p
                .kept
                .each_mut()
                .map(|(_, (eight, ten))| &*T::depth_vec(eight, ten));
            match *lists {
                [_] => self.satd(block, &p0[..n]).map(|s| Some((s, false))),
                [first, second] => {
                    let p1 = if first == second { p0 } else { p1 };
                    let average = front(T::depth_vec(&mut p.other.0, &mut p.other.1), n);
                    rounded_average(
                        self.backend,
                        &p0[..n],
                        &p1[..n],
                        average,
                        block_dims(block)?,
                    );
                    self.satd(block, average).map(|s| Some((s, false)))
                }
                _ => Ok(None),
            }
        })
    }

    /// Writes the bilinear prediction of `block` with `mv` to the front of
    /// `out`, or returns `false` where [`Self::samples_at`] has no samples.
    fn fill_bilinear(
        &self,
        ref_frame: usize,
        block: Rect,
        mv: MotionVector,
        out: &mut Vec<T>,
    ) -> Result<bool> {
        let samples = self.bilinear_samples(ref_frame, block, mv, View::Decoded);
        let Some(((pred, stride), phase)) = samples else {
            return Ok(false);
        };
        let (dims, width) = (block_dims(block)?, block.2);
        let out = front(out, width * block.3);
        if phase == (0, 0) {
            for (out, row) in out.chunks_exact_mut(width).zip(pred.chunks(stride)) {
                out.copy_from_slice(&row[..width]);
            }
        } else {
            fast_bilinear_predict(self.backend, pred, stride, out, dims, phase);
        }
        Ok(true)
    }

    /// [`Self::decoded_satd`] with the bilinear predictions of the padded
    /// planes; `None` where these do not have the samples.
    pub(super) fn bilinear_satd(&self, lists: &[List], block: Rect) -> Result<Option<u64>> {
        if let [(ref_frame, mv)] = *lists
            && let Some(satd) = self.integer_satd(ref_frame, block, mv)
        {
            return Ok(Some(satd));
        }
        Ok(self
            .predicted_satd(lists, None, block, true, |(ref_frame, mv), out| {
                self.fill_bilinear(ref_frame, block, mv, out)
            })?
            .map(|(satd, _)| satd))
    }
}

/// Resamples a differently sized reference luma plane to the current frame's
/// coded size using the § 7.13.3.18 stepped convolution at zero MV so coarse
/// pyramid search operates in current-frame coordinates.
#[cold]
#[inline(never)]
fn resample_scaled_reference<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    base: &SubpelPredictParams,
    (width, height): (usize, usize),
) -> Result<Plane<T>> {
    const TILE: usize = 64;
    let mut out = vec![T::default(); width * height];
    let start = |start: i32, at: usize, step: i32, context: &'static str| {
        i32::try_from(i64::from(start) + at as i64 * i64::from(step))
            .map_err(|_| ReconError::ArithmeticOverflow { context })
    };
    for y in (0..height).step_by(TILE) {
        for x in (0..width).step_by(TILE) {
            let params = SubpelPredictParams {
                interp: InterpolationFilter::EightTap,
                w: TILE.min(width - x),
                h: TILE.min(height - y),
                start_x: start(base.start_x, x, base.step_x, "scaled reference x")?,
                start_y: start(base.start_y, y, base.step_y, "scaled reference y")?,
                ..*base
            };
            let out = &mut out[y * width + x..];
            subpel_predict_block_strided_into_with(backend, view, &params, out, width)?;
        }
    }
    Ok(Plane::build(width, height, EDGE, |y, row| {
        row.copy_from_slice(&out[y * width..][..width]);
    }))
}
