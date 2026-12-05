// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bridge frame (`OBU_BRIDGE_FRAME`) planning and emission for per-frame
//! down-scaling under [`crate::Config::bridge_frames`] (§ 5.18.2, § 5.18.4.2,
//! § 6.17.2).

use splot_core::headers::frame::{
    BridgeFrameParams, FrameReferenceStateView, FrameSize, ObuLayerScope, RESTRICTED_ORDER_HINT,
    build_bridge_frame_header, encode_bridge_frame_obu, encode_temporal_delimiter_obu,
};
use splot_core::types::{EmbeddedLayerId, TemporalLayerId};

use crate::error::{Error, Result};
use crate::gop::{GopFrame, GopStep};
use crate::intra_frame::{IntraFrameCoder, coding};
use crate::rate_control::FrameType;

/// Bitmask of reference slots whose current contents are still needed by a
/// later `ShowExisting` step (either in `remaining` before any intervening
/// refresh, or deferred in `pending_sef`).
#[cold]
#[inline(never)]
pub(crate) fn protected_sef_slots(
    current_refresh: u32,
    remaining: &[GopStep],
    pending_sef: Option<u32>,
) -> u32 {
    let mut mask = 0u32;
    let mut refreshed = current_refresh;
    for step in remaining {
        match *step {
            GopStep::Code(frame) => {
                refreshed |= if frame.frame_type == FrameType::Key {
                    u32::MAX
                } else {
                    frame.refresh_frame_flags
                };
            }
            GopStep::ShowExisting { slot, .. } if slot < 32 => {
                if (refreshed >> slot) & 1 == 0 {
                    mask |= 1u32 << slot;
                }
            }
            GopStep::ShowExisting { .. } => {}
        }
    }
    if let Some(slot) = pending_sef
        && slot < 32
        && (refreshed >> slot) & 1 == 0
    {
        mask |= 1u32 << slot;
    }
    mask
}

/// Upper bound on `OBU_BRIDGE_FRAME` headers emitted per coded frame for
/// `schedule` under `Config::bridge_frames` (used by Annex A.4 header-rate
/// admission).
#[cold]
#[inline(never)]
pub(crate) fn max_bridges_per_frame(schedule: &[u8]) -> u32 {
    let (Some(&min_d), Some(&max_d)) = (schedule.iter().min(), schedule.iter().max()) else {
        return 0;
    };
    if min_d == 0 || max_d <= min_d {
        return 0;
    }
    let mut steps = 0u32;
    let mut cur = u32::from(min_d);
    let target = u32::from(max_d);
    while cur < target {
        cur = cur.saturating_mul(2);
        steps += 1;
    }
    steps
}

struct BridgeSource {
    slot: u32,
    width: u32,
    height: u32,
    overwrite_dst: Option<u32>,
}

/// Emits zero or more chained `OBU_BRIDGE_FRAME`s (each shrinking at most 2x
/// per axis per § 6.17.2) before coding a down-scaled inter frame `plan` at
/// `target` dimensions, updating `coder.references` and clearing stale
/// `slot_intra` / `slot_hash` entries for refreshed slots.
///
/// When at least one bridge OBU is emitted and `plan.opens_temporal_unit` is
/// set, prepends `OBU_TEMPORAL_DELIMITER` to the returned bytes and clears
/// `plan.opens_temporal_unit` so the bridge(s) and following frame share one
/// temporal unit.
#[cold]
#[inline(never)]
pub(crate) fn emit_bridges_for_frame(
    coder: &mut IntraFrameCoder,
    plan: &mut GopFrame,
    target: FrameSize,
    protected_sef: u32,
) -> Result<Vec<u8>> {
    if plan.frame_type != FrameType::Inter || plan.intra_only || plan.leading {
        return Ok(Vec::new());
    }

    let Some(BridgeSource {
        slot: mut cur_slot,
        width: mut cur_w,
        height: mut cur_h,
        mut overwrite_dst,
    }) = select_bridge_source(
        &coder.references.header_view(),
        (plan.mlayer, plan.tlayer),
        target,
        protected_sef,
    )?
    else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    while cur_w > target.width || cur_h > target.height {
        let next_w = cur_w.div_ceil(2).max(target.width).min(cur_w);
        let next_h = cur_h.div_ceil(2).max(target.height).min(cur_h);
        if next_w == cur_w && next_h == cur_h {
            break;
        }
        let bridge_tlayer = coder
            .references
            .slot_tlayer_id(cur_slot)
            .unwrap_or(TemporalLayerId::BASE);
        let params = BridgeFrameParams {
            ref_idx: cur_slot,
            overwrite_refresh_flags: overwrite_dst.map(|dst| 1u32 << dst),
            frame_size: FrameSize::new(next_w, next_h),
            film_grain: None,
            layers: ObuLayerScope {
                xlayer: coder.xlayer,
                mlayer: plan.mlayer,
                tlayer: bridge_tlayer,
            },
        };
        let header =
            build_bridge_frame_header(&coder.view, &coder.references.header_view(), &params)
                .map_err(|source| Error::Coding {
                    stage: "bridge frame header",
                    source: Box::new(source),
                })?;
        if out.is_empty() && plan.opens_temporal_unit {
            let td = encode_temporal_delimiter_obu().map_err(|source| Error::Coding {
                stage: "bridge temporal delimiter",
                source: Box::new(source),
            })?;
            out.extend_from_slice(&td);
            plan.opens_temporal_unit = false;
        }
        let obu = encode_bridge_frame_obu(&header).map_err(|source| Error::Coding {
            stage: "bridge frame OBU",
            source: Box::new(source),
        })?;
        out.extend_from_slice(&obu);

        coder
            .references
            .update_bridge(&header.core, (plan.mlayer, bridge_tlayer))
            .map_err(coding("bridge reference update"))?;

        let refreshed = header.core.refresh_frame_flags.unwrap_or(0);
        for (slot, (intra, hash)) in coder
            .slot_intra
            .iter_mut()
            .zip(coder.slot_hash.iter_mut())
            .enumerate()
        {
            if (refreshed >> slot) & 1 == 1 {
                *intra = None;
                hash.clear();
            }
        }
        if let Some(dst) = overwrite_dst.take() {
            cur_slot = dst;
        }
        cur_w = next_w;
        cur_h = next_h;
    }

    Ok(out)
}

