// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(
    unsafe_code,
    reason = "stripe buffers retain their unique allocation owner"
)]

#[cfg(test)]
use splot_recon::CurrentFrameWorkspace;
use splot_recon::{PlaneId, PlaneRect, ReconSample};

/// Why a stripe/window copy failed: inconsistent geometry, or storage that
/// could not be reserved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StripeCopyError {
    Geometry,
    Allocation(PlaneId),
}

impl StripeCopyError {
    pub(crate) const fn for_plane(self, plane: PlaneId) -> Self {
        match self {
            Self::Allocation(_) => Self::Allocation(plane),
            Self::Geometry => Self::Geometry,
        }
    }
}

/// Staging buffers one worker's filter stage keeps between stripes.
///
/// dav2d gives each worker a task context whose scratch is sized once and
/// reused for the life of the decode. A stripe that cannot be filtered straight
/// into the published frame stages its rows here instead, and hands the buffer
/// back when the stripe's planes drop. The slot count is the most a single
/// stripe holds at once -- three planes for the stripe itself and three for the
/// fringe rows the GDF read radius needs -- so it is a fixed context, not a
/// store that grows with the stream.
const STRIPE_STAGING_SLOTS: usize = 6;

type StagingSlots = (
    [Vec<u8>; STRIPE_STAGING_SLOTS],
    [Vec<u16>; STRIPE_STAGING_SLOTS],
);

std::thread_local! {
    static STRIPE_STAGING: core::cell::RefCell<StagingSlots> = const {
        core::cell::RefCell::new((
            [const { Vec::new() }; STRIPE_STAGING_SLOTS],
            [const { Vec::new() }; STRIPE_STAGING_SLOTS],
        ))
    };
    static WORKER_DEBLOCKED_WINDOW: core::cell::RefCell<splot_recon::RetiredFramePlanes> =
        const { core::cell::RefCell::new(splot_recon::RetiredFramePlanes::None) };
}

