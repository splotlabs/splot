// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Display-order scheduling and output resource accounting.

use super::{FrameStore, PipelineFrame, unsupported, unsupported_at};
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::{BitDepthIdc, SequenceHeader};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType};
use splot_recon::{BitDepth, PlanePool};

use crate::error::Result;
use crate::support::pipeline_limits::{checked_add, decoded_frame_storage_budget};
use crate::{DecodeLimitName, DecodeOptions};

use super::frame_tasks::GrainTask;
use super::{DecodeSession, PipelineDecodedFrame};
use crate::output::film_grain::DisplayStorage;
use std::sync::Arc;

type EmitFrame<'a> =
    dyn FnMut(&PipelineFrame, PipelineDecodedFrame, &mut DisplayStorage) -> Result<()> + 'a;

struct PendingOutput {
    index: usize,
    grain: Option<Arc<GrainTask>>,
}

pub(crate) enum OutputProgress {
    BeforeRead,
    Independent,
    Buffered,
}

impl OutputProgress {
    pub(crate) fn writer(options: &DecodeOptions) -> Self {
        if options.independent_input() {
            Self::Independent
        } else {
            Self::BeforeRead
        }
    }
}

pub(super) struct EmissionQueue<'a> {
    progress: OutputProgress,
    failed: bool,
    pending: std::collections::VecDeque<PendingOutput>,
    session: &'a DecodeSession,
    display: DisplayStorage,
    grain_tasks: Vec<Arc<GrainTask>>,
    emit: &'a mut EmitFrame<'a>,
}

impl Drop for EmissionQueue<'_> {
    fn drop(&mut self) {
        let Some(rows) = self.session.rows() else {
            return;
        };
        let tasks = self.pending.iter().filter_map(|entry| entry.grain.as_ref());
        for task in tasks.clone() {
            task.cancel_pending();
        }
        for task in tasks {
            rows.wait(|| task.done());
            drop(task.take());
        }
    }
}

impl<'a> EmissionQueue<'a> {
    pub(super) fn new(
        session: &'a DecodeSession,
        pool: Arc<PlanePool>,
        progress: OutputProgress,
        emit: &'a mut EmitFrame<'a>,
    ) -> Self {
        Self {
            pending: std::collections::VecDeque::new(),
            session,
            display: DisplayStorage {
                pool,
                spares: Vec::new(),
            },
            grain_tasks: Vec::new(),
            progress,
            failed: false,
            emit,
        }
    }

    pub(super) fn finish_input_error(&mut self, frames: &FrameStore) -> Result<()> {
        if !self.failed && matches!(self.progress, OutputProgress::Independent) {
            self.flush(frames)?;
        }
        Ok(())
    }

    pub(super) fn charge_batch(
        &mut self,
        options: &DecodeOptions,
        frames: &FrameStore,
        layers: &super::XLayerTable,
        newly: &[usize],
    ) -> Result<bool> {
        let total = layers.total_emitted_count();
        charge_emitted_outputs(options, frames, total, self, newly)?;
        Ok(output_frame_limit_reached(options, total))
    }

    pub(super) fn holds(&self, frame_index: usize) -> bool {
        self.pending.iter().any(|entry| entry.index == frame_index)
    }

    pub(super) fn drain_settled(&mut self, frames: &FrameStore) -> Result<()> {
        self.drain(frames, usize::MAX)
    }

    pub(super) fn flush(&mut self, frames: &FrameStore) -> Result<()> {
        self.drain(frames, 0)
    }

    fn drain(&mut self, frames: &FrameStore, max_pending: usize) -> Result<()> {
        let result = self.emit_ready(frames, max_pending);
        self.failed = result.is_err();
        result
    }

    fn emit_ready(&mut self, frames: &FrameStore, max_pending: usize) -> Result<()> {
        while let Some(entry) = self.pending.front() {
            let wait = self.pending.len() > max_pending;
            let frame = frames.get(entry.index).ok_or_else(missing_display_frame)?;
            if !wait && !frame.frame.is_terminal() {
                break;
            }
            frame.wait_settled()?;
            let samples = if let Some(task) = &entry.grain {
                if !wait && !matches!(self.progress, OutputProgress::BeforeRead) && !task.done() {
                    break;
                }
                if let Some(rows) = self.session.rows() {
                    rows.wait(|| task.done());
                }
                task.take().ok_or_else(missing_display_frame)??
            } else {
                frame.ready_frame()?
            };
            (self.emit)(frame, samples, &mut self.display)?;
            self.pending.pop_front();
        }
        Ok(())
    }
}

