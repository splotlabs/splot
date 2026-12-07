// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-header tile info (AV2 v1.0.0 § 5.18.7.2).

use crate::bitio::BitReader;
use crate::error::{Error, Result};
use crate::headers::sequence::SequenceHeader;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tile::{
    ReuseTileParamsInput, TileParams, TileParamsInput, mi_width_log2, num_4x4_blocks_wide,
    parse_tile_layout_with_reader, reuse_tile_params,
};

use super::size::FrameSize;

/// Parsed `tile_info()` (AV2 v1.0.0 § 5.18.7.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-2`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TileInfo {
    /// `reuse_tile_info` (read when eligible and `allow_tile_info_change`, else
    /// inferred per § 5.18.7.2).
    pub reuse_tile_info: bool,
    /// `TileCols`.
    pub tile_cols: u32,
    /// `TileRows`.
    pub tile_rows: u32,
    /// `TileColsLog2`.
    pub tile_cols_log2: u8,
    /// `TileRowsLog2`.
    pub tile_rows_log2: u8,
    /// `MiColStarts[0..=TileCols]` (`sbColStarts[i] << sbShift2`, with
    /// `MiColStarts[TileCols] = MiCols`).
    pub mi_col_starts: crate::tile::TileStarts,
    /// `MiRowStarts[0..=TileRows]` (`sbRowStarts[i] << sbShift2`, with
    /// `MiRowStarts[TileRows] = MiRows`).
    pub mi_row_starts: crate::tile::TileStarts,
    /// `context_update_tile_id` (read only for a multi-tile, non-bridge,
    /// non-TIP-as-output layout when `!enable_avg_cdf || !avg_cdf_type`; else `0`).
    pub context_update_tile_id: u32,
    /// `TileSizeBytes = tile_size_bytes_minus_1 + 1`, present only when the
    /// multi-tile condition of § 5.18.7.2 read it.
    pub tile_size_bytes: Option<u32>,
    /// The full [`TileParams`] the explicit `tile_params()` branch (§ 5.18.7.3, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-3`) derived, surfaced for the writer (the byte-exact inverse re-runs that derivation, which needs the `uniform_spacing` flag and the superblock grid that the other [`TileInfo`] fields discard). `Some` on the explicit branch; `None` on the reuse branch (which writes no `tile_params()` bits — the layout is recomputed from the stored sequence layout).
    pub tile_params: Option<TileParams>,
}

/// More tile starts than AV2 allows for one axis.
fn tile_starts_overflow(reader: &BitReader<'_>) -> Error {
    Error::InvalidTileParams {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind: crate::error::TileParamsErrorKind::TileColsOutOfRange,
    }
}

/// Parses `tile_info()` (AV2 v1.0.0 § 5.18.7.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof), [`Error::InvalidTileParams`](crate::error::Error::InvalidTileParams), or [`Error::Unimplemented`](crate::error::Error::Unimplemented) on missing/reserved sequence state.
pub fn parse_tile_info(
    reader: &mut BitReader<'_>,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> Result<TileInfo> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_tile_info_with_reader(
            sr,
            seq,
            frame_size,
            frame_is_intra,
            is_bridge,
            tip_frame_as_output,
        )
    })
}

