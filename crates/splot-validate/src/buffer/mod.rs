// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 v1.0.0 Annex E decoding schedule mode for the coded-data smoothing buffer.
//! An event describes an observation, never a verdict on all level constraints.

mod input;
mod schedule;
#[cfg(test)]
mod tests;

/// One observation. Equal times order the end of arrival before removal,
/// followed by the start of the next arrival and then output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventKind {
    /// All bits of the group have arrived.
    LastBit,
    /// Low-delay mode postponed the scheduled removal to a decode tick.
    Deferred,
    /// The decoder removed the complete group.
    Removal,
    /// Strict arrival failed. No bits were removed and the schedule stops here.
    Underflow,
    /// The first bit starts entering the smoothing buffer.
    FirstBit,
    /// Scheduled presentation, independent of stored reference pictures.
    Output,
}

/// One event in the time and fullness units of its enclosing schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferEvent {
    /// Index into [`Schedule::groups`].
    pub group: usize,
    /// Boundary observed.
    pub kind: EventKind,
    /// Exact time in ticks from the beginning of the model epoch.
    pub time: u128,
    /// Fullness immediately before the action, in units of 1 / units_per_bit bits.
    pub before: u128,
    /// Fullness immediately after the action, in the same units.
    pub after: u128,
    /// The buffer exceeded its capacity before this action (Annex E.7.3).
    pub overflow: bool,
}

/// Signaled timing and derived level limits for one extended layer (Annex E.2–3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parameters {
    /// Extended layer under test.
    pub layer: u8,
    /// Level and profile adjusted peak bits per second. Capacity is one second of bits.
    pub bit_rate: u64,
    /// Maximum luma samples per second.
    pub decode_rate: u64,
    /// Content interpretation clock frequency in Hz.
    pub time_scale: u32,
    /// Time units per decoding tick.
    pub decode_tick: u32,
    /// Time units per constant picture interval.
    pub display_interval: u64,
    /// Decoder buffer delay in 90 kHz ticks.
    pub decoder_delay: u32,
    /// Encoder buffer delay in 90 kHz ticks.
    pub encoder_delay: u32,
    /// Allow delayed removal at a decoding tick.
    pub low_delay: bool,
    /// Group index that determines the initial presentation delay.
    pub initial_display_delay_minus_1: u8,
}

/// A decodable frame group with source coordinates in absolute file bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    /// Header of the first frame-bearing OBU.
    pub frame: u64,
    /// Header of the associated buffer removal timing OBU.
    pub timing: u64,
    /// Active sequence header.
    pub sequence: u64,
    /// Effective content interpretation header.
    pub content: u64,
    /// Temporal layer of the decoded frame.
    pub temporal: u8,
    /// Embedded layer of the decoded frame.
    pub embedded: u8,
    /// Bits in the Annex B length prefixes counted in this group.
    pub prefix_bits: u64,
    /// Total Annex B bits including length prefixes and excluding IVF headers.
    pub coded_bits: u64,
    /// Signaled removal time in decoding ticks.
    pub removal_time: u32,
    /// Whether later groups use this frame as their timing origin.
    pub random_access: bool,
    /// Decode work for the initial presentation time (Annex E.5.6).
    pub luma_samples: u64,
}

/// One independent clock epoch. Time and fullness use exact integer ratios.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    /// In-band inputs and level-derived rates.
    pub parameters: Parameters,
    /// Groups in decode order.
    pub groups: Vec<Group>,
    /// Events through the end or the first strict underflow.
    pub events: Vec<BufferEvent>,
    /// Divide event times by this value to obtain seconds.
    pub ticks_per_second: u128,
    /// Divide each fullness by this value to obtain bits.
    pub units_per_bit: u128,
}

/// Why an exact schedule is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ModelError {
    /// A time or occupancy exceeded the integer range.
    #[error("The exact schedule exceeds the arithmetic range.")]
    Arithmetic,
    /// The next group would precede a prior removal.
    #[error("Removal times do not increase in decode order.")]
    InvalidOrder,
    /// Delay outside the Annex E.7.8 limits.
    #[error("The decoder buffer delay must be between 1 and 90000 ticks.")]
    InvalidDelay,
    /// Missing output timing or too few groups to establish its origin.
    #[error("The presentation origin or interval is unavailable.")]
    MissingPresentation,
    /// External timing or a different model would be necessary.
    #[error("The stream does not supply decoding schedule timing.")]
    MissingTiming,
    /// A profile or level has no applicable rate table.
    #[error("The profile, tier or level has no applicable rate limit.")]
    NoRate,
    /// Unsupported layer or operating point configuration.
    #[error("This schedule requires one whole extended layer and one embedded layer.")]
    Layer,
    /// No reliable mapping between groups and output frames.
    #[error("This schedule requires one immediate output per temporal unit.")]
    OutputOrder,
    /// The parser could not establish the frame's decoding cost.
    #[error("The frame header does not supply enough information for this schedule.")]
    UnavailableFrame,
    /// Broken syntax or framing made the evidence unreliable.
    #[error("The stream failed framing or syntax checks.")]
    Malformed,
    /// The run reached a configured limit.
    #[error("The buffer analysis reached a processing limit.")]
    Limit,
    /// The consumer stopped the run.
    #[error("The buffer analysis stopped.")]
    Cancelled,
    /// An input read failed.
    #[error("Cannot read the coded data.")]
    Read,
}

/// Simulate the in-band decoding schedule for a whole extended layer.
/// Input may be Annex B or IVF. One immediately presented frame per temporal
/// unit and a constant picture interval are required. No external clock is
/// inferred. Results are ordered by model epoch, then by time within the epoch.
/// A new set of model parameters at a random access point starts at time zero.
///
/// The caller limits individual units and the number of OBUs. At most 4,096
/// groups are retained. The validator checks the source before simulation.
///
/// # Errors
/// Returns [`ModelError`] for unsupported or incomplete input, a processing
/// limit, cancellation or failed arithmetic. Strict underflow is an event.
pub fn simulate(
    input: impl std::io::Read,
    max_unit_bytes: usize,
    max_obus: u64,
    mut stop: impl FnMut() -> bool,
) -> Result<Vec<Schedule>, ModelError> {
    let limits = crate::ValidationLimits {
        max_unit_bytes,
        max_obus,
        max_diagnostics: 0,
    };
    let observations = input::collect(input, limits, &mut stop)?;
    let mut schedules = Vec::new();
    for epoch in observations.chunk_by(|a, b| a.parameters == b.parameters) {
        if stop() {
            return Err(ModelError::Cancelled);
        }
        let first = epoch.first().ok_or(ModelError::MissingTiming)?;
        if !first.group.random_access {
            return Err(ModelError::MissingTiming);
        }
        let groups = epoch.iter().map(|row| row.group).collect();
        schedules.push(first.parameters.schedule(groups)?);
    }
    if stop() {
        return Err(ModelError::Cancelled);
    }
    Ok(schedules)
}
