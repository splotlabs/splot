// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Round-trip and negative tests for per-frame size overrides (§ 5.18.4.1, § 5.18.4.3).

use super::*;
use crate::headers::stream::{
    EncoderStreamParams, EncoderToolFlags, FrameTiles, build_encoder_sequence_header,
    build_hidden_key_frame_header, build_key_frame_header, encode_key_frame_temporal_unit,
};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::headers::frame::{FrameSize, FrameType};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_core::types::ExtendedLayerId;

fn seq_params(width: u32, height: u32, tools: EncoderToolFlags) -> EncoderStreamParams {
    EncoderStreamParams {
        width,
        height,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools,
    }
}

struct TestSlots {
    valid: [bool; 8],
    hints: [u32; 8],
    widths: [u32; 8],
    heights: [u32; 8],
    base_q: [u32; 8],
    shown: [bool; 8],
    hidden: [bool; 8],
    counters: [u32; 8],
}

impl TestSlots {
    fn new() -> Self {
        Self {
            valid: [false; 8],
            hints: [0; 8],
            widths: [0; 8],
            heights: [0; 8],
            base_q: [80; 8],
            shown: [true; 8],
            hidden: [false; 8],
            counters: [0; 8],
        }
    }

    fn set(&mut self, slot: usize, hint: u32, width: u32, height: u32, counter: u32) {
        self.valid[slot] = true;
        self.hints[slot] = hint;
        self.widths[slot] = width;
        self.heights[slot] = height;
        self.counters[slot] = counter;
    }

