// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.18.2 inter shared tail after `disable_cdf_update`.

use super::RESTRICTED_ORDER_HINT;
use super::info::FrameType;
use crate::error::{Error, Result};
use crate::headers::frame::global_motion::{
    GlobalMotionInput, GlobalMotionParams, GlobalMotionReferenceState,
    parse_global_motion_params_with_reader,
};
use crate::headers::frame::info::{
    FrameHeaderCore, FrameHeaderParseStatus, frame_tail_input, parse_shared_pre_lr_filters,
    parse_shared_quant_stage, stop_unsupported,
};
use crate::headers::frame::inter::{InterControl, PRIMARY_REF_NONE};
use crate::headers::frame::ref_state::ReferenceHeaderState;
use crate::headers::frame::restoration::{
    LrGeometry, parse_ccso_params_for_inter_with_reader, parse_ccso_params_with_reader,
    parse_lr_params_for_inter_with_reader,
};
use crate::headers::frame::tail::{
    TxMode, parse_film_grain_config_with_reader, read_tx_mode_with_reader,
};
use crate::headers::sequence::SequenceHeader;
use crate::hls::MultiFrameHeaderRecord;
use crate::syntax::{SyntaxObserver, SyntaxReader};
const FRAME_HEADER_INFO_FEATURE: &str = "AV2-5.18.2-FRAME-HEADER-INFO";
const DELTAWARP: usize = 3;
pub_structs! {
    /// Parsed § 5.18.2 inter-tail coding-mode arms after `ccso_params()`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables of § 5.18.2"
    )]
    pub struct InterTail {
        pub tx_mode: TxMode, pub reference_select: bool, pub skip_mode_present: bool,
        pub allow_bawp: bool, pub allow_warpmv_mode: bool, pub reduced_tx_set: u8,
        /// `global_motion_params()` (§ 5.18.9.1).
        pub global_motion: GlobalMotionParams,
    }
}
pub(crate) fn parse_inter_shared_tail<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    control: &InterControl,
    frame_type: FrameType,
    mfh: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    let (filter, inter) = (&seq.filter, &seq.inter);
    let derived_primary = derived_primary_is_none(control, reference_state, frame_type);
    let Some(coded_lossless) = parse_shared_quant_stage(sr, core, seq, mfh, false, |sr, seg| {
        crate::headers::frame::segmentation::parse_inter_segmentation_params_with_reader(
            sr,
            seg,
            mfh,
            derived_primary,
            frame_type == FrameType::Switch,
        )
    })?
    else {
        return Ok(());
    };
    if !parse_shared_pre_lr_filters(
        sr,
        core,
        seq,
        mfh,
        coded_lossless,
        false,
        inter.enable_df_sub_pu && frame_type == FrameType::Inter,
    )? {
        return Ok(());
    }
    let num_total_refs = control.num_total_refs.unwrap_or(0);
    let lr_geom = LrGeometry::new(seq.frame_sb_size(false), seq.general.chroma_format_idc);
    let lr_refs = if frame_type == FrameType::Switch {
        0
    } else {
        num_total_refs
    };
    let (lr_counts, lr_taps) =
        lr_reference_filters(reference_state, &control.ref_frame_idx, lr_refs);
    core.lr_params = match parse_lr_params_for_inter_with_reader(
        sr,
        coded_lossless,
        seq.num_planes(),
        filter,
        lr_geom,
        lr_refs,
        lr_counts,
        &[&lr_taps[0], &lr_taps[1], &lr_taps[2]],
        &control.ref_frame_idx,
        reference_state,
    ) {
        Ok(p) => Some(p),
        Err(Error::Unimplemented { feature }) => return stop_unsupported(core, feature),
        Err(e) => return Err(e),
    };
    core.ccso_params = Some(if frame_type == FrameType::Switch {
        parse_ccso_params_with_reader(sr, coded_lossless, seq)?
    } else {
        parse_ccso_params_for_inter_with_reader(sr, coded_lossless, seq, num_total_refs)?
    });
    parse_inter_tail_arms(
        sr,
        core,
        seq,
        control,
        frame_type,
        coded_lossless,
        reference_state,
    )
}
#[doc(hidden)]
pub fn chosen_primary_is_none(
    reference_state: Option<&ReferenceHeaderState>,
    ref_frame_idx: &[u32],
) -> Option<bool> {
    let state = reference_state.filter(|s| !s.has_unknown_active_slots())?;
    for &slot in ref_frame_idx {
        let i = usize::try_from(slot).ok()?;
        if i >= state.active_len() {
            return None;
        }
        if let Some(f) = state.valid_facts(i)
            && state.is_first_counter_slot(i)
            && f.is_inter()
            && f.order_hint != RESTRICTED_ORDER_HINT
        {
            return Some(false);
        }
    }
    Some(true)
}
fn derived_primary_is_none(
    control: &InterControl,
    reference_state: Option<&ReferenceHeaderState>,
    frame_type: FrameType,
) -> Option<bool> {
    if frame_type == FrameType::Switch {
        return Some(true);
    }
    if control.signal_primary_ref_frame == Some(true) {
        return control.primary_ref_frame.map(|p| p == PRIMARY_REF_NONE);
    }
    chosen_primary_is_none(reference_state, &control.ref_frame_idx)
}
type FilterTaps<'a> = [crate::tile::InlineVec<
    Option<&'a [i16]>,
    { super::restoration::MAX_WIENER_DICTIONARY_SLOTS },
