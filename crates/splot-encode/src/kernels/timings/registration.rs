// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Level, Simd as _, dispatch};
use std::cell::LazyCell;
use std::fmt::{Arguments, Debug};

use super::kernel_timing::{checked_case, fingerprint, selected_case};
use super::{
    BitDepth, BlockDims, EncoderKernels as _, Fixture, KernelSource, ReconSample, ScalarKernels,
    WideProducts,
};
use super::{
    MASK_LENGTHS, bilinear, black_box, build_backend, bytes, cctx, distortion, kernels, motion,
};

fn encoder_level() -> Level {
    crate::kernels::encode_simd!(simd => simd.level())
}

fn encoder_isa() -> &'static str {
    super::level_name(encoder_level())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Direct,
    Bound,
    Production,
}

#[derive(Clone, Copy)]
pub(in crate::kernels) struct Implementation<'a> {
    name: &'a str,
    source: KernelSource<'a>,
    backend: &'a str,
    boundary: Boundary,
}

impl<'a> Implementation<'a> {
    fn new(name: &'a str, source: KernelSource<'a>) -> Self {
        Self {
            name,
            source,
            backend: match source {
                KernelSource::NativeSimd(isa) | KernelSource::GenericSimd(isa) => isa,
                _ => build_backend(),
            },
            boundary: Boundary::Direct,
        }
    }

    pub(in crate::kernels) fn wide_generic(name: &'a str) -> Self {
        Self::new(name, KernelSource::generic("avx512"))
    }

    pub(in crate::kernels) fn with_v4(name: &'a str, eligible: bool) -> Self {
        if eligible && crate::test_simd_backend().name() == "avx512" {
            Self::new(name, KernelSource::NativeSimd("avx512"))
        } else {
            name.into()
        }
    }

    pub(in crate::kernels) fn offset_row(native: bool, count: usize) -> Self {
        let name = "encoder-sad-row-offsets";
        if native && (3..=5).contains(&count) {
            Self::new(
                name,
                KernelSource::NativeSimd(if cfg!(target_arch = "aarch64") {
                    "neon"
                } else {
                    "sse2"
                }),
            )
        } else if native {
            Self::new(
                name,
                KernelSource::NativeSimd(crate::test_simd_backend().name()),
            )
        } else {
            name.into()
        }
    }

    pub(in crate::kernels) fn production(mut self) -> Self {
        self.boundary = Boundary::Production;
        self
    }

    fn bound(mut self, backend: &'a str) -> Self {
        self.backend = backend;
        self.boundary = Boundary::Bound;
        self
    }
}

impl<'a> From<&'a str> for Implementation<'a> {
    fn from(name: &'a str) -> Self {
        Self::new(name, KernelSource::generic(encoder_isa()))
    }
}

pub(in crate::kernels) struct Workload<F> {
    depth: BitDepth,
    name: String,
    operation: &'static str,
    fields: String,
    input_fingerprint: LazyCell<u64, F>,
}

impl<F: FnOnce() -> u64> Workload<F> {
    pub(in crate::kernels) fn new(
        depth: BitDepth,
        name: &str,
        operation: &'static str,
        fields: Arguments<'_>,
        digest: F,
    ) -> Self {
        Self {
            depth,
            name: name.to_owned(),
            operation,
            fields: fields.to_string(),
            input_fingerprint: LazyCell::new(digest),
        }
    }

