// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.18.2 show-existing-frame (SEF) sub-path.

use super::super::ref_state::ReferenceHeaderState;
use super::{
    FRAME_HEADER_INFO_FEATURE, FrameHeaderCore, FrameHeaderParseStatus, FrameLayerIds,
    SefTrailingBits, frame_tail_input, read_order_hint, stop_unsupported,
};
use crate::error::{Error, Result, TrailingBitsErrorKind};
use crate::headers::frame::size::ceil_log2;
use crate::headers::frame::tail::parse_film_grain_config_with_reader;
use crate::headers::sequence::SequenceHeader;
use crate::obu::parse_trailing_bits_with_reader;
use crate::syntax::{SyntaxObserver, SyntaxReader};
fn classify_sef_trailing_bits<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> SefTrailingBits {
    let rem = sr.remaining_bits();
    match parse_trailing_bits_with_reader(sr, rem) {
        Ok(()) => SefTrailingBits::Valid,
        Err(Error::InvalidTrailingBits {
            kind: TrailingBitsErrorKind::Empty,
            ..
        }) => SefTrailingBits::Empty,
        Err(Error::InvalidTrailingBits {
            kind: TrailingBitsErrorKind::ZeroBitNotZero,
            ..
        }) => SefTrailingBits::ZeroBitNotZero,
        Err(_) => SefTrailingBits::MissingOneBit,
    }
}
pub(super) fn parse_show_existing_frame<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    core: &mut FrameHeaderCore,
    seq: &SequenceHeader,
    reference_state: Option<&ReferenceHeaderState>,
    layer_ids: FrameLayerIds,
) -> Result<()> {
    let Some(inter) = seq.inter.as_ref() else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    let idx = sr.read_bits(
        "frame_to_show_map_idx",
        ceil_log2(u32::from(inter.num_ref_frames)),
    )?;
    core.frame_to_show_map_idx = Some(idx);
    let derive = sr.read_flag("derive_sef_order_hint")?;
    core.derive_sef_order_hint = Some(derive);
    if !derive {
        read_order_hint(
            sr,
            core,
            seq,
            inter.order_hint_bits,
            reference_state,
            layer_ids,
        )?;
    } else if let Ok(i) = usize::try_from(idx) {
        sr.absent("order_hint_lsb", "derive_sef_order_hint");
        core.order_hint = reference_state
            .and_then(|s| s.slot_facts_or_default(i))
            .map(|f| f.order_hint);
    }
    (
        core.refresh_frame_flags,
        core.immediate_output_frame,
        core.implicit_output_frame,
    ) = (Some(0), Some(true), Some(false));
    let Some(input) = frame_tail_input(core, seq, false) else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    match parse_film_grain_config_with_reader(sr, input) {
        Ok(fg) => {
            core.sef_film_grain = Some(fg);
            core.sef_trailing_bits = Some(classify_sef_trailing_bits(sr));
            core.status = FrameHeaderParseStatus::ShowExistingFrameComplete;
            Ok(())
        }
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideShowExistingFrame;
            Ok(())
        }
        Err(e) => Err(e),
    }
}
