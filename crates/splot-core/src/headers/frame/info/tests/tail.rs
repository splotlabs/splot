// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header EOF, activation-prefix and display-order-hint tests.

use super::*;

#[test]
fn frame_header_core_inter_mv_precision_eof_boundaries_are_truncation() {
    for (order_hint_bits, use_qtr_precision_mv, expected_bits) in [(4, None, 32), (11, Some(0), 40)]
    {
        let mut seq = base_seq();
        seq.inter.as_mut().unwrap().order_hint_bits = order_hint_bits;
        seq.inter.as_mut().unwrap().explicit_ref_frame_map = true;
        seq.inter.as_mut().unwrap().enable_ref_frame_mvs = true;
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(0), uvlc(0), raw("1000") }
        crate::test_bits::tbits! { bits; f(0, u32::from(order_hint_bits)), raw("10"), f(0, 3) }
        crate::test_bits::tbits! { bits; f(0, 8), bit(1), f(1, 3), f(0, 3), raw("00") }
        if let Some(use_qtr_precision_mv) = use_qtr_precision_mv {
            bits.bit(use_qtr_precision_mv);
        }
        assert_eq!(bits.bit_len(), expected_bits);
        let data = bits.into_bytes();
        assert_eq!(data.len() * 8, expected_bits);
        let (core, _) = parse_body(&data, ObuType::RegularTileGroup, true, &seq).unwrap();
        assert_eq!(
            core.status,
            FrameHeaderParseStatus::StoppedInsideInterControl
        );
        assert!(core.status.is_truncated_in_modeled_region());
        let Some(inter) = core.inter.as_ref() else {
            panic!("partial inter facts were not preserved");
        };
        assert_eq!(inter.allow_screen_content_tools, Some(false));
        assert_eq!(inter.allow_intrabc, Some(false));
        assert_eq!(inter.force_integer_mv, None);
        assert_eq!(inter.mv_precision, None);
    }
}

#[test]
fn frame_header_core_eof_at_order_hint() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), uvlc(0), raw("001") }
    let data = bits.into_bytes();
    let err = parse_body(&data, ObuType::ClosedLoopKey, true, &base_seq()).unwrap_err();
    assert!(matches!(err, Error::UnexpectedEof { .. }));
}

#[test]
fn frame_header_core_eof_at_frame_size() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), uvlc(0), raw("001"), f(0, 4) }
    let data = bits.into_bytes();
    let err = parse_body(&data, ObuType::ClosedLoopKey, true, &base_seq()).unwrap_err();
    assert!(matches!(err, Error::UnexpectedEof { .. }));
}

#[test]
fn frame_header_core_without_sequence_is_activation_fields_only() {
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(0), uvlc(1) }
    let data = bits.into_bytes();
    let mut reader = BitReader::new(&data, ByteOffset::new(0));
    let input = FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: crate::types::EmbeddedLayerId::BASE,
        obu_tlayer_id: crate::types::TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: None,
        mfh_record: None,
        reference_state: None,
    };
    let core = parse_frame_header_core(&mut reader, &input).unwrap();
    assert_eq!(core.status, FrameHeaderParseStatus::ActivationFieldsOnly);
    assert_eq!(
        core.referenced_sequence_header_id,
        SequenceHeaderId::try_new(1)
    );
    assert_eq!(core.frame_type, None);
}

#[test]
fn frame_header_core_eof_at_cur_mfh_id() {
    let mut reader = BitReader::new(&[], ByteOffset::new(0));
    let input = FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: crate::types::EmbeddedLayerId::BASE,
        obu_tlayer_id: crate::types::TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: None,
        mfh_record: None,
        reference_state: None,
    };
    assert!(matches!(
        parse_frame_header_core(&mut reader, &input),
        Err(Error::UnexpectedEof { .. })
    ));
}

