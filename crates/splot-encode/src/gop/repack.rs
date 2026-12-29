// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Temporal-unit hidden-frame repacking (§ 7.3.6) and repeat-spanning mini-GOP
//! planning for [`GopPlanner`].

use super::{GopPlanner, GopStep, SwitchKind};
use crate::error::{Error, Result};
use crate::rate_control::FrameType;

/// Deferred show-existing output waiting for any following hidden frames of
/// equal or higher temporal layer to pack ahead of it (§ 7.3.6).
#[derive(Debug, Clone, Copy)]
pub(super) struct PendingSef {
    pub(super) slot: u32,
    pub(super) display_index: u64,
    pub(super) order_hint: Option<u32>,
    pub(super) leading: bool,
}

impl GopPlanner {
    /// Whether hidden frames repack into the preceding lower-or-equal-layer
    /// output's temporal unit (§ 7.3.6).
    pub(super) const fn repack_hidden(&self) -> bool {
        self.max_tlayer_id > 0 && !self.implicit_output && self.mini_gop_size > 1
    }

    /// Whether the next mini-GOP starts with a RAS or restricted switch frame
    /// that must open its own temporal unit under hidden-frame repacking.
    pub(super) fn switch_barrier_next(&self) -> bool {
        self.repack_hidden()
            && self.switch_frames > 0
            && matches!(self.switch_kind, SwitchKind::Ras | SwitchKind::Restricted)
            && !self.open_loop_next()
            && (self.mini_gops + 1).is_multiple_of(self.switch_frames)
    }

    /// Emits any deferred show-existing output, closing an open temporal unit
    /// or opening a standalone one.
    pub(super) fn flush_pending_sef(&mut self, steps: &mut Vec<GopStep>) {
        if let Some(step) = self.finish() {
            steps.push(step);
        }
    }

    /// Flushes any deferred show-existing output at the end of the stream.
    pub(crate) fn finish(&mut self) -> Option<GopStep> {
        let sef = self.pending_sef.take()?;
        if let Some(held) = self.slots[sef.slot as usize].as_mut() {
            held.awaiting_show = false;
        }
        let opens_temporal_unit = self.after_output;
        self.after_output = true;
        Some(GopStep::ShowExisting {
            slot: sef.slot,
            display_index: sef.display_index,
            order_hint: sef.order_hint,
            leading: sef.leading,
            opens_temporal_unit,
        })
    }

    /// Hidden frames the next mini-GOP will code before flushing an active
    /// `pending_sef` into the still-open temporal unit (§ 7.3.6).
    #[cold]
    #[inline(never)]
    pub(crate) fn next_hidden_before_flush(&self, queued: usize, ended: bool) -> u64 {
        if self.pending_sef.is_none() || (ended && queued == 0) {
            return 0;
        }
        let first = self.next_display;
        let next_key = self.next_key();
        if first == next_key
            || self.switch_barrier_next()
            || (self.sef_repeat
                && first < self.repeat_order_hint_limit()
                && self.is_marked_repeat(first, next_key))
        {
            return 0;
        }
        let mut span = if self.starts_scene() {
            1
        } else {
            self.next_scene(first + 1) - first
        };
        if ended {
            span = span.min(queued as u64);
        }
        let coded = if self.sef_repeat && ended {
            (first..first + span)
                .filter(|&d| d == first || !self.is_marked_repeat(d, next_key))
                .count() as u64
        } else {
            span
        };
        let n = coded.min(self.mini_gop_size);
        if n == 0 {
            0
        } else {
            u64::from(n.ilog2().max(1))
        }
    }

    /// Codes a 1-frame hidden RAS or restricted switch barrier at `first` and
    /// defers its show-existing output under hidden-frame repacking (§ 7.3.6).
    #[cold]
    #[inline(never)]
    pub(super) fn plan_switch_barrier(
        &mut self,
        first: u64,
        anchor: u64,
        steps: &mut Vec<GopStep>,
    ) -> Result<()> {
        self.flush_pending_sef(steps);
        self.mini_gops += 1;
        self.switch_next = true;
        if self.switch_kind == SwitchKind::Restricted {
            self.restrict(anchor);
        }
        let frame = self.code(first, FrameType::Inter, false, 0, true)?;
        steps.push(GopStep::Code(frame));
        let slot = frame.first_refresh_slot().ok_or(Error::Unsupported {
            what: "a switch frame without a reference slot",
        })?;
        self.defer_hidden(slot, first);
        Ok(())
    }

