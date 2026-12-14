// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! High-level-syntax (HLS) OBU payload parsers beyond the sequence header: the Multi Stream Decoder Operation OBU (AV2 v1.0.0 § 5.6) and the Multi-Frame Header OBU (AV2 v1.0.0 § 5.7).

use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::sequence::{MAX_SEQ_NUM, ProfileIdc, SequenceHeaderId};
use crate::segment::{SegmentInfo, parse_seg_info_with_reader};
use crate::span::ByteOffset;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, TemporalLayerId};

/// `MAX_MFH_NUM` (AV2 v1.0.0 § 3): maximum number of multi-frame headers.
pub const MAX_MFH_NUM: u32 = 16;

/// A `cur_mfh_id` / `mfhId` multi-frame-header identifier (AV2 v1.0.0 § 5.7 / § 6.17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MfhId(u32);

impl MfhId {
    /// Wraps a raw `cur_mfh_id` / `mfhId` value as read from the bitstream.
    #[must_use]
    pub const fn from_raw(value: u32) -> Self {
        Self(value)
    }

    /// The `cur_mfh_id == 0` "reference a sequence header directly" value.
    #[must_use]
    pub const fn zero() -> Self {
        Self(0)
    }

    /// Returns the raw value.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Returns `true` if this is the `cur_mfh_id == 0` direct-reference value.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if the value can name a valid multi-frame header (`< MAX_MFH_NUM`; AV2 § 5.7).
    #[must_use]
    pub const fn in_range(self) -> bool {
        self.0 < MAX_MFH_NUM
    }
}

/// HLS availability record for a parsed multi-frame header OBU (AV2 v1.0.0 § 5.7 / § 7.3.8.7), consumed by the frame-header `cur_mfh_id` reference check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiFrameHeaderRecord {
    /// `mfhId = mfh_id_minus_1 + 1` (in range, `< MAX_MFH_NUM`).
    pub mfh_id: MfhId,
    /// `mfh_seq_header_id`: the sequence header this multi-frame header references.
    pub mfh_seq_header_id: SequenceHeaderId,
    /// `MfhTLayerId[mfhId]`: the multi-frame header OBU's `obu_tlayer_id`.
    pub mfh_tlayer_id: TemporalLayerId,
    /// `MfhMLayerId[mfhId]`: the multi-frame header OBU's `obu_mlayer_id`.
    pub mfh_mlayer_id: EmbeddedLayerId,
    /// `mfh_frame_size_present_flag` payload, when present (AV2 § 5.7). `None` is the omitted-size case: § 5.18.2 (:4101) infers the dimensions to the sequence maxima when this is absent, applied at § 5.18.4.1 consumption.
    pub mfh_frame_size: Option<MfhFrameSize>,
    /// `mfh_seg_info_present_flag` (AV2 § 5.7): gates the § 5.18.7.1 MFH arm.
    pub mfh_seg_info_present_flag: bool,
    /// `mfh_ext_seg_flag`, present when `mfh_seg_info_present_flag` (AV2 § 5.7); the § 5.18.7.1 `mfh_ext_seg_flag == enable_ext_seg` `haveSegParams` test.
    pub mfh_ext_seg_flag: Option<bool>,
    /// `mfh_allow_seg_info_change`, present when `mfh_seg_info_present_flag` (AV2 § 5.7); the § 5.18.7.1 `allowChange` input.
    pub mfh_allow_seg_info_change: Option<bool>,
    /// Parsed `seg_info(mfh_ext_seg_flag ? 16 : 8)` (`MfhFeatureEnabled[mfhId]` / `MfhFeatureData[mfhId]`, AV2 § 5.7 / § 5.4.9), present when `mfh_seg_info_present_flag`. Reused by the § 5.18.7.1 `reuse_seg_info` arm.
    pub mfh_segment_info: Option<SegmentInfo>,
    /// `mfh_deblocking_filter_update[mfhId]` (AV2 § 5.7): selects the § 5.18.5.2 `cur_mfh_id > 0` deblocking arm, where `apply_deblocking_filter` is copied from the MFH instead of read from the frame header.
    pub mfh_deblocking_filter_update: bool,
    /// `mfh_apply_deblocking_filter[mfhId][0..4]` (AV2 § 5.7): copied into `apply_deblocking_filter[i]` by § 5.18.5.2 (mirror :5951-5965) when `mfh_deblocking_filter_update` is set, gated by `NumPlanes`. All `false` when no update was signalled.
    pub mfh_apply_deblocking_filter: [bool; 4],
    /// Source byte offset of the multi-frame header OBU that produced this record.
    pub offset: ByteOffset,
}

