// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The sequence's `cfl_ds_filter_index` (§ 6.4.5): the luma down-sampling of
//! CfL prediction (§ 7.13.5) and of the chroma Wiener-NS luma taps (§ 7.20.3).

use crate::encoder_syntax::{CFL_FILTERS_420, CFL_FILTERS_422};

use crate::frame::SourceFrame;
use crate::kernels::kernels;
use splot_recon::ReconSample;

/// The `cfl_ds_filter_index` in `0..=2` whose CfL down-sampled luma of
/// `frame` best predicts its chroma: the lowest sum, over the whole 8x8
/// chroma blocks of U and V, of the residual energy of a least-squares fit
/// `chroma = alpha * luma + beta`, the model that CfL codes. `0` on a tie and
/// without horizontal subsampling or chroma.
pub(crate) fn cfl_ds_filter(backend: splot_core::simd::SimdBackend, frame: &SourceFrame) -> u8 {
    let costs = kernels().cfl_costs(backend, frame);
    (0..3u8).min_by_key(|&i| costs[usize::from(i)]).unwrap_or(0)
}

/// Sub-sampled luma prediction at chroma `(x, y)` in Q3 (`sum` of 8-weight
/// filter taps) for `cfl_ds_filter_index` `index`.
pub(crate) fn luma_at_strided<T: ReconSample>(
    plane: &[T],
    stride: usize,
    (luma_width, luma_height): (usize, usize),
    vertical: bool,
    index: usize,
    x: usize,
    y: usize,
) -> i32 {
    let weights = if vertical {
        CFL_FILTERS_420[index]
    } else {
        [[0; 3], CFL_FILTERS_422[index], [0; 3]]
    };
    let mut sum = 0;
    for (dy, taps) in [-1isize, 0, 1].into_iter().zip(weights) {
        let row = (y << usize::from(vertical))
            .saturating_add_signed(dy)
            .min(luma_height - 1);
        for (dx, w) in [-1isize, 0, 1].into_iter().zip(taps) {
            let col = (2 * x).saturating_add_signed(dx).min(luma_width - 1);
            sum += w * i32::from(plane[row * stride + col].to_u16());
        }
    }
    sum
}

#[cfg(test)]
pub(crate) fn luma_at(
    plane: &[u16],
    width: usize,
    vertical: bool,
    index: usize,
    x: usize,
    y: usize,
) -> i32 {
    luma_at_strided(
        plane,
        width,
        (width, plane.len() / width),
        vertical,
        index,
        x,
        y,
    )
}

/// A `(w x h)` frame of `chroma` whose U and V are its luma down-sampled by
/// CfL filter `index`, scaled and offset per plane, over a luma texture
/// that differs between neighbouring columns and rows.
#[cfg(test)]
pub(crate) fn sited_frame_of(
    w: u32,
    h: u32,
    chroma: crate::PixelFormat,
    index: usize,
    depth: crate::BitDepth,
) -> SourceFrame {
    let mut config = crate::config::Config::new(w, h);
    config.bit_depth = depth;
    config.chroma = chroma;
    let sizes = config.plane_sizes().unwrap();
    let (lw, lh) = (sizes[0].width(), sizes[0].height());
    let luma: Vec<u16> = (0..lw * lh)
        .map(|i| {
            ((i % lw) * 37 + (i / lw) * 91 + (i % 7) * (i / lw % 5) * 29) as u16
                & depth.max_sample()
        })
        .collect();
    let size = sizes[1];
    let down: Vec<i32> = (0..size.width() * size.height())
        .map(|i| {
            luma_at(
                &luma,
                lw,
                size.height() < lh,
                index,
                i % size.width(),
                i / size.width(),
            ) / 8
        })
        .collect();
    let scale = |offset: i32| offset >> (10 - depth.bits());
    let u = down.iter().map(|&s| (s / 2 + scale(100)) as u16).collect();
    let v = down
        .iter()
        .map(|&s| (scale(900) - s * 3 / 4) as u16)
        .collect();
    SourceFrame::new(&config, 0, [luma, u, v]).unwrap()
}

