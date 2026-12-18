// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::write::test_bits::reader_at_zero;
use crate::write::{BitWriter, WriteResult};
use proptest::prelude::*;

use splot_core::bitio::BitReader;
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, LevelIdx, SequenceHeader};

pub(crate) fn assert_write_roundtrip<T, E>(
    value: &T,
    write: impl FnOnce(&mut BitWriter, &T) -> WriteResult<()>,
    parse: impl FnOnce(&mut BitReader<'_>) -> Result<T, E>,
) where
    T: PartialEq + core::fmt::Debug,
    E: core::fmt::Debug,
{
    let mut writer = BitWriter::new();
    write(&mut writer, value).unwrap();
    let bytes = writer.into_bytes();
    let mut reader = reader_at_zero(&bytes);
    assert_eq!(&parse(&mut reader).unwrap(), value);
}

pub(crate) fn intra_seq(
    width: u32,
    height: u32,
    configure: impl FnOnce(&mut SequenceHeader),
) -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(width, height).expect("valid intra test size");
    configure(&mut seq);
    seq
}

pub(crate) fn base_seq() -> SequenceHeader {
    intra_seq(128, 128, |seq| {
        seq.general.seq_level_idx = LevelIdx::from_bits(0);
        seq.partition.as_mut().unwrap().use_128x128_superblock = false;
    })
}

pub(crate) fn base_seq_4k() -> SequenceHeader {
    intra_seq(4096, 2304, |seq| {
        let inter = seq.inter.as_mut().unwrap();
        inter.order_hint_bits = 4;
        inter.num_ref_frames = 8;
    })
}

prop_compose! {
    pub(crate) fn arbitrary_quant_seq()(
        ten_bit in any::<bool>(),
        monochrome in any::<bool>(),
        delta_flags in any::<[bool; 5]>(),
        base_deltas in prop::array::uniform3(0u8..=46u8),
        tcq_flags in any::<[bool; 3]>(),
    ) -> SequenceHeader {
        intra_seq(128, 128, |seq| {
            seq.general.seq_level_idx = LevelIdx::from_bits(0);
            seq.partition.as_mut().unwrap().use_128x128_superblock = false;
            seq.general.bit_depth_idc = if ten_bit {
                BitDepthIdc::Ten
            } else {
                BitDepthIdc::Eight
            };
            seq.general.chroma_format_idc = if monochrome {
                ChromaFormatIdc::Monochrome
            } else {
                ChromaFormatIdc::Yuv420
            };
            let tq = seq.transform_quant_entropy.as_mut().unwrap();
            [
                tq.separate_uv_delta_q,
                tq.equal_ac_dc_q,
                tq.y_dc_delta_q_enabled,
                tq.uv_dc_delta_q_enabled,
                tq.uv_ac_delta_q_enabled,
            ] = delta_flags;
            [
                tq.base_y_dc_delta_q,
                tq.base_uv_dc_delta_q,
                tq.base_uv_ac_delta_q,
            ] = base_deltas;
            [
                tq.enable_tcq,
                tq.choose_tcq_per_frame,
                tq.enable_parity_hiding,
            ] = tcq_flags;
        })
    }
}
