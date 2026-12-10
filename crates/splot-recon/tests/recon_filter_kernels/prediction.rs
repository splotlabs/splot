// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::kernel_timing::{Fixture, checked_case, fingerprint, selected_case};
use super::samples;
use splot_core::simd::{ResolvedBackend, SelectedBackend, SimdPolicy};
use splot_recon::*;

#[path = "prediction/compound.rs"]
mod compound;
#[path = "prediction/directional.rs"]
mod directional;
#[path = "prediction/intra.rs"]
mod intra;
#[path = "prediction/mhccp.rs"]
mod mhccp;
#[path = "prediction/surface.rs"]
mod surface;

const GUARD: u16 = 165;
const OFFSET: usize = 1;

#[derive(Clone, Copy)]
struct Bench {
    policy: SimdPolicy,
    host: ResolvedBackend,
    depth: BitDepth,
}

impl Bench {
    fn case(self, name: &str, size: IntraRectBlockSize) -> Case {
        self.shape(name, (size.width(), size.height()))
    }

    fn shape(self, name: &str, (w, h): (usize, usize)) -> Case {
        Case {
            bench: self,
            operation: name.to_owned(),
            label: format!("recon/{name}/{}bit/{w}x{h}", self.depth.bits()),
            width: w,
            height: h,
        }
    }

    fn generic(self, route: &str) -> String {
        format!("{route}.fearless.{}", self.host.backend().kind().as_str())
    }

    fn avx2(self) -> bool {
        self.host.backend().kind() == SelectedBackend::Avx2
    }
}

struct Case {
    bench: Bench,
    operation: String,
    label: String,
    width: usize,
    height: usize,
}

impl Case {
    fn verifying(&self) -> bool {
        std::env::var_os("SPLOT_KERNEL_VERIFY").is_some() && selected_case(&self.label)
    }

    fn accepts_auto_dispatch(&self) -> bool {
        if self.bench.policy == SimdPolicy::Auto {
            return true;
        }
        let exact = std::env::var_os("SPLOT_KERNEL_EXACT").is_some()
            || std::env::var_os("SPLOT_KERNEL_CALLS").is_some();
        assert!(
            !exact || !selected_case(&self.label),
            "Use SPLOT_SIMD=auto for {}.",
            self.label,
        );
        false
    }

    fn run<S, R>(
        &self,
        implementation: &str,
        layout: &str,
        input: impl IntoIterator<Item = i32>,
        mut state: S,
        run: impl FnMut(&mut S) -> R,
        check: impl FnOnce(&S, R),
    ) {
        if !selected_case(&self.label) {
            return;
        }
        let Self {
            bench,
            operation,
            label,
            width,
            height,
        } = self;
        let descriptor = format!(
            r#"{{"version":1,"operation":"{operation}","bit_depth":{},"shape":[{width},{height}],"layout":{layout},"parity":true}}"#,
            bench.depth.bits(),
        );
        let input_fingerprint = fingerprint(
            descriptor
                .bytes()
                .chain(input.into_iter().flat_map(i32::to_le_bytes)),
        );
        let fixture = Fixture {
            workload_id: label,
            descriptor: &descriptor,
            input_fingerprint,
            requested_policy: bench.policy.as_str(),
            resolved_backend: bench.host.name(),
            implementation,
            production_dispatch: true,
        };
        checked_case(label, &fixture, &mut state, run, check);
    }

    fn block<T: ReconSample, R: PartialEq + std::fmt::Debug>(
        &self,
        implementation: &str,
        stride: usize,
        parameters: &str,
        input: impl IntoIterator<Item = i32>,
        run: impl FnMut(&mut [T]) -> R,
        expected: impl FnOnce() -> (Vec<u16>, R),
    ) {
        let layout = format!(
            r#"{{"sample_bytes":{},"offset":{OFFSET},"stride":{stride},"guard":{GUARD},"parameters":{parameters}}}"#,
            size_of::<T>()
        );
        let (w, h) = (self.width, self.height);
        let mut output = guarded::<T>(stride * h);
        let expected = self.verifying().then(expected);
        if let Some((want, _)) = &expected {
            prime_block(&mut output, w, stride, want);
        }
        let mut run = run;
        self.run(
            implementation,
            &layout,
            input,
            output,
            |output| run(payload(output)),
            |output, result| {
                let (want, want_result) = expected.unwrap();
                assert_eq!(result, want_result, "{}", self.label);
                check_block(output, w, stride, &want);
            },
        );
    }
}

fn guarded<T: ReconSample>(len: usize) -> Vec<T> {
    vec![T::try_from_u16(GUARD).unwrap(); OFFSET + len + 1]
}

fn payload<T>(buffer: &mut [T]) -> &mut [T] {
    let end = buffer.len() - 1;
    &mut buffer[OFFSET..end]
}

fn prime_block<T: ReconSample>(buffer: &mut [T], width: usize, stride: usize, expected: &[u16]) {
    let rows = payload(buffer).chunks_exact_mut(stride);
    assert_eq!(rows.len() * width, expected.len());
    for (row, want) in rows.zip(expected.chunks_exact(width)) {
        for (sample, &value) in row.iter_mut().zip(want) {
            *sample = T::try_from_u16(value ^ 1).unwrap();
        }
    }
}

fn check_block<T: ReconSample>(buffer: &[T], width: usize, stride: usize, expected: &[u16]) {
    assert_eq!(buffer[0].to_u16(), GUARD, "Check the leading guard");
    let end = buffer.len() - 1;
    assert_eq!(buffer[end].to_u16(), GUARD, "Check the trailing guard");
    let rows = buffer[OFFSET..end].chunks_exact(stride);
    assert_eq!(rows.len() * width, expected.len());
    for (y, (row, want)) in rows.zip(expected.chunks_exact(width)).enumerate() {
        for (x, (sample, expected)) in row.iter().zip(want).enumerate() {
            assert_eq!(sample.to_u16(), *expected, "Check sample ({x}, {y})");
        }
        assert!(row[width..].iter().all(|sample| sample.to_u16() == GUARD));
    }
}

#[test]
#[should_panic(expected = "Check sample (0, 0)")]
fn parity_requires_a_write_when_the_expected_sample_equals_the_guard() {
    let mut buffer = guarded::<u8>(3);
    prime_block(&mut buffer, 1, 3, &[GUARD]);
    check_block(&buffer, 1, 3, &[GUARD]);
}

fn words<T: ReconSample>(samples: &[T]) -> impl Iterator<Item = i32> {
    samples.iter().map(|sample| i32::from(sample.to_u16()))
}

fn rect(lw: u8, lh: u8) -> IntraRectBlockSize {
    IntraRectBlockSize::new(lw, lh).unwrap()
}

fn raster(w: usize, h: usize, pixel: impl Fn(usize, usize) -> u16) -> Vec<u16> {
    (0..w * h).map(|i| pixel(i % w, i / w)).collect()
}

pub(super) fn run<T: ReconSample>(policy: SimdPolicy, host: ResolvedBackend, depth: BitDepth) {
    let bench = Bench {
        policy,
        host,
        depth,
    };
    for log in [3, 4] {
        let size = rect(log, log);
        let input = samples::<T>(size.sample_count() + 16, depth);
        intra::blocks(bench, size, &input);
        directional::blocks(bench, size, &input);
        compound::blocks(bench, size, &input);
        mhccp::blocks(bench, size, &input);
    }
    intra::additional::<T>(bench);
    directional::additional::<T>(bench);
    compound::additional::<T>(bench);
    surface::run::<T>(bench);
}