pub(super) fn missing_display_frame() -> crate::error::DecodeError {
    unsupported(
        "displayed_frame_index_unavailable",
        None,
        "decode pipeline output ordering references a decoded frame that is unavailable",
    )
}

pub(super) fn charge_emitted_outputs(
    options: &DecodeOptions,
    frames: &FrameStore,
    emitted_count: usize,
    queue: &mut EmissionQueue<'_>,
    newly: &[usize],
) -> Result<()> {
    if !newly.is_empty() {
        let requested = options
            .output_frame_limit()
            .map_or(u64::MAX, std::num::NonZeroU64::get);
        let emitted_total = (emitted_count as u64).min(requested);
        ensure_output_frame_count_limit(options.limits(), emitted_total)?;
        let first_new = emitted_count - newly.len();
        for (offset, &frame_index) in newly.iter().enumerate() {
            if (first_new + offset) as u64 >= requested {
                break;
            }
            queue.drain_settled(frames)?;
            let frame = frames.get(frame_index).ok_or_else(missing_display_frame)?;
            if let Err(error) = frame.validate_output_effects() {
                queue.flush(frames)?;
                return Err(error);
            }
            let grain = match (frame.output_grain(options), queue.session.rows()) {
                (None, _) => None,
                (Some(grain), Some(rows))
                    if options.limits().max_reference_store_bytes()
                        == crate::DecodeLimitThreshold::Unlimited =>
                {
                    let depth = queue.session.frame_delay().get().min(rows.threads());
                    if queue.pending.len() >= depth {
                        queue.drain(frames, depth - 1)?;
                    }
                    Some(GrainTask::schedule(
                        rows,
                        frame,
                        grain,
                        &mut queue.grain_tasks,
                        &mut queue.display,
                    ))
                }
                (Some(grain), _) => {
                    queue.flush(frames)?;
                    frame.wait_settled()?;
                    let samples = frame.ready_frame()?.apply_grain(
                        queue.session.backend().backend(),
                        Some(grain),
                        &queue.display.pool,
                        queue.display.spares.pop(),
                    )?;
                    (queue.emit)(frame, samples, &mut queue.display)?;
                    continue;
                }
            };
            queue.pending.push_back(PendingOutput {
                index: frame_index,
                grain,
            });
        }
    }
    queue.drain_settled(frames)
}

pub(super) fn output_frame_limit_reached(
    options: &DecodeOptions,
    output_frame_count: usize,
) -> bool {
    options
        .output_frame_limit()
        .is_some_and(|limit| output_frame_count as u64 >= limit.get())
}

pub(super) fn frame_is_output(core: &FrameHeaderCore) -> bool {
    core.immediate_output_frame == Some(true) || core.implicit_output_frame == Some(true)
}

pub(super) fn output_ordering(
    order_hint: u32,
    embedded_layer_id: EmbeddedLayerId,
    max_mlayer_id: EmbeddedLayerId,
) -> u64 {
    let stride = u64::from(max_mlayer_id.get()) + 1;
    u64::from(order_hint) * stride + u64::from(embedded_layer_id.get())
}

pub(super) fn show_existing_output_layer(
    derive_order_hint: bool,
    obu_mlayer: EmbeddedLayerId,
    reference_mlayer: EmbeddedLayerId,
) -> EmbeddedLayerId {
    if derive_order_hint {
        reference_mlayer
    } else {
        obu_mlayer
    }
}

pub(super) struct OutputScheduler {
    pub(super) pending: Vec<Option<(usize, u64)>>,
    emitted: Vec<usize>,
    suppressed: Vec<usize>,
    pub(super) emitted_count: usize,
    open_loop_active: bool,
    open_loop_order_hint: Option<u64>,
}

