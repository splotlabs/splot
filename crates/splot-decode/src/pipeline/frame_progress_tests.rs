// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{
    BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId, PlaneRect, PlaneSize,
    ReconSample,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;

use super::{FROZEN, FrameProgress, PublishedFrame};
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::prediction::inter::reference::HeldFrameSamples;

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
fn info(w: usize, h: usize, fmt: PixelFormat) -> DecodedFrameInfo {
    DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, fmt, PlaneSize::new(w, h).unwrap(), PlaneRect::new(0, 0, w, h).unwrap()).unwrap()
}
fn new_progress(w: usize, h: usize, fmt: PixelFormat) -> FrameProgress<u8> { FrameProgress::new(info(w, h, fmt)).unwrap() }
fn pending<T: ReconSample>(w: usize, h: usize, fmt: PixelFormat) -> (RefFrameSlot<T>, FrameSlotWriter<T>, Arc<FrameProgress<T>>) {
    let (slot, writer) = RefFrameSlot::pending(info(w, h, fmt)).unwrap();
    let progress = writer.progress_handle();
    (slot, writer, progress)
}
fn fill_stripe<T: ReconSample>(progress: &Arc<FrameProgress<T>>, idx: usize, val: T) -> bool {
    let mut lease = progress.direct_stripe(idx).unwrap();
    lease.take_target().unwrap().take(PlaneId::Y).unwrap().samples_mut().fill(val);
    lease.submit()
}
fn is_filter_state_error(res: &crate::Result<()>) -> bool {
    matches!(res, Err(crate::error::DecodeError::HeaderState { source }) if **source == crate::error::DecodeHeaderStateError::InvalidLoopRestorationFilterState)
}

#[test]
fn direct_stripes_write_the_canonical_allocation_and_publish_out_of_order() {
    let (slot, writer, progress) = pending::<u16>(8, 8, PixelFormat::Monochrome);
    progress.begin(&[(0, 4), (4, 8)]).unwrap();
    let mut bottom = progress.direct_stripe(1).unwrap();
    assert!(progress.direct_stripe(1).is_none());
    let mut luma = bottom.take_target().unwrap().take(PlaneId::Y).unwrap();
    luma.samples_mut().fill(22);
    assert_eq!((luma.origin_y(), luma.end_y(), luma.width(), luma.row(3)), (4, 8, 8, None));
    assert_eq!(luma.row(7).map(<[u16]>::len), Some(8));
    assert!((4..8).all(|y| luma.row(y).is_some_and(|r| r.iter().all(|&s| s == 22))));
    let st = luma.stride();
    luma.samples_mut()[st * 3] = 23;
    assert_eq!(luma.row(7).map(|r| r[0]), Some(23));
    luma.samples_mut()[st * 3] = 22;
    drop(luma);
    assert!(bottom.submit() && progress.published_luma_rows() == 0);
    assert!(fill_stripe(&progress, 0, 11) && progress.published_luma_rows() == 8);
    let pub_f = PublishedFrame::of_slot(&slot).unwrap();
    let p = pub_f.plane(PlaneId::Y).unwrap();
    assert_eq!(p.border as usize, splot_recon::PLANE_BORDER);
    for (r, s) in p.samples.chunks(p.stride).enumerate() { assert!(s[..8].iter().all(|&v| v == if r < 4 { 11 } else { 22 })); }
    progress.freeze_workspace(writer).unwrap();
    let frame = slot.try_frozen().unwrap();
    for (r, s) in frame.y().samples().chunks(p.stride).enumerate() { assert!(s[..8].iter().all(|&v| v == if r < 4 { 11 } else { 22 })); }

    let (slot, writer, p8) = pending::<u8>(8, 4, PixelFormat::Monochrome);
    p8.begin(&[(0, 4)]).unwrap();
    assert!(fill_stripe(&p8, 0, 77));
    p8.freeze_workspace(writer).unwrap();
    let f8 = slot.try_frozen().unwrap();
    assert_eq!(f8.y().samples(), vec![77; 4 * f8.y().stride_samples()]);

    let mis = Arc::new(FrameProgress::<u16>::new(info(8, 128, PixelFormat::Yuv420)).unwrap());
    mis.begin(&[(0, 65), (65, 128)]).unwrap();
    assert!(mis.direct_stripe(0).is_none() && mis.direct_stripe(1).is_none());
}

