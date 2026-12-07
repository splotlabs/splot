// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Round-trip, negative, and EOF tests for BRU sequence, inter frame header,
//! and tile-group OBU writers (§ 5.4.6, § 5.18.2, § 5.19).

use super::*;
use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameFilmGrain, build_encoder_sequence_header,
};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::headers::frame::{FrameHeaderParseInput, InterStop, parse_frame_header_core};
use splot_core::headers::sequence::BitDepthIdc;
use splot_core::headers::tile_group::{TileGroupLayout, parse_tile_group_structure_with_bru};
use splot_core::obu::parse_trailing_bits;
use splot_core::types::ObuType;

struct RefSlots {
    valid: [bool; 8],
    order_hint: [u32; 8],
    width: [u32; 8],
    height: [u32; 8],
    base_q_idx: [u32; 8],
    chroma_ac_deltas: [[i32; 2]; 8],
    is_inter: [bool; 8],
    shown: [bool; 8],
    hidden: [bool; 8],
    counter: [u32; 8],
}

impl RefSlots {
    fn with_count(width: u32, height: u32, count: usize) -> Self {
        let mut s = Self {
            valid: [false; 8],
            order_hint: [0; 8],
            width: [width; 8],
            height: [height; 8],
            base_q_idx: [90; 8],
            chroma_ac_deltas: [[0, 0]; 8],
            is_inter: [false; 8],
            shown: [true; 8],
            hidden: [false; 8],
            counter: [0; 8],
        };
        for i in 0..count {
            s.valid[i] = true;
            s.order_hint[i] = i as u32;
            s.base_q_idx[i] = 90;
            s.is_inter[i] = i > 0;
            s.counter[i] = (i + 1) as u32;
        }
        s
    }

    fn view(&self) -> ReferenceHeaderState {
        let mut state = ReferenceHeaderState::empty(8);
        for i in 0..8 {
            state.counters[i] = self.counter[i];
            if self.valid[i] {
                let mut facts = splot_core::headers::frame::RefSlotFacts::minimal(
                    self.width[i],
                    self.height[i],
                    self.order_hint[i],
                );
                facts.base_q_idx = self.base_q_idx[i];
                facts.delta_q_u_ac = self.chroma_ac_deltas[i][0];
                facts.delta_q_v_ac = self.chroma_ac_deltas[i][1];
                facts.implicit_output_frame = self.hidden[i];
                facts.immediate_output_frame = self.shown[i];
                facts.frame_type = if self.is_inter[i] {
                    FrameType::Inter
                } else {
                    FrameType::Key
                };
                state.slots[i] = splot_core::headers::frame::RefSlotState::Valid(facts);
            }
        }
        state
    }
}

fn parse_input<'a>(
    seq: &'a SequenceHeader,
    refs: &'a ReferenceHeaderState,
) -> FrameHeaderParseInput<'a> {
    FrameHeaderParseInput {
        obu_type: ObuType::RegularTileGroup,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: Some(seq),
        mfh_record: None,
        reference_state: Some(refs),
    }
}

