// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode pipeline orchestration for the supported decode runtime.

macro_rules! gen_structs {
    ($(
        $(#[$meta:meta])*
        $vis:vis struct $name:ident $([$($g:tt)*])? {
            $( $(#[$fmeta:meta])* $fvis:vis $field:ident : $ty:ty ),* $(,)?
        }
    )*) => {
        $(
            $(#[$meta])*
            $vis struct $name $(<$($g)*>)? {
                $( $(#[$fmeta])* $fvis $field: $ty, )*
            }
        )*
    };
}

macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis const fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis const fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b }
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:block; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) $b
        def_fns! { $($r)* }
    };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) => $b:expr; $($r:tt)*) => {
        $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) { $b; }
        def_fns! { $($r)* }
    };
}

macro_rules! with_sample_bit_depth {
    ($bd:expr, $t:ident, $body:expr) => {
        match $bd {
            BitDepthIdc::Eight => {
                type $t = u8;
                $body
            }
            BitDepthIdc::Ten => {
                type $t = u16;
                $body
            }
        }
    };
}

macro_rules! with_sample {
    ($seq:expr, $t:ident, $body:expr) => {
        with_sample_bit_depth!($seq.general.bit_depth_idc, $t, $body)
    };
}

use core::num::NonZeroUsize;
use std::sync::Arc;

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::{FrameHeaderCore, ReferenceHeaderState, TxMode};
use splot_core::headers::sequence::{BitDepthIdc, SequenceHeader};
use splot_core::ivf::IvfHeader;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType};
#[cfg(test)]
use splot_recon::DecodedFrame;

use crate::DecodeIvfFrameContext as IvfFrameContext;
use crate::bitstream::byte_stream::{
    SourceBytes, SourceUnit, UnitBytes, UnitSource, recycle, runtime_obus, store_obu, unit_obus,
};
use crate::bitstream::stream_plan::CandidateScan;
use crate::bitstream::tile_payload::{
    FrameQmScope, FrameUserQmLevels, FrameUserQmScope, GeneralIntraBlockModeError,
    GeneralIntraResidualError,
};
use crate::error::{DecodeError, Result};
use crate::prediction::inter;
use crate::reference::buffer as reference_buffer;
use crate::support::pipeline_limits::checked_add;
use crate::{DecodeLimitName, DecodeOptions, DecodePlannedObu, ObuLocation, PictureProvenance};

pub(crate) mod atlas;
#[doc(hidden)]
pub mod frame_engine;
mod frame_lifecycle;
pub(crate) mod frame_progress;
pub(crate) mod frame_store;
pub(crate) mod frame_tasks;
#[doc(hidden)]
pub mod general_intra;
#[cfg(test)]
mod general_intra_tests;
#[doc(hidden)]
pub mod inflight;
pub(crate) mod output_effects;
mod output_schedule;
pub(crate) mod reconstruct;
mod runtime_support;
mod stream_schedule;
mod tile_plan;
mod xlayer_state;

pub(crate) use crate::bitstream::tile_payload::TileFactsKind;
#[cfg(test)]
pub(crate) use frame_lifecycle::parse_frame_core;
use frame_lifecycle::*;
pub(crate) use frame_lifecycle::{
    ActiveFilmGrain, PipelineDecodedFrame, PipelineFrame, PipelineFrameRate,
    effective_allow_screen_content_tools, parse_frame_core_with_reference, parse_sequence,
};
pub use frame_lifecycle::{
    deblock_quant_deltas, derive_visible_luma_rect, frame_ref_update_from_core, is_key_or_switch,
};
pub(crate) use frame_store::DecodeSession;
use frame_store::FrameStore;
pub(crate) use frame_tasks::DecoderRowScheduler;
use frame_tasks::SplitSample;
use output_effects::{FrameOutputEffects, OutputEffectState};
pub(crate) use output_schedule::OutputProgress;
use output_schedule::*;
pub use runtime_support::malformed_tile_payload;
pub(crate) use runtime_support::{
    ensure_runtime_limits, unsupported, unsupported_at, unsupported_feature_at,
    unsupported_with_spec,
};
use stream_schedule::*;
#[cfg(test)]
pub(crate) use stream_schedule::{frame_position, frame_prefix, require_minimal_obu_order};
#[cfg(test)]
use tile_plan::continuation_structure_start_bits;
pub(crate) use tile_plan::derive_tile_plan_with;
use xlayer_state::XLayerTable;
#[cfg(test)]
use xlayer_state::{InBandLongTermFrame, InBandLongTermPrelude};

pub(crate) const GENERAL_INTRA_MODE_SPEC_SECTION: &str = "5.20.5.3";
pub(crate) const GENERAL_INTRA_RESIDUAL_SPEC_SECTION: &str = "5.20.7.27";

#[cfg(feature = "block-evidence")]
#[derive(Default)]
struct FrameObservation {
    blocks: Option<Arc<crate::block_evidence::BlockEvidenceState>>,
    timer: Option<crate::block_evidence::timing::FrameTimer>,
}

type DecodedTriple = (
    inflight::PipelineFrameSlot,
    Arc<FrameHeaderCore>,
    inter::FrameProducts,
    inter::MotionFieldHandle,
);

