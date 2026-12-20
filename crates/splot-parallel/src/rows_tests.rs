// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::WatermarkCell;
use std::sync::Barrier;
use std::time::{Duration, Instant};

fn threads(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

struct BarrierBurst {
    stage: ParallelStage,
    barrier: Arc<Barrier>,
    ran: AtomicUsize,
}
impl BarrierBurst {
    fn new(n: usize, rows: usize) -> Arc<Self> {
        let b = Arc::new(Self {
            stage: ParallelStage::new(),
            barrier: Arc::new(Barrier::new(n)),
            ran: AtomicUsize::new(0),
        });
        if rows > 0 {
            b.stage.set_rows(rows);
        }
        b
    }
}
impl FrameWork for BarrierBurst {
    fn claim(&self) -> Option<Claim> {
        self.stage
            .claim(usize::MAX, |_| true)
            .map(|row| Claim { stage: 0, row })
    }
    fn run(&self, claim: Claim, _: usize) {
        self.barrier.wait();
        self.ran.fetch_add(1, Ordering::AcqRel);
        self.stage.finish(claim.row);
    }
    fn done(&self) -> bool {
        self.stage.is_finished()
    }
}

fn wait_parked<W: FrameWork + Clone + 'static>(sched: &RowScheduler<W>, target: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while sched.parked_workers() < target && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(sched.parked_workers(), target);
}

struct Chain {
    id: usize,
    stage: Stage,
    gate: Option<Arc<WatermarkCell>>,
    need: fn(usize) -> usize,
    done_rows: Arc<WatermarkCell>,
    log: Arc<Mutex<Vec<(usize, usize)>>>,
    fail_at: Option<usize>,
}
impl FrameWork for Chain {
    fn claim(&self) -> Option<Claim> {
        self.stage
            .claim(|r| {
                self.gate
                    .as_ref()
                    .is_none_or(|g| g.current() >= (self.need)(r))
            })
            .map(|row| Claim { stage: 0, row })
    }
    fn run(&self, claim: Claim, _: usize) {
        self.log.lock().push((self.id, claim.row));
        self.done_rows.publish(if self.fail_at == Some(claim.row) {
            WatermarkCell::FAILED
        } else {
            claim.row + 1
        });
        self.stage.finish(claim.row);
    }
    fn done(&self) -> bool {
        self.stage.is_finished()
    }
}
fn chain(
    id: usize,
    rows: usize,
    gate: Option<Arc<WatermarkCell>>,
    need: fn(usize) -> usize,
    log: &Arc<Mutex<Vec<(usize, usize)>>>,
    fail_at: Option<usize>,
) -> Arc<Chain> {
    Arc::new(Chain {
        id,
        stage: Stage::new(rows),
        gate,
        need,
        done_rows: Arc::new(WatermarkCell::new()),
        log: Arc::clone(log),
        fail_at,
    })
}

/// A frame with one normal and one critical row, each open while its gate is set.
#[derive(Default)]
struct Gated {
    normal: AtomicBool,
    critical: AtomicBool,
    /// Opens `normal` and raises an event from inside the next `claim`, between a scan's ticket load and its stamp.
    open_in_claim: Option<RowWake>,
}
impl FrameWork for Gated {
    fn claim(&self) -> Option<Claim> {
        if let Some(wake) = &self.open_in_claim
            && !self.normal.swap(true, Ordering::AcqRel)
        {
            wake.notify_many(1);
            return None;
        }
        self.normal
            .swap(false, Ordering::AcqRel)
            .then_some(Claim { stage: 0, row: 0 })
    }
    fn claim_critical(&self) -> Option<Claim> {
        self.critical
            .swap(false, Ordering::AcqRel)
            .then_some(Claim { stage: 1, row: 0 })
    }
    fn run(&self, _: Claim, _: usize) {}
    fn done(&self) -> bool {
        false
    }
}

