// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::simd::{ResolvedBackend, SimdPolicy, resolve_backend};

fn resolve_policy(name: &str) -> (SimdPolicy, ResolvedBackend) {
    let policy = match name {
        "auto" => SimdPolicy::Auto,
        "sse2" => SimdPolicy::Sse2,
        "avx2" => SimdPolicy::Avx2,
        "avx512" => SimdPolicy::Avx512,
        "neon" => SimdPolicy::Neon,
        _ => panic!("Unknown SPLOT_SIMD policy {name}"),
    };
    let backend = resolve_backend(policy).unwrap_or_else(|error| panic!("{error}"));
    (policy, backend)
}

pub(super) fn policy_and_backend() -> (SimdPolicy, ResolvedBackend) {
    let policy = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| "auto".to_owned());
    let resolved = resolve_policy(&policy);
    if std::env::var_os("SPLOT_KERNEL_JSON").is_none() {
        println!("backend {}", resolved.1.name());
    }
    resolved
}

pub(super) fn selected_backend() -> ResolvedBackend {
    policy_and_backend().1
}

#[test]
#[should_panic(expected = "is unavailable on this host")]
fn unsupported_policy_stops_the_fixture() {
    resolve_policy(if cfg!(target_arch = "aarch64") {
        "avx2"
    } else {
        "neon"
    });
}