/// Runs `f` with this worker thread's reusable [`DeblockedWindow`] scratch.
pub(crate) fn with_worker_deblocked_window<T: ReconSample, R>(
    f: impl FnOnce(&mut DeblockedWindow<T>) -> R,
) -> R {
    let mut window = WORKER_DEBLOCKED_WINDOW
        .try_with(|slot| {
            slot.try_borrow_mut()
                .ok()
                .map(|mut retired| DeblockedWindow::from_samples(T::reclaim_planes(&mut retired)))
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    let result = f(&mut window);
    let _ = WORKER_DEBLOCKED_WINDOW.try_with(|slot| {
        if let Ok(mut retired) = slot.try_borrow_mut() {
            *retired = T::retire_planes(window.into_samples());
        }
    });
    result
}

/// This worker's staging slots of sample type `T`, when they are free.
fn with_staging_slots<T: ReconSample, R>(
    f: impl FnOnce(&mut dyn Iterator<Item = &mut Vec<T>>) -> R,
) -> Option<R> {
    STRIPE_STAGING.with(|slots| {
        let mut slots = slots.try_borrow_mut().ok()?;
        let (eight, ten) = &mut *slots;
        let mut slots = eight
            .iter_mut()
            .zip(ten.iter_mut())
            .map(|(eight, ten)| T::depth_vec(eight, ten));
        Some(f(&mut slots))
    })
}

/// Takes this worker's tightest free staging buffer that fits `sample_count`
/// (or its largest smaller free buffer), holding `sample_count` samples of
/// whatever it last held, for a caller that overwrites every one before reading it.
fn take_stripe_sample_buffer<T: ReconSample>(
    sample_count: usize,
) -> Result<Vec<T>, StripeCopyError> {
    let mut buffer = with_staging_slots(|slots| {
        slots
            .filter(|slot| slot.capacity() > 0)
            .min_by_key(|slot| {
                let cap = slot.capacity();
                (
                    cap < sample_count,
                    if cap >= sample_count {
                        cap
                    } else {
                        usize::MAX - cap
                    },
                )
            })
            .map(core::mem::take)
    })
    .flatten()
    .unwrap_or_default();
    buffer.truncate(sample_count);
    buffer
        .try_reserve_exact(sample_count - buffer.len())
        .map_err(|_| StripeCopyError::Allocation(PlaneId::Y))?;
    buffer.resize(sample_count, T::default());
    Ok(buffer)
}

/// Returns a spent staging buffer to this worker's context.
fn give_stripe_sample_buffer<T: ReconSample>(buffer: Vec<T>) {
    if buffer.capacity() == 0 {
        return;
    }
    with_staging_slots(|slots| {
        if let Some(slot) = slots
            .min_by_key(|slot| slot.capacity())
            .filter(|slot| slot.capacity() < buffer.capacity())
        {
            *slot = buffer;
        }
    });
}

/// A frame plane backed by one contiguous row span.
///
/// `height` is always the plane's frame height, so callers keep reasoning in
/// frame coordinates; `origin_y` and `rows` name the window the view actually
/// carries; accesses outside that logical range fail closed. A row the span
/// does not carry comes from `lower`, when the view has one.
#[derive(Clone, Copy)]
pub struct FramePlane<'a, T> {
    width: u32,
    height: u32,
    stride: u32,
    storage_origin_y: u32,
    storage_rows: u32,
    samples: &'a [T],
    lower: Option<&'a FramePlane<'a, T>>,
}

impl<'a, T: ReconSample> FramePlane<'a, T> {
    #[cfg(test)]
    pub(crate) fn new(workspace: &'a CurrentFrameWorkspace<T>, plane: PlaneId) -> Option<Self> {
        let source = workspace.plane(plane).ok()?;
        let size = source.storage_size();
        let (width, height) = (size.width(), size.height());
        Self::strided(
            source.samples(),
            (width, height),
            source.stride_samples(),
            0,
            height,
        )
    }

    /// Views `samples` as the plane rows `origin_y..origin_y + rows` of a plane
    /// `width` wide and `height` tall, packed at `width` samples per row.
    pub fn window(
        samples: &'a [T],
        width: usize,
        height: usize,
        origin_y: usize,
        rows: usize,
    ) -> Option<Self> {
        Self::strided(samples, (width, height), width, origin_y, rows)
    }

    /// Views `samples` as the plane rows `origin_y..origin_y + rows` of a plane
    /// `width` wide and `height` tall, rows `stride` samples apart.
    pub(crate) fn strided(
        samples: &'a [T],
        (width, height): (usize, usize),
        stride: usize,
        origin_y: usize,
        rows: usize,
    ) -> Option<Self> {
        let span = rows
            .checked_sub(1)
            .map_or(Some(0), |last| last.checked_mul(stride)?.checked_add(width))?;
        if width == 0
            || stride < width
            || origin_y.checked_add(rows)? > height
            || samples.len() < span
        {
            return None;
        }
        Some(Self {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            stride: u32::try_from(stride).ok()?,
            storage_origin_y: u32::try_from(origin_y).ok()?,
            storage_rows: u32::try_from(rows).ok()?,
            samples,
            lower: None,
        })
    }

    /// This view, serving the rows it does not carry from `lower`.
    pub(crate) fn over(self, lower: &'a FramePlane<'a, T>) -> Self {
        Self {
            lower: Some(lower),
            ..self
        }
    }

    /// The span of this view or of a lower one that carries every plane row of
    /// `start..end` inside the plane, or this view when none does.
    pub(crate) fn covering(self, start: usize, end: usize) -> Self {
        let end = end.min(self.frame_height());
        let mut plane = Some(&self);
        while let Some(span) = plane {
            if span.origin_y() <= start && end <= span.end_y() {
                return *span;
            }
            plane = span.lower;
        }
        self
    }

    pub(crate) const fn width(self) -> usize {
        self.width as usize
    }

    pub(crate) const fn frame_height(self) -> usize {
        self.height as usize
    }

    pub(crate) const fn stride(self) -> usize {
        self.stride as usize
    }

    /// The first plane row this view carries.
    pub(crate) const fn origin_y(self) -> usize {
        self.storage_origin_y as usize
    }

    /// The exclusive last plane row this view carries.
    pub(crate) const fn end_y(self) -> usize {
        self.storage_origin_y as usize + self.storage_rows as usize
    }

    pub(crate) fn contiguous_rows(self, origin_y: usize, end_y: usize) -> Option<&'a [T]> {
        if self.stride != self.width || origin_y > end_y {
            return None;
        }
        let offsets = origin_y
            .checked_sub(self.origin_y())
            .and_then(|start| start.checked_mul(self.stride()))
            .zip(
                end_y
                    .checked_sub(self.origin_y())
                    .and_then(|end| end.checked_mul(self.stride())),
            );
        if let Some((start, end)) = offsets
            && end_y <= self.end_y()
        {
            return self.samples.get(start..end);
        }
        None
    }

    /// Copies rows `origin_y..end_y` into `destination`, rows `stride` apart.
    fn copy_rows(
        self,
        origin_y: usize,
        end_y: usize,
        destination: &mut [T],
        stride: usize,
    ) -> Option<()> {
        let Some(last) = end_y.checked_sub(origin_y)?.checked_sub(1) else {
            return Some(());
        };
        let span = last.checked_mul(stride)?.checked_add(self.width())?;
        let destination = destination.get_mut(..span)?;
        if stride == self.width()
            && let Some(source) = self.contiguous_rows(origin_y, end_y)
        {
            destination.copy_from_slice(source);
            return Some(());
        }
        if stride == self.stride()
            && origin_y >= self.origin_y()
            && end_y <= self.end_y()
            && let Some(base) = origin_y.checked_sub(self.origin_y())?.checked_mul(stride)
            && let Some(source) = self.samples.get(base..base.checked_add(span)?)
        {
            destination.copy_from_slice(source);
            return Some(());
        }
        for (y, output) in (origin_y..end_y).zip(destination.chunks_mut(stride)) {
            output
                .get_mut(..self.width())?
                .copy_from_slice(self.row(y)?);
        }
        Some(())
    }

    pub(crate) fn row(self, y: usize) -> Option<&'a [T]> {
        if let Some(row) = y.checked_sub(self.origin_y())
            && row < self.storage_rows as usize
        {
            let start = row.checked_mul(self.stride())?;
            return self.samples.get(start..start.checked_add(self.width())?);
        }
        self.lower?.row(y)
    }

    pub(crate) const fn samples(self) -> &'a [T] {
        self.samples
    }

    #[cfg(test)]
    pub(crate) fn get(self, x: isize, y: isize) -> Option<i32> {
        let (x, y) = (usize::try_from(x).ok()?, usize::try_from(y).ok()?);
        if x >= self.width() || y >= self.frame_height() {
            return None;
        }
        self.row(y)
            .and_then(|row| row.get(x))
            .map(|value| i32::from(value.to_u16()))
    }
}