impl OutputScheduler {
    pub(super) fn new(num_slots: usize) -> Self {
        Self {
            pending: vec![None; num_slots],
            emitted: Vec::new(),
            suppressed: Vec::new(),
            emitted_count: 0,
            open_loop_active: false,
            open_loop_order_hint: None,
        }
    }
    pub(super) fn suppress(&mut self, frame_index: usize) {
        if !self.suppressed.contains(&frame_index) {
            self.suppressed.push(frame_index);
        }
    }
    fn emit(&mut self, frame_index: usize, newly: &mut Vec<usize>) {
        if !self.emitted.contains(&frame_index) {
            self.emitted.push(frame_index);
            if !self.suppressed.contains(&frame_index) {
                self.emitted_count += 1;
                newly.push(frame_index);
            }
        }
        for slot in &mut self.pending {
            if slot.is_some_and(|(held, _)| held == frame_index) {
                *slot = None;
            }
        }
    }
    pub(super) fn flush_lower_than(&mut self, limit: Option<u64>, newly: &mut Vec<usize>) {
        loop {
            let next = self
                .pending
                .iter()
                .flatten()
                .filter(|(_, held)| limit.is_none_or(|ordering| *held < ordering))
                .min_by_key(|&&(frame_index, held)| (held, frame_index))
                .copied();
            let Some((frame_index, _)) = next else {
                return;
            };
            self.emit(frame_index, newly);
        }
    }
    fn output_successive(&mut self, ordering: u64, newly: &mut Vec<usize>) {
        let mut target = ordering.saturating_add(1);
        loop {
            let held = |(_, at): &&(usize, u64)| *at == target;
            let mut found = false;
            while let Some(&(frame_index, _)) = self.pending.iter().flatten().find(held) {
                self.emit(frame_index, newly);
                found = true;
            }
            if !found {
                return;
            }
            target = target.saturating_add(1);
        }
    }
    pub(super) fn on_immediate(
        &mut self,
        frame_index: usize,
        ordering: u64,
        newly: &mut Vec<usize>,
    ) {
        newly.clear();
        self.immediate_into(frame_index, ordering, newly);
    }

    fn immediate_into(&mut self, frame_index: usize, ordering: u64, newly: &mut Vec<usize>) {
        self.flush_lower_than(Some(ordering), newly);
        self.emit(frame_index, newly);
        self.output_successive(ordering, newly);
    }
    pub(super) fn refresh(
        &mut self,
        refresh_frame_flags: u32,
        frame_index: usize,
        ordering: u64,
        implicit: bool,
        is_key_or_switch: bool,
        newly: &mut Vec<usize>,
    ) {
        newly.clear();
        let mut first = true;
        for slot in 0..self.pending.len() {
            if (refresh_frame_flags >> slot) & 1 == 0 {
                continue;
            }
            if let Some((held_index, held_ordering)) = self.pending[slot] {
                self.immediate_into(held_index, held_ordering, newly);
            }
            let valid = !is_key_or_switch || first;
            self.pending[slot] = (implicit && valid && !self.emitted.contains(&frame_index))
                .then_some((frame_index, ordering));
            first = false;
        }
    }
    pub(super) fn forget(&mut self, frame_index: usize) {
        self.emitted.retain(|&emitted| emitted != frame_index);
        self.suppressed
            .retain(|&suppressed| suppressed != frame_index);
    }
    pub(super) fn already_emitted(&self, frame_index: usize) -> bool {
        self.emitted.contains(&frame_index)
    }
    pub(super) fn retains(&self, frame_index: usize) -> bool {
        self.pending
            .iter()
            .flatten()
            .any(|(pending, _)| *pending == frame_index)
    }
    pub(super) fn flush_all(&mut self, newly: &mut Vec<usize>) {
        newly.clear();
        self.flush_lower_than(Some(u64::MAX), newly);
    }
    pub(super) fn prepare_for_frame(
        &mut self,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        newly: &mut Vec<usize>,
    ) {
        newly.clear();
        if self.open_loop_active && first_picture_in_tu && obu_type.is_regular_frame() {
            self.open_loop_active = false;
            let limit = self.open_loop_order_hint.take();
            self.flush_lower_than(limit, newly);
        }
    }
    pub(super) fn note_frame(
        &mut self,
        obu_type: ObuType,
        first_picture_in_tu: bool,
        order_hint: u64,
        immediate: bool,
        implicit: bool,
    ) {
        if obu_type == ObuType::OpenLoopKey {
            self.open_loop_active = true;
            self.open_loop_order_hint = implicit.then_some(order_hint);
        } else if self.open_loop_active
            && obu_type.is_regular_frame()
            && !first_picture_in_tu
            && (immediate || implicit)
        {
            self.open_loop_order_hint = Some(order_hint);
        }
    }
    pub(super) fn restrict_slots(&mut self, slots: &[usize], newly: &mut Vec<usize>) {
        newly.clear();
        loop {
            let next = slots
                .iter()
                .filter_map(|&slot| self.pending.get(slot).copied().flatten())
                .min_by_key(|&(frame_index, ordering)| (ordering, frame_index));
            let Some((frame_index, ordering)) = next else {
                break;
            };
            self.immediate_into(frame_index, ordering, newly);
        }
    }
    pub(super) fn start_new_sequence(&mut self, num_slots: usize, newly: &mut Vec<usize>) {
        self.flush_all(newly);
        self.pending.clear();
        self.pending.resize(num_slots, None);
        self.suppressed.clear();
        self.open_loop_active = false;
        self.open_loop_order_hint = None;
    }
}

