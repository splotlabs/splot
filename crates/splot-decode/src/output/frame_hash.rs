// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Check of output pictures against their decoded frame hash metadata (AV2 § 6.16.13).

use md5::{Digest as _, Md5};
use splot_core::headers::metadata::{MetadataDecodedFrameHash, MetadataPayload};
use splot_core::simd::SimdBackend;
use splot_recon::{DecodedFrame, PlaneId, ReconSample, for_each_sample_byte_chunk};

use crate::DecodeOptions;
use crate::error::Result;
use crate::pipeline::{PipelineDecodedFrame, PipelineFrame};

pub_enums! {
    /// What [`DecodeOptions::verify_frame_hashes`] found for a picture that has a decoded frame hash.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum FrameHashCheck {
        /// The decoded samples have the hash; a picture with several hashes has at least one that was checked.
        Verified,
        /// Not checked: the `hash_type` is reserved.
        ReservedHashType,
        /// Not checked: the hash includes film grain, and the output leaves film grain out.
        FilmGrainSkipped,
        /// Not checked: `is_monochrome` of the hash differs from the picture.
        PlaneCountDiffers,
    }
}
pub_structs! {
    /// An output picture whose samples do not have the hash that the stream carries for them.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
    #[error(
        "output frame {output_index}{}: the stream carries {:032x}, the decoded samples have {:032x}",
        .plane.map_or(String::new(), |plane| format!(", plane {}", plane.name())),
        u128::from_be_bytes(*.carried), u128::from_be_bytes(*.decoded)
    )]
    #[non_exhaustive]
    pub struct DecodeFrameHashMismatch {
        /// Zero-based index of the picture in the output.
        pub output_index: u64,
        /// The hash includes film grain (`has_grain`).
        pub has_grain: bool,
        /// Plane of the hash; `None` for one hash of all planes.
        pub plane: Option<PlaneId>,
        /// MD5 that the stream carries.
        pub carried: [u8; 16],
        /// MD5 of the decoded samples.
        pub decoded: [u8; 16],
    }
}

crate::impl_reason_labels!(pub FrameHashCheck {
    Verified => "verified", ReservedHashType => "reserved_hash_type",
    FilmGrainSkipped => "film_grain_skipped", PlaneCountDiffers => "plane_count_differs",
});

/// Compares `frame`, which is output as `samples`, with each decoded frame hash in its metadata.
#[cold]
pub(crate) fn check(
    backend: SimdBackend,
    options: &DecodeOptions,
    output_index: u64,
    frame: &PipelineFrame,
    samples: &PipelineDecodedFrame,
) -> Result<Option<FrameHashCheck>> {
    let mut status = None;
    for unit in &frame.output_effects.metadata {
        let MetadataPayload::DecodedFrameHash(hash) = &unit.payload else {
            continue;
        };
        let found = if hash.hash_type != 0 {
            FrameHashCheck::ReservedHashType
        } else if hash.has_grain && frame.display_grain.is_some() && options.skip_film_grain() {
            FrameHashCheck::FilmGrainSkipped
        } else if hash.per_plane
            && hash.is_monochrome != samples.info().pixel_format().is_monochrome()
        {
            FrameHashCheck::PlaneCountDiffers
        } else {
            let clean;
            let samples = if hash.has_grain {
                samples
            } else {
                clean = frame.ready_frame()?;
                &clean
            };
            match samples {
                PipelineDecodedFrame::Eight(f) => compare(backend, output_index, hash, f.get())?,
                PipelineDecodedFrame::Ten(f) => compare(backend, output_index, hash, f.get())?,
            }
            FrameHashCheck::Verified
        };
        status = status
            .filter(|&s| s == FrameHashCheck::Verified)
            .or(Some(found));
    }
    Ok(status)
}

fn compare<T: ReconSample>(
    backend: SimdBackend,
    output_index: u64,
    hash: &MetadataDecodedFrameHash,
    frame: &DecodedFrame<T>,
) -> Result<()> {
    let equal = |plane, carried, decoded: [u8; 16]| {
        if carried == decoded {
            return Ok(());
        }
        Err(DecodeFrameHashMismatch {
            output_index,
            has_grain: hash.has_grain,
            plane,
            carried,
            decoded,
        })
    };
    let (mut md5, mut plane_hashes) = (Md5::new(), hash.plane_hashes.iter());
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        for row in frame.plane(id).into_iter().flat_map(|p| p.visible_rows()) {
            for_each_sample_byte_chunk(backend, frame.bit_depth(), row, |b| md5.update(b));
        }
        if let Some(&carried) = plane_hashes.next() {
            equal(Some(id), carried, md5.finalize_reset().into())?;
        }
    }
    if let Some(carried) = hash.frame_hash {
        equal(None, carried, md5.finalize().into())?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "frame_hash_tests.rs"]
mod tests;