    pub(in crate::kernels) fn checked<'a, S, R>(
        &self,
        name: &str,
        implementation: impl Into<Implementation<'a>>,
        initial: impl FnOnce() -> S,
        run: impl FnMut(&mut S) -> R,
        check: impl FnOnce(&str, &S, R),
    ) {
        let depth = self.depth.bits();
        let id = format!("encode/{depth}/{}", self.name);
        let label = if name.is_empty() {
            &id
        } else {
            &format!("{id}/{name}")
        };
        if !selected_case(label) {
            return;
        }
        let requested_policy = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| String::from("auto"));
        let parsed_policy = crate::parse_simd_policy(&requested_policy).unwrap_or_else(|| {
            panic!("Unsupported SPLOT_SIMD={requested_policy} for {label}");
        });
        let resolved = splot_core::simd::resolve_backend(parsed_policy)
            .unwrap_or_else(|err| panic!("Failed to resolve SPLOT_SIMD={requested_policy}: {err}"));
        let implementation = implementation.into();
        let timing = match implementation.boundary {
            Boundary::Direct => "",
            Boundary::Bound | Boundary::Production => r#","timed_work":"complete-operation""#,
        };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{depth},"operation":"{}","cache_mode":"repeated",{}{timing}}}"#,
            self.operation, self.fields
        );
        let resolved_backend = if implementation.boundary == Boundary::Production
            && !matches!(implementation.source, KernelSource::Reference)
        {
            if crate::test_simd_backend().kind() == splot_core::simd::SelectedBackend::Avx512 {
                resolved.name()
            } else {
                resolved.without_avx512().name()
            }
        } else {
            implementation.backend
        };
        let fixture = Fixture {
            workload_id: &id,
            descriptor: &descriptor,
            input_fingerprint: *self.input_fingerprint,
            requested_policy: parsed_policy.as_str(),
            resolved_backend,
            implementation: implementation.name,
            source: implementation.source,
            production_dispatch: implementation.boundary == Boundary::Production
                && !matches!(implementation.source, KernelSource::Reference),
        };
        checked_case(label, &fixture, &mut initial(), run, |state, result| {
            check(label, state, result);
        });
    }

    fn variant<'a, S: Debug + PartialEq, R: Debug + PartialEq>(
        &self,
        name: &str,
        implementation: impl Into<Implementation<'a>>,
        initial: impl Fn() -> S,
        run: impl Fn(&mut S) -> R,
        oracle: impl Fn(&mut S) -> R,
    ) {
        self.checked(
            name,
            implementation,
            &initial,
            run,
            |label, state, result| {
                let mut expected = initial();
                assert_eq!(result, oracle(&mut expected), "{label}, return value");
                assert_eq!(state, &expected, "{label}, output state");
            },
        );
    }

    pub(in crate::kernels) fn pair<'a, S: Debug + PartialEq, R: Debug + PartialEq>(
        &self,
        implementation: impl Into<Implementation<'a>>,
        initial: impl Fn() -> S,
        scalar: impl Fn(&mut S) -> R,
        simd: impl Fn(&mut S) -> R,
    ) {
        let implementation = implementation.into();
        let reference_id = format!("scalar-reference.{}", self.operation);
        let reference = Implementation {
            boundary: implementation.boundary,
            ..Implementation::new(&reference_id, KernelSource::Reference)
        };
        self.variant("simd", implementation, &initial, &simd, &scalar);
        self.variant("reference", reference, &initial, &scalar, &simd);
    }

    pub(in crate::kernels) fn entry<'a, S: Debug + PartialEq, R: Debug + PartialEq>(
        &self,
        implementation: impl Into<Implementation<'a>>,
        initial: impl Fn() -> S,
        scalar: impl Fn(&mut S) -> R,
        simd: impl Fn(&mut S) -> R,
    ) {
        self.pair(implementation.into().production(), initial, scalar, simd);
    }

    pub(in crate::kernels) fn bound<S: Debug + PartialEq, R: Debug + PartialEq>(
        &self,
        (name, implementation): (&str, &str),
        initial: impl Fn() -> S,
        run: impl Fn(&mut S) -> R,
        oracle: impl Fn(&mut S) -> R,
    ) {
        self.variant(
            name,
            Implementation::from(implementation).bound(encoder_isa()),
            initial,
            run,
            oracle,
        );
    }

    fn restore_control<S: Debug + PartialEq>(
        &self,
        operation: &'static str,
        fields: &str,
        digest: impl FnOnce() -> u64,
        initial: impl FnOnce() -> S,
        restore: impl FnMut(&mut S),
        expected: impl FnOnce() -> S,
    ) {
        Workload::new(
            self.depth,
            &format!("{}/restore", self.name),
            operation,
            format_args!(r#"{fields},"mutable_state":"copy-only""#),
            digest,
        )
        .checked(
            "",
            Implementation::new("copy-only", KernelSource::Control),
            initial,
            restore,
            |label, state, ()| assert_eq!(*state, expected(), "{label}, restored state"),
        );
    }
}

