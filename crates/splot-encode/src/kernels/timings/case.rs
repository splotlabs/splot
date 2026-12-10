// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::fmt::{Arguments, Debug};
use std::hint::black_box;

use fearless_simd::Level;
use splot_recon::BitDepth;

use super::kernel_timing::{Fixture, fingerprint, measure_case, selected_case, verify_case};

pub(in crate::kernels) fn baseline_name() -> &'static str {
    match Level::baseline() {
        #[cfg(target_arch = "aarch64")]
        Level::Neon(_) => "neon",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        Level::Avx512(_) => "avx512",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        Level::Avx2(_) => "avx2",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        Level::Sse4_2(_) => "sse4.2",
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        Level::Sse2(_) => "sse2",
        _ => "unknown",
    }
}

pub(in crate::kernels) fn require_build_baseline(label: &str) {
    let policy = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| String::from("auto"));
    assert_eq!(
        policy, "auto",
        "The {label} fixture uses the build baseline. Select auto."
    );
}

#[derive(Default)]
pub(in crate::kernels) struct Inputs(Vec<u8>);

pub(in crate::kernels) trait FixtureSample: Copy {
    fn append(self, bytes: &mut Vec<u8>);
}

macro_rules! fixture_sample {
    ($($ty:ty),+) => {
        $(
            impl FixtureSample for $ty {
                fn append(self, bytes: &mut Vec<u8>) {
                    bytes.extend(self.to_le_bytes());
                }
            }
        )+
    };
}

fixture_sample!(u8, u16, i16, u32, i32, u64);

impl Inputs {
    pub(in crate::kernels) fn add<T: FixtureSample>(mut self, values: &[T]) -> Self {
        (values.len() as u64).append(&mut self.0);
        for &value in values {
            value.append(&mut self.0);
        }
        self
    }
}

pub(in crate::kernels) struct Case {
    workload_id: String,
    descriptor: String,
    fingerprint: u64,
}

impl Case {
    pub(in crate::kernels) fn new(
        depth: BitDepth,
        selector: &str,
        operation: &str,
        fields: Arguments<'_>,
        inputs: Inputs,
    ) -> Self {
        let workload_id = format!("encode/{}/{selector}", depth.bits());
        let descriptor = format!(
            r#"{{"version":1,"operation":"{operation}","bit_depth":{},"cache_mode":"repeated","parity":true,{fields}}}"#,
            depth.bits()
        );
        Self {
            workload_id,
            descriptor,
            fingerprint: fingerprint(inputs.0),
        }
    }

    pub(in crate::kernels) fn pair<State: PartialEq + Debug, Output: PartialEq + Debug>(
        &self,
        implementation: &str,
        initial: impl Fn() -> State,
        oracle: impl Fn(&mut State) -> Output,
        simd: impl Fn(&mut State) -> Output,
    ) {
        self.variant("/simd", implementation, &initial, &oracle, &simd);
        self.variant("/reference", "scalar-reference", &initial, &simd, &oracle);
    }

    pub(in crate::kernels) fn variant<State: PartialEq + Debug, Output: PartialEq + Debug>(
        &self,
        suffix: &str,
        implementation: &str,
        initial: impl Fn() -> State,
        oracle: impl Fn(&mut State) -> Output,
        run: impl Fn(&mut State) -> Output,
    ) {
        self.checked(
            suffix,
            implementation,
            &initial,
            &run,
            |label, state, actual| {
                let mut expected = initial();
                let want = oracle(&mut expected);
                assert_eq!(actual, want, "{label}, return value");
                assert_eq!(*state, expected, "{label}, output state");
            },
        );
    }

    pub(in crate::kernels) fn checked<State, Output>(
        &self,
        suffix: &str,
        implementation: &str,
        initial: impl Fn() -> State,
        run: impl Fn(&mut State) -> Output,
        check: impl Fn(&str, &State, Output),
    ) {
        let label = format!("{}{suffix}", self.workload_id);
        if !selected_case(&label) {
            return;
        }
        let fixture = Fixture {
            workload_id: &self.workload_id,
            descriptor: &self.descriptor,
            input_fingerprint: self.fingerprint,
            implementation,
            requested_policy: "auto",
            resolved_backend: baseline_name(),
            production_dispatch: false,
        };
        let mut state = initial();
        if verify_case(&label, &fixture, || {
            require_build_baseline(&label);
            for _ in 0..2 {
                let actual = run(&mut state);
                check(&label, &state, actual);
            }
        }) {
            return;
        }
        measure_case(&label, Some(&fixture), || {
            black_box(run(black_box(&mut state)));
            black_box(&state);
        });
    }
}
