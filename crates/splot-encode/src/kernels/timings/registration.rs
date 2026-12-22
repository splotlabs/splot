// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use fearless_simd::{Level, dispatch};
use std::cell::LazyCell;
use std::fmt::{Arguments, Debug};

use super::kernel_timing::{checked_case, fingerprint, selected_case};
use super::{
    BitDepth, BlockDims, EncoderKernels as _, Fixture, KernelSource, ScalarKernels, WideProducts,
};
use super::{MASK_LENGTHS, black_box, build_backend, cctx, compound, distortion, kernels};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Direct,
    Bound,
    Prepared,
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
            backend: build_backend(),
            boundary: Boundary::Direct,
        }
    }

    fn production(mut self) -> Self {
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
        Self::new(name, KernelSource::generic(build_backend()))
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

    fn checked<'a, S, R>(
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
            Boundary::Prepared => r#","timed_work":"prepared-inputs""#,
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
            Implementation::from(implementation).bound(build_backend()),
            initial,
            run,
            oracle,
        );
    }

    pub(in crate::kernels) fn prepared<S: Debug + PartialEq, R: Debug + PartialEq>(
        &self,
        (name, implementation): (&str, &str),
        initial: impl Fn() -> S,
        run: impl Fn(&mut S) -> R,
        oracle: impl Fn(&mut S) -> R,
    ) {
        self.variant(
            name,
            Implementation {
                boundary: Boundary::Prepared,
                ..implementation.into()
            },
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
    distortion_cases(depth, &source, &prediction);
    let (source, prediction) = (&source[..2048], &prediction[..2048]);
    let coefficients = &residual[..256];
    let reverse: Vec<_> = coefficients.iter().copied().rev().collect();
    diff_masks(depth, source, prediction);
    mask_moment_cases(depth, &source[..256], coefficients, &reverse);
    cctx_cases(depth, coefficients, &reverse);
    transform::register(depth, source, prediction, &residual);
    search::register(depth, source, prediction);
    statistics::register(depth, source, prediction);
    wiener_cases::register(depth, source);
}

fn distortion_cases(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    for (name, width, height, stride, offset) in [
        ("4", 4, 4, 9, 0),
        ("8", 8, 8, 13, 0),
        ("32", 32, 32, 37, 0),
        ("4x16/padded", 4, 16, 96, 1),
    ] {
        let dims = BlockDims::new(width, height).unwrap();
        let size = (height - 1) * stride + width;
        let pixels = width * height;
        let src = &source[offset..][..size];
        let pred = &prediction[offset..][..size];
        let input = || src.iter().chain(pred).flat_map(|x| x.to_le_bytes());
        let fields = format!(
            r#""shape":[{width},{height}],"strides":[{stride},{stride}],"sample_bytes":2,"offsets":[{offset},{offset}],"blocks_per_call":1,"pixels_per_call":{pixels},"seeds":[1,7]"#
        );
        let tile = distortion::satd_tile(dims);
        let workload = |op| {
            Workload::new(
                depth,
                &format!("{op}/{name}"),
                op,
                format_args!("{fields}"),
                || fingerprint(input()),
            )
        };
        distortion::register_sad(&workload("sad"), src, stride, pred, dims);
        distortion::register_sse(&workload("sse"), src, stride, pred, dims);
        workload("satd").entry(
            if tile == 4 {
                Implementation::from("encoder-satd-tile4")
            } else if cfg!(target_arch = "x86_64") && matches!(build_backend(), "avx2" | "avx512") {
                Implementation::new("encoder-satd-tile8", KernelSource::NativeSimd("avx2"))
            } else {
                "encoder-satd-tile8".into()
            },
            || (),
            |()| ScalarKernels.satd(src, stride, pred, stride, dims),
            |()| kernels().satd(black_box(src), stride, black_box(pred), stride, dims),
        );
        let out = || vec![i32::MAX; pixels + 1];
        let residual = Workload::new(
            depth,
            &format!("residual/{name}"),
            "residual",
            format_args!(r#"{fields},"output_sample_bytes":4,"guard":{}"#, i32::MAX),
            || fingerprint(input().chain(out().into_iter().flat_map(i32::to_le_bytes))),
        );
        pair!(residual, "encoder-residual", out, |kernel, dst| kernel
            .residual(
                black_box(src),
                stride,
                black_box(pred),
                stride,
                dims,
                &mut dst[..pixels]
            ));
        if offset == 0 {
            let counts: &[usize] = if width == 4 {
                &[16, 5, 6, 7, 8, 9]
            } else {
                &[16]
            };
            for &count in counts {
                sad_row(
                    depth,
                    (source, stride),
                    (prediction, stride + 16),
                    dims,
                    count,
                );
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
                r#""samples":{len},"sample_bytes":2,"pixels_per_call":{len},"seeds":[1,7]"#
            ),
            || fingerprint(src.iter().chain(pred).flat_map(|x| x.to_le_bytes())),
        );
        let id = "encoder-sse-row";
        let implementation =
            if cfg!(target_arch = "x86_64") && matches!(build_backend(), "avx2" | "avx512") {
                Implementation::new(id, KernelSource::NativeSimd("avx2"))
            } else {
                id.into()
            };
        pair!(case, implementation, || (), |kernel, ()| kernel
            .sse_row(black_box(src), black_box(pred)));
    }
    let dims = BlockDims::new(8, 8).unwrap();
    let full_resolution = (5, 1280, 1440);
    let quarter_resolution = (17, 368, 368);
    for (count, stride, pred_stride) in [full_resolution, quarter_resolution] {
        sad_row(
            depth,
            (source, stride),
            (prediction, pred_stride),
            dims,
            count,
        );
    }
}

fn sad_row(
    depth: BitDepth,
    (src, stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
    dims: BlockDims,
    count: usize,
) {
    let (width, height) = (dims.width(), dims.height());
    let src = &src[..(height - 1) * stride + width];
    let pred = &pred[..(height - 1) * pred_stride + width + count.next_multiple_of(8) - 1];
    let mut name = format!("sad_row/{width}");
    if count != 16 {
        use std::fmt::Write as _;
        write!(&mut name, "/{count}-candidates").unwrap();
    }
    let out = || vec![u32::MAX; count + 1];
    let case = Workload::new(
        depth,
        &name,
        "sad-row",
        format_args!(
            r#""shape":[{width},{height}],"strides":[{stride},{pred_stride}],"sample_bytes":2,"candidates":{count},"pixels_per_call":{},"output_sample_bytes":4,"guard":{},"seeds":[1,7]"#,
            width * height * count,
            u32::MAX
        ),
        || {
            fingerprint(
                src.iter()
                    .chain(pred)
                    .flat_map(|x| x.to_le_bytes())
                    .chain(out().into_iter().flat_map(u32::to_le_bytes)),
            )
        },
    );
    distortion::register_sad_row(&case, (src, stride), (pred, pred_stride), dims, count, out);
}

fn mask_moment_id(products: WideProducts) -> Implementation<'static> {
    match products {
        WideProducts::Generic => "encoder-mask-moments-generic".into(),
        #[cfg(target_arch = "x86_64")]
        WideProducts::Avx2(_) => Implementation::new(
            "encoder-mask-moments-avx2",
            KernelSource::NativeSimd("avx2"),
        ),
    }
}

fn mask_moment_cases(depth: BitDepth, source: &[u16], coefficients: &[i32], reverse: &[i32]) {
    let mask: Vec<_> = source.iter().map(|x| (x % 65) as u8).collect();
    let production = WideProducts::for_level(fearless_simd::Level::baseline());
    for (name, len) in [
        ("mask_moments", 256),
        ("mask_moments/7", 7),
        ("mask_moments/8", 8),
        ("mask_moments/9", 9),
        ("mask_moments/15", 15),
        ("mask_moments/16", 16),
        ("mask_moments/17", 17),
        ("mask_moments/60", 60),
    ] {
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
        let scalar = |(): &mut ()| ScalarKernels.mask_moments(mask, de, ee);
        case.pair(
            mask_moment_id(production).production(),
            || (),
            scalar,
            |()| kernels().mask_moments(black_box(mask), black_box(de), black_box(ee)),
        );
        dispatch!(Level::baseline(), token => case.variant(
            "generic", mask_moment_id(WideProducts::Generic).bound(build_backend()), || (),
            |()| compound::mask_moments_generic(token, black_box(mask), black_box(de), black_box(ee)), scalar,
        ));
        #[cfg(target_arch = "x86_64")]
        if let Some(avx2) = Level::new().as_avx2() {
            case.variant(
                "avx2",
                mask_moment_id(WideProducts::Avx2(avx2)).bound("avx2"),
                || (),
                |()| {
                    compound::mask_moments_native(
                        avx2,
                        black_box(mask),
                        black_box(de),
                        black_box(ee),
                    )
                },
                scalar,
            );
        }
    }
}

fn diff_masks(depth: BitDepth, source: &[u16], prediction: &[u16]) {
    let shift = u32::from(depth.bits()) - 8;
    for len in MASK_LENGTHS {
        let (source, prediction) = (&source[..len], &prediction[..len]);
        let out = || vec![255; len + 1];
        let case = Workload::new(
            depth,
            &format!("diff_mask/{len}"),
            "encoder-diff-mask",
            format_args!(
                r#""sample_count":{len},"input_sample_bytes":2,"output_sample_bytes":1,"offsets":[0,0,0],"units":"samples","pattern":"lcg","seeds":[1,7],"shift":{shift},"guard":255,"mutable_state":"overwrite","logical_bytes_per_call":{},"pixels_per_call":{len}"#,
                len * 5
            ),
            || {
                fingerprint(
                    source
                        .iter()
                        .chain(prediction)
                        .flat_map(|x| x.to_le_bytes())
                        .chain(out()),
                )
            },
        );
        pair!(case, "encoder-diff-mask", out, |kernel, dst| {
            kernel.diff_mask(black_box(source), black_box(prediction), shift, dst);
        });
    }
}

fn cctx_cases(depth: BitDepth, coefficients: &[i32], reverse: &[i32]) {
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
    let [luma, u, _] = frame.planes();
    let [luma_size, chroma_size, _] = frame.plane_sizes() else {
        unreachable!("The fixture uses three planes");
    };
    let row = |y: usize| &luma[y * luma_size.width()..][..luma_size.width()];
    let weights = crate::encoder_syntax::CFL_FILTERS_420[1];
    let (mut downsampled, mut chroma) = ([0; 64], [0; 64]);
    for (y, (dst, c)) in downsampled
        .chunks_exact_mut(8)
        .zip(chroma.chunks_exact_mut(8))
        .enumerate()
    {
        let at = 2 * y;
        ScalarKernels.cfl_downsample(
            &weights,
            [row(at.saturating_sub(1)), row(at), row(at + 1)],
            dst,
        );
        for (sample, &value) in c.iter_mut().zip(&u[y * chroma_size.width()..][..8]) {
            *sample = i32::from(value);
        }
    }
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
            kernel.cctx_rotate(&mut a[..len], &mut b[..len], [181, 181]);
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
    let production = cctx::stats_products(Level::baseline(), len);
    let case = Workload::new(
        depth,
        name,
        "cctx-stats",
        format_args!(r#""coefficients":{len},"sample_bytes":4,"pattern":"{pattern}""#),
        || fingerprint(u.iter().chain(v).flat_map(|x| x.to_le_bytes())),
    );
    let scalar = |(): &mut ()| ScalarKernels.cctx_stats(u, v);
    case.pair(
        cctx_id(production, len).production(),
        || (),
        scalar,
        |()| kernels().cctx_stats(black_box(u), black_box(v)),
    );
    dispatch!(Level::baseline(), token => case.variant("generic",
        cctx_id(WideProducts::Generic, len).bound(build_backend()), || (),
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