macro_rules! pair {
    ($case:expr, $id:expr, $initial:expr, |$kernel:ident, $state:pat_param| $body:expr) => {
        $case.entry(
            $id,
            $initial,
            |$state| {
                let $kernel = &ScalarKernels;
                $body
            },
            |$state| {
                let $kernel = kernels();
                $body
            },
        );
    };
}

mod search;
mod statistics;
mod transform;
mod wiener_cases;

pub(super) fn register(depth: BitDepth) {
    let source = super::samples(8 * 1280, depth, 1);
    let prediction = super::samples(8 * 1440, depth, 7);
    let residual: Vec<_> = source
        .iter()
        .zip(&prediction)
        .take(4096)
        .map(|(&x, &y)| i32::from(x) - i32::from(y))
        .collect();
    match depth {
        BitDepth::Eight => sample_cases(depth, &bytes(&source), &bytes(&prediction)),
        BitDepth::Ten => sample_cases(depth, &source, &prediction),
    }
    search::motion_cases(depth, &source, &prediction);
    let (source, prediction) = (&source[..2048], &prediction[..2048]);
    let coefficients = &residual[..256];
    let reverse: Vec<_> = coefficients.iter().copied().rev().collect();
    mask_moment_cases(depth, &source[..256], coefficients, &reverse);
    cctx_cases(depth, coefficients, &reverse);
    transform::register(depth, source, prediction, &residual);
    search::register(depth, source, prediction);
    statistics::register(depth, source);
    wiener_cases::register(depth);
}

fn sample_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    activity_cases(depth, source, prediction);
    distortion_cases(depth, source, prediction);
    block8_cases(depth, source, prediction);
    bilinear_cases(depth, source, prediction);
    diff_masks(depth, source, prediction);
}

fn activity_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    use crate::kernels::activity::{ActivityFilter, activity_sums, tests::scalar};
    use splot_recon::PlaneSlice;
    let backend = crate::simd_backend();
    for (width, height, block, coarse, second_order) in [
        (64, 48, 4, false, false),
        (128, 64, 12, false, true),
        (119, 65, 16, false, true),
        (128, 64, 96, true, false),
        (119, 65, 96, true, true),
    ] {
        let len = width * height;
        let inputs = [&source[..len], &prediction[..len], &source[257..257 + len]];
        let [frame, last, older] =
            inputs.map(|v| PlaneSlice::from_contiguous(v, width, height).unwrap());
        let filter = ActivityFilter {
            block,
            coarse,
            second_order,
        };
        let kind = if coarse { "coarse" } else { "fine" };
        let order = if second_order { 2 } else { 1 };
        let name = format!("activity/{kind}/{width}x{height}/order-{order}");
        let workload = Workload::new(
            depth,
            &name,
            "activity-sums",
            format_args!(
                r#""shape":[{width},{height}],"pixels":{len},"block":{block},"coarse":{coarse},"temporal_order":{order},"seeds":[1,7],"history_offset":257"#
            ),
            || {
                fingerprint(
                    inputs
                        .into_iter()
                        .flatten()
                        .flat_map(|v| v.to_u16().to_le_bytes()),
                )
            },
        );
        let isa = encoder_isa();
        #[cfg(target_arch = "x86_64")]
        let isa = if filter.strip_token(backend, width).is_some() {
            "avx512"
        } else {
            isa
        };
        workload.entry(
            Implementation::new("encoder-activity-sums", KernelSource::generic(isa)),
            || (),
            |()| scalar((width, height), inputs.map(Some), filter),
            |()| activity_sums(backend, frame, [Some(last), Some(older)], filter),
        );
    }
}