/// The deblocked planes one filter stripe reads.
///
/// The chain reads whole frame coordinates, so a stripe that reads from a
/// window of the deblocked frame reads exactly the same rows as one reading the
/// frame; a row outside the window is refused rather than aliased onto another.
#[derive(Clone, Copy)]
pub(crate) struct DeblockedPlanes<'a, T> {
    pub(crate) y: FramePlane<'a, T>,
    pub(crate) u: Option<FramePlane<'a, T>>,
    pub(crate) v: Option<FramePlane<'a, T>>,
}

#[cfg(test)]
impl<'a, T: ReconSample> DeblockedPlanes<'a, T> {
    /// Borrows a whole deblocked frame.
    pub(crate) fn frame(workspace: &'a CurrentFrameWorkspace<T>) -> Option<Self> {
        let has_chroma = !workspace.info().pixel_format().is_monochrome();
        Some(Self {
            y: FramePlane::new(workspace, PlaneId::Y)?,
            u: has_chroma
                .then(|| FramePlane::new(workspace, PlaneId::U))
                .flatten(),
            v: has_chroma
                .then(|| FramePlane::new(workspace, PlaneId::V))
                .flatten(),
        })
    }
}

fn take_plane_bufs<T: ReconSample>(
    mut samples: splot_recon::FramePlaneSamples<T>,
) -> [splot_recon::PlaneBuf<T>; 3] {
    [PlaneId::Y, PlaneId::U, PlaneId::V].map(|plane| samples.take(plane))
}

fn into_frame_samples<T: ReconSample>(
    [y, u, v]: [splot_recon::PlaneBuf<T>; 3],
) -> splot_recon::FramePlaneSamples<T> {
    splot_recon::FramePlaneSamples::new(y, Some(u), Some(v))
}

fn carry_overlap<T>(
    carry: &DeblockedWindow<T>,
    index: usize,
    size: (usize, usize),
    start: usize,
    limit: usize,
) -> Option<(usize, core::ops::Range<usize>)> {
    let (c_start, c_end) = carry.rows[index]
        .filter(|_| carry.sizes[index] == size && carry.strides[index] == size.0)?;
    let kept = c_end.min(limit);
    (c_start <= start && start < kept).then(|| {
        let width = size.0;
        (kept, (start - c_start) * width..(kept - c_start) * width)
    })
}

/// Only the inter-stripe overlap border rows (`margin` rows above and below
/// one filter stripe) saved during `FRONTIER` so out-of-order `FILTER` workers
/// can lazily materialize their full input window from the untouched interior
/// frame rows without holding full-stripe copies across all in-flight frames.
#[derive(Default)]
pub(crate) struct DeblockedFringes<T> {
    planes: [splot_recon::PlaneBuf<T>; 3],
    /// `(top_rows, bottom_rows)` stored back-to-back in `planes[index]`,
    /// or `None` when the plane is absent.
    counts: [Option<(usize, usize)>; 3],
    sizes: [(usize, usize); 3],
}

impl<T: ReconSample> DeblockedFringes<T> {
    pub(crate) fn from_samples(samples: splot_recon::FramePlaneSamples<T>) -> Self {
        Self {
            planes: take_plane_bufs(samples),
            ..Self::default()
        }
    }

    pub(crate) fn into_samples(self) -> splot_recon::FramePlaneSamples<T> {
        into_frame_samples(self.planes)
    }

    #[cfg(test)]
    pub(crate) fn plane_row_counts(&self, plane: PlaneId) -> Option<(usize, usize)> {
        self.counts[plane.index()]
    }

