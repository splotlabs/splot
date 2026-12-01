// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.21.7 display film-grain output adapter.

use splot_core::simd::SimdBackend;
use splot_recon::{DecodedFrame, FramePlaneSamples, ReconSample};

use crate::Result;
use crate::pipeline::{ActiveFilmGrain, PipelineDecodedFrame};

/// The grained planes of the last displayed frame, kept for the next one.
#[derive(Default)]
pub(crate) struct GrainPlanes {
    pub(crate) eight: FramePlaneSamples<u8>,
    pub(crate) ten: FramePlaneSamples<u16>,
}

/// Applies `grain` to `frame` into `spare` using `backend` and the wider
/// kernels of `kernels`.
pub(crate) fn apply<T: ReconSample>(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    frame: &DecodedFrame<T>,
    grain: &ActiveFilmGrain,
    spare: FramePlaneSamples<T>,
) -> Result<DecodedFrame<T>> {
    Ok(splot_recon::apply_film_grain_into_with(
        backend,
        kernels,
        frame,
        &grain.model,
        grain.grain_seed,
        spare,
    )?)
}

/// Gives `write` the displayed form of `frame`: the frame itself, or a grained
/// copy in the `spare` planes, which keep its storage for the next frame.
pub(crate) fn write_display<T: ReconSample>(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    frame: &DecodedFrame<T>,
    grain: Option<&ActiveFilmGrain>,
    spare: &mut FramePlaneSamples<T>,
    write: impl FnOnce(&DecodedFrame<T>) -> Result<()>,
) -> Result<()> {
    let Some(grain) = grain else {
        return write(frame);
    };
    let grained = apply(backend, kernels, frame, grain, core::mem::take(spare))?;
    let written = write(&grained);
    *spare = grained.into_plane_samples();
    written
}

/// Dispatches [`write_display`] across 8-bit and 10-bit pipeline frames.
#[expect(clippy::too_many_arguments)]
pub(crate) fn write_pipeline_display<C: ?Sized>(
    backend: SimdBackend,
    kernels: splot_recon::KernelSelection,
    frame: &PipelineDecodedFrame,
    grain: Option<&ActiveFilmGrain>,
    spare: &mut GrainPlanes,
    ctx: &mut C,
    write_eight: impl FnOnce(&mut C, &DecodedFrame<u8>) -> Result<()>,
    write_ten: impl FnOnce(&mut C, &DecodedFrame<u16>) -> Result<()>,
) -> Result<()> {
    match frame {
        PipelineDecodedFrame::Eight(frame) => write_display(
            backend,
            kernels,
            frame.get(),
            grain,
            &mut spare.eight,
            |display| write_eight(ctx, display),
        ),
        PipelineDecodedFrame::Ten(frame) => write_display(
            backend,
            kernels,
            frame.get(),
            grain,
            &mut spare.ten,
            |display| write_ten(ctx, display),
        ),
    }
}
