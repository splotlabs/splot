// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header tile info (AV2 § 5.18.7.2).

use super::size::FrameSize;
use crate::bitio::BitReader;
use crate::error::{Error, Result, TileParamsErrorKind};
use crate::headers::sequence::SequenceHeader;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tile::{
    ReuseTileParamsInput, TileParams, TileParamsInput, TileStarts, mi_width_log2,
    num_4x4_blocks_wide, parse_tile_layout_with_reader, reuse_tile_params,
};
pub_structs! {
    /// Parsed `tile_info()` (AV2 § 5.18.7.2).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables of § 5.18.7.2"
    )]
    pub struct TileInfo {
        pub reuse_tile_info: bool, pub tile_cols: u32, pub tile_rows: u32, pub tile_cols_log2: u8,
        pub tile_rows_log2: u8,
        /// `MiColStarts`: first column of each tile column, then `MiCols`.
        pub mi_col_starts: TileStarts,
        /// `MiRowStarts`: first row of each tile row, then `MiRows`.
        pub mi_row_starts: TileStarts,
        pub context_update_tile_id: u32,
        /// `TileSizeBytes`; `None` when the frame has one tile or no tile data.
        pub tile_size_bytes: Option<u32>,
        /// Signaled layout; `None` with `reuse_tile_info`.
        pub tile_params: Option<TileParams>,
    }
}
fn tile_starts_overflow(reader: &BitReader<'_>) -> Error {
    Error::InvalidTileParams {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind: TileParamsErrorKind::TileColsOutOfRange,
    }
}
noop_parsers! {
    /// Parses `tile_info()` (AV2 § 5.18.7.2).
    parse_tile_info(
        seq: &SequenceHeader,
        frame_size: FrameSize,
        frame_is_intra: bool,
        is_bridge: bool,
        tip_frame_as_output: bool,
    ) -> TileInfo => parse_tile_info_with_reader;
}
pub(crate) fn parse_tile_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> Result<TileInfo> {
    let (partition, tq, tile) = (&seq.partition, &seq.transform_quant_entropy, &seq.tile);
    sr.in_struct("tile_info", Some("5.18.7.2"), |sr| {
        let sb_size = partition.frame_sb_size(frame_is_intra);
        let (sb4x4, sb_shift) = (num_4x4_blocks_wide(sb_size), mi_width_log2(sb_size));
        let mi_cols = 2 * (frame_size.width.saturating_add(7) >> 3);
        let mi_rows = 2 * (frame_size.height.saturating_add(7) >> 3);
        let sb_cols = mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
        let sb_rows = mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;
        let seq_params = tile.params.as_ref();
        let eligible = match (!is_bridge && tile.seq_tile_info_present_flag, seq_params) {
            (false, _) => false,
            (true, None) => {
                return Err(Error::Unimplemented {
                    feature: "AV2-5.18.7-SEGMENTATION-TILING",
                });
            }
            (true, Some(sp)) if sp.uniform_spacing => {
                uniform_eligible(sp.tile_rows_log2, sb_rows)
                    && uniform_eligible(sp.tile_cols_log2, sb_cols)
            }
            (true, Some(sp)) => sp.sb_cols == sb_cols && sp.sb_rows == sb_rows,
        };
        let reuse_tile_info = if eligible {
            sr.read_flag_or(
                tile.allow_tile_info_change.unwrap_or(false),
                "reuse_tile_info",
                "!allow_tile_info_change",
                true,
            )?
        } else {
            sr.inferred_bool("reuse_tile_info", "!eligible", false);
            false
        };
        let seq_sb_size = partition.seq_sb_size();
        let mut explicit_tile_params = None;
        let (
            sb_col_starts,
            sb_row_starts,
            tile_cols,
            tile_rows,
            tile_cols_log2,
            tile_rows_log2,
            sb_shift2,
        ) = if reuse_tile_info {
            let sp = seq_params.ok_or(Error::Unimplemented {
                feature: "AV2-5.18.7-SEGMENTATION-TILING",
            })?;
            let (seq_sb_row_starts, seq_sb_col_starts): (&[u32], &[u32]) = if sp.uniform_spacing {
                (&[], &[])
            } else {
                (&tile.seq_sb_row_starts, &tile.seq_sb_col_starts)
            };
            let r = reuse_tile_params(ReuseTileParamsInput {
                uniform_spacing: sp.uniform_spacing,
                seq_sb_row_starts,
                seq_tile_rows: sp.tile_rows,
                seq_tile_rows_log2: sp.tile_rows_log2,
                seq_sb_col_starts,
                seq_tile_cols: sp.tile_cols,
                seq_tile_cols_log2: sp.tile_cols_log2,
                seq_sb_size,
                sb_size,
                mi_cols,
                mi_rows,
            });
            (
                r.sb_col_starts,
                r.sb_row_starts,
                r.tile_cols,
                r.tile_rows,
                r.tile_cols_log2,
                r.tile_rows_log2,
                r.sb_shift2,
            )
        } else {
            let l = parse_tile_layout_with_reader(
                sr,
                TileParamsInput {
                    frame_width: frame_size.width,
                    frame_height: frame_size.height,
                    uniform_sb_size: seq_sb_size,
                    sb_size,
                    is_bridge,
                    seq_tier: seq.general.seq_tier,
                    seq_level_idx: seq.general.seq_level_idx,
                },
            )?;
            explicit_tile_params = Some(l.params);
            (
                l.sb_col_starts,
                l.sb_row_starts,
                l.params.tile_cols,
                l.params.tile_rows,
                l.params.tile_cols_log2,
                l.params.tile_rows_log2,
                l.sb_shift2,
            )
        };
        let sb_shift2 = sb_shift2.min(31);
        let mut to_mi_starts = |sb_starts: &[u32], end: u32| -> Result<TileStarts> {
            let mut out = TileStarts::default();
            for v in sb_starts
                .iter()
                .map(|&s| s << sb_shift2)
                .chain(core::iter::once(end))
            {
                if out.push(v).is_none() {
                    let err = tile_starts_overflow(sr.reader());
                    return sr.fail_here(None, err);
                }
            }
            Ok(out)
        };
        let mi_col_starts = to_mi_starts(&sb_col_starts, mi_cols)?;
        let mi_row_starts = to_mi_starts(&sb_row_starts, mi_rows)?;
        let (context_update_tile_id, tile_size_bytes) =
            if (tile_cols > 1 || tile_rows > 1) && !is_bridge && !tip_frame_as_output {
                let ctx = if !tq.enable_avg_cdf || tq.avg_cdf_type == 0 {
                    sr.read_bits(
                        "context_update_tile_id",
                        u32::from(tile_rows_log2) + u32::from(tile_cols_log2),
                    )?
                } else {
                    sr.inferred_u64(
                        "context_update_tile_id",
                        "enable_avg_cdf && avg_cdf_type != 0",
                        0,
                    );
                    0
                };
                (ctx, Some(sr.read_bits("tile_size_bytes_minus_1", 2)? + 1))
            } else {
                let cond = "!(TileCols > 1 || TileRows > 1) || IsBridge || TipFrameAsOutput";
                sr.inferred_u64("context_update_tile_id", cond, 0);
                sr.absent("tile_size_bytes_minus_1", cond);
                (0, None)
            };
        Ok(TileInfo {
            reuse_tile_info,
            tile_cols,
            tile_rows,
            tile_cols_log2,
            tile_rows_log2,
            mi_col_starts,
            mi_row_starts,
            context_update_tile_id,
            tile_size_bytes,
            tile_params: explicit_tile_params,
        })
    })
}
/// Returns whether splitting `sb_num` superblocks into `1 << tile_log2` uniform tiles leaves every tile at least one superblock wide (AV2 § 5.18.7.2).
pub fn uniform_eligible(tile_log2: u8, sb_num: u32) -> bool {
    let shift = u32::from(tile_log2).min(64);
    let tile_num: i128 = 1 << shift;
    let tile_width = (i128::from(sb_num) + tile_num - 1) >> shift;
    let last_tile_width = i128::from(sb_num) - (tile_num - 1) * tile_width;
    tile_width >= 1 && last_tile_width >= 1
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    use crate::test_support::base_seq;
    fn uniform_2x2() -> TileParams {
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
    fn run(
        seq: &SequenceHeader,
        data: &[u8],
        w: u32,
        h: u32,
        bridge: bool,
        tip: bool,
    ) -> (Result<TileInfo>, u64) {
        let mut r = reader_at_zero(data);
        let res = parse_tile_info(&mut r, seq, FrameSize::new(w, h), true, bridge, tip);
        (res, r.consumed_bits())
    }
    fn seq_tile(present: bool, allow_change: bool, params: Option<TileParams>) -> SequenceHeader {
        let mut seq = base_seq();
        let t = &mut seq.tile;
        (
            t.seq_tile_info_present_flag,
            t.allow_tile_info_change,
            t.params,
        ) = (present, Some(allow_change), params);
        seq
    }
    #[test]
    fn tile_info_basic_and_reuse_cases() {
        let b1 = bits_bytes(|b| {
            b.bit(1);
        });
        let (res, used) = run(&base_seq(), &b1, 16, 8, false, false);
        let info = res.unwrap();
        assert_eq!(
            (
                info.reuse_tile_info,
                info.tile_cols,
                info.tile_rows,
                info.context_update_tile_id,
                info.tile_size_bytes,
                used
            ),
            (false, 1, 1, 0, None, 1)
        );
        assert_eq!(
            (info.mi_col_starts.as_ref(), info.mi_row_starts.as_ref()),
            (&[0u32, 4][..], &[0u32, 2][..])
        );
        let d = bits_bytes(|b| {
            tbits! { b; raw("1100"), f(1, 1), f(3, 2) }
        });
        let (i1, u1) = run(&base_seq(), &d, 256, 256, false, false);
        let i1 = i1.unwrap();
        assert_eq!(
            (
                i1.tile_cols,
                i1.tile_rows,
                i1.context_update_tile_id,
                i1.tile_size_bytes,
                u1
            ),
            (2, 1, 1, Some(4), 7)
        );
        let (tip, u2) = run(&base_seq(), &d, 256, 256, false, true);
        let tip = tip.unwrap();
        assert_eq!(
            (
                tip.tile_cols,
                tip.context_update_tile_id,
                tip.tile_size_bytes,
                u2
            ),
            (2, 0, None, 4)
        );
        let seq_allow = seq_tile(true, true, Some(uniform_2x2()));
        let (i2, u3) = run(
            &seq_allow,
            &bits_bytes(|b| {
                tbits! { b; bit(1), f(2, 2), f(1, 2) }
            }),
            256,
            256,
            false,
            false,
        );
        let i2 = i2.unwrap();
        assert_eq!(
            (
                i2.reuse_tile_info,
                i2.tile_cols,
                i2.tile_rows,
                i2.context_update_tile_id,
                i2.tile_size_bytes,
                u3
            ),
            (true, 2, 2, 2, Some(2), 5)
        );
        let (i3, u4) = run(
            &seq_tile(true, false, Some(uniform_2x2())),
            &bits_bytes(|b| {
                tbits! { b; f(0, 2), f(0, 2) }
            }),
            256,
            256,
            false,
            false,
        );
        let i3 = i3.unwrap();
        assert_eq!(
            (i3.reuse_tile_info, i3.tile_size_bytes, u4),
            (true, Some(1), 4)
        );
        let i4 = run(&seq_allow, &b1, 16, 8, false, false).0.unwrap();
        assert_eq!(
            (i4.reuse_tile_info, i4.tile_cols, i4.tile_rows),
            (false, 1, 1)
        );
        let (br, u5) = run(&seq_allow, &[], 256, 256, true, false);
        let br = br.unwrap();
        assert_eq!(
            (br.reuse_tile_info, br.tile_cols, br.tile_size_bytes, u5),
            (false, 1, None, 0)
        );
        let mut seq_avg = base_seq();
        let tq = &mut seq_avg.transform_quant_entropy;
        (tq.enable_avg_cdf, tq.avg_cdf_type) = (true, 1);
        let (i5, u6) = run(
            &seq_avg,
            &bits_bytes(|b| {
                tbits! { b; raw("1100"), f(2, 2) }
            }),
            256,
            256,
            false,
            false,
        );
        let i5 = i5.unwrap();
        assert_eq!(
            (
                i5.tile_cols,
                i5.context_update_tile_id,
                i5.tile_size_bytes,
                u6
            ),
            (2, 0, Some(3), 6)
        );
        for (l2, sb, exp) in [
            (0, 1, true),
            (1, 4, true),
            (1, 1, false),
            (2, 5, false),
            (0, 0, false),
            (255, 4, false),
        ] {
            assert_eq!(uniform_eligible(l2, sb), exp);
        }
    }
    #[test]
    fn non_uniform_reuse_and_error_cases() {
        let mut seq = seq_tile(
            true,
            false,
            Some(TileParams {
                uniform_spacing: false,
                ..uniform_2x2()
            }),
        );
        let t = &mut seq.tile;
        (t.seq_sb_col_starts, t.seq_sb_row_starts) =
            (std::sync::Arc::from([0, 2]), std::sync::Arc::from([0, 2]));
        let (res, used) = run(
            &seq,
            &bits_bytes(|b| {
                tbits! { b; f(2, 2), f(1, 2) }
            }),
            256,
            256,
            false,
            false,
        );
        let info = res.unwrap();
        assert_eq!(
            (
                info.reuse_tile_info,
                info.tile_cols,
                info.mi_col_starts.as_ref(),
                used
            ),
            (true, 2, &[0u32, 32, 64][..], 4)
        );
        assert!(matches!(
            run(&seq, &[], 256, 256, false, false).0,
            Err(Error::UnexpectedEof { .. })
        ));
        seq.tile.allow_tile_info_change = Some(true);
        let i = run(
            &seq,
            &bits_bytes(|b| {
                b.bit(1);
            }),
            16,
            8,
            false,
            false,
        )
        .0
        .unwrap();
        assert_eq!((i.reuse_tile_info, i.tile_cols), (false, 1));
        assert!(matches!(
            run(&seq_tile(true, false, None), &[], 16, 8, false, false).0,
            Err(Error::Unimplemented {
                feature: "AV2-5.18.7-SEGMENTATION-TILING"
            })
        ));
        for data in [&[][..], &bits_bytes(|b| b.raw("11010"))] {
            assert!(matches!(
                run(&base_seq(), data, 256, 256, false, false).0,
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::sequence::{LevelIdx, SequenceTileConfig, Tier};
    use crate::test_bits::reader_at_zero;
    use crate::test_support::base_seq;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_tile_info_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            p1 in (1u32..=65536, 1u32..=65536, any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>(), 0u8..3),
            p2 in (0u32..=64, 0u32..=64, 0u8..=8, 0u8..=8, 0u32..=2048, 0u32..=2048),
            p3 in (any::<bool>(), 0u8..=3, any::<bool>(), 0u8..=31, any::<bool>(), any::<bool>(), any::<bool>()),
            seq_sb_col_starts in proptest::collection::vec(0u32..=4096, 0..=64),
            seq_sb_row_starts in proptest::collection::vec(0u32..=4096, 0..=64),
        ) {
            let (w, h, present, allow_change, has_params, uniform, sb) = p1;
            let (tile_cols, tile_rows, tile_cols_log2, tile_rows_log2, sb_cols, sb_rows) = p2;
            let (enable_avg_cdf, avg_cdf_type, tier_high, level, is_intra, is_bridge, tip) = p3;
            let mut seq = base_seq();
            seq.general.seq_tier = if tier_high { Tier::High } else { Tier::Main };
            seq.general.seq_level_idx = LevelIdx::from_bits(level);
            let part = &mut seq.partition;
            (part.use_128x128_superblock, part.use_256x256_superblock) = (sb == 1, sb == 2);
            let tq = &mut seq.transform_quant_entropy;
            (tq.enable_avg_cdf, tq.avg_cdf_type) = (enable_avg_cdf, avg_cdf_type);
            seq.tile = SequenceTileConfig {
                seq_tile_info_present_flag: present,
                allow_tile_info_change: Some(allow_change),
                params: has_params.then_some(TileParams {
                    tile_cols, tile_rows, tile_cols_log2, tile_rows_log2, sb_cols, sb_rows,
                    uniform_spacing: uniform, covers_cols: true, covers_rows: true,
                }),
                seq_sb_col_starts: std::sync::Arc::from(seq_sb_col_starts),
                seq_sb_row_starts: std::sync::Arc::from(seq_sb_row_starts),
            };
            let _ = parse_tile_info(&mut reader_at_zero(&data), &seq, FrameSize::new(w, h), is_intra, is_bridge, tip);
        }
    }
}