#[cfg(test)]
pub(crate) fn decode_frame_from_plan(
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<PipelineDecodedFrame> {
    let mut frames = decode_frames_from_plan(bytes, options)?;
    if frames.is_empty() {
        return Err(unsupported(
            "missing_decoded_frame",
            None,
            "decode runtime requires at least one decoded frame",
        ));
    }
    Ok(frames.swap_remove(0))
}
#[cfg(test)]
pub(crate) fn decode_frames_from_plan(
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<Vec<PipelineDecodedFrame>> {
    decode_frames_from_plan_on_threads(bytes, options, 1)
}
#[cfg(test)]
pub(crate) fn decode_frames_from_plan_on_threads(
    bytes: &[u8],
    options: &DecodeOptions,
    threads: usize,
) -> Result<Vec<PipelineDecodedFrame>> {
    collect_frames_from_plan(bytes, options, threads, PipelineFrame::ready_frame)
}
#[cfg(test)]
pub(crate) fn collect_frames_from_plan<R: Send>(
    bytes: &[u8],
    options: &DecodeOptions,
    threads: usize,
    mut collect: impl FnMut(&PipelineFrame) -> Result<R> + Send,
) -> Result<Vec<R>> {
    let threads = NonZeroUsize::new(threads).unwrap_or(NonZeroUsize::MIN);
    let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)?;
    let session =
        DecodeSession::detaching_held(NonZeroUsize::MIN, row_scheduler(threads, backend)?, backend);
    let mut collected = Vec::new();
    splot_parallel::run_on_thread("splot-driver", || {
        let mut src = crate::bitstream::byte_stream::ReaderUnits::new(bytes, options.limits());
        emit_frames(
            &mut src,
            options,
            &session,
            OutputProgress::Buffered,
            |_| Ok(()),
            |frame, _, _| {
                collected.push(collect(frame)?);
                Ok(())
            },
        )
    })??;
    Ok(collected)
}
#[cfg(test)]
pub(crate) struct BruLrAuditFrame {
    pub(crate) header: Arc<FrameHeaderCore>,
    pub(crate) motion_field: Option<Arc<crate::prediction::inter::TemporalMotionField>>,
}
#[cfg(test)]
pub(crate) fn collect_bru_lr_audit(
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<(
    Vec<BruLrAuditFrame>,
    Vec<crate::filters::wienerns_lr::recon::BruLrFrameAudit>,
)> {
    let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)?;
    let session = DecodeSession::detaching_held(
        NonZeroUsize::MIN,
        row_scheduler(NonZeroUsize::MIN, backend)?,
        backend,
    );
    let (frames, audits) = splot_parallel::run_on_thread("splot-driver", || {
        crate::filters::wienerns_lr::recon::with_bru_lr_audit(|| {
            let mut src = crate::bitstream::byte_stream::ReaderUnits::new(bytes, options.limits());
            let mut frames = Vec::new();
            emit_frames(
                &mut src,
                options,
                &session,
                OutputProgress::Buffered,
                |_| Ok(()),
                |frame, _, _| {
                    if let Some(header) = frame.ccso_header.as_ref() {
                        frames.push(BruLrAuditFrame {
                            header: Arc::clone(header),
                            motion_field: frame.motion_field.field().cloned(),
                        });
                    }
                    let _ = frame.ready_frame()?;
                    Ok(())
                },
            )?;
            Result::Ok(frames)
        })
    })?;
    Ok((frames?, audits))
}
#[cfg(test)]
pub(crate) fn decode_key_frame(
    bytes: &[u8],
    options: &DecodeOptions,
    candidate: &DecodePlannedObu,
    frame_envelope: ObuEnvelope<'_>,
    sequence: &SequenceHeader,
    frame_rate: PipelineFrameRate,
    display_grain: Option<ActiveFilmGrain>,
) -> Result<PipelineFrame> {
    let core = parse_frame_core(frame_envelope, sequence)?;
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut pools = frame_tasks::RowPools::new(1, 1, &buffers);
    let mut ring = inflight::InflightRing::new(NonZeroUsize::MIN, buffers, 1);
    let mut frames = FrameStore::new(ring.capacity());
    let decoded = crate::test_support::with_auto_backend!(backend => decode_key_frame_with_effects(
        None, backend, &mut pools, &mut ring, &mut frames, None, 0, bytes.into(), options,
        candidate, frame_envelope, core, sequence, frame_rate, display_grain, None,
        FrameOutputEffects::empty(), crate::DataProps::default(), PictureProvenance::TEST,
        #[cfg(feature = "block-evidence")]
        FrameObservation::default(),
    ));
    ring.harvest_all(&mut pools);
    ring.take_failure().map_or(decoded, Err)
}

def_fns! {
    pub(crate) fn row_scheduler(threads: NonZeroUsize, backend: splot_core::simd::ResolvedBackend) -> Result<Option<Arc<DecoderRowScheduler>>> => {
        if threads.get() <= 1 { return Ok(None); }
        let be = backend.backend();
        Ok(Some(Arc::new(DecoderRowScheduler::new_with(threads, move |wl| {
            wl.run(|work, claim, worker| splot_core::in_scope!(be, work.run_with_backend(be, claim, worker)));
        })?)))
    };
    pub(super) fn empty_key_reference[T: splot_recon::ReconSample](off: ByteOffset) -> Result<inter::InterReferenceState<T>> =>
        inter::InterReferenceState::empty().map_err(|_| unsupported_at("frame_engine_intra_reference_store", off, "intra frame decode requires a reference store"));
    fn share_sequence(cached: &mut Option<Arc<SequenceHeader>>, seq: &SequenceHeader) -> Arc<SequenceHeader> =>
        Arc::clone(cached.get_or_insert_with(|| Arc::new(seq.clone())));
    fn require_num_ref_frames(seq: &SequenceHeader, off: Option<ByteOffset>, msg: &'static str) -> Result<usize> =>
        seq.inter.as_ref().map(|iv| usize::from(iv.num_ref_frames)).ok_or_else(|| unsupported("missing_sequence_inter_config", off, msg));
    #[cfg(feature = "block-evidence")]
    fn select_evidence(session: &DecodeSession, display: ObuLocation, seq_loc: ObuLocation, hdr: splot_core::obu::ObuHeader) -> FrameObservation => FrameObservation {
        blocks: session.block_evidence.as_ref().and_then(|ev| ev.select(PictureProvenance::direct(display, seq_loc), hdr)),
        timer: session.observer.as_ref().and_then(|obs| obs.timing()).and_then(|rec| rec.frame(display)),
    };
    #[cfg(feature = "block-evidence")]
    fn allow_split[X](split: Option<X>, ev: &FrameObservation) -> Option<X> =>
        split.filter(|_| !ev.blocks.as_ref().is_some_and(|ev| ev.captures_stages()));

    pub(crate) fn emit_frames(
        source: &mut dyn UnitSource, options: &DecodeOptions, session: &DecodeSession, progress: OutputProgress,
        mut preflight: impl FnMut(Option<IvfHeader>) -> Result<()>,
        mut emit: impl FnMut(&PipelineFrame, PipelineDecodedFrame, &mut crate::output::film_grain::DisplayStorage) -> Result<()>,
    ) -> Result<()> => {
        let mut retained = session.take();
        let pool = Arc::clone(retained.ring.planes());
        retained.begin();
        let mut queue = EmissionQueue::new(session, pool, progress, &mut emit);
        let filtered = !matches!(options.extended_layer_selection(), crate::ExtendedLayerSelection::All)
            || matches!(options.operating_point_selection(), crate::OperatingPointSelection::Global { .. });
        let mut xlayers = XLayerTable::new(session.external_atlases.clone(), filtered);
        let decoded = decode_frames_in_order(source, options, &mut preflight, &mut queue, session, &mut retained, &mut xlayers);
        xlayers.retire_grain(&mut retained.grain);
        let decoded = decoded.or_else(|err| { queue.finish_input_error(&retained.frames)?; Err(err) });
        drop(queue);
        retained.ring.harvest_all(&mut retained.pools);
        if let Some(rows) = session.rows() { retained.pools.drain(rows); }
        retained.pools.retire_idle();
        retained.input_scratch.trim_idle();
        let result = retained.ring.take_failure().map_or(decoded, Err);
        session.keep(retained);
        result
    };

    fn parse_key_core_with_effects(
        env: ObuEnvelope<'_>, seq: &SequenceHeader, effects: &OutputEffectState, first_in_tu: bool, reference: Option<&ReferenceHeaderState>,
    ) -> Result<FrameHeaderCore> => {
        let parse = |rec| parse_frame_core_with_reference(env, seq, rec, first_in_tu, reference);
        let act = parse(None)?;
        if !act.cur_mfh_id.is_zero() { return parse(Some(effects.resolve_mfh_record(env, seq, act.cur_mfh_id)?)); }
        if env.header.obu_type == ObuType::ClosedLoopKey && act.referenced_sequence_header_id != Some(seq.general.seq_header_id) {
            return Err(unsupported_feature_at("sequence_header_unavailable", env.offset, "closed-loop key references a sequence header that is not available in-band", "7.3.8.6"));
        }
        Ok(act)
    };

    #[expect(clippy::too_many_arguments)]
    fn walk_and_settle[T: SplitSample](
        backend: splot_core::simd::SimdBackend, rows: Option<&DecoderRowScheduler>, pools: &mut frame_tasks::RowPools,
        ring: &mut inflight::InflightRing, frames: &mut FrameStore, cand: &DecodePlannedObu, bytes: SourceBytes<'_>,
        core: Arc<FrameHeaderCore>, seq: &SequenceHeader, options: &DecodeOptions,
        reference: Option<&inter::InterReferenceState<T>>, fidx: usize, #[cfg(feature = "block-evidence")] observation: FrameObservation,
    ) -> Result<DecodedTriple> => {
        let mut writers = frames.reserve_products()?;
        #[cfg(feature = "block-evidence")]
        { writers.block_evidence = observation.blocks; }
        #[cfg(feature = "block-evidence")]
        let interval = observation.timer.as_ref().map(crate::block_evidence::timing::FrameTimer::start);
        let walk = inter::walk_frame::<T>(backend, &mut T::pools(pools).scratch, cand, bytes, core, seq, options, reference, T::BIT_DEPTH, &mut writers)?;
        #[cfg(feature = "block-evidence")]
        if let Some((timer, start)) = interval { timer.record(start, crate::block_evidence::DecoderStage::Walk); }
        let slot = inflight::settle_walk_stage(backend, walk.stage, T::erase, rows, pools, ring, frames, fidx,
            #[cfg(feature = "block-evidence")] observation.timer,
        )?;
        let products = writers.settle(walk.frame_cdfs, walk.ccso_grid, walk.segment_ids);
        Ok((slot, walk.core, products, frames.settle_motion(walk.motion_field)?))
    };

    #[expect(clippy::too_many_arguments)]
    fn push_split_inter[T: SplitSample](
        pools: &mut frame_tasks::RowPools, rows: &DecoderRowScheduler, ring: &mut inflight::InflightRing, frames: &mut FrameStore,
        options: &DecodeOptions, seq: &SequenceHeader, shared_seq: &mut Option<Arc<SequenceHeader>>, cand: &DecodePlannedObu,
        unit: &UnitBytes, core: Arc<FrameHeaderCore>, reference: inter::InterReferenceState<T>, fidx: usize,
        #[cfg(feature = "block-evidence")] observation: FrameObservation,
    ) -> Result<DecodedTriple> => {
        let frame_tasks::SamplePools { scratch, split, .. } = T::pools(pools);
        let (slot_idx, parse_progress) = split.reserve(rows, options);
        let records = scratch.take_frame_filter_records();
        let quantizer = crate::bitstream::tile_payload::FrameQuantizerSnapshot::capture();
        let shared = share_sequence(shared_seq, seq);
        let geometry = inter::FrameDecodeGeometry::new(&core, seq, T::BIT_DEPTH, core.frame_is_intra == Some(true))?;
        let motion = frames.reserve_motion(geometry.motion_layout())?;
        let (slot, finish) = inflight::reserve_pending_slot(geometry.info(), core.refresh_frame_flags != Some(0), T::erase, ring, frames, fidx)?;
        let entropy = inter::entropy_dependencies(&core, seq, &reference);
        let motion_deps = core.inter.as_ref().map_or_else(reference_buffer::RefSlots::default, |iv| reference.motion_dependencies(&iv.ref_frame_idx));
        let mut writers = frames.reserve_products()?;
        if let Some(bufs) = scratch.buffers() { writers.set_segment_id_pool(Arc::clone(bufs.segment_id_cells())); }
        #[cfg(feature = "block-evidence")]
        { writers.block_evidence = observation.blocks; }
        let pubs = writers.handles();
        split.push(rows, slot_idx, reference, |reference| frame_tasks::SplitFrameInputs {
            #[cfg(feature = "block-evidence")] timer: observation.timer,
            records, candidate: cand.clone(), core: Arc::clone(&core), sequence: shared, reference, bit_depth: T::BIT_DEPTH,
            geometry, motion: motion.clone(), parse_progress, quantizer, products: writers, unit: unit.clone(), entropy, motion_deps, finish,
        })?;
        Ok((slot, core, pubs, motion))
    };

    #[expect(clippy::too_many_arguments)]
    fn decode_key_frame_with_effects(
        rows: Option<&DecoderRowScheduler>, backend: splot_core::simd::SimdBackend, pools: &mut frame_tasks::RowPools,
        ring: &mut inflight::InflightRing, frames: &mut FrameStore, split: Option<(&UnitBytes, &mut Option<Arc<SequenceHeader>>)>,
        fidx: usize, bytes: SourceBytes<'_>, options: &DecodeOptions, cand: &DecodePlannedObu, env: ObuEnvelope<'_>,
        core: FrameHeaderCore, seq: &SequenceHeader, frame_rate: PipelineFrameRate, display_grain: Option<ActiveFilmGrain>,
        user_qm: Option<FrameUserQmLevels>, output_effects: FrameOutputEffects, props: crate::DataProps,
        provenance: PictureProvenance, #[cfg(feature = "block-evidence")] observation: FrameObservation,
    ) -> Result<PipelineFrame> => {
        let _user_qm = FrameUserQmScope::install(user_qm);
        let core = frames.share_core(core)?;
        #[cfg(feature = "block-evidence")]
        let split = allow_split(split, &observation);
        let (slot, core, products, motion) = if let (Some(rows), Some((unit, shared_seq))) = (rows, split)
            && inter::splittable_inter_frame(env.header.obu_type, &core)
        {
            let _qm = FrameQmScope::install(frame_engine::intra::build_frame_qm_levels(&core));
            with_sample!(seq, T, push_split_inter::<T>(
                pools, rows, ring, frames, options, seq, shared_seq, cand, unit, core, empty_key_reference(env.offset)?, fidx,
                #[cfg(feature = "block-evidence")] observation,
            )?)
        } else {
            with_sample!(seq, T, walk_and_settle::<T>(
                backend, rows, pools, ring, frames, cand, bytes, core, seq, options, None, fidx,
                #[cfg(feature = "block-evidence")] observation,
            )?)
        };
        Ok(PipelineFrame::from_products(slot, products, motion, Some(core), display_grain, output_effects, frame_rate, env.header, props, provenance))
    };

    fn reclaim_unowned_frames(
        frames: &mut FrameStore, xlayers: &mut XLayerTable, queue: &EmissionQueue<'_>, ring: &inflight::InflightRing,
    ) -> Result<()> => {
        let held = |xl: &XLayerTable, idx, slot: &inflight::PipelineFrameSlot| xl.retains(idx) || queue.holds(idx) || ring.holds(idx) || !slot.is_terminal();
        for entry in &mut frames.entries {
            if let Some(frame) = entry.frame.as_ref() && frame.frame.is_alias() && !held(xlayers, entry.index, &frame.frame) {
                entry.frame = None;
                xlayers.forget(entry.index);
            }
        }
        for slot_idx in 0..frames.entries.len() {
            let fidx = frames.entries[slot_idx].index;
            let Some(frame) = frames.entries[slot_idx].frame.as_ref() else { continue };
            if held(xlayers, fidx, &frame.frame) || !frame.frame.is_sole_handle() { continue; }
            let shares = frames.entries.iter().enumerate().any(|(oi, other)| oi != slot_idx && other.frame.as_ref().is_some_and(|of| frame.frame.shares_samples(&of.frame)));
            if frame.frame.handle_count() > 1 && !shares && !frames.detach_held { continue; }
            let Some(frame) = frames.entries[slot_idx].frame.take() else { continue };
            if !shares {
                frames.retained_bytes = frames.retained_bytes.checked_sub(frame.byte_len()? as u64).ok_or_else(|| {
                    unsupported("retained_frame_byte_accounting_underflow", None, "decode pipeline live-frame byte accounting underflowed")
                })?;
            }
            xlayers.forget(fidx);
            frames.entries[slot_idx].retired = Some(ring.keep_frame_planes(frame.frame));
        }
        Ok(())
    };
}

pub_structs! {
    struct RunCtx<'a, 'q> {
        options: &'a DecodeOptions, session: &'a DecodeSession, ring: &'a mut inflight::InflightRing,
        pools: &'a mut frame_tasks::RowPools, frames: &'a mut FrameStore, grain: &'a mut Vec<FilmGrainSlots>,
        newly: &'a mut Vec<usize>, xlayers: &'a mut XLayerTable, queue: &'a mut EmissionQueue<'q>,
    }
}

impl RunCtx<'_, '_> {
    def_fns! {
        fn limit_reached(&self) -> bool => output_frame_limit_reached(self.options, self.xlayers.total_emitted_count());
        fn charge_batch(&mut self) -> Result<bool> => self.queue.charge_batch(self.options, self.frames, self.xlayers, self.newly);
        fn drain_cmvs(&mut self) -> Result<()> => {
            let flushed = self.xlayers.take_pending_cmvs_flushed();
            if flushed.is_empty() { return Ok(()); }
            charge_emitted_outputs(self.options, self.frames, self.xlayers.total_emitted_count(), self.queue, &flushed)
        };
        fn ensure_output_plus_one(&self) -> Result<()> => {
            let next = checked_add(DecodeLimitName::MaxOutputFrames, self.xlayers.total_emitted_count() as u64, 1)?;
            ensure_output_frame_count_limit(self.options.limits(), next)
        };
        fn reclaim(&mut self) -> Result<()> =>
            reclaim_unowned_frames(self.frames, self.xlayers, self.queue, self.ring);
        fn admit_core(&mut self, xlayer: ExtendedLayerId, core: &FrameHeaderCore, off: ByteOffset) -> Result<()> => {
            let mut drained = false;
            loop {
                let seq = &self.xlayers.active(xlayer, off)?.sequence;
                match ensure_retained_frame_byte_limits_for_core(self.options.limits(), self.frames.retained_bytes, core, seq, off) {
                    Ok(()) => {
                        if self.ring.reserve(self.pools) { self.queue.drain_settled(self.frames)?; self.pools.retire_idle(); self.reclaim()?; }
                        return Ok(());
                    }
                    Err(DecodeError::Limit { .. }) if !drained => {}
                    Err(err) => return Err(err),
                }
                if !self.ring.harvest_oldest(self.pools) {
                    if let Some(rows) = self.session.rows() { self.pools.drain(rows); }
                    self.queue.flush(self.frames)?;
                    drained = true;
                } else {
                    self.queue.drain_settled(self.frames)?;
                }
                self.pools.retire_idle();
                self.reclaim()?;
            }
        };
        fn observe_global_and_cmvs(&mut self, prefix: &[ObuEnvelope<'_>], all_obus: &[ObuEnvelope<'_>], checked_rap: Option<(bool, bool)>) -> Result<()> => {
            let check_cmvs = self.xlayers.has_active_cmvs() && prefix.iter().any(|env| env.header.obu_type == ObuType::TemporalDelimiter);
            let (rap, clk) = if check_cmvs || prefix.iter().any(|env| env.header.obu_type == ObuType::Msdo && env.header.extended_layer_id.is_global()) {
                checked_rap.map_or_else(|| validate_tu_multistream_order(all_obus), Ok)?
            } else { (false, false) };
            let lcr = global_lcr_activation(self.xlayers, all_obus, prefix, clk)?;
            self.xlayers.observe_global_obus(prefix, false, rap, clk, lcr)?;
            self.drain_cmvs()
        };
        #[expect(clippy::too_many_arguments)]
        fn commit_frame(
            &mut self, frame: PipelineFrame, fidx: usize, core: &FrameHeaderCore, cand: &DecodePlannedObu, unit: &UnitBytes,
            first_in_tu: bool, emit_ok: bool, refresh_key_or_init: bool, tip_qp: bool, capture_before: bool,
        ) -> Result<()> => {
            let next_bytes = ensure_retained_frame_byte_limits(self.options.limits(), self.frames.retained_bytes, &frame)?;
            let hdr = cand.header();
            let update = frame_ref_update_from_core(core, cand.offset(), hdr.embedded_layer_id, hdr.temporal_layer_id)?;
            let prov = frame.provenance;
            self.frames.push(frame)?;
            self.session.observe_coded_frame(prov, cand, unit.view(), core, tip_qp);
            self.frames.retained_bytes = next_bytes;
            let (xlayer, hint) = (hdr.extended_layer_id, update.facts.order_hint);
            let (implicit, immediate, key_or_sw) = (core.implicit_output_frame == Some(true), core.immediate_output_frame == Some(true), is_key_or_switch(core));
            let (ordering, tu_limit) = {
                let layer = self.xlayers.active_mut(xlayer, cand.offset())?;
                let max_m = layer.sequence.general.max_mlayer_id;
                let (ord, lim) = (output_ordering(hint, hdr.embedded_layer_id, max_m), output_ordering(hint, EmbeddedLayerId::BASE, max_m));
                if !emit_ok { layer.scheduler.suppress(fidx); }
                layer.scheduler.refresh(update.refresh_frame_flags, fidx, ord, implicit, refresh_key_or_init, self.newly);
                (ord, lim)
            };
            self.charge_batch()?;
            let layer = self.xlayers.active_mut(xlayer, cand.offset())?;
            if capture_before && let Some(obs) = &self.session.observer { obs.capture_input(&layer.reference, self.frames); }
            layer.reference.update(fidx, &update, key_or_sw);
            layer.reference.note_frame(cand.obu_type(), first_in_tu, &update);
            if let Some(obs) = &self.session.observer { obs.publish_update(self.frames, fidx, &layer.reference, core, &update); }
            layer.in_band_long_term_prelude.note_frame(core, fidx);
            layer.scheduler.note_frame(cand.obu_type(), first_in_tu, tu_limit, immediate, implicit);
            if immediate && !layer.scheduler.already_emitted(fidx) {
                layer.scheduler.on_immediate(fidx, ordering, self.newly);
                self.charge_batch()?;
            }
            #[cfg(feature = "block-evidence")]
            if let Some(ev) = &self.session.block_evidence && let Some(frame) = self.frames.get(fidx) { ev.finish_frame(frame); }
            if self.session.rows().is_none() { self.ring.harvest_all(self.pools); }
            self.reclaim()
        };
        fn wait_for_frame_slot(&mut self) -> Result<()> => {
            self.ring.harvest_all(self.pools);
            self.queue.flush(self.frames)?;
            let rows = self.session.rows();
            let mut reclaim = || -> Result<bool> { self.pools.retire_idle(); self.reclaim()?; Ok(self.frames.try_reserve().is_some()) };
            if let Some(rows) = rows {
                let mut out = Ok(false);
                rows.wait(|| { out = reclaim(); !matches!(out, Ok(false)) });
                out?;
            } else {
                while !reclaim()? { std::thread::yield_now(); }
            }
            Ok(())
        };
        #[expect(clippy::too_many_arguments)]
        fn decode_unit['b](
            &mut self, input: &SourceUnit, all_obus: &[ObuEnvelope<'b>], selected: &mut Vec<ObuEnvelope<'b>>, mut filtered: bool,
            first: DecodePlannedObu, mut rest: impl Iterator<Item = Result<ObuEnvelope<'b>>>, scan: &mut CandidateScan,
            checked_rap: Option<(bool, bool)>, leading: bool, frame_rate: PipelineFrameRate,
        ) -> Result<()> => {
            let mut pending = Some(first);
            loop {
                if (leading || pending.is_none()) && self.frames.try_reserve().is_none() { self.wait_for_frame_slot()?; }
                let cand = if let Some(first) = pending.take() { first } else {
                    let Some(found) = scan.next(&mut rest, input.ivf_frame, self.options.limits())? else { break };
                    self.drain_cmvs()?;
                    if self.limit_reached() { break; }
                    if scan.selection_changed() { filtered = filter_record(scan.layer_filter(), all_obus, selected)?; }
                    found
                };
                let obus = if filtered { selected.as_slice() } else { all_obus };
                let (xlayer, kind) = (cand.header().extended_layer_id, cand.obu_type());
                let pos = frame_position(obus, &cand)?;
                let (env, prefix) = (obus[pos], frame_prefix(obus, pos)?);
                let ivf_idx = input.ivf_frame.map(IvfFrameContext::frame_index);
                if !matches!(kind, ObuType::ClosedLoopKey | ObuType::OpenLoopKey) {
                    let discard = kind.is_leading_frame() && self.xlayers.is_discarding_leading_frames(xlayer);
                    self.observe_global_and_cmvs(prefix, all_obus, checked_rap)?;
                    if !discard && self.limit_reached() { break; }
                    self.xlayers.note_celu_order(xlayer, env.offset)?;
                    self.xlayers.observe_other_non_global_prefix(prefix, xlayer)?;
                    if discard {
                        if let Some(layer) = self.xlayers.get_mut(xlayer) { layer.begin_discarded_leading_frame(); }
                        if self.limit_reached() { break; }
                        continue;
                    }
                    if kind != ObuType::RasFrame && !self.xlayers.contains(xlayer) {
                        let (rap, _) = checked_rap.map_or_else(|| validate_tu_multistream_order(all_obus), Ok)?;
                        if self.xlayers.should_skip_pre_rap_frame(xlayer, rap) {
                            self.xlayers.note_pre_rap_local_lcr(prefix, xlayer);
                            continue;
                        }
                        return Err(unsupported_at("missing_random_access_frame", env.offset, "decode runtime requires a closed-loop key, open-loop key, or RAS random-access frame"));
                    }
                }
                let display = ObuLocation { user_data: input.props.user_data, offset: ByteOffset::new(cand.offset().get() - input.bytes.view().base()) };
                let emit_ok = scan.layer_filter().is_layer_output_for(xlayer, env.header.embedded_layer_id, env.header.temporal_layer_id);
                let stop = match kind {
                    ObuType::LeadingSef | ObuType::RegularSef => self.decode_sef(obus, pos, prefix, env, ivf_idx, frame_rate, input.props, display, scan.layer_filter())?,
                    ObuType::LeadingTileGroup | ObuType::RegularTileGroup | ObuType::Switch | ObuType::RasFrame
                    | ObuType::LeadingTip | ObuType::RegularTip | ObuType::BridgeFrame => {
                        self.decode_inter(input, obus, pos, prefix, &cand, env, ivf_idx, frame_rate, display, emit_ok)?
                    }
                    ObuType::ClosedLoopKey | ObuType::OpenLoopKey => {
                        self.decode_key(input, obus, all_obus, pos, prefix, &cand, env, checked_rap, ivf_idx, frame_rate, display, emit_ok)?
                    }
                    _ => return Err(unsupported("non_frame_candidate_in_frame_loop", None, "internal invariant violation: non-frame-candidate obu reached the frame decode loop")),
                };
                if stop || self.limit_reached() { break; }
            }
            Ok(())
        };
        #[expect(clippy::too_many_arguments)]
        fn decode_sef(
            &mut self, obus: &[ObuEnvelope<'_>], pos: usize, prefix: &[ObuEnvelope<'_>], env: ObuEnvelope<'_>,
            ivf_idx: Option<usize>, frame_rate: PipelineFrameRate, props: crate::DataProps, display: ObuLocation,
            filter: &crate::bitstream::stream_plan::ActiveLayerFilter,
        ) -> Result<bool> => {
            let (xlayer, kind) = (env.header.extended_layer_id, env.header.obu_type);
            let layer = self.xlayers.active_mut(xlayer, env.offset)?;
            XLayerTable::apply_non_global_prefix(prefix, xlayer, &layer.sequence, &mut layer.output_effect_state, &mut layer.film_grain_slots)?;
            let first_in_tu = layer.begin_coded_picture();
            layer.scheduler.prepare_for_frame(kind, first_in_tu, self.newly);
            if self.charge_batch()? { return Ok(true); }
            let layer = self.xlayers.active_mut(xlayer, env.offset)?;
            layer.reference.prepare_for_frame(kind, first_in_tu);
            let oh_bits = layer.sequence.inter.as_ref().map_or(0, |iv| iv.order_hint_bits);
            let core = with_sample!(layer.sequence, T, {
                let state = layer.reference.state::<T>(self.frames)?;
                inter::parse_validated_inter_frame_core(env, &layer.sequence, &state, first_in_tu, |id| layer.output_effect_state.resolve_mfh_record(env, &layer.sequence, id), ivf_idx)?
            });
            let slot = core.frame_to_show_map_idx.ok_or_else(|| unsupported_at("sef_missing_frame_to_show_map_idx", env.offset, "show-existing-frame output requires frame_to_show_map_idx"))?;
            let src_idx = layer.reference.frame_index_for_slot(slot)?;
            let src = self.frames.get(src_idx).ok_or_else(|| unsupported_at("sef_reference_frame_unavailable", env.offset, "show-existing-frame output requires its retained decoded frame"))?;
            let derive_oh = core.derive_sef_order_hint == Some(true);
            let out_m = show_existing_output_layer(derive_oh, env.header.embedded_layer_id, src.embedded_layer_id);
            let out_t = if derive_oh { src.temporal_layer_id } else { env.header.temporal_layer_id };
            let emit_ok = filter.is_layer_output_for(xlayer, out_m, out_t);
            self.xlayers.check_tu_doh(xlayer, oh_bits, core.display_order_hint(), true, env.offset)?;
            let total = self.xlayers.total_emitted_count();
            if emit_ok { self.ensure_output_plus_one()?; }
            charge_emitted_outputs(self.options, self.frames, total, self.queue, self.newly)?;
            if output_frame_limit_reached(self.options, total) { return Ok(true); }
            let grain = {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let _ = layer.output_effect_state.prepare_frame(env, &core, &layer.sequence, first_in_tu, ivf_idx)?;
                layer.film_grain_slots.active_for_core(env, &core, &layer.sequence, env.offset)?
            };
            self.xlayers.observe_suffix_for_xlayer(frame_suffix(obus, pos), xlayer)?;
            let (sef_frame, ordering) = {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                if derive_oh { layer.reference.mark_sef_derive_output(slot, layer.scheduler.already_emitted(src_idx))?; }
                layer.reference.note_show_existing();
                let effects = self.xlayers.finish_frame(env, false, out_m)?;
                let src = self.frames.get(src_idx).ok_or_else(missing_display_frame)?;
                let sef_frame = PipelineFrame {
                    display_grain: grain, frame_rate: effects.frame_rate(frame_rate), output_effects: effects,
                    frame_cdfs: src.frame_cdfs.clone(), motion_field: src.motion_field.clone(), ccso_header: src.ccso_header.clone(),
                    ccso_grid: src.ccso_grid.clone(), segment_ids: src.segment_ids.clone(), extended_layer_id: env.header.extended_layer_id,
                    embedded_layer_id: out_m, temporal_layer_id: out_t, props, provenance: PictureProvenance { display, ..src.provenance },
                    frame: src.frame.alias(),
                };
                let ord = core.display_order_hint().ok_or_else(|| unsupported_at("sef_missing_display_order_hint", env.offset, "show-existing-frame output requires a derived display order hint"))?;
                (sef_frame, ord)
            };
            let next_bytes = ensure_retained_frame_byte_limits(self.options.limits(), self.frames.retained_bytes, &sef_frame)?;
            let fidx = self.frames.len();
            self.frames.push(sef_frame)?;
            self.frames.retained_bytes = next_bytes;
            {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let max_m = layer.sequence.general.max_mlayer_id;
                layer.scheduler.note_frame(kind, first_in_tu, output_ordering(ordering, EmbeddedLayerId::BASE, max_m), true, false);
                if !emit_ok { layer.scheduler.suppress(fidx); }
                layer.scheduler.on_immediate(fidx, output_ordering(ordering, out_m, max_m), self.newly);
            }
            self.charge_batch()?;
            self.reclaim()?;
            Ok(false)
        };
        #[expect(clippy::too_many_arguments)]
        fn decode_inter(
            &mut self, input: &SourceUnit, obus: &[ObuEnvelope<'_>], pos: usize, prefix: &[ObuEnvelope<'_>],
            cand: &DecodePlannedObu, env: ObuEnvelope<'_>, ivf_idx: Option<usize>, frame_rate: PipelineFrameRate,
            display: ObuLocation, emit_ok: bool,
        ) -> Result<bool> => {
            let (xlayer, kind) = (env.header.extended_layer_id, env.header.obu_type);
            let init_layer = kind == ObuType::RasFrame && !self.xlayers.contains(xlayer);
            if init_layer {
                let senv = prefix.iter().rev().find(|obu| obu.header.obu_type == ObuType::SequenceHeader && obu.header.extended_layer_id == xlayer).copied()
                    .ok_or_else(|| unsupported_at("missing_sequence_header", env.offset, "decode runtime requires a sequence header before the first RAS frame of an extended layer"))?;
                let seq = parse_sequence(senv)?;
                validate_sequence(&seq, senv.offset)?;
                let num_refs = require_num_ref_frames(&seq, None, "multi-frame decode requires the sequence inter config (NumRefFrames)")?;
                let seq_loc = ObuLocation { user_data: input.props.user_data, offset: ByteOffset::new(senv.offset.get() - input.bytes.view().base()) };
                self.xlayers.init_layer(xlayer, prefix, seq, senv.offset, seq_loc, num_refs, false, self.grain)?;
                self.frames.ensure_capacity_for_layers(self.xlayers.len(), self.ring.capacity());
            }
            let layer = self.xlayers.active_mut(xlayer, env.offset)?;
            if !init_layer { XLayerTable::apply_non_global_prefix(prefix, xlayer, &layer.sequence, &mut layer.output_effect_state, &mut layer.film_grain_slots)?; }
            let first_in_tu = if init_layer { true } else { layer.begin_coded_picture() };
            let bd = layer.sequence.general.bit_depth_idc;
            layer.scheduler.prepare_for_frame(kind, first_in_tu, self.newly);
            if self.charge_batch()? { return Ok(true); }
            self.xlayers.active_mut(xlayer, env.offset)?.reference.prepare_for_frame(kind, first_in_tu);
            let (fidx, rows, backend) = (self.frames.len(), self.session.rows(), self.session.backend().backend());
            let (slot, core, products, motion) = with_sample_bit_depth!(bd, T, {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let mut state = layer.reference.state::<T>(self.frames)?;
                let mut act = inter::parse_inter_frame_activation(env, &layer.sequence, &state, first_in_tu, ivf_idx)?;
                if kind == ObuType::RasFrame && layer.decoding_initial_tu {
                    layer.in_band_long_term_prelude.validate_required(&act, &layer.reference, env.offset)?;
                }
                if matches!(kind, ObuType::Switch | ObuType::RasFrame) && act.restricted_prediction_switch == Some(true) {
                    drop(state);
                    let slots = layer.reference.restrict_references_for_switch(env.header.embedded_layer_id, layer.sequence.general.mlayer_dependency_map.presence_map());
                    layer.scheduler.restrict_slots(&slots, self.newly);
                    if self.charge_batch()? { return Ok(true); }
                    let layer = self.xlayers.active(xlayer, env.offset)?;
                    state = layer.reference.state::<T>(self.frames)?;
                    act = inter::parse_inter_frame_activation(env, &layer.sequence, &state, first_in_tu, ivf_idx)?;
                }
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let oh_bits = layer.sequence.inter.as_ref().map_or(0, |iv| iv.order_hint_bits);
                let core = inter::resolve_inter_frame_core(act, env, &layer.sequence, &state, first_in_tu, |id| layer.output_effect_state.resolve_mfh_record(env, &layer.sequence, id), ivf_idx)?;
                state.header_state.saved_gm = None;
                state.header_state.lr_frame_filter_taps = None;
                if init_layer { layer.in_band_long_term_prelude.validate_required(&core, &layer.reference, env.offset)?; }
                let core = self.frames.share_core(core)?;
                let user_qm = layer.output_effect_state.prepare_frame(env, &core, &layer.sequence, first_in_tu, ivf_idx)?;
                self.xlayers.check_msdo_frame_limits(xlayer, None, &core, env.offset)?;
                let is_out = frame_is_output(&core);
                self.xlayers.check_tu_doh(xlayer, oh_bits, core.display_order_hint(), is_out, env.offset)?;
                if emit_ok && is_out { self.ensure_output_plus_one()?; }
                self.admit_core(xlayer, &core, env.offset)?;
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let split = rows.filter(|_| inter::splittable_inter_frame(kind, &core));
                #[cfg(feature = "block-evidence")]
                let observation = select_evidence(self.session, display, layer.sequence_location, env.header);
                #[cfg(feature = "block-evidence")]
                let split = allow_split(split, &observation);
                let _user_qm = FrameUserQmScope::install(user_qm);
                let _qm = FrameQmScope::install(frame_engine::intra::build_frame_qm_levels(&core));
                if let Some(rows) = split {
                    push_split_inter::<T>(
                        self.pools, rows, self.ring, self.frames, self.options, &layer.sequence, &mut layer.shared_sequence,
                        cand, &input.bytes, core, state, fidx, #[cfg(feature = "block-evidence")] observation,
                    )?
                } else if kind.is_tip_frame() {
                    let (slot, finish, geometry, products, motion) = frame_tasks::reserve_tip_output(&core, &layer.sequence, T::BIT_DEPTH, T::erase, self.frames, self.ring, fidx)?;
                    let pubs = products.handles();
                    let entropy = inter::entropy_dependencies(&core, &layer.sequence, &state);
                    let motion_deps = core.inter.as_ref().map_or_else(reference_buffer::RefSlots::default, |iv| state.motion_dependencies(&iv.ref_frame_idx));
                    let core_ref = Arc::clone(&core);
                    self.pools.push_tip::<T>(backend, rows, self.options, frame_tasks::TipFrameInputs {
                        #[cfg(feature = "block-evidence")] timer: observation.timer,
                        candidate: cand.clone(), core, sequence: share_sequence(&mut layer.shared_sequence, &layer.sequence),
                        reference: state, geometry, products, motion: motion.clone(), finish, entropy, motion_deps,
                    })?;
                    (slot, core_ref, pubs, motion)
                } else {
                    walk_and_settle::<T>(
                        backend, rows, self.pools, self.ring, self.frames, cand, input.bytes.view(), core, &layer.sequence,
                        self.options, Some(&state), fidx, #[cfg(feature = "block-evidence")] observation,
                    )?
                }
            });
            let (grain, seq_loc, tip_qp) = {
                let layer = self.xlayers.active(xlayer, env.offset)?;
                let grain = layer.film_grain_slots.active_for_core(env, &core, &layer.sequence, env.offset)?;
                let tip_qp = core.obu_type.is_tip_frame() && !layer.sequence.inter.as_ref().is_some_and(|iv| iv.enable_tip_explicit_qp);
                (grain, layer.sequence_location, tip_qp)
            };
            self.xlayers.observe_suffix_for_xlayer(frame_suffix(obus, pos), xlayer)?;
            let effects = self.xlayers.finish_frame(env, init_layer, env.header.embedded_layer_id)?;
            let frame = PipelineFrame::from_products(slot, products, motion, Some(Arc::clone(&core)), grain, effects, frame_rate, env.header, input.props, PictureProvenance::direct(display, seq_loc));
            self.commit_frame(frame, fidx, &core, cand, &input.bytes, first_in_tu, emit_ok, is_key_or_switch(&core) || init_layer, tip_qp, true)?;
            Ok(false)
        };
        #[expect(clippy::too_many_arguments)]
        fn decode_key(
            &mut self, input: &SourceUnit, obus: &[ObuEnvelope<'_>], all_obus: &[ObuEnvelope<'_>], pos: usize,
            prefix: &[ObuEnvelope<'_>], cand: &DecodePlannedObu, env: ObuEnvelope<'_>, checked_rap: Option<(bool, bool)>,
            ivf_idx: Option<usize>, frame_rate: PipelineFrameRate, display: ObuLocation, emit_ok: bool,
        ) -> Result<bool> => {
            let (xlayer, kind) = (env.header.extended_layer_id, env.header.obu_type);
            let starts_new_seq = kind == ObuType::ClosedLoopKey;
            let seq_env = if starts_new_seq {
                key_sequence_envelope(obus, pos, |id| self.xlayers.available_mfh_sequence(xlayer, id))?
            } else {
                prefix.iter().rev().find(|obu| obu.header.obu_type == ObuType::SequenceHeader).copied()
            };
            let (seq, seq_off, seq_loc) = if let Some(senv) = seq_env {
                let prev = self.xlayers.available_sequence(xlayer).map(|(seq, _)| seq);
                let parsed = frame_lifecycle::parse_sequence_reusing(senv, prev)?;
                validate_sequence(&parsed, senv.offset)?;
                let loc = ObuLocation { user_data: input.props.user_data, offset: ByteOffset::new(senv.offset.get() - input.bytes.view().base()) };
                (parsed, senv.offset, loc)
            } else if let Some((seq, loc)) = self.xlayers.available_sequence(xlayer) {
                (seq.clone(), env.offset, loc)
            } else {
                return Err(unsupported_at("missing_sequence_header", env.offset, "decode runtime requires a sequence header before the first frame of an extended layer"));
            };
            let num_refs = require_num_ref_frames(&seq, Some(seq_off), "multi-frame decode requires the active sequence inter config (NumRefFrames)")?;
            if !starts_new_seq && let Some(layer) = self.xlayers.get(xlayer) && num_refs != layer.reference.len() {
                return Err(unsupported_at("olk_reference_buffer_size_change", env.offset, "open-loop-key sequence activation changed NumRefFrames inside the active coded video sequence"));
            }
            self.observe_global_and_cmvs(prefix, all_obus, checked_rap)?;
            if self.limit_reached() { return Ok(true); }
            self.xlayers.note_celu_order(xlayer, env.offset)?;
            self.xlayers.observe_other_non_global_prefix(prefix, xlayer)?;
            let init_layer = !self.xlayers.contains(xlayer);
            if init_layer {
                self.xlayers.init_layer(xlayer, prefix, seq.clone(), seq_off, seq_loc, num_refs, !starts_new_seq, self.grain)?;
                self.frames.ensure_capacity_for_layers(self.xlayers.len(), self.ring.capacity());
            } else {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                XLayerTable::apply_non_global_prefix(prefix, xlayer, &seq, &mut layer.output_effect_state, &mut layer.film_grain_slots)?;
                if starts_new_seq || seq_env.is_some() { self.xlayers.validate_xlayer_lcr(xlayer, &seq, seq_off, false)?; }
            }
            let first_in_tu = if init_layer { true } else {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let first = layer.begin_coded_picture();
                if !first && layer.decoding_initial_tu && !starts_new_seq { layer.discard_leading_frames = true; }
                first
            };
            if !starts_new_seq && !init_layer {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                layer.scheduler.prepare_for_frame(kind, first_in_tu, self.newly);
                layer.reference.prepare_for_frame(kind, first_in_tu);
                if self.charge_batch()? { return Ok(true); }
            }
            let (core, user_qm, grain) = {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                let core = if starts_new_seq {
                    parse_key_core_with_effects(env, &seq, &layer.output_effect_state, true, None)?
                } else {
                    with_sample!(seq, T, {
                        let state = layer.reference.state::<T>(self.frames)?;
                        parse_key_core_with_effects(env, &seq, &layer.output_effect_state, first_in_tu, Some(&state.header_state))?
                    })
                };
                if layer.decoding_initial_tu { layer.in_band_long_term_prelude.validate_required(&core, &layer.reference, env.offset)?; }
                ensure_intra_header_complete(&core, env.offset)?;
                let user_qm = layer.output_effect_state.prepare_frame(env, &core, &seq, first_in_tu, ivf_idx)?;
                let grain = layer.film_grain_slots.active_for_core(env, &core, &seq, env.offset)?;
                (core, user_qm, grain)
            };
            self.xlayers.check_msdo_frame_limits(xlayer, Some(&seq), &core, env.offset)?;
            self.xlayers.check_tu_doh(xlayer, seq.inter.as_ref().map_or(0, |iv| iv.order_hint_bits), core.display_order_hint(), frame_is_output(&core), env.offset)?;
            if let Some(obs) = &self.session.observer && let Some(layer) = self.xlayers.get(xlayer) { obs.capture_input(&layer.reference, self.frames); }
            if starts_new_seq && !init_layer {
                let key_ref = reference_buffer::RuntimeReferenceBuffer::new(num_refs)?;
                self.xlayers.active_mut(xlayer, env.offset)?.scheduler.start_new_sequence(num_refs, self.newly);
                let stop = self.charge_batch()?;
                if let Some(layer) = self.xlayers.get_mut(xlayer) { layer.reference.restart(key_ref); }
                self.reclaim()?;
                if stop { return Ok(true); }
            }
            if !init_layer && let Some(layer) = self.xlayers.get_mut(xlayer) {
                if layer.sequence != seq { layer.sequence = seq; layer.shared_sequence = None; }
                layer.sequence_location = seq_loc;
            }
            self.xlayers.observe_suffix_for_xlayer(frame_suffix(obus, pos), xlayer)?;
            let effects = self.xlayers.finish_frame(env, true, env.header.embedded_layer_id)?;
            self.admit_core(xlayer, &core, env.offset)?;
            let fidx = self.frames.len();
            let frame = {
                let layer = self.xlayers.active_mut(xlayer, env.offset)?;
                decode_key_frame_with_effects(
                    self.session.rows(), self.session.backend().backend(), self.pools, self.ring, self.frames,
                    Some((&input.bytes, &mut layer.shared_sequence)), fidx, input.bytes.view(), self.options, cand, env,
                    core.clone(), &layer.sequence, frame_rate, grain, user_qm, effects, input.props,
                    PictureProvenance::direct(display, seq_loc),
                    #[cfg(feature = "block-evidence")] select_evidence(self.session, display, seq_loc, env.header),
                )?
            };
            self.commit_frame(frame, fidx, &core, cand, &input.bytes, first_in_tu, emit_ok, true, false, false)?;
            Ok(false)
        };
    }
}

def_fns! {
    fn global_lcr_activation(xlayers: &XLayerTable, obus: &[ObuEnvelope<'_>], prefix: &[ObuEnvelope<'_>], tu_has_clk: bool) -> Result<Option<ByteOffset>> => {
        if !tu_has_clk || !xlayers.has_active_cmvs() || prefix.iter().any(|env| env.header.obu_type == ObuType::Msdo) { return Ok(None); }
        xlayers.global_lcr_activation_in_tu(obus)
    };
    fn scan_record_prefix['a](
        scan: &mut CandidateScan, cursor: &mut (impl Iterator<Item = Result<ObuEnvelope<'a>>> + Clone),
        ivf_frame: Option<IvfFrameContext>, limits: crate::DecodeLimits, first_record: bool, obus: &mut Vec<ObuEnvelope<'a>>,
    ) -> Result<Option<DecodePlannedObu>> => {
        let start = cursor.clone();
        let (mut consumed, mut overflow) = (0, false);
        let first = scan.next(cursor.by_ref().inspect(|item| {
            consumed += 1;
            if let Ok(env) = item && !env.header.obu_type.is_reserved() {
                if obus.len() < obus.capacity() { obus.push(*env); } else { overflow = true; }
            }
        }), ivf_frame, limits)?;
        if overflow && (first.is_some() || first_record) { obus.clear(); runtime_obus(start.take(consumed), obus)?; }
        Ok(first)
    };
    fn decode_frames_in_order(
        source: &mut dyn UnitSource, options: &DecodeOptions, preflight: &mut dyn FnMut(Option<IvfHeader>) -> Result<()>,
        queue: &mut EmissionQueue<'_>, session: &DecodeSession, retained: &mut frame_store::RetainedDecode, xlayers: &mut XLayerTable,
    ) -> Result<()> => {
        options.validate_selections()?;
        let (mut scan, mut skipped, mut leading, mut eof) = (CandidateScan::new(options), Vec::<UnitBytes>::new(), true, ByteOffset::new(0));
        let missing_cand = || unsupported("missing_frame_candidate", None, "decode runtime requires one selected key frame candidate");
        let frame_store::RetainedDecode { ring, pools, frames, input_scratch, grain, newly } = retained;
        let mut ctx = RunCtx { options, session, ring, pools, frames, grain, newly, xlayers, queue };
        for record in 0.. {
            while source.await_input() { if !leading { ctx.queue.flush(ctx.frames)?; } }
            let Some(input) = source.next_unit(&mut input_scratch.records)? else {
                if record == 0 { return Ok(()); }
                scan.finish_eof(eof)?;
                if leading { return Err(missing_cand()); }
                ctx.drain_cmvs()?;
                break;
            };
            let bytes = input.bytes.view();
            input_scratch.last_record_bytes = bytes.bytes().len();
            eof = ByteOffset::new(bytes.end());
            let mut obus = recycle(core::mem::take(&mut input_scratch.obus));
            let mut selected = recycle(core::mem::take(&mut input_scratch.selected));
            let skipped_rec = (|| -> Result<bool> {
                let mut cursor = unit_obus(bytes);
                let first = scan_record_prefix(&mut scan, &mut cursor, input.ivf_frame, options.limits(), record == 0, &mut obus)?;
                let filter = scan.layer_filter();
                if first.is_none() {
                    if record != 0 { return Ok(true); }
                    if let Some((rap, clk)) = skipped_leading_unit(filter, &mut obus)? {
                        ctx.xlayers.observe_global_obus(&obus, true, rap, clk, None)?;
                        return Ok(false);
                    }
                }
                if !skipped.is_empty() {
                    let mut orig = Vec::new();
                    let mut sel = recycle(core::mem::take(&mut selected));
                    let res = skipped.iter().try_for_each(|unit| {
                        orig.clear();
                        runtime_obus(unit_obus(unit.view()), &mut orig)?;
                        let (rap, clk) = check_unit(&orig, None)?;
                        let pref = if filter_record(filter, &orig, &mut sel)? { &sel } else { &orig };
                        let lcr = global_lcr_activation(ctx.xlayers, &orig, pref, clk)?;
                        ctx.xlayers.observe_skipped(pref, rap, clk, lcr)
                    });
                    selected = recycle(sel);
                    res?;
                    skipped.clear();
                }
                let tail = obus.len();
                let has_reserved = runtime_obus(cursor.clone(), &mut obus)?;
                let checked_rap = (record != 0).then(|| check_unit(&obus, first.as_ref().map(DecodePlannedObu::obu_type))).transpose()?;
                let filtered = filter_record(filter, &obus, &mut selected)?;
                if leading {
                    require_inter_frame_units(&obus, 1, "unexpected_leading_obu_after_key")?;
                    let pref = if filtered { &selected } else { &obus };
                    if let Err(err) = require_leading_frame_unit(pref) {
                        if filter.extended_filtering_disabled() { return Err(err); }
                        validate_tu_multistream_order(&obus)?;
                        if find_multistream_leading_rap_unit(&obus).is_none() { return Err(err); }
                    }
                    preflight(source.ivf_header())?;
                } else {
                    ctx.drain_cmvs()?;
                    if ctx.limit_reached() { return Ok(false); }
                }
                let first = first.ok_or_else(missing_cand)?;
                let mut cached = obus[tail..].iter().copied().map(Ok);
                let rest = core::iter::from_fn(|| if has_reserved { cursor.next() } else { cached.next() });
                let rate = source.ivf_header().map_or(PipelineFrameRate::ANNEX_B_DEFAULT, PipelineFrameRate::from_ivf_header);
                ctx.decode_unit(&input, &obus, &mut selected, filtered, first, rest, &mut scan, checked_rap, leading, rate)?;
                leading = false;
                Ok(false)
            })();
            input_scratch.obus = recycle(obus);
            input_scratch.selected = recycle(selected);
            if skipped_rec? { skipped.push(input.bytes); continue; }
            if ctx.limit_reached() { break; }
        }
        if !ctx.limit_reached() {
            ctx.xlayers.check_global_lcr_group()?;
            for pos in 0..ctx.xlayers.len() {
                ctx.xlayers.flush_layer(pos, ctx.newly);
                if ctx.charge_batch()? { break; }
            }
        }
        ctx.queue.flush(ctx.frames)?;
        ctx.ring.harvest_all(ctx.pools);
        ctx.reclaim()
    };
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
