// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::cell::{CellPlane, Written, compound_cells_observed};
use super::super::fullpel_u8::{Views, compound_frame_observed, put_frame_observed};
use super::super::{
    CompoundCells, CompoundPredictor, InterpolationFilter, SubpelPredictParams, UnscaledPut,
    predict_compound_average, predict_compound_intermediate, predict_compound_pair,
    predict_strided,
};
use super::ObserveRoute;
use crate::{BitDepth, CurrentFrameSurface, PlaneSlice, ReconSample, Result};
use splot_core::simd::SimdBackend;

/// Implementation and source window observed during one subpixel prediction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SubpelRoute {
    implementation: &'static str,
    source_window: &'static str,
}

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

struct RouteProbe {
    window: &'static str,
    routes: Vec<SubpelRoute>,
    #[cfg(target_arch = "aarch64")]
    cap: u8,
}

impl Default for RouteProbe {
    fn default() -> Self {
        Self {
            window: "",
            routes: Vec::new(),
            #[cfg(target_arch = "aarch64")]
            cap: 2,
        }
    }
}

impl RouteProbe {
    fn capture<T>(run: impl FnOnce(&mut Self) -> T) -> (T, Vec<SubpelRoute>) {
        let mut probe = Self::default();
        let output = run(&mut probe);
        (output, probe.routes)
    }

    fn checked_single(run: impl FnOnce(&mut Self) -> Result<()>) -> Result<Option<SubpelRoute>> {
        let (output, routes) = Self::capture(run);
        output?;
        Ok(Self::single(&routes))
    }

    fn single(routes: &[SubpelRoute]) -> Option<SubpelRoute> {
        match routes {
            [route] => Some(*route),
            _ => None,
        }
    }
}

impl ObserveRoute for RouteProbe {
    #[cfg(target_arch = "aarch64")]
    fn family_cap(&self) -> u8 {
        self.cap
    }

    fn window(&mut self, route: &'static str) {
        self.window = route;
    }

    fn kernel(&mut self, implementation: &'static str) {
        let route = SubpelRoute {
            implementation,
            source_window: self.window,
        };
        if !self.routes.contains(&route) {
            self.routes.push(route);
        }
    }
}

/// Executes one strided prediction and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn subpel_predict_block_strided_route_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<Option<SubpelRoute>> {
    RouteProbe::checked_single(|probe| {
        predict_strided(backend, reference, params, output, output_stride, probe)
    })
}

#[cfg(target_arch = "aarch64")]
struct FamilyCap<const CAP: u8>;

#[cfg(target_arch = "aarch64")]
impl<const CAP: u8> ObserveRoute for FamilyCap<CAP> {
    #[inline]
    fn family_cap(&self) -> u8 {
        CAP
    }
}

/// Writes one strided prediction with a test-only NEON family cap.
/// Use 0 for MLA, 1 for SDOT, or 2 for USDOT as the upper limit.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[cfg(target_arch = "aarch64")]
pub fn subpel_predict_block_strided_capped_with<const CAP: u8, T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<()> {
    const { assert!(CAP <= 2) };
    predict_strided(
        backend,
        reference,
        params,
        output,
        output_stride,
        &mut FamilyCap::<CAP>,
    )
}

/// Writes one strided prediction with a test-only NEON family cap and reports the selected implementation.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[cfg(target_arch = "aarch64")]
pub fn subpel_predict_block_strided_capped_route_with<
    const CAP: u8,
    T: ReconSample,
    O: ReconSample,
>(
    backend: SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [O],
    output_stride: usize,
) -> Result<Option<SubpelRoute>> {
    const { assert!(CAP <= 2) };
    let mut probe = RouteProbe {
        cap: CAP,
        ..Default::default()
    };
    predict_strided(
        backend,
        reference,
        params,
        output,
        output_stride,
        &mut probe,
    )?;
    Ok(RouteProbe::single(&probe.routes))
}

/// Writes one bilinear byte-to-word prediction and reports its implementation when it runs.
pub fn subpel_predict_bilinear_u8_route_with<T: ReconSample>(
    backend: SimdBackend,
    view: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    output: &mut [u16],
    stride: usize,
) -> Option<SubpelRoute> {
    let mut probe = RouteProbe::default();
    super::super::search_window::predict_bilinear_u8(
        backend, view, params, output, stride, &mut probe,
    );
    RouteProbe::single(&probe.routes)
}

/// Writes one compound intermediate and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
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
    RouteProbe::checked_single(|probe| {
        predict_compound_intermediate(
            backend,
            reference,
            params,
            scratch,
            output,
            output_stride,
            probe,
        )
    })
}

/// Blends a compound predictor and reports its implementation when it runs.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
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
    RouteProbe::checked_single(|probe| {
        predict_compound_average(
            backend,
            reference,
            params,
            pred0,
            cwp_weight,
            scratch,
            output,
            output_stride,
            probe,
        )
    })
}

/// Writes one compound pair and reports the distinct implementation routes in call order.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[expect(clippy::too_many_arguments)]
pub fn subpel_predict_block_compound_pair_route_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    reference0: &PlaneSlice<'_, T>,
    params0: &SubpelPredictParams,
    reference1: &PlaneSlice<'_, T>,
    params1: &SubpelPredictParams,
    cwp_weight: i16,
    output: &mut [O],
    output_stride: usize,
) -> Result<(bool, Vec<SubpelRoute>)> {
    let (result, routes) = RouteProbe::capture(|probe| {
        predict_compound_pair(
            backend,
            reference0,
            params0,
            reference1,
            params1,
            cwp_weight,
            output,
            output_stride,
            probe,
        )
    });
    Ok((result?, routes))
}

/// Writes a frame prediction and reports the distinct implementation routes in call order.
pub fn subpel_put_block_route_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    luma: (&PlaneSlice<'_, T>, UnscaledPut),
    chroma: Option<([&PlaneSlice<'_, T>; 2], UnscaledPut)>,
) -> ([bool; 2], Vec<SubpelRoute>) {
    RouteProbe::capture(|probe| put_frame_observed(backend, surface, interp, luma, chroma, probe))
}

/// Writes a frame compound prediction and reports the distinct implementation routes in call order.
pub fn subpel_compound_block_route_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    cwp_weight: i16,
    luma: (Views<'_, '_, T>, [UnscaledPut; 2]),
    chroma: Option<([Views<'_, '_, T>; 2], [UnscaledPut; 2])>,
) -> ([bool; 2], Vec<SubpelRoute>) {
    RouteProbe::capture(|probe| {
        compound_frame_observed(backend, surface, interp, cwp_weight, luma, chroma, probe)
    })
}

/// Writes a cell program and reports the distinct implementation routes in call order.
pub fn subpel_compound_cells_route_with<T: ReconSample, O: ReconSample>(
    backend: SimdBackend,
    planes: [Option<CellPlane<'_, '_, T, O>>; 2],
    interp: InterpolationFilter,
    size: usize,
    cells: &mut CompoundCells,
    clip: (i16, BitDepth),
) -> (Written, Vec<SubpelRoute>) {
    RouteProbe::capture(|probe| {
        compound_cells_observed(backend, planes, interp, size, cells, clip, probe)
    })
}