#[test]
fn idle_frames_are_passed_over_without_losing_events() {
    enum Step {
        /// Opens frame `.0`'s normal or critical gate, raising (`true`) or not raising its own event.
        Open(usize, bool, bool),
        /// Raises an event every frame may read.
        Cross,
        /// Expects the next scan to claim (frame, stage), or nothing.
        Scan(Option<(usize, usize)>),
    }
    use Step::{Cross, Open, Scan};
    let cases: [(&str, usize, bool, &[Step]); 5] = [
        (
            "an event raised inside the stamped scan is seen next",
            1,
            true,
            &[Scan(None), Scan(Some((0, 0)))],
        ),
        (
            "a frame's own event reopens only that frame",
            2,
            false,
            &[
                Scan(None),
                Open(1, false, true),
                Open(0, false, false),
                Scan(Some((1, 0))),
                Scan(None),
                Cross,
                Scan(Some((0, 0))),
            ],
        ),
        (
            "claimable frames are never passed over",
            2,
            false,
            &[
                Open(0, false, true),
                Open(1, false, true),
                Scan(Some((0, 0))),
                Open(0, false, false),
                Scan(Some((0, 0))),
                Scan(Some((1, 0))),
            ],
        ),
        (
            "critical rows stay ahead of older normal rows",
            2,
            false,
            &[
                Open(0, false, true),
                Open(1, true, true),
                Scan(Some((1, 1))),
                Scan(Some((0, 0))),
            ],
        ),
        (
            "a critical row of a frame passed over in the first pass is still claimed",
            2,
            false,
            &[Scan(None), Open(1, true, false), Cross, Scan(Some((1, 1)))],
        ),
    ];
    for (name, frames, race, steps) in cases {
        let core = Arc::new(Core::<Arc<Gated>>::new(1));
        let wake = RowWake(Some(Arc::clone(&core) as Arc<dyn WakeTarget>));
        let frames: Vec<_> = (0..frames)
            .map(|_| {
                Arc::new(Gated {
                    open_in_claim: race.then(|| wake.clone()),
                    ..Gated::default()
                })
            })
            .collect();
        for f in &frames {
            core.push_frame(Arc::clone(f));
        }
        let (mut epoch, mut list) = (0, None);
        for step in steps {
            match *step {
                Open(i, critical, raise) => {
                    let gate = if critical {
                        &frames[i].critical
                    } else {
                        &frames[i].normal
                    };
                    gate.store(true, Ordering::Release);
                    if raise {
                        let tracker = Arc::clone(&core.table.0.lock().live[i].tracker);
                        let id = core::ptr::from_ref(&*core).addr();
                        RUNNING.with_borrow_mut(|running| *running = Some((id, tracker)));
                        wake.notify_many(0);
                        RUNNING.with_borrow_mut(Option::take);
                    }
                }
                Cross => core.raise_cross(),
                Scan(want) => {
                    let got =
                        core.scan_live(&mut epoch, &mut list)
                            .map(|(work, claim, tracker)| {
                                tracker.running.fetch_sub(1, Ordering::Relaxed);
                                (
                                    frames.iter().position(|f| Arc::ptr_eq(f, &work)).unwrap(),
                                    claim.stage,
                                )
                            });
                    assert_eq!(got, want, "{name}");
                }
            }
        }
        core.drop_list(list);
    }
}

#[test]
fn tracker_reuse_and_handoff_batches() {
    let (held, free) = (
        Arc::new(FrameTracker::default()),
        Arc::new(FrameTracker::default()),
    );
    held.done.store(true, Ordering::Relaxed);
    let (free_ptr, held_ptr) = (Arc::as_ptr(&free), Arc::as_ptr(&held));
    let mut spares = vec![free, Arc::clone(&held)];
    assert!(
        Arc::as_ptr(&Core::<Arc<BarrierBurst>>::take_tracker(&mut spares)) == free_ptr
            && held.done.load(Ordering::Relaxed)
    );
    drop(held);
    let second = Core::<Arc<BarrierBurst>>::take_tracker(&mut spares);
    assert!(
        Arc::as_ptr(&second) == held_ptr
            && !second.done.load(Ordering::Relaxed)
            && spares.is_empty()
    );

    let core = Core::new(1);
    core.push_frame(BarrierBurst::new(1, 19));
    core.dispatch_ready(23, 0, &mut 0, &mut None);
    assert_eq!(core.handoff_len.0.load(Ordering::Acquire), 19);
    for row in 0..19 {
        assert_eq!(core.take_handoff().unwrap().1.row, row);
    }
    assert!(core.take_handoff().is_none());
}

#[test]
fn wake_fanout_and_overlapping_notify_many() {
    let sched = RowScheduler::<Arc<BarrierBurst>>::new(threads(4)).unwrap();
    for use_notify in [true, false] {
        wait_parked(&sched, 4);
        let burst = BarrierBurst::new(4, 4);
        sched.push(Arc::clone(&burst));
        if use_notify {
            sched.wake().notify_many(4);
        }
        sched.wait(|| Arc::strong_count(&burst) == 1);
        assert_eq!(burst.ran.load(Ordering::Acquire), 4);
    }
    wait_parked(&sched, 4);
    let burst = BarrierBurst::new(4, 0);
    sched.push(Arc::clone(&burst));
    wait_parked(&sched, 4);
    burst.stage.set_rows(4);
    let (wake, hold) = (sched.wake(), sched.core.transit_hold.lock());
    wake.notify_many(2);
    assert!(sched.core.idle.in_transit_workers() == 2 && sched.parked_workers() == 2);
    wake.notify_many(4);
    assert!(sched.core.idle.in_transit_workers() == 4 && sched.parked_workers() == 0);
    drop(hold);
    sched.wait(|| Arc::strong_count(&burst) == 1);
    assert_eq!(burst.ran.load(Ordering::Acquire), 4);
}