    fn view(&self) -> ReferenceHeaderState {
        let mut state = ReferenceHeaderState::empty(8);
        for i in 0..8 {
            state.counters[i] = self.counters[i];
            if self.valid[i] {
                let mut facts = splot_core::headers::frame::RefSlotFacts::minimal(
                    self.widths[i],
                    self.heights[i],
                    self.hints[i],
                );
                facts.base_q_idx = self.base_q[i];
                facts.implicit_output_frame = self.hidden[i];
                facts.immediate_output_frame = self.shown[i];
                facts.frame_type = if self.hidden[i] {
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

#[test]
fn key_and_intra_only_headers_round_trip_frame_size_override() {
    let seq = build_encoder_sequence_header(&seq_params(
        256,
        192,
        EncoderToolFlags {
            gdf: true,
            ..EncoderToolFlags::default()
        },
    ))
    .unwrap();
    let view = seq.clone();
    let small = FrameSize::new(160, 120);
    let tx = KeyFrameTxParams {
        frame_size: Some(small),
        ..KeyFrameTxParams::default()
    };
    let tiles = FrameTiles {
        cols_log2: 1,
        rows_log2: 1,
        ..FrameTiles::default()
    };
    let key =
        build_key_frame_header(&view, 80, 0, &FrameFilterParams::default(), tx, &tiles).unwrap();
    assert_eq!(key.frame_size_override_flag, Some(true));
    assert_eq!(key.frame_size, Some(small));
    let tile_count =
        key.tile_info.as_ref().unwrap().tile_cols * key.tile_info.as_ref().unwrap().tile_rows;
    let dummy_tiles: Vec<&[u8]> = vec![&[0x80]; tile_count as usize];
    let tu = encode_key_frame_temporal_unit(
        &seq,
        &key,
        true,
        (&dummy_tiles, 1),
        (&[], &[]),
        ExtendedLayerId::BASE,
    )
    .unwrap();
    let parsed = parse_annex_b_obus_partial(&tu);
    assert!(parsed.error.is_none());

    let hidden =
        build_hidden_key_frame_header(&view, 80, 0, &FrameFilterParams::default(), tx, &tiles)
            .unwrap();
    assert_eq!(hidden.frame_size_override_flag, Some(true));
    assert_eq!(hidden.frame_size, Some(small));

    let full = build_key_frame_header(
        &view,
        80,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            frame_size: Some(FrameSize::new(256, 192)),
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    assert_eq!(full.frame_size_override_flag, Some(false));
    assert_eq!(full.frame_size, Some(FrameSize::new(256, 192)));

    let mut slots = TestSlots::new();
    slots.set(0, 0, 256, 192, 0);
    let refs = slots.view();
    let intra_only = build_intra_only_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 1,
            refresh_frame_flags: 2,
            show_frame: true,
            tx,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert_eq!(intra_only.core.frame_type, Some(FrameType::IntraOnly));
    assert_eq!(intra_only.core.frame_size_override_flag, Some(true));
    assert_eq!(intra_only.core.frame_size, Some(small));

    let olk = build_open_loop_key_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 4,
            refresh_frame_flags: 4,
            show_frame: false,
            tx,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert_eq!(olk.core.frame_type, Some(FrameType::Key));
    assert_eq!(olk.core.frame_size_override_flag, Some(true));
    assert_eq!(olk.core.frame_size, Some(small));
}

#[test]
fn invalid_frame_size_overrides_are_rejected() {
    let seq =
        build_encoder_sequence_header(&seq_params(128, 96, EncoderToolFlags::default())).unwrap();
    let view = seq.clone();
    for bad in [
        FrameSize::new(0, 96),
        FrameSize::new(128, 0),
        FrameSize::new(129, 96),
        FrameSize::new(128, 97),
    ] {
        let tx = KeyFrameTxParams {
            frame_size: Some(bad),
            ..KeyFrameTxParams::default()
        };
        assert!(
            build_key_frame_header(
                &view,
                80,
                0,
                &FrameFilterParams::default(),
                tx,
                &FrameTiles::default(),
            )
            .is_err(),
            "expected rejection for {bad:?}"
        );
    }

    let still = build_encoder_sequence_header(&seq_params(
        128,
        96,
        EncoderToolFlags {
            single_picture: true,
            ..EncoderToolFlags::default()
        },
    ))
    .unwrap();
    let still_view = still.clone();
    assert!(
        build_key_frame_header(
            &still_view,
            80,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                frame_size: Some(FrameSize::new(96, 72)),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .is_err()
    );
}

#[test]
fn inter_frame_size_with_refs_hits_ref0_ref1_and_falls_back_to_explicit() {
    let seq = build_encoder_sequence_header(&seq_params(
        128,
        128,
        EncoderToolFlags {
            explicit_ref_frame_map: true,
            ..EncoderToolFlags::default()
        },
    ))
    .unwrap();
    let view = seq.clone();
    let mut slots = TestSlots::new();
    slots.set(0, 0, 120, 120, 0);
    slots.set(1, 1, 112, 112, 1);
    slots.set(2, 2, 104, 104, 2);
    let refs = slots.view();

    let build = |size: FrameSize, explicit_refs: Option<u8>| {
        build_inter_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 3,
                refresh_frame_flags: 8,
                show_frame: true,
                explicit_refs,
                tx: KeyFrameTxParams {
                    frame_size: Some(size),
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .unwrap()
    };

    let miss = build(FrameSize::new(96, 96), None);
    let ranked = miss.core.inter.as_ref().unwrap().ref_frame_idx.as_slice();
    let ref_size = |idx: usize| {
        let slot = ranked[idx] as usize;
        FrameSize::new(slots.widths[slot], slots.heights[slot])
    };
    let s0 = ref_size(0);
    let s1 = ref_size(1);
    assert_ne!(s0, FrameSize::new(128, 128), "ref 0 must be non-max");
    assert_ne!(s1, FrameSize::new(128, 128), "ref 1 must be non-max");

    let hit0 = build(s0, None);
    let hit1 = build(s1, None);
    for (hdr, expected) in [(&hit0, s0), (&hit1, s1), (&miss, FrameSize::new(96, 96))] {
        assert_eq!(hdr.core.frame_size_override_flag, Some(true));
        assert_eq!(hdr.core.frame_size, Some(expected));
        assert_eq!(hdr.core.consumed_bits, hdr.bits.num_frame_header_bits());
    }
    let nrefs = ranked.len() as u64;
    let size_bits =
        u64::from(view.general.frame_width_bits.get() + view.general.frame_height_bits.get());
    assert_eq!(
        hit1.bits.num_frame_header_bits() - hit0.bits.num_frame_header_bits(),
        1
    );
    assert_eq!(
        miss.bits.num_frame_header_bits() - hit0.bits.num_frame_header_bits(),
        (nrefs - 1) + size_bits
    );

    let exp_hit = build(s0, Some(2));
    let exp_miss = build(FrameSize::new(96, 96), Some(2));
    assert_eq!(exp_hit.core.frame_size, Some(s0));
    assert_eq!(exp_miss.core.frame_size, Some(FrameSize::new(96, 96)));
    assert_eq!(
        exp_miss.bits.num_frame_header_bits() - exp_hit.bits.num_frame_header_bits(),
        1 + size_bits
    );

    let obu = encode_inter_frame_obu(&miss, &[&[0x80]], 1).unwrap();
    let payload = parse_annex_b_obus_partial(&obu).obus[0].payload;
    for cut in 1..payload.len().min(8) {
        let mut reader = BitReader::new(&payload[..cut], ByteOffset::new(0));
        assert!(reader.read_flag().unwrap());
        if let Ok(prefix) =
            parse_frame_header_prefix(&mut reader, ObuType::RegularTileGroup, Some(true))
        {
            let mut core = init_core_from_prefix(&prefix, ObuType::RegularTileGroup, true);
            let res = parse_core_body(&mut reader, &mut core, &view, None, Some(&refs));
            assert!(
                res.is_err() || core.status != FrameHeaderParseStatus::InterHeaderComplete,
                "truncated header of {cut} bytes must not parse complete"
            );
        }
    }
}

#[test]
fn inter_frame_drops_references_outside_scale_bounds() {
    let seq =
        build_encoder_sequence_header(&seq_params(256, 192, EncoderToolFlags::default())).unwrap();
    let view = seq.clone();
    let mut slots = TestSlots::new();
    slots.set(0, 0, 256, 192, 0);
    slots.set(1, 1, 160, 120, 1);
    let refs = slots.view();
    let hdr = build_inter_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 2,
            refresh_frame_flags: 4,
            show_frame: true,
            tx: KeyFrameTxParams {
                frame_size: Some(FrameSize::new(96, 72)),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert_eq!(hdr.core.frame_size, Some(FrameSize::new(96, 72)));
    let inter = hdr.core.inter.as_ref().unwrap();
    assert_eq!(inter.ref_frame_idx.as_slice(), &[1]);

    let mut only_large = TestSlots::new();
    only_large.set(0, 0, 256, 192, 0);
    assert!(
        build_inter_frame_header(
            &view,
            &only_large.view(),
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 2,
                refresh_frame_flags: 2,
                show_frame: true,
                tx: KeyFrameTxParams {
                    frame_size: Some(FrameSize::new(96, 72)),
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .is_err()
    );
}

#[test]
fn inter_frame_size_with_refs_skips_restricted_order_hint_reference() {
    let seq = build_encoder_sequence_header(&seq_params(
        160,
        160,
        EncoderToolFlags {
            explicit_ref_frame_map: true,
            ..EncoderToolFlags::default()
        },
    ))
    .unwrap();
    let view = seq.clone();
    let mut slots = TestSlots::new();
    slots.set(
        0,
        splot_core::headers::frame::RESTRICTED_ORDER_HINT,
        80,
        80,
        0,
    );
    slots.set(1, 1, 160, 160, 1);
    let refs = slots.view();
    let restricted_hdr = build_inter_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 2,
            refresh_frame_flags: 4,
            show_frame: true,
            explicit_refs: Some(2),
            tx: KeyFrameTxParams {
                frame_size: Some(FrameSize::new(80, 80)),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert_eq!(restricted_hdr.core.frame_size, Some(FrameSize::new(80, 80)));

    let mut normal_slots = TestSlots::new();
    normal_slots.set(0, 0, 80, 80, 0);
    normal_slots.set(1, 1, 160, 160, 1);
    let normal_refs = normal_slots.view();
    let normal_hdr = build_inter_frame_header(
        &view,
        &normal_refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 2,
            refresh_frame_flags: 4,
            show_frame: true,
            explicit_refs: Some(2),
            tx: KeyFrameTxParams {
                frame_size: Some(FrameSize::new(80, 80)),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let size_bits =
        u64::from(view.general.frame_width_bits.get() + view.general.frame_height_bits.get());
    assert_eq!(
        restricted_hdr.bits.num_frame_header_bits() - normal_hdr.bits.num_frame_header_bits(),
        size_bits
    );
}

#[test]
fn inter_frame_size_override_precedes_bru_syntax() {
    let seq = build_encoder_sequence_header(&seq_params(
        160,
        160,
        EncoderToolFlags {
            bru: true,
            ..EncoderToolFlags::default()
        },
    ))
    .unwrap();
    let view = seq.clone();
    let mut slots = TestSlots::new();
    slots.set(0, 0, 160, 160, 0);
    let refs = slots.view();
    let hdr = build_inter_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 1,
            refresh_frame_flags: 2,
            show_frame: true,
            tx: KeyFrameTxParams {
                frame_size: Some(FrameSize::new(80, 80)),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    assert_eq!(hdr.core.frame_size, Some(FrameSize::new(80, 80)));
    assert_eq!(hdr.core.inter.as_ref().and_then(|i| i.use_bru), Some(false));
}
