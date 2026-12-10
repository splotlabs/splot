// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Completion-backed decoded-frame handles and the frame-pipelining in-flight ring.

use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::Arc;

use splot_parallel::CompletionCell;
use splot_recon::{
    CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, ReconSample, SharedFrame,
};

use super::frame_engine::finish::WalkStage;
use super::frame_progress::{FrameProgress, PublishedFrame};
use super::frame_tasks::RowPools;
use super::{PipelineDecodedFrame, unsupported};
use crate::error::{DecodeError, Result};
use crate::filters::wienerns_lr::FrameFilterRecords;
use crate::prediction::inter::reference::HeldFrameSamples;
use parking_lot::Mutex;

enum SlotValue<T: ReconSample> {
    Ready(SharedFrame<T>),
    Failed,
}

impl<T: ReconSample> SlotValue<T> {
    const fn frame(&self) -> Option<&SharedFrame<T>> {
        match self {
            Self::Ready(frame) => Some(frame),
            Self::Failed => None,
        }
    }
}

/// An owned handle to one decoded reference frame and its known geometry.
pub struct RefFrameSlot<T: ReconSample> {
    cell: Arc<CompletionCell<SlotValue<T>>>,
    progress: Option<Arc<FrameProgress<T>>>,
    progressive: bool,
    aliased: bool,
    info: DecodedFrameInfo,
    shell: Option<splot_recon::SharedFrameShell<T>>,
}

impl<T: ReconSample> RefFrameSlot<T> {
    /// Wraps an already reconstructed frame in a settled handle.
    pub fn completed(frame: SharedFrame<T>) -> Self {
        let info = frame.get().info();
        Self {
            cell: Arc::new(CompletionCell::completed(SlotValue::Ready(frame))),
            progress: None,
            progressive: false,
            aliased: false,
            info,
            shell: None,
        }
    }
    pub(crate) fn pending_recycled(
        workspace: CurrentFrameWorkspace<T>,
        buffers: Option<&Arc<crate::support::decode_buffers::DecodeBuffers>>,
    ) -> Result<(Self, FrameSlotWriter<T>)> {
        let info = workspace.info();
        let cell = Arc::new(CompletionCell::new());
        let progress = Arc::new(FrameProgress::from_workspace(workspace, buffers)?);
        let writer = FrameSlotWriter {
            cell: Arc::clone(&cell),
            progress: Arc::clone(&progress),
            info,
            shell: None,
        };
        let slot = Self {
            cell,
            progress: Some(progress),
            progressive: true,
            aliased: false,
            info,
            shell: None,
        };
        Ok((slot, writer))
    }

    fn reuse_pending(
        mut self,
        workspace: CurrentFrameWorkspace<T>,
        buffers: &Arc<crate::support::decode_buffers::DecodeBuffers>,
    ) -> Result<(Self, FrameSlotWriter<T>)> {
        let info = workspace.info();
        let cell = Arc::get_mut(&mut self.cell)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        if let Some(progress) = self.progress.as_mut() {
            Arc::get_mut(progress)
                .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?
                .reset(workspace)?;
        } else {
            self.progress = Some(Arc::new(FrameProgress::from_workspace(
                workspace,
                Some(buffers),
            )?));
        }
        cell.reset();
        self.info = info;
        self.progressive = true;
        self.aliased = false;
        let progress = self
            .progress
            .as_ref()
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let writer = FrameSlotWriter {
            cell: Arc::clone(&self.cell),
            progress: Arc::clone(progress),
            info,
            shell: self.shell.take(),
        };
        Ok((self, writer))
    }

    fn reuse_completed(mut self, frame: SharedFrame<T>) -> Result<Self> {
        let cell = Arc::get_mut(&mut self.cell)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        cell.reset();
        self.info = frame.get().info();
        self.progressive = false;
        self.aliased = false;
        let _ = cell.set(SlotValue::Ready(frame));
        Ok(self)
    }

    fn can_reuse(&self) -> bool {
        self.is_sole_handle()
            && self
                .progress
                .as_ref()
                .is_none_or(|progress| Arc::strong_count(progress) == 1)
    }

    #[cfg(test)]
    pub(crate) fn pending(info: DecodedFrameInfo) -> Result<(Self, FrameSlotWriter<T>)> {
        Self::pending_recycled(
            CurrentFrameWorkspace::new_recycled_for_frame(
                info,
                splot_recon::KernelSelection::default(),
                &mut splot_recon::FramePlaneSamples::default(),
                true,
            )?,
            None,
        )
    }