fn sample_words<'a, T: ReconSample>(
    source: &'a [T],
    prediction: &'a [T],
) -> impl Iterator<Item = u8> + 'a {
    let samples = source.iter().chain(prediction);
    samples.flat_map(|x| x.to_u16().to_le_bytes())
}

/// The 8x8 kernels that a search calls without the kernel table.
fn block8_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    let backend = crate::simd_backend();
    let (dims, stride) = (BlockDims::SQUARE_8, 77);
    let (src, pred) = (&source[..7 * stride + 8], &prediction[..7 * stride + 10]);
    let workload = |name, op, offsets| {
        Workload::new(
            depth,
            name,
            op,
            format_args!(
                r#""shape":[8,8],"strides":[{stride},{stride}],"sample_bytes":{},"offsets":{offsets},"seeds":[1,7]"#,
                size_of::<T>()
            ),
            || fingerprint(sample_words(src, pred)),
        )
    };
    workload("sad8x8/3-offsets", "sad8x8", "[0,1,2]").entry(
        "encoder-sad8x8",
        || (),
        |()| [0, 1, 2].map(|x| ScalarKernels.sad(src, stride, &pred[x..], stride, dims)),
        |()| {
            motion::sad8x8(
                backend,
                (black_box(src), stride),
                (black_box(pred), stride),
                [0, 1, 2],
            )
        },
    );
    workload("satd8x8", "satd8x8", "[0]").entry(
        "encoder-satd8x8",
        || (),
        |()| ScalarKernels.satd(src, stride, pred, stride, dims),
        |()| {
            distortion::satd_with(
                backend,
                (black_box(src), stride),
                (black_box(pred), stride),
                dims,
            )
        },
    );
}

fn bilinear_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    let backend = crate::simd_backend();
    for side in [4, 8, 16, 32, 64] {
        let (dims, stride) = (BlockDims::new(side, side).unwrap(), side + 21);
        let src = &source[..(side - 1) * stride + side];
        let pred = &prediction[..=side * stride + side];
        for frac in [(4, 0), (0, 4), (3, 0), (0, 3), (4, 4), (3, 5)] {
            let (xf, yf) = frac;
            Workload::new(
                depth,
                &format!("bilinear_sad/{side}/{xf}-{yf}"),
                "bilinear-sad",
                format_args!(
                    r#""shape":[{side},{side}],"strides":[{stride},{stride}],"sample_bytes":{},"phase":[{xf},{yf}],"pixels_per_call":{},"seeds":[1,7]"#,
                    size_of::<T>(),
                    side * side
                ),
                || fingerprint(sample_words(src, pred)),
            )
            .entry(
                Implementation::with_v4(
                    "encoder-bilinear-sad",
                    depth == BitDepth::Ten && side >= 32 && frac == (0, 4),
                ),
                || (),
                |()| bilinear::tests::sad_scalar((src, stride), (pred, stride), (side, side), frac, 1),
                |()| {
                    let (src, pred) = ((black_box(src), stride), (black_box(pred), stride));
                    bilinear::fast_bilinear_sad(backend, src, pred, dims, frac, 1)
                },
            );
        }
    }
}