pub(super) fn ensure_output_frame_count_limit(
    limits: crate::DecodeLimits,
    output_frame_count: u64,
) -> Result<()> {
    limits.ensure(DecodeLimitName::MaxOutputFrames, output_frame_count)?;
    Ok(())
}

pub(super) fn ensure_retained_frame_byte_limits(
    limits: crate::DecodeLimits,
    retained_frame_bytes: u64,
    frame: &PipelineFrame,
) -> Result<u64> {
    let frame_bytes = retained_decoded_frame_bytes(frame)?;
    ensure_retained_frame_byte_limits_for_bytes(limits, retained_frame_bytes, frame_bytes)
}

pub(super) fn ensure_retained_frame_byte_limits_for_core(
    limits: crate::DecodeLimits,
    retained_frame_bytes: u64,
    core: &FrameHeaderCore,
    sequence: &SequenceHeader,
    offset: ByteOffset,
) -> Result<()> {
    let frame_size = core.frame_size.ok_or_else(|| {
        unsupported_at(
            "missing_frame_size_for_retained_limit",
            offset,
            "decode pipeline requires parsed frame dimensions before charging retained decoded-frame bytes",
        )
    })?;
    let bit_depth = match sequence.general.bit_depth_idc {
        BitDepthIdc::Eight => BitDepth::Eight,
        BitDepthIdc::Ten => BitDepth::Ten,
    };
    let frame_bytes = decoded_frame_storage_budget(
        frame_size,
        sequence.general.chroma_format_idc,
        bytes_per_sample(bit_depth),
    )
    .map(|budget| budget.decoded_bytes)?;
    ensure_retained_frame_byte_limits_for_bytes(limits, retained_frame_bytes, frame_bytes)?;
    Ok(())
}

pub(super) fn ensure_retained_frame_byte_limits_for_bytes(
    limits: crate::DecodeLimits,
    retained_frame_bytes: u64,
    frame_bytes: u64,
) -> Result<u64> {
    let next_retained_frame_bytes = checked_add(
        DecodeLimitName::MaxReferenceStoreBytes,
        retained_frame_bytes,
        frame_bytes,
    )?;
    limits.ensure(
        DecodeLimitName::MaxReferenceStoreBytes,
        next_retained_frame_bytes,
    )?;
    Ok(next_retained_frame_bytes)
}

pub(super) fn retained_decoded_frame_bytes(frame: &PipelineFrame) -> Result<u64> {
    if !frame.frame.is_alias() && frame.frame.handle_count() == 1 {
        Ok(frame.byte_len()? as u64)
    } else {
        Ok(0)
    }
}

#[cfg(test)]
mod open_loop_tests {
    use super::*;