#[test]
fn frame_header_core_inter_mfh_default_frame_size_uses_mfh_dims() {
    let seq = minimal_inter_seq_64();
    let mfh_size = Some(crate::hls::MfhFrameSize {
        width_bits: 6,
        height_bits: 6,
        width_minus_1: 48 - 1,
        height_minus_1: 32 - 1,
    });
    let record = mfh_record(mfh_size, None);
    let view = record;
    let mut bits = Bits::default();
    crate::test_bits::tbits! { bits; uvlc(1), raw("110"), f(1, 4), raw("00"), f(0, 8) }
    crate::test_bits::tbits! { bits; raw("000010"), f(90, 8), raw("00000000111"), f(2, 2) }
    bits.bit(0);
    let data = bits.into_bytes();
    let rs = one_valid_ref_64();
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::RegularTileGroup,
        false,
        &seq,
        Some(&view),
        Some(&rs),
    )
    .unwrap();
    assert_eq!(core.status, FrameHeaderParseStatus::InterHeaderComplete);
    assert_eq!(core.frame_size, Some(FrameSize::new(48, 32)));
}

#[test]
fn closed_loop_key_display_order_hint_is_not_extended_past_the_lsb_window() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 7;
    let mut reference_state = ReferenceHeaderState::empty(1);
    reference_state.slots[0] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 68));
    assert_eq!(
        get_disp_order_hint(
            ObuType::ClosedLoopKey,
            Some(FrameType::Key),
            None,
            0,
            &seq,
            Some(&reference_state),
            FrameLayerIds::BASE,
        ),
        Some(0)
    );
    assert_eq!(
        get_disp_order_hint(
            ObuType::RegularTileGroup,
            Some(FrameType::Inter),
            None,
            0,
            &seq,
            Some(&reference_state),
            FrameLayerIds::BASE,
        ),
        Some(128)
    );
}

#[test]
fn display_order_hint_filters_reference_slots_by_tlayer_dependency_map() {
    use crate::headers::sequence::TLayerDependencyMap;
    use crate::types::{EmbeddedLayerId, TemporalLayerId};
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 7;
    seq.general.tlayer_dependency_map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(2),
        EmbeddedLayerId::from_bits(0),
    );
    let mut reference_state = ReferenceHeaderState::empty(2);
    for (slot, (hint, tlayer)) in [(10, 0), (118, 2)].into_iter().enumerate() {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.tlayer_id = tlayer;
        reference_state.slots[slot] = RefSlotState::Valid(f);
    }
    assert_eq!(
        get_disp_order_hint(
            ObuType::RegularTileGroup,
            Some(FrameType::Inter),
            None,
            8,
            &seq,
            Some(&reference_state),
            FrameLayerIds::BASE,
        ),
        Some(8)
    );
    assert_eq!(
        get_disp_order_hint(
            ObuType::RegularTileGroup,
            Some(FrameType::Inter),
            None,
            8,
            &seq,
            Some(&reference_state),
            FrameLayerIds {
                mlayer: EmbeddedLayerId::BASE,
                tlayer: TemporalLayerId::from_bits(2),
            },
        ),
        Some(136)
    );
}

#[test]
fn display_order_hint_filters_reference_slots_by_mlayer_dependency_map() {
    use crate::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
    use crate::types::{EmbeddedLayerId, TemporalLayerId};
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 7;
    seq.general.mlayer_dependency_map =
        MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(2));
    seq.general.tlayer_dependency_map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(1),
        EmbeddedLayerId::from_bits(2),
    );
    let mut reference_state = ReferenceHeaderState::empty(2);
    for (slot, (hint, mlayer)) in [(10, 0), (118, 2)].into_iter().enumerate() {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.mlayer_id = mlayer;
        reference_state.slots[slot] = RefSlotState::Valid(f);
    }
    assert_eq!(
        get_disp_order_hint(
            ObuType::RegularTileGroup,
            Some(FrameType::Inter),
            None,
            8,
            &seq,
            Some(&reference_state),
            FrameLayerIds {
                mlayer: EmbeddedLayerId::from_bits(1),
                tlayer: TemporalLayerId::BASE,
            },
        ),
        Some(8)
    );
    assert_eq!(
        get_disp_order_hint(
            ObuType::RegularTileGroup,
            Some(FrameType::Inter),
            None,
            8,
            &seq,
            Some(&reference_state),
            FrameLayerIds {
                mlayer: EmbeddedLayerId::from_bits(2),
                tlayer: TemporalLayerId::BASE,
            },
        ),
        Some(136)
    );
}