fn distortion_cases<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    let backend = crate::simd_backend();
    let sample_bytes = size_of::<T>();
    let row = |dims, count, ss, ps| {
        sad_row(depth, (source, ss), (prediction, ps), dims, count);
    };
    for (name, width, height, stride, offset) in [
        ("4", 4, 4, 9, 0),
        ("8", 8, 8, 13, 0),
        ("16", 16, 16, 29, 0),
        ("32", 32, 32, 37, 0),
        ("64", 64, 64, 85, 0),
        ("4x16/padded", 4, 16, 96, 1),
    ] {
        let dims = BlockDims::new(width, height).unwrap();
        let size = (height - 1) * stride + width;
        let pixels = width * height;
        let src = &source[offset..][..size];
        let pred = &prediction[offset..][..size];
        let input = || sample_words(src, pred);
        let fields = format!(
            r#""shape":[{width},{height}],"strides":[{stride},{stride}],"sample_bytes":{sample_bytes},"offsets":[{offset},{offset}],"blocks_per_call":1,"pixels_per_call":{pixels},"seeds":[1,7]"#
        );
        let workload = |op| {
            Workload::new(
                depth,
                &format!("{op}/{name}"),
                op,
                format_args!("{fields}"),
                || fingerprint(input()),
            )
        };
        workload("sad").entry(
            "encoder-sad",
            || (),
            |()| ScalarKernels.sad(black_box(src), stride, black_box(pred), stride, dims),
            |()| {
                distortion::sad_with(
                    backend,
                    (black_box(src), stride),
                    (black_box(pred), stride),
                    dims,
                )
            },
        );
        pair!(workload("sse"), "encoder-sse", || (), |kernel, ()| kernel
            .sse(
                backend,
                (black_box(src), stride),
                (black_box(pred), stride),
                dims
            ));
        let satd = format!("encoder-satd-tile{}", distortion::satd_tile(width, height));
        let implementation = Implementation::with_v4(&satd, width >= 32);
        workload("satd").entry(
            implementation,
            || (),
            |()| ScalarKernels.satd(black_box(src), stride, black_box(pred), stride, dims),
            |()| {
                distortion::satd_with(
                    backend,
                    (black_box(src), stride),
                    (black_box(pred), stride),
                    dims,
                )
            },
        );
        let out = || vec![i32::MAX; pixels + 1];
        let residual = Workload::new(
            depth,
            &format!("residual/{name}"),
            "residual",
            format_args!(r#"{fields},"output_sample_bytes":4,"guard":{}"#, i32::MAX),
            || fingerprint(input().chain(out().into_iter().flat_map(i32::to_le_bytes))),
        );
        let implementation = if width <= 8 {
            Implementation::new("encoder-residual", KernelSource::generic(build_backend()))
        } else {
            "encoder-residual".into()
        };
        pair!(residual, implementation, out, |kernel, dst| {
            kernel.residual(
                backend,
                (black_box(src), stride),
                (black_box(pred), stride),
                dims,
                &mut dst[..pixels],
            );
        });
        if offset == 0 {
            let counts: &[usize] = if width == 4 {
                &[16, 3, 5, 6, 7, 8, 9]
            } else {
                &[16]
            };
            for &count in counts {
                row(dims, count, stride, stride + 16);
            }
        }
    }
    for (name, len) in [
        ("sse_row", 256),
        ("sse_row/136", 136),
        ("sse_row/9", 9),
        ("sse_row/15", 15),
        ("sse_row/16", 16),
        ("sse_row/17", 17),
    ] {
        let (src, pred) = (&source[..len], &prediction[..len]);
        let case = Workload::new(
            depth,
            name,
            "sse-row",
            format_args!(
                r#""samples":{len},"sample_bytes":{sample_bytes},"pixels_per_call":{len},"seeds":[1,7]"#
            ),
            || fingerprint(sample_words(src, pred)),
        );
        case.entry(
            "encoder-sse-row",
            || (),
            |()| ScalarKernels.sse_row(black_box(src), black_box(pred)),
            |()| distortion::sse_rows(backend, core::iter::once((black_box(src), black_box(pred)))),
        );
    }
    for (width, height) in [
        (4, 8),
        (4, 16),
        (4, 32),
        (8, 4),
        (8, 16),
        (16, 4),
        (16, 8),
        (32, 4),
    ] {
        row(
            BlockDims::new(width, height).unwrap(),
            16,
            width + 5,
            width + 21,
        );
    }
    if depth == BitDepth::Ten {
        for (w, h, count) in [
            (8, 4, 8),
            (8, 4, 57),
            (8, 4, 65),
            (8, 16, 65),
            (16, 4, 9),
            (16, 4, 65),
            (16, 8, 65),
            (16, 16, 33),
            (16, 16, 65),
            (16, 32, 65),
            (32, 4, 65),
            (32, 16, 17),
            (32, 16, 49),
            (32, 16, 65),
            (64, 8, 65),
            (16, 64, 16),
        ] {
            row(BlockDims::new(w, h).unwrap(), count, w + 3, w + count + 7);
        }
        for (height, count) in [
            (8, 17),
            (32, 33),
            (64, 16),
            (64, 65),
            (128, 17),
            (256, 32),
            (4, 57),
            (8, 61),
            (4, 65),
            (8, 65),
            (16, 65),
            (32, 65),
        ] {
            row(
                BlockDims::new(4, height).unwrap(),
                count,
                9,
                if height > 64 { 40 } else { 96 },
            );
        }
    }
    let dims = BlockDims::new(8, 8).unwrap();
    let full_resolution = (5, 1280, 1440);
    let quarter_resolution = (17, 368, 368);
    for (count, stride, pred_stride) in [
        full_resolution,
        quarter_resolution,
        (9, 368, 368),
        (18, 368, 368),
        (33, 368, 368),
        (65, 368, 368),
    ] {
        row(dims, count, stride, pred_stride);
    }
}

