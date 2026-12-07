// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Positive, negative, and EOF tests for `OBU_BRIDGE_FRAME` header building
//! and OBU serialization (§ 5.18.2, § 5.18.4.2, § 5.18.7.3, § 6.17.2).

use super::{BridgeFrameParams, build_bridge_frame_header, encode_bridge_frame_obu};
use crate::headers::inter_stream::{InterFrameParams, ObuLayerScope, build_inter_frame_header};
use crate::headers::stream::{
    EncoderHeaderError, EncoderStreamParams, EncoderToolFlags, FrameFilmGrain,
    build_encoder_sequence_header,
};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameHeaderParseStatus, FrameSize, FrameType, QuantizationParams,
    RefSlotFacts, RefSlotState, ReferenceHeaderState, parse_frame_header_core,
};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};

struct RefSlots {
    valid: Vec<bool>,
    hints: Vec<u32>,
    lsbs: Vec<u32>,
    widths: Vec<u32>,
    heights: Vec<u32>,
    base_q: Vec<u32>,
    deltas: Vec<[i32; 2]>,
    shown: Vec<bool>,
    hidden: Vec<bool>,
    counters: Vec<u32>,
    is_inter: Vec<bool>,
}

impl RefSlots {
    fn new(num_refs: usize) -> Self {
        Self {
            valid: vec![false; num_refs],
            hints: vec![0; num_refs],
            lsbs: vec![0; num_refs],
            widths: vec![0; num_refs],
            heights: vec![0; num_refs],
            base_q: vec![0; num_refs],
            deltas: vec![[0, 0]; num_refs],
            shown: vec![false; num_refs],
            hidden: vec![false; num_refs],
            counters: vec![0; num_refs],
            is_inter: vec![false; num_refs],
        }
    }

    fn set(
        &mut self,
        slot: usize,
        size: (u32, u32),
        order_hint: u32,
        base_q: u32,
        deltas: [i32; 2],
    ) {
        self.valid[slot] = true;
        self.widths[slot] = size.0;
        self.heights[slot] = size.1;
        self.hints[slot] = order_hint;
        self.lsbs[slot] = order_hint & 0xFF;
        self.base_q[slot] = base_q;
        self.deltas[slot] = deltas;
        self.shown[slot] = true;
        self.counters[slot] = slot as u32;
    }

    fn view(&self) -> ReferenceHeaderState {
        let mut state = ReferenceHeaderState::empty(self.valid.len());
        for i in 0..self.valid.len() {
            state.counters[i] = self.counters[i];
            if self.valid[i] {
                let mut facts =
                    RefSlotFacts::minimal(self.widths[i], self.heights[i], self.hints[i]);
                facts.order_hint_lsb = self.lsbs[i];
                facts.base_q_idx = self.base_q[i];
                facts.delta_q_u_ac = self.deltas[i][0];
                facts.delta_q_v_ac = self.deltas[i][1];
                facts.implicit_output_frame = self.hidden[i];
                facts.immediate_output_frame = self.shown[i];
                facts.frame_type = if self.is_inter[i] {
                    FrameType::Inter
                } else {
                    FrameType::Key
                };
                state.slots[i] = RefSlotState::Valid(facts);
            }
        }
        state
    }
}

fn test_seq(
    width: u32,
    height: u32,
    num_ref_frames: u8,
    short_refresh: bool,
    seq_header_id: u8,
) -> (
    splot_core::headers::sequence::SequenceHeader,
    splot_core::headers::sequence::SequenceHeader,
) {
    test_seq_with_tlayer(
        width,
        height,
        num_ref_frames,
        short_refresh,
        seq_header_id,
        0,
    )
}

fn test_seq_with_tlayer(
    width: u32,
    height: u32,
    num_ref_frames: u8,
    short_refresh: bool,
    seq_header_id: u8,
    max_tlayer_id: u8,
) -> (
    splot_core::headers::sequence::SequenceHeader,
    splot_core::headers::sequence::SequenceHeader,
) {
    let params = EncoderStreamParams {
        width,
        height,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            num_ref_frames: Some(num_ref_frames),
            short_refresh,
            seq_header_id,
            max_tlayer_id: TemporalLayerId::from_bits(max_tlayer_id),
            ..EncoderToolFlags::default()
        },
    };
    let seq = build_encoder_sequence_header(&params).unwrap();
    let view = seq.clone();
    (seq, view)
}

