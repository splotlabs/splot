// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Completion-backed decoded-frame handles and the frame-pipelining in-flight ring.

use core::num::NonZeroUsize;
use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use splot_parallel::CompletionCell;
use splot_recon::{
    CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, ReconSample, SharedFrame,
};

use super::frame_engine::finish::WalkStage;
use super::frame_progress::{FrameProgress, PublishedFrame};
use super::frame_tasks::RowPools;
use super::{PipelineDecodedFrame, unsupported};
use crate::error::{DecodeError, DecodeHeaderStateError, Result};
use crate::filters::wienerns_lr::FrameFilterRecords;
use crate::prediction::inter::reference::HeldFrameSamples;
use crate::support::decode_buffers::DecodeBuffers;

enum SlotValue<T: ReconSample> {
    Ready(SharedFrame<T>),
    Failed,
}
impl<T: ReconSample> SlotValue<T> {
    const fn frame(&self) -> Option<&SharedFrame<T>> {
        match self {
            Self::Ready(f) => Some(f),
            Self::Failed => None,
        }
    }
}

/// The driver resolves competing errors in serial order after earlier frames settle.
type FrameFailure = Box<dyn FnOnce(&mut RowPools) -> DecodeError + Send>;
type FinishReport = Arc<CompletionCell<Mutex<FinishOutcome>>>;

gen_structs! {
    /// An owned handle to one decoded reference frame and its known geometry.
    pub struct RefFrameSlot[T: ReconSample] {
        cell: Arc<CompletionCell<SlotValue<T>>>, progress: Option<Arc<FrameProgress<T>>>,
        progressive: bool, aliased: bool, info: DecodedFrameInfo,
        shell: Option<splot_recon::SharedFrameShell<T>>,
    }
    /// The single publisher of one pending decoded-frame slot.
    pub struct FrameSlotWriter[T: ReconSample] {
        cell: Arc<CompletionCell<SlotValue<T>>>, pub(super) progress: Arc<FrameProgress<T>>,
        info: DecodedFrameInfo, shell: Option<splot_recon::SharedFrameShell<T>>,
    }
    pub(crate) struct PendingFinish[T: ReconSample] { writer: FrameSlotWriter<T>, report: FinishReportWriter }
}

pub_enums! {
    pub(crate) enum PipelineFrameSlot { Eight(RefFrameSlot<u8>), Ten(RefFrameSlot<u16>) }
}

pub_structs! {
    #[derive(Default)]
    struct FinishOutcome { error: Option<FrameFailure>, records: Option<FrameFilterRecords> }
    struct FinishReportWriter { cell: FinishReport, outcome: FinishOutcome }
    struct InflightEntry { frame_index: usize, slot: PipelineFrameSlot, report: FinishReport }
    pub(crate) struct InflightRing {
        capacity: usize, entries: VecDeque<InflightEntry>, reports: Vec<FinishReport>,
        failure: Option<(usize, DecodeError)>, buffers: Arc<DecodeBuffers>,
    }
}

macro_rules! dispatch_slot {
    ($self:expr, |$slot:ident| $body:expr) => {
        match $self {
            PipelineFrameSlot::Eight($slot) => $body,
            PipelineFrameSlot::Ten($slot) => $body,
        }
    };
}

impl<T: ReconSample> RefFrameSlot<T> {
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
    #[cfg(test)]
    pub(crate) fn wait_ready(&self) -> Result<SharedFrame<T>> {
        match self.cell.wait() {
            SlotValue::Ready(f) => Ok(f.share()),
            SlotValue::Failed => Err(failed_slot()),
        }
    }

