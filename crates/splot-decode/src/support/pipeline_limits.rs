// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Limit-budget helpers for the minimal-tier.

use splot_core::headers::frame::FrameSize;
use splot_core::headers::sequence::ChromaFormatIdc;

use crate::error::Result;
use crate::{DecodeLimitError, DecodeLimitName, DecodeLimitOp};

pub(crate) struct DecodedFrameStorageBudget {
    pub(crate) luma_samples: u64,
    pub(crate) chroma_samples_per_plane: u64,
    pub(crate) decoded_bytes: u64,
}

pub(crate) fn decoded_frame_storage_budget(
    frame_size: FrameSize,
    chroma_format: ChromaFormatIdc,
    bytes_per_sample: u64,
) -> Result<DecodedFrameStorageBudget> {
    let width = u64::from(frame_size.width).div_ceil(8) * 8;
    let height = u64::from(frame_size.height).div_ceil(8) * 8;
    let sample_limit = DecodeLimitName::MaxLumaSamplesPerFrame;
    let byte_limit = DecodeLimitName::MaxDecodedFrameBytes;
    let luma_samples = checked_mul(sample_limit, width, height)?;
    let (chroma_width, chroma_height, chroma_plane_count) = match chroma_format {
        ChromaFormatIdc::Monochrome => (0, 0, 0),
        ChromaFormatIdc::Yuv420 => ((width + 1) >> 1, (height + 1) >> 1, 2),
        ChromaFormatIdc::Yuv422 => ((width + 1) >> 1, height, 2),
        ChromaFormatIdc::Yuv444 => (width, height, 2),
    };
    let chroma_samples_per_plane = checked_mul(sample_limit, chroma_width, chroma_height)?;
    let chroma_samples = checked_mul(sample_limit, chroma_samples_per_plane, chroma_plane_count)?;
    let decoded_samples = checked_add(byte_limit, luma_samples, chroma_samples)?;
    let decoded_bytes = checked_mul(byte_limit, decoded_samples, bytes_per_sample)?;
    Ok(DecodedFrameStorageBudget {
        luma_samples,
        chroma_samples_per_plane,
        decoded_bytes,
    })
}

#[cfg(test)]
#[test]
fn frame_budget_charges_reconstruction_padding_before_allocation() -> Result<()> {
    for bytes_per_sample in [1, 2] {
        let budget = decoded_frame_storage_budget(
            FrameSize::new(480, 270),
            ChromaFormatIdc::Yuv420,
            bytes_per_sample,
        )?;
        assert_eq!(budget.luma_samples, 480 * 272);
        assert_eq!(budget.chroma_samples_per_plane, 240 * 136);
        assert_eq!(budget.decoded_bytes, 195_840 * bytes_per_sample);
    }
    assert!(matches!(
        decoded_frame_storage_budget(FrameSize::new(480, 270), ChromaFormatIdc::Yuv420, u64::MAX),
        Err(crate::DecodeError::Limit { source })
            if matches!(*source, DecodeLimitError::ArithmeticOverflow { .. })
    ));
    Ok(())
}

pub(crate) fn checked_add(
    name: DecodeLimitName,
    left: u64,
    right: u64,
) -> core::result::Result<u64, DecodeLimitError> {
    left.checked_add(right)
        .ok_or(DecodeLimitError::ArithmeticOverflow {
            name,
            op: DecodeLimitOp::Add,
            left,
            right,
        })
}

pub(crate) fn checked_mul(
    name: DecodeLimitName,
    left: u64,
    right: u64,
) -> core::result::Result<u64, DecodeLimitError> {
    left.checked_mul(right)
        .ok_or(DecodeLimitError::ArithmeticOverflow {
            name,
            op: DecodeLimitOp::Mul,
            left,
            right,
        })
}
