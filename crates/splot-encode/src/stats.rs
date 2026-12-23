// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-frame statistics and quality metrics between source and reconstruction.

use splot_recon::BitDepth;

/// Statistics of one coded frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameStats {
    /// Zero-based coding-order index.
    pub frame_index: u64,
    /// [`crate::Packet::display_index`] of the source frame.
    pub display_index: u64,
    /// Presentation timestamp of the source frame.
    pub pts: u64,
    /// The frame's `base_q_idx`.
    pub qp: u16,
    /// Size of the frame's OBUs in bits, with the temporal delimiter (and the
    /// sequence header of a key frame) when the frame opens its temporal unit.
    pub bits: u64,
    /// Luma PSNR in dB; infinite for an exact reconstruction.
    pub psnr_y: f64,
    /// Cb PSNR in dB; NaN for monochrome.
    pub psnr_u: f64,
    /// Cr PSNR in dB; NaN for monochrome.
    pub psnr_v: f64,
}

/// PSNR in dB of a plane of `samples` samples of `bit_depth` that have the sum
/// `squared_error` of squared differences. Returns infinity without an error,
/// and NaN for an empty plane.
pub(crate) fn psnr(squared_error: u64, samples: usize, bit_depth: BitDepth) -> f64 {
    let peak = f64::from(bit_depth.max_sample());
    let mse = squared_error as f64 / samples as f64;
    10.0 * (peak * peak / mse).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psnr_of_known_error() {
        assert!(psnr(0, 2, BitDepth::Eight).is_infinite());
        assert!(psnr(0, 0, BitDepth::Eight).is_nan());
        // MSE 1 at 8 bits: 10 * log10(255^2).
        let value = psnr(2, 2, BitDepth::Eight);
        assert!((value - 48.130_803_608).abs() < 1e-6, "{value}");
    }
}