    def_fns! {
        /// Wraps an already reconstructed frame in a settled handle.
        pub fn completed(frame: SharedFrame<T>) -> Self => {
            let info = frame.get().info();
            Self { cell: Arc::new(CompletionCell::completed(SlotValue::Ready(frame))), progress: None, progressive: false, aliased: false, info, shell: None }
        };
        pub(crate) fn pending_recycled(ws: CurrentFrameWorkspace<T>, buffers: Option<&Arc<DecodeBuffers>>) -> Result<(Self, FrameSlotWriter<T>)> => {
            let (info, cell, progress) = (ws.info(), Arc::new(CompletionCell::new()), Arc::new(FrameProgress::from_workspace(ws, buffers)?));
            let writer = FrameSlotWriter { cell: Arc::clone(&cell), progress: Arc::clone(&progress), info, shell: None };
            Ok((Self { cell, progress: Some(progress), progressive: true, aliased: false, info, shell: None }, writer))
        };
        fn reuse_pending(mut self, ws: CurrentFrameWorkspace<T>, buffers: &Arc<DecodeBuffers>) -> Result<(Self, FrameSlotWriter<T>)> => {
            let info = ws.info();
            let cell = Arc::get_mut(&mut self.cell).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            if let Some(p) = self.progress.as_mut() {
                Arc::get_mut(p).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?.reset(ws)?;
            } else {
                self.progress = Some(Arc::new(FrameProgress::from_workspace(ws, Some(buffers))?));
            }
            cell.reset();
            self.info = info; self.progressive = true; self.aliased = false;
            let progress = self.progress.as_ref().ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            let writer = FrameSlotWriter { cell: Arc::clone(&self.cell), progress: Arc::clone(progress), info, shell: self.shell.take() };
            Ok((self, writer))
        };
        fn reuse_completed(mut self, frame: SharedFrame<T>) -> Result<Self> => {
            let cell = Arc::get_mut(&mut self.cell).ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
            cell.reset();
            self.info = frame.get().info(); self.progressive = false; self.aliased = false;
            let _ = cell.set(SlotValue::Ready(frame));
            Ok(self)
        };
        fn can_reuse(&self) -> bool => self.is_sole_handle() && self.progress.as_ref().is_none_or(|p| Arc::strong_count(p) == 1);
        fn retire_frame(&mut self) -> Option<DecodedFrame<T>> => {
            let cell = Arc::get_mut(&mut self.cell)?;
            let val = core::mem::replace(cell.get_mut()?, SlotValue::Failed);
            cell.reset();
            let SlotValue::Ready(frame) = val else { return None };
            let (frame, shell) = frame.into_frame_and_shell()?;
            if shell.is_some() { self.shell = shell; }
            Some(frame)
        };
        pub(crate) fn is_sole_handle(&self) -> bool => Arc::strong_count(&self.cell) == 1;
        pub(crate) fn share(&self) -> Self => Self { cell: Arc::clone(&self.cell), progress: self.progress.clone(), progressive: self.progressive, aliased: false, info: self.info, shell: None };
        fn alias(&self) -> Self => Self { aliased: true, ..self.share() };
        pub(crate) fn progress(&self) -> Option<&FrameProgress<T>> => self.progressive.then_some(self.progress.as_deref()).flatten();
        pub(crate) fn hold_samples(&self) -> Option<HeldFrameSamples<'_, T>> => {
            if let Some(f) = self.try_frozen() { return Some(HeldFrameSamples::Settled(f)); }
            if let Some(p) = PublishedFrame::of_slot(self) { return Some(HeldFrameSamples::Filtering(p)); }
            self.try_frozen().map(HeldFrameSamples::Settled)
        };
        pub(crate) fn try_frozen(&self) -> Option<&DecodedFrame<T>> => self.cell.get().and_then(SlotValue::frame).map(SharedFrame::get);
        pub(crate) fn is_settled(&self) -> bool => self.cell.is_set();
        pub(crate) fn is_terminal(&self) -> bool => self.cell.is_set() && self.progress().is_none_or(FrameProgress::is_terminal);
        pub(crate) const fn info(&self) -> DecodedFrameInfo => self.info;
        pub(crate) fn handle_count(&self) -> usize => self.cell.get().and_then(SlotValue::frame).map_or(1, SharedFrame::handle_count);
        pub(crate) fn ready(&self) -> Result<SharedFrame<T>> => match self.cell.get() {
            Some(SlotValue::Ready(f)) => Ok(f.share()),
            Some(SlotValue::Failed) => Err(failed_slot()),
            None => Err(unsettled_slot()),
        };
        pub(crate) fn wait_settled(&self) -> Result<()> => {
            let res = match self.cell.wait() { SlotValue::Ready(_) => Ok(()), SlotValue::Failed => Err(failed_slot()) };
            if let Some(p) = self.progress() { p.wait_terminal(); }
            res
        };
    }
}

