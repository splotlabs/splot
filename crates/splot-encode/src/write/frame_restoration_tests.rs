// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::reader_at_zero;

use splot_core::headers::frame::restoration::MAX_LR_PLANES;
use splot_core::headers::frame::{parse_ccso_params, parse_lr_params};
use splot_core::headers::sequence::{ChromaFormatIdc, SuperblockSize};

use crate::write::test_bits::Bits;
use crate::write::test_support::base_seq;
fn restoration_enabled() -> SequenceFilterConfig {
    SequenceFilterConfig {
        enable_restoration: true,
        lr_uv_pc_wiener_disabled: true,
        ..SequenceFilterConfig::default()
    }
}
fn ccso_enabled() -> SequenceHeader {
    let mut seq = base_seq();
    seq.filter.as_mut().unwrap().enable_ccso = true;
    seq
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
        planes: splot_core::tile::InlineVec::from_iter_checked(planes).unwrap(),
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
        write_lr_params(
            &mut w,
            params,
            false,
            num_planes,
            &restoration_enabled(),
            geometry
        ),
        Err(WriteError::NonCanonicalFrameHeader {
            what: expected_what
        })
    );
    assert_eq!(w.bit_len(), 0);
}
#[test]
fn lr_round_trips_and_rejections() {
    let g128 = geom(SuperblockSize::Block128x128, ChromaFormatIdc::Yuv420);
    let mut disabled = restoration_enabled();
    disabled.enable_restoration = false;
    let empty = parse_lr_params(&mut reader_at_zero(&[]), false, 3, &disabled, g128).unwrap();
    let mut w = BitWriter::new();
    write_lr_params(&mut w, &empty, false, 3, &disabled, g128).unwrap();
    assert_eq!(w.bit_len(), 0);
    let mut b_none = Bits::default();
    b_none.ns(0, 4);
    b_none.ns(0, 2);
    b_none.ns(0, 2);
    let mut b_both = Bits::default();
    b_both.ns(3, 4);
    b_both.bit(0);
    b_both.ns(1, 2);
    b_both.bit(0);
    b_both.ns(0, 2);
    b_both.bit(1);
    b_both.bit(1);
    let mut b_mono = Bits::default();
    b_mono.ns(1, 4);
    b_mono.bit(1);
    for (bits, n, g) in [
        (b_none, 3u8, g128),
        (b_both, 3, g128),
        (
            b_mono,
            1,
            geom(SuperblockSize::Block128x128, ChromaFormatIdc::Monochrome),
        ),
    ] {
        let params = parse_lr_params(
            &mut reader_at_zero(&bits.into_bytes()),
            false,
            n,
            &restoration_enabled(),
            g,
        )
        .unwrap();
        let mut w = BitWriter::new();
        write_lr_params(&mut w, &params, false, n, &restoration_enabled(), g).unwrap();
        assert_eq!(
            parse_lr_params(
                &mut reader_at_zero(&w.into_bytes()),
                false,
                n,
                &restoration_enabled(),
                g
            )
            .unwrap(),
            params
        );
    }
    assert_lr_rejected(
        &lr_params(
            false,
            vec![lr_plane(FrameRestorationType::None)],
            [256, 128, 128],
        ),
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
    assert_lr_rejected(
        &lr_params(
            true,
            vec![
                lr_plane(FrameRestorationType::None),
                lr_plane(FrameRestorationType::Switchable),
                lr_plane(FrameRestorationType::None),
            ],
            [64, 32, 32],
        ),
        3,
        g128,
        "lr_tool_index",
    );
    let bad_geom = LrGeometry {
        sb_size: SuperblockSize::Block128x128,
        subsampling_x: 200,
        subsampling_y: 200,
    };
    assert_lr_rejected(
        &lr_params(
            false,
            vec![lr_plane(FrameRestorationType::None); 3],
            [256, 128, 128],
        ),
        3,
        bad_geom,
        "lr_size",
    );
}
#[test]
fn ccso_round_trips_and_rejections() {
    let seq = ccso_enabled();
    let disabled_params = CcsoParams {
        ccso_frame_flag: None,
        planes: splot_core::tile::InlineVec::default(),
    };
    let mut w = BitWriter::new();
    write_ccso_params(&mut w, &disabled_params, true, &seq).unwrap();
    assert_eq!(w.bit_len(), 0);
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
        let parsed =
            parse_ccso_params(&mut reader_at_zero(&bits.into_bytes()), false, &seq).unwrap();
        let mut w = BitWriter::new();
        write_ccso_params(&mut w, &parsed, false, &seq).unwrap();
        assert_eq!(
            parse_ccso_params(&mut reader_at_zero(&w.into_bytes()), false, &seq).unwrap(),
            parsed
        );
    }
    let mut w = BitWriter::new();
    assert!(write_ccso_params(&mut w, &disabled_params, false, &seq).is_err() && w.bit_len() == 0);
    let bad_flag = CcsoParams {
        ccso_frame_flag: Some(true),
        planes: splot_core::tile::InlineVec::default(),
    };
    let mut w = BitWriter::new();
    assert!(write_ccso_params(&mut w, &bad_flag, false, &seq).is_err() && w.bit_len() == 0);
}