    fn retire_frame(&mut self) -> Option<DecodedFrame<T>> {
        let cell = Arc::get_mut(&mut self.cell)?;
        let value = core::mem::replace(cell.get_mut()?, SlotValue::Failed);
        cell.reset();
        let SlotValue::Ready(frame) = value else {
            return None;
        };
        let (frame, shell) = frame.into_frame_and_shell()?;
        if shell.is_some() {
            self.shell = shell;
        }
        Some(frame)
    }

    pub(crate) fn is_sole_handle(&self) -> bool {
        Arc::strong_count(&self.cell) == 1
    }

    pub(crate) fn share(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            progress: self.progress.clone(),
            progressive: self.progressive,
            aliased: false,
            info: self.info,
            shell: None,
        }
    }

    fn alias(&self) -> Self {
        Self {
            cell: Arc::clone(&self.cell),
            progress: self.progress.clone(),
            progressive: self.progressive,
            aliased: true,
            info: self.info,
            shell: None,
        }
    }

    pub(crate) fn progress(&self) -> Option<&FrameProgress<T>> {
        self.progressive
            .then_some(self.progress.as_deref())
            .flatten()
    }

    pub(crate) fn hold_samples(&self) -> Option<HeldFrameSamples<'_, T>> {
        if let Some(frame) = self.try_frozen() {
            return Some(HeldFrameSamples::Settled(frame));
        }
        if let Some(published) = PublishedFrame::of_slot(self) {
            return Some(HeldFrameSamples::Filtering(published));
        }
        self.try_frozen().map(HeldFrameSamples::Settled)
    }

    pub(crate) fn try_frozen(&self) -> Option<&DecodedFrame<T>> {
        self.cell
            .get()
            .and_then(SlotValue::frame)
            .map(SharedFrame::get)
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.cell.is_set()
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.cell.is_set() && self.progress().is_none_or(FrameProgress::is_terminal)
    }

    pub(crate) const fn info(&self) -> DecodedFrameInfo {
        self.info
    }

    pub(crate) fn handle_count(&self) -> usize {
        self.cell
            .get()
            .and_then(SlotValue::frame)
            .map_or(1, SharedFrame::handle_count)
    }

    pub(crate) fn ready(&self) -> Result<SharedFrame<T>> {
        match self.cell.get() {
            Some(SlotValue::Ready(frame)) => Ok(frame.share()),
            Some(SlotValue::Failed) => Err(failed_slot()),
            None => Err(unsettled_slot()),
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_ready(&self) -> Result<SharedFrame<T>> {
        match self.cell.wait() {
            SlotValue::Ready(frame) => Ok(frame.share()),
            SlotValue::Failed => Err(failed_slot()),
        }
    }

    pub(crate) fn wait_settled(&self) -> Result<()> {
        let result = match self.cell.wait() {
            SlotValue::Ready(_) => Ok(()),
            SlotValue::Failed => Err(failed_slot()),
        };
        if let Some(progress) = self.progress() {
            progress.wait_terminal();
        }
        result
    }
}

/// The single publisher of one pending decoded-frame slot.
pub struct FrameSlotWriter<T: ReconSample> {
    cell: Arc<CompletionCell<SlotValue<T>>>,
    pub(super) progress: Arc<FrameProgress<T>>,
    info: DecodedFrameInfo,
    shell: Option<splot_recon::SharedFrameShell<T>>,
}

impl<T: ReconSample> FrameSlotWriter<T> {
    pub(crate) fn progress_handle(&self) -> Arc<FrameProgress<T>> {
        Arc::clone(&self.progress)
    }

    pub(crate) fn complete(mut self, frame: DecodedFrame<T>) {
        debug_assert_eq!(frame.info(), self.info);
        let frame = SharedFrame::new_in(self.shell.take(), frame);
        let _ = self.cell.set(SlotValue::Ready(frame));
        self.progress.publish_terminal(true);
    }
}

impl<T: ReconSample> Drop for FrameSlotWriter<T> {
    fn drop(&mut self) {
        let settled = self.cell.is_set();
        let _ = self.cell.set(SlotValue::Failed);
        if !settled {
            self.progress.publish_terminal(false);
        }
    }
}

pub(crate) enum PipelineFrameSlot {
    Eight(RefFrameSlot<u8>),
    Ten(RefFrameSlot<u16>),
}

impl PipelineFrameSlot {
    #[cfg(test)]
    pub(crate) fn completed(frame: PipelineDecodedFrame) -> Self {
        match frame {
            PipelineDecodedFrame::Eight(frame) => Self::Eight(RefFrameSlot::completed(frame)),
            PipelineDecodedFrame::Ten(frame) => Self::Ten(RefFrameSlot::completed(frame)),
        }
    }
    pub(super) fn can_reuse(&self) -> bool {
        match self {
            Self::Eight(slot) => slot.can_reuse(),
            Self::Ten(slot) => slot.can_reuse(),
        }
    }

    pub(crate) fn info(&self) -> DecodedFrameInfo {
        match self {
            Self::Eight(slot) => slot.info(),
            Self::Ten(slot) => slot.info(),
        }
    }

    pub(crate) fn eight(&self) -> Option<RefFrameSlot<u8>> {
        match self {
            Self::Eight(slot) => Some(slot.share()),
            Self::Ten(_) => None,
        }
    }

    pub(crate) fn ten(&self) -> Option<RefFrameSlot<u16>> {
        match self {
            Self::Ten(slot) => Some(slot.share()),
            Self::Eight(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_settled(&self) -> bool {
        match self {
            Self::Eight(slot) => slot.is_settled(),
            Self::Ten(slot) => slot.is_settled(),
        }
    }

    pub(crate) fn is_terminal(&self) -> bool {
        match self {
            Self::Eight(slot) => slot.is_terminal(),
            Self::Ten(slot) => slot.is_terminal(),
        }
    }

    pub(super) fn alias(&self) -> Self {
        match self {
            Self::Eight(slot) => Self::Eight(slot.alias()),
            Self::Ten(slot) => Self::Ten(slot.alias()),
        }
    }

    pub(crate) const fn is_alias(&self) -> bool {
        match self {
            Self::Eight(slot) => slot.aliased,
            Self::Ten(slot) => slot.aliased,
        }
    }

    pub(crate) fn shares_samples(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Eight(left), Self::Eight(right)) => {
                Arc::ptr_eq(&left.cell, &right.cell)
                    || left
                        .try_frozen()
                        .zip(right.try_frozen())
                        .is_some_and(|(left, right)| std::ptr::eq(left, right))
            }
            (Self::Ten(left), Self::Ten(right)) => {
                Arc::ptr_eq(&left.cell, &right.cell)
                    || left
                        .try_frozen()
                        .zip(right.try_frozen())
                        .is_some_and(|(left, right)| std::ptr::eq(left, right))
            }
            _ => false,
        }
    }

    pub(crate) fn handle_count(&self) -> usize {
        match self {
            Self::Eight(slot) => slot.handle_count(),
            Self::Ten(slot) => slot.handle_count(),
        }
    }

    pub(crate) fn is_sole_handle(&self) -> bool {
        match self {
            Self::Eight(slot) => slot.is_sole_handle(),
            Self::Ten(slot) => slot.is_sole_handle(),
        }
    }

    pub(crate) fn ready(&self) -> Result<PipelineDecodedFrame> {
        Ok(match self {
            Self::Eight(slot) => PipelineDecodedFrame::Eight(slot.ready()?),
            Self::Ten(slot) => PipelineDecodedFrame::Ten(slot.ready()?),
        })
    }

    #[cfg(feature = "block-evidence")]
    pub(crate) fn wait_ready(&self) -> Result<PipelineDecodedFrame> {
        self.wait_settled()?;
        self.ready()
    }

    pub(crate) fn wait_settled(&self) -> Result<()> {
        match self {
            Self::Eight(slot) => slot.wait_settled(),
            Self::Ten(slot) => slot.wait_settled(),
        }
    }
}

#[derive(Default)]
struct FinishOutcome {
    error: Option<DecodeError>,
    records: Option<FrameFilterRecords>,
}

type FinishReport = Arc<CompletionCell<Mutex<FinishOutcome>>>;

struct FinishReportWriter {
    cell: FinishReport,
    outcome: FinishOutcome,
}

impl Drop for FinishReportWriter {
    fn drop(&mut self) {
        let _ = self
            .cell
            .set(Mutex::new(core::mem::take(&mut self.outcome)));
    }
}

struct InflightEntry {
    frame_index: usize,
    slot: PipelineFrameSlot,
    report: FinishReport,
}

pub(crate) struct InflightRing {
    capacity: usize,
    entries: VecDeque<InflightEntry>,
    reports: Vec<FinishReport>,
    failure: Option<(usize, DecodeError)>,
    buffers: Arc<crate::support::decode_buffers::DecodeBuffers>,
}

pub(crate) trait SpareFramePlanes: ReconSample {
    fn take_slot(slot: PipelineFrameSlot) -> Option<RefFrameSlot<Self>>;
}

impl SpareFramePlanes for u8 {
    fn take_slot(slot: PipelineFrameSlot) -> Option<RefFrameSlot<Self>> {
        match slot {
            PipelineFrameSlot::Eight(slot) => Some(slot),
            PipelineFrameSlot::Ten(_) => None,
        }
    }
}

impl SpareFramePlanes for u16 {
    fn take_slot(slot: PipelineFrameSlot) -> Option<RefFrameSlot<Self>> {
        match slot {
            PipelineFrameSlot::Ten(slot) => Some(slot),
            PipelineFrameSlot::Eight(_) => None,
        }
    }
}

impl InflightRing {
    pub(crate) fn new(
        depth: NonZeroUsize,
        buffers: Arc<crate::support::decode_buffers::DecodeBuffers>,
        threads: usize,
    ) -> Self {
        Self {
            buffers,
            capacity: depth.get(),
            entries: VecDeque::with_capacity(depth.get()),
            reports: (0..depth.get().saturating_add(threads).saturating_add(1))
                .map(|_| Arc::new(CompletionCell::new()))
                .collect(),
            failure: None,
        }
    }

    fn reserve_report(&mut self) -> Result<FinishReport> {
        self.reports
            .iter_mut()
            .find_map(|cell| {
                Arc::get_mut(cell)?.reset();
                Some(Arc::clone(cell))
            })
            .ok_or_else(|| crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into())
    }

    pub(crate) fn keep_frame_planes(&mut self, mut slot: PipelineFrameSlot) -> PipelineFrameSlot {
        let pool = Some(self.buffers.planes());
        match &mut slot {
            PipelineFrameSlot::Eight(slot) => {
                if let Some(frame) = slot.retire_frame() {
                    frame.into_plane_samples().with_pool(pool).release();
                }
            }
            PipelineFrameSlot::Ten(slot) => {
                if let Some(frame) = slot.retire_frame() {
                    frame.into_plane_samples().with_pool(pool).release();
                }
            }
        }
        slot
    }

    #[cfg(test)]
    pub(crate) fn kernels(&self) -> splot_recon::KernelSelection {
        self.buffers.kernels()
    }

    pub(crate) fn planes(&self) -> &Arc<splot_recon::PlanePool> {
        self.buffers.planes()
    }

    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    pub(crate) fn holds(&self, frame_index: usize) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.frame_index == frame_index)
    }

    pub(crate) fn reserve(&mut self, pools: &mut RowPools) -> bool {
        let mut harvested = false;
        while self.entries.len() >= self.capacity && self.harvest_oldest(pools) {
            harvested = true;
        }
        harvested
    }

    pub(crate) fn harvest_all(&mut self, pools: &mut RowPools) {
        while self.harvest_oldest(pools) {}
    }

    pub(crate) fn take_failure(&mut self) -> Option<DecodeError> {
        self.failure.take().map(|(_, error)| error)
    }

    fn push(&mut self, entry: InflightEntry) {
        self.entries.push_back(entry);
    }
    pub(crate) fn harvest_oldest(&mut self, pools: &mut RowPools) -> bool {
        let Some(entry) = self.entries.pop_front() else {
            return false;
        };
        let report = entry.report.wait();
        let _ = entry.slot.wait_settled();
        let mut outcome = report.lock();
        if let Some(records) = outcome.records.take() {
            pools.recycle_frame_filter_records(&entry.slot, records);
        }
        let error = outcome.error.take();
        drop(outcome);
        if let Some(error) = error {
            self.note_failure(entry.frame_index, error);
        }
        true
    }

    fn note_failure(&mut self, frame_index: usize, error: DecodeError) {
        if self
            .failure
            .as_ref()
            .is_none_or(|(seen, _)| frame_index < *seen)
        {
            self.failure = Some((frame_index, error));
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn settle_walk_stage<T: super::frame_tasks::SplitSample>(
    backend: splot_core::simd::SimdBackend,
    stage: WalkStage<T>,
    erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
    rows: Option<&super::frame_tasks::DecoderRowScheduler>,
    pools: &mut super::frame_tasks::RowPools,
    ring: &mut InflightRing,
    frames: &mut super::FrameStore,
    frame_index: usize,
) -> Result<PipelineFrameSlot> {
    let walked = match stage {
        WalkStage::Complete(frame) => {
            let slot = match frames.take_retired()?.and_then(T::take_slot) {
                Some(mut slot) => {
                    let frame = SharedFrame::new_in(slot.shell.take(), frame);
                    slot.reuse_completed(frame)?
                }
                None => RefFrameSlot::completed(SharedFrame::new(frame)),
            };
            return Ok(erase(slot));
        }
        WalkStage::Pending(walked) => walked,
    };
    let mut walked = walked;
    let workspace = walked
        .take_workspace()
        .ok_or(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
    let (slot, pending) = reserve_slot(
        walked.info(),
        true,
        Some(workspace),
        erase,
        ring,
        frames,
        frame_index,
    )?;
    pools.push_finish(backend, rows, pending, walked)?;
    Ok(slot)
}

pub(crate) struct PendingFinish<T: ReconSample> {
    writer: FrameSlotWriter<T>,
    report: FinishReportWriter,
}

pub(crate) fn reserve_pending_slot<T: SpareFramePlanes>(
    info: DecodedFrameInfo,
    padded: bool,
    erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
    ring: &mut InflightRing,
    frames: &mut super::FrameStore,
    frame_index: usize,
) -> Result<(PipelineFrameSlot, PendingFinish<T>)> {
    reserve_slot(info, padded, None, erase, ring, frames, frame_index)
}

fn reserve_slot<T: SpareFramePlanes>(
    info: DecodedFrameInfo,
    padded: bool,
    workspace: Option<CurrentFrameWorkspace<T>>,
    erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
    ring: &mut InflightRing,
    frames: &mut super::FrameStore,
    frame_index: usize,
) -> Result<(PipelineFrameSlot, PendingFinish<T>)> {
    let report = ring.reserve_report()?;
    let buffers = Arc::clone(&ring.buffers);
    let workspace = match workspace {
        Some(workspace) => workspace,
        None => CurrentFrameWorkspace::new_recycled_for_frame(
            info,
            buffers.kernels(),
            &mut splot_recon::FramePlaneSamples::default().with_pool(Some(buffers.planes())),
            padded,
        )?,
    };
    let (slot, writer) = match frames.take_retired()?.and_then(T::take_slot) {
        Some(slot) => slot.reuse_pending(workspace, &buffers)?,
        None => RefFrameSlot::pending_recycled(workspace, Some(&buffers))?,
    };
    ring.push(InflightEntry {
        frame_index,
        slot: erase(slot.share()),
        report: Arc::clone(&report),
    });
    Ok((
        erase(slot),
        PendingFinish {
            writer,
            report: FinishReportWriter {
                cell: report,
                outcome: FinishOutcome::default(),
            },
        },
    ))
}

impl<T: ReconSample + Send + 'static> PendingFinish<T> {
    pub(crate) fn progress_handle(&self) -> Arc<FrameProgress<T>> {
        self.writer.progress_handle()
    }

    pub(crate) fn freeze_written(
        self,
        pass: impl FnOnce(&mut CurrentFrameWorkspace<T>) -> Result<()>,
    ) -> Result<()> {
        let Self { writer, report } = self;
        let progress = writer.progress_handle();
        progress.with_unpublished_workspace(pass)??;
        progress.freeze_workspace(writer)?;
        drop(report);
        Ok(())
    }

    pub(crate) fn run_owned_finish(
        self,
        filter: crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>,
    ) -> crate::filters::wienerns_lr::recon::OwnedFilterShell<T> {
        let Self { writer, mut report } = self;
        let (outcome, shell) = filter.finish(Some(writer));
        match outcome {
            Ok((_, records)) => {
                report.outcome.records = Some(records);
            }
            Err(error) => {
                report.outcome.error = Some(error);
            }
        }
        shell
    }

    pub(crate) fn fail(mut self, error: DecodeError) {
        self.report.outcome.error = Some(error);
    }
}

fn unsettled_slot() -> DecodeError {
    unsupported(
        "decoded_frame_samples_unavailable",
        None,
        "internal invariant violation: a decoded frame handle was read before its samples landed",
    )
}

fn failed_slot() -> DecodeError {
    unsupported(
        "decoded_frame_filter_phase_failed",
        None,
        "internal invariant violation: a decoded frame handle was read after its filter phase failed",
    )
}

#[cfg(test)]
#[path = "inflight_tests.rs"]
mod tests;
