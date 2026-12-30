// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Single-owner bit reservation ledger and coding-vs-output clock reconciliation.

use std::collections::BTreeMap;

/// Failure returned by [`Ledger`] on invalid or infeasible accounting transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LedgerError {
    /// Negative grant, negative size, or negative future floor.
    InvalidArgument,
    /// Token was already committed.
    AlreadyCommitted,
    /// Token has no active reservation.
    UnknownReservation,
    /// Requested or actual bits exceed available balance under `strict` mode.
    Infeasible { needed: i128, available: i128 },
}

/// Single-owner bit budget, active reservation, retry, and commit ledger.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ledger {
    budget: i128,
    committed: i128,
    #[cfg(test)]
    committed_count: usize,
    reserved: BTreeMap<u64, i128>,
    reserved_total: i128,
    #[cfg(test)]
    attempts: u64,
    committed_before: u64,
    committed_ahead: Vec<u64>,
}

impl Ledger {
    pub(crate) const fn new(budget: i128) -> Self {
        Self {
            budget,
            committed: 0,
            #[cfg(test)]
            committed_count: 0,
            reserved: BTreeMap::new(),
            reserved_total: 0,
            #[cfg(test)]
            attempts: 0,
            committed_before: 0,
            committed_ahead: Vec::new(),
        }
    }

    pub(crate) const fn budget(&self) -> i128 {
        self.budget
    }

    pub(crate) const fn committed(&self) -> i128 {
        self.committed
    }

    #[cfg(test)]
    pub(crate) const fn committed_count(&self) -> usize {
        self.committed_count
    }

    pub(crate) fn reserved_count(&self) -> usize {
        self.reserved.len()
    }

    #[cfg(test)]
    pub(crate) const fn attempts(&self) -> u64 {
        self.attempts
    }

    #[cfg(test)]
    pub(crate) const fn committed_before(&self) -> u64 {
        self.committed_before
    }

    #[cfg(test)]
    pub(crate) fn ahead_count(&self) -> usize {
        self.committed_ahead.len()
    }

    /// Signed remaining balance: `budget - committed - sum(reserved)`.
    pub(crate) const fn free(&self) -> i128 {
        self.budget - self.committed - self.reserved_total
    }

    /// Spendable balance for `token`, recovering only `token`'s own prior reservation.
    pub(crate) fn available(&self, token: u64, future_floor: i128) -> i128 {
        self.free() + self.reserved.get(&token).copied().unwrap_or(0) - future_floor
    }

    fn is_committed(&self, token: u64) -> bool {
        token < self.committed_before
            || self
                .committed_ahead
                .binary_search_by(|probe| token.cmp(probe))
                .is_ok()
    }

    fn mark_committed(&mut self, token: u64) {
        if token == self.committed_before {
            self.committed_before += 1;
            while self.committed_ahead.last() == Some(&self.committed_before) {
                self.committed_ahead.pop();
                self.committed_before += 1;
            }
        } else if token > self.committed_before
            && let Err(pos) = self
                .committed_ahead
                .binary_search_by(|probe| token.cmp(probe))
        {
            self.committed_ahead.insert(pos, token);
        }
    }

    /// Admits or replaces an active reservation for `token`.
    pub(crate) fn admit(
        &mut self,
        token: u64,
        grant: i128,
        future_floor: i128,
        strict: bool,
    ) -> Result<(), LedgerError> {
        if self.is_committed(token) {
            return Err(LedgerError::AlreadyCommitted);
        }
        if grant < 0 || future_floor < 0 {
            return Err(LedgerError::InvalidArgument);
        }
        let avail = self.available(token, future_floor);
        if strict && grant > avail {
            return Err(LedgerError::Infeasible {
                needed: grant,
                available: avail,
            });
        }
        if let Some(prev) = self.reserved.insert(token, grant) {
            self.reserved_total -= prev;
        }
        self.reserved_total += grant;
        Ok(())
    }

