// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::{
        CcsoPlaneParams, LrPlaneParams, parse_ccso_params, parse_lr_params,
    };
    use crate::headers::sequence::{ChromaFormatIdc, SuperblockSize};
    use crate::span::ByteOffset;
    use crate::test_support::base_seq;
    use proptest::prelude::*;

    fn pack(bits: &[bool]) -> Vec<u8> {
        crate::test_bits::Bits::pack_padded(bits, 16)
    }

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    fn arbitrary_sb_size() -> impl Strategy<Value = SuperblockSize> {
        prop_oneof![Just(SuperblockSize::Block64x64), Just(SuperblockSize::Block128x128), Just(SuperblockSize::Block256x256)]
    }

    fn arbitrary_chroma() -> impl Strategy<Value = ChromaFormatIdc> {
        prop_oneof![Just(ChromaFormatIdc::Yuv420), Just(ChromaFormatIdc::Monochrome), Just(ChromaFormatIdc::Yuv444), Just(ChromaFormatIdc::Yuv422)]
    }

    proptest! {
        #[test]
        fn lr_round_trips(
            coded_lossless in any::<bool>(), enable_restoration in any::<bool>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            lr_pc_wiener_disabled in any::<bool>(), lr_wiener_nonsep_disabled in any::<bool>(),
            lr_uv_wiener_nonsep_disabled in any::<bool>(),
            sb_size in arbitrary_sb_size(), chroma in arbitrary_chroma(),
            bits in proptest::collection::vec(any::<bool>(), 0..600),
        ) {
            let filter = SequenceFilterConfig {
                enable_restoration,
                lr_pc_wiener_disabled,
                lr_wiener_nonsep_disabled,
                lr_uv_pc_wiener_disabled: enable_restoration,
                lr_uv_wiener_nonsep_disabled,
                ..SequenceFilterConfig::default()
            };
            let geometry = LrGeometry::new(sb_size, chroma);
            let packed = pack(&bits);
            if let Ok(params) = parse_lr_params(&mut reader(&packed), coded_lossless, num_planes, &filter, geometry) {
                let mut w = BitWriter::new();
                write_lr_params(&mut w, &params, coded_lossless, num_planes, &filter, geometry).unwrap();
                prop_assert_eq!(parse_lr_params(&mut reader(&w.into_bytes()), coded_lossless, num_planes, &filter, geometry).unwrap(), params);
            }
        }

        #[test]
        fn lr_writer_never_panics_on_constructed_models(
            uses_lr in any::<bool>(),
            planes in proptest::collection::vec((
                prop_oneof![Just(FrameRestorationType::None), Just(FrameRestorationType::PcWiener), Just(FrameRestorationType::WienerNonsep), Just(FrameRestorationType::Switchable)],
                any::<bool>(), proptest::option::of(any::<u8>()),
            ), 0..4),
            loop_restoration_size in any::<[u32; 3]>(),
            coded_lossless in any::<bool>(), enable_restoration in any::<bool>(),
            num_planes in prop_oneof![Just(1u8), Just(3u8)],
            lr_pc_wiener_disabled in any::<bool>(), lr_wiener_nonsep_disabled in any::<bool>(),
            lr_uv_pc_wiener_disabled in any::<bool>(), lr_uv_wiener_nonsep_disabled in any::<bool>(),
            sb_size in arbitrary_sb_size(), chroma in arbitrary_chroma(),
        ) {
            let filter = SequenceFilterConfig {
                enable_restoration,
                lr_pc_wiener_disabled,
                lr_wiener_nonsep_disabled,
                lr_uv_pc_wiener_disabled,
                lr_uv_wiener_nonsep_disabled,
                ..SequenceFilterConfig::default()
            };
            let geometry = LrGeometry::new(sb_size, chroma);
            let planes = crate::tile::InlineVec::from_iter_checked(planes.into_iter().map(|(restoration_type, frame_filters_on, num_filter_classes)| LrPlaneParams {
                restoration_type, frame_filters_on, num_filter_classes, frame_filter_bank: None, rst_ref_pic_idx: None,
            })).expect("bounded");
            let params = LrParams { uses_lr, planes, loop_restoration_size };
            let mut w = BitWriter::new();
            if write_lr_params(&mut w, &params, coded_lossless, num_planes, &filter, geometry).is_err() {
                prop_assert_eq!(w.bit_len(), 0);
            }
        }

        #[test]
        fn ccso_round_trips(
            coded_lossless in any::<bool>(), enable_ccso in any::<bool>(), mono in any::<bool>(),
            single_picture_header_flag in any::<bool>(),
            bits in proptest::collection::vec(any::<bool>(), 0..160),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            seq.filter.as_mut().unwrap().enable_ccso = enable_ccso;
            let packed = pack(&bits);
            if let Ok(params) = parse_ccso_params(&mut reader(&packed), coded_lossless, &seq) {
                let mut w = BitWriter::new();
                write_ccso_params(&mut w, &params, coded_lossless, &seq).unwrap();
                prop_assert_eq!(parse_ccso_params(&mut reader(&w.into_bytes()), coded_lossless, &seq).unwrap(), params);
            }
        }

        #[test]
        fn ccso_writer_never_panics_on_constructed_models(
            ccso_frame_flag in proptest::option::of(any::<bool>()),
            planes in proptest::collection::vec((
                any::<bool>(), proptest::option::of(any::<bool>()), proptest::option::of(any::<u8>()),
                proptest::option::of(any::<u8>()), proptest::option::of(any::<u8>()),
                proptest::option::of(any::<bool>()), proptest::option::of(any::<u8>()),
                proptest::collection::vec(any::<u8>(), 0..16),
            ), 0..4),
            coded_lossless in any::<bool>(), enable_ccso in any::<bool>(), mono in any::<bool>(),
            single_picture_header_flag in any::<bool>(),
        ) {
            let mut seq = base_seq();
            seq.general.single_picture_header_flag = single_picture_header_flag;
            seq.general.chroma_format_idc = if mono { ChromaFormatIdc::Monochrome } else { ChromaFormatIdc::Yuv420 };
            seq.filter.as_mut().unwrap().enable_ccso = enable_ccso;
            let planes = crate::tile::InlineVec::from_iter_checked(planes.into_iter().map(|(ccso_planes, ccso_bo_only, ccso_scale_idx, ccso_quant_idx, ccso_ext_filter, ccso_edge_clf, ccso_max_band_log2, ccso_offset_idx)| CcsoPlaneParams {
                reuse_ccso: false, sb_reuse_ccso: false, ccso_ref_idx: None, ccso_planes, ccso_bo_only,
                ccso_scale_idx, ccso_quant_idx, ccso_ext_filter, ccso_edge_clf, ccso_max_band_log2,
                ccso_offset_idx: crate::headers::frame::CcsoOffsets::from_iter_checked(ccso_offset_idx).expect("bounded"),
            })).expect("bounded");
            let params = CcsoParams { ccso_frame_flag, planes };
            let mut w = BitWriter::new();
            if write_ccso_params(&mut w, &params, coded_lossless, &seq).is_err() {
                prop_assert_eq!(w.bit_len(), 0);
            }
        }
    }
}
