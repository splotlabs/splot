// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::frame::parse_tile_info;
    use crate::test_bits::Bits;
    use crate::test_support::base_view;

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
        view: &CoreSeqTileView,
        data: &[u8],
        frame: FrameSize,
        is_bridge: bool,
        tip: bool,
    ) -> TileInfo {
        parse_tile_info(
            &mut BitReader::new(data, ByteOffset::new(0)),
            view,
            frame,
            true,
            is_bridge,
            tip,
        )
        .unwrap()
    }

    fn assert_round_trip(
        info: &TileInfo,
        view: &CoreSeqTileView,
        frame: FrameSize,
        is_bridge: bool,
        tip: bool,
    ) {
        let mut w = BitWriter::new();
        write_tile_info(&mut w, info, view, frame, true, is_bridge, tip).unwrap();
        let reparsed = parse(view, &w.into_bytes(), frame, is_bridge, tip);
        assert_eq!(&reparsed, info);
    }

    #[test]
    fn tile_info_explicit_and_reuse_round_trip() {
        let view = base_view();
        // Single uniform tile
        let mut b = Bits::default();
        b.bit(1);
        let single = parse(&view, &b.into_bytes(), FrameSize::new(16, 8), false, false);
        assert_round_trip(&single, &view, FrameSize::new(16, 8), false, false);

        // Multi-tile uniform 2-col on 256x256
        let mut b = Bits::default();
        b.bit(1).bit(1).bit(0).bit(0).f(1, 1).f(3, 2);
        let multi = parse(&view, &b.into_bytes(), FrameSize::new(256, 256), false, false);
        assert_round_trip(&multi, &view, FrameSize::new(256, 256), false, false);

        // Sequence reuse path
        let reuse_view = CoreSeqTileView {
            seq_tile_info_present_flag: true,
            allow_tile_info_change: true,
            seq_tile_params: Some(uniform_2x2_seq_params()),
            seq_sb_col_starts: std::sync::Arc::from(vec![0, 2]),
            seq_sb_row_starts: std::sync::Arc::from(vec![0, 2]),
            ..view
        };
        let mut b = Bits::default();
        b.bit(1).f(2, 2).f(1, 2); // reuse=1, ctx_tile=2, size_bytes_minus_1=1
        let reused = parse(&reuse_view, &b.into_bytes(), FrameSize::new(256, 256), false, false);
        assert!(reused.reuse_tile_info);
        assert_round_trip(&reused, &reuse_view, FrameSize::new(256, 256), false, false);

        // Rejections (reject-before-write)
        let mut bad_ctx = multi.clone();
        bad_ctx.context_update_tile_id = 99;
        let mut w = BitWriter::new();
        assert!(
            write_tile_info(&mut w, &bad_ctx, &view, FrameSize::new(256, 256), true, false, false)
                .is_err()
        );
        assert_eq!(w.bit_len(), 0);

        let mut bad_reuse = single;
        bad_reuse.reuse_tile_info = true;
        let mut w = BitWriter::new();
        assert!(
            write_tile_info(&mut w, &bad_reuse, &view, FrameSize::new(16, 8), true, false, false)
                .is_err()
        );
        assert_eq!(w.bit_len(), 0);
    }
}
