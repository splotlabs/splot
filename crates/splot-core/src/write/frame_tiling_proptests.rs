// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::frame::parse_tile_info;
    use crate::headers::sequence::{LevelIdx, SequenceTileConfig, Tier};
    use crate::test_support::base_seq;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn tile_info_round_trips(
            data in proptest::collection::vec(any::<u8>(), 0..32),
            frame_width in 1u32..=8192,
            frame_height in 1u32..=8192,
            present in any::<bool>(),
            allow_change in any::<bool>(),
            has_params in any::<bool>(),
            uniform in any::<bool>(),
            seq_tile_cols_log2 in 0u8..=4,
            seq_tile_rows_log2 in 0u8..=4,
            seq_sb_cols in 0u32..=64,
            seq_sb_rows in 0u32..=64,
            sb in 0u8..3,
            enable_avg_cdf in any::<bool>(),
            avg_cdf_type in 0u8..=3,
            tier_high in any::<bool>(),
            level in 0u8..=21,
            is_bridge in any::<bool>(),
            tip_frame_as_output in any::<bool>(),
            seq_sb_col_starts in proptest::collection::vec(0u32..=64, 0..=8),
            seq_sb_row_starts in proptest::collection::vec(0u32..=64, 0..=8),
        ) {
            let mut seq = base_seq();
            seq.general.seq_tier = if tier_high { Tier::High } else { Tier::Main };
            seq.general.seq_level_idx = LevelIdx::from_bits(level);
            let p = seq.partition.as_mut().unwrap();
            p.use_128x128_superblock = sb == 1;
            p.use_256x256_superblock = sb == 2;
            let tq = seq.transform_quant_entropy.as_mut().unwrap();
            tq.enable_avg_cdf = enable_avg_cdf;
            tq.avg_cdf_type = avg_cdf_type;
            seq.tile = Some(SequenceTileConfig {
                seq_tile_info_present_flag: present,
                allow_tile_info_change: Some(allow_change),
                params: has_params.then_some(TileParams {
                    tile_cols: 1 << u32::from(seq_tile_cols_log2),
                    tile_rows: 1 << u32::from(seq_tile_rows_log2),
                    tile_cols_log2: seq_tile_cols_log2,
                    tile_rows_log2: seq_tile_rows_log2,
                    sb_cols: seq_sb_cols, sb_rows: seq_sb_rows,
                    uniform_spacing: uniform, covers_cols: true, covers_rows: true,
                }),
                seq_sb_col_starts: std::sync::Arc::from(seq_sb_col_starts),
                seq_sb_row_starts: std::sync::Arc::from(seq_sb_row_starts),
            });
            let frame = FrameSize::new(frame_width, frame_height);
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            if let Ok(info) = parse_tile_info(&mut reader, &seq, frame, true, is_bridge, tip_frame_as_output) {
                let mut w = BitWriter::new();
                write_tile_info(&mut w, &info, &seq, frame, true, is_bridge, tip_frame_as_output).unwrap();
                let reparsed = parse_tile_info(&mut BitReader::new(&w.into_bytes(), ByteOffset::new(0)), &seq, frame, true, is_bridge, tip_frame_as_output).unwrap();
                prop_assert_eq!(reparsed, info);
            }
        }
    }
}
