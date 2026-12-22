// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI round-trip for `--low-delay --bru`.

#![cfg(not(coverage))]
#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{Tmp, run_flags_ok, splot, splot_ok};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState,
    parse_frame_header_core,
};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::headers::tile_group::{TileGroupLayout, parse_tile_group_structure_with_bru};
use splot_core::ivf::parse_ivf_partial;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

type BruFrameSummary = (Option<bool>, Option<bool>, Vec<bool>);

fn inspect_ivf_bru_frames(ivf_bytes: &[u8]) -> (bool, Vec<BruFrameSummary>) {
    let ivf = parse_ivf_partial(ivf_bytes);
    assert!(ivf.error.is_none(), "{:?}", ivf.error);
    let (mut enable_bru, mut seq_hdr, mut ref_state, mut frames) = (
        false,
        None::<SequenceHeader>,
        ReferenceHeaderState::empty(16),
        Vec::new(),
    );
    for frame in &ivf.frames {
        let parsed = parse_annex_b_obus_partial(frame.payload);
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        for obu in &parsed.obus {
            match obu.header.obu_type {
                ObuType::SequenceHeader => {
                    let seq =
                        parse_sequence_header(&mut BitReader::new(obu.payload, ByteOffset::new(0)))
                            .expect("seq");
                    enable_bru = seq.inter.as_ref().is_some_and(|i| i.enable_bru);
                    ref_state = ReferenceHeaderState::empty(16);
                    seq_hdr = Some(seq);
                }
                ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                    let seq = seq_hdr.as_ref().expect("seq before frame");
                    let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                    assert_eq!(r.read_bit().expect("first tg"), 1);
                    let input = FrameHeaderParseInput {
                        obu_type: obu.header.obu_type,
                        obu_mlayer_id: EmbeddedLayerId::BASE,
                        obu_tlayer_id: TemporalLayerId::BASE,
                        first_picture_in_tu: true,
                        active_sequence: Some(seq),
                        mfh_record: None,
                        reference_state: Some(&ref_state),
                    };
                    let core = parse_frame_header_core(&mut r, &input).expect("frame header");
                    let mut ta = Vec::new();
                    let inter = core.inter.as_ref();
                    if inter
                        .is_some_and(|i| i.use_bru == Some(true) && i.bru_inactive == Some(false))
                    {
                        let layout =
                            TileGroupLayout::from(core.tile_info.as_ref().expect("tile info"));
                        parse_tile_group_structure_with_bru(
                            &mut r,
                            layout,
                            obu.payload.len() as u64,
                            Some(&mut ta),
                        )
                        .expect("tg");
                    }
                    frames.push((
                        inter.and_then(|i| i.use_bru),
                        inter.and_then(|i| i.bru_inactive),
                        ta,
                    ));
                    let is_inter = obu.header.obu_type == ObuType::RegularTileGroup;
                    let mut facts = RefSlotFacts::minimal(
                        seq.general.max_frame_width.get(),
                        seq.general.max_frame_height.get(),
                        core.display_order_hint().unwrap_or(0),
                    );
                    facts.base_q_idx = core.quantization_params.map_or(0, |qp| qp.base_q_idx);
                    facts.frame_type = if is_inter {
                        FrameType::Inter
                    } else {
                        FrameType::Key
                    };
                    if !is_inter {
                        ref_state.clk_reset(16);
                        ref_state.slots[0] = RefSlotState::Valid(facts);
                        ref_state.counters[0] = ref_state.advance_counter();
                    } else {
                        ref_state.apply_refresh(
                            core.refresh_frame_flags.unwrap_or(1),
                            false,
                            facts,
                        );
                    }
                }
                _ => {}
            }
        }
    }
    (enable_bru, frames)
}

#[test]
fn bru_low_delay_cli_round_trip_validates_strict_and_decodes() {
    let ((w, h), (cw, ch)) = ((256usize, 192usize), (128usize, 96usize));
    let y0: Vec<u8> = (0..h)
        .flat_map(|y| (0..w).map(move |x| ((x * 3 + y * 5) % 210 + 20) as u8))
        .collect();
    let u0: Vec<u8> = (0..ch)
        .flat_map(|y| (0..cw).map(move |x| ((x * 2 + y * 3) % 160 + 48) as u8))
        .collect();
    let v0: Vec<u8> = (0..ch)
        .flat_map(|y| (0..cw).map(move |x| ((x * 3 + y * 2) % 160 + 48) as u8))
        .collect();
    let (mut y2, mut u2, mut v2) = (y0.clone(), u0.clone(), v0.clone());
    for y in 4..48 {
        for x in 4..48 {
            y2[y * w + x] = y2[y * w + x].wrapping_add(95);
        }
    }
    for y in 2..24 {
        for x in 2..24 {
            u2[y * cw + x] = u2[y * cw + x].wrapping_add(45);
            v2[y * cw + x] = v2[y * cw + x].wrapping_add(45);
        }
    }
    let mut y4m = format!("YUV4MPEG2 W{w} H{h} F30:1 Ip A1:1 C420jpeg\n").into_bytes();
    for (y, u, v) in [
        (&y0, &u0, &v0),
        (&y0, &u0, &v0),
        (&y2, &u2, &v2),
        (&y2, &u2, &v2),
    ] {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend_from_slice(y);
        y4m.extend_from_slice(u);
        y4m.extend_from_slice(v);
    }
    let (inp, ivf, raw) = (Tmp::input("y4m", &y4m), Tmp::out("ivf"), Tmp::out("yuv"));
    assert!(
        !splot(&["encode", inp.s(), "-o", ivf.s(), "--bru"])
            .status
            .success()
    );
    run_flags_ok(
        &["encode", inp.s(), "-o", ivf.s()],
        "--low-delay --bru --preset 8 --qp 120 --tiles 2x2 --preset-set max_block_log2=6",
    );
    splot_ok(&["validate", "--strict", ivf.s()]);
    let (enable_bru, p) = inspect_ivf_bru_frames(&ivf.read());
    assert!(enable_bru && p.len() == 4);
    assert_eq!(
        (p[1].0, p[1].1, p[2].0, p[2].1, p[3].0, p[3].1),
        (
            Some(true),
            Some(true),
            Some(true),
            Some(false),
            Some(true),
            Some(true)
        )
    );
    assert!(p[2].2.contains(&true) && p[2].2.contains(&false));
    splot_ok(&[
        "decode",
        ivf.s(),
        "--output",
        raw.s(),
        "--output-format",
        "raw",
    ]);
    let (bytes, fb) = (raw.read(), w * h + 2 * cw * ch);
    assert_eq!(bytes.len(), 4 * fb);
    assert_eq!(&bytes[fb..2 * fb], &bytes[..fb]);
    assert!((4..48).any(|y| bytes[2 * fb + y * w + 4..2 * fb + y * w + 48] != bytes[y * w + 4..y * w + 48]));
    assert_eq!(
        &bytes[2 * fb + 128 * w..2 * fb + h * w],
        &bytes[128 * w..h * w]
    );
    assert_eq!(&bytes[3 * fb..4 * fb], &bytes[2 * fb..3 * fb]);
}
