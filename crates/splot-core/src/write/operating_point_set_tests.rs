// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::operating_point_set::{
        OpsAggregateInfo, OpsSeqProfileTierLevelInfo, parse_operating_point_set,
    };
    use crate::headers::sequence::ProfileIdc;
    use crate::span::ByteOffset;
    use crate::types::{ExtendedLayerId, GLOBAL_XLAYER_ID};

    fn round_trip(ops: &OperatingPointSet) {
        let mut w = BitWriter::new();
        write_operating_point_set(&mut w, ops, ops.xlayer_id).unwrap();
        let bytes = w.into_bytes();
        let reparsed = parse_operating_point_set(
            &mut BitReader::new(&bytes, ByteOffset::new(0)),
            ops.xlayer_id,
        )
        .unwrap();
        assert_eq!(&reparsed, ops);
    }

    fn reset_ops(xlayer_id: ExtendedLayerId, reset_flag: bool, ops_id: u8) -> OperatingPointSet {
        OperatingPointSet {
            xlayer_id,
            reset_flag,
            ops_id,
            ops_cnt: 0,
            priority: None,
            intent: None,
            intent_present: false,
            ptl_present: false,
            color_info_present: false,
            mlayer_info_idc: None,
            local_reserved_2bits: None,
            payloads: vec![],
        }
    }

    fn sync_sizes(ops: &mut OperatingPointSet) {
        let snap = ops.clone();
        for payload in &mut ops.payloads {
            let mut body = BitWriter::new();
            if snap.intent_present {
                body.write_bits_u8(payload.op_intent.unwrap(), OPS_INTENT_BITS)
                    .unwrap();
            }
            write_top_level_ptl(&mut body, &snap, snap.xlayer_id, payload).unwrap();
            if let Some(color) = &payload.color_info {
                write_ops_color_info(&mut body, color).unwrap();
            }
            body.write_flag(payload.decoder_model_info.is_some())
                .unwrap();
            if let Some(dm) = &payload.decoder_model_info {
                write_ops_decoder_model_info(&mut body, dm).unwrap();
            }
            body.write_flag(payload.initial_display_delay_minus_1.is_some())
                .unwrap();
            if let Some(delay) = payload.initial_display_delay_minus_1 {
                body.write_bits_u8(delay, OPS_INITIAL_DISPLAY_DELAY_BITS)
                    .unwrap();
            }
            write_xlayer_section(&mut body, &snap, snap.xlayer_id, payload).unwrap();
            body.align_to_byte();
            let sz = (body.bit_len() / 8) as u32;
            payload.declared_size_bytes = sz;
            payload.computed_size_bytes = sz;
        }
    }

    #[test]
    fn reset_local_and_global_ops_round_trip() {
        round_trip(&reset_ops(GLOBAL_XLAYER_ID, true, 3));
        round_trip(&reset_ops(ExtendedLayerId::from_bits(2), false, 1));

        let local_id = ExtendedLayerId::from_bits(1);
        let mut local_ops = OperatingPointSet {
            xlayer_id: local_id,
            reset_flag: false,
            ops_id: 2,
            ops_cnt: 1,
            priority: Some(1),
            intent: Some(4),
            intent_present: true,
            ptl_present: true,
            color_info_present: true,
            mlayer_info_idc: None,
            local_reserved_2bits: Some(0),
            payloads: vec![OperatingPointPayload {
                index: 0,
                declared_size_bytes: 0,
                computed_size_bytes: 0,
                op_intent: Some(5),
                aggregate_info: None,
                color_info: Some(OpsColorInfo {
                    color_description_idc: 0,
                    color_primaries: Some(1),
                    transfer_characteristics: Some(1),
                    matrix_coefficients: Some(1),
                    full_range_flag: true,
                }),
                decoder_model_info: Some(OpsDecoderModelInfo {
                    decoder_buffer_delay: 100,
                    encoder_buffer_delay: 50,
                    low_delay_mode_flag: false,
                }),
                initial_display_delay_minus_1: Some(2),
                xlayer_map: None,
                xlayer_entries: vec![OpsXlayerEntry {
                    xlayer_id: local_id,
                    ptl_info: Some(OpsSeqProfileTierLevelInfo {
                        target_xlayer_id: local_id,
                        seq_profile_idc: ProfileIdc::from_bits(0),
                        level_idx: 4,
                        tier_flag: false,
                        mlayer_count: 1,
                        reserved_2bits: 0,
                    }),
                    mlayer: OpsMlayerSource::Explicit(OpsMlayerInfo {
                        mlayer_map: 0b0000_0011,
                        tlayer_maps: vec![(0, 0b0001), (1, 0b0011)],
                    }),
                }],
            }],
        };
        sync_sizes(&mut local_ops);
        round_trip(&local_ops);

        let x0 = ExtendedLayerId::from_bits(0);
        let x1 = ExtendedLayerId::from_bits(1);
        let mut global_ops = OperatingPointSet {
            xlayer_id: GLOBAL_XLAYER_ID,
            reset_flag: false,
            ops_id: 0,
            ops_cnt: 1,
            priority: Some(0),
            intent: Some(0),
            intent_present: false,
            ptl_present: true,
            color_info_present: false,
            mlayer_info_idc: Some(2),
            local_reserved_2bits: None,
            payloads: vec![OperatingPointPayload {
                index: 0,
                declared_size_bytes: 0,
                computed_size_bytes: 0,
                op_intent: None,
                aggregate_info: Some(OpsAggregateInfo {
                    config_idc: 1,
                    aggregate_level_idx: 8,
                    max_tier_flag: false,
                    max_interop: 0,
                }),
                color_info: None,
                decoder_model_info: None,
                initial_display_delay_minus_1: None,
                xlayer_map: Some(0b11),
                xlayer_entries: vec![
                    OpsXlayerEntry {
                        xlayer_id: x0,
                        ptl_info: Some(OpsSeqProfileTierLevelInfo {
                            target_xlayer_id: x0,
                            seq_profile_idc: ProfileIdc::from_bits(0),
                            level_idx: 4,
                            tier_flag: false,
                            mlayer_count: 0,
                            reserved_2bits: 0,
                        }),
                        mlayer: OpsMlayerSource::Explicit(OpsMlayerInfo {
                            mlayer_map: 1,
                            tlayer_maps: vec![(0, 1)],
                        }),
                    },
                    OpsXlayerEntry {
                        xlayer_id: x1,
                        ptl_info: Some(OpsSeqProfileTierLevelInfo {
                            target_xlayer_id: x1,
                            seq_profile_idc: ProfileIdc::from_bits(0),
                            level_idx: 4,
                            tier_flag: false,
                            mlayer_count: 0,
                            reserved_2bits: 0,
                        }),
                        mlayer: OpsMlayerSource::Inherited {
                            embedded_ops_id: 2,
                            embedded_op_index: 1,
                        },
                    },
                ],
            }],
        };
        sync_sizes(&mut global_ops);
        round_trip(&global_ops);
    }

    #[test]
    fn non_canonical_ops_rejected_before_write() {
        let mut wrong_scope = reset_ops(GLOBAL_XLAYER_ID, true, 0);
        wrong_scope.priority = Some(1);
        let mut bad_reset = reset_ops(GLOBAL_XLAYER_ID, true, 0);
        bad_reset.intent_present = true;
        let mut bad_count = reset_ops(GLOBAL_XLAYER_ID, false, 0);
        bad_count.ops_cnt = 1;
        bad_count.priority = Some(0);
        bad_count.intent = Some(0);
        bad_count.mlayer_info_idc = Some(0);

        for (ops, scope) in [
            (
                reset_ops(GLOBAL_XLAYER_ID, true, 0),
                ExtendedLayerId::from_bits(0),
            ),
            (wrong_scope, GLOBAL_XLAYER_ID),
            (bad_reset, GLOBAL_XLAYER_ID),
            (bad_count, GLOBAL_XLAYER_ID),
        ] {
            let mut w = BitWriter::new();
            assert!(write_operating_point_set(&mut w, &ops, scope).is_err());
            assert_eq!(w.bit_len(), 0);
        }
    }
}
