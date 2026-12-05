// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI round-trip for `--low-delay --bru`: verifies `splot encode`,
//! `splot validate --strict`, and `splot decode` with both whole-frame inactive
//! copies and partial active/support/inactive multi-tile frames.

#![cfg(not(coverage))]
#![expect(clippy::expect_used)]

mod common;
use common::{splot, temp_input, temp_output};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderParseInput, FrameReferenceStateView, parse_frame_header_core,
};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::headers::tile_group::{TileGroupLayout, parse_tile_group_structure_with_bru};
use splot_core::ivf::parse_ivf_partial;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

struct ParsedBruFrame {
    use_bru: Option<bool>,
    bru_inactive: Option<bool>,
    tile_actives: Vec<bool>,
}

fn inspect_ivf_bru_frames(ivf_bytes: &[u8]) -> (bool, Vec<ParsedBruFrame>) {
    let ivf = parse_ivf_partial(ivf_bytes);
    assert!(ivf.error.is_none(), "{:?}", ivf.error);
    let mut enable_bru = false;
    let mut seq_hdr: Option<SequenceHeader> = None;
    let mut ref_valid = [false; 16];
    let mut ref_oh = [0u32; 16];
    let mut ref_hidden = [false; 16];
    let mut ref_shown = [false; 16];
    let mut ref_counter = [0u32; 16];
    let mut ref_base_q = [0u32; 16];
    let mut ref_width = [0u32; 16];
    let mut ref_height = [0u32; 16];
    let mut ref_is_inter = [false; 16];
    let mut counter = 1u32;
    let mut frames = Vec::new();

    for frame in &ivf.frames {
        let parsed = parse_annex_b_obus_partial(frame.payload);
        assert!(parsed.error.is_none(), "{:?}", parsed.error);
        for obu in &parsed.obus {
            match obu.header.obu_type {
                ObuType::SequenceHeader => {
                    let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                    let seq = parse_sequence_header(&mut r).expect("sequence header");
                    enable_bru = seq.inter.as_ref().is_some_and(|i| i.enable_bru);
                    let w = seq.general.max_frame_width.get();
                    let h = seq.general.max_frame_height.get();
                    ref_valid = [false; 16];
                    ref_width = [w; 16];
                    ref_height = [h; 16];
                    seq_hdr = Some(seq);
                }
                ObuType::ClosedLoopKey | ObuType::RegularTileGroup => {
                    let seq = seq_hdr.as_ref().expect("sequence header before frame");
                    let mut r = BitReader::new(obu.payload, ByteOffset::new(0));
                    assert_eq!(r.read_bit().expect("is_first_tile_group"), 1);
                    let ref_view = FrameReferenceStateView::from_slots_with_base_q_idx(
                        &ref_valid,
                        &ref_oh,
                        &ref_width,
                        &ref_height,
                        &ref_base_q,
                    )
                    .with_single_layer_order_hint_state(&ref_oh, &ref_hidden, &ref_shown)
                    .with_primary_reference_state(&ref_counter, &ref_is_inter);
                    let input = FrameHeaderParseInput {
                        obu_type: obu.header.obu_type,
                        obu_mlayer_id: EmbeddedLayerId::BASE,
                        obu_tlayer_id: TemporalLayerId::BASE,
                        first_picture_in_tu: true,
                        active_sequence: Some(seq),
                        mfh_record: None,
                        reference_state: ref_view,
                    };
                    let core = parse_frame_header_core(&mut r, &input).expect("frame header");
                    let mut tile_actives = Vec::new();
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
                            Some(&mut tile_actives),
                        )
                        .expect("tile group structure");
                    }
                    frames.push(ParsedBruFrame {
                        use_bru: inter.and_then(|i| i.use_bru),
                        bru_inactive: inter.and_then(|i| i.bru_inactive),
                        tile_actives,
                    });
                    let refreshed = core.refresh_frame_flags.unwrap_or(1);
                    let is_inter = obu.header.obu_type == ObuType::RegularTileGroup;
                    let oh = core.display_order_hint().unwrap_or(0);
                    let q = core.quantization_params.map_or(0, |qp| qp.base_q_idx);
                    if !is_inter {
                        ref_valid = [false; 16];
                        ref_valid[0] = true;
                        ref_oh[0] = oh;
                        ref_shown[0] = true;
                        ref_hidden[0] = false;
                        ref_counter[0] = counter;
                        ref_base_q[0] = q;
                        ref_is_inter[0] = false;
                    } else {
                        for slot in 0..16 {
                            if (refreshed >> slot) & 1 == 1 {
                                ref_valid[slot] = true;
                                ref_oh[slot] = oh;
                                ref_shown[slot] = true;
                                ref_hidden[slot] = false;
                                ref_counter[slot] = counter;
                                ref_base_q[slot] = q;
                                ref_is_inter[slot] = true;
                            }
                        }
                    }
                    counter += 1;
                }
                _ => {}
            }
        }
    }
    (enable_bru, frames)
}

