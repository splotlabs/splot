// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{KernelSelection, WideKernels};
use crate::kernel_timing::{Fixture, KernelSource, checked_case};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

pub(super) type Selection = (SimdPolicy, ResolvedBackend);

pub(crate) trait RegisteredFixture: Sized {
    fn cases(row: &Row, entry: Option<Self>);
}

pub(crate) struct Row {
    pub(super) selection: Selection,
    pub(super) field: &'static str,
}

impl Row {
    pub(crate) fn backend(&self) -> splot_core::simd::SimdBackend {
        self.selection.1.backend()
    }

    pub(crate) fn compare<S: Clone, R>(
        &self,
        (shape, layout): (&str, &str),
        fingerprint: u64,
        initial: S,
        generic: impl FnMut(&mut S) -> R,
        wide: Option<impl FnMut(&mut S) -> R>,
        check: impl Fn(&S, R),
    ) {
        let workload = format!("wide/{}/{shape}", self.field);
        let descriptor = format!(r#"{{"version":1,"parity":true,{layout}}}"#);
        let measure = |mode: &str| format!("{workload}/{mode}");
        let fixture = |implementation, isa| Fixture {
            workload_id: &workload,
            descriptor: &descriptor,
            input_fingerprint: fingerprint,
            requested_policy: self.selection.0.as_str(),
            resolved_backend: self.selection.1.name(),
            implementation,
            source: KernelSource::GenericSimd(isa),
            production_dispatch: false,
        };
        let narrow_id = format!("wide.{}.generic.{}", self.field, self.backend().kind());
        let wide_id = format!("wide.{}.avx512", self.field);
        checked_case(
            &measure("generic"),
            &fixture(&narrow_id, self.backend().kind().as_str()),
            &mut initial.clone(),
            generic,
            &check,
        );
        if let Some(wide) = wide {
            let mut state = initial;
            checked_case(
                &measure("avx512"),
                &fixture(&wide_id, "avx512"),
                &mut state,
                wide,
                check,
            );
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_registered_wide() {
    let (policy, backend) = crate::kernel_backend::policy_and_backend();
    WideKernels::cases((policy, backend), KernelSelection::of(backend).wide());
}
