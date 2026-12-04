// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::simd::{ResolvedBackend, SimdPolicy, resolve_backend};

pub(super) fn selected_backend() -> ResolvedBackend {
    let policy = match std::env::var("SPLOT_SIMD").as_deref() {
        Err(_) | Ok("auto") => SimdPolicy::Auto,
        Ok("sse2") => SimdPolicy::Sse2,
        Ok("avx2") => SimdPolicy::Avx2,
        Ok("avx512") => SimdPolicy::Avx512,
        Ok("neon") => SimdPolicy::Neon,
        Ok(name) => panic!("unknown SPLOT_SIMD backend {name}"),
    };
    let backend = resolve_backend(policy).unwrap();
    println!("backend {}", backend.name());
    backend
}