impl<T: ReconSample> FrameSlotWriter<T> {
    def_fns! {
        pub(crate) fn progress_handle(&self) -> Arc<FrameProgress<T>> => Arc::clone(&self.progress);
        pub(crate) fn complete(mut self, frame: DecodedFrame<T>) => {
            debug_assert_eq!(frame.info(), self.info);
            let _ = self.cell.set(SlotValue::Ready(SharedFrame::new_in(self.shell.take(), frame)));
            self.progress.publish_terminal(true);
        };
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

impl PipelineFrameSlot {
    #[cfg(test)]
    pub(crate) fn completed(frame: PipelineDecodedFrame) -> Self {
        match frame {
            PipelineDecodedFrame::Eight(f) => Self::Eight(RefFrameSlot::completed(f)),
            PipelineDecodedFrame::Ten(f) => Self::Ten(RefFrameSlot::completed(f)),
        }
    }
    #[cfg(test)]
    pub(crate) fn is_settled(&self) -> bool {
        dispatch_slot!(self, |s| s.is_settled())
    }

    def_fns! {
        pub(super) fn can_reuse(&self) -> bool => dispatch_slot!(self, |s| s.can_reuse());
        pub(crate) fn info(&self) -> DecodedFrameInfo => dispatch_slot!(self, |s| s.info());
        pub(crate) fn eight(&self) -> Option<RefFrameSlot<u8>> => match self { Self::Eight(s) => Some(s.share()), Self::Ten(_) => None };
        pub(crate) fn ten(&self) -> Option<RefFrameSlot<u16>> => match self { Self::Ten(s) => Some(s.share()), Self::Eight(_) => None };
        pub(crate) fn is_terminal(&self) -> bool => dispatch_slot!(self, |s| s.is_terminal());
        pub(super) fn alias(&self) -> Self => match self { Self::Eight(s) => Self::Eight(s.alias()), Self::Ten(s) => Self::Ten(s.alias()) };
        pub(crate) const fn is_alias(&self) -> bool => dispatch_slot!(self, |s| s.aliased);
        pub(crate) fn shares_samples(&self, other: &Self) -> bool => {
            fn same<T: ReconSample>(lhs: &RefFrameSlot<T>, rhs: &RefFrameSlot<T>) -> bool {
                Arc::ptr_eq(&lhs.cell, &rhs.cell) || lhs.try_frozen().zip(rhs.try_frozen()).is_some_and(|(a, b)| std::ptr::eq(a, b))
            }
            match (self, other) { (Self::Eight(a), Self::Eight(b)) => same(a, b), (Self::Ten(a), Self::Ten(b)) => same(a, b), _ => false }
        };
        pub(crate) fn handle_count(&self) -> usize => dispatch_slot!(self, |s| s.handle_count());
        pub(crate) fn is_sole_handle(&self) -> bool => dispatch_slot!(self, |s| s.is_sole_handle());
        pub(crate) fn ready(&self) -> Result<PipelineDecodedFrame> => Ok(match self {
            Self::Eight(s) => PipelineDecodedFrame::Eight(s.ready()?),
            Self::Ten(s) => PipelineDecodedFrame::Ten(s.ready()?),
        });
        #[cfg(feature = "block-evidence")]
        pub(crate) fn wait_ready(&self) -> Result<PipelineDecodedFrame> => { self.wait_settled()?; self.ready() };
        pub(crate) fn wait_settled(&self) -> Result<()> => dispatch_slot!(self, |s| s.wait_settled());
    }
}

impl Drop for FinishReportWriter {
    fn drop(&mut self) {
        let _ = self
            .cell
            .set(Mutex::new(core::mem::take(&mut self.outcome)));
    }
}

pub(crate) trait SpareFramePlanes: ReconSample {
    fn take_slot(slot: PipelineFrameSlot) -> Option<RefFrameSlot<Self>>;
}
macro_rules! impl_spare_planes {
    ($ty:ty, $var:ident) => {
        impl SpareFramePlanes for $ty {
            fn take_slot(slot: PipelineFrameSlot) -> Option<RefFrameSlot<Self>> {
                match slot {
                    PipelineFrameSlot::$var(s) => Some(s),
                    _ => None,
                }
            }
        }
    };
}
impl_spare_planes!(u8, Eight);
impl_spare_planes!(u16, Ten);

impl InflightRing {
    #[cfg(test)]
    pub(crate) fn kernels(&self) -> splot_recon::KernelSelection {
        self.buffers.kernels()
    }

    def_fns! {
        pub(crate) fn new(depth: NonZeroUsize, buffers: Arc<DecodeBuffers>, threads: usize) -> Self => Self {
            buffers, capacity: depth.get(), entries: VecDeque::with_capacity(depth.get()),
            reports: (0..depth.get().saturating_add(threads).saturating_add(1)).map(|_| Arc::new(CompletionCell::new())).collect(),
            failure: None,
        };
        fn reserve_report(&mut self) -> Result<FinishReport> => self.reports.iter_mut()
            .find_map(|c| { Arc::get_mut(c)?.reset(); Some(Arc::clone(c)) })
            .ok_or_else(|| DecodeHeaderStateError::InvalidInterTileSchedulingState.into());
        pub(crate) fn keep_frame_planes(&self, mut slot: PipelineFrameSlot) -> PipelineFrameSlot => {
            let pool = Some(self.buffers.planes());
            dispatch_slot!(&mut slot, |s| if let Some(f) = s.retire_frame() { f.into_plane_samples().with_pool(pool).release(); });
            slot
        };
        pub(crate) fn planes(&self) -> &Arc<splot_recon::PlanePool> => self.buffers.planes();
        pub(crate) const fn capacity(&self) -> usize => self.capacity;
        pub(crate) fn holds(&self, fidx: usize) -> bool => self.entries.iter().any(|e| e.frame_index == fidx);
        pub(crate) fn reserve(&mut self, pools: &mut RowPools) -> bool => {
            let mut harvested = false;
            while self.entries.len() >= self.capacity && self.harvest_oldest(pools) { harvested = true; }
            harvested
        };
        pub(crate) fn harvest_all(&mut self, pools: &mut RowPools) => { while self.harvest_oldest(pools) {} };
        pub(crate) fn take_failure(&mut self) -> Option<DecodeError> => self.failure.take().map(|(_, err)| err);
        fn push(&mut self, entry: InflightEntry) => self.entries.push_back(entry);
        pub(crate) fn harvest_oldest(&mut self, pools: &mut RowPools) -> bool => {
            let Some(entry) = self.entries.pop_front() else { return false };
            let report = entry.report.wait();
            let _ = entry.slot.wait_settled();
            let mut outcome = report.lock();
            if let Some(rec) = outcome.records.take() { pools.recycle_frame_filter_records(&entry.slot, rec); }
            let err = outcome.error.take();
            drop(outcome);
            if let Some(err) = err && self.failure.as_ref().is_none_or(|(seen, _)| entry.frame_index < *seen) {
                self.failure = Some((entry.frame_index, err(pools)));
            }
            true
        };
    }
}

impl<T: ReconSample + Send + 'static> PendingFinish<T> {
    def_fns! {
        pub(crate) fn progress_handle(&self) -> Arc<FrameProgress<T>> => self.writer.progress_handle();
        pub(crate) fn freeze_written(self, pass: impl FnOnce(&mut CurrentFrameWorkspace<T>) -> Result<()>) => {
            let Self { writer, mut report } = self;
            let progress = writer.progress_handle();
            let out = progress.with_unpublished_workspace(pass).flatten().and_then(|()| progress.freeze_workspace(writer));
            if let Err(err) = out { report.outcome.error = Some(Box::new(move |_| err)); }
        };
        pub(crate) fn run_owned_finish(self, flt: crate::filters::wienerns_lr::recon::OwnedFilterFinish<T>) -> crate::filters::wienerns_lr::recon::OwnedFilterShell<T> => {
            let Self { writer, mut report } = self;
            let (out, shell) = flt.finish(Some(writer));
            match out { Ok((_, rec)) => report.outcome.records = Some(rec), Err(err) => report.outcome.error = Some(Box::new(move |_| err)) }
            shell
        };
        pub(crate) fn fail(self, err: DecodeError) => self.fail_with(Box::new(move |_| err));
        pub(super) fn fail_with(mut self, error: FrameFailure) => { self.report.outcome.error = Some(error); };
    }
}

def_fns! {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn settle_walk_stage[T: super::frame_tasks::SplitSample](
        be: splot_core::simd::SimdBackend, stage: WalkStage<T>, erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
        rows: Option<&super::frame_tasks::DecoderRowScheduler>, pools: &mut RowPools, ring: &mut InflightRing,
        frames: &mut super::FrameStore, fidx: usize,
        #[cfg(feature = "block-evidence")] timer: Option<crate::block_evidence::timing::FrameTimer>,
    ) -> Result<PipelineFrameSlot> => {
        let mut walked = match stage {
            WalkStage::Complete(frame) => {
                let slot = match frames.take_retired()?.and_then(T::take_slot) {
                    Some(mut slot) => { let f = SharedFrame::new_in(slot.shell.take(), frame); slot.reuse_completed(f)? }
                    None => RefFrameSlot::completed(SharedFrame::new(frame)),
                };
                return Ok(erase(slot));
            }
            WalkStage::Pending(w) => w,
        };
        let ws = walked.take_workspace().ok_or(DecodeHeaderStateError::InvalidInterTileSchedulingState)?;
        let (slot, pending) = reserve_slot(walked.info(), true, Some(ws), erase, ring, frames, fidx)?;
        pools.push_finish(be, rows, pending, walked, #[cfg(feature = "block-evidence")] timer);
        Ok(slot)
    };
    pub(crate) fn reserve_pending_slot[T: SpareFramePlanes](
        info: DecodedFrameInfo, padded: bool, erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot,
        ring: &mut InflightRing, frames: &mut super::FrameStore, fidx: usize,
    ) -> Result<(PipelineFrameSlot, PendingFinish<T>)> => reserve_slot(info, padded, None, erase, ring, frames, fidx);
    fn reserve_slot[T: SpareFramePlanes](
        info: DecodedFrameInfo, padded: bool, ws: Option<CurrentFrameWorkspace<T>>,
        erase: fn(RefFrameSlot<T>) -> PipelineFrameSlot, ring: &mut InflightRing, frames: &mut super::FrameStore, fidx: usize,
    ) -> Result<(PipelineFrameSlot, PendingFinish<T>)> => {
        let (report, buffers) = (ring.reserve_report()?, Arc::clone(&ring.buffers));
        let ws = match ws {
            Some(ws) => ws,
            None => CurrentFrameWorkspace::new_recycled_for_frame(
                info, buffers.kernels(), &mut splot_recon::FramePlaneSamples::default().with_pool(Some(buffers.planes())), padded,
            )?,
        };
        let (slot, writer) = match frames.take_retired()?.and_then(T::take_slot) {
            Some(slot) => slot.reuse_pending(ws, &buffers)?,
            None => RefFrameSlot::pending_recycled(ws, Some(&buffers))?,
        };
        ring.push(InflightEntry { frame_index: fidx, slot: erase(slot.share()), report: Arc::clone(&report) });
        Ok((erase(slot), PendingFinish { writer, report: FinishReportWriter { cell: report, outcome: FinishOutcome::default() } }))
    };
    fn unsettled_slot() -> DecodeError => unsupported("decoded_frame_samples_unavailable", None, "internal invariant violation: a decoded frame handle was read before its samples landed");
    fn failed_slot() -> DecodeError => unsupported("decoded_frame_filter_phase_failed", None, "internal invariant violation: a decoded frame handle was read after its filter phase failed");
}

#[cfg(test)]
#[path = "inflight_tests.rs"]
mod tests;
