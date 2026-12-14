// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::pipeline::frame_tasks::SplitSample;
use crate::prediction::inter::InterReferenceState;
use crate::test_support::decoded_frame;
use splot_recon::ReferenceSlot;

fn pool() -> Arc<crate::support::decode_buffers::DecodeBuffers> {
    crate::support::decode_buffers::DecodeBuffers::new()
}

fn nz(v: usize) -> NonZeroUsize {
    NonZeroUsize::new(v).unwrap()
}

fn next_luma(ring: &InflightRing, info: DecodedFrameInfo) -> *const u8 {
    let mut planes =
        splot_recon::FramePlaneSamples::default().with_pool(Some(ring.buffers.planes()));
    splot_recon::CurrentFrameWorkspace::<u8>::new_recycled_for_frame(
        info,
        ring.buffers.kernels(),
        &mut planes,
        false,
    )
    .unwrap()
    .samples(splot_recon::PlaneId::Y)
    .unwrap()
    .as_ptr()
}

fn pending_entry(
    ring: &mut InflightRing,
    frame_index: usize,
) -> (FrameSlotWriter<u8>, FinishReportWriter) {
    let (slot, writer) = RefFrameSlot::pending(decoded_frame(4, 4).info()).unwrap();
    let report = Arc::new(CompletionCell::new());
    ring.push(InflightEntry {
        frame_index,
        slot: PipelineFrameSlot::Eight(slot),
        report: Arc::clone(&report),
    });
    (
        writer,
        FinishReportWriter {
            cell: report,
            outcome: FinishOutcome::default(),
        },
    )
}

#[test]
fn buffer_retirement_ownership_and_slot_lifecycle() {
    let ring = InflightRing::new(nz(1), pool(), 1);
    let info = decoded_frame(128, 128).info();
    let frame = splot_recon::CurrentFrameWorkspace::<u8>::new(info, 0)
        .unwrap()
        .freeze()
        .unwrap();
    let ptr = frame
        .plane(splot_recon::PlaneId::Y)
        .unwrap()
        .samples()
        .as_ptr();
    ring.keep_frame_planes(PipelineFrameSlot::completed(PipelineDecodedFrame::Eight(
        SharedFrame::new(frame),
    )));
    assert_eq!(next_luma(&ring, info), ptr);

    let frame = SharedFrame::new(decoded_frame(128, 128));
    let reader = frame.share();
    let held_ptr = reader.get().y().samples().as_ptr();
    ring.keep_frame_planes(PipelineFrameSlot::completed(PipelineDecodedFrame::Eight(
        frame,
    )));
    assert_ne!(next_luma(&ring, info), held_ptr);
    drop(reader);

    let f8 = decoded_frame(8, 4);
    let info8 = f8.info();
    let (slot, writer) = RefFrameSlot::pending(info8).unwrap();
    let shared = slot.share();
    assert!(!slot.is_settled() && slot.try_frozen().is_none() && slot.ready().is_err());
    assert_eq!(slot.info(), info8);
    writer.complete(f8);
    assert!(slot.is_settled() && !slot.is_sole_handle());
    assert_eq!(slot.try_frozen().map(DecodedFrame::info), Some(info8));
    assert_eq!(shared.try_frozen().map(DecodedFrame::info), Some(info8));
    assert_eq!(slot.wait_ready().unwrap().get().info(), info8);
    assert!(slot.wait_settled().is_ok());
    drop(shared);
    assert!(slot.is_sole_handle());

    let (slot, writer) = RefFrameSlot::<u8>::pending(decoded_frame(8, 8).info()).unwrap();
    let progress = slot.progress().unwrap();
    progress.begin(&[(0, 4), (4, 8)]).unwrap();
    progress.publish(0);
    assert!(progress.published_luma_rows() == 4 && slot.hold_samples().is_some());
    drop(writer);
    assert!(
        slot.is_settled()
            && progress.published_luma_rows() == 0
            && slot.hold_samples().is_none()
            && slot.try_frozen().is_none()
            && slot.ready().is_err()
            && slot.wait_ready().is_err()
            && slot.wait_settled().is_err()
    );
}

