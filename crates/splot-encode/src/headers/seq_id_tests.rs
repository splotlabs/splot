// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Positive, negative and EOF tests for `seq_header_id` across sequence,
//! frame (CLK, inter, switch, intra-only, open-loop key, SEF, TIP output)
//! and multi-frame header builders (§ 5.4.1, § 5.7, § 5.18.2).

use super::*;
use crate::headers::tests::TestRefSlots;
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header, encode_key_frame_temporal_unit,
};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::headers::sequence::{BitDepthIdc, MAX_SEQ_NUM, parse_sequence_header};

fn stream_params(seq_header_id: u8) -> EncoderStreamParams {
    EncoderStreamParams {
        width: 64,
        height: 64,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            ref_frame_mvs: true,
            tip: true,
            tip_output: true,
            explicit_ref_frame_map: true,
            seq_header_id,
            ..EncoderToolFlags::default()
        },
    }
}

fn two_frame_refs() -> TestRefSlots {
    let mut s = TestRefSlots::empty(60);
    s.shown = [true, true, false, false, false, false, false, false];
    s.set(0, 0, 64, 64, 1);
    s.set(1, 2, 64, 64, 2);
    s
}

#[test]
fn seq_header_id_round_trips_across_all_frame_and_mfh_builders() {
    let slot_state = two_frame_refs();
    let refs = slot_state.view();

    for id in [0u8, 1, 7, (MAX_SEQ_NUM - 1) as u8] {
        let seq = build_encoder_sequence_header(&stream_params(id)).unwrap();
        assert_eq!(seq.general.seq_header_id.get(), id);
        let view = seq.clone();
        assert_eq!(view.general.seq_header_id.get(), id);

        let clk = build_key_frame_header(
            &view,
            80,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams::default(),
            &FrameTiles::default(),
        )
        .unwrap();
        assert_eq!(clk.cur_mfh_id.get(), 0);
        assert_eq!(clk.seq_header_id_in_frame_header, Some(u32::from(id)));

        let unit = encode_key_frame_temporal_unit(
            &seq,
            &clk,
            true,
            (&[&[0x80; 2]], 1),
            (&[], &[]),
            ExtendedLayerId::BASE,
        )
        .unwrap();
        let parsed = parse_annex_b_obus_partial(&unit);
        assert!(parsed.error.is_none());
        let seq_obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let reparsed_seq =
            parse_sequence_header(&mut BitReader::new(seq_obu.payload, ByteOffset::new(0)))
                .unwrap();
        assert_eq!(reparsed_seq.general.seq_header_id.get(), id);
        let clk_obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::ClosedLoopKey)
            .unwrap();
        let mut clk_reader = BitReader::new(clk_obu.payload, ByteOffset::new(0));
        assert_eq!(clk_reader.read_bit().unwrap(), 1, "is_first_tile_group");
        let clk_prefix =
            parse_frame_header_prefix(&mut clk_reader, ObuType::ClosedLoopKey, Some(true)).unwrap();
        assert_eq!(
            clk_prefix.seq_header_id_in_frame_header,
            Some(u32::from(id))
        );

        let inter = build_inter_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 1,
                refresh_frame_flags: 1 << 2,
                show_frame: true,
                primary_slot: Some(0),
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        assert_eq!(
            inter.core.seq_header_id_in_frame_header,
            Some(u32::from(id))
        );

        let switch = build_inter_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 3,
                refresh_frame_flags: 1 << 2,
                show_frame: true,
                switch: Some(SwitchFrameParams::Switch),
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        assert_eq!(
            switch.core.seq_header_id_in_frame_header,
            Some(u32::from(id))
        );

        let intra_only = build_intra_only_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 3,
                refresh_frame_flags: 1 << 2,
                show_frame: true,
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        assert_eq!(
            intra_only.core.seq_header_id_in_frame_header,
            Some(u32::from(id))
        );

        let olk = build_open_loop_key_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 4,
                refresh_frame_flags: 1 << 2,
                show_frame: false,
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        assert_eq!(olk.core.seq_header_id_in_frame_header, Some(u32::from(id)));

        let tip = build_tip_output_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 1,
                refresh_frame_flags: 0,
                show_frame: true,
                tip_weight: Some(0),
                ..InterFrameParams::default()
            },
            &[0, 1],
        )
        .unwrap();
        assert_eq!(tip.core.seq_header_id_in_frame_header, Some(u32::from(id)));

        for leading in [false, true] {
            let sef_obu = encode_show_existing_frame_obu(
                &view,
                0,
                None,
                None,
                (false, leading, TemporalLayerId::BASE),
            )
            .unwrap();
            let env = &parse_annex_b_obus_partial(&sef_obu).obus[0];
            let prefix = parse_frame_header_prefix(
                &mut BitReader::new(env.payload, ByteOffset::new(0)),
                env.header.obu_type,
                Some(true),
            )
            .unwrap();
            assert_eq!(prefix.seq_header_id_in_frame_header, Some(u32::from(id)));
        }

        let mfh_obu = encode_multi_frame_header_obu(ExtendedLayerId::BASE, id).unwrap();
        let mfh_env = &parse_annex_b_obus_partial(&mfh_obu).obus[0];
        let mfh = splot_core::hls::parse_multi_frame_header(&mut BitReader::new(
            mfh_env.payload,
            ByteOffset::new(0),
        ))
        .unwrap();
        assert_eq!((mfh.mfh_id(), mfh.mfh_seq_header_id), (1, u32::from(id)));

        let mfh_tx = KeyFrameTxParams {
            multi_frame_header: true,
            ..KeyFrameTxParams::default()
        };
        let clk_mfh = build_key_frame_header(
            &view,
            80,
            0,
            &FrameFilterParams::default(),
            mfh_tx,
            &FrameTiles::default(),
        )
        .unwrap();
        assert_eq!(clk_mfh.cur_mfh_id.get(), 1);
        assert_eq!(clk_mfh.seq_header_id_in_frame_header, None);

        let sef_mfh = encode_show_existing_frame_obu(
            &view,
            0,
            None,
            None,
            (true, false, TemporalLayerId::BASE),
        )
        .unwrap();
        let sef_env = &parse_annex_b_obus_partial(&sef_mfh).obus[0];
        let sef_prefix = parse_frame_header_prefix(
            &mut BitReader::new(sef_env.payload, ByteOffset::new(0)),
            ObuType::RegularSef,
            Some(true),
        )
        .unwrap();
        assert_eq!(sef_prefix.cur_mfh_id.get(), 1);
        assert_eq!(sef_prefix.seq_header_id_in_frame_header, None);
    }
}