    /// [`Self::next_len`] with `sef_repeat`: a leading repeat takes one frame;
    /// else the mini-GOP spans repeats up to `mini_gop_size` coded frames.
    /// With only two slots, pair a repeated source with the open-loop key.
    #[cold]
    #[inline(never)]
    pub(super) fn next_len_with_repeats(
        &self,
        queued: usize,
        ended: bool,
        to_end: u64,
    ) -> Option<usize> {
        let first = self.next_display;
        let next_key = self.next_key();
        let oh_repeat_limit = self.repeat_order_hint_limit();
        if first < oh_repeat_limit && self.is_marked_repeat(first, next_key) {
            return Some(1);
        }
        let end_limit = first
            .saturating_add(to_end)
            .min(oh_repeat_limit + 1)
            .max(first + 1);
        let stop = end_limit.min(first.saturating_add(queued as u64));
        let mut coded = 0u64;
        let mut last_coded = first;
        let mut display = first;
        while display < stop {
            if display == first || !self.is_marked_repeat(display, next_key) {
                if display == next_key
                    && self.ref_slots == 2
                    && !self.implicit_output
                    && coded > 1
                    && display > last_coded + 1
                {
                    return Some(1);
                }
                coded += 1;
                last_coded = display;
                if coded == self.longest_plan() {
                    return usize::try_from(last_coded - first + 1).ok();
                }
            }
            display += 1;
        }
        if display == end_limit || ended {
            usize::try_from(last_coded - first + 1).ok()
        } else {
            None
        }
    }

    /// Upper display-index bound for explicit-order-hint repeats (§ 5.18.2).
    /// Under hidden-frame repacking, layer-0 anchors are coded hidden and shown
    /// by SEF so `max_disp` stays at `hint_base` and every non-wrapping hint
    /// under `1 << order_hint_bits` derives directly.
    #[cold]
    #[inline(never)]
    pub(super) fn repeat_order_hint_limit(&self) -> u64 {
        if self.repack_hidden() {
            self.hint_base + (1u64 << self.order_hint_bits) - 1
        } else {
            self.max_disp_display() + self.half_order_hint_window()
        }
    }

    /// Display index of `max_disp` (§ 5.18.2 `get_disp_order_hint`,
    /// `docs/spec/av2/1.0.0/05-syntax-structures.md`) for layer 0, or
    /// `self.hint_base` when no non-restricted showable slot exists.
    #[cold]
    #[inline(never)]
    pub(super) fn max_disp_display(&self) -> u64 {
        (0..self.ref_slots)
            .filter_map(|slot| self.slots[slot])
            .filter(|held| {
                !held.restricted
                    && (held.shown || self.implicit_output)
                    && self.tlayer(held.layer) == 0
            })
            .map(|held| held.display_index)
            .max()
            .unwrap_or(self.hint_base)
    }

    /// Whether `display_index` was marked as a repeat and is not `next_key`.
    #[cold]
    #[inline(never)]
    pub(super) fn is_marked_repeat(&self, display_index: u64, next_key: u64) -> bool {
        display_index != next_key && self.repeats.binary_search(&display_index).is_ok()
    }

    /// Emits a leading repeat at `first` from the slot of the newest coded
    /// frame already shown.
    #[cold]
    #[inline(never)]
    pub(super) fn plan_leading_repeat(&mut self, first: u64) -> Result<Vec<GopStep>> {
        let mut steps = Vec::new();
        self.flush_pending_sef(&mut steps);
        self.repeats.remove(0);
        let slot = (0..self.ref_slots)
            .filter_map(|slot| self.slots[slot].map(|held| (held.display_index, slot as u32)))
            .max()
            .map(|(_, slot)| slot)
            .ok_or(Error::Unsupported {
                what: "a repeat without a coded frame",
            })?;
        self.next_display = first + 1;
        self.emit_repeats(slot, first..self.next_display, &mut steps);
        Ok(steps)
    }

    /// Appends explicit-order-hint show-existing steps for `repeats` from `slot`.
    #[cold]
    #[inline(never)]
    pub(super) fn emit_repeats(
        &mut self,
        slot: u32,
        repeats: core::ops::Range<u64>,
        steps: &mut Vec<GopStep>,
    ) {
        let last_repeat = self.repack_hidden().then(|| repeats.end - 1);
        for repeat in repeats {
            let order_hint = Some((repeat - self.hint_base) as u32);
            let leading = self.leading(repeat);
            if last_repeat == Some(repeat) {
                if let Some(held) = self.slots[slot as usize].as_mut() {
                    held.awaiting_show = true;
                }
                self.pending_sef = Some(PendingSef {
                    slot,
                    display_index: repeat,
                    order_hint,
                    leading,
                });
            } else {
                steps.push(GopStep::ShowExisting {
                    slot,
                    display_index: repeat,
                    order_hint,
                    leading,
                    opens_temporal_unit: true,
                });
            }
        }
        self.after_output = true;
    }
}
