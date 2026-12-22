// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coded-multistream-video-sequence (CMVS) § 7.3.2 boundary state machine.

use super::msdo::MsdoObservation;
pub_enums! {
    /// Three-state § 7.3.2 CMVS membership.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum CmvsState {
        /// The temporal unit is not in a CMVS.
        #[default] Outside,
        /// The temporal unit is in a CMVS.
        Inside,
        /// The unit has a closed-loop key frame and a global LCR but no MSDO, so the state cannot be decided.
        Unknown,
    }
    /// Action on the active CMVS window lower bound.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CmvsWindowAction {
        /// The window starts at the completed temporal unit.
        Open,
        /// The window keeps its start.
        Keep,
        /// The window has no start any more.
        Close,
    }
    /// Disposition for § 6.4.1 cross-layer monotonic-output-order checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MonotonicVerdict {
        /// Do not check: the temporal unit is not in a CMVS, or this is not known.
        Skip,
        /// Check now: a closed-loop key frame of this temporal unit already confirms the CMVS.
        EmitNow,
        /// Check when the temporal unit is complete, because its CMVS state can still change.
        Defer,
    }
}
pub_structs! {
    /// Per-temporal-unit facts accumulated for § 7.3.2 CMVS transitions.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct CmvsTuFacts {
        /// The unit contains a closed-loop key frame.
        pub has_clk: bool,
        /// Result for the last MSDO of the unit; `None` when it has no MSDO.
        pub msdo: Option<MsdoObservation>,
        /// The unit contains an LCR with `obu_xlayer_id` 31.
        pub global_lcr_present: bool,
    }
    /// Facts of a just-completed temporal unit for boundary-set checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CmvsCompletedFacts {
        /// The state was [`CmvsState::Inside`] before this unit changed it.
        pub was_inside_before: bool,
        /// The unit contained a closed-loop key frame.
        pub has_clk: bool,
        /// The unit contained an MSDO.
        pub msdo_present: bool,
        /// The unit contained an LCR with `obu_xlayer_id` 31.
        pub global_lcr_present: bool,
    }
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
    pub const fn committed_inside(&self) -> bool {
        matches!(self.state, CmvsState::Inside)
    }
    /// Returns the § 6.4.1 monotonic-output-order check disposition.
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
    /// Current CMVS window start temporal-unit index, if active.
    pub const fn current_cmvs_start_tu_index(&self) -> Option<u64> {
        self.cmvs_start_tu_index
    }
    /// Last completed temporal-unit index.
    pub const fn last_completed_tu_index(&self) -> Option<u64> {
        self.last_completed_tu_index
    }
    /// Completes the current temporal unit and flushes pending items if inside a CMVS.
    pub fn complete_temporal_unit(&mut self, completed_tu_index: u64, mut on_emit: impl FnMut(D)) {
        let facts = core::mem::take(&mut self.current_tu);
        self.last_completed = Some(CmvsCompletedFacts {
            was_inside_before: matches!(self.state, CmvsState::Inside),
            has_clk: facts.has_clk,
            msdo_present: facts.msdo.is_some(),
            global_lcr_present: facts.global_lcr_present,
        });
        let (next, action) = self.next_state(&facts);
        self.state = next;
        self.last_completed_tu_index = Some(completed_tu_index);
        match action {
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
    pub const fn last_completed_is_boundary_divergence_candidate(&self) -> bool {
        matches!(self.last_completed, Some(f) if f.was_inside_before && f.has_clk && !f.msdo_present && f.global_lcr_present)
    }
    /// Computes the next [`CmvsState`] and [`CmvsWindowAction`] for `facts`.
    pub const fn next_state(&self, facts: &CmvsTuFacts) -> (CmvsState, CmvsWindowAction) {
        let inside = matches!(self.state, CmvsState::Inside);
        if facts.has_clk {
            match facts.msdo {
                Some(_) if !inside => return (CmvsState::Inside, CmvsWindowAction::Open),
                Some(MsdoObservation::Changed) => {
                    return (CmvsState::Inside, CmvsWindowAction::Open);
                }
                Some(MsdoObservation::First | MsdoObservation::Unchanged) => {
                    return (CmvsState::Inside, CmvsWindowAction::Keep);
                }
                None if facts.global_lcr_present && !inside => {
                    return (CmvsState::Unknown, CmvsWindowAction::Open);
                }
                None => {}
            }
        }
        if inside {
            if facts.has_clk && facts.msdo.is_none() {
                return (
                    if facts.global_lcr_present {
                        CmvsState::Unknown
                    } else {
                        CmvsState::Outside
                    },
                    CmvsWindowAction::Close,
                );
            }
            return (CmvsState::Inside, CmvsWindowAction::Keep);
        }
        let act = if matches!(self.state, CmvsState::Unknown) && self.cmvs_start_tu_index.is_some()
        {
            CmvsWindowAction::Keep
        } else {
            CmvsWindowAction::Close
        };
        (self.state, act)
    }
}
