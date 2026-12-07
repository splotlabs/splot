// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact `Display` formatting checks for [`ReconError`].

use super::*;

#[test]
fn recon_error_display_covers_all_variants() {
    let sz = |w, h| ErrorSize::from(PlaneSize::new(w, h).unwrap());
    let rc = |x, y, w, h| ErrorRect::from(PlaneRect::new(x, y, w, h).unwrap());
    let cases = [
        (
            ReconError::UnsupportedBitDepthIdc { idc: 7 },
            "unsupported AV2 bit_depth_idc 7; expected 0 or 1",
        ),
        (
            ReconError::UnsupportedChromaFormatIdc { idc: 9 },
            "unsupported AV2 chroma_format_idc 9; expected 0 through 3",
        ),
        (
            ReconError::ZeroDimension {
                field: "plane width",
            },
            "plane width must be greater than zero",
        ),
        (
            ReconError::ArithmeticOverflow {
                context: "chroma width",
            },
            "arithmetic overflow while deriving chroma width",
        ),
        (
            ReconError::StrideTooSmall {
                stride_samples: 3,
                storage_width: 5,
            },
            "plane stride 3 samples is smaller than storage width 5",
        ),
        (
            ReconError::BufferLengthMismatch {
                expected: 11,
                actual: 13,
            },
            "plane buffer length mismatch: expected 11 samples, got 13",
        ),
        (
            ReconError::VisibleRectOutOfBounds {
                storage: sz(20, 30),
                rect: rc(1, 2, 3, 4),
            },
            "visible rectangle x=1 y=2 width=3 height=4 is outside storage 20x30",
        ),
        (
            ReconError::CropOriginNotAligned {
                x: 5,
                y: 7,
                subsampling_x: 1,
                subsampling_y: 0,
            },
            "luma crop origin (5, 7) is not aligned to subsampling (1, 0)",
        ),
        (
            ReconError::MissingChromaPlane { plane: PlaneId::U },
            "missing required chroma plane U",
        ),
        (
            ReconError::UnexpectedChromaPlane { plane: PlaneId::V },
            "unexpected chroma plane V for monochrome output",
        ),
        (
            ReconError::PlaneSizeMismatch {
                plane: PlaneId::U,
                expected: sz(8, 16),
                actual: sz(9, 17),
            },
            "plane U visible size mismatch: expected 8x16, got 9x17",
        ),
        (
            ReconError::PlaneStorageSizeMismatch {
                plane: PlaneId::U,
                expected: sz(8, 16),
                actual: sz(9, 17),
            },
            "plane U storage size mismatch: expected 8x16, got 9x17",
        ),
        (
            ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten,
            },
            "sample type u8 cannot represent 10-bit decoded output",
        ),
        (
            ReconError::SampleOutOfRange {
                plane: PlaneId::V,
                sample_index: 42,
                value: 1000,
                max: 1023,
            },
            "plane V sample 42 value 1000 exceeds maximum 1023",
        ),
        (
            ReconError::SampleValueUnsupportedStorage {
                sample_type: "u8",
                value: 300,
                max: 255,
            },
            "sample value 300 cannot be represented by u8; maximum is 255",
        ),
        (
            ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::U,
                context: "samples",
            },
            "failed to allocate U samples",
        ),
        (
            ReconError::WorkspaceRectOutOfBounds {
                plane: PlaneId::U,
                storage: sz(64, 48),
                rect: rc(1, 2, 3, 4),
            },
            "current-frame workspace U rectangle x=1 y=2 width=3 height=4 is outside storage 64x48",
        ),
        (
            ReconError::InvalidReferenceStoreCapacity {
                capacity: 20,
                max_slots: 16,
            },
            "reference frame store capacity 20 is outside 1..=16",
        ),
        (
            ReconError::InvalidReferenceSlotIndex {
                index: 17,
                max_slots: 16,
            },
            "reference slot index 17 is outside 0..16",
        ),
        (
            ReconError::ReferenceSlotOutOfBounds {
                slot: ReferenceSlot::new(5).unwrap(),
                capacity: 4,
            },
            "reference slot 5 is outside store capacity 4",
        ),
        (
            ReconError::InvalidParameter {
                context: "tx shape",
            },
            "invalid reconstruction parameter: tx shape",
        ),
        (
            ReconError::InvalidBounds {
                context: "clip rect",
            },
            "invalid reconstruction bounds: clip rect",
        ),
    ];
    for (err, expected) in cases {
        assert_eq!(err.to_string(), expected);
    }
}
