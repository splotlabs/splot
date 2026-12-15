// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 Annex E.5.1–4, E.5.7 and E.7.3–4. One time base per model epoch.

use super::{BufferEvent, EventKind, Group, ModelError, Parameters, Schedule};
use ModelError::{Arithmetic, InvalidOrder};

fn least_common_multiple(a: u128, b: u128) -> Result<u128, ModelError> {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    a.checked_div(x)
        .and_then(|v| v.checked_mul(b))
        .ok_or(Arithmetic)
}

fn advance(base: u128, ticks: u128, unit: u128) -> Result<u128, ModelError> {
    ticks
        .checked_mul(unit)
        .and_then(|v| base.checked_add(v))
        .ok_or(Arithmetic)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    time: u128,
    kind: EventKind,
    group: usize,
}

impl Parameters {
    pub(super) fn schedule(self, groups: Vec<Group>) -> Result<Schedule, ModelError> {
        let scale = [90_000, self.bit_rate, self.decode_rate]
            .into_iter()
            .try_fold(u128::from(self.time_scale), |a, b| {
                least_common_multiple(a, u128::from(b))
            })?;
        let ticks_per_bit = scale / u128::from(self.bit_rate);
        let unit = scale / u128::from(self.time_scale);
        let tick = advance(0, self.decode_tick.into(), unit)?;
        let delay = advance(0, self.decoder_delay.into(), scale / 90_000)?;
        let both = advance(delay, self.encoder_delay.into(), scale / 90_000)?;
        let mut points = Vec::with_capacity(groups.len() * 5);
        let mut rap = delay;
        let mut last = 0;
        let mut previous = None;
        let mut first_output = None;
        for (i, group) in groups.iter().enumerate() {
            let scheduled = if i == 0 {
                delay
            } else {
                advance(rap, group.removal_time.into(), tick)?
            };
            if previous.is_some_and(|time| scheduled <= time) {
                return Err(InvalidOrder);
            }
            if group.random_access {
                rap = scheduled;
            }
            let first = last.max(scheduled.saturating_sub(both));
            last = advance(first, group.coded_bits.into(), ticks_per_bit)?;
            let mut add = |time, kind| {
                points.push(Point {
                    time,
                    kind,
                    group: i,
                });
            };
            add(first, EventKind::FirstBit);
            add(last, EventKind::LastBit);
            let removal = if scheduled < last && self.low_delay {
                add(scheduled, EventKind::Deferred);
                advance(0, last.div_ceil(tick), tick)?
            } else {
                scheduled
            };
            add(removal, EventKind::Removal);
            previous = Some(removal);
            if i == usize::from(self.initial_display_delay_minus_1) {
                first_output = Some(advance(
                    removal,
                    group.luma_samples.into(),
                    scale / u128::from(self.decode_rate),
                )?);
            }
        }
        let mut output = first_output.ok_or(ModelError::MissingPresentation)?;
        let interval = advance(0, self.display_interval.into(), unit)?;
        for group in 0..groups.len() {
            if group > 0 {
                output = output.checked_add(interval).ok_or(Arithmetic)?;
            }
            points.push(Point {
                time: output,
                kind: EventKind::Output,
                group,
            });
        }
        points.sort_unstable();
        let mut events = Vec::with_capacity(points.len());
        let mut filling = false;
        let mut prior = 0;
        let mut level = 0_u128;
        for Point { time, kind, group } in points {
            if filling {
                level = level.checked_add(time - prior).ok_or(Arithmetic)?;
            }
            let before = level;
            let mut kind = kind;
            match kind {
                EventKind::FirstBit => filling = true,
                EventKind::LastBit => filling = false,
                EventKind::Removal => {
                    let amount = advance(0, groups[group].coded_bits.into(), ticks_per_bit)?;
                    if let Some(after) = level.checked_sub(amount) {
                        level = after;
                    } else {
                        kind = EventKind::Underflow;
                    }
                }
                EventKind::Output | EventKind::Deferred | EventKind::Underflow => {}
            }
            events.push(BufferEvent {
                group,
                kind,
                time,
                before,
                after: level,
                overflow: before > scale,
            });
            if kind == EventKind::Underflow {
                break;
            }
            prior = time;
        }
        Ok(Schedule {
            parameters: self,
            groups,
            events,
            ticks_per_second: scale,
            units_per_bit: ticks_per_bit,
        })
    }
}