fn sad_row<T: ReconSample>(
    depth: BitDepth,
    (src, stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    dims: BlockDims,
    count: usize,
) {
    let (width, height) = (dims.width(), dims.height());
    let src = &src[..(height - 1) * stride + width];
    let pred = &pred[..(height - 1) * pred_stride + width + count.next_multiple_of(8) - 1];
    let mut name = if width == height {
        format!("sad_row/{width}")
    } else {
        format!("sad_row/{width}x{height}")
    };
    if count != 16 {
        use std::fmt::Write as _;
        write!(&mut name, "/{count}-candidates").unwrap();
    }
    let out = || vec![u32::MAX; count + 1];
    let sample_bytes = size_of::<T>();
    let case = Workload::new(
        depth,
        &name,
        "sad-row",
        format_args!(
            r#""shape":[{width},{height}],"strides":[{stride},{pred_stride}],"sample_bytes":{sample_bytes},"candidates":{count},"pixels_per_call":{},"output_sample_bytes":4,"guard":{},"seeds":[1,7]"#,
            width * height * count,
            u32::MAX
        ),
        || fingerprint(sample_words(src, pred).chain(out().into_iter().flat_map(u32::to_le_bytes))),
    );
    distortion::register_sad_row(&case, (src, stride), (pred, pred_stride), dims, count, out);
}

fn mask_moment_cases(depth: BitDepth, source: &[u16], coefficients: &[i32], reverse: &[i32]) {
    let backend = crate::test_simd_backend();
    let mask: Vec<_> = source.iter().map(|x| (x % 65) as u8).collect();
    for (name, len) in [("mask_moments", 256), ("mask_moments/16", 16)] {
        let (mask, de, ee) = (&mask[..len], &coefficients[..len], &reverse[..len]);
        let case = Workload::new(
            depth,
            name,
            "mask-moments",
            format_args!(
                r#""samples":{len},"pixels_per_call":{len},"mask_bytes":1,"coefficient_bytes":4,"seeds":[1,7]"#
            ),
            || {
                fingerprint(
                    mask.iter()
                        .copied()
                        .chain(de.iter().chain(ee).flat_map(|x| x.to_le_bytes())),
                )
            },
        );
        case.entry(
            "encoder-mask-moments",
            || (),
            |()| ScalarKernels.mask_moments(backend, mask, de, ee),
            |()| kernels().mask_moments(backend, black_box(mask), black_box(de), black_box(ee)),
        );
    }
    for (width, height) in [(8, 8), (16, 16), (64, 64)] {
        let len = width * height;
        let terms = |xs: &[i32]| -> Vec<i32> { xs.iter().copied().cycle().take(len).collect() };
        let (de, ee) = (terms(coefficients), terms(reverse));
        let cells: Vec<u8> = mask.iter().copied().cycle().take(68 * 64).collect();
        let cells = cells.as_chunks().0;
        let out = || [[0; 3]; 68];
        let case = Workload::new(
            depth,
            &format!("wedge_moments/{width}x{height}"),
            "wedge-moments",
            format_args!(
                r#""shape":[{width},{height}],"masks":68,"pixels_per_call":{len},"coefficient_bytes":4,"seeds":[1,7]"#
            ),
            || fingerprint(de.iter().chain(&ee).flat_map(|x| x.to_le_bytes())),
        );
        pair!(case, "encoder-wedge-moments", out, |kernel, dst| {
            kernel.wedge_moments(
                backend,
                black_box(cells),
                (width, height),
                (black_box(&de), black_box(&ee)),
                &mut dst[..],
            );
        });
    }
}

fn diff_masks<T: ReconSample>(depth: BitDepth, source: &[T], prediction: &[T]) {
    let backend = crate::test_simd_backend();
    let sample_bytes = size_of::<T>();
    let shift = u32::from(depth.bits()) - 8;
    for len in MASK_LENGTHS {
        let (source, prediction) = (&source[..len], &prediction[..len]);
        let out = || vec![255; len + 1];
        let case = Workload::new(
            depth,
            &format!("diff_mask/{len}"),
            "encoder-diff-mask",
            format_args!(
                r#""sample_count":{len},"input_sample_bytes":{sample_bytes},"output_sample_bytes":1,"offsets":[0,0,0],"units":"samples","pattern":"lcg","seeds":[1,7],"shift":{shift},"guard":255,"mutable_state":"overwrite","logical_bytes_per_call":{},"pixels_per_call":{len}"#,
                len * (2 * sample_bytes + 1)
            ),
            || fingerprint(sample_words(source, prediction).chain(out())),
        );
        let id = Implementation::with_v4("encoder-diff-mask", depth == BitDepth::Ten && len >= 128);
        pair!(case, id, out, |kernel, dst| {
            kernel.diff_mask(
                backend,
                black_box(source),
                black_box(prediction),
                shift,
                &mut dst[..len],
            );
        });
    }
}

fn cctx_cases(depth: BitDepth, coefficients: &[i32], reverse: &[i32]) {
    let backend = crate::test_simd_backend();
    for (name, len) in [
        ("cctx_stats", 256),
        ("cctx_stats/64", 64),
        ("cctx_stats/60", 60),
        ("cctx_stats/7", 7),
        ("cctx_stats/8", 8),
        ("cctx_stats/9", 9),
    ] {
        cctx_stat(
            depth,
            name,
            &coefficients[..len],
            &reverse[..len],
            "residual-and-reverse",
        );
    }
    let frame = crate::cfl_filter::sited_frame(crate::PixelFormat::Yuv420, 1, depth);
    let [luma, u, _] = &frame.samples();
    let [luma_size, chroma_size, _] = frame.plane_sizes() else {
        unreachable!("The fixture uses three planes");
    };
    let downsampled = core::array::from_fn::<_, 64, _>(|i| {
        crate::cfl_filter::luma_at(luma, luma_size.width(), true, 1, i % 8, i / 8)
    });
    let chroma =
        core::array::from_fn::<_, 64, _>(|i| i32::from(u[i / 8 * chroma_size.width() + i % 8]));
    cctx_stat(
        depth,
        "cctx_stats/64/cfl-fit",
        &downsampled,
        &chroma,
        "sited-420-filter-1-u-block",
    );
    let edge = i32::from(depth.max_sample()) * 256;
    let positive = [edge; 9];
    let signed = std::array::from_fn::<_, 9, _>(|i| if i % 2 == 0 { edge } else { -edge });
    cctx_stat(
        depth,
        "cctx_stats/9/extremes",
        &positive,
        &signed,
        "signed-coefficients",
    );
    for (name, len) in [
        ("cctx_rotate", 256),
        ("cctx_rotate/60", 60),
        ("cctx_rotate/9", 9),
    ] {
        let (u, v) = (&coefficients[..len], &reverse[..len]);
        let initial = || std::array::from_fn(|_| vec![i32::MAX; len + 1]);
        let restore = |[a, b]: &mut [Vec<i32>; 2]| {
            a[..len].copy_from_slice(black_box(u));
            b[..len].copy_from_slice(black_box(v));
        };
        let input = || {
            fingerprint(
                u.iter()
                    .chain(v)
                    .copied()
                    .chain(initial().into_iter().flatten())
                    .flat_map(i32::to_le_bytes),
            )
        };
        let descriptor = format!(
            r#""coefficients":{len},"sample_bytes":4,"guard":{},"seeds":[1,7]"#,
            i32::MAX
        );
        let workload = Workload::new(
            depth,
            name,
            "cctx-rotate",
            format_args!(
                r#"{descriptor},"rotation":[181,181],"mutable_state":"restore-inputs","copy_control":"encode/{}/{name}/restore""#,
                depth.bits()
            ),
            input,
        );
        pair!(workload, "encoder-cctx-rotate", initial, |kernel, dst| {
            restore(dst);
            let [a, b] = dst;
            kernel.cctx_rotate(backend, &mut a[..len], &mut b[..len], [181, 181]);
        });
        workload.restore_control(
            "restore-cctx-inputs",
            &descriptor,
            input,
            initial,
            restore,
            || [u, v].map(|row| row.iter().copied().chain([i32::MAX]).collect()),
        );
    }
}

fn cctx_stat(depth: BitDepth, name: &str, u: &[i32], v: &[i32], pattern: &str) {
    let len = u.len().min(v.len());
    let backend = crate::test_simd_backend();
    let production = cctx::stats_products(encoder_level(), len);
    let case = Workload::new(
        depth,
        name,
        "cctx-stats",
        format_args!(r#""coefficients":{len},"sample_bytes":4,"pattern":"{pattern}""#),
        || fingerprint(u.iter().chain(v).flat_map(|x| x.to_le_bytes())),
    );
    let scalar = |(): &mut ()| ScalarKernels.cctx_stats(backend, u, v);
    case.pair(
        cctx_id(production, len).production(),
        || (),
        scalar,
        |()| kernels().cctx_stats(backend, black_box(u), black_box(v)),
    );
    dispatch!(Level::baseline(), token => case.variant("generic",
        Implementation::new("encoder-cctx-stats-generic", KernelSource::generic(build_backend())).bound(build_backend()), || (),
        |()| cctx::stats_generic(token, black_box(u), black_box(v)), scalar,
    ));
    #[cfg(target_arch = "x86_64")]
    if let WideProducts::Avx2(avx2) = cctx::stats_products(Level::new(), len) {
        case.variant(
            "avx2",
            cctx_id(WideProducts::Avx2(avx2), len).bound("avx2"),
            || (),
            |()| cctx::stats_native(avx2, black_box(u), black_box(v)),
            scalar,
        );
    }
}

fn cctx_id(products: WideProducts, len: usize) -> Implementation<'static> {
    let _ = len;
    match products {
        WideProducts::Generic => "encoder-cctx-stats-generic".into(),
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(_) if len.is_multiple_of(8) => {
            Implementation::new("encoder-cctx-stats-avx2", KernelSource::NativeSimd("avx2"))
        }
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(_) => Implementation::new(
            "encoder-cctx-stats-avx2-with-generic-tail",
            KernelSource::Composite,
        ),
    }
}
