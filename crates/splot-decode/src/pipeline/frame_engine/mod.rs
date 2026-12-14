// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The unified generic AV2 §7 frame-decode engine.

use splot_core::annexb::ObuEnvelope;
use splot_core::headers::frame::FrameHeaderCore;
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{BitDepth, ReconSample};

use crate::prediction::inter::{self, InterReferenceState};
use crate::{DecodeOptions, DecodePlannedObu, Result};

pub(crate) mod finish;
pub mod intra;

pub(crate) enum FrameSetup<'a, T: ReconSample> {
    Intra,
    Inter(&'a InterReferenceState<T>),
}

#[expect(clippy::too_many_arguments)]
pub(crate) fn walk_frame<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    scratch: &mut inter::InterDecodeScratch<T>,
    candidate: &DecodePlannedObu,
    bytes: crate::bitstream::byte_stream::SourceBytes<'_>,
    env: ObuEnvelope<'_>,
    core: std::sync::Arc<FrameHeaderCore>,
    seq: &SequenceHeader,
    options: &DecodeOptions,
    setup: &FrameSetup<'_, T>,
    bd: BitDepth,
    products: &mut inter::FrameProductWriters,
) -> Result<finish::FrameWalk<T>> {
    match *setup {
        FrameSetup::Inter(r) => inter::walk_inter_frame(
            backend, scratch, candidate, bytes, env, core, seq, options, r, bd, products,
        ),
        FrameSetup::Intra => intra::walk_intra_frame::<T>(
            backend, scratch, candidate, bytes, env, core, seq, options, bd, products,
        ),
    }
}