impl MultiFrameHeaderRecord {
    /// Builds a minimal MFH record carrying no frame-size, segmentation, or deblocking overrides.
    #[must_use]
    pub const fn minimal(mfh_id: MfhId, mfh_seq_header_id: SequenceHeaderId) -> Self {
        Self {
            mfh_id,
            mfh_seq_header_id,
            mfh_tlayer_id: TemporalLayerId::BASE,
            mfh_mlayer_id: EmbeddedLayerId::BASE,
            mfh_frame_size: None,
            mfh_seg_info_present_flag: false,
            mfh_ext_seg_flag: None,
            mfh_allow_seg_info_change: None,
            mfh_segment_info: None,
            mfh_deblocking_filter_update: false,
            mfh_apply_deblocking_filter: [false; 4],
            offset: ByteOffset::new(0),
        }
    }

    /// Resolves `(FrameWidth, FrameHeight)` defaults for `cur_mfh_id > 0` (AV2 § 5.18.2 / § 5.18.4.1).
    #[inline]
    #[must_use]
    pub const fn default_dims(&self, seq: &crate::headers::sequence::SequenceHeader) -> (u32, u32) {
        match self.mfh_frame_size {
            Some(size) => (
                size.width_minus_1.saturating_add(1),
                size.height_minus_1.saturating_add(1),
            ),
            None => (
                seq.general.max_frame_width.get(),
                seq.general.max_frame_height.get(),
            ),
        }
    }

    /// Returns `(mfh_ext_seg_flag, mfh_allow_seg_info_change, mfh_segment_info)` when signalled.
    #[inline]
    #[must_use]
    pub const fn seg_info(&self) -> Option<(bool, bool, SegmentInfo)> {
        if !self.mfh_seg_info_present_flag {
            return None;
        }
        match (
            self.mfh_ext_seg_flag,
            self.mfh_allow_seg_info_change,
            self.mfh_segment_info,
        ) {
            (Some(ext), Some(allow), Some(info)) => Some((ext, allow, info)),
            _ => None,
        }
    }
}

const MAX_SUB_STREAMS: usize = 9;

/// One per-substream entry of `multistream_decoder_operation_obu()` (AV2 § 5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubStreamConfig {
    /// `sub_xlayer_id[i]`.
    pub sub_xlayer_id: u8,
    /// `sub_stream_max_profile[i]`.
    pub sub_stream_max_profile: u8,
    /// `sub_stream_max_level[i]`.
    pub sub_stream_max_level: u8,
    /// `sub_stream_max_tier[i]`.
    pub sub_stream_max_tier: u8,
}

impl SubStreamConfig {
    const ZERO: Self = Self {
        sub_xlayer_id: 0,
        sub_stream_max_profile: 0,
        sub_stream_max_level: 0,
        sub_stream_max_tier: 0,
    };
}

/// Parsed `multistream_decoder_operation_obu()` (AV2 v1.0.0 § 5.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultistreamDecoderOperation {
    /// `num_streams_minus_2` (`f(3)`). Conformance requires this to be `<= 2`.
    pub num_streams_minus_2: u8,
    /// `multistream_profile_idc` (Annex A Table A.1 value space, shared with `seq_profile_idc`).
    pub multistream_profile_idc: ProfileIdc,
    /// `multistream_level_idx`.
    pub multistream_level_idx: u8,
    /// `multistream_tier`.
    pub multistream_tier: u8,
    /// `multistream_even_allocation_flag`.
    pub multistream_even_allocation_flag: bool,
    /// `multistream_large_picture_idc`, present when allocation is not even.
    pub multistream_large_picture_idc: Option<u8>,
    /// Number of valid entries in [`MultistreamDecoderOperation::sub_streams`].
    pub sub_stream_count: u8,
    /// Per-substream entries (`num_streams_minus_2 + 2` of them).
    pub sub_streams: [SubStreamConfig; MAX_SUB_STREAMS],
    /// `multistream_doh_constraint_flag`.
    pub multistream_doh_constraint_flag: bool,
}

