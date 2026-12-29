// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{MAX_FRAME_BITS, frame_share};
use std::collections::VecDeque;

const CAP: u128 = MAX_FRAME_BITS as u128;

fn target(kbps: u32, frames: usize, (num, den): (u32, u32)) -> Option<u128> {
    let total = u128::from(kbps)
        .checked_mul(1000)?
        .checked_mul(frames as u128)?
        .checked_mul(u128::from(den))?;
    total
        .checked_add(u128::from(num / 2))?
        .checked_div(u128::from(num))
}

#[derive(Clone, Copy, Debug, Default)]
struct Pool {
    frames: usize,
    weight: u128,
    floor: u128,
}

impl Pool {
    fn push(&mut self, w: u64, floor: u64) {
        self.weight += u128::from(w);
        self.floor += u128::from(floor);
        self.frames += 1;
    }

    fn issue(&mut self, funds: &mut u128, w: u64, floor: u64) -> u64 {
        let cash = (*funds).min(self.frames as u128 * CAP);
        let offer = if cash < self.floor {
            frame_share(cash, floor, self.floor)
        } else {
            let slack = cash - self.floor;
            let share = if self.weight == 0 {
                (slack / self.frames as u128) as u64
            } else {
                frame_share(slack, w, self.weight)
            };
            floor.saturating_add(share).min(MAX_FRAME_BITS)
        };
        self.weight -= u128::from(w);
        self.floor -= u128::from(floor);
        self.frames -= 1;
        let grant = offer.max(cash.saturating_sub(self.frames as u128 * CAP) as u64);
        *funds -= u128::from(grant);
        grant
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Floor {
    pub(super) period: usize,
    pub(super) mean: u64,
}

impl Floor {
    fn minimum(self, index: usize, weight: u64) -> u64 {
        if self.mean == 0 {
            return 0;
        }
        if weight == 0 {
            return 40;
        }
        if index.is_multiple_of(self.period) {
            self.mean
        } else {
            self.mean / 8
        }
        .clamp(40, MAX_FRAME_BITS)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Ledger {
    target: u128,
    nominal: u128,
    pub(super) horizon: Option<usize>,
    pool: Pool,
    floor: Floor,
    next: usize,
    committed: u128,
    reserved: u128,
    active: VecDeque<(usize, u64)>,
    forecast: Vec<u64>,
    packets: u128,
    failed: bool,
    trace: bool,
}

impl Ledger {
    pub(super) fn new(
        weights: &[u64],
        kbps: u32,
        fps: (u32, u32),
        floor: Floor,
        trace: bool,
    ) -> Option<Self> {
        if floor.period == 0 || fps.0 == 0 || fps.1 == 0 || kbps == 0 {
            return None;
        }
        let mut pool = Pool::default();
        for (i, &w) in weights.iter().enumerate() {
            pool.push(w, floor.minimum(i, w));
        }
        let total = target(kbps, weights.len(), fps)?;
        if trace {
            eprintln!(
                "title frames={} bits={total} mass={} floor={} excess={}",
                weights.len(),
                pool.weight,
                pool.floor,
                total.saturating_sub(CAP * weights.len() as u128)
            );
        }
        Some(Self {
            target: total,
            nominal: total,
            horizon: None,
            pool,
            floor,
            next: 0,
            committed: 0,
            reserved: 0,
            active: VecDeque::new(),
            forecast: Vec::new(),
            packets: 0,
            failed: false,
            trace,
        })
    }
    fn available(&self) -> u128 {
        self.target
            .saturating_sub(self.committed)
            .saturating_sub(self.reserved)
    }

    pub(super) fn prepare(
        &mut self,
        weights: &[u64],
        start: usize,
        len: usize,
        end: usize,
    ) -> bool {
        if self.failed
            || self.next != start
            || end > weights.len()
            || len == 0
            || len > end.saturating_sub(start)
            || self.next + self.pool.frames != weights.len()
        {
            return false;
        }
        let mut view = self.pool;
        let mut funds = self.available();
        let mut nominal = self.nominal;
        if self.trace {
            eprintln!(
                "admit next={start} count={len} forecast={} committed={} active={} available={funds} minimum={} missing={}",
                end - start,
                self.committed,
                self.reserved,
                view.floor,
                view.floor.saturating_sub(funds)
            );
        }
        self.forecast.clear();
        for (i, &w) in (start..).zip(&weights[start..end]) {
            let floor = self.floor.minimum(i, w);
            let grant = if let Some(h) = self.horizon {
                let mut copy = view;
                let base_funds = nominal;
                let base = u128::from(copy.issue(&mut nominal, w, floor));
                if view.frames <= h || funds < view.floor || h == 0 {
                    view.issue(&mut funds, w, floor)
                } else {
                    // Settle against the original allocation. A short horizon
                    // repays a miss locally instead of burdening a distant tail.
                    let difference = base_funds.abs_diff(funds) / h as u128;
                    let offer = if funds < base_funds {
                        base.saturating_sub(difference).max(base / 4)
                    } else {
                        base + difference.min(base)
                    };
                    view = copy;
                    let lo = u128::from(floor)
                        .max(funds.saturating_sub(view.frames as u128 * CAP).min(CAP));
                    let hi = (funds - view.floor).min(CAP);
                    let grant = offer.clamp(lo, hi);
                    funds -= grant;
                    grant as u64
                }
            } else {
                view.issue(&mut funds, w, floor)
            };
            if i < start + len {
                self.active.push_back((i, grant));
                self.reserved += u128::from(grant);
                self.next += 1;
                self.pool = view;
                self.nominal = nominal;
            } else {
                self.forecast.push(grant);
            }
        }
        true
    }

    pub(super) fn grant(&self, index: u64) -> Option<u64> {
        let i = usize::try_from(index).ok()?;
        if i >= self.next {
            self.forecast.get(i - self.next).copied()
        } else {
            self.active.iter().find(|&(key, _)| *key == i).map(|p| p.1)
        }
    }

    pub(super) fn room(&self, i: u64) -> u64 {
        let Some(grant) = self.grant(i).filter(|_| i < self.next as u64) else {
            return 0;
        };
        let others = self.reserved - u128::from(grant);
        self.target
            .saturating_sub(self.committed)
            .saturating_sub(others)
            .saturating_sub(self.pool.floor)
            .min(CAP) as u64
    }

    pub(super) fn pace(&self) -> u64 {
        let count = self.pool.frames.saturating_add(self.active.len()).max(1);
        (self.target.saturating_sub(self.committed) / count as u128).min(CAP) as u64
    }

    pub(super) fn commit(&mut self, index: Option<u64>, bits: u64) {
        let mut released = 0;
        if let Some(i) = index {
            let Some((_, grant)) = self
                .active
                .iter()
                .position(|&(k, _)| k as u64 == i)
                .and_then(|at| self.active.remove(at))
            else {
                self.failed = true;
                return;
            };
            self.reserved -= u128::from(grant);
            released = grant;
        }
        self.committed += u128::from(bits);
        if self.trace {
            eprintln!(
                "bill index={index:?} released={released} bits={bits} committed={} active={} available={} overdraw={}",
                self.committed,
                self.reserved,
                self.available(),
                (self.committed + self.reserved).saturating_sub(self.target)
            );
        }
    }

    pub(super) fn packet(&mut self, bytes: usize) {
        self.packets += bytes as u128 * 8;
    }

    pub(super) fn settled(&self) -> bool {
        if self.trace {
            eprintln!(
                "settle committed={} packets={} active={} remaining={} overdraw={}",
                self.committed,
                self.packets,
                self.reserved,
                self.pool.frames,
                self.committed.saturating_sub(self.target)
            );
        }
        !self.failed
            && self.pool.frames == 0
            && self.active.is_empty()
            && self.reserved == 0
            && self.committed == self.packets
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn title(weights: &[u64]) -> Ledger {
        Ledger::new(
            weights,
            1000,
            (weights.len() as u32, 1),
            Floor {
                period: 120,
                mean: 0,
            },
            false,
        )
        .unwrap()
    }
    fn check(l: &Ledger) {
        assert_eq!(
            l.reserved,
            l.active.iter().map(|(_, x)| u128::from(*x)).sum::<u128>()
        );
        let bill = l.committed + l.reserved;
        assert_eq!(
            bill + l.available(),
            l.target + bill.saturating_sub(l.target)
        );
    }
    #[test]
    fn room_releases_only_the_callers_existing_reservation() {
        let w = [1; 4];
        let mut l = title(&w);
        assert!(l.prepare(&w, 0, 3, 4));
        assert_eq!(l.room(1), 500_000);
        assert_eq!(l.room(3), 0);
        l.commit(Some(2), 630_000);
        check(&l);
        assert_eq!(l.room(0), 120_000);
        assert_eq!(l.room(1), 120_000);
        assert_eq!(l.room(2), 0);
        l.commit(None, 40);
        assert_eq!(l.room(1), 119_960);
        l.commit(Some(0), 400_000);
        assert_eq!(l.room(1), 0);
        assert_eq!(l.room(u64::MAX), 0);
        check(&l);

        let floor = Floor {
            period: 2,
            mean: 80_000,
        };
        let mut l = Ledger::new(&w, 1000, (4, 1), floor, false).unwrap();
        assert!(l.prepare(&w, 0, 2, 4));
        l.commit(Some(0), 800_000);
        assert_eq!(l.room(1), 110_000);
        check(&l);
    }

    #[test]
    fn repayment_reserves_only_the_admitted_groups() {
        let w = [1; 8];
        for (opening, next, next2) in [(225_000, 75_000, 100_000), (25_000, 175_000, 150_000)] {
            let mut l = title(&w);
            l.horizon = Some(2);
            assert!(l.prepare(&w, 0, 1, 7));
            assert_eq!(l.nominal, 875_000);
            assert_eq!(l.reserved, 125_000);
            l.commit(Some(0), opening);
            l.packet(opening as usize / 8);
            assert!(l.prepare(&w, 1, 1, 8));
            assert_eq!(l.nominal, 750_000);
            assert_eq!(l.grant(1), Some(next));
            assert_eq!(l.grant(2), Some(next2));
            assert!(l.prepare(&w, 2, 1, 6));
            assert_eq!(l.grant(2), Some(next2));
            l.commit(Some(2), next2);
            l.commit(Some(1), next);
            l.packet((next + next2) as usize / 8);
            assert!(l.prepare(&w, 3, 5, 8));
            check(&l);
            assert_eq!(l.committed + l.reserved, l.target);
            for i in 3..8 {
                let value = l.grant(i).unwrap();
                l.commit(Some(i), value);
            }
            l.packet((l.target - l.packets) as usize / 8);
            assert!(l.settled());
        }
    }

    #[test]
    fn exact_debt_once_and_only_once() {
        let w = [1; 4];
        for (opening, rest) in [
            (400000, 200000),
            (100000, 300000),
            (250000, 250000),
            (1000008, 0),
        ] {
            let mut l = title(&w);
            for (i, bits) in [opening, rest, rest, rest].into_iter().enumerate() {
                assert!(l.prepare(&w, i, 1, 4));
                assert_eq!(l.grant(i as u64), Some(if i == 0 { 250000 } else { rest }));
                assert_eq!(l.active.len(), 1);
                check(&l);
                l.commit(Some(i as u64), bits);
                l.packet(bits as usize / 8);
                check(&l);
            }
            assert!(l.settled());
            assert!(!l.prepare(&w, 4, 0, 4));
        }
    }

    #[test]
    fn overlap_reorder_hidden_repeat_and_aborted_generation() {
        let w = [1, 1, 1, 0, 1];
        let mut l = title(&w);
        assert!(l.prepare(&w, 0, 2, 4));
        check(&l);
        assert_eq!(l.reserved, 500000);
        assert_eq!(l.grant(3), Some(0));
        assert!(!l.prepare(&w, 1, 1, 4));
        assert!(!l.settled());
        l.commit(Some(1), 200000);
        l.commit(Some(0), 100000);
        l.commit(None, 40);
        l.packet(300040 / 8);
        check(&l);
        assert!(l.prepare(&w, 2, 1, 5));
        assert_eq!(l.grant(2), Some(349980));
        assert_eq!(l.grant(4), Some(349980));
        assert!(l.prepare(&w, 3, 2, 5));
        assert_eq!(l.reserved, 699960);
        check(&l);
        l.commit(Some(2), 349960);
        l.commit(Some(3), 40);
        l.commit(Some(4), 349960);
        assert!(!l.settled());
        l.packet(699960 / 8);
        assert!(l.settled());
        check(&l);
        l.commit(Some(4), 8);
        assert!(!l.settled());
    }
    #[test]
    fn wide_and_sub_bit_targets() {
        assert_eq!(target(1, 1, (2000, 1)), Some(1));
        assert_eq!(target(1, 1, (2001, 1)), Some(0));
        for n in [30000, 60000] {
            assert_eq!(target(1000, n, (n as u32, 1001)), Some(1001000000));
        }
        assert_eq!(
            target(1000000, usize::MAX, (1, u32::MAX)),
            Some(1000000000u128 * usize::MAX as u128 * u128::from(u32::MAX))
        );
        assert_eq!(target(1, 8, (0, 1)), None);
        let w = [u64::MAX, u64::MAX - 1, 0, 1];
        let mut l = Ledger::new(
            &w,
            1000000,
            (1, u32::MAX),
            Floor { period: 1, mean: 1 },
            false,
        )
        .unwrap();
        assert!(l.prepare(&w, 0, 4, 4));
        assert_eq!(l.reserved, 4 * CAP);
        assert_eq!(l.grant(3), Some(MAX_FRAME_BITS));
        let m = (1u128 << 63) * u128::from(u64::MAX);
        let p = Pool {
            weight: m,
            floor: 0,
            frames: usize::MAX / 2 + 1,
        };
        if usize::BITS == 64 {
            let mut pool = p;
            let mut cash = 600000u128 << 63;
            assert_eq!(pool.issue(&mut cash, u64::MAX, 0), 600000);
        }
    }
    #[test]
    fn all_zero_tail_and_future_floors() {
        let w = [0; 4];
        let mut l = title(&w);
        assert!(l.prepare(&w, 0, 1, 4));
        assert_eq!(l.grant(0), Some(250000));
        let w = [0, 1, 0, u64::MAX];
        let mut l = Ledger::new(
            &w,
            1,
            (30000, 1001),
            Floor {
                period: 3,
                mean: 1000,
            },
            false,
        )
        .unwrap();
        assert!(l.prepare(&w, 0, 4, 4));
        assert_eq!(l.reserved, l.target);
        assert!(l.grant(3).unwrap() > l.grant(1).unwrap());
    }
}