    /// Captures the `margin` rows above and below stripe `luma` (from `carry`
    /// above and `frame` below), updates `carry` with the trailing `margin`
    /// rows of this stripe for the next stripe, and releases rows up to
    /// `luma.1` for direct stripe filtering.
    pub(crate) fn capture_fringes(
        &mut self,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        carry: &mut DeblockedWindow<T>,
        luma: (usize, usize),
        margin: usize,
        read: [bool; 3],
        skip: [bool; 3],
    ) -> crate::Result<()> {
        let state = || crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState;
        let sub_y = usize::from(frame.info().pixel_format().subsampling_y());
        let storage_height = frame.info().storage_luma_size().height();
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let index = plane.index();
            self.counts[index] = None;
            let Some((width, height)) = frame.plane_size(plane) else {
                carry.rows[index] = None;
                continue;
            };
            let (p_start, p_end, win_start, win_end) =
                plane_stripe_bounds(luma, plane, sub_y, margin, height)?;
            let alloc = |_| stripe_alloc_error(plane, "filter stripe fringe");
            let samples = &mut self.planes[index];
            samples.clear();
            self.sizes[index] = (width, height);
            if !read[index] {
                carry.rows[index] = None;
                self.counts[index] = Some((0, 0));
                continue;
            }
            if !skip[index] {
                let top_rows = p_start - win_start;
                let bottom_rows = win_end - p_end;
                samples
                    .try_reserve_exact((top_rows + bottom_rows) * width)
                    .map_err(alloc)?;
                if top_rows > 0 {
                    let mut next = win_start;
                    if let Some((kept, rows)) =
                        carry_overlap(carry, index, (width, height), win_start, p_start)
                    {
                        samples.append_samples(carry.planes[index].get(rows).ok_or_else(state)?);
                        next = kept;
                    }
                    if next < p_start {
                        frame
                            .append_rows(plane, next, p_start, samples)
                            .ok_or_else(state)?;
                    }
                }
                if bottom_rows > 0 {
                    frame
                        .append_rows(plane, p_end, win_end, samples)
                        .ok_or_else(state)?;
                }
                self.counts[index] = Some((top_rows, bottom_rows));
            } else {
                self.counts[index] = Some((0, 0));
            }
            if luma.1 < storage_height {
                let next_carry_start = p_end.saturating_sub(margin);
                let overlap =
                    carry_overlap(carry, index, (width, height), next_carry_start, p_start);
                let carried = &mut carry.planes[index];
                let mut from = next_carry_start;
                if let Some((kept, rows)) = overlap {
                    let count = carried.get(rows.clone()).ok_or_else(state)?.len();
                    carried.copy_within(rows, 0);
                    carried.truncate(count);
                    from = kept;
                } else {
                    carried.clear();
                }
                carried
                    .try_reserve_exact((p_end - from) * width)
                    .map_err(alloc)?;
                if from < p_end {
                    frame
                        .append_rows(plane, from, p_end, carried)
                        .ok_or_else(state)?;
                }
                carry.rows[index] = Some((next_carry_start, p_end));
                carry.sizes[index] = (width, height);
                carry.strides[index] = width;
            } else {
                carry.rows[index] = None;
            }
        }
        frame
            .release_rows(luma.1)
            .then_some(())
            .ok_or_else(|| state().into())
    }
}

fn plane_stripe_bounds(
    luma: (usize, usize),
    plane: PlaneId,
    sub_y: usize,
    margin: usize,
    height: usize,
) -> crate::Result<(usize, usize, usize, usize)> {
    let state = || crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState;
    let shift = usize::from(plane != PlaneId::Y) * sub_y;
    let (win_start, win_end) = window_bounds(luma, shift, margin, height).map_err(|_| state())?;
    let p_start = luma.0 >> shift;
    let p_end = luma.1.div_ceil(1 << shift);
    if luma.0 >= luma.1 || p_start >= p_end || p_end > height {
        return Err(state().into());
    }
    Ok((p_start, p_end, win_start, win_end))
}

fn stripe_alloc_error(plane: PlaneId, context: &'static str) -> splot_recon::ReconError {
    splot_recon::ReconError::WorkspaceAllocationFailed { plane, context }
}

fn stripe_edge_gap(
    luma: (usize, usize),
    p_start: usize,
    win_start: usize,
    shift: usize,
    margin: usize,
    edges: bool,
) -> Option<(usize, usize)> {
    let block = 8 >> shift;
    let last = (luma.0 + (luma.1 - luma.0 - 1) / 8 * 8) >> shift;
    p_start
        .checked_add(block + margin)
        .zip(last.checked_sub(margin))
        .filter(|&(top_end, bottom_start)| edges && top_end <= bottom_start && win_start < top_end)
}

fn append_plane_rows<T: ReconSample>(
    plane: FramePlane<'_, T>,
    start: usize,
    end: usize,
    out: &mut splot_recon::PlaneBuf<T>,
) -> Option<()> {
    if start >= end {
        return Some(());
    }
    if let Some(contiguous) = plane.contiguous_rows(start, end) {
        out.append_samples(contiguous);
        return Some(());
    }
    if start >= plane.origin_y() && end <= plane.end_y() {
        let stride = plane.stride();
        let width = plane.width();
        let rows = end - start;
        let base = (start - plane.origin_y()).checked_mul(stride)?;
        let span = rows
            .checked_sub(1)?
            .checked_mul(stride)?
            .checked_add(width)?;
        let slice = plane.samples().get(base..base.checked_add(span)?)?;
        out.append_strided_rows(slice, stride, width);
        return Some(());
    }
    for y in start..end {
        out.append_samples(plane.row(y)?);
    }
    Some(())
}

