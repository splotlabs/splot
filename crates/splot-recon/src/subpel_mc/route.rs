// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

pub(super) trait ObserveRoute {
    #[inline]
    fn window(&mut self, _route: &'static str) {}

    #[inline]
    fn kernel(&mut self, _implementation: &'static str) {}
}

impl ObserveRoute for () {}

#[cfg(feature = "test-oracle")]
use super::{
    CompoundPredictor, SubpelPredictParams, predict_compound_average,
    predict_compound_intermediate, predict_strided,
};
#[cfg(feature = "test-oracle")]
use crate::{PlaneSlice, ReconSample, Result};
#[cfg(feature = "test-oracle")]
use splot_core::simd::SimdBackend;

/// Implementation and source window observed during one subpixel prediction.
#[cfg(feature = "test-oracle")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubpelRoute {
    implementation: &'static str,
    source_window: &'static str,
}

#[cfg(feature = "test-oracle")]
impl SubpelRoute {
    /// Returns the implementation used by the prediction.
    pub const fn implementation(self) -> &'static str {
        self.implementation
    }

    /// Returns the source window used by the prediction.
    pub const fn source_window(self) -> &'static str {
        self.source_window
    }
}

#[cfg(feature = "test-oracle")]
#[derive(Default)]
struct RouteProbe {
    window: &'static str,
    route: Option<SubpelRoute>,
}

#[cfg(feature = "test-oracle")]
impl ObserveRoute for RouteProbe {
    fn window(&mut self, route: &'static str) {
        self.window = route;
    }

    fn kernel(&mut self, implementation: &'static str) {
        self.route = Some(SubpelRoute {
            implementation,
            source_window: self.window,
        });
    }
}

/// Executes one strided prediction and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[cfg(feature = "test-oracle")]
#[doc(hidden)]
pub fn subpel_predict_block_strided_route_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<Option<SubpelRoute>> {
    let mut probe = RouteProbe::default();
    predict_strided(
        backend,
        reference,
        params,
        output,
        output_stride,
        &mut probe,
    )?;
    Ok(probe.route)
}

/// Writes one compound intermediate and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[cfg(feature = "test-oracle")]
#[doc(hidden)]
pub fn subpel_predict_block_compound_intermediate_route_with<
    T: ReconSample,
    P: CompoundPredictor,
>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    scratch: Option<&mut [i16]>,
    output: &mut [P],
    output_stride: usize,
) -> Result<Option<SubpelRoute>> {
    let mut probe = RouteProbe::default();
    predict_compound_intermediate(
        backend,
        reference,
        params,
        scratch,
        output,
        output_stride,
        &mut probe,
    )?;
    Ok(probe.route)
}

/// Blends a compound predictor and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[cfg(feature = "test-oracle")]
#[doc(hidden)]
#[expect(clippy::too_many_arguments)]
pub fn subpel_predict_block_compound_average_route_with<
    T: ReconSample,
    P: CompoundPredictor,
    O: ReconSample,
>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    pred0: &[P],
    cwp_weight: i16,
    scratch: Option<&mut [i16]>,
    output: &mut [O],
    output_stride: usize,
) -> Result<Option<SubpelRoute>> {
    let mut probe = RouteProbe::default();
    predict_compound_average(
        backend,
        reference,
        params,
        pred0,
        cwp_weight,
        scratch,
        output,
        output_stride,
        &mut probe,
    )?;
    Ok(probe.route)
}
