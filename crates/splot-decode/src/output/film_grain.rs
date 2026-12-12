// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain output adapter.

use std::sync::Arc;

use splot_core::simd::SimdBackend;
use splot_recon::{DecodedFrame, FramePlaneSamples, PlanePool, ReconSample};

use crate::pipeline::{ActiveFilmGrain, PipelineDecodedFrame};
use crate::{PictureFrame, Result};

/// Keep the last grained frame at each bit depth to reuse its planes.
#[derive(Default)]
pub(crate) struct GrainPlanes {
    eight: Option<DecodedFrame<u8>>,
    ten: Option<DecodedFrame<u16>>,
}

impl GrainPlanes {
    pub(crate) fn display<'a>(
        &'a mut self,
        backend: SimdBackend,
        frame: &'a PipelineDecodedFrame,
        grain: Option<&ActiveFilmGrain>,
        pool: &Arc<PlanePool>,
    ) -> Result<PictureFrame<'a>> {
        Ok(match frame {
            PipelineDecodedFrame::Eight(frame) => {
                PictureFrame::Eight(display(backend, frame, grain, &mut self.eight, pool)?)
            }
            PipelineDecodedFrame::Ten(frame) => {
                PictureFrame::Ten(display(backend, frame, grain, &mut self.ten, pool)?)
            }
        })
    }
}

fn display<'a, T: ReconSample>(
    backend: SimdBackend,
    frame: &'a DecodedFrame<T>,
    grain: Option<&ActiveFilmGrain>,
    previous: &'a mut Option<DecodedFrame<T>>,
    pool: &Arc<PlanePool>,
) -> Result<&'a DecodedFrame<T>> {
    let Some(grain) = grain else {
        return Ok(frame);
    };
    let spare = previous
        .take()
        .map(DecodedFrame::into_plane_samples)
        .unwrap_or_default();
    Ok(previous.insert(apply(backend, frame, grain, spare.with_pool(Some(pool)))?))
}

/// Applies `grain` to `frame` into `spare` using `backend`.
pub(crate) fn apply<T: ReconSample>(
    backend: SimdBackend,
    frame: &DecodedFrame<T>,
    grain: &ActiveFilmGrain,
    spare: FramePlaneSamples<T>,
) -> Result<DecodedFrame<T>> {
    Ok(splot_recon::apply_film_grain_into_with(
        backend,
        splot_recon::KernelSelection::default(),
        frame,
        &grain.model,
        grain.grain_seed,
        spare,
    )?)
}