#[test]
fn bridge_frame_in_place_and_overwrite_round_trip_with_exact_bits() {
    let (seq, view) = test_seq_with_tlayer(320, 200, 8, false, 3, 1);
    let mut slots = RefSlots::new(8);
    slots.set(2, (320, 200), 17, 96, [-2, 5]);
    let refs = slots.view();

    let in_place = BridgeFrameParams::in_place(2, FrameSize::new(160, 100));
    let header = build_bridge_frame_header(&view, &refs, &in_place).unwrap();
    assert!(header.core.is_bridge);
    assert_eq!(header.core.obu_type, ObuType::BridgeFrame);
    assert_eq!(header.core.seq_header_id_in_frame_header, Some(3));
    assert_eq!(header.core.bridge_frame_ref_idx, Some(2));
    assert_eq!(header.core.frame_type, Some(FrameType::Inter));
    assert_eq!(header.core.immediate_output_frame, Some(false));
    assert_eq!(header.core.implicit_output_frame, Some(false));
    assert_eq!(header.core.display_order_hint(), Some(17));
    assert_eq!(header.core.refresh_frame_flags, Some(1 << 2));
    assert_eq!(header.core.frame_size, Some(FrameSize::new(160, 100)));
    assert_eq!(
        header.core.quantization_params,
        Some(QuantizationParams::inferred_tip(96, -2, 5))
    );
    assert!(
        header
            .core
            .tile_info
            .as_ref()
            .unwrap()
            .tile_params
            .as_ref()
            .unwrap()
            .uniform_spacing
    );
    assert_eq!(
        header.core.bridge_film_grain.map(|fg| fg.apply_grain),
        Some(false)
    );
    let inter = header.core.inter.as_ref().unwrap();
    assert_eq!(inter.bridge_frame_overwrite_flag, Some(false));
    assert_eq!(inter.num_total_refs, Some(1));
    assert_eq!(inter.ref_frame_idx.as_slice(), &[2]);

    let obu_bytes = encode_bridge_frame_obu(&header).unwrap();
    let parsed = parse_annex_b_obus_partial(&obu_bytes);
    assert!(parsed.error.is_none());
    assert_eq!(parsed.obus.len(), 1);
    let obu = &parsed.obus[0];
    assert_eq!(obu.header.obu_type, ObuType::BridgeFrame);
    let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
    let reparsed = parse_frame_header_core(
        &mut reader,
        &FrameHeaderParseInput {
            obu_type: ObuType::BridgeFrame,
            obu_mlayer_id: EmbeddedLayerId::BASE,
            obu_tlayer_id: TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: Some(&seq),
            mfh_record: None,
            reference_state: Some(&refs),
        },
    )
    .unwrap();
    assert_eq!(reparsed.status, FrameHeaderParseStatus::InterHeaderComplete);
    assert_eq!(reparsed.consumed_bits, header.bits.num_frame_header_bits());
    assert_eq!(reparsed.frame_size, Some(FrameSize::new(160, 100)));
    let trailing_bits = (obu.payload.len() as u64) * 8 - reparsed.consumed_bits;
    assert!((1..=8).contains(&trailing_bits));
    assert!(reader.read_flag().unwrap(), "trailing_one_bit must be 1");
    for _ in 1..trailing_bits {
        assert!(!reader.read_flag().unwrap(), "trailing_zero_bit must be 0");
    }

    let overwrite = BridgeFrameParams {
        ref_idx: 2,
        overwrite_refresh_flags: Some(0b0101_0001),
        frame_size: FrameSize::new(240, 150),
        film_grain: None,
        layers: ObuLayerScope {
            xlayer: ExtendedLayerId::from_bits(4),
            mlayer: EmbeddedLayerId::BASE,
            tlayer: TemporalLayerId::from_bits(1),
        },
    };
    let ow_header = build_bridge_frame_header(&view, &refs, &overwrite).unwrap();
    assert_eq!(ow_header.core.refresh_frame_flags, Some(0b0101_0001));
    assert_eq!(
        ow_header
            .core
            .inter
            .as_ref()
            .unwrap()
            .bridge_frame_overwrite_flag,
        Some(true)
    );
    assert_eq!(ow_header.core.frame_size, Some(FrameSize::new(240, 150)));
    let ow_obu = encode_bridge_frame_obu(&ow_header).unwrap();
    let ow_parsed = parse_annex_b_obus_partial(&ow_obu);
    assert!(ow_parsed.error.is_none());
    assert_eq!(ow_parsed.obus[0].header.extended_layer_id.get(), 4);
    assert_eq!(ow_parsed.obus[0].header.temporal_layer_id.get(), 1);
}

