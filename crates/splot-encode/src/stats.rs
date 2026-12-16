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

/// PSNR in dB of `recon` against `source` for samples of `bit_depth`.
/// Returns infinity when the planes are equal, and NaN when they are empty or
/// differ in length.
#[must_use]
pub fn psnr(source: &[u16], recon: &[u16], bit_depth: BitDepth) -> f64 {
    if source.len() != recon.len() {
        return f64::NAN;
    }
    let squared_error: u64 = source
        .iter()
        .zip(recon)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
        .sum();
    let peak = f64::from(bit_depth.max_sample());
    let mse = squared_error as f64 / source.len() as f64;
    10.0 * (peak * peak / mse).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psnr_of_known_error() {
        assert!(psnr(&[10, 20], &[10, 20], BitDepth::Eight).is_infinite());
        // MSE 1 at 8 bits: 10 * log10(255^2).
        let value = psnr(&[10, 20], &[11, 19], BitDepth::Eight);
        assert!((value - 48.130_803_608).abs() < 1e-6, "{value}");
    }
}
