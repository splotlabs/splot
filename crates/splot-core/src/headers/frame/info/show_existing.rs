// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The AV2 § 5.18.2 show-existing-frame (SEF) sub-path.

use crate::error::{Error, Result, TrailingBitsErrorKind};
use crate::headers::frame::size::ceil_log2;
use crate::headers::frame::tail::parse_film_grain_config_with_reader;
use crate::headers::sequence::SequenceHeader;
use crate::obu::parse_trailing_bits_with_reader;
use crate::syntax::{SyntaxObserver, SyntaxReader};

use super::super::ref_state::ReferenceHeaderState;
use super::{
    FRAME_HEADER_INFO_FEATURE, FrameHeaderCore, FrameHeaderParseStatus, FrameLayerIds,
    SefTrailingBits, frame_tail_input, read_order_hint, stop_unsupported,
};

fn classify_sef_trailing_bits<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> SefTrailingBits {
    let remaining = sr.remaining_bits();
    match parse_trailing_bits_with_reader(sr, remaining) {
        Ok(()) => SefTrailingBits::Valid,
        Err(Error::InvalidTrailingBits { kind, .. }) => match kind {
            TrailingBitsErrorKind::Empty => SefTrailingBits::Empty,
            TrailingBitsErrorKind::MissingOneBit => SefTrailingBits::MissingOneBit,
            TrailingBitsErrorKind::ZeroBitNotZero => SefTrailingBits::ZeroBitNotZero,
        },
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
    let frame_to_show_map_idx = sr.read_bits(
        "frame_to_show_map_idx",
        ceil_log2(u32::from(inter.num_ref_frames)),
    )?;
    core.frame_to_show_map_idx = Some(frame_to_show_map_idx);
    let derive_sef_order_hint = sr.read_flag("derive_sef_order_hint")?;
    core.derive_sef_order_hint = Some(derive_sef_order_hint);
    if !derive_sef_order_hint {
        read_order_hint(
            sr,
            core,
            seq,
            inter.order_hint_bits,
            reference_state,
            layer_ids,
        )?;
    } else if let Ok(index) = usize::try_from(frame_to_show_map_idx) {
        sr.absent("order_hint_lsb", "derive_sef_order_hint");
        core.order_hint = reference_state
            .and_then(|s| s.slot_facts_or_default(index))
            .map(|f| f.order_hint);
    }
    core.refresh_frame_flags = Some(0);
    core.immediate_output_frame = Some(true);
    core.implicit_output_frame = Some(false);
    let Some(input) = frame_tail_input(core, seq, false) else {
        return stop_unsupported(core, FRAME_HEADER_INFO_FEATURE);
    };
    match parse_film_grain_config_with_reader(sr, input) {
        Ok(film_grain) => {
            core.sef_film_grain = Some(film_grain);
            core.sef_trailing_bits = Some(classify_sef_trailing_bits(sr));
            core.status = FrameHeaderParseStatus::ShowExistingFrameComplete;
            Ok(())
        }
        Err(Error::UnexpectedEof { .. }) => {
            core.status = FrameHeaderParseStatus::StoppedInsideShowExistingFrame;
            Ok(())
        }
        Err(error) => Err(error),
    }
}
