// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header EOF, activation-prefix and display-order-hint tests.

use super::*;
use crate::headers::sequence::{MLayerDependencyMap, TLayerDependencyMap};
use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
use crate::types::{EmbeddedLayerId, TemporalLayerId};
#[test]
fn frame_header_core_inter_mv_precision_eof_boundaries_are_truncation() {
    for (oh_bits, use_qtr, exp_bits) in [(4, None, 32), (11, Some(0), 40)] {
        let mut seq = base_seq();
        let ic = seq.inter.as_mut().unwrap();
        (
            ic.order_hint_bits,
            ic.explicit_ref_frame_map,
            ic.enable_ref_frame_mvs,
        ) = (oh_bits, true, true);
        let data = bits_bytes(|b| {
            tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(0, u32::from(oh_bits)), raw("10"), f(0, 3), f(0, 8), bit(1), f(1, 3), f(0, 3), raw("00") }
            if let Some(q) = use_qtr {
                b.bit(q);
            }
        });
        assert_eq!(data.len() * 8, exp_bits);
        let (c, _) = parse_body(&data, ObuType::RegularTileGroup, true, &seq).unwrap();
        assert!(
            c.status == FrameHeaderParseStatus::StoppedInsideInterControl
                && c.status.is_truncated_in_modeled_region()
        );
        let i = c.inter.as_ref().unwrap();
        assert_eq!(
            (
                i.allow_screen_content_tools,
                i.allow_intrabc,
                i.force_integer_mv,
                i.mv_precision
            ),
            (Some(false), Some(false), None, None)
        );
    }
}
#[test]
fn frame_header_core_eof_activation_and_mfh_dims_cases() {
    for data in [
        bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), raw("001") }),
        bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), raw("001"), f(0, 4) }),
    ] {
        assert!(matches!(
            parse_body(&data, ObuType::ClosedLoopKey, true, &base_seq()),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    let no_seq = FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: None,
        mfh_record: None,
        reference_state: None,
    };
    let d = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(1) });
    let c = parse_frame_header_core(&mut reader_at_zero(&d), &no_seq).unwrap();
    assert_eq!(
        (c.status, c.referenced_sequence_header_id, c.frame_type),
        (
            FrameHeaderParseStatus::ActivationFieldsOnly,
            SequenceHeaderId::try_new(1),
            None
        )
    );
    assert!(matches!(
        parse_frame_header_core(&mut reader_at_zero(&[]), &no_seq),
        Err(Error::UnexpectedEof { .. })
    ));
    let view = mfh_record(
        Some(MfhFrameSize {
            width_bits: 6,
            height_bits: 6,
            width_minus_1: 47,
            height_minus_1: 31,
        }),
        false,
    );
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("110"), f(1, 4), raw("00"), f(0, 8), raw("000010"), f(90, 8), raw("00000000111"), f(2, 2), bit(0) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::RegularTileGroup,
        false,
        &minimal_inter_seq_64(),
        Some(&view),
        Some(&one_valid_ref_64()),
    )
    .unwrap();
    assert_eq!(
        (c.status, c.frame_size),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            Some(FrameSize::new(48, 32))
        )
    );
}
#[test]
fn display_order_hint_window_and_layer_filter_cases() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 7;
    let mut rs = ReferenceHeaderState::empty(1);
    rs.slots[0] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 68));
    for (obu, ft, exp) in [
        (ObuType::ClosedLoopKey, FrameType::Key, 0),
        (ObuType::RegularTileGroup, FrameType::Inter, 128),
    ] {
        assert_eq!(
            get_disp_order_hint(obu, Some(ft), None, 0, &seq, Some(&rs), FrameLayerIds::BASE),
            Some(exp)
        );
    }
    seq.general.tlayer_dependency_map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(2),
        EmbeddedLayerId::from_bits(0),
    );
    let mut rs_tl = ReferenceHeaderState::empty(2);
    for (slot, (hint, tl)) in [(10, 0), (118, 2)].into_iter().enumerate() {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.tlayer_id = tl;
        rs_tl.slots[slot] = RefSlotState::Valid(f);
    }
    for (tl, exp) in [(0, 8), (2, 136)] {
        let ids = FrameLayerIds {
            mlayer: EmbeddedLayerId::BASE,
            tlayer: TemporalLayerId::from_bits(tl),
        };
        assert_eq!(
            get_disp_order_hint(
                ObuType::RegularTileGroup,
                Some(FrameType::Inter),
                None,
                8,
                &seq,
                Some(&rs_tl),
                ids
            ),
            Some(exp)
        );
    }
    seq.general.mlayer_dependency_map =
        MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(2));
    seq.general.tlayer_dependency_map = TLayerDependencyMap::default_for(
        TemporalLayerId::from_bits(1),
        EmbeddedLayerId::from_bits(2),
    );
    let mut rs_ml = ReferenceHeaderState::empty(2);
    for (slot, (hint, ml)) in [(10, 0), (118, 2)].into_iter().enumerate() {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.mlayer_id = ml;
        rs_ml.slots[slot] = RefSlotState::Valid(f);
    }
    for (ml, exp) in [(1, 8), (2, 136)] {
        let ids = FrameLayerIds {
            mlayer: EmbeddedLayerId::from_bits(ml),
            tlayer: TemporalLayerId::BASE,
        };
        assert_eq!(
            get_disp_order_hint(
                ObuType::RegularTileGroup,
                Some(FrameType::Inter),
                None,
                8,
                &seq,
                Some(&rs_ml),
                ids
            ),
            Some(exp)
        );
    }
}