#[test]
fn bridge_frame_supports_non_default_num_ref_frames_and_short_refresh() {
    for num_refs in [1u8, 4, 12] {
        let (_, view) = test_seq(352, 288, num_refs, false, 0);
        let mut slots = RefSlots::new(usize::from(num_refs));
        let ref_idx = u32::from(num_refs - 1);
        slots.set(ref_idx as usize, (352, 288), 9, 80, [0, 0]);
        let refs = slots.view();

        let in_place = BridgeFrameParams::in_place(ref_idx, FrameSize::new(176, 144));
        let header = build_bridge_frame_header(&view, &refs, &in_place).unwrap();
        assert_eq!(header.core.bridge_frame_ref_idx, Some(ref_idx));
        assert_eq!(header.core.refresh_frame_flags, Some(1u32 << ref_idx));
        assert_eq!(header.core.frame_size, Some(FrameSize::new(176, 144)));

        let overwrite = BridgeFrameParams {
            ref_idx,
            overwrite_refresh_flags: Some(1u32 << 0),
            frame_size: FrameSize::new(220, 180),
            film_grain: None,
            layers: ObuLayerScope::default(),
        };
        let ow_header = build_bridge_frame_header(&view, &refs, &overwrite).unwrap();
        assert_eq!(ow_header.core.refresh_frame_flags, Some(1));
    }

    let (_, short_view) = test_seq(320, 200, 6, true, 0);
    let mut slots = RefSlots::new(6);
    slots.set(4, (320, 200), 12, 100, [0, 0]);
    let refs = slots.view();
    let single_slot = BridgeFrameParams {
        ref_idx: 4,
        overwrite_refresh_flags: Some(1 << 1),
        frame_size: FrameSize::new(160, 100),
        film_grain: None,
        layers: ObuLayerScope::default(),
    };
    let ok = build_bridge_frame_header(&short_view, &refs, &single_slot).unwrap();
    assert_eq!(ok.core.refresh_frame_flags, Some(1 << 1));

    let multi_slot = BridgeFrameParams {
        overwrite_refresh_flags: Some((1 << 1) | (1 << 2)),
        ..single_slot
    };
    assert!(build_bridge_frame_header(&short_view, &refs, &multi_slot).is_err());
}