/// One filter stripe's private copy of its deblocked input rows.
///
/// A stripe writes its output into the frame the deblock ran on, so it reads
/// its input from this copy; the rows above it come from the carry, because the
/// stripe above may already have overwritten them in the frame.
#[derive(Default)]
pub(crate) struct DeblockedWindow<T> {
    planes: [splot_recon::PlaneBuf<T>; 3],
    rows: [Option<(usize, usize)>; 3],
    sizes: [(usize, usize); 3],
    strides: [usize; 3],
    /// The rows a plane of edge rows leaves out: `(top_end, bottom_start)`.
    gaps: [Option<(usize, usize)>; 3],
}

impl<T: ReconSample> DeblockedWindow<T> {
    pub(crate) fn from_samples(samples: splot_recon::FramePlaneSamples<T>) -> Self {
        Self {
            planes: take_plane_bufs(samples),
            ..Self::default()
        }
    }

    pub(crate) fn into_samples(self) -> splot_recon::FramePlaneSamples<T> {
        into_frame_samples(self.planes)
    }

    /// Forgets the rows a previous frame left in this carry.
    pub(crate) fn clear(&mut self) {
        self.rows = [None; 3];
        self.gaps = [None; 3];
    }

    /// Lazily assembles this stripe's deblocked input window from the saved
    /// inter-stripe `fringes` and the untouched interior rows in `target`.
    #[expect(
        clippy::too_many_arguments,
        reason = "takes the stripe geometry, plane flags, and subsampling directly"
    )]
    pub(crate) fn materialize_from_fringes(
        &mut self,
        fringes: &DeblockedFringes<T>,
        target: &crate::pipeline::frame_progress::DirectStripeTarget<T>,
        luma: (usize, usize),
        margin: usize,
        read: [bool; 3],
        skip: [bool; 3],
        edges: [bool; 3],
        sub_y: usize,
    ) -> crate::Result<()> {
        let state = || crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let index = plane.index();
            self.rows[index] = None;
            self.gaps[index] = None;
            let Some((top_rows, bottom_rows)) = fringes.counts[index] else {
                continue;
            };
            let (width, height) = fringes.sizes[index];
            let shift = usize::from(plane != PlaneId::Y) * sub_y;
            let (p_start, p_end, win_start, win_end) =
                plane_stripe_bounds(luma, plane, sub_y, margin, height)?;
            let samples = &mut self.planes[index];
            samples.clear();
            self.sizes[index] = (width, height);
            self.strides[index] = width;
            if !read[index] || skip[index] {
                self.rows[index] = Some((win_start, win_start));
                continue;
            }
            if top_rows != p_start - win_start || bottom_rows != win_end - p_end {
                return Err(state().into());
            }
            let plane_target = target.get(plane).ok_or_else(state)?;
            if !plane_target.holds_deblocked()
                || plane_target.width() != width
                || plane_target.frame_height() != height
                || plane_target.origin_y() != p_start
                || plane_target.end_y() != Some(p_end)
            {
                return Err(state().into());
            }
            let gap = stripe_edge_gap(luma, p_start, win_start, shift, margin, edges[index]);
            let total_rows = match gap {
                Some((top_end, bottom_start)) => (top_end - win_start) + (win_end - bottom_start),
                None => win_end - win_start,
            };
            let alloc = |_| stripe_alloc_error(plane, "filter stripe window");
            samples
                .try_reserve_exact(total_rows * width)
                .map_err(alloc)?;
            let fringe_buf = &fringes.planes[index];
            let top_len = top_rows * width;
            let bottom_len = bottom_rows * width;
            let top_samples = fringe_buf.get(..top_len).ok_or_else(state)?;
            let bottom_samples = fringe_buf
                .get(top_len..top_len + bottom_len)
                .ok_or_else(state)?;
            let target_plane = plane_target.rows().ok_or_else(state)?;
            samples.append_samples(top_samples);
            match gap {
                Some((top_end, bottom_start)) => {
                    append_plane_rows(target_plane, p_start, top_end, samples).ok_or_else(state)?;
                    append_plane_rows(target_plane, bottom_start, p_end, samples)
                        .ok_or_else(state)?;
                }
                None => {
                    append_plane_rows(target_plane, p_start, p_end, samples).ok_or_else(state)?;
                }
            }
            samples.append_samples(bottom_samples);
            self.rows[index] = Some((win_start, win_end));
            self.gaps[index] = gap;
        }
        Ok(())
    }

    /// Fills one sequential inline stripe directly from `frame`, carrying any
    /// overlapping border rows in place via `copy_within` without an
    /// intermediate fringe copy or separate carry buffer, then releases rows up
    /// to `luma.1`.
    pub(crate) fn fill_inline(
        &mut self,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        luma: (usize, usize),
        margin: usize,
        read: [bool; 3],
        skip: [bool; 3],
        edges: [bool; 3],
    ) -> crate::Result<()> {
        let state = || crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState;
        let sub_y = usize::from(frame.info().pixel_format().subsampling_y());
        let storage_height = frame.info().storage_luma_size().height();
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let index = plane.index();
            let held = self.rows[index].take();
            let held_gap = self.gaps[index].take();
            let Some((width, height)) = frame.plane_size(plane) else {
                continue;
            };
            let stride = frame.plane_stride(plane).ok_or_else(state)?;
            let shift = usize::from(plane != PlaneId::Y) * sub_y;
            let (p_start, p_end, win_start, win_end) =
                plane_stripe_bounds(luma, plane, sub_y, margin, height)?;
            let held = held
                .filter(|_| self.sizes[index] == (width, height) && self.strides[index] == stride);
            let samples = &mut self.planes[index];
            self.sizes[index] = (width, height);
            self.strides[index] = stride;
            let alloc = |_| stripe_alloc_error(plane, "filter stripe window");
            if !read[index] || (skip[index] && luma.1 >= storage_height) {
                samples.clear();
                self.rows[index] = Some((win_start, win_start));
                continue;
            }
            let (start, end, gap) = if skip[index] {
                (p_end.saturating_sub(margin).max(win_start), p_end, None)
            } else {
                (
                    win_start,
                    win_end,
                    stripe_edge_gap(luma, p_start, win_start, shift, margin, edges[index]),
                )
            };
            let (top_end, bottom_start) = gap.unwrap_or((end, end));
            let total_rows = (top_end - start) + (end - bottom_start);
            let mut next = start;
            if let Some((h_start, h_end)) = held
                && h_start <= start
                && start < h_end
                && held_gap.is_none_or(|(_, bs)| bs <= start)
            {
                let skipped_prev = held_gap.map_or(0, |(te, bs)| bs - te);
                let kept = h_end.min(top_end);
                if start < kept {
                    let rows = (start - h_start - skipped_prev) * stride
                        ..(kept - h_start - skipped_prev) * stride;
                    let count = samples.get(rows.clone()).ok_or_else(state)?.len();
                    samples.copy_within(rows, 0);
                    samples.truncate(count);
                    next = kept;
                } else {
                    samples.clear();
                }
            } else {
                samples.clear();
            }
            samples
                .try_reserve_exact((total_rows * stride).saturating_sub(samples.len()))
                .map_err(alloc)?;
            if next < top_end {
                frame
                    .append_rows_with_stride(plane, next, top_end, true, samples)
                    .ok_or_else(state)?;
            }
            if bottom_start < end {
                frame
                    .append_rows_with_stride(plane, bottom_start, end, true, samples)
                    .ok_or_else(state)?;
            }
            self.rows[index] = Some((start, end));
            self.gaps[index] = gap;
        }
        frame
            .release_rows(luma.1)
            .then_some(())
            .ok_or_else(|| state().into())
    }

    #[cfg(test)]
    pub(crate) fn fill(
        &mut self,
        frame: &mut crate::pipeline::frame_progress::FrontierRows<T>,
        carry: &mut Self,
        luma: (usize, usize),
        margin: usize,
    ) -> crate::Result<()> {
        let state = || crate::DecodeHeaderStateError::InvalidLoopRestorationFilterState;
        let sub_y = usize::from(frame.info().pixel_format().subsampling_y());
        let mut interior: [splot_recon::PlaneBuf<T>; 3] = Default::default();
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let Some((_, height)) = frame.plane_size(plane) else {
                continue;
            };
            let shift = usize::from(plane != PlaneId::Y) * sub_y;
            let (p_start, p_end) = (luma.0 >> shift, luma.1.div_ceil(1 << shift));
            if luma.0 >= luma.1 || p_start >= p_end || p_end > height {
                return Err(state().into());
            }
            frame
                .append_rows(plane, p_start, p_end, &mut interior[plane.index()])
                .ok_or_else(state)?;
        }
        let mut fringes = DeblockedFringes::default();
        fringes.capture_fringes(frame, carry, luma, margin, [true; 3], [false; 3])?;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let index = plane.index();
            self.rows[index] = None;
            self.gaps[index] = None;
            let Some((top_rows, bottom_rows)) = fringes.counts[index] else {
                continue;
            };
            let (width, height) = fringes.sizes[index];
            let shift = usize::from(plane != PlaneId::Y) * sub_y;
            let (win_start, win_end) =
                window_bounds(luma, shift, margin, height).map_err(|_| state())?;
            let samples = &mut self.planes[index];
            samples.clear();
            let top_len = top_rows * width;
            let bottom_len = bottom_rows * width;
            let buf = &fringes.planes[index];
            samples.append_samples(buf.get(..top_len).ok_or_else(state)?);
            samples.append_samples(&interior[index]);
            samples.append_samples(buf.get(top_len..top_len + bottom_len).ok_or_else(state)?);
            self.rows[index] = Some((win_start, win_end));
            self.sizes[index] = (width, height);
            self.strides[index] = width;
        }
        Ok(())
    }

    pub(crate) fn planes(&self) -> Option<DeblockedPlanes<'_, T>> {
        let plane = |index: usize| {
            let (start, end) = self.rows[index]?;
            let (width, height) = self.sizes[index];
            let stride = self.strides[index].max(width);
            let end = self.gaps[index].map_or(end, |(top_end, _)| top_end);
            FramePlane::strided(
                &self.planes[index],
                (width, height),
                stride,
                start,
                end - start,
            )
        };
        Some(DeblockedPlanes {
            y: plane(PlaneId::Y.index())?,
            u: plane(PlaneId::U.index()),
            v: plane(PlaneId::V.index()),
        })
    }

    /// The rows the last CDEF block row of a plane of edge rows reads.
    pub(crate) fn lower(&self, plane: PlaneId) -> Option<FramePlane<'_, T>> {
        let index = plane.index();
        let ((start, end), (top_end, bottom_start)) = self.rows[index].zip(self.gaps[index])?;
        let (width, height) = self.sizes[index];
        let stride = self.strides[index].max(width);
        let samples = self.planes[index].get((top_end - start) * stride..)?;
        FramePlane::strided(
            samples,
            (width, height),
            stride,
            bottom_start,
            end - bottom_start,
        )
    }
}

