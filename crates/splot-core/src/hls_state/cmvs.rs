// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-multistream-video-sequence (CMVS) § 7.3.2 boundary state machine.

use super::msdo::MsdoObservation;

/// Three-state § 7.3.2 CMVS membership.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CmvsState {
    /// Definitively outside a CMVS.
    #[default]
    Outside,
    /// Definitively inside a CMVS.
    Inside,
    /// Membership cannot be proved from modeled state.
    Unknown,
}

/// Per-temporal-unit facts accumulated for § 7.3.2 CMVS transitions.
#[derive(Debug, Default, Clone, Copy)]
pub struct CmvsTuFacts {
    /// Whether an `OBU_CLOSED_LOOP_KEY` was observed in this temporal unit.
    pub has_clk: bool,
    /// MSDO observation in this temporal unit, if any.
    pub msdo: Option<MsdoObservation>,
    /// Whether a global LCR OBU was observed in this temporal unit.
    pub global_lcr_present: bool,
}

/// Facts of a just-completed temporal unit for boundary-set checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CmvsCompletedFacts {
    /// Committed CMVS membership before applying this TU's transitions.
    pub was_inside_before: bool,
    /// Temporal unit contained a CLK.
    pub has_clk: bool,
    /// Temporal unit contained an `OBU_MSDO`.
    pub msdo_present: bool,
    /// Temporal unit contained a global LCR OBU.
    pub global_lcr_present: bool,
}

/// Action on the active CMVS window lower bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmvsWindowAction {
    /// Begin condition fired; open a fresh window at this temporal unit.
    Open,
    /// Continuation; preserve the existing window start.
    Keep,
    /// End condition or undecidable carry; close the window.
    Close,
}

/// Disposition for § 6.4.1 cross-layer monotonic-output-order checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonotonicVerdict {
    /// Not definitively inside a CMVS; skip.
    Skip,
    /// Definitively inside a CMVS; emit immediately.
    EmitNow,
    /// Provisionally inside a CMVS until TU completion; defer.
    Defer,
}

/// Generic § 7.3.2 CMVS begin/end tracker with optional deferred payload `D`.
#[derive(Debug)]
pub struct CmvsTracker<D = ()> {
    /// Committed CMVS membership after the last completed TU.
    pub state: CmvsState,
    /// In-progress temporal-unit facts.
    pub current_tu: CmvsTuFacts,
    /// Provisional items queued before TU completion.
    pub pending_monotonic: Vec<D>,
    /// Facts of the last completed temporal unit.
    pub last_completed: Option<CmvsCompletedFacts>,
    /// Temporal-unit index where the active CMVS window opened.
    pub cmvs_start_tu_index: Option<u64>,
    /// Temporal-unit index of the last completed temporal unit.
    pub last_completed_tu_index: Option<u64>,
}

impl<D> Default for CmvsTracker<D> {
    fn default() -> Self {
        Self {
            state: CmvsState::Outside,
            current_tu: CmvsTuFacts::default(),
            pending_monotonic: Vec::new(),
            last_completed: None,
            cmvs_start_tu_index: None,
            last_completed_tu_index: None,
        }
    }
}

impl<D> CmvsTracker<D> {
    /// Effective CMVS membership for OBUs observed so far in the current TU.
    #[must_use]
    pub const fn state(&self) -> CmvsState {
        if self.current_tu.has_clk {
            if self.current_tu.msdo.is_some() {
                return CmvsState::Inside;
            }
            if matches!(self.state, CmvsState::Inside) {
                return if self.current_tu.global_lcr_present {
                    CmvsState::Unknown
                } else {
                    CmvsState::Outside
                };
            }
        }
        self.state
    }

    /// Returns `true` when committed membership is `Inside`.
    #[must_use]
    pub const fn committed_inside(&self) -> bool {
        matches!(self.state, CmvsState::Inside)
    }

    /// Returns the § 6.4.1 monotonic-output-order check disposition.
    #[must_use]
    pub const fn monotonic_verdict(&self) -> MonotonicVerdict {
        match self.state() {
            CmvsState::Inside if self.current_tu.has_clk => MonotonicVerdict::EmitNow,
            CmvsState::Inside => MonotonicVerdict::Defer,
            CmvsState::Outside | CmvsState::Unknown => MonotonicVerdict::Skip,
        }
    }