    #[test]
    fn open_loop_boundaries_restricted_slots_and_layered_ordering() {
        let mut s = OutputScheduler::new(2);
        (s.pending[0], s.pending[1]) = (Some((10, 3)), Some((11, 6)));
        s.note_frame(ObuType::OpenLoopKey, true, 5, false, true);
        let mut out = Vec::new();
        s.prepare_for_frame(ObuType::RegularTileGroup, true, &mut out);
        assert_eq!((out.as_slice(), s.pending[1]), (&[10][..], Some((11, 6))));

        let mut s = OutputScheduler::new(2);
        (s.pending[0], s.pending[1]) = (Some((10, 4)), Some((11, 2)));
        s.note_frame(ObuType::OpenLoopKey, true, 5, false, true);
        s.prepare_for_frame(ObuType::RegularTileGroup, true, &mut out);
        assert_eq!(out, [11, 10]);

        let mut s = OutputScheduler::new(3);
        s.pending = vec![Some((10, 4)), Some((11, 2)), Some((12, 7))];
        s.restrict_slots(&[0, 2], &mut out);
        assert!(out == [11, 10, 12] && s.pending.iter().all(Option::is_none));

        let mut s = OutputScheduler::new(3);
        s.pending = vec![
            Some((9, u64::MAX)),
            Some((8, u64::MAX)),
            Some((9, u64::MAX)),
        ];
        s.note_frame(ObuType::OpenLoopKey, true, 0, false, false);
        s.flush_all(&mut out);
        assert!(out.is_empty());
        s.prepare_for_frame(ObuType::RegularTileGroup, true, &mut out);
        assert!(out == [8, 9] && s.pending.iter().all(Option::is_none));

        let (ml0, ml1) = (EmbeddedLayerId::BASE, EmbeddedLayerId::from_bits(1));
        let mut s = OutputScheduler::new(3);
        s.pending = vec![
            Some((10, output_ordering(4, ml1, ml1))),
            Some((11, output_ordering(5, ml0, ml1))),
            Some((12, output_ordering(6, ml0, ml1))),
        ];
        s.note_frame(
            ObuType::OpenLoopKey,
            true,
            output_ordering(5, ml0, ml1),
            false,
            true,
        );
        s.prepare_for_frame(ObuType::RegularTileGroup, true, &mut out);
        assert_eq!(out, [10]);
        assert_eq!(
            (s.pending[1], s.pending[2]),
            (
                Some((11, output_ordering(5, ml0, ml1))),
                Some((12, output_ordering(6, ml0, ml1)))
            )
        );

        for (derived, exp) in [(true, &[1][..]), (false, &[1, 2][..])] {
            let mut s = OutputScheduler::new(2);
            s.refresh(1, 2, output_ordering(3, ml0, ml1), true, false, &mut out);
            let ord = output_ordering(2, show_existing_output_layer(derived, ml1, ml0), ml1);
            s.on_immediate(1, ord, &mut out);
            assert_eq!(out, exp);
        }

        let mut s = OutputScheduler::new(8);
        s.refresh(
            1 << 1,
            2,
            output_ordering(3, ml0, ml1),
            true,
            false,
            &mut out,
        );
        s.refresh(
            1 << 3,
            4,
            output_ordering(3, ml1, ml1),
            true,
            false,
            &mut out,
        );
        s.on_immediate(6, output_ordering(2, ml0, ml1), &mut out);
        assert_eq!(out, [6]);
        s.on_immediate(7, output_ordering(2, ml1, ml1), &mut out);
        assert_eq!(out, [7, 2, 4]);
    }
}