#[test]
fn seq_header_id_negative_and_eof_cases_fail() {
    for bad in [MAX_SEQ_NUM as u8, 31, u8::MAX] {
        assert!(
            matches!(
                build_encoder_sequence_header(&stream_params(bad)),
                Err(EncoderHeaderError::Write(
                    WriteError::NonCanonicalSequenceValue {
                        what: "seq_header_id"
                    }
                ))
            ),
            "seq_header_id {bad} must fail"
        );
        assert!(
            matches!(
                encode_multi_frame_header_obu(ExtendedLayerId::BASE, bad),
                Err(EncoderHeaderError::Write(
                    WriteError::NonCanonicalMultiFrameHeader {
                        what: "mfh_seq_header_id"
                    }
                ))
            ),
            "mfh_seq_header_id {bad} must fail"
        );
    }

    let seq = build_encoder_sequence_header(&stream_params(15)).unwrap();
    let view = seq.clone();
    let clk = build_key_frame_header(
        &view,
        80,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let unit = encode_key_frame_temporal_unit(
        &seq,
        &clk,
        true,
        (&[&[0x80; 2]], 1),
        (&[], &[]),
        ExtendedLayerId::BASE,
    )
    .unwrap();
    let parsed = parse_annex_b_obus_partial(&unit);
    let seq_payload = parsed
        .obus
        .iter()
        .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
        .unwrap()
        .payload;
    assert!(
        parse_sequence_header(&mut BitReader::new(&seq_payload[..1], ByteOffset::new(0))).is_err()
    );
    let clk_payload = parsed
        .obus
        .iter()
        .find(|obu| obu.header.obu_type == ObuType::ClosedLoopKey)
        .unwrap()
        .payload;
    assert!(
        parse_frame_header_prefix(
            &mut BitReader::new(&clk_payload[..0], ByteOffset::new(0)),
            ObuType::ClosedLoopKey,
            Some(true),
        )
        .is_err()
    );

    let mfh = encode_multi_frame_header_obu(ExtendedLayerId::BASE, 15).unwrap();
    let mfh_payload = parse_annex_b_obus_partial(&mfh).obus[0].payload;
    assert!(
        splot_core::hls::parse_multi_frame_header(&mut BitReader::new(
            &mfh_payload[..mfh_payload.len() - 1],
            ByteOffset::new(0),
        ))
        .is_err()
    );
}