#[test]
fn terminal_publication_waits_for_slots_aliases_and_reference_gates() {
    for (aliased, succeed) in [(false, true), (true, true), (false, false)] {
        let f = decoded_frame(8, 4);
        let (slot, writer) = RefFrameSlot::pending(f.info()).unwrap();
        let progress = slot.progress().unwrap();
        let waiter = if aliased { slot.alias() } else { slot.share() };
        if !succeed {
            progress.begin(&[(0, 2), (2, 4)]).unwrap();
            progress.publish(0);
            assert_eq!(progress.published_luma_rows(), 2);
            assert!(slot.cell.set(SlotValue::Failed).is_ok());
        } else {
            assert!(slot.cell.set(SlotValue::Ready(SharedFrame::new(f))).is_ok());
        }
        assert!(waiter.is_settled() && (!aliased || (waiter.aliased && !waiter.is_terminal())));
        let publisher = Arc::clone(&writer.progress);
        let t = splot_parallel::spawn_thread("pub", move || publisher.publish_terminal(succeed))
            .unwrap();
        assert_eq!(waiter.wait_settled().is_ok(), succeed);
        assert_eq!(progress.published_luma_rows(), if succeed { 4 } else { 0 });
        if aliased {
            assert!(waiter.is_terminal());
        }
        t.join().unwrap();
        drop(writer);
    }

    let f = decoded_frame(8, 4);
    let info = f.info();
    let (failed, fw) = RefFrameSlot::<u8>::pending(info).unwrap();
    let (late, lw) = RefFrameSlot::<u8>::pending(info).unwrap();
    drop(fw);
    assert!(late.cell.set(SlotValue::Ready(SharedFrame::new(f))).is_ok());
    let mut refs = InterReferenceState::<u8>::with_slot_count(2).unwrap();
    refs.put(ReferenceSlot::new(0).unwrap(), failed).unwrap();
    refs.put(ReferenceSlot::new(1).unwrap(), late.share())
        .unwrap();
    let gate = refs.pixel_reference_gate([u32::MAX, 0, 0, 7, 1, 1]);
    let lp = late.progress().unwrap();
    let publisher = Arc::clone(&lw.progress);
    let t = splot_parallel::spawn_thread("pub", move || publisher.publish_terminal(true)).unwrap();
    assert!(gate.wait().is_err() && lp.published_luma_rows() == 4);
    t.join().unwrap();
    drop(lw);
}

#[test]
fn inflight_ring_harvest_failure_ordering_and_scratch_recycling() {
    let mut pools = RowPools::new(1, 1, &pool());
    let mut r1 = InflightRing::new(NonZeroUsize::MIN, pool(), 1);
    r1.reserve(&mut pools);
    assert!(r1.entries.is_empty() && r1.take_failure().is_none());

    let mut r3 = InflightRing::new(nz(3), pool(), 1);
    let entries: Vec<_> = (0..3).map(|i| pending_entry(&mut r3, i)).collect();
    for (w, rep) in entries {
        w.complete(decoded_frame(4, 4));
        drop(rep);
    }
    r3.reserve(&mut pools);
    assert_eq!(r3.entries.len(), 2);
    assert_eq!(r3.entries.front().map(|e| e.frame_index), Some(1));
    r3.harvest_all(&mut pools);
    assert!(r3.entries.is_empty());

    let mut r2 = InflightRing::new(nz(2), pool(), 1);
    let (w0, rep0) = pending_entry(&mut r2, 0);
    w0.complete(decoded_frame(4, 4));
    drop(rep0);
    r2.reserve(&mut pools);
    assert!(r2.holds(0));
    let (w1, rep1) = pending_entry(&mut r2, 1);
    w1.complete(decoded_frame(4, 4));
    drop(rep1);
    r2.reserve(&mut pools);
    assert!(!r2.holds(0) && r2.holds(1) && r2.entries.len() == 1);
    r2.harvest_all(&mut pools);
    assert!(!r2.holds(1));

    let mut rf = InflightRing::new(nz(4), pool(), 1);
    for (idx, reason) in [(2, "later_failure"), (1, "earlier_failure")] {
        let (w, mut rep) = pending_entry(&mut rf, idx);
        rep.outcome.error = Some(unsupported(reason, None, "test filter phase failure"));
        drop((w, rep));
    }
    rf.harvest_all(&mut pools);
    let fail = rf.take_failure().unwrap();
    assert!(format!("{fail:?}").contains("earlier_failure") && rf.take_failure().is_none());

    let mut rr = InflightRing::new(nz(2), pool(), 1);
    let _ = u8::pools(&mut pools);
    let (w, mut rep) = pending_entry(&mut rr, 0);
    let mut recs = FrameFilterRecords::default();
    recs.deblock_blocks.reserve(64);
    recs.cdef_grid_values.reserve(32);
    recs.cdef_strengths.reserve(8);
    recs.tx_skip_grid_values.reserve(128);
    rep.outcome.records = Some(recs);
    w.complete(decoded_frame(4, 4));
    assert!(
        rr.entries
            .front()
            .is_some_and(|e| e.slot.is_settled() && !e.report.is_set())
    );
    drop(rep);
    assert!(rr.entries.front().is_some_and(|e| e.report.is_set()));
    rr.harvest_all(&mut pools);
    let eight = &u8::pools(&mut pools).scratch;
    let (cg, cs, ts) = eight.derived_filter_record_capacities();
    assert!(eight.frame_filter_records_capacity() >= 64 && cg >= 32 && cs >= 8 && ts >= 128);
    assert_eq!(
        u16::pools(&mut pools)
            .scratch
            .frame_filter_records_capacity(),
        0
    );

    let mut rfail = InflightRing::new(nz(2), pool(), 1);
    let (_slot, finish) = reserve_pending_slot(
        decoded_frame(4, 4).info(),
        true,
        PipelineFrameSlot::Eight,
        &mut rfail,
        &mut crate::pipeline::FrameStore::new(2),
        0,
    )
    .unwrap();
    finish.fail(unsupported("reported_finish_failure", None, "test"));
    assert!(rfail.entries.front().is_some_and(|e| e.report.is_set()));
    rfail.harvest_all(&mut pools);
    assert!(format!("{:?}", rfail.take_failure().unwrap()).contains("reported_finish_failure"));
}