>; 3];
/// Ordered § 5.20.10.6 reference counts and retained taps.
pub fn lr_reference_filters<'a>(
    reference_state: Option<&'a ReferenceHeaderState>,
    ref_frame_idx: &[u32],
    num_total_refs: u32,
) -> ([usize; 3], FilterTaps<'a>) {
    let (mut counts, mut entries): (_, FilterTaps<'_>) =
        ([0usize; 3], [crate::tile::InlineVec::empty(None); 3]);
    let Some(state) = reference_state else {
        return (counts, entries);
    };
    for &slot in ref_frame_idx.iter().take(num_total_refs as usize) {
        let slot = slot as usize;
        let Some(f) = state
            .valid_facts(slot)
            .filter(|f| f.order_hint != RESTRICTED_ORDER_HINT)
        else {
            continue;
        };
        let cls = f.lr_frame_filter_class_counts;
        counts[0] = counts[0].saturating_add(usize::from(cls[0]));
        counts[1] = counts[1].saturating_add(usize::from(cls[1]) + usize::from(cls[2]));
        if state.lr_frame_filter_taps.is_some() {
            let planes = state.lr_filter_taps(slot);
            entries[0].extend_within(
                (0..usize::from(cls[0]))
                    .map(|c| planes.and_then(|p| p[0].get(c)).map(AsRef::as_ref)),
            );
            for (plane, checks) in [(1usize, [1usize, 2usize]), (2, [2, 1])] {
                for check in checks {
                    if cls[check] > 0 {
                        let _ = entries[plane]
                            .push(planes.and_then(|p| p[check].first()).map(AsRef::as_ref));
                    }
                }
            }
        }
    }
    counts[2] = counts[1];
    (counts, entries)
}
fn parse_inter_tail_arms<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    control: &InterControl,
    frame_type: FrameType,
    coded_lossless: bool,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<()> {
    let inter = &seq.inter;
    let tx_mode = read_tx_mode_with_reader(sr, coded_lossless)?;
    let reference_select = sr.in_struct("frame_reference_mode", Some("5.18.8.3"), |sr| {
        sr.read_flag("reference_select")
    })?;
    let skip_mode_present = sr.in_struct("skip_mode_params", Some("5.18.8.2"), |sr| {
        let allowed = frame_type != FrameType::Switch;
        sr.read_flag_or(
            allowed,
            "skip_mode_present",
            "FrameType == SWITCH_FRAME",
            false,
        )
    })?;
    let allow_bawp = sr.read_flag_or(inter.enable_bawp, "allow_bawp", "!enable_bawp", false)?;
    let delta_warp = control
        .frame_enabled_motion_modes
        .is_some_and(|m| m.get(DELTAWARP).copied().unwrap_or(false));
    let allow_warpmv_mode = sr.read_flag_or(
        delta_warp,
        "allow_warpmv_mode",
        "!frame_enabled_motion_modes[DELTAWARP]",
        false,
    )?;
    let reduced_tx_set = sr.read_bits_u8("reduced_tx_set", 2)?;
    let gm = parse_global_motion_params_with_reader(
        sr,
        &GlobalMotionInput {
            frame_is_intra: false,
            frame_type,
            enable_global_motion: inter.enable_global_motion,
            num_total_refs: control.num_total_refs.unwrap_or(0),
            ref_frame_idx: &control.ref_frame_idx,
            reference_state: core
                .order_hint
                .zip(reference_state.filter(|s| !s.has_unknown_active_slots()))
                .map(|(order_hint, state)| GlobalMotionReferenceState { order_hint, state }),
        },
    )?;
    if gm.stop.is_some() {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    }
    let Some(input) = frame_tail_input(core, seq) else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    core.film_grain = Some(parse_film_grain_config_with_reader(sr, input)?);
    core.inter_tail = Some(InterTail {
        tx_mode,
        reference_select,
        skip_mode_present,
        allow_bawp,
        allow_warpmv_mode,
        reduced_tx_set,
        global_motion: gm,
    });
    core.status = FrameHeaderParseStatus::InterHeaderComplete;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::frame::ref_state::{RefSlotFacts, RefSlotState};
    use crate::headers::frame::restoration::SlotFrameFilterTaps;
    use std::sync::Arc;
    fn derive(
        counters: &[u32],
        is_inter: &[bool],
        hints: &[u32],
        refs: &[u32],
        signal: Option<bool>,
        primary: Option<u8>,
    ) -> Option<bool> {
        let mut st = ReferenceHeaderState::empty(counters.len());
        for i in 0..counters.len() {
            let mut f = RefSlotFacts::minimal(64, 64, hints[i]);
            f.base_q_idx = 100;
            f.frame_type = if is_inter[i] {
                FrameType::Inter
            } else {
                FrameType::Key
            };
            st.slots[i] = RefSlotState::Valid(f);
            st.counters[i] = counters[i];
        }
        let c = InterControl {
            signal_primary_ref_frame: signal,
            primary_ref_frame: primary,
            ref_frame_idx: refs.iter().copied().collect(),
            ..InterControl::default()
        };
        derived_primary_is_none(&c, Some(&st), FrameType::Inter)
    }
    fn lr_state(
        valid: &[bool],
        hints: &[u32],
        counts: &[[u8; 3]],
        taps: Vec<SlotFrameFilterTaps>,
    ) -> ReferenceHeaderState {
        let mut st = ReferenceHeaderState::empty(valid.len());
        for i in 0..valid.len() {
            if valid[i] {
                let mut f = RefSlotFacts::minimal(64, 64, hints[i]);
                f.base_q_idx = 100;
                f.lr_frame_filter_class_counts = counts[i];
                st.slots[i] = RefSlotState::Valid(f);
            }
        }
        st.lr_frame_filter_taps = Some(Arc::from(taps));
        st
    }
    #[test]
    fn primary_and_lr_reference_filter_cases() {
        assert_eq!(
            derive(&[0], &[false], &[0], &[0], Some(false), None),
            Some(true)
        );
        assert_eq!(
            derive(&[0], &[true], &[u32::MAX], &[0], Some(false), None),
            Some(true)
        );
        assert_eq!(
            derive(&[0, 0], &[false, true], &[0, 1], &[1], Some(false), None),
            Some(true)
        );
        assert_eq!(
            derive(&[0, 1], &[false, true], &[0, 1], &[1], Some(false), None),
            Some(false)
        );
        assert_eq!(
            derive(&[0], &[true], &[0], &[0], Some(true), Some(7)),
            Some(true)
        );
        assert_eq!(
            derive(&[0], &[false], &[0], &[0], Some(true), Some(0)),
            Some(false)
        );
        let mut taps: Vec<SlotFrameFilterTaps> = vec![Default::default(); 3];
        for (slot, plane, sample) in [(0, 0, 1), (0, 1, 2), (0, 2, 3), (2, 2, 4)] {
            let mut class = super::super::restoration::WienerNsCoeffs::default();
            assert!(class.push(sample).is_some() && taps[slot][plane].push(class).is_some());
        }
        let st = lr_state(
            &[true, false, true],
            &[0; 3],
            &[[2, 1, 1], [4, 1, 1], [1, 0, 1]],
            taps,
        );
        let (counts, entries) = lr_reference_filters(Some(&st), &[2, 1, 0, 0], 3);
        let samples = entries.map(|pl| pl.into_iter().map(|t| t.map(|v| v[0])).collect::<Vec<_>>());
        assert_eq!(
            (
                counts,
                samples[0].as_slice(),
                samples[1].as_slice(),
                samples[2].as_slice()
            ),
            (
                [3, 3, 3],
                &[None, Some(1), None][..],
                &[Some(4), Some(2), Some(3)][..],
                &[Some(4), Some(3), Some(2)][..]
            )
        );
        let st2 = lr_state(&[true], &[0], &[[1, 0, 0]], vec![Default::default()]);
        let (c2, e2) = lr_reference_filters(Some(&st2), &[0], 1);
        assert_eq!((c2[0], e2[0].len(), e2[0][0]), (1, 1, None));
        let st3 = lr_state(
            &[true, true],
            &[0, RESTRICTED_ORDER_HINT],
            &[[1, 1, 0], [2, 0, 1]],
            vec![Default::default(); 2],
        );
        let (c3, e3) = lr_reference_filters(Some(&st3), &[1, 0], 2);
        assert_eq!((c3, e3[0].len()), ([1, 1, 1], 1));
    }
}
