// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Round-trip and negative tests for per-frame size overrides (§ 5.18.4.1, § 5.18.4.3).

use super::*;
use crate::annexb::parse_annex_b_obus_partial;
use crate::headers::frame::encoder_stream::{
    EncoderStreamParams, EncoderToolFlags, FrameTiles, build_encoder_sequence_header,
    build_hidden_key_frame_header, build_key_frame_header, encode_key_frame_temporal_unit,
};
use crate::headers::frame::{FrameSize, FrameType};
use crate::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use crate::types::ExtendedLayerId;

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

    fn view(&self) -> FrameReferenceStateView<'_> {
        FrameReferenceStateView::from_slots_with_base_q_idx(
            &self.valid,
            &self.hints,
            &self.widths,
            &self.heights,
            &self.base_q,
        )
        .with_single_layer_order_hint_state(&self.hints, &self.hidden, &self.shown)
        .with_primary_reference_state(&self.counters, &self.hidden)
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
    let view = CoreSeqView::from_sequence(&seq).unwrap();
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
        build_key_frame_header(&view, 80, 0, &FrameFilterParams::default(), tx, tiles).unwrap();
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

    // Equal to sequence max clears frame_size_override_flag.
    let full = build_key_frame_header(
        &view,
        80,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            frame_size: Some(FrameSize::new(256, 192)),
            ..KeyFrameTxParams::default()
        },
        FrameTiles::default(),
    )
    .unwrap();
    assert_eq!(full.frame_size_override_flag, Some(false));
    assert_eq!(full.frame_size, Some(FrameSize::new(256, 192)));

    // Intra-only and open-loop key headers also round-trip frame_size_override_flag = 1.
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
    let view = CoreSeqView::from_sequence(&seq).unwrap();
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
                FrameTiles::default(),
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
    let still_view = CoreSeqView::from_sequence(&still).unwrap();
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
            FrameTiles::default(),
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
    let view = CoreSeqView::from_sequence(&seq).unwrap();
    let mut slots = TestSlots::new();
    // All three sizes share the same 2x2 64-SB grid so tile_params() has identical width.
    // Same area floor_log2 (13) so § 7.7 ranks purely by recency: slot 2, slot 1, slot 0.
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

    // Inspect the actual § 7.7 ranking so ref0 and ref1 hits are proven by rank order.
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
    // `found_ref = 1` on ref 0 takes 1 bit; on ref 1 takes 2 bits; miss takes
    // `NumTotalRefs` zero bits plus `frame_width_bits + frame_height_bits`.
    let nrefs = ranked.len() as u64;
    let size_bits = u64::from(view.frame_width_bits + view.frame_height_bits);
    assert_eq!(
        hit1.bits.num_frame_header_bits() - hit0.bits.num_frame_header_bits(),
        1
    );
    assert_eq!(
        miss.bits.num_frame_header_bits() - hit0.bits.num_frame_header_bits(),
        (nrefs - 1) + size_bits
    );

    // Explicit reference map also round-trips found_ref hit and miss.
    let exp_hit = build(s0, Some(2));
    let exp_miss = build(FrameSize::new(96, 96), Some(2));
    assert_eq!(exp_hit.core.frame_size, Some(s0));
    assert_eq!(exp_miss.core.frame_size, Some(FrameSize::new(96, 96)));
    assert_eq!(
        exp_miss.bits.num_frame_header_bits() - exp_hit.bits.num_frame_header_bits(),
        1 + size_bits
    );

    // Truncating the encoded OBU header before the explicit frame size fails cleanly (EOF).
    let obu = encode_inter_frame_obu(&miss, &[&[0x80]], 1).unwrap();
    let payload = parse_annex_b_obus_partial(&obu).obus[0].payload;
    for cut in 1..payload.len().min(8) {
        let mut reader = BitReader::new(&payload[..cut], ByteOffset::new(0));
        if let Ok(prefix) =
            parse_frame_header_prefix(&mut reader, ObuType::RegularTileGroup, Some(true))
        {
            let mut core = init_core_from_prefix(&prefix, ObuType::RegularTileGroup, true);
            let res = parse_core_body(&mut reader, &mut core, &view, None, &refs);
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
    let view = CoreSeqView::from_sequence(&seq).unwrap();
    let mut slots = TestSlots::new();
    // Slot 0 is 256x192 (violates 2 * 96 < 256); slot 1 is 160x120 (valid for 96x72).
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

    // When NO reference satisfies 2 * FrameWidth >= RefFrameWidth, the builder fails.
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