/// A 64x48 frame of `chroma` whose U and V are its luma down-sampled by
/// CfL filter `index`, scaled and offset per plane, over a luma texture
/// that differs between neighbouring columns and rows.
#[cfg(test)]
pub(crate) fn sited_frame(
    chroma: crate::PixelFormat,
    index: usize,
    depth: crate::BitDepth,
) -> SourceFrame {
    sited_frame_of(64, 48, chroma, index, depth)
}

#[cfg(test)]
mod tests {
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::sequence::parse_sequence_header;
    use splot_core::span::ByteOffset;
    use splot_core::types::ObuType;

    use super::*;
    use crate::config::{Config, RateControlMode};
    use crate::preset::Preset;
    use crate::{BitDepth, Encoder, PixelFormat};

    #[test]
    fn picks_the_filter_that_made_the_chroma() {
        for chroma in [PixelFormat::Yuv420, PixelFormat::Yuv422] {
            for index in 0..3 {
                let frame = sited_frame(chroma, index, BitDepth::Ten);
                assert_eq!(
                    usize::from(cfl_ds_filter(crate::test_simd_backend(), &frame)),
                    index,
                    "{chroma:?}"
                );

                let mut cropped = Config::new(62, 46);
                cropped.bit_depth = BitDepth::Ten;
                cropped.chroma = chroma;
                let [y, mut u, mut v] = frame.samples();
                // Flat chroma ties all filters in the first strip.
                u[..8 * 32].fill(512);
                v[..8 * 32].fill(512);
                let partial =
                    SourceFrame::from_u16(&cropped, 0, [(&y, 64), (&u, 32), (&v, 32)]).unwrap();
                assert_eq!(
                    usize::from(cfl_ds_filter(crate::test_simd_backend(), &partial)),
                    index,
                    "{chroma:?}"
                );
            }
        }
        for (w, h, chroma) in [
            (12, 12, PixelFormat::Yuv420),
            (12, 8, PixelFormat::Yuv422),
            (15, 16, PixelFormat::Yuv420),
        ] {
            for index in 0..3 {
                let small = sited_frame_of(w, h, chroma, index, BitDepth::Eight);
                assert_eq!(
                    usize::from(cfl_ds_filter(crate::test_simd_backend(), &small)),
                    index,
                    "{w}x{h} {chroma:?}"
                );
            }
        }
    }

    /// The encoder codes the index of its first frame in the sequence header.
    #[test]
    fn the_encoder_codes_the_index_of_the_first_frame() {
        let frame = sited_frame(PixelFormat::Yuv420, 2, BitDepth::Ten);
        let mut config = Config::new(64, 48);
        config.bit_depth = BitDepth::Ten;
        config.preset = Preset::new(10).unwrap();
        config.rate_control = RateControlMode::ConstantQp { qp: 120 };
        let mut encoder = Encoder::new(config).unwrap();
        encoder.send_frame(frame).unwrap();
        encoder.flush().unwrap();
        let packet = encoder.receive_packet().unwrap().unwrap();
        let parsed = parse_annex_b_obus_partial(&packet.data);
        let obu = parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
            .unwrap();
        let seq = parse_sequence_header(&mut BitReader::new(obu.payload, ByteOffset::new(0)));
        assert_eq!(seq.unwrap().intra.cfl_ds_filter_index, 2);
    }

    #[test]
    fn keeps_zero_without_subsampling() {
        let mut config = Config::new(16, 16);
        config.chroma = PixelFormat::Yuv444;
        let plane = || (0..256).map(|i| (i * 13 % 251) as u16).collect();
        let frame = SourceFrame::new(&config, 0, [plane(), plane(), plane()]).unwrap();
        assert_eq!(cfl_ds_filter(crate::test_simd_backend(), &frame), 0);
    }
}
