// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::frame::restoration::MAX_LR_PLANES;
    use crate::headers::frame::{parse_ccso_params, parse_lr_params};
    use crate::headers::sequence::{ChromaFormatIdc, SuperblockSize};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;

    fn reader(bytes: &[u8]) -> BitReader<'_> {
        BitReader::new(bytes, ByteOffset::new(0))
    }

    fn restoration_enabled() -> CoreSeqRestorationView {
        CoreSeqRestorationView {
            enable_restoration: true,
            lr_pc_wiener_disabled: false,
            lr_wiener_nonsep_disabled: false,
            lr_uv_pc_wiener_disabled: true,
            lr_uv_wiener_nonsep_disabled: false,
        }
    }

    fn ccso_enabled() -> CoreSeqCcsoView {
        CoreSeqCcsoView {
            enable_ccso: true,
            single_picture_header_flag: false,
        }
    }

    fn geom(sb: SuperblockSize, chroma: ChromaFormatIdc) -> LrGeometry {
        LrGeometry::new(sb, chroma)
    }

    fn lr_plane(restoration_type: FrameRestorationType) -> LrPlaneParams {
        LrPlaneParams {
            restoration_type,
            frame_filters_on: false,
            num_filter_classes: None,
            frame_filter_bank: None,
            rst_ref_pic_idx: None,
        }
    }

    fn lr_params(
        uses_lr: bool,
        planes: Vec<LrPlaneParams>,
        loop_restoration_size: [u32; MAX_LR_PLANES],
    ) -> LrParams {
        LrParams {
            uses_lr,
            planes: crate::tile::InlineVec::from_iter_checked(planes).unwrap(),
            loop_restoration_size,
        }
    }

    fn assert_lr_rejected(
        params: &LrParams,
        num_planes: u8,
        geometry: LrGeometry,
        expected_what: &'static str,
    ) {
        let mut w = BitWriter::new();
        assert_eq!(
            write_lr_params(&mut w, params, false, num_planes, &restoration_enabled(), geometry),
            Err(WriteError::NonCanonicalFrameHeader {
                what: expected_what
            })
        );
        assert_eq!(w.bit_len(), 0);
    }

    #[test]
    fn lr_round_trips_and_rejections() {
        let g128 = geom(SuperblockSize::Block128x128, ChromaFormatIdc::Yuv420);
        let disabled = CoreSeqRestorationView {
            enable_restoration: false,
            ..restoration_enabled()
        };
        let empty = parse_lr_params(&mut reader(&[]), false, 3, &disabled, g128).unwrap();
        let mut w = BitWriter::new();
        write_lr_params(&mut w, &empty, false, 3, &disabled, g128).unwrap();
        assert_eq!(w.bit_len(), 0);

        let mut b_none = Bits::default();
        b_none.ns(0, 4);
        b_none.ns(0, 2);
        b_none.ns(0, 2);
        let mut b_both = Bits::default();
        b_both.ns(3, 4); // plane 0 Switchable
        b_both.bit(0); // frame_filters_on = 0
        b_both.ns(1, 2); // plane 1 WienerNonsep
        b_both.bit(0); // frame_filters_on = 0
        b_both.ns(0, 2); // plane 2 None
        b_both.bit(1); // luma half
        b_both.bit(1); // chroma half
        let mut b_mono = Bits::default();
        b_mono.ns(1, 4);
        b_mono.bit(1);
        for (bits, n, g) in [
            (b_none, 3u8, g128),
            (b_both, 3, g128),
            (b_mono, 1, geom(SuperblockSize::Block128x128, ChromaFormatIdc::Monochrome)),
        ] {
            let data = bits.into_bytes();
            let params = parse_lr_params(&mut reader(&data), false, n, &restoration_enabled(), g)
                .unwrap();
            let mut w = BitWriter::new();
            write_lr_params(&mut w, &params, false, n, &restoration_enabled(), g).unwrap();
            assert_eq!(
                parse_lr_params(&mut reader(&w.into_bytes()), false, n, &restoration_enabled(), g)
                    .unwrap(),
                params
            );
        }

        assert_lr_rejected(
            &lr_params(false, vec![lr_plane(FrameRestorationType::None)], [256, 128, 128]),
            3,
            g128,
            "lr_num_planes",
        );
        assert_lr_rejected(
            &lr_params(
                true,
                vec![
                    lr_plane(FrameRestorationType::None),
                    lr_plane(FrameRestorationType::PcWiener),
                    lr_plane(FrameRestorationType::None),
                ],
                [64, 32, 32],
            ),
            3,
            g128,
            "lr_tool_index",
        );
        assert_lr_rejected(
            &lr_params(
                false,
                vec![
                    lr_plane(FrameRestorationType::PcWiener),
                    lr_plane(FrameRestorationType::None),
                    lr_plane(FrameRestorationType::None),
                ],
                [256, 128, 128],
            ),
            3,
            g128,
            "lr_uses_lr",
        );
        assert_lr_rejected(
            &lr_params(
                true,
                vec![
                    LrPlaneParams {
                        frame_filters_on: true,
                        ..lr_plane(FrameRestorationType::WienerNonsep)
                    },
                    lr_plane(FrameRestorationType::None),
                    lr_plane(FrameRestorationType::None),
                ],
                [256, 128, 128],
            ),
            3,
            g128,
            "lr_frame_filter_bank",
        );
    }

    #[test]
    fn lr_switchable_when_not_allowed_is_rejected() {
        let geometry = geom(SuperblockSize::Block128x128, ChromaFormatIdc::Yuv420);
        let params = lr_params(
            true,
            vec![
                lr_plane(FrameRestorationType::None),
                lr_plane(FrameRestorationType::Switchable),
                lr_plane(FrameRestorationType::None),
            ],
            [64, 32, 32],
        );
        assert_lr_rejected(&params, 3, geometry, "lr_tool_index");
    }

    #[test]
    fn lr_out_of_range_subsampling_geometry_is_rejected() {
        let geometry = LrGeometry {
            sb_size: SuperblockSize::Block128x128,
            subsampling_x: 200,
            subsampling_y: 200,
        };
        let params = lr_params(
            false,
            vec![
                lr_plane(FrameRestorationType::None),
                lr_plane(FrameRestorationType::None),
                lr_plane(FrameRestorationType::None),
            ],
            [256, 128, 128],
        );
        assert_lr_rejected(&params, 3, geometry, "lr_size");
    }

    #[test]
    fn ccso_round_trips_and_rejections() {
        let view = ccso_enabled();
        let disabled_params = CcsoParams {
            ccso_frame_flag: None,
            planes: crate::tile::InlineVec::default(),
        };
        let mut w = BitWriter::new();
        write_ccso_params(&mut w, &disabled_params, true, 3, &view).unwrap();
        assert_eq!(w.bit_len(), 0);

        // BO-only and full CCSO arms
        let mut b_bo = Bits::default();
        b_bo.raw("111");
        b_bo.f(0, 2);
        b_bo.f(2, 3);
        for v in [0, 1, 2, 7] {
            b_bo.tu(v, 7);
        }
        b_bo.raw("00");

        let mut b_full = Bits::default();
        b_full.raw("110");
        b_full.f(1, 2);
        b_full.f(0, 2);
        b_full.f(5, 3);
        b_full.bit(1);
        b_full.f(0, 2);
        for _ in 0..4 {
            b_full.tu(3, 7);
        }
        b_full.raw("00");

        for bits in [b_bo, b_full] {
            let data = bits.into_bytes();
            let parsed = parse_ccso_params(&mut reader(&data), false, 3, &view).unwrap();
            let mut w = BitWriter::new();
            write_ccso_params(&mut w, &parsed, false, 3, &view).unwrap();
            assert_eq!(
                parse_ccso_params(&mut reader(&w.into_bytes()), false, 3, &view).unwrap(),
                parsed
            );
        }

        // Rejections (reject-before-write)
        let mut w = BitWriter::new();
        assert!(write_ccso_params(&mut w, &disabled_params, false, 3, &view).is_err());
        assert_eq!(w.bit_len(), 0);

        let bad_flag = CcsoParams {
            ccso_frame_flag: Some(true),
            planes: crate::tile::InlineVec::default(),
        };
        let mut w = BitWriter::new();
        assert!(write_ccso_params(&mut w, &bad_flag, false, 3, &view).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}