#[test]
fn bru_low_delay_cli_round_trip_validates_strict_and_decodes() {
    let (w, h) = (256usize, 192usize);
    let (cw, ch) = (w / 2, h / 2);
    let mut y0 = vec![0u8; w * h];
    let mut u0 = vec![0u8; cw * ch];
    let mut v0 = vec![0u8; cw * ch];
    for y in 0..h {
        for x in 0..w {
            y0[y * w + x] = ((x * 3 + y * 5) % 210 + 20) as u8;
        }
    }
    for y in 0..ch {
        for x in 0..cw {
            u0[y * cw + x] = ((x * 2 + y * 3) % 160 + 48) as u8;
            v0[y * cw + x] = ((x * 3 + y * 2) % 160 + 48) as u8;
        }
    }
    let mut y2 = y0.clone();
    let mut u2 = u0.clone();
    let mut v2 = v0.clone();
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

    let input = temp_input("y4m", &y4m);
    let ivf = temp_output("ivf");
    let raw = temp_output("yuv");
    let (input_s, ivf_s, raw_s) = (
        input.to_str().unwrap(),
        ivf.to_str().unwrap(),
        raw.to_str().unwrap(),
    );

    let bad = splot(&["encode", input_s, "-o", ivf_s, "--bru"]);
    assert!(
        !bad.status.success(),
        "expected --bru without --low-delay to fail"
    );

    let encode = splot(&[
        "encode",
        input_s,
        "-o",
        ivf_s,
        "--low-delay",
        "--bru",
        "--preset",
        "8",
        "--qp",
        "120",
        "--tiles",
        "2x2",
        "--preset-set",
        "max_block_log2=6",
    ]);
    assert!(encode.status.success(), "{encode:?}");

    let validate = splot(&["validate", "--strict", ivf_s]);
    assert!(validate.status.success(), "{validate:?}");

    let ivf_bytes = std::fs::read(&ivf).expect("read ivf");
    let (enable_bru, parsed) = inspect_ivf_bru_frames(&ivf_bytes);
    assert!(enable_bru, "sequence header must set enable_bru = 1");
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[1].use_bru, Some(true));
    assert_eq!(parsed[1].bru_inactive, Some(true));
    assert_eq!(parsed[2].use_bru, Some(true));
    assert_eq!(parsed[2].bru_inactive, Some(false));
    assert!(parsed[2].tile_actives.contains(&true));
    assert!(parsed[2].tile_actives.contains(&false));
    assert_eq!(parsed[3].use_bru, Some(true));
    assert_eq!(parsed[3].bru_inactive, Some(true));

    let decode = splot(&["decode", ivf_s, "--output", raw_s, "--output-format", "raw"]);
    assert!(decode.status.success(), "{decode:?}");
    let bytes = std::fs::read(&raw).unwrap();
    let frame_bytes = w * h + 2 * cw * ch;
    assert_eq!(bytes.len(), 4 * frame_bytes);
    assert_eq!(&bytes[frame_bytes..2 * frame_bytes], &bytes[..frame_bytes]);
    assert!(
        (4..48).any(|y| {
            let row = y * w;
            bytes[2 * frame_bytes + row + 4..2 * frame_bytes + row + 48] != bytes[row + 4..row + 48]
        }),
        "partial active frame 2 must differ from frame 0 inside patched rows/cols 4..48"
    );
    assert_eq!(
        &bytes[2 * frame_bytes + 128 * w..2 * frame_bytes + h * w],
        &bytes[128 * w..h * w],
        "inactive bottom rows of frame 2 must copy frame 0"
    );
    assert_eq!(
        &bytes[3 * frame_bytes..4 * frame_bytes],
        &bytes[2 * frame_bytes..3 * frame_bytes]
    );

    for path in [input, ivf, raw] {
        let _ = std::fs::remove_file(path);
    }
}