/// Chooses the reference slot and optional destination slot to bridge down
/// toward `target`, or `None` when the newest eligible reference already fits
/// within `target` (upscaling or same-size).
#[cold]
#[inline(never)]
fn select_bridge_source(
    refs: &FrameReferenceStateView<'_>,
    (mlayer, max_tlayer): (EmbeddedLayerId, TemporalLayerId),
    target: FrameSize,
    protected_sef: u32,
) -> Result<Option<BridgeSource>> {
    let (Some(valid), Some(widths), Some(heights), Some(hints), Some(counters)) = (
        refs.ref_valid,
        refs.ref_frame_width,
        refs.ref_frame_height,
        refs.ref_order_hint,
        refs.ref_counter,
    ) else {
        return Ok(None);
    };
    let count = valid.len();

    let mut newest_any: Option<(u32, u32, u32, u32)> = None;
    let mut newest_unprotected_larger: Option<(u32, u32, u32, u32)> = None;
    let mut newest_protected_larger: Option<(u32, u32, u32, u32)> = None;
    let mut has_scale_valid_ref = false;
    let mut first_free_slot: Option<u32> = None;

    for slot in 0..count {
        let slot_u32 = slot as u32;
        if !valid[slot] {
            if first_free_slot.is_none() && (protected_sef >> slot) & 1 == 0 {
                first_free_slot = Some(slot_u32);
            }
            continue;
        }
        if hints.get(slot).copied() == Some(RESTRICTED_ORDER_HINT) {
            continue;
        }
        if refs
            .ref_mlayer_id
            .and_then(|layers| layers.get(slot))
            .is_some_and(|&m| m != mlayer.get())
        {
            continue;
        }
        if refs
            .ref_tlayer_id
            .and_then(|layers| layers.get(slot))
            .is_some_and(|&t| t > max_tlayer.get())
        {
            continue;
        }
        let (Some(&w), Some(&h)) = (widths.get(slot), heights.get(slot)) else {
            continue;
        };
        if w == 0 || h == 0 {
            continue;
        }
        if u64::from(target.width) * 2 >= u64::from(w)
            && u64::from(target.height) * 2 >= u64::from(h)
            && u64::from(target.width) <= u64::from(w) * 16
            && u64::from(target.height) <= u64::from(h) * 16
        {
            has_scale_valid_ref = true;
        }
        let counter = *counters.get(slot).unwrap_or(&0);
        if newest_any.is_none_or(|(best, ..)| counter >= best) {
            newest_any = Some((counter, slot_u32, w, h));
        }
        if w <= target.width && h <= target.height {
            continue;
        }
        let is_protected = (protected_sef >> slot) & 1 != 0
            || refs
                .ref_implicit_output_frame
                .and_then(|flags| flags.get(slot))
                .copied()
                .unwrap_or(false)
            || refs
                .ref_long_term_id
                .and_then(|ids| ids.get(slot))
                .is_some_and(Option::is_some);
        if !is_protected {
            if newest_unprotected_larger.is_none_or(|(best, ..)| counter >= best) {
                newest_unprotected_larger = Some((counter, slot_u32, w, h));
            }
        } else if newest_protected_larger.is_none_or(|(best, ..)| counter >= best) {
            newest_protected_larger = Some((counter, slot_u32, w, h));
        }
    }

    if let Some((_, _, w, h)) = newest_any
        && w <= target.width
        && h <= target.height
    {
        return Ok(None);
    }

    if let Some((_, slot, width, height)) = newest_unprotected_larger {
        return Ok(Some(BridgeSource {
            slot,
            width,
            height,
            overwrite_dst: None,
        }));
    }

    if !has_scale_valid_ref {
        if let (Some((_, slot, width, height)), Some(dst)) =
            (newest_protected_larger, first_free_slot)
        {
            return Ok(Some(BridgeSource {
                slot,
                width,
                height,
                overwrite_dst: Some(dst),
            }));
        }
        if newest_protected_larger.is_some() {
            return Err(Error::Unsupported {
                what: "no unprotected or free reference slot available for bridge frame",
            });
        }
    }

    Ok(None)
}

#[cfg(test)]
#[path = "intra_frame_bridge_tests.rs"]
mod tests;