#[test]
fn report_and_slot_reuse_preserve_storage_identity() {
    let mut ring = InflightRing::new(NonZeroUsize::MIN, pool(), 1);
    let addrs: Vec<_> = ring.reports.iter().map(Arc::as_ptr).collect();
    let mut prev: Option<FinishReport> = None;
    for i in 0..1200 {
        let rep = ring.reserve_report().unwrap();
        assert!(rep.get().is_none() && addrs.contains(&Arc::as_ptr(&rep)));
        let mut w = FinishReportWriter {
            cell: Arc::clone(&rep),
            outcome: FinishOutcome::default(),
        };
        let failed = i % 2 == 0;
        if failed {
            w.outcome.error =
                Some(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into());
        }
        drop(w);
        assert_eq!(rep.get().unwrap().lock().error.is_some(), failed);
        if let Some(p) = prev.as_ref() {
            assert!(p.get().is_some());
        }
        prev = Some(rep);
    }
    drop(prev);
    let held = ring.reports.clone();
    assert!(ring.reserve_report().is_err());
    drop(held);
    assert!(ring.reserve_report().unwrap().get().is_none());
    assert_eq!(
        ring.reports.iter().map(Arc::as_ptr).collect::<Vec<_>>(),
        addrs
    );

    let buffers = pool();
    let info = decoded_frame(8, 8).info();
    let mut planes = splot_recon::FramePlaneSamples::default();
    let ws = |p: &mut splot_recon::FramePlaneSamples<u8>| {
        splot_recon::CurrentFrameWorkspace::new_recycled_for_frame(
            info,
            splot_recon::KernelSelection::default(),
            p,
            false,
        )
        .unwrap()
    };
    let (mut slot, writer) =
        RefFrameSlot::<u8>::pending_recycled(ws(&mut planes), Some(&buffers)).unwrap();
    let (cell, prog) = (
        Arc::as_ptr(&slot.cell),
        Arc::as_ptr(slot.progress.as_ref().unwrap()),
    );
    drop(writer);
    for cycle in 0..1200 {
        assert!(slot.can_reuse());
        let (next, writer) = slot.reuse_pending(ws(&mut planes), &buffers).unwrap();
        slot = next;
        assert_eq!(
            (
                Arc::as_ptr(&slot.cell),
                Arc::as_ptr(slot.progress.as_ref().unwrap())
            ),
            (cell, prog)
        );
        assert!(!slot.is_settled() && PublishedFrame::of_slot(&slot).is_none());
        writer.progress.begin(&[(0, 8)]).unwrap();
        let lease = writer.progress.direct_stripe(0).unwrap();
        drop(writer);
        assert!(!slot.can_reuse() && slot.retire_frame().is_none());
        drop(lease);
        assert!(slot.can_reuse());
        if cycle % 2 == 0 {
            slot = slot
                .reuse_completed(SharedFrame::new(decoded_frame(8, 8)))
                .unwrap();
            assert!(slot.progress().is_none());
            assert_eq!(Arc::as_ptr(slot.progress.as_ref().unwrap()), prog);
            planes = slot.retire_frame().unwrap().into_plane_samples();
        }
    }
}