impl MultistreamDecoderOperation {
    /// Returns the number of independent streams (`num_streams_minus_2 + 2`).
    #[must_use]
    pub const fn num_streams(&self) -> u32 {
        self.num_streams_minus_2 as u32 + 2
    }

    /// Returns the parsed sub-stream entries.
    #[must_use]
    pub fn sub_streams(&self) -> &[SubStreamConfig] {
        &self.sub_streams[..self.sub_stream_count as usize]
    }
}

/// Parses `multistream_decoder_operation_obu()` (AV2 v1.0.0 § 5.6).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_msdo(reader: &mut BitReader<'_>) -> Result<MultistreamDecoderOperation> {
    SyntaxReader::with_noop(reader, |sr| parse_msdo_with_reader(sr))
}

pub(crate) fn parse_msdo_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MultistreamDecoderOperation> {
    sr.in_struct("multistream_decoder_operation_obu", Some("5.6"), |sr| {
        let num_streams_minus_2 = sr.read_bits_u8("num_streams_minus_2", 3)?;
        let multistream_profile_idc =
            ProfileIdc::from_bits(sr.read_bits_u8("multistream_profile_idc", 5)?);
        let multistream_level_idx = sr.read_bits_u8("multistream_level_idx", 5)?;
        let multistream_tier = sr.read_bits_u8("multistream_tier", 1)?;
        let multistream_even_allocation_flag = sr.read_flag("multistream_even_allocation_flag")?;
        let multistream_large_picture_idc = sr.read_opt_bits_u8(
            !multistream_even_allocation_flag,
            "multistream_large_picture_idc",
            3,
            "multistream_even_allocation_flag",
        )?;
        let mut sub_streams = [SubStreamConfig::ZERO; MAX_SUB_STREAMS];
        let count = usize::from(num_streams_minus_2) + 2;
        for (i, entry) in sub_streams.iter_mut().take(count).enumerate() {
            *entry = sr.in_loop_item("i", i, |sr| {
                Ok(SubStreamConfig {
                    sub_xlayer_id: sr.read_bits_u8("sub_xlayer_id", 5)?,
                    sub_stream_max_profile: sr.read_bits_u8("sub_stream_max_profile", 5)?,
                    sub_stream_max_level: sr.read_bits_u8("sub_stream_max_level", 5)?,
                    sub_stream_max_tier: sr.read_bits_u8("sub_stream_max_tier", 1)?,
                })
            })?;
        }
        let multistream_doh_constraint_flag = sr.read_flag("multistream_doh_constraint_flag")?;
        Ok(MultistreamDecoderOperation {
            num_streams_minus_2,
            multistream_profile_idc,
            multistream_level_idx,
            multistream_tier,
            multistream_even_allocation_flag,
            multistream_large_picture_idc,
            sub_stream_count: count as u8,
            sub_streams,
            multistream_doh_constraint_flag,
        })
    })
}

/// `mfh_frame_size_present_flag` payload of `multi_frame_header_obu()` (AV2 § 5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MfhFrameSize {
    /// `mfh_frame_width_bits_minus_1 + 1`.
    pub width_bits: u8,
    /// `mfh_frame_height_bits_minus_1 + 1`.
    pub height_bits: u8,
    /// `mfh_frame_width_minus_1`.
    pub width_minus_1: u32,
    /// `mfh_frame_height_minus_1`.
    pub height_minus_1: u32,
}

