// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! HLS OBU payload parsers: MSDO (§ 5.6) and Multi-Frame Header (§ 5.7).

use crate::error::Result;
use crate::headers::sequence::{MAX_SEQ_NUM, ProfileIdc, SequenceHeaderId};
use crate::segment::{SegmentInfo, parse_seg_info_with_reader};
use crate::span::ByteOffset;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::types::{EmbeddedLayerId, TemporalLayerId};
/// `MAX_MFH_NUM` (AV2 § 3): maximum number of multi-frame headers.
pub const MAX_MFH_NUM: u32 = 16;
const MAX_SUB_STREAMS: usize = 9;
/// `cur_mfh_id` / `mfhId` multi-frame-header identifier (AV2 § 5.7 / § 6.17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MfhId(u32);
impl MfhId {
    /// Wraps a raw `cur_mfh_id` / `mfhId` value.
    pub const fn from_raw(value: u32) -> Self {
        Self(value)
    }
    /// Direct-sequence-header reference (`0`).
    pub const fn zero() -> Self {
        Self(0)
    }
    /// Returns the raw value.
    pub const fn get(self) -> u32 {
        self.0
    }
    /// Returns `true` if `self == 0`.
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }
    /// Returns `true` if `self < MAX_MFH_NUM`.
    pub const fn in_range(self) -> bool {
        self.0 < MAX_MFH_NUM
    }
}
pub_structs! {
    /// HLS availability record for a parsed multi-frame header OBU (AV2 § 5.7).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.7")]
    pub struct MultiFrameHeaderRecord {
        /// `mfh_id_minus_1 + 1`.
        pub mfh_id: MfhId,
        pub mfh_seq_header_id: SequenceHeaderId,
        /// `obu_tlayer_id` of the OBU.
        pub mfh_tlayer_id: TemporalLayerId,
        /// `obu_mlayer_id` of the OBU.
        pub mfh_mlayer_id: EmbeddedLayerId,
        /// Default frame size; `None` without `mfh_frame_size_present_flag`.
        pub mfh_frame_size: Option<MfhFrameSize>,
        pub mfh_seg_info_present_flag: bool, pub mfh_ext_seg_flag: Option<bool>,
        pub mfh_allow_seg_info_change: Option<bool>,
        /// `seg_info()`; `None` without `mfh_seg_info_present_flag`.
        pub mfh_segment_info: Option<SegmentInfo>,
        pub mfh_deblocking_filter_update: bool, pub mfh_apply_deblocking_filter: [bool; 4],
        /// Position of the OBU in the stream.
        pub offset: ByteOffset,
    }
    /// One per-substream entry of `multistream_decoder_operation_obu()` (AV2 § 5.6).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.6")]
    pub struct SubStreamConfig {
        pub sub_xlayer_id: u8, pub sub_stream_max_profile: u8,
        pub sub_stream_max_level: u8, pub sub_stream_max_tier: u8,
    }
    /// Parsed `multistream_decoder_operation_obu()` (AV2 § 5.6).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.6")]
    pub struct MultistreamDecoderOperation {
        pub num_streams_minus_2: u8, pub multistream_profile_idc: ProfileIdc,
        pub multistream_level_idx: u8, pub multistream_tier: u8,
        pub multistream_even_allocation_flag: bool, pub multistream_large_picture_idc: Option<u8>,
        /// `num_streams_minus_2 + 2`.
        pub sub_stream_count: u8,
        /// Entry for each stream; those from `sub_stream_count` up are not used.
        pub sub_streams: [SubStreamConfig; MAX_SUB_STREAMS],
        pub multistream_doh_constraint_flag: bool,
    }
    /// `mfh_frame_size_present_flag` payload of `multi_frame_header_obu()` (AV2 § 5.7).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.7")]
    pub struct MfhFrameSize {
        /// `mfh_frame_width_bits_minus_1 + 1`.
        pub width_bits: u8,
        /// `mfh_frame_height_bits_minus_1 + 1`.
        pub height_bits: u8,
        pub width_minus_1: u32,
        pub height_minus_1: u32,
    }
    /// Parsed `multi_frame_header_obu()` syntax (AV2 § 5.7).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the other fields are syntax elements of § 5.7")]
    pub struct MultiFrameHeader {
        pub mfh_seq_header_id: u32, pub mfh_id_minus_1: u32,
        /// Default frame size; `None` without `mfh_frame_size_present_flag`.
        pub mfh_frame_size: Option<MfhFrameSize>,
        pub mfh_deblocking_filter_update: bool, pub mfh_apply_deblocking_filter: [bool; 4],
        pub mfh_seg_info_present_flag: bool, pub mfh_ext_seg_flag: Option<bool>,
        pub mfh_allow_seg_info_change: Option<bool>,
        /// `seg_info()`; `None` without `mfh_seg_info_present_flag`.
        pub segment_info: Option<SegmentInfo>,
    }
}
impl MultiFrameHeaderRecord {
    /// Builds a minimal MFH record carrying no overrides.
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
    /// Resolves `(FrameWidth, FrameHeight)` defaults for `cur_mfh_id > 0` (AV2 § 5.18.2).
    #[inline]
    pub const fn default_dims(&self, seq: &crate::headers::sequence::SequenceHeader) -> (u32, u32) {
        match self.mfh_frame_size {
            Some(s) => (
                s.width_minus_1.saturating_add(1),
                s.height_minus_1.saturating_add(1),
            ),
            None => (
                seq.general.max_frame_width.get(),
                seq.general.max_frame_height.get(),
            ),
        }
    }
    /// Returns `(mfh_ext_seg_flag, mfh_allow_seg_info_change, mfh_segment_info)` when signalled.
    #[inline]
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
impl SubStreamConfig {
    const ZERO: Self = Self {
        sub_xlayer_id: 0,
        sub_stream_max_profile: 0,
        sub_stream_max_level: 0,
        sub_stream_max_tier: 0,
    };
}
impl MultistreamDecoderOperation {
    /// Number of independent streams (`num_streams_minus_2 + 2`).
    pub const fn num_streams(&self) -> u32 {
        self.num_streams_minus_2 as u32 + 2
    }
    /// Parsed sub-stream entries.
    pub fn sub_streams(&self) -> &[SubStreamConfig] {
        &self.sub_streams[..self.sub_stream_count as usize]
    }
}
impl MultiFrameHeader {
    /// Returns `mfhId = mfh_id_minus_1 + 1`.
    pub const fn mfh_id(&self) -> u64 {
        self.mfh_id_minus_1 as u64 + 1
    }
    /// Returns `true` if `mfh_seq_header_id < MAX_SEQ_NUM`.
    pub const fn seq_header_id_in_range(&self) -> bool {
        self.mfh_seq_header_id < MAX_SEQ_NUM
    }
    /// Returns `true` if `mfhId < MAX_MFH_NUM`.
    pub const fn mfh_id_in_range(&self) -> bool {
        self.mfh_id() < MAX_MFH_NUM as u64
    }
}
noop_parsers! {
    /// Parses `multistream_decoder_operation_obu()` (AV2 § 5.6).
    parse_msdo() -> MultistreamDecoderOperation => parse_msdo_with_reader;
    /// Parses `multi_frame_header_obu()` (AV2 § 5.7).
    parse_multi_frame_header() -> MultiFrameHeader => parse_multi_frame_header_with_reader;
}
pub(crate) fn parse_msdo_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MultistreamDecoderOperation> {
    sr.in_struct("multistream_decoder_operation_obu", Some("5.6"), |sr| {
        sr_lets! { sr;
            u8(3) num_streams_minus_2, u8(5) p_idc = "multistream_profile_idc",
            u8(5) multistream_level_idx, u8(1) multistream_tier,
            flag multistream_even_allocation_flag,
        }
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
                sr_lets! { sr;
                    u8(5) sub_xlayer_id, u8(5) sub_stream_max_profile,
                    u8(5) sub_stream_max_level, u8(1) sub_stream_max_tier,
                }
                Ok(SubStreamConfig {
                    sub_xlayer_id,
                    sub_stream_max_profile,
                    sub_stream_max_level,
                    sub_stream_max_tier,
                })
            })?;
        }
        let multistream_doh_constraint_flag = sr.read_flag("multistream_doh_constraint_flag")?;
        Ok(MultistreamDecoderOperation {
            num_streams_minus_2,
            multistream_profile_idc: ProfileIdc::from_bits(p_idc),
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
pub(crate) fn parse_multi_frame_header_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<MultiFrameHeader> {
    sr.in_struct("multi_frame_header_obu", Some("5.7"), |sr| {
        sr_lets! { sr; uvlc mfh_seq_header_id, uvlc mfh_id_minus_1, flag sz_present = "mfh_frame_size_present_flag", }
        let mfh_frame_size = if sz_present {
            sr_lets! { sr; u8(4) wb = "mfh_frame_width_bits_minus_1", u8(4) hb = "mfh_frame_height_bits_minus_1", }
            let (width_bits, height_bits) = (wb + 1, hb + 1);
            Some(MfhFrameSize {
                width_bits,
                height_bits,
                width_minus_1: sr.read_bits("mfh_frame_width_minus_1", u32::from(width_bits))?,
                height_minus_1: sr.read_bits("mfh_frame_height_minus_1", u32::from(height_bits))?,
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
                sr_lets! { sr; flag ext = "mfh_ext_seg_flag", flag allow = "mfh_allow_seg_info_change", }
                (
                    Some(ext),
                    Some(allow),
                    Some(parse_seg_info_with_reader(sr, if ext { 16 } else { 8 })?),
                )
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
    fn msdo_bits(n_m2: u32) -> Bits {
        let mut b = Bits::default();
        tbits! { b; f(n_m2, 3), f(0, 5), f(0, 5), raw("01") }
        for i in 0..(n_m2 + 2) {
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
        (
            msdo.sub_streams[0].sub_xlayer_id,
            msdo.sub_streams[1].sub_xlayer_id,
        ) = (small.get(), large.get());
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
                )
            );
        }
        (
            msdo.multistream_even_allocation_flag,
            msdo.multistream_large_picture_idc,
        ) = (false, Some(1));
        let full = msdo.frame_level_limits(21, large).unwrap();
        let red = msdo.frame_level_limits(21, small).unwrap();
        let nat = msdo.frame_level_limits(0, large).unwrap();
        assert_eq!(
            (
                full.max_width,
                full.max_height,
                full.max_tiles,
                full.max_tile_cols
            ),
            (896, 1600, 21, 7)
        );
        assert_eq!(
            (
                red.max_width,
                red.max_height,
                red.max_tiles,
                red.max_tile_cols
            ),
            (384, 640, 3, 3)
        );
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
        let m_u = parse_bits(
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
                m_u.num_streams(),
                m_u.multistream_large_picture_idc,
                m_u.multistream_tier,
                m_u.multistream_doh_constraint_flag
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
            let _ = (parse_msdo(&mut reader_at_zero(&data)), parse_multi_frame_header(&mut reader_at_zero(&data)));
        }
    }
}