pub(super) fn bytes_per_sample(bit_depth: BitDepth) -> u64 {
    match bit_depth {
        BitDepth::Eight => 1,
        BitDepth::Ten => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitstream::tile_payload::FrameCdfSubset;
    use crate::pipeline::frame_lifecycle::PipelineDecodedFrame;
    use crate::pipeline::inflight::PipelineFrameSlot;
    use crate::pipeline::output_effects::FrameOutputEffects;
    use crate::prediction::inter::{MotionFieldHandle, MotionFieldLayout};
    use splot_core::headers::metadata::{
        MetadataHdrCll, MetadataPayload, MetadataType, MetadataUnit,
    };
    use splot_recon::SharedFrame;
    use std::sync::Arc;

    fn settled(w: usize, output_effects: FrameOutputEffects) -> PipelineFrame {
        PipelineFrame {
            frame: PipelineFrameSlot::completed(PipelineDecodedFrame::Eight(SharedFrame::new(
                crate::test_support::decoded_frame(w, 4),
            ))),
            display_grain: None,
            output_effects,
            frame_cdfs: crate::prediction::inter::FrameCdfHandle::settled(Arc::new(
                FrameCdfSubset::from_defaults(),
            )),
            motion_field: MotionFieldHandle::pending_with_layout(
                MotionFieldLayout::new(1, 1, 16).unwrap(),
            ),
            ccso_header: None,
            ccso_grid: crate::prediction::inter::CcsoGridHandle::settled(None),
            segment_ids: crate::prediction::inter::SegmentIdMapHandle::settled(Arc::new(
                crate::bitstream::tile_payload::FrameSegmentIdMap::new(1, w.div_ceil(4)).unwrap(),
            )),
            frame_rate: crate::pipeline::PipelineFrameRate {
                numerator: 1,
                denominator: 1,
            },
            extended_layer_id: splot_core::types::ExtendedLayerId::from_bits(0),
            embedded_layer_id: splot_core::types::EmbeddedLayerId::BASE,
            temporal_layer_id: splot_core::types::TemporalLayerId::BASE,
            props: crate::DataProps::default(),
            provenance: crate::PictureProvenance::TEST,
        }
    }

    fn grain_frame() -> PipelineFrame {
        let mut f = settled(8, FrameOutputEffects::empty());
        f.display_grain = Some(crate::pipeline::ActiveFilmGrain {
            model: Arc::default(),
            grain_seed: 1,
        });
        f
    }

    fn session(threads: usize) -> DecodeSession {
        let n = core::num::NonZeroUsize::new(threads).unwrap();
        let backend =
            splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
        let sched = (threads > 1)
            .then(|| crate::pipeline::row_scheduler(n, backend).unwrap())
            .flatten();
        DecodeSession::new(n, sched, backend)
    }

    #[test]
    fn emission_queue_grain_cancellation_and_refusal_ordering() {
        let frames = FrameStore::from(vec![Some(grain_frame())]);
        let par = session(2);
        let mut emitted = false;
        let mut emit = |_: &PipelineFrame, _, _: &mut DisplayStorage| {
            emitted = true;
            Ok(())
        };
        let mut q = EmissionQueue::new(
            &par,
            Arc::default(),
            OutputProgress::writer(&DecodeOptions::default()),
            &mut emit,
        );
        charge_emitted_outputs(&DecodeOptions::default(), &frames, 1, &mut q, &[0]).unwrap();
        drop(q);
        assert!(emitted);

        for fail in [false, true] {
            let frames = FrameStore::from(vec![Some(grain_frame())]);
            let mut attempts = 0;
            let mut emit = |_: &PipelineFrame, _, _: &mut DisplayStorage| {
                attempts += 1;
                if fail {
                    Err(missing_display_frame())
                } else {
                    Ok(())
                }
            };
            let mut q = EmissionQueue::new(
                &par,
                Arc::default(),
                OutputProgress::writer(&DecodeOptions::default().with_independent_input(true)),
                &mut emit,
            );
            let res = charge_emitted_outputs(&DecodeOptions::default(), &frames, 1, &mut q, &[0]);
            let fin = q.finish_input_error(&frames);
            assert_eq!(res.and(fin).is_err(), fail);
            drop(q);
            assert_eq!(attempts, 1);
        }

        let mut f = grain_frame();
        let (slot, writer) =
            crate::pipeline::inflight::RefFrameSlot::pending(f.frame.info()).unwrap();
        f.frame = PipelineFrameSlot::Eight(slot);
        let frames = FrameStore::from(vec![Some(f)]);
        let mut no_emit = |_: &PipelineFrame, _, _: &mut DisplayStorage| panic!("unsettled");
        let mut q =
            EmissionQueue::new(&par, Arc::default(), OutputProgress::Buffered, &mut no_emit);
        charge_emitted_outputs(&DecodeOptions::default(), &frames, 1, &mut q, &[0]).unwrap();
        let task = Arc::clone(q.pending[0].grain.as_ref().unwrap());
        assert!(!task.done());
        drop(q);
        assert!(task.done());
        drop(writer);
        assert!(frames.get(0).unwrap().frame.is_sole_handle());

        let mut refused = FrameOutputEffects::empty();
        refused.metadata = vec![MetadataUnit {
            metadata_type: MetadataType::HdrMdcv,
            payload_size: 4,
            payload: MetadataPayload::HdrCll(MetadataHdrCll {
                max_cll: 0,
                max_fall: 0,
            }),
        }];
        let frames = FrameStore::from(vec![
            Some(settled(8, FrameOutputEffects::empty())),
            Some(settled(16, refused)),
        ]);
        let s1 = session(1);
        let mut widths = Vec::new();
        let mut emit = |f: &PipelineFrame, _, _: &mut DisplayStorage| {
            widths.push(f.frame.info().coded_luma_size().width());
            Ok(())
        };
        let mut q = EmissionQueue::new(&s1, Arc::default(), OutputProgress::Buffered, &mut emit);
        assert!(
            charge_emitted_outputs(&DecodeOptions::default(), &frames, 2, &mut q, &[0, 1]).is_err()
        );
        drop(q);
        assert_eq!(widths, [8]);
    }

    #[test]
    fn frame_store_reservation_streaming_reuse_and_byte_accounting() {
        let mut frames = FrameStore::new(1);
        let layout = MotionFieldLayout::new(4, 4, 16).unwrap();
        assert_eq!(
            (frames.reserve().unwrap(), frames.reserve().unwrap()),
            (0, 0)
        );
        let first = frames.reserve_motion(layout).unwrap();
        assert!(frames.reserve_motion(layout).is_err());
        let mut f0 = settled(8, FrameOutputEffects::empty());
        f0.motion_field = first.clone();
        frames.push(f0).unwrap();
        frames.entries[0].frame = None;
        assert_eq!(frames.reserve().unwrap(), 1);
        let mut f1 = settled(16, FrameOutputEffects::empty());
        f1.motion_field = frames.reserve_motion(layout).unwrap();
        frames.push(f1).unwrap();
        assert!(
            frames.entries[0].frame.is_none()
                && frames.entries[1].index == 1
                && frames.entries[1].frame.is_some()
        );
        drop(first);
        assert_eq!(frames.try_reserve(), Some(0));

        let mut frames = FrameStore::new(12);
        let (slots, ptr) = (frames.entries.len(), frames.entries.as_ptr());
        let (mut sched, mut newly) = (OutputScheduler::new(1), Vec::new());
        for i in 0..slots {
            frames
                .push(settled(8, FrameOutputEffects::empty()))
                .unwrap();
            sched.emit(i, &mut newly);
        }
        assert_eq!(frames.try_reserve(), None);
        for ret in 0..1024 {
            assert!(
                frames
                    .entries
                    .iter_mut()
                    .any(|e| e.index == ret && e.frame.take().is_some())
            );
            sched.forget(ret);
            let next = frames.len();
            let res = frames.try_reserve().unwrap();
            assert_eq!(frames.reserve().unwrap(), res);
            frames
                .push(settled(8, FrameOutputEffects::empty()))
                .unwrap();
            newly.clear();
            sched.emit(next, &mut newly);
            sched.emit(next, &mut newly);
            assert!(newly == [next] && frames.get(ret).is_none() && frames.get(next).is_some());
            assert_eq!(
                (
                    frames.entries.as_ptr(),
                    frames.entries.len(),
                    sched.emitted.len(),
                    sched.emitted_count
                ),
                (ptr, slots, slots, next + 1)
            );
        }

        let src = settled(8, FrameOutputEffects::empty());
        let bytes = retained_decoded_frame_bytes(&src).unwrap();
        assert_eq!(bytes, src.byte_len().unwrap() as u64);
        let ext = src.frame.ready().unwrap();
        let mut frames = FrameStore::from(vec![Some(src), None]);
        frames.retained_bytes = bytes;
        let mut layers =
            crate::pipeline::XLayerTable::new(crate::ExternalAtlases::default(), false);
        let id = splot_core::types::ExtendedLayerId::from_bits(0);
        let loc = crate::PictureProvenance::TEST.sequence_header;
        layers
            .init_layer(
                id,
                &[],
                crate::test_support::minimal_intra_sequence_and_core().0,
                loc.offset,
                loc,
                1,
                false,
                &mut Vec::new(),
            )
            .unwrap();
        layers.get_mut(id).unwrap().scheduler.pending[0] = Some((0, 0));
        let s1 = session(1);
        let mut noop = |_: &PipelineFrame, _, _: &mut DisplayStorage| Ok(());
        let q = EmissionQueue::new(&s1, Arc::default(), OutputProgress::Buffered, &mut noop);
        let ring = crate::pipeline::inflight::InflightRing::new(
            core::num::NonZeroUsize::MIN,
            crate::support::decode_buffers::DecodeBuffers::new(),
            1,
        );
        for _ in 0..128 {
            let mut alias = settled(8, FrameOutputEffects::empty());
            alias.frame =
                PipelineFrameSlot::completed(frames.get(0).unwrap().frame.ready().unwrap());
            assert_eq!(retained_decoded_frame_bytes(&alias).unwrap(), 0);
            frames.entries[1].frame = Some(alias);
            crate::pipeline::reclaim_unowned_frames(&mut frames, &mut layers, &q, &ring).unwrap();
            assert!(frames.get(1).is_none() && frames.retained_bytes == bytes);
        }
        layers.get_mut(id).unwrap().scheduler.pending[0] = None;
        crate::pipeline::reclaim_unowned_frames(&mut frames, &mut layers, &q, &ring).unwrap();
        assert!(frames.get(0).is_some());
        drop(ext);
        crate::pipeline::reclaim_unowned_frames(&mut frames, &mut layers, &q, &ring).unwrap();
        assert!(frames.entries.iter().all(|e| e.frame.is_none()) && frames.retained_bytes == 0);
        drop(q);

        let src = settled(8, FrameOutputEffects::empty());
        let sb = src.byte_len().unwrap() as u64;
        let mut alias = settled(8, FrameOutputEffects::empty());
        alias.frame = src.frame.alias();
        assert_eq!(retained_decoded_frame_bytes(&alias).unwrap(), 0);
        let mut frames = FrameStore::from(vec![Some(src), Some(alias)]);
        frames.retained_bytes = sb;
        let mut layers =
            crate::pipeline::XLayerTable::new(crate::ExternalAtlases::default(), false);
        let mut q = EmissionQueue::new(&s1, Arc::default(), OutputProgress::Buffered, &mut noop);
        q.pending.push_back(PendingOutput {
            index: 1,
            grain: None,
        });
        crate::pipeline::reclaim_unowned_frames(&mut frames, &mut layers, &q, &ring).unwrap();
        assert!(frames.get(0).is_some() && frames.retained_bytes == sb);
        q.drain_settled(&frames).unwrap();
        crate::pipeline::reclaim_unowned_frames(&mut frames, &mut layers, &q, &ring).unwrap();
        assert!(frames.entries.iter().all(|e| e.frame.is_none()) && frames.retained_bytes == 0);
        drop(q);
    }

    #[test]
    fn new_sequence_flushes_pending_output_and_recreates_slots() {
        let (mut first, mut other, mut newly) =
            (OutputScheduler::new(2), OutputScheduler::new(2), Vec::new());
        (first.pending[0], first.pending[1]) = (Some((10, 4)), Some((11, 5)));
        first.on_immediate(9, 3, &mut newly);
        assert_eq!(newly, [9, 10, 11]);
        let ptr = newly.as_ptr();
        other.prepare_for_frame(ObuType::RegularTileGroup, true, &mut newly);
        assert!(newly.is_empty());
        (other.pending[0], other.pending[1]) = (Some((12, 6)), Some((13, 7)));
        other.suppress(12);
        other.restrict_slots(&[0], &mut newly);
        assert_eq!((newly.as_slice(), other.emitted_count), (&[13][..], 1));
        first.start_new_sequence(1, &mut newly);
        assert!(newly.is_empty() && newly.as_ptr() == ptr);

        let mut s = OutputScheduler::new(2);
        s.refresh(0b11, 7, 5, true, false, &mut newly);
        assert!(newly.is_empty());
        s.start_new_sequence(4, &mut newly);
        assert_eq!(
            (newly, s.emitted, s.pending),
            (vec![7], vec![7], vec![None; 4])
        );
    }
}