fn window_bounds(
    range: (usize, usize),
    shift: usize,
    margin: usize,
    height: usize,
) -> Result<(usize, usize), StripeCopyError> {
    let scale = 1usize
        .checked_shl(u32::try_from(shift).map_err(|_| StripeCopyError::Geometry)?)
        .ok_or(StripeCopyError::Geometry)?;
    let start = (range.0 >> shift).saturating_sub(margin);
    let end = range
        .1
        .div_ceil(scale)
        .checked_add(margin)
        .ok_or(StripeCopyError::Geometry)?
        .min(height);
    (start < end && end <= height)
        .then_some((start, end))
        .ok_or(StripeCopyError::Geometry)
}

enum StripeOwner<T: ReconSample> {
    Owned(Vec<T>),
    Direct(
        #[expect(dead_code, reason = "keeps the leased stripe region alive")] DirectPlaneTarget<T>,
    ),
}

struct StripeSamples<T: ReconSample> {
    samples: core::ptr::NonNull<[T]>,
    owner: StripeOwner<T>,
}

// SAFETY: the `Send` owner keeps the cached pointer's allocation alive.
unsafe impl<T: ReconSample> Send for StripeSamples<T> {}

impl<T: ReconSample> Drop for StripeSamples<T> {
    fn drop(&mut self) {
        if let StripeOwner::Owned(buffer) = &mut self.owner {
            give_stripe_sample_buffer(core::mem::take(buffer));
        }
    }
}