#[test]
fn bridge_frame_rejects_invalid_oversized_out_of_scale_and_truncated_inputs() {
    let (seq, view) = test_seq(320, 200, 8, false, 0);
    let mut slots = RefSlots::new(8);
    slots.set(0, (240, 160), 5, 90, [0, 0]);
    let refs = slots.view();

    assert!(
        build_bridge_frame_header(
            &view,
            &refs,
            &BridgeFrameParams::in_place(8, FrameSize::new(120, 80)),
        )
        .is_err()
    );
    assert!(
        build_bridge_frame_header(
            &view,
            &refs,
            &BridgeFrameParams::in_place(1, FrameSize::new(120, 80)),
        )
        .is_err()
    );

    for bad_size in [
        FrameSize::new(0, 80),
        FrameSize::new(120, 0),
        FrameSize::new(241, 160),
        FrameSize::new(240, 161),
        FrameSize::new(321, 200),
        FrameSize::new(119, 80),
        FrameSize::new(120, 79),
    ] {
        assert!(
            build_bridge_frame_header(&view, &refs, &BridgeFrameParams::in_place(0, bad_size),)
                .is_err(),
            "expected refusal for {bad_size:?}"
        );
    }

    for bad_flags in [0u32, 1 << 8] {
        let mut p = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
        p.overwrite_refresh_flags = Some(bad_flags);
        assert!(build_bridge_frame_header(&view, &refs, &p).is_err());
    }

    let mut with_grain = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
    with_grain.film_grain = Some(FrameFilmGrain { fgm_id: 0, seed: 1 });
    assert!(build_bridge_frame_header(&view, &refs, &with_grain).is_err());

    let mut bad_xlayer = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
    bad_xlayer.layers.xlayer = ExtendedLayerId::from_bits(31);
    assert!(build_bridge_frame_header(&view, &refs, &bad_xlayer).is_err());

    let mut bad_tlayer = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
    bad_tlayer.layers.tlayer = TemporalLayerId::from_bits(1);
    assert!(build_bridge_frame_header(&view, &refs, &bad_tlayer).is_err());

    let mut bad_mlayer = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
    bad_mlayer.layers.mlayer = EmbeddedLayerId::from_bits(1);
    assert!(build_bridge_frame_header(&view, &refs, &bad_mlayer).is_err());

    let (_, tl_view) = test_seq_with_tlayer(320, 200, 8, false, 0, 1);
    let mut tl_refs = slots.view();
    for slot in &mut tl_refs.slots[..8] {
        if let Some(f) = slot.facts_mut() {
            f.tlayer_id = 1;
        }
    }
    let tl0_on_tl1 = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
    assert!(build_bridge_frame_header(&tl_view, &tl_refs, &tl0_on_tl1).is_err());
    let mut tl1_on_tl1 = tl0_on_tl1;
    tl1_on_tl1.layers.tlayer = TemporalLayerId::from_bits(1);
    assert!(build_bridge_frame_header(&tl_view, &tl_refs, &tl1_on_tl1).is_ok());

    let sp_params = EncoderStreamParams {
        width: 320,
        height: 200,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            single_picture: true,
            ..EncoderToolFlags::default()
        },
    };
    let sp_seq = build_encoder_sequence_header(&sp_params).unwrap();
    let sp_view = sp_seq.clone();
    assert!(matches!(
        build_bridge_frame_header(
            &sp_view,
            &refs,
            &BridgeFrameParams::in_place(0, FrameSize::new(120, 80)),
        ),
        Err(EncoderHeaderError::SinglePictureView)
    ));

    let mut full_slots = RefSlots::new(8);
    full_slots.set(0, (320, 200), 0, 90, [0, 0]);
    let full_refs = full_slots.view();
    let inter = build_inter_frame_header(
        &view,
        &full_refs,
        &InterFrameParams {
            base_q_idx: 90,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert!(encode_bridge_frame_obu(&inter).is_err());

    let valid_hdr = build_bridge_frame_header(
        &view,
        &refs,
        &BridgeFrameParams::in_place(0, FrameSize::new(120, 80)),
    )
    .unwrap();
    let obu_bytes = encode_bridge_frame_obu(&valid_hdr).unwrap();
    let payload = parse_annex_b_obus_partial(&obu_bytes).obus[0].payload;
    for cut in 0..payload.len() {
        let mut reader = BitReader::new(&payload[..cut], ByteOffset::new(0));
        let res = parse_frame_header_core(
            &mut reader,
            &FrameHeaderParseInput {
                obu_type: ObuType::BridgeFrame,
                obu_mlayer_id: EmbeddedLayerId::BASE,
                obu_tlayer_id: TemporalLayerId::BASE,
                first_picture_in_tu: true,
                active_sequence: Some(&seq),
                mfh_record: None,
                reference_state: Some(&refs),
            },
        );
        let incomplete = match res {
            Err(_) => true,
            Ok(core) => core.status != FrameHeaderParseStatus::InterHeaderComplete,
        };
        assert!(
            incomplete,
            "truncated bridge payload ({cut} bytes) must not complete"
        );
    }
}
