// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-frame statistics.

/// Statistics of one coded frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameStats {
    /// Zero-based coding-order index.
    pub frame_index: u64,
    /// [`crate::Packet::display_index`] of the source frame.
    pub display_index: u64,
    /// Presentation timestamp of the source frame.
    pub pts: u64,
    /// The quantizer index of the frame. A frame with trellis-coded
    /// quantization codes a `base_q_idx` up to 2 steps higher, or 4 with 10 bits.
    pub qp: u16,
    /// Size of the frame's OBUs in bits, with the temporal delimiter (and the
    /// sequence header of a key frame) when the frame opens its temporal unit.
    pub bits: u64,
    /// Luma XPSNR in dB, see [`crate::xpsnr`]; infinite for an exact
    /// reconstruction, and NaN for a frame that [`crate::Config::resize_schedule`]
    /// codes in another size.
    pub xpsnr_y: f64,
    /// Cb XPSNR in dB; NaN for monochrome.
    pub xpsnr_u: f64,
    /// Cr XPSNR in dB; NaN for monochrome.
    pub xpsnr_v: f64,
    /// Luma PSNR in dB; infinite for an exact reconstruction.
    pub psnr_y: f64,
    /// Cb PSNR in dB; NaN for monochrome.
    pub psnr_u: f64,
    /// Cr PSNR in dB; NaN for monochrome.
    pub psnr_v: f64,
}