pub(crate) fn parse_tile_info_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq: &SequenceHeader,
    frame_size: FrameSize,
    frame_is_intra: bool,
    is_bridge: bool,
    tip_frame_as_output: bool,
) -> Result<TileInfo> {
    let (Some(partition), Some(tq), Some(tile)) = (
        seq.partition.as_ref(),
        seq.transform_quant_entropy.as_ref(),
        seq.tile.as_ref(),
    ) else {
        return Err(Error::Unimplemented {
            feature: "AV2-5.18.7-SEGMENTATION-TILING",
        });
    };
    sr.in_struct("tile_info", Some("5.18.7.2"), |sr| {
        let sb_size = partition.frame_sb_size(frame_is_intra);
        let sb4x4 = num_4x4_blocks_wide(sb_size);
        let sb_shift = mi_width_log2(sb_size);
        let mi_cols = 2 * (frame_size.width.saturating_add(7) >> 3);
        let mi_rows = 2 * (frame_size.height.saturating_add(7) >> 3);
        let sb_cols = mi_cols.saturating_add(sb4x4 - 1) >> sb_shift;
        let sb_rows = mi_rows.saturating_add(sb4x4 - 1) >> sb_shift;

        let have_tile_params = !is_bridge && tile.seq_tile_info_present_flag;
        let seq_params = tile.params.as_ref();

        let eligible = match (have_tile_params, seq_params) {
            (false, _) => false,
            (true, None) => {
                return Err(Error::Unimplemented {
                    feature: "AV2-5.18.7-SEGMENTATION-TILING",
                });
            }
            (true, Some(sp)) => {
                if sp.uniform_spacing {
                    uniform_eligible(sp.tile_rows_log2, sb_rows)
                        && uniform_eligible(sp.tile_cols_log2, sb_cols)
                } else {
                    sp.sb_cols == sb_cols && sp.sb_rows == sb_rows
                }
            }
        };

        let reuse_tile_info = if eligible {
            if tile.allow_tile_info_change.unwrap_or(false) {
                sr.read_flag("reuse_tile_info")?
            } else {
                sr.inferred_bool("reuse_tile_info", "!allow_tile_info_change", true);
                true
            }
        } else {
            sr.inferred_bool("reuse_tile_info", "!eligible", false);
            false
        };

        let seq_sb_size = partition.seq_sb_size();

        let mut explicit_tile_params: Option<TileParams> = None;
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
            let reused = reuse_tile_params(ReuseTileParamsInput {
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
                reused.sb_col_starts,
                reused.sb_row_starts,
                reused.tile_cols,
                reused.tile_rows,
                reused.tile_cols_log2,
                reused.tile_rows_log2,
                reused.sb_shift2,
            )
        } else {
            let layout = parse_tile_layout_with_reader(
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
            explicit_tile_params = Some(layout.params);
            (
                layout.sb_col_starts,
                layout.sb_row_starts,
                layout.params.tile_cols,
                layout.params.tile_rows,
                layout.params.tile_cols_log2,
                layout.params.tile_rows_log2,
                layout.sb_shift2,
            )
        };

        let sb_shift2 = sb_shift2.min(31);
        let mut mi_col_starts = crate::tile::TileStarts::default();
        for &start in &sb_col_starts {
            if mi_col_starts.push(start << sb_shift2).is_none() {
                let err = tile_starts_overflow(sr.reader());
                return sr.fail(sr.rel_bit(), None, err);
            }
        }
        if mi_col_starts.push(mi_cols).is_none() {
            let err = tile_starts_overflow(sr.reader());
            return sr.fail(sr.rel_bit(), None, err);
        }
        let mut mi_row_starts = crate::tile::TileStarts::default();
        for &start in &sb_row_starts {
            if mi_row_starts.push(start << sb_shift2).is_none() {
                let err = tile_starts_overflow(sr.reader());
                return sr.fail(sr.rel_bit(), None, err);
            }
        }
        if mi_row_starts.push(mi_rows).is_none() {
            let err = tile_starts_overflow(sr.reader());
            return sr.fail(sr.rel_bit(), None, err);
        }

        let (context_update_tile_id, tile_size_bytes) =
            if (tile_cols > 1 || tile_rows > 1) && !is_bridge && !tip_frame_as_output {
                let context_update_tile_id = if !tq.enable_avg_cdf || tq.avg_cdf_type == 0 {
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
                let tile_size_bytes_minus_1 = sr.read_bits("tile_size_bytes_minus_1", 2)?;
                (context_update_tile_id, Some(tile_size_bytes_minus_1 + 1))
            } else {
                sr.inferred_u64(
                    "context_update_tile_id",
                    "!(TileCols > 1 || TileRows > 1) || IsBridge || TipFrameAsOutput",
                    0,
                );
                sr.absent(
                    "tile_size_bytes_minus_1",
                    "!(TileCols > 1 || TileRows > 1) || IsBridge || TipFrameAsOutput",
                );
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

/// `uniform_eligible(tileLog2, sbNum)` (AV2 v1.0.0 § 5.18.7.2, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-7-2`): whether splitting `sbNum` superblocks into `1 << tileLog2` uniform tiles leaves every tile (in particular the last) at least one superblock wide.
pub fn uniform_eligible(tile_log2: u8, sb_num: u32) -> bool {
    let tile_log2 = u32::from(tile_log2).min(64);
    let tile_num: i128 = 1 << tile_log2;
    let tile_width = (i128::from(sb_num) + tile_num - 1) >> tile_log2;
    let last_tile_width = i128::from(sb_num) - (tile_num - 1) * tile_width;
    tile_width >= 1 && last_tile_width >= 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use crate::test_support::base_seq;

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

    fn parse(seq: &SequenceHeader, data: &[u8], frame: FrameSize) -> Result<TileInfo> {
        let mut reader = BitReader::new(data, ByteOffset::new(0));
        parse_tile_info(&mut reader, seq, frame, true, false, false)
    }

    fn seq_with_tile(
        present: bool,
        allow_change: bool,
        params: Option<TileParams>,
    ) -> SequenceHeader {
        let mut seq = base_seq();
        let tile = seq.tile.as_mut().unwrap();
        tile.seq_tile_info_present_flag = present;
        tile.allow_tile_info_change = Some(allow_change);
        tile.params = params;
        seq
    }

    #[test]
    fn tile_info_basic_and_reuse_cases() {
        let mut b = Bits::default();
        b.bit(1);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info = parse_tile_info(
            &mut r,
            &base_seq(),
            FrameSize::new(16, 8),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(!info.reuse_tile_info && info.tile_cols == 1 && info.tile_rows == 1);
        assert_eq!(
            (info.mi_col_starts.as_ref(), info.mi_row_starts.as_ref()),
            ([0, 4].as_slice(), [0, 2].as_slice())
        );
        assert_eq!(
            (
                info.context_update_tile_id,
                info.tile_size_bytes,
                r.consumed_bits()
            ),
            (0, None, 1)
        );

        let mut b = Bits::default();
        b.bit(1);
        b.bit(1);
        b.bit(0);
        b.bit(0);
        b.f(1, 1);
        b.f(3, 2);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info = parse_tile_info(
            &mut r,
            &base_seq(),
            FrameSize::new(256, 256),
            true,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            (
                info.tile_cols,
                info.tile_rows,
                info.context_update_tile_id,
                info.tile_size_bytes,
                r.consumed_bits()
            ),
            (2, 1, 1, Some(4), 7)
        );
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let tip = parse_tile_info(
            &mut r,
            &base_seq(),
            FrameSize::new(256, 256),
            true,
            false,
            true,
        )
        .unwrap();
        assert_eq!(
            (
                tip.tile_cols,
                tip.context_update_tile_id,
                tip.tile_size_bytes,
                r.consumed_bits()
            ),
            (2, 0, None, 4)
        );

        let seq_allow = seq_with_tile(true, true, Some(uniform_2x2_seq_params()));
        let mut b = Bits::default();
        b.bit(1);
        b.f(2, 2);
        b.f(1, 2);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info = parse_tile_info(
            &mut r,
            &seq_allow,
            FrameSize::new(256, 256),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(
            info.reuse_tile_info
                && info.tile_cols == 2
                && info.tile_rows == 2
                && info.context_update_tile_id == 2
                && info.tile_size_bytes == Some(2)
                && r.consumed_bits() == 5
        );

        let seq_fixed = seq_with_tile(true, false, Some(uniform_2x2_seq_params()));
        let mut b = Bits::default();
        b.f(0, 2);
        b.f(0, 2);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info = parse_tile_info(
            &mut r,
            &seq_fixed,
            FrameSize::new(256, 256),
            true,
            false,
            false,
        )
        .unwrap();
        assert!(info.reuse_tile_info && info.tile_size_bytes == Some(1) && r.consumed_bits() == 4);

        let mut b = Bits::default();
        b.bit(1);
        let info = parse(&seq_allow, &b.into_bytes(), FrameSize::new(16, 8)).unwrap();
        assert!(!info.reuse_tile_info && info.tile_cols == 1 && info.tile_rows == 1);

        let mut r = BitReader::new(&[], ByteOffset::new(0));
        let br = parse_tile_info(
            &mut r,
            &seq_allow,
            FrameSize::new(256, 256),
            true,
            true,
            false,
        )
        .unwrap();
        assert!(
            !br.reuse_tile_info
                && br.tile_cols == 1
                && br.tile_size_bytes.is_none()
                && r.consumed_bits() == 0
        );

        let mut seq_avg = base_seq();
        let tq = seq_avg.transform_quant_entropy.as_mut().unwrap();
        tq.enable_avg_cdf = true;
        tq.avg_cdf_type = 1;
        let mut b = Bits::default();
        b.bit(1);
        b.bit(1);
        b.bit(0);
        b.bit(0);
        b.f(2, 2);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info = parse_tile_info(
            &mut r,
            &seq_avg,
            FrameSize::new(256, 256),
            true,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            (
                info.tile_cols,
                info.context_update_tile_id,
                info.tile_size_bytes,
                r.consumed_bits()
            ),
            (2, 0, Some(3), 6)
        );
    }

    #[test]
    fn non_uniform_reuse_and_error_cases() {
        let mut params = uniform_2x2_seq_params();
        params.uniform_spacing = false;
        let mut seq = seq_with_tile(true, false, Some(params));
        seq.tile.as_mut().unwrap().seq_sb_col_starts = std::sync::Arc::from(vec![0, 2]);
        seq.tile.as_mut().unwrap().seq_sb_row_starts = std::sync::Arc::from(vec![0, 2]);
        let mut b = Bits::default();
        b.f(2, 2);
        b.f(1, 2);
        let d = b.into_bytes();
        let mut r = BitReader::new(&d, ByteOffset::new(0));
        let info =
            parse_tile_info(&mut r, &seq, FrameSize::new(256, 256), true, false, false).unwrap();
        assert!(
            info.reuse_tile_info
                && info.tile_cols == 2
                && info.mi_col_starts.as_ref() == [0, 32, 64]
                && r.consumed_bits() == 4
        );
        assert!(matches!(
            parse(&seq, &[], FrameSize::new(256, 256)),
            Err(Error::UnexpectedEof { .. })
        ));

        seq.tile.as_mut().unwrap().allow_tile_info_change = Some(true);
        let mut b = Bits::default();
        b.bit(1);
        let info = parse(&seq, &b.into_bytes(), FrameSize::new(16, 8)).unwrap();
        assert!(!info.reuse_tile_info && info.tile_cols == 1);

        let missing = seq_with_tile(true, false, None);
        assert!(matches!(
            parse(&missing, &[], FrameSize::new(16, 8)),
            Err(Error::Unimplemented {
                feature: "AV2-5.18.7-SEGMENTATION-TILING"
            })
        ));
        assert!(matches!(
            parse(&base_seq(), &[], FrameSize::new(256, 256)),
            Err(Error::UnexpectedEof { .. })
        ));
        let mut b = Bits::default();
        b.bit(1);
        b.bit(1);
        b.bit(0);
        b.bit(1);
        b.bit(0);
        assert!(matches!(
            parse(&base_seq(), &b.into_bytes(), FrameSize::new(256, 256)),
            Err(Error::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn uniform_eligible_matches_spec_formula() {
        assert!(uniform_eligible(0, 1) && uniform_eligible(1, 4));
        assert!(
            !uniform_eligible(1, 1)
                && !uniform_eligible(2, 5)
                && !uniform_eligible(0, 0)
                && !uniform_eligible(255, 4)
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::headers::sequence::{LevelIdx, SequenceTileConfig, Tier};
    use crate::span::ByteOffset;
    use crate::test_support::base_seq;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn parse_tile_info_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            frame_width in 1u32..=65536,
            frame_height in 1u32..=65536,
            present in any::<bool>(),
            allow_change in any::<bool>(),
            has_params in any::<bool>(),
            uniform in any::<bool>(),
            tile_cols in 0u32..=64,
            tile_rows in 0u32..=64,
            tile_cols_log2 in 0u8..=8,
            tile_rows_log2 in 0u8..=8,
            seq_sb_cols in 0u32..=2048,
            seq_sb_rows in 0u32..=2048,
            sb in 0u8..3,
            enable_avg_cdf in any::<bool>(),
            avg_cdf_type in 0u8..=3,
            tier_high in any::<bool>(),
            level in 0u8..=31,
            frame_is_intra in any::<bool>(),
            is_bridge in any::<bool>(),
            tip_frame_as_output in any::<bool>(),
            seq_sb_col_starts in proptest::collection::vec(0u32..=4096, 0..=64),
            seq_sb_row_starts in proptest::collection::vec(0u32..=4096, 0..=64),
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
                    tile_cols, tile_rows, tile_cols_log2, tile_rows_log2,
                    sb_cols: seq_sb_cols, sb_rows: seq_sb_rows,
                    uniform_spacing: uniform, covers_cols: true, covers_rows: true,
                }),
                seq_sb_col_starts: std::sync::Arc::from(seq_sb_col_starts),
                seq_sb_row_starts: std::sync::Arc::from(seq_sb_row_starts),
            });
            let mut reader = BitReader::new(&data, ByteOffset::new(0));
            let _ = parse_tile_info(
                &mut reader, &seq, FrameSize::new(frame_width, frame_height),
                frame_is_intra, is_bridge, tip_frame_as_output,
            );
        }
    }
}