#[test]
fn detached_direct_targets_and_cross_thread_handoff() {
    let (slot, writer, progress) = pending::<u16>(8, 4, PixelFormat::Monochrome);
    progress.begin(&[(0, 4)]).unwrap();
    let mut lease = progress.direct_stripe(0).unwrap();
    let plane = lease.take_target().unwrap().take(PlaneId::Y).unwrap();
    assert!(!lease.submit() && progress.direct_stripe(0).is_none());
    assert!(progress.freeze_workspace(writer).is_err() && slot.ready().is_err());
    drop(plane);
    let alone = progress.direct_stripe(0).unwrap().with_band(|band| {
        band.fill_rect(PlaneId::Y, PlaneRect::new(0, 0, 8, 4)?, 5)?;
        Ok(progress.direct_stripe(0).is_none())
    });
    assert!(alone.unwrap() && progress.direct_stripe(0).is_some());

    let (slot, _writer, p2) = pending::<u16>(8, 4, PixelFormat::Monochrome);
    p2.begin(&[(0, 4)]).unwrap();
    let mut lease = p2.direct_stripe(0).unwrap();
    let mut plane = lease.take_target().unwrap().take(PlaneId::Y).unwrap();
    std::thread::spawn(move || plane.samples_mut().fill(33)).join().unwrap();
    assert!(lease.submit());
    assert!(PublishedFrame::of_slot(&slot).unwrap().plane(PlaneId::Y).unwrap().samples.iter().all(|&s| s == 33));
}

#[test]
fn watermarks_geometry_validation_and_chroma_row_truncation() {
    let p = new_progress(64, 192, PixelFormat::Monochrome);
    p.begin(&[(0, 64), (64, 128), (128, 192)]).unwrap();
    assert_eq!(p.published_luma_rows(), 0);
    for (s, exp) in [(2, 0), (1, 0), (0, 192)] { p.publish(s); assert_eq!(p.published_luma_rows(), exp); }

    let p2 = new_progress(64, 160, PixelFormat::Monochrome);
    p2.begin(&[(0, 64), (64, 128), (128, 160)]).unwrap();
    for (s, exp) in [(0, 64), (0, 64), (7, 64), (1, 128), (2, 160)] { p2.publish(s); assert_eq!(p2.published_luma_rows(), exp); }

    for bad in [&[(0, 64), (128, 192)][..], &[(64, 128), (0, 64)], &[(0, 0), (0, 128)]] {
        let g = new_progress(64, bad.last().unwrap().1.max(128), PixelFormat::Monochrome);
        assert!(is_filter_state_error(&g.begin(bad)));
        g.publish(0);
        assert_eq!(g.published_luma_rows(), 0);
    }
    let once = new_progress(64, 128, PixelFormat::Monochrome);
    once.begin(&[(0, 64), (64, 128)]).unwrap();
    assert!(is_filter_state_error(&once.begin(&[(0, 128)])));
    once.publish(0);
    assert_eq!(once.published_luma_rows(), 64);

    for (h, fmt, ranges, pub1, c0, c1) in [
        (192, PixelFormat::Yuv420, [(0, 65), (65, 192)], false, 32, 0),
        (128, PixelFormat::Yuv420, [(0, 64), (64, 128)], false, 32, 0),
        (128, PixelFormat::Yuv444, [(0, 64), (64, 128)], false, 64, 0),
        (129, PixelFormat::Yuv420, [(0, 64), (64, 129)], true, 32, 65),
    ] {
        let (slot, _w, pr) = pending::<u8>(64, h, fmt);
        pr.begin(&ranges).unwrap();
        pr.publish(0);
        assert_eq!(PublishedFrame::of_slot(&slot).unwrap().plane(PlaneId::U).unwrap().rows, c0);
        if pub1 { pr.publish(1); assert_eq!(PublishedFrame::of_slot(&slot).unwrap().plane(PlaneId::U).unwrap().rows, c1); }
    }
}

