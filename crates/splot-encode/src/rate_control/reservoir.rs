// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unified temporal-unit leaky-bucket reservoir for CBR and capped CRF.

use super::contract::BufferConstraint;

/// Failure returned by [`Reservoir`] when strict buffer invariants fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReservoirError {
    /// Negative or out-of-range initial credit or rate parameter.
    InvalidArgument,
    /// Temporal unit size exceeds prior credit before refill.
    Infeasible { needed: u64, credit: u64 },
}

/// Total target bits for `ticks` display intervals at `(bps, fps_num, fps_den)`
/// rounded half-up: `(2 * ticks * bps * fps_den + fps_num) / (2 * fps_num)`.
pub(crate) fn clock_total(ticks: u64, bps: u64, (fps_num, fps_den): (u32, u32)) -> u64 {
    if ticks == 0 || bps == 0 || fps_num == 0 || fps_den == 0 {
        return 0;
    }
    let den = u128::from(fps_num);
    let total = u128::from(ticks)
        .checked_mul(u128::from(bps))
        .and_then(|v| v.checked_mul(u128::from(fps_den)))
        .and_then(|v| v.checked_mul(2))
        .and_then(|v| v.checked_add(den))
        .map(|v| v / (2 * den));
    match total {
        Some(bits) => u64::try_from(bits).unwrap_or(u64::MAX),
        None => u64::MAX,
    }
}

/// Temporal-unit buffer with one refill tick per completed output unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reservoir {
    capacity: u64,
    credit: u64,
    pending: u64,
    ticks: u64,
    bps: u64,
    frame_rate: (u32, u32),
    #[cfg(test)]
    lost: u64,
    #[cfg(test)]
    payload: u64,
    #[cfg(test)]
    padding: u64,
    #[cfg(test)]
    violations: u64,
    #[cfg(test)]
    max_violation_bits: u64,
}

impl Reservoir {
    pub(crate) fn new(
        capacity: u64,
        credit: u64,
        bps: u64,
        frame_rate: (u32, u32),
    ) -> Result<Self, ReservoirError> {
        if credit > capacity {
            return Err(ReservoirError::InvalidArgument);
        }
        Ok(Self {
            capacity,
            credit,
            pending: 0,
            ticks: 0,
            bps,
            frame_rate,
            #[cfg(test)]
            lost: 0,
            #[cfg(test)]
            payload: 0,
            #[cfg(test)]
            padding: 0,
            #[cfg(test)]
            violations: 0,
            #[cfg(test)]
            max_violation_bits: 0,
        })
    }

    pub(crate) fn from_constraint(
        constraint: Option<BufferConstraint>,
        frame_rate: (u32, u32),
    ) -> Option<Self> {
        let buffer = constraint?;
        let capacity = buffer.capacity_bits;
        let credit = buffer.initial_bits.min(capacity);
        let bps = u64::from(buffer.bitrate_kbps) * 1000;
        Self::new(capacity, credit, bps, frame_rate).ok()
    }

    pub(crate) fn reconfigure(&mut self, constraint: BufferConstraint, frame_rate: (u32, u32)) {
        self.capacity = constraint.capacity_bits;
        self.credit = constraint.initial_bits.min(self.capacity);
        self.pending = 0;
        self.bps = u64::from(constraint.bitrate_kbps) * 1000;
        self.frame_rate = frame_rate;
    }

    #[cfg(test)]
    pub(crate) const fn credit(&self) -> u64 {
        self.credit
    }

    pub(crate) const fn pending(&self) -> u64 {
        self.pending
    }

    #[cfg(test)]
    pub(crate) const fn lost(&self) -> u64 {
        self.lost
    }

    #[cfg(test)]
    pub(crate) const fn ticks(&self) -> u64 {
        self.ticks
    }

    #[cfg(test)]
    pub(crate) const fn payload(&self) -> u64 {
        self.payload
    }

    #[cfg(test)]
    pub(crate) const fn padding(&self) -> u64 {
        self.padding
    }