fn bru_sequence(width: u32, height: u32, bru: bool, film_grain: bool) -> SequenceHeader {
    build_encoder_sequence_header(&EncoderStreamParams {
        width,
        height,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            bru,
            ref_frame_mvs: true,
            film_grain,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap()
}

#[test]
fn sequence_header_enable_bru_round_trips() {
    let off = bru_sequence(128, 128, false, false);
    assert!(!off.inter.as_ref().unwrap().enable_bru);
    let on = bru_sequence(128, 128, true, false);
    assert!(on.inter.as_ref().unwrap().enable_bru);
}

#[test]
fn inter_header_bru_active_and_off_round_trip_across_ref_counts() {
    let seq = bru_sequence(256, 128, true, false);
    let view = seq.clone();

    for (ref_count, bru_ref) in [(1usize, 0u32), (2, 0), (2, 1), (3, 2)] {
        let slots = RefSlots::with_count(256, 128, ref_count);
        let bru_slot = ref_count - 1 - bru_ref as usize;
        let base_params = InterFrameParams {
            base_q_idx: 90,
            order_hint: ref_count as u32 + 1,
            refresh_frame_flags: 1 << bru_slot,
            show_frame: true,
            primary_slot: Some(0),
            use_ref_frame_mvs: true,
            tiles: FrameTiles {
                cols_log2: 1,
                rows_log2: 1,
                ..FrameTiles::default()
            },
            ..InterFrameParams::default()
        };

        let off = build_inter_frame_header(&view, &slots.view(), &base_params).unwrap();
        let off_inter = off.core.inter.as_ref().unwrap();
        assert_eq!(off_inter.use_bru, Some(false));
        assert_eq!(off_inter.bru_ref, None);
        assert_eq!(off_inter.bru_inactive, Some(false));

        let active = build_inter_frame_header(
            &view,
            &slots.view(),
            &InterFrameParams {
                bru: Some(BruFrameParams {
                    bru_ref,
                    inactive: false,
                }),
                ..base_params
            },
        )
        .unwrap();
        let inter = active.core.inter.as_ref().unwrap();
        assert_eq!(inter.use_bru, Some(true));
        assert_eq!(inter.bru_ref, Some(bru_ref));
        assert_eq!(inter.bru_inactive, Some(false));
        assert_eq!(inter.use_ref_frame_mvs, Some(true));

        let expected_extra = u64::from(ceil_log2(ref_count as u32)) + 1;
        assert_eq!(
            active.bits.num_frame_header_bits(),
            off.bits.num_frame_header_bits() + expected_extra
        );

        let tile_data = [&[0xaa][..], &[0xbb][..], &[0xcc][..], &[0xdd][..]];
        let actives = [true, false, true, false];
        let obu = encode_inter_frame_obu_with_bru(&active, &tile_data, 1, Some(&actives)).unwrap();
        let parsed_obu = &parse_annex_b_obus_partial(&obu).obus[0];
        let mut r = BitReader::new(parsed_obu.payload, ByteOffset::new(0));
        assert_eq!(r.read_bit().unwrap(), 1, "is_first_tile_group");
        let refs = slots.view();
        let input = parse_input(&seq, &refs);
        let re_core = parse_frame_header_core(&mut r, &input).unwrap();
        assert_eq!(re_core.inter.as_ref().unwrap().use_bru, Some(true));
        assert_eq!(re_core.inter.as_ref().unwrap().bru_ref, Some(bru_ref));
        assert_eq!(re_core.inter.as_ref().unwrap().bru_inactive, Some(false));

        let layout = TileGroupLayout::from(re_core.tile_info.as_ref().unwrap());
        let mut parsed_actives = Vec::new();
        let structure = parse_tile_group_structure_with_bru(
            &mut r,
            layout,
            parsed_obu.payload.len() as u64,
            Some(&mut parsed_actives),
        )
        .unwrap();
        assert_eq!(structure.tg_start, 0);
        assert_eq!(structure.tg_end, 3);
        assert_eq!(parsed_actives, actives);

        let cut = (active.bits.num_frame_header_bits().div_ceil(8) as usize).saturating_sub(1);
        let mut cut_reader = BitReader::new(&parsed_obu.payload[..cut.max(1)], ByteOffset::new(0));
        assert_eq!(cut_reader.read_bit().unwrap(), 1, "is_first_tile_group");
        let cut_res = parse_frame_header_core(&mut cut_reader, &input);
        assert!(
            cut_res.is_err()
                || cut_res.unwrap().status != FrameHeaderParseStatus::InterHeaderComplete
        );
    }
}

#[test]
fn inter_header_bru_inactive_emits_early_return_and_trailing_bits_obu() {
    for film_grain in [false, true] {
        let seq = bru_sequence(128, 128, true, film_grain);
        let view = seq.clone();
        let slots = RefSlots::with_count(128, 128, 2);
        let params = InterFrameParams {
            base_q_idx: 90,
            order_hint: 3,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            primary_slot: Some(0),
            use_ref_frame_mvs: false,
            tx: KeyFrameTxParams {
                film_grain: film_grain.then_some(FrameFilmGrain { fgm_id: 0, seed: 7 }),
                ..KeyFrameTxParams::default()
            },
            bru: Some(BruFrameParams {
                bru_ref: 0,
                inactive: true,
            }),
            ..InterFrameParams::default()
        };
        let header = build_inter_frame_header(&view, &slots.view(), &params).unwrap();
        let inter = header.core.inter.as_ref().unwrap();
        assert_eq!(inter.use_bru, Some(true));
        assert_eq!(inter.bru_ref, Some(0));
        assert_eq!(inter.bru_inactive, Some(true));
        assert_eq!(inter.use_ref_frame_mvs, Some(false));
        assert_eq!(inter.stop, Some(InterStop::BruInactiveOrBridgeReturn));
        assert!(header.core.tile_info.is_none());

        let obu = encode_inter_frame_obu_with_bru(&header, &[], 1, None).unwrap();
        let parsed_obu = &parse_annex_b_obus_partial(&obu).obus[0];
        let mut r = BitReader::new(parsed_obu.payload, ByteOffset::new(0));
        assert_eq!(r.read_bit().unwrap(), 1, "is_first_tile_group");
        let refs = slots.view();
        let input = parse_input(&seq, &refs);
        let re_core = parse_frame_header_core(&mut r, &input).unwrap();
        assert_eq!(re_core.status, FrameHeaderParseStatus::InterHeaderComplete);
        assert_eq!(re_core.inter.as_ref().unwrap().bru_inactive, Some(true));
        let remaining = parsed_obu.payload.len() as u64 * 8 - r.consumed_bits();
        assert!((1..=8).contains(&remaining));
        parse_trailing_bits(&mut r, remaining).unwrap();
        assert_eq!(r.consumed_bits(), parsed_obu.payload.len() as u64 * 8);
    }
}

#[test]
fn inter_header_bru_rejects_invalid_combinations() {
    let seq_no_bru = bru_sequence(128, 128, false, false);
    let view_no_bru = seq_no_bru.clone();
    let seq_bru = bru_sequence(128, 128, true, false);
    let view_bru = seq_bru.clone();
    let slots = RefSlots::with_count(128, 128, 2);

    let base = InterFrameParams {
        base_q_idx: 90,
        order_hint: 3,
        refresh_frame_flags: 1 << 1,
        show_frame: true,
        bru: Some(BruFrameParams {
            bru_ref: 0,
            inactive: false,
        }),
        ..InterFrameParams::default()
    };

    assert!(build_inter_frame_header(&view_no_bru, &slots.view(), &base).is_err());
    assert!(
        build_inter_frame_header(
            &view_bru,
            &slots.view(),
            &InterFrameParams {
                bru: Some(BruFrameParams {
                    bru_ref: 2,
                    inactive: false,
                }),
                ..base
            }
        )
        .is_err()
    );
    assert!(
        build_inter_frame_header(
            &view_bru,
            &slots.view(),
            &InterFrameParams {
                show_frame: false,
                ..base
            }
        )
        .is_err()
    );
    assert!(
        build_inter_frame_header(
            &view_bru,
            &slots.view(),
            &InterFrameParams {
                use_ref_frame_mvs: true,
                bru: Some(BruFrameParams {
                    bru_ref: 0,
                    inactive: true,
                }),
                ..base
            }
        )
        .is_err()
    );
    assert!(
        build_inter_frame_header(
            &view_bru,
            &slots.view(),
            &InterFrameParams {
                switch: Some(SwitchFrameParams::Switch),
                ..base
            }
        )
        .is_err()
    );
    assert!(
        build_inter_frame_header(
            &view_bru,
            &slots.view(),
            &InterFrameParams {
                refresh_frame_flags: 1,
                ..base
            }
        )
        .is_err()
    );

    let active_hdr = build_inter_frame_header(&view_bru, &slots.view(), &base).unwrap();
    assert!(encode_inter_frame_obu(&active_hdr, &[&[0xaa]], 1).is_err());
    assert!(encode_inter_frame_obu_with_bru(&active_hdr, &[&[0xaa]], 1, Some(&[false])).is_err());
    assert!(
        encode_inter_frame_obu_with_bru(&active_hdr, &[&[0xaa]], 1, Some(&[true, true])).is_err()
    );

    let inactive_hdr = build_inter_frame_header(
        &view_bru,
        &slots.view(),
        &InterFrameParams {
            bru: Some(BruFrameParams {
                bru_ref: 0,
                inactive: true,
            }),
            ..base
        },
    )
    .unwrap();
    assert!(encode_inter_frame_obu_with_bru(&inactive_hdr, &[&[0xaa]], 1, None).is_err());

    let non_bru_hdr = build_inter_frame_header(
        &view_bru,
        &slots.view(),
        &InterFrameParams { bru: None, ..base },
    )
    .unwrap();
    assert!(encode_inter_frame_obu_with_bru(&non_bru_hdr, &[&[0xaa]], 1, Some(&[true])).is_err());
}