    /// Queues a provisional item for flush at TU completion.
    pub fn queue_provisional_monotonic(&mut self, item: D) {
        self.pending_monotonic.push(item);
    }

    /// Records a CLK in the current temporal unit.
    pub const fn note_clk(&mut self) {
        self.current_tu.has_clk = true;
    }

    /// Records an MSDO observation in the current temporal unit.
    pub const fn note_msdo(&mut self, observation: MsdoObservation) {
        self.current_tu.msdo = Some(observation);
    }

    /// Records a global LCR OBU in the current temporal unit.
    pub const fn note_global_lcr_present(&mut self) {
        self.current_tu.global_lcr_present = true;
    }

    /// Returns the current CMVS window start temporal-unit index, if active.
    #[must_use]
    pub const fn current_cmvs_start_tu_index(&self) -> Option<u64> {
        self.cmvs_start_tu_index
    }

    /// Returns the last completed temporal-unit index.
    #[must_use]
    pub const fn last_completed_tu_index(&self) -> Option<u64> {
        self.last_completed_tu_index
    }

    /// Completes the current temporal unit and invokes `on_emit` for any flushed items
    /// if the completed temporal unit is definitively inside a CMVS.
    pub fn complete_temporal_unit(&mut self, completed_tu_index: u64, mut on_emit: impl FnMut(D)) {
        let facts = core::mem::take(&mut self.current_tu);
        let was_inside_before = matches!(self.state, CmvsState::Inside);
        self.last_completed = Some(CmvsCompletedFacts {
            was_inside_before,
            has_clk: facts.has_clk,
            msdo_present: facts.msdo.is_some(),
            global_lcr_present: facts.global_lcr_present,
        });
        let (next, window_action) = self.next_state(&facts);
        self.state = next;
        self.last_completed_tu_index = Some(completed_tu_index);
        match window_action {
            CmvsWindowAction::Open => self.cmvs_start_tu_index = Some(completed_tu_index),
            CmvsWindowAction::Keep => {
                self.cmvs_start_tu_index.get_or_insert(completed_tu_index);
            }
            CmvsWindowAction::Close => self.cmvs_start_tu_index = None,
        }
        let pending = core::mem::take(&mut self.pending_monotonic);
        if matches!(self.state, CmvsState::Inside) {
            for item in pending {
                on_emit(item);
            }
        }
    }

    /// Returns `true` when the last completed TU is a § 7.3.2 boundary-set divergence candidate.
    #[must_use]
    pub const fn last_completed_is_boundary_divergence_candidate(&self) -> bool {
        match self.last_completed {
            Some(f) => f.was_inside_before && f.has_clk && !f.msdo_present && f.global_lcr_present,
            None => false,
        }
    }

    /// Computes the next [`CmvsState`] and [`CmvsWindowAction`] for `facts`.
    #[must_use]
    pub const fn next_state(&self, facts: &CmvsTuFacts) -> (CmvsState, CmvsWindowAction) {
        if facts.has_clk {
            let currently_active = matches!(self.state, CmvsState::Inside);
            match facts.msdo {
                Some(_) if !currently_active => {
                    return (CmvsState::Inside, CmvsWindowAction::Open);
                }
                Some(MsdoObservation::Changed) => {
                    return (CmvsState::Inside, CmvsWindowAction::Open);
                }
                Some(MsdoObservation::First | MsdoObservation::Unchanged) => {
                    return (CmvsState::Inside, CmvsWindowAction::Keep);
                }
                None => {
                    if facts.global_lcr_present && !currently_active {
                        return (CmvsState::Unknown, CmvsWindowAction::Open);
                    }
                }
            }
        }

        if matches!(self.state, CmvsState::Inside) {
            if facts.has_clk && facts.msdo.is_none() {
                return if facts.global_lcr_present {
                    (CmvsState::Unknown, CmvsWindowAction::Close)
                } else {
                    (CmvsState::Outside, CmvsWindowAction::Close)
                };
            }
            return (CmvsState::Inside, CmvsWindowAction::Keep);
        }

        if matches!(self.state, CmvsState::Unknown) && self.cmvs_start_tu_index.is_some() {
            return (self.state, CmvsWindowAction::Keep);
        }
        (self.state, CmvsWindowAction::Close)
    }
}
