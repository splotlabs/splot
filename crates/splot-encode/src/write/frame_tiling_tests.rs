// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::Bits;
use crate::write::test_support::base_seq;
use splot_core::headers::frame::parse_tile_info;
fn uniform_2x2_seq_params() -> TileParams {
    TileParams {
        tile_cols: 2,
        tile_rows: 2,
        tile_cols_log2: 1,
        tile_rows_log2: 1,
        sb_cols: 4,
        sb_rows: 4,
        uniform_spacing: true,
        covers_cols: true,
        covers_rows: true,
    }
}
fn parse(
    seq: &SequenceHeader,
    data: &[u8],
    frame: FrameSize,
    is_bridge: bool,
    tip: bool,
) -> TileInfo {
    parse_tile_info(
        &mut BitReader::new(data, ByteOffset::new(0)),
        seq,
        frame,
        true,
        is_bridge,
        tip,
    )
    .unwrap()
}
fn assert_round_trip(
    info: &TileInfo,
    seq: &SequenceHeader,
    frame: FrameSize,
    is_bridge: bool,
    tip: bool,
) {
    let mut w = BitWriter::new();
    write_tile_info(&mut w, info, seq, frame, true, is_bridge, tip).unwrap();
    assert_eq!(&parse(seq, &w.into_bytes(), frame, is_bridge, tip), info);
}
#[test]
fn tile_info_explicit_and_reuse_round_trip() {
    let seq = base_seq();
    let mut b = Bits::default();
    b.bit(1);
    let single = parse(&seq, &b.into_bytes(), FrameSize::new(16, 8), false, false);
    assert_round_trip(&single, &seq, FrameSize::new(16, 8), false, false);
    let mut b = Bits::default();
    b.bit(1).bit(1).bit(0).bit(0).f(1, 1).f(3, 2);
    let multi = parse(
        &seq,
        &b.into_bytes(),
        FrameSize::new(256, 256),
        false,
        false,
    );
    assert_round_trip(&multi, &seq, FrameSize::new(256, 256), false, false);
    let mut reuse_seq = base_seq();
    let tile = reuse_seq.tile.as_mut().unwrap();
    tile.seq_tile_info_present_flag = true;
    tile.allow_tile_info_change = Some(true);
    tile.params = Some(uniform_2x2_seq_params());
    tile.seq_sb_col_starts = std::sync::Arc::from(vec![0, 2]);
    tile.seq_sb_row_starts = std::sync::Arc::from(vec![0, 2]);
    let mut b = Bits::default();
    b.bit(1).f(2, 2).f(1, 2);
    let reused = parse(
        &reuse_seq,
        &b.into_bytes(),
        FrameSize::new(256, 256),
        false,
        false,
    );
    assert!(reused.reuse_tile_info);
    assert_round_trip(&reused, &reuse_seq, FrameSize::new(256, 256), false, false);
    let mut bad_ctx = multi;
    bad_ctx.context_update_tile_id = 99;
    let mut w = BitWriter::new();
    assert!(
        write_tile_info(
            &mut w,
            &bad_ctx,
            &seq,
            FrameSize::new(256, 256),
            true,
            false,
            false
        )
        .is_err()
            && w.bit_len() == 0
    );
    let mut bad_reuse = single;
    bad_reuse.reuse_tile_info = true;
    let mut w = BitWriter::new();
    assert!(
        write_tile_info(
            &mut w,
            &bad_reuse,
            &seq,
            FrameSize::new(16, 8),
            true,
            false,
            false
        )
        .is_err()
            && w.bit_len() == 0
    );
}

#[test]
fn tile_info_rejects_misaligned_starts_and_wrong_end_without_writing() {
    let seq = base_seq();
    let size = FrameSize::new(256, 256);
    let info = parse(&seq, &[0b1100_1110], size, false, false);
    assert_eq!(info.tile_cols, 2);
    for index in [1, 2] {
        let mut invalid = info.clone();
        invalid.mi_col_starts[index] += 1;
        let mut writer = BitWriter::new();
        writer.write_bits(91, 7).unwrap();
        assert_eq!(
            write_tile_info(&mut writer, &invalid, &seq, size, true, false, false),
            Err(WriteError::NonCanonicalFrameHeader {
                what: "tile_params_summary"
            })
        );
        assert_eq!(writer.bit_len(), 7);
        assert_eq!(writer.into_bytes(), [182]);
    }
}
