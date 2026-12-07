// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Screen-content detection: drawn content (text, UI, graphics) has few
//! distinct values in blocks that are not flat, camera content has many.

use crate::frame::SourceFrame;
use crate::kernels::kernels;

/// The side of the luma blocks the detector counts.
const BLOCK: usize = 8;
/// A block that is not flat with at most this many luma values looks drawn.
const DRAWN_COLOURS: usize = 8;
/// A luma range at most this (in 8-bit steps) is flat.
const FLAT_RANGE_8BIT: u16 = 8;
/// The share of drawn blocks among the blocks that are not flat, in 1/64,
/// that marks screen content: measured 19/64 on screendata and 35/64 on
/// desktop_credits, at most 1/64 on park_joy, paris, niklas and rush_hour.
const SCREEN_SHARE_64: usize = 6;

/// Whether `frame` looks like screen content by the luma of its whole 8x8
/// blocks.
pub(crate) fn is_screen_content(frame: &SourceFrame) -> bool {
    let Some(luma) = frame.plane_sizes().first() else {
        return false;
    };
    let (width, height) = (luma.width(), luma.height());
    let samples = &frame.planes()[0];
    let flat = FLAT_RANGE_8BIT << (frame.bit_depth().max_sample().count_ones() - 8);
    let mut block = [0u16; BLOCK * BLOCK];
    let (mut textured, mut drawn) = (0usize, 0usize);
    for y in (0..height / BLOCK * BLOCK).step_by(BLOCK) {
        for x in (0..width / BLOCK * BLOCK).step_by(BLOCK) {
            for (dy, dst) in block.chunks_exact_mut(BLOCK).enumerate() {
                let at = (y + dy) * width + x;
                if let Some(src) = samples.get(at..at + BLOCK) {
                    dst.copy_from_slice(src);
                }
            }
            let (colours, range) = kernels().block_colours(&block, DRAWN_COLOURS);
            if range > flat {
                textured += 1;
                drawn += usize::from(colours <= DRAWN_COLOURS);
            }
        }
    }
    textured > 0 && drawn * 64 >= textured * SCREEN_SHARE_64
}

/// Applies the screen-content preset fields that affect sequence header tools.
pub(crate) const fn apply_screen_tools(
    screen: &crate::preset::PresetParams,
    tools: &mut crate::headers::EncoderToolFlags,
) {
    tools.fsc = screen.fsc;
    tools.screen_content = screen.palette || screen.integer_mv;
    tools.max_bvp_drl_bits_minus_1 = screen.intrabc_drl as u32;
    tools.extended_sdp = !tools.single_picture && screen.sdp && screen.extended_sdp > 0;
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

    fn frame(bit_depth: BitDepth, luma: impl Fn(usize, usize) -> u16) -> SourceFrame {
        let mut config = Config::new(64, 32);
        config.bit_depth = bit_depth;
        config.chroma = PixelFormat::Yuv420;
        let y = (0..64 * 32).map(|i| luma(i % 64, i / 64)).collect();
        let chroma = || vec![128 << (bit_depth.max_sample().count_ones() - 8); 32 * 16];
        SourceFrame::new(&config, 0, [y, chroma(), chroma()]).unwrap()
    }

    #[test]
    fn text_on_a_flat_page_is_screen_content() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let scale = bit_depth.max_sample() / 255;
            let text = frame(bit_depth, |x, y| {
                if (x * 7 + y * 3) % 11 < 3 {
                    20 * scale
                } else {
                    230 * scale
                }
            });
            assert!(is_screen_content(&text), "{bit_depth:?}");
        }
    }

    #[test]
    fn camera_texture_and_flat_frames_are_not() {
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        assert!(!is_screen_content(&noise));
        assert!(!is_screen_content(&frame(BitDepth::Ten, |_, _| 512)));
    }

    /// Sequence header of the stream the encoder writes for `frame` at `preset`.
    fn encoded_sequence_at(
        frame: SourceFrame,
        preset: u8,
        rate_control: RateControlMode,
        overrides: &[(&str, &str)],
    ) -> splot_core::headers::sequence::SequenceHeader {
        let mut config = Config::new(64, 32);
        config.preset_overrides = overrides
            .iter()
            .map(|&(field, value)| (field.into(), value.into()))
            .collect();
        config.bit_depth = frame.bit_depth();
        config.preset = Preset::new(preset).unwrap();
        config.rate_control = rate_control;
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
        parse_sequence_header(&mut BitReader::new(obu.payload, ByteOffset::new(0))).unwrap()
    }

    /// Sequence header of the stream the encoder writes for `frame` at p10.
    fn encoded_sequence(
        frame: SourceFrame,
        rate_control: RateControlMode,
        overrides: &[(&str, &str)],
    ) -> splot_core::headers::sequence::SequenceHeader {
        encoded_sequence_at(frame, 10, rate_control, overrides)
    }

    /// The encoder turns screen tools and IntraBC DRL on for screen content
    /// only; preset overrides win over the switch in both lossy and lossless
    /// modes.
    #[test]
    fn the_encoder_enables_fsc_for_screen_content() {
        let lossy = RateControlMode::ConstantQp { qp: 120 };
        let lossless = RateControlMode::ConstantQp { qp: 0 };
        let text = frame(BitDepth::Ten, |x, y| {
            if (x * 7 + y * 3) % 11 < 3 { 80 } else { 920 }
        });
        let seq = encoded_sequence(text.clone(), lossy, &[]);
        assert!(seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 2);
        let seq = encoded_sequence(text.clone(), lossy, &[("fsc", "0"), ("intrabc_drl", "0")]);
        assert!(!seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(text.clone(), lossy, &[("screen_detect", "0")]);
        assert!(!seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(text, lossless, &[]);
        assert!(seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 2);
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        let seq = encoded_sequence(noise.clone(), lossy, &[]);
        assert!(!seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise.clone(), lossless, &[]);
        assert!(!seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
        assert_eq!(seq.inter.as_ref().unwrap().seq_max_bvp_drl_bits_minus_1, 0);
        let seq = encoded_sequence(noise, lossy, &[("fsc", "1")]);
        assert!(seq.transform_quant_entropy.as_ref().unwrap().enable_fsc);
    }

    /// At p0, auto-detected screen content clears `enable_extended_sdp` in the
    /// sequence header while natural content keeps it enabled.
    #[test]
    fn p0_screen_detection_clears_extended_sdp() {
        let lossy = RateControlMode::ConstantQp { qp: 120 };
        let text = frame(BitDepth::Eight, |x, y| {
            if (x * 7 + y * 3) % 11 < 3 { 20 } else { 230 }
        });
        let seq = encoded_sequence_at(text, 0, lossy, &[]);
        assert!(!seq.partition.unwrap().enable_extended_sdp);
        let noise = frame(BitDepth::Eight, |x, y| {
            ((x * 37 + y * 91 + x * y * 13) % 97) as u16 + 60
        });
        let seq = encoded_sequence_at(noise, 0, lossy, &[]);
        assert!(seq.partition.unwrap().enable_extended_sdp);
    }
}
