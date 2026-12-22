// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain output adapter.

use crate::pipeline::{ActiveFilmGrain, PipelineDecodedFrame, PipelineFrame};
use crate::{DecodeOptions, Result};
use splot_core::simd::SimdBackend;
use splot_recon::{PlanePool, ReconSample, SharedFrame};
use std::sync::Arc;

pub_structs! {
    pub(crate) struct DisplayStorage {
        pub(crate) pool: Arc<PlanePool>, pub(crate) spares: Vec<PipelineDecodedFrame>,
    }
}
impl Drop for DisplayStorage {
    fn drop(&mut self) {
        for frame in self.spares.drain(..) {
            frame.recycle(&self.pool);
        }
    }
}
impl PipelineDecodedFrame {
    pub(crate) fn apply_grain(
        &self,
        backend: SimdBackend,
        kernels: splot_recon::KernelSelection,
        grain: Option<&ActiveFilmGrain>,
        pool: &Arc<PlanePool>,
        spare: Option<Self>,
    ) -> Result<Self> {
        Ok(match (self, spare) {
            (Self::Eight(f), Some(Self::Eight(o))) => {
                Self::Eight(display(backend, kernels, f, grain, pool, Some(o))?)
            }
            (Self::Ten(f), Some(Self::Ten(o))) => {
                Self::Ten(display(backend, kernels, f, grain, pool, Some(o))?)
            }
            (Self::Eight(f), _) => Self::Eight(display(backend, kernels, f, grain, pool, None)?),
            (Self::Ten(f), _) => Self::Ten(display(backend, kernels, f, grain, pool, None)?),
        })
    }
    pub(super) fn recycle_display(
        self,
        output: &PipelineFrame,
        options: &DecodeOptions,
        storage: &mut DisplayStorage,
    ) {
        if output.output_grain(options).is_some() {
            storage.spares.push(self);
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
    kernels: splot_recon::KernelSelection,
    frame: &SharedFrame<T>,
    grain: Option<&ActiveFilmGrain>,
    pool: &Arc<PlanePool>,
    previous: Option<SharedFrame<T>>,
) -> Result<SharedFrame<T>> {
    let Some(grain) = grain else {
        return Ok(frame.share());
    };
    let (spare, shell) = previous
        .and_then(SharedFrame::into_frame_and_shell)
        .map(|(f, s)| (f.into_plane_samples(), s))
        .unwrap_or_default();
    let grained = splot_recon::apply_film_grain_into_with(
        backend,
        kernels,
        frame.get(),
        &grain.model,
        grain.grain_seed,
        spare.with_pool(Some(pool)),
    )?;
    Ok(SharedFrame::new_in(shell, grained))
}
fn recycle<T: ReconSample>(frame: SharedFrame<T>, pool: &Arc<PlanePool>) {
    if let Some(frame) = frame.into_inner() {
        frame.into_plane_samples().with_pool(Some(pool)).release();
    }
}