#[test]
fn publication_lifecycle_freeze_terminal_and_failed_freeze() {
    let (slot, writer, p) = pending::<u8>(64, 128, PixelFormat::Monochrome);
    p.begin(&[(0, 64), (64, 128)]).unwrap();
    assert!(PublishedFrame::of_slot(&slot).is_none());
    p.with_unpublished_workspace(|ws| {
        ws.fill_rect(PlaneId::Y, PlaneRect::new(0, 0, 64, 64).unwrap(), 41).unwrap();
        ws.fill_rect(PlaneId::Y, PlaneRect::new(0, 64, 64, 64).unwrap(), 82).unwrap();
    }).unwrap();
    p.publish(0);
    let pub_f = PublishedFrame::of_slot(&slot).unwrap();
    assert_eq!(pub_f.plane(PlaneId::Y).unwrap().rows, 64);
    let rows = pub_f.plane(PlaneId::Y).unwrap().samples;
    p.freeze_workspace(writer).unwrap();
    assert!(PublishedFrame::of_slot(&slot).is_none() && p.published_luma_rows.current() == FROZEN && p.published_luma_rows() == 128);
    let frame = slot.try_frozen().unwrap();
    assert!(core::ptr::eq(rows.as_ptr(), frame.y().samples().as_ptr()) && rows == &frame.y().samples()[..rows.len()]);
    assert_eq!((frame.y().samples()[0], frame.y().samples()[64 * frame.y().stride_samples()]), (41, 82));
    let b = splot_recon::PLANE_BORDER as u16;
    assert_eq!(frame.y().as_plane_ref().borders(), (b, b, b));
    assert!(matches!(slot.hold_samples(), Some(HeldFrameSamples::Settled(_))));
    let (_, other, _) = pending::<u8>(64, 128, PixelFormat::Monochrome);
    assert!(p.freeze_workspace(other).is_err());
    let mut owned = new_progress(64, 128, PixelFormat::Monochrome);
    assert!(owned.freeze().is_ok() && owned.freeze().is_err());

    for (ok, exp_rows) in [(false, 0), (true, 128)] {
        let (slot, _w, pr) = pending::<u8>(64, 128, PixelFormat::Yuv420);
        pr.begin(&[(0, 64), (64, 128)]).unwrap();
        if !ok { pr.publish(0); assert_eq!(pr.published_luma_rows(), 64); }
        assert!(!pr.terminal_published.is_set());
        pr.publish_terminal(ok);
        assert!(pr.terminal_published.is_set() && pr.published_luma_rows() == exp_rows && PublishedFrame::of_slot(&slot).is_none());
    }

    let (slot, writer, pr) = pending::<u16>(8, 4, PixelFormat::Monochrome);
    pr.begin(&[(0, 4)]).unwrap();
    assert!(fill_stripe(&pr, 0, 30));
    let pub_f = PublishedFrame::of_slot(&slot).unwrap();
    let held = pub_f.plane(PlaneId::Y).unwrap().samples;
    let taken = pr.workspace.lock().take();
    assert!(pr.freeze_workspace(writer).is_err() && slot.ready().is_err() && PublishedFrame::of_slot(&slot).is_none());
    assert!(pub_f.plane(PlaneId::Y).is_some_and(|p| p.samples.is_empty()) && held.iter().all(|&s| s == 30));
    drop(taken);
}