#[test]
fn wavefront_retires_propagates_failure_and_isolates_schedulers() {
    let (sched, log, mut frames) = (
        RowScheduler::new(threads(4)).unwrap(),
        Arc::new(Mutex::new(Vec::new())),
        Vec::<Arc<Chain>>::new(),
    );
    for id in 0..8 {
        let f = chain(
            id,
            24,
            frames.last().map(|p| Arc::clone(&p.done_rows)),
            |r| (r + 2).min(24),
            &log,
            None,
        );
        sched.push(Arc::clone(&f) as Arc<dyn FrameWork>);
        frames.push(f);
    }
    sched.wait(|| frames.iter().all(|f| Arc::strong_count(f) == 1));
    assert!(log.lock().len() == 8 * 24 && sched.in_flight() == 0);

    let fl = Arc::new(Mutex::new(Vec::new()));
    let f0 = chain(0, 3, None, |_| 0, &fl, Some(1));
    let f1 = chain(1, 3, Some(Arc::clone(&f0.done_rows)), |r| r + 2, &fl, None);
    sched.push(Arc::clone(&f0) as Arc<dyn FrameWork>);
    sched.push(Arc::clone(&f1) as Arc<dyn FrameWork>);
    sched.wait(|| Arc::strong_count(&f0) == 1 && Arc::strong_count(&f1) == 1);
    assert_eq!(f0.done_rows.current(), WatermarkCell::FAILED);

    let (sa, sb) = (
        RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap(),
        RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap(),
    );
    let (la, lb) = (
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (ga, gb) = (
        Arc::new(WatermarkCell::new()),
        Arc::new(WatermarkCell::new()),
    );
    let (fa, fb) = (
        chain(0, 4, Some(Arc::clone(&ga)), |r| r + 1, &la, None),
        chain(1, 4, Some(Arc::clone(&gb)), |r| r + 1, &lb, None),
    );
    sa.push(Arc::clone(&fa));
    sb.push(Arc::clone(&fb));
    std::thread::sleep(Duration::from_millis(10));
    for v in 1..=4 {
        sa.wait(|| true);
        ga.publish(v);
        sb.wait(|| true);
        gb.publish(v);
    }
    sa.wait(|| Arc::strong_count(&fa) == 1);
    sb.wait(|| Arc::strong_count(&fb) == 1);
    assert!(la.lock().len() == 4 && lb.lock().len() == 4);
}

#[test]
fn startup_cleanup_retirement_and_completion_wake() {
    use std::cell::Cell;
    struct StartOnce(Cell<Option<Arc<Mutex<()>>>>);
    impl Clone for StartOnce {
        fn clone(&self) -> Self {
            Self(Cell::new(Some(self.0.take().expect("second start"))))
        }
    }
    let (gate, finished) = (Arc::new(Mutex::new(())), Arc::new(AtomicBool::new(false)));
    let (hold, first, done) = (
        gate.lock(),
        StartOnce(Cell::new(Some(Arc::clone(&gate)))),
        Arc::clone(&finished),
    );
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            RowScheduler::<Arc<dyn FrameWork>>::new_with(threads(2), move |w| {
                let slot = &first;
                if let Some(_g) = slot.0.take().unwrap().try_lock_for(Duration::from_secs(5)) {
                    w.run(FrameWork::run);
                    done.store(true, Ordering::Release);
                }
            })
        }))
        .is_err()
    );
    drop(hold);
    let dl = Instant::now() + Duration::from_secs(5);
    while !finished.load(Ordering::Acquire) && Instant::now() < dl {
        std::thread::yield_now();
    }
    assert!(finished.load(Ordering::Acquire));

    let sched = RowScheduler::<Arc<Chain>>::new(threads(4)).unwrap();
    let (wake, log) = (sched.wake(), Arc::new(Mutex::new(Vec::new())));
    let mut ring: Vec<Arc<Chain>> = (0..2)
        .map(|id| chain(id, 2, None, |_| 0, &log, None))
        .collect();
    for step in 0..256usize {
        let slot = &mut ring[step % 2];
        sched.wait(|| Arc::strong_count(slot) == 1);
        *slot = chain(step, 2, None, |_| 0, &log, None);
        sched.push(Arc::clone(slot));
        wake.notify_many(4);
    }
    for slot in &ring {
        sched.wait(|| Arc::strong_count(slot) == 1);
    }
    assert_eq!(sched.in_flight(), 0);

    let sched2 = Arc::new(RowScheduler::<Arc<Chain>>::new(threads(2)).unwrap());
    wait_parked(&sched2, 2);
    let cell = Arc::new(crate::CompletionCell::<usize>::new());
    let (sbg, cbg) = (Arc::clone(&sched2), Arc::clone(&cell));
    let setter = std::thread::spawn(move || {
        sbg.wait(|| true);
        std::thread::sleep(Duration::from_millis(10));
        assert!(cbg.set(7).is_ok());
    });
    sched2.wait(|| cell.is_set());
    setter.join().unwrap();
    assert_eq!(cell.get().copied(), Some(7));
}