    /// Records a coding attempt for `token`; only `accepted` attempts commit and
    /// release `token`'s reservation.
    pub(crate) fn attempt(
        &mut self,
        token: u64,
        actual: i128,
        accepted: bool,
        strict: bool,
        future_floor: i128,
    ) -> Result<(), LedgerError> {
        if actual < 0 || future_floor < 0 {
            return Err(LedgerError::InvalidArgument);
        }
        if !self.reserved.contains_key(&token) {
            return Err(LedgerError::UnknownReservation);
        }
        if !accepted {
            #[cfg(test)]
            {
                self.attempts += 1;
            }
            return Ok(());
        }
        let avail = self.available(token, future_floor);
        if strict && actual > avail {
            return Err(LedgerError::Infeasible {
                needed: actual,
                available: avail,
            });
        }
        #[cfg(test)]
        {
            self.attempts += 1;
            self.committed_count += 1;
        }
        if let Some(prev) = self.reserved.remove(&token) {
            self.reserved_total -= prev;
        }
        self.committed += actual;
        self.mark_committed(token);
        Ok(())
    }

    /// Releases an active reservation without debiting `committed`.
    #[cfg(test)]
    pub(crate) fn cancel(&mut self, token: u64) -> Result<i128, LedgerError> {
        let prev = self
            .reserved
            .remove(&token)
            .ok_or(LedgerError::UnknownReservation)?;
        self.reserved_total -= prev;
        Ok(prev)
    }

    /// Records an accepted frame commit directly without allocating a `BTreeMap`
    /// reservation entry, preserving [`Self::committed`] and advancing ordered
    /// commit tracking across mode reconfigurations.
    pub(crate) fn record_unreserved(&mut self, token: u64, actual: i128) {
        #[cfg(test)]
        {
            self.attempts += 1;
            self.committed_count += 1;
        }
        self.committed += actual;
        self.mark_committed(token);
    }

    /// Replaces the total budget while preserving `committed` and active reservations.
    pub(crate) const fn reset_budget(&mut self, new_budget: i128) {
        self.budget = new_budget;
    }
}

/// Reconciles coding-order commits against output-order temporal unit payloads (in bits).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClockReconciliation {
    pub(crate) coded_base: u64,
    pub(crate) enhancement: u64,
    pub(crate) show_existing: u64,
    pub(crate) repeat: u64,
    pub(crate) padding: u64,
    pub(crate) pending_tu: u64,
    pub(crate) emitted_payload: u64,
    #[cfg(test)]
    pub(crate) retries: u64,
}

impl ClockReconciliation {
    #[cfg(test)]
    pub(crate) const fn record_retry(&mut self) {
        self.retries += 1;
    }

    pub(crate) const fn record_coded(&mut self, is_base: bool, bits: u64) {
        if is_base {
            self.coded_base += bits;
        } else {
            self.enhancement += bits;
        }
        self.pending_tu += bits;
    }

    pub(crate) const fn record_show_existing(&mut self, is_repeat: bool, bits: u64) {
        if is_repeat {
            self.repeat += bits;
        } else {
            self.show_existing += bits;
        }
        self.pending_tu += bits;
    }

    pub(crate) const fn record_padding(&mut self, bits: u64) {
        self.padding += bits;
        self.pending_tu += bits;
    }

    pub(crate) const fn close_temporal_unit(&mut self, packet_bits: u64) -> bool {
        if self.pending_tu != packet_bits {
            return false;
        }
        self.pending_tu = 0;
        self.emitted_payload += packet_bits;
        true
    }

    pub(crate) const fn coded_bits(&self) -> u64 {
        self.coded_base + self.enhancement
    }

    pub(crate) const fn useful_bits(&self) -> u64 {
        self.coded_bits() + self.show_existing + self.repeat
    }

    pub(crate) const fn is_balanced(&self) -> bool {
        self.pending_tu == 0 && self.useful_bits() + self.padding == self.emitted_payload
    }

    pub(crate) const fn matches_ledger(&self, ledger: &Ledger) -> bool {
        self.coded_bits() as i128 == ledger.committed()
    }
}
