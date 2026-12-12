// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain output adapter.

use crate::pipeline::{ActiveFilmGrain, DecodeSession, PipelineDecodedFrame, PipelineFrame};
use crate::{DecodeOptions, Result};
use splot_core::simd::SimdBackend;
use splot_recon::{FramePlaneSamples, PlanePool, ReconSample, SharedFrame};
use std::sync::Arc;

impl PipelineDecodedFrame {
    pub(crate) fn apply_grain(
        &self,
        backend: SimdBackend,
        grain: Option<&ActiveFilmGrain>,
        pool: Option<&Arc<PlanePool>>,
    ) -> Result<Self> {
        Ok(match self {
            Self::Eight(f) => Self::Eight(display(backend, f, grain, pool)?),
            Self::Ten(f) => Self::Ten(display(backend, f, grain, pool)?),
        })
    }

    pub(super) fn recycle_display(
        self,
        output: &PipelineFrame,
        options: &DecodeOptions,
        session: &DecodeSession,
    ) {
        if output.output_grain(options).is_some()
            && let Some(pool) = session.planes()
        {
            self.recycle(&pool);
        }
    }

    pub(crate) fn recycle(self, pool: &Arc<PlanePool>) {
        match self {
            Self::Eight(frame) => recycle(frame, pool),
            Self::Ten(frame) => recycle(frame, pool),
        }
    }
}

fn display<T: ReconSample>(
    backend: SimdBackend,
    frame: &SharedFrame<T>,
    grain: Option<&ActiveFilmGrain>,
    pool: Option<&Arc<PlanePool>>,
) -> Result<SharedFrame<T>> {
    let Some(grain) = grain else {
        return Ok(frame.share());
    };
    let spare = FramePlaneSamples::default().with_pool(pool);
    let grained = splot_recon::apply_film_grain_into_with(
        backend,
        splot_recon::KernelSelection::default(),
        frame.get(),
        &grain.model,
        grain.grain_seed,
        spare,
    )?;
    Ok(SharedFrame::new(grained))
}

fn recycle<T: ReconSample>(frame: SharedFrame<T>, pool: &Arc<PlanePool>) {
    if let Some(frame) = frame.into_inner() {
        frame.into_plane_samples().with_pool(Some(pool)).release();
    }
}