#[test]
fn concurrent_stripes_reset_frontier_and_commit_bands() {
    const STRIPES: usize = 6;
    const ROWS: usize = 4;
    const HEIGHT: usize = STRIPES * ROWS;
    fn val(r: usize) -> u16 { (r * 7 + 3) as u16 }
    fn check(pub_f: PublishedFrame<'_, u16>) {
        let p = pub_f.plane(PlaneId::Y).unwrap();
        for (r, s) in p.samples.chunks(p.stride).enumerate() { assert!(r < p.rows && s[..8].iter().all(|&v| v == val(r))); }
    }
    let (slot, writer, progress) = pending::<u16>(8, HEIGHT, PixelFormat::Monochrome);
    let ranges: Vec<_> = (0..STRIPES).map(|s| (s * ROWS, (s + 1) * ROWS)).collect();
    progress.begin(&ranges).unwrap();
    let (next, whole) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let writers = (0..2).map(|_| {
        let (pr, next) = (Arc::clone(&progress), Arc::clone(&next));
        splot_parallel::spawn_thread("stripe writer", move || {
            while let s = next.fetch_add(1, Ordering::Relaxed) && s < STRIPES {
                let mut lease = pr.direct_stripe(s).unwrap();
                let mut target = lease.take_target().unwrap();
                let mut luma = target.take(PlaneId::Y).unwrap();
                let (origin, stride) = (luma.origin_y(), luma.stride());
                for (r, samples) in luma.samples_mut().chunks_mut(stride).enumerate() { samples.fill(val(origin + r)); }
                drop((luma, target));
                assert!(lease.submit());
            }
        })
    });
    let readers = (0..2).map(|_| {
        let (slot, whole) = (slot.share(), Arc::clone(&whole));
        splot_parallel::spawn_thread("prefix reader", move || {
            let mut held = None;
            loop {
                if let Some(p) = PublishedFrame::of_slot(&slot) {
                    check(p);
                    if held.is_none() && p.plane(PlaneId::Y).is_some_and(|y| y.rows == HEIGHT) { whole.fetch_add(1, Ordering::Release); held = Some(p); }
                } else if let Some(frame) = slot.try_frozen() {
                    let held = held.unwrap();
                    check(held);
                    let rows = held.plane(PlaneId::Y).unwrap().samples;
                    assert_eq!(rows, &frame.y().samples()[..rows.len()]);
                    break;
                }
                std::thread::yield_now();
            }
        })
    });
    let threads: Vec<_> = writers.chain(readers).collect::<Result<_, _>>().unwrap();
    while whole.load(Ordering::Acquire) < 2 && !threads[2..].iter().any(JoinHandle::is_finished) { std::thread::yield_now(); }
    progress.freeze_workspace(writer).unwrap();
    for t in threads { t.join().unwrap(); }

    let geom = info(8, 8, PixelFormat::Monochrome);
    let mut pr = FrameProgress::<u8>::new(geom).unwrap();
    let mut planes = splot_recon::FramePlaneSamples::default();
    pr.begin(&[(0, 4), (4, 8)]).unwrap();
    let ptr = pr.layout.get().unwrap().lock().stripes.as_ptr();
    for cycle in 0..1200 {
        pr.publish_terminal(cycle % 2 == 0);
        let ws = splot_recon::CurrentFrameWorkspace::new_recycled_for_frame(geom, &mut planes, false).unwrap();
        pr.reset(ws).unwrap();
        assert!(pr.published_luma_rows() == 0 && !pr.terminal_published.is_set() && pr.layout.get().is_none());
        pr.begin(&[(0, 4), (4, 8)]).unwrap();
        assert_eq!(pr.layout.get().unwrap().lock().stripes.as_ptr(), ptr);
    }

    let (_slot, writer, pr) = pending::<u16>(4, 32, PixelFormat::Monochrome);
    pr.begin(&[(0, 8), (8, 16), (16, 32)]).unwrap();
    let mut rows = pr.frontier_rows().unwrap();
    assert!(pr.frontier_rows().is_none());
    rows.with_plane_rows_mut(PlaneId::Y, 0, 32, |samples, stride, _, _, _| for (y, row) in samples.chunks_mut(stride).enumerate() { row.fill(y as u16); }).unwrap();
    assert!(rows.publish_final_rows(32) && pr.direct_stripe(0).is_none());
    let (mut fringes, mut carry) = (crate::filters::wienerns_lr::recon::StripeFringes::default(), crate::filters::wienerns_lr::recon::StripeCarry::default());
    fringes.capture(&mut rows, &mut carry, (0, 8), [false; 2], [true; 3], [false; 3]).unwrap();
    assert!(fill_stripe(&pr, 0, 99));
    fringes.capture(&mut rows, &mut carry, (8, 16), [false, true], [true; 3], [true; 3]).unwrap();
    assert!(fill_stripe(&pr, 1, 99));
    assert!(rows.append_rows(PlaneId::Y, 12, 20, &mut splot_recon::plane_buf()).is_none());
    assert!(rows.with_plane_rows_mut(PlaneId::Y, 24, 32, |_, _, _, _, _| ()).is_none());
    fringes.capture(&mut rows, &mut carry, (16, 32), [true, false], [true; 3], [false; 3]).unwrap();
    assert!((6..16).all(|y| fringes.row(PlaneId::Y, y) == Some(&[y as u16; 4][..])) && fringes.row(PlaneId::Y, 20).is_none());
    assert!(pr.freeze_workspace(writer).is_err());
    drop(rows);
    assert!(pr.direct_stripe(2).is_some());

    let (_slot, writer, pr) = pending::<u8>(16, 64, PixelFormat::Yuv420);
    pr.begin(&[(0, 64)]).unwrap();
    let mut rows = pr.frontier_rows().unwrap();
    let whole = |y, h| PlaneRect::new(0, y, 16, h).unwrap();
    let mut band = rows.lend_commit_rows(0, 16).unwrap();
    assert!(rows.lend_commit_rows(16, 16).is_err());
    band.fill_rect(PlaneId::Y, whole(0, 16), 1).unwrap();
    band.fill_rect(PlaneId::U, PlaneRect::new(0, 0, 8, 8).unwrap(), 1).unwrap();
    assert!(band.fill_rect(PlaneId::Y, whole(16, 1), 1).is_err());
    rows.return_commit_rows(band).unwrap();
    let mut band = rows.lend_commit_rows(16, 16).unwrap();
    assert!(band.fill_rect(PlaneId::Y, whole(14, 1), 1).is_err());
    assert!(rows.with_plane_rows_mut(PlaneId::Y, 0, 16, |_, _, _, _, _| ()).is_none() && rows.with_plane_rows_mut(PlaneId::U, 0, 8, |_, _, _, _, _| ()).is_none() && !rows.publish_final_rows(16));
    std::thread::scope(|s| {
        s.spawn(|| {
            assert_eq!(band.reconstructed_sample(PlaneId::Y, 3, 15).unwrap(), 1);
            band.fill_rect(PlaneId::Y, whole(16, 16), 2).unwrap();
        });
        rows.with_plane_rows_mut(PlaneId::Y, 0, 15, |s, _, _, _, _| s.fill(7)).unwrap();
        rows.with_plane_rows_mut(PlaneId::U, 0, 7, |s, _, _, _, _| s.fill(7)).unwrap();
    });
    let stranger = splot_recon::CurrentFrameWorkspace::new_band(rows.info(), 0, None).unwrap();
    assert!(rows.return_commit_rows(stranger).is_err());
    rows.return_commit_rows(band).unwrap();
    let mut seen = Vec::new();
    rows.with_plane_rows_mut(PlaneId::Y, 0, 64, |s, st, _, _, _| seen.extend(s.chunks(st).map(|r| r[0]))).unwrap();
    assert_eq!((&seen[..14], seen[15], &seen[16..32]), (&[7; 14][..], 1, &[2; 16][..]));
    assert!(rows.publish_final_rows(14));
    let band2 = rows.lend_commit_rows(32, 16).unwrap();
    rows.return_commit_rows(band2).unwrap();
    let mut pre1 = rows.try_lend_precompute_rows(32, 16).unwrap().unwrap();
    let mut pre2 = rows.try_lend_precompute_rows(48, 16).unwrap().unwrap();
    assert!(rows.try_lend_precompute_rows(32, 16).unwrap().is_none() && rows.try_lend_commit_rows(32, 16).unwrap().is_none());
    let mut cband = rows.lend_commit_rows(16, 16).unwrap();
    assert_eq!(rows.unlent_luma_rows(), 14);
    std::thread::scope(|s| {
        s.spawn(|| cband.fill_rect(PlaneId::Y, whole(16, 16), 3).unwrap());
        s.spawn(|| pre1.fill_rect(PlaneId::Y, whole(32, 16), 4).unwrap());
        s.spawn(|| pre2.fill_rect(PlaneId::Y, whole(48, 16), 5).unwrap());
    });
    rows.return_commit_rows(cband).unwrap();
    assert_eq!(rows.unlent_luma_rows(), 32);
    rows.return_precompute_rows(pre2).unwrap();
    assert_eq!(rows.unlent_luma_rows(), 32);
    rows.return_precompute_rows(pre1).unwrap();
    let pre_odd = rows.try_lend_precompute_rows(32, 1).unwrap().unwrap();
    assert!(rows.try_lend_precompute_rows(33, 1).unwrap().is_none());
    rows.return_precompute_rows(pre_odd).unwrap();
    let _held = rows.try_lend_precompute_rows(48, 16).unwrap().unwrap();
    assert!(!rows.publish_final_rows(64) && rows.publish_final_rows(47) && rows.try_lend_precompute_rows(47, 1).unwrap().is_none());
    drop(rows);
    assert!(pr.freeze_workspace(writer).is_err());
}
}
