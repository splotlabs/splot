// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The stream configuration that a consumer negotiates or shows.

use crate::content::EffectiveContentInterpretation;
use splot_core::headers::content_interpretation::{
    AspectRatioInfo, ChromaSamplePosition, DerivedColorInfo, ScanTypeIdc,
};
use splot_core::headers::sequence::{
    BitDepthIdc, ChromaFormatIdc, CroppingWindow, LevelIdx, ProfileIdc, SequenceHeader, Tier,
    TimingInfo,
};

/// The active configuration of one embedded layer.
///
/// The values are equal while the configuration does not change. IDs, offsets and repeated
/// headers have no effect on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StreamInfo {
    /// `seq_profile_idc`.
    pub profile: ProfileIdc,
    /// `seq_level_idx`.
    pub level: LevelIdx,
    /// `seq_tier`.
    pub tier: Tier,
    /// Sample bit depth.
    pub bit_depth: BitDepthIdc,
    /// Chroma format.
    pub chroma_format: ChromaFormatIdc,
    /// Width of the largest coded frame. The header of a frame can set a smaller size.
    pub max_frame_width: u32,
    /// Height of the largest coded frame.
    pub max_frame_height: u32,
    /// The samples at the edges of the largest coded frame that are not for display.
    pub cropping_window: CroppingWindow,
    /// Whether the sequence contains only one picture.
    pub still_picture: bool,
    /// Interlace information. The value is 0 when the stream does not specify it.
    pub scan_type: ScanTypeIdc,
    /// Color code points and range. `None` when the stream does not specify them.
    pub color: Option<DerivedColorInfo>,
    /// Chroma sample position. `None` when the stream does not specify it.
    pub chroma_sample_position: Option<ChromaSamplePosition>,
    /// Sample aspect ratio. `None` when the stream does not specify it.
    pub aspect_ratio: Option<AspectRatioInfo>,
    /// Display timing. `None` when the stream does not specify it. The number of OBUs or
    /// temporal units does not replace it.
    pub timing: Option<TimingInfo>,
}

impl StreamInfo {
    /// The configuration from the sequence header alone.
    pub(crate) const fn new(header: &SequenceHeader) -> Self {
        let general = &header.general;
        Self {
            profile: general.seq_profile_idc,
            level: general.seq_level_idx,
            tier: general.seq_tier,
            bit_depth: general.bit_depth_idc,
            chroma_format: general.chroma_format_idc,
            max_frame_width: general.max_frame_width.get(),
            max_frame_height: general.max_frame_height.get(),
            cropping_window: general.cropping_window,
            still_picture: general.still_picture,
            scan_type: ScanTypeIdc::from_bits(0),
            color: None,
            chroma_sample_position: None,
            aspect_ratio: None,
            timing: None,
        }
    }

    pub(crate) fn with_content(self, content: &EffectiveContentInterpretation<'_>) -> Self {
        let EffectiveContentInterpretation::Signaled { content, .. } = content else {
            return self;
        };
        Self {
            scan_type: content.scan_type_idc,
            color: content.color_description.map(|c| c.derived()),
            chroma_sample_position: content.chroma_sample_position,
            aspect_ratio: content.aspect_ratio,
            timing: content.timing_info,
            ..self
        }
    }

    /// Width and height of the largest frame after the crop. `None` when the cropping window
    /// does not fit the frame.
    pub fn visible_size(&self) -> Option<(u32, u32)> {
        let (w, h, c) = (
            self.max_frame_width,
            self.max_frame_height,
            self.cropping_window,
        );
        let visible = |size: u32, a: u32, b: u32| size.checked_sub(a)?.checked_sub(b);
        Some((visible(w, c.left, c.right)?, visible(h, c.top, c.bottom)?))
            .filter(|&(w, h)| w != 0 && h != 0)
    }
}