/// Parsed `multi_frame_header_obu()` syntax (AV2 v1.0.0 § 5.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MultiFrameHeader {
    /// `mfh_seq_header_id`.
    pub mfh_seq_header_id: u32,
    /// `mfh_id_minus_1` (`mfhId = mfh_id_minus_1 + 1`).
    pub mfh_id_minus_1: u32,
    /// `mfh_frame_size_present_flag` payload, when present.
    pub mfh_frame_size: Option<MfhFrameSize>,
    /// `mfh_deblocking_filter_update`.
    pub mfh_deblocking_filter_update: bool,
    /// `mfh_apply_deblocking_filter[0..4]` (all `false` unless an update was signalled).
    pub mfh_apply_deblocking_filter: [bool; 4],
    /// `mfh_seg_info_present_flag`.
    pub mfh_seg_info_present_flag: bool,
    /// `mfh_ext_seg_flag`, present when segment info is signalled.
    pub mfh_ext_seg_flag: Option<bool>,
    /// `mfh_allow_seg_info_change`, present when segment info is signalled.
    pub mfh_allow_seg_info_change: Option<bool>,
    /// Parsed `seg_info(mfh_ext_seg_flag ? 16 : 8)` (§ 5.4.9), present when segment info is signalled.
    pub segment_info: Option<SegmentInfo>,
}

impl MultiFrameHeader {
    /// Returns `mfhId = mfh_id_minus_1 + 1`.
    #[must_use]
    pub const fn mfh_id(&self) -> u64 {
        self.mfh_id_minus_1 as u64 + 1
    }

    /// Returns `true` if `mfh_seq_header_id` is within `MAX_SEQ_NUM` (AV2 § 6.4.1).
    #[must_use]
    pub const fn seq_header_id_in_range(&self) -> bool {
        self.mfh_seq_header_id < MAX_SEQ_NUM
    }

    /// Returns `true` if `mfhId` is within `MAX_MFH_NUM` (AV2 § 5.7).
    #[must_use]
    pub const fn mfh_id_in_range(&self) -> bool {
        self.mfh_id() < MAX_MFH_NUM as u64
    }
}

/// Parses `multi_frame_header_obu()` syntax in full (AV2 § 5.7), including `seg_info(mfh_ext_seg_flag ? 16 : 8)` (§ 5.4.9) when `mfh_seg_info_present_flag` is set.
///
/// # Errors
/// Returns descriptor errors or [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) if the payload ends mid-field.
pub fn parse_multi_frame_header(reader: &mut BitReader<'_>) -> Result<MultiFrameHeader> {
    SyntaxReader::with_noop(reader, |sr| parse_multi_frame_header_with_reader(sr))
}