    #[cfg(test)]
    pub(crate) const fn useful_video(&self) -> u64 {
        self.payload - self.padding
    }

    #[cfg(test)]
    pub(crate) const fn violations(&self) -> u64 {
        self.violations
    }

    #[cfg(test)]
    pub(crate) const fn max_violation_bits(&self) -> u64 {
        self.max_violation_bits
    }

    /// Exact rational refill for `step_ticks` display intervals starting at `self.ticks`.
    pub(crate) fn refill_for(&self, step_ticks: u64) -> u64 {
        if step_ticks == 0 {
            return 0;
        }
        let end = self.ticks.saturating_add(step_ticks);
        clock_total(end, self.bps, self.frame_rate).saturating_sub(clock_total(
            self.ticks,
            self.bps,
            self.frame_rate,
        ))
    }

    /// Maximum bits a frame coded before `later` hidden and shown frames of its
    /// temporal unit may take.
    pub(crate) fn room(&self, (hidden, shown): (u64, u64)) -> u64 {
        let room = self.credit.saturating_sub(self.pending);
        let refill = self.refill_for(1);
        let reserve = hidden
            .saturating_mul(refill)
            .saturating_add(shown.saturating_mul(refill / 4));
        (room - reserve.min(room / 2)).max(1)
    }

    /// Adds coded or show-existing bits to the open temporal unit without
    /// triggering a refill.
    pub(crate) fn add(&mut self, bits: u64, strict: bool) -> Result<(), ReservoirError> {
        let needed = self.pending.saturating_add(bits);
        if needed > self.credit {
            if strict {
                return Err(ReservoirError::Infeasible {
                    needed,
                    credit: self.credit,
                });
            }
            #[cfg(test)]
            {
                self.violations += 1;
                self.max_violation_bits = self.max_violation_bits.max(needed - self.credit);
            }
        }
        self.pending = needed;
        Ok(())
    }

    /// Overflow above `capacity` if the open temporal unit closes on the next
    /// refill tick with zero padding.
    pub(crate) fn overflow_on_next_tick(&self) -> u64 {
        let refill = self.refill_for(1);
        self.credit
            .saturating_sub(self.pending)
            .saturating_add(refill)
            .saturating_sub(self.capacity)
    }

    fn advance(&mut self, refill: u64, step_ticks: u64) -> bool {
        let after_removal = self.credit.saturating_sub(self.pending);
        let amount = after_removal.saturating_add(refill);
        let full = amount >= self.capacity;
        #[cfg(test)]
        {
            self.lost = self
                .lost
                .saturating_add(amount.saturating_sub(self.capacity));
        }
        self.credit = amount.min(self.capacity);
        self.ticks = self.ticks.saturating_add(step_ticks);
        self.pending = 0;
        full
    }

    /// Closes the open temporal unit after adding `padding` bits and applying
    /// `refill` bits of credit. Returns whether the unit saturated `capacity`.
    pub(crate) fn finish_with_refill(
        &mut self,
        refill: u64,
        padding: u64,
        strict: bool,
    ) -> Result<bool, ReservoirError> {
        self.add(padding, strict)?;
        #[cfg(test)]
        {
            self.padding = self.padding.saturating_add(padding);
            self.payload = self.payload.saturating_add(self.pending);
        }
        Ok(self.advance(refill, 1))
    }

    /// Closes the open temporal unit using the next `step_ticks` of the rational
    /// clock with zero padding. Returns whether `capacity` was reached.
    pub(crate) fn finish_ticks(&mut self, step_ticks: u64) -> bool {
        let refill = self.refill_for(step_ticks);
        self.advance(refill, step_ticks)
    }

    /// Closes the open temporal unit on the encoder's output path with `padding`
    /// bits and one rational clock tick.
    pub(crate) fn finish_next(
        &mut self,
        padding: u64,
        strict: bool,
    ) -> Result<bool, ReservoirError> {
        let refill = self.refill_for(1);
        self.finish_with_refill(refill, padding, strict)
    }
}