impl<T: ReconSample> StripeSamples<T> {
    fn owned(mut samples: Vec<T>) -> Self {
        let pointer = core::ptr::NonNull::from(samples.as_mut_slice());
        Self {
            samples: pointer,
            owner: StripeOwner::Owned(samples),
        }
    }

    fn direct(mut target: DirectPlaneTarget<T>) -> Self {
        let pointer = core::ptr::NonNull::from(target.samples_mut());
        Self {
            samples: pointer,
            owner: StripeOwner::Direct(target),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[T] {
        unsafe {
            // SAFETY: the owner stays alive and cannot reallocate.
            self.samples.as_ref()
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [T] {
        unsafe {
            // SAFETY: the owner and this borrow are both exclusive.
            self.samples.as_mut()
        }
    }
}

type DirectPlaneTarget<T> = crate::pipeline::frame_progress::DirectPlaneTarget<T>;

/// One plane's rows of a filter stripe: a pooled private buffer, or the
/// stripe's own region of the published frame.
pub struct StripePlane<T: ReconSample> {
    width: usize,
    stride: usize,
    frame_height: usize,
    origin_y: usize,
    samples: StripeSamples<T>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StripeInitialization {
    CopyAll,
    /// The caller proves every destination sample is written, or already holds
    /// its source sample, before publication.
    FullyOverwritten,
    /// The caller copies from the source every destination sample that its
    /// filter may not write, before publication.
    Partial,
}

impl<T: ReconSample> StripePlane<T> {
    pub fn from_samples(
        width: usize,
        frame_height: usize,
        origin_y: usize,
        samples: Vec<T>,
    ) -> Option<Self> {
        if width == 0 || !samples.len().is_multiple_of(width) {
            return None;
        }
        let height = samples.len() / width;
        if origin_y.checked_add(height)? > frame_height {
            return None;
        }
        Some(Self {
            width,
            stride: width,
            frame_height,
            origin_y,
            samples: StripeSamples::owned(samples),
        })
    }

    /// The target as a stripe plane, for a stripe whose target already holds
    /// the rows it starts from.
    pub(crate) fn from_target(target: DirectPlaneTarget<T>) -> Self {
        Self {
            width: target.width(),
            stride: target.stride(),
            frame_height: target.frame_height(),
            origin_y: target.origin_y(),
            samples: StripeSamples::direct(target),
        }
    }

    pub(crate) fn preflight_copy_from_into(
        source: FramePlane<'_, T>,
        origin_y: usize,
        end_y: usize,
        target: Option<&DirectPlaneTarget<T>>,
        initialization: StripeInitialization,
    ) -> Result<(), StripeCopyError> {
        let geometry = StripeCopyError::Geometry;
        if origin_y > end_y || end_y > source.frame_height() {
            return Err(geometry);
        }
        match target {
            Some(target) => (target.width() == source.width()
                && target.frame_height() == source.frame_height()
                && target.origin_y() == origin_y
                && target.end_y() == Some(end_y))
            .then_some(())
            .ok_or(geometry),
            None if initialization == StripeInitialization::FullyOverwritten => Err(geometry),
            None => Ok(()),
        }
    }

    /// Rows `origin_y..end_y` of `source` in `target`, or in a pooled buffer
    /// without one; a `FullyOverwritten` target is not initialized.
    pub(crate) fn copy_from_into(
        source: FramePlane<'_, T>,
        origin_y: usize,
        end_y: usize,
        target: Option<DirectPlaneTarget<T>>,
        initialization: StripeInitialization,
    ) -> Result<Self, StripeCopyError> {
        Self::preflight_copy_from_into(source, origin_y, end_y, target.as_ref(), initialization)?;
        let mut output = if let Some(target) = target {
            Self::from_target(target)
        } else {
            let stride = source.stride();
            let sample_count = stride
                .checked_mul(end_y - origin_y)
                .ok_or(StripeCopyError::Geometry)?;
            Self {
                width: source.width(),
                stride,
                frame_height: source.frame_height(),
                origin_y,
                samples: StripeSamples::owned(take_stripe_sample_buffer(sample_count)?),
            }
        };
        if initialization == StripeInitialization::CopyAll {
            let stride = output.stride;
            source
                .copy_rows(origin_y, end_y, output.samples_mut(), stride)
                .ok_or(StripeCopyError::Geometry)?;
        }
        Ok(output)
    }

    pub(crate) fn copy_into(
        &self,
        target: Option<DirectPlaneTarget<T>>,
        initialization: StripeInitialization,
    ) -> Result<Self, StripeCopyError> {
        Self::copy_from_into(
            self.view()?,
            self.origin_y,
            self.end_y().ok_or(StripeCopyError::Geometry)?,
            target,
            initialization,
        )
    }

    /// These rows as a frame-plane view.
    pub(crate) fn view(&self) -> Result<FramePlane<'_, T>, StripeCopyError> {
        let end_y = self.end_y().ok_or(StripeCopyError::Geometry)?;
        let size = (self.width, self.frame_height);
        let rows = end_y - self.origin_y;
        FramePlane::strided(self.samples(), size, self.stride, self.origin_y, rows)
            .ok_or(StripeCopyError::Geometry)
    }

    pub(crate) const fn width(&self) -> usize {
        self.width
    }

    pub(crate) const fn frame_height(&self) -> usize {
        self.frame_height
    }

    pub(crate) const fn origin_y(&self) -> usize {
        self.origin_y
    }

    pub(crate) const fn stride(&self) -> usize {
        self.stride
    }

    pub(crate) fn end_y(&self) -> Option<usize> {
        self.origin_y
            .checked_add(self.samples().len().checked_div(self.stride)?)
    }

    #[inline]
    pub fn samples(&self) -> &[T] {
        self.samples.as_slice()
    }

    #[inline]
    pub(crate) fn samples_mut(&mut self) -> &mut [T] {
        self.samples.as_mut_slice()
    }

    #[inline]
    pub(crate) fn row(&self, y: usize) -> Option<&[T]> {
        let row = y.checked_sub(self.origin_y)?;
        let start = row.checked_mul(self.stride)?;
        self.samples().get(start..start.checked_add(self.width)?)
    }

    #[inline]
    pub(crate) fn row_mut(&mut self, y: usize) -> Option<&mut [T]> {
        let row = y.checked_sub(self.origin_y)?;
        let width = self.width;
        let start = row.checked_mul(self.stride)?;
        self.samples_mut().get_mut(start..start.checked_add(width)?)
    }

    #[inline]
    pub(crate) fn rect_mut(&mut self, rect: PlaneRect) -> Option<(&mut [T], usize)> {
        if rect.x().checked_add(rect.width())? > self.width {
            return None;
        }
        let (row, stride) = (rect.y().checked_sub(self.origin_y)?, self.stride);
        let start = row.checked_mul(stride)?.checked_add(rect.x())?;
        let end = rect
            .height()
            .checked_sub(1)?
            .checked_mul(stride)?
            .checked_add(start)?
            .checked_add(rect.width())?;
        Some((self.samples_mut().get_mut(start..end)?, stride))
    }

    /// Copies columns `x0..x1` of rows `y0..y1` from `source`.
    pub(crate) fn copy_columns_from(
        &mut self,
        source: FramePlane<'_, T>,
        (y0, y1): (usize, usize),
        (x0, x1): (usize, usize),
    ) -> Option<()> {
        let source = source.covering(y0, y1);
        if (x0, x1) == (0, self.width) {
            let start = y0.checked_sub(self.origin_y)?.checked_mul(self.stride)?;
            let stride = self.stride;
            return source.copy_rows(y0, y1, self.samples_mut().get_mut(start..)?, stride);
        }
        for y in y0..y1 {
            let row = source.row(y)?.get(x0..x1)?;
            self.row_mut(y)?.get_mut(x0..x1)?.copy_from_slice(row);
        }
        Some(())
    }

    pub(crate) const fn is_direct(&self) -> bool {
        matches!(self.samples.owner, StripeOwner::Direct(_))
    }
}

#[cfg(test)]
#[path = "source_tests.rs"]
mod tests;