pub(crate) fn parse_multi_frame_header_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MultiFrameHeader> {
    sr.in_struct("multi_frame_header_obu", Some("5.7"), |sr| {
        let mfh_seq_header_id = sr.read_uvlc("mfh_seq_header_id")?;
        let mfh_id_minus_1 = sr.read_uvlc("mfh_id_minus_1")?;
        let mfh_frame_size_present_flag = sr.read_flag("mfh_frame_size_present_flag")?;
        let mfh_frame_size = if mfh_frame_size_present_flag {
            let width_bits = sr.read_bits_u8("mfh_frame_width_bits_minus_1", 4)? + 1;
            let height_bits = sr.read_bits_u8("mfh_frame_height_bits_minus_1", 4)? + 1;
            let width_minus_1 = sr.read_bits("mfh_frame_width_minus_1", u32::from(width_bits))?;
            let height_minus_1 =
                sr.read_bits("mfh_frame_height_minus_1", u32::from(height_bits))?;
            Some(MfhFrameSize {
                width_bits,
                height_bits,
                width_minus_1,
                height_minus_1,
            })
        } else {
            sr.absents(
                "!mfh_frame_size_present_flag",
                &[
                    "mfh_frame_width_bits_minus_1",
                    "mfh_frame_height_bits_minus_1",
                    "mfh_frame_width_minus_1",
                    "mfh_frame_height_minus_1",
                ],
            );
            None
        };
        let mfh_deblocking_filter_update = sr.read_flag("mfh_deblocking_filter_update")?;
        let mut mfh_apply_deblocking_filter = [false; 4];
        for (i, flag) in mfh_apply_deblocking_filter.iter_mut().enumerate() {
            *flag = sr.in_loop_item("i", i, |sr| {
                sr.read_flag_or(
                    mfh_deblocking_filter_update,
                    "mfh_apply_deblocking_filter",
                    "!mfh_deblocking_filter_update",
                    false,
                )
            })?;
        }
        let mfh_seg_info_present_flag = sr.read_flag("mfh_seg_info_present_flag")?;
        let (mfh_ext_seg_flag, mfh_allow_seg_info_change, segment_info) =
            if mfh_seg_info_present_flag {
                let ext_seg = sr.read_flag("mfh_ext_seg_flag")?;
                let allow_change = sr.read_flag("mfh_allow_seg_info_change")?;
                let info = parse_seg_info_with_reader(sr, if ext_seg { 16 } else { 8 })?;
                (Some(ext_seg), Some(allow_change), Some(info))
            } else {
                sr.absents(
                    "!mfh_seg_info_present_flag",
                    &["mfh_ext_seg_flag", "mfh_allow_seg_info_change"],
                );
                (None, None, None)
            };
        Ok(MultiFrameHeader {
            mfh_seq_header_id,
            mfh_id_minus_1,
            mfh_frame_size,
            mfh_deblocking_filter_update,
            mfh_apply_deblocking_filter,
            mfh_seg_info_present_flag,
            mfh_ext_seg_flag,
            mfh_allow_seg_info_change,
            segment_info,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{Bits, parse_bits, reader_at_zero, tbits};
    use crate::types::ExtendedLayerId;

    fn msdo_bits(num_streams_minus_2: u32) -> Bits {
        let mut b = Bits::default();
        tbits! { b; f(num_streams_minus_2, 3), f(0, 5), f(0, 5), raw("01") }
        for i in 0..(num_streams_minus_2 + 2) {
            tbits! { b; f(i & 0x1F, 5), f(0, 5), f(0, 5), bit(0) }
        }
        b.bit(0);
        b
    }

    #[test]
    fn msdo_allocation_combines_native_and_aggregate_levels_by_xlayer() {
        let mut msdo = parse_msdo(&mut reader_at_zero(&msdo_bits(0).into_bytes())).unwrap();
        let (large, small) = (
            ExtendedLayerId::from_bits(11),
            ExtendedLayerId::from_bits(3),
        );
        msdo.sub_streams[0].sub_xlayer_id = small.get();
        msdo.sub_streams[1].sub_xlayer_id = large.get();
        for level in 0..=4 {
            msdo.multistream_level_idx = level;
            let e = msdo.frame_level_limits(21, small).unwrap();
            assert_eq!(
                (
                    e.max_width,
                    e.max_height,
                    e.max_tile_cols,
                    e.max_header_rate,
                    e.max_pic_size,
                    e.max_tiles
                ),
                (
                    576,
                    960,
                    4,
                    132,
                    552_960,
                    [2, 2, 4, 4, 8][usize::from(level)]
                ),
            );
        }
        msdo.multistream_even_allocation_flag = false;
        msdo.multistream_large_picture_idc = Some(1);
        let full = msdo.frame_level_limits(21, large).unwrap();
        assert_eq!(
            (
                full.max_width,
                full.max_height,
                full.max_tiles,
                full.max_tile_cols
            ),
            (896, 1600, 21, 7)
        );
        let red = msdo.frame_level_limits(21, small).unwrap();
        assert_eq!(
            (
                red.max_width,
                red.max_height,
                red.max_tiles,
                red.max_tile_cols
            ),
            (384, 640, 3, 3)
        );
        let nat = msdo.frame_level_limits(0, large).unwrap();
        assert_eq!(
            (
                nat.max_pic_size,
                nat.max_width,
                nat.max_height,
                nat.max_tiles
            ),
            (147_456, 640, 640, 8)
        );
        assert!(msdo.frame_level_limits(31, large).is_none());
        msdo.multistream_level_idx = 31;
        assert_eq!(
            msdo.frame_level_limits(4, large),
            crate::level::level_limits(4)
        );
    }

    #[test]
    fn msdo_and_mfh_parsing_cases() {
        let m0 = parse_msdo(&mut reader_at_zero(&msdo_bits(0).into_bytes())).unwrap();
        assert_eq!(
            (
                m0.num_streams_minus_2,
                m0.num_streams(),
                m0.sub_streams().len(),
                m0.multistream_even_allocation_flag,
                m0.multistream_large_picture_idc
            ),
            (0, 2, 2, true, None)
        );

        let m_uneven = parse_bits(
            |b| {
                tbits! { b; f(1, 3), f(2, 5), f(4, 5), raw("10"), f(5, 3) }
                for _ in 0..3 {
                    tbits! { b; f(0, 5), f(0, 5), f(0, 5), bit(0) }
                }
                b.bit(1);
            },
            parse_msdo,
        )
        .unwrap();
        assert_eq!(
            (
                m_uneven.num_streams(),
                m_uneven.multistream_large_picture_idc,
                m_uneven.multistream_tier,
                m_uneven.multistream_doh_constraint_flag
            ),
            (3, Some(5), 1, true)
        );

        let m7 = parse_msdo(&mut reader_at_zero(&msdo_bits(5).into_bytes())).unwrap();
        assert_eq!(
            (
                m7.num_streams_minus_2,
                m7.num_streams(),
                m7.sub_streams().len()
            ),
            (5, 7, 7)
        );
        assert!(matches!(
            parse_msdo(&mut reader_at_zero(&[])),
            Err(Error::UnexpectedEof { .. })
        ));

        let mfh = parse_bits(
            |b| {
                tbits! { b; uvlc(0), uvlc(0), raw("000") }
            },
            parse_multi_frame_header,
        )
        .unwrap();
        assert_eq!(
            (
                mfh.mfh_seq_header_id,
                mfh.mfh_id(),
                mfh.seq_header_id_in_range(),
                mfh.mfh_id_in_range(),
                mfh.mfh_deblocking_filter_update
            ),
            (0, 1, true, true, false)
        );
        assert!(mfh.mfh_frame_size.is_none() && mfh.segment_info.is_none());

        let mfh = parse_bits(|b| { tbits! { b; uvlc(3), uvlc(2), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("110100") } }, parse_multi_frame_header).unwrap();
        let sz = mfh.mfh_frame_size.unwrap();
        assert_eq!(
            (
                mfh.mfh_seq_header_id,
                mfh.mfh_id(),
                sz.width_minus_1,
                sz.height_minus_1,
                mfh.mfh_apply_deblocking_filter
            ),
            (3, 3, 15, 7, [true, false, true, false])
        );
        assert!(mfh.segment_info.is_none());

        for (raw, ext, allow, count) in [("00101", false, true, 8u8), ("00110", true, false, 16)] {
            let mfh = parse_bits(
                |b| {
                    tbits! { b; uvlc(0), uvlc(0), raw(raw) }
                    for _ in 0..(usize::from(count) * 3) {
                        b.bit(0);
                    }
                },
                parse_multi_frame_header,
            )
            .unwrap();
            assert_eq!(
                (
                    mfh.mfh_seg_info_present_flag,
                    mfh.mfh_ext_seg_flag,
                    mfh.mfh_allow_seg_info_change,
                    mfh.segment_info.unwrap().num_segments
                ),
                (true, Some(ext), Some(allow), count)
            );
        }

        let oor = parse_bits(
            |b| {
                tbits! { b; uvlc(16), uvlc(16), raw("000") }
            },
            parse_multi_frame_header,
        )
        .unwrap();
        assert!(!oor.seq_header_id_in_range() && !oor.mfh_id_in_range());
        assert!(
            MfhId::zero().is_zero()
                && MfhId::zero().in_range()
                && MfhId::from_raw(3).get() == 3
                && !MfhId::from_raw(3).is_zero()
        );
        assert!(
            MfhId::from_raw(MAX_MFH_NUM - 1).in_range() && !MfhId::from_raw(MAX_MFH_NUM).in_range()
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn hls_parsers_never_panic(data in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = parse_msdo(&mut reader_at_zero(&data));
            let _ = parse_multi_frame_header(&mut reader_at_zero(&data));
        }
    }
}
