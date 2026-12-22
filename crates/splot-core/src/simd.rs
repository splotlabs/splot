// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SIMD backend capability tokens and startup policy selection.

use core::fmt;
use fearless_simd::{Level, Simd};
use std::sync::OnceLock;
#[cfg(target_arch = "x86_64")]
const STATIC_AVX2: bool = matches!(Level::baseline(), Level::Avx2(_) | Level::Avx512(_));
#[cfg(all(test, not(target_arch = "x86_64")))]
const STATIC_AVX2: bool = false;
#[cfg(target_arch = "x86_64")]
mod sse2_floor {
    use core::convert::Infallible;
    pub(super) struct X86Floor<const HAS_AVX2: bool>;
    pub(super) trait Sse2Support {
        type Proof: Copy;
        const AVAILABLE: Option<Self::Proof>;
    }
    impl Sse2Support for X86Floor<false> {
        type Proof = ();
        const AVAILABLE: Option<Self::Proof> = Some(());
    }
    impl Sse2Support for X86Floor<true> {
        type Proof = Infallible;
        const AVAILABLE: Option<Self::Proof> = None;
    }
    pub(super) type BuildFloor = X86Floor<{ super::STATIC_AVX2 }>;
}
macro_rules! simd_label_enum {
    ($(#[$meta:meta])* pub enum $name:ident { $($(#[$vm:meta])* $var:ident => $s:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[non_exhaustive]
        pub enum $name { $(#[doc = concat!("`", $s, "`.")] $(#[$vm])* $var),+ }
        impl $name {
            /// Stable lowercase identifier.
            pub const fn as_str(self) -> &'static str { match self { $(Self::$var => $s),+ } }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
        }
    };
}
simd_label_enum! {
    /// Requested SIMD execution policy resolved at initialization time.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum SimdPolicy { #[default] Auto => "auto", Sse2 => "sse2", Avx2 => "avx2", Avx512 => "avx512", Neon => "neon" }
}
simd_label_enum! {
    /// Concrete backend chosen during startup selection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum SelectedBackend { Sse2 => "sse2", Avx2 => "avx2", Avx512 => "avx512", Neon => "neon", Fallback => "fallback" }
}
/// Validated host SIMD capabilities probed at startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuCapabilities {
    sse2: bool,
    avx2: bool,
    avx512: bool,
    neon: bool,
}
impl CpuCapabilities {
    /// Whether an x86-64 SSE2 backend is available.
    pub const fn has_sse2(self) -> bool {
        self.sse2
    }
    /// Whether x86-64-v3 AVX2 is available.
    pub const fn has_avx2(self) -> bool {
        self.avx2
    }
    /// Whether `x86-64-v4` AVX-512 is available.
    pub const fn has_avx512(self) -> bool {
        self.avx512
    }
    /// Whether AArch64 NEON is available.
    pub const fn has_neon(self) -> bool {
        self.neon
    }
    /// Whether [`SimdPolicy::Auto`] promotes to AVX-512 automatically.
    pub const fn avx512_qualified_for_auto(self) -> bool {
        self.avx512 && self.avx2
    }
    #[cfg(test)]
    const fn from_flags(sse2: bool, avx2: bool, avx512: bool, neon: bool) -> Self {
        Self {
            sse2: sse2 && !STATIC_AVX2,
            avx2,
            avx512,
            neon,
        }
    }
}
impl fmt::Display for CpuCapabilities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sse2={}, avx2={}, avx512={}, neon={}",
            self.sse2, self.avx2, self.avx512, self.neon
        )
    }
}
/// Startup failure when a requested [`SimdPolicy`] cannot run on this build or CPU.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("requested SIMD backend '{requested}' is unavailable on this host ({capabilities})")]
pub struct UnsupportedBackendError {
    requested: SimdPolicy,
    capabilities: CpuCapabilities,
}
impl UnsupportedBackendError {
    /// The policy that could not be satisfied at startup.
    pub const fn requested(self) -> SimdPolicy {
        self.requested
    }
    /// The probed host capabilities used to reject the request.
    pub const fn capabilities(self) -> CpuCapabilities {
        self.capabilities
    }
}
/// SIMD level of an x86-64 decoder, for [`with_simd!`].
#[cfg(target_arch = "x86_64")]
#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum X86Simd {
    /// Full x86-64-v3 bundle.
    Avx2(fearless_simd::Avx2),
    /// x86-64 baseline below v3 floor.
    Sse2(Sse2Floor),
}
/// SSE2 token of a build below the full v3 floor.
#[cfg(target_arch = "x86_64")]
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct Sse2Floor(
    (
        fearless_simd::Sse2,
        <sse2_floor::BuildFloor as sse2_floor::Sse2Support>::Proof,
    ),
);
#[cfg(target_arch = "x86_64")]
impl Sse2Floor {
    /// Genuine `fearless_simd` SSE2 token.
    #[inline]
    pub fn token(self) -> fearless_simd::Sse2 {
        self.0.0
    }
}
#[cfg(target_arch = "x86_64")]
type Tokens = X86Simd;
#[cfg(target_arch = "aarch64")]
type Tokens = fearless_simd::Neon;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
type Tokens = fearless_simd::Fallback;
/// SIMD capability tokens selected once at startup and carried by value.
#[derive(Clone, Copy)]
pub struct SimdBackend(Tokens);
impl SimdBackend {
    /// Resolves and caches the active host SIMD backend under [`SimdPolicy::Auto`].
    #[inline]
    pub fn auto() -> Option<Self> {
        static BACKEND: OnceLock<Option<SimdBackend>> = OnceLock::new();
        *BACKEND.get_or_init(|| {
            resolve_backend(SimdPolicy::Auto)
                .ok()
                .map(ResolvedBackend::backend)
        })
    }
    /// Observation tag of the level this backend runs.
    pub const fn kind(self) -> SelectedBackend {
        #[cfg(target_arch = "x86_64")]
        match self.0 {
            X86Simd::Avx2(_) => SelectedBackend::Avx2,
            X86Simd::Sse2(_) => SelectedBackend::Sse2,
        }
        #[cfg(target_arch = "aarch64")]
        {
            SelectedBackend::Neon
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            SelectedBackend::Fallback
        }
    }
    /// The `Avx2` token of an x86-64 backend that runs AVX2.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub fn avx2_token(self) -> Option<fearless_simd::Avx2> {
        match self.0 {
            X86Simd::Avx2(t) => Some(t),
            X86Simd::Sse2(_) => None,
        }
    }
    /// The `Neon` token of an AArch64 backend.
    #[cfg(target_arch = "aarch64")]
    #[inline]
    pub fn neon_token(self) -> Option<fearless_simd::Neon> {
        Some(self.0)
    }
    /// The tokens [`with_simd!`] matches on.
    #[cfg(target_arch = "x86_64")]
    #[doc(hidden)]
    #[inline]
    pub fn x86_simd(self) -> X86Simd {
        self.0
    }
    /// The token [`with_simd!`] runs its body with.
    #[cfg(not(target_arch = "x86_64"))]
    #[doc(hidden)]
    #[inline]
    pub fn token(self) -> Tokens {
        self.0
    }
}
impl fmt::Debug for SimdBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SimdBackend").field(&self.kind()).finish()
    }
}
impl PartialEq for SimdBackend {
    fn eq(&self, other: &Self) -> bool {
        self.kind() == other.kind()
    }
}
impl Eq for SimdBackend {}
/// A token or backend whose target-feature scope [`in_scope!`](crate::in_scope!) and [`with_simd!`](crate::with_simd!) enter.
pub trait TargetScope: Copy {
    /// Runs `body` with this scope's target features enabled.
    fn scope<R>(self, body: impl FnOnce() -> R) -> R;
}
impl<S: Simd> TargetScope for S {
    #[expect(clippy::inline_always, reason = "the body must inline into the scope")]
    #[inline(always)]
    fn scope<R>(self, body: impl FnOnce() -> R) -> R {
        self.vectorize(body)
    }
}
impl TargetScope for SimdBackend {
    #[expect(clippy::inline_always, reason = "the body must inline into the scope")]
    #[inline(always)]
    fn scope<R>(self, body: impl FnOnce() -> R) -> R {
        crate::with_simd!(self, _simd => body())
    }
}
/// [`core::array::from_fn`] built in its caller below the v3 floor.
#[expect(clippy::inline_always, reason = "the array must build in its caller")]
#[inline(always)]
pub fn lanes_from_fn<T: Copy, const N: usize>(mut element: impl FnMut(usize) -> T) -> [T; N] {
    if cfg!(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            target_feature = "fma",
            target_feature = "bmi1",
            target_feature = "bmi2",
            target_feature = "f16c",
            target_feature = "lzcnt"
        ),
        all(target_arch = "aarch64", target_feature = "neon")
    )) {
        return core::array::from_fn(element);
    }
    const { assert!(N > 0) };
    let mut array = [element(0); N];
    for (i, slot) in array.iter_mut().enumerate().skip(1) {
        *slot = element(i);
    }
    array
}
/// Runs `$body` with the concrete `fearless_simd` token `$simd` of `$backend`.
#[macro_export]
macro_rules! with_simd {
    ($backend:expr, $simd:ident => $body:expr) => {{
        let __backend: $crate::simd::SimdBackend = $backend;
        #[cfg(target_arch = "x86_64")]
        {
            match $crate::simd::SimdBackend::x86_simd(__backend) {
                $crate::simd::X86Simd::Avx2($simd) => $crate::in_scope!($simd, $body),
                $crate::simd::X86Simd::Sse2(__floor) => {
                    let $simd = __floor.token();
                    $crate::simd::TargetScope::scope(
                        $simd,
                        #[inline(always)]
                        || $body,
                    )
                }
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let $simd = $crate::simd::SimdBackend::token(__backend);
            $crate::in_scope!($simd, $body)
        }
    }};
}
/// Runs `$body` in the target-feature scope of `$simd`; a closure in it that stays out of line needs a scope of its own.
#[macro_export]
macro_rules! in_scope {
    ($simd:expr, $body:expr) => {{
        #[cfg(any(
            all(
                target_arch = "x86_64",
                target_feature = "avx2",
                target_feature = "fma",
                target_feature = "bmi1",
                target_feature = "bmi2",
                target_feature = "f16c",
                target_feature = "lzcnt"
            ),
            all(target_arch = "aarch64", target_feature = "neon")
        ))]
        {
            let _ = $simd;
            $body
        }
        #[cfg(not(any(
            all(
                target_arch = "x86_64",
                target_feature = "avx2",
                target_feature = "fma",
                target_feature = "bmi1",
                target_feature = "bmi2",
                target_feature = "f16c",
                target_feature = "lzcnt"
            ),
            all(target_arch = "aarch64", target_feature = "neon")
        )))]
        {
            $crate::simd::TargetScope::scope(
                $simd,
                #[inline(always)]
                || $body,
            )
        }
    }};
}
/// Proof token that the host x86-64 CPU supports `x86-64-v4` base AVX-512
/// (`avx512f`, `avx512dq`, `avx512cd`, `avx512bw`, `avx512vl`) with `x86-64-v3`.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Avx512V4(());
#[cfg(target_arch = "x86_64")]
type WideToken = Option<Avx512V4>;
#[cfg(not(target_arch = "x86_64"))]
type WideToken = Option<core::convert::Infallible>;
/// Validated backend produced at session startup.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedBackend {
    backend: SimdBackend,
    wide: WideToken,
    #[cfg(target_arch = "x86_64")]
    icelake: Option<fearless_simd::Avx512>,
}
impl PartialEq for ResolvedBackend {
    fn eq(&self, other: &Self) -> bool {
        self.kind() == other.kind()
    }
}
impl Eq for ResolvedBackend {}
impl ResolvedBackend {
    /// Coarse backend tag for observation outside hot loops.
    pub const fn kind(self) -> SelectedBackend {
        if self.wide.is_some() {
            SelectedBackend::Avx512
        } else {
            self.backend.kind()
        }
    }
    /// Lowercase name matching [`SelectedBackend::as_str`].
    pub const fn name(self) -> &'static str {
        self.kind().as_str()
    }
    /// The level the decode pipeline's kernels run at.
    pub const fn backend(self) -> SimdBackend {
        self.backend
    }
    /// The `x86-64-v4` AVX-512 proof token of an AVX-512 selection.
    #[cfg(target_arch = "x86_64")]
    pub const fn avx512_v4_token(self) -> Option<Avx512V4> {
        self.wide
    }
    /// The Ice Lake `fearless_simd::Avx512` token when both selected and supported.
    #[cfg(target_arch = "x86_64")]
    pub const fn avx512_token(self) -> Option<fearless_simd::Avx512> {
        self.icelake
    }
}
#[derive(Clone, Copy)]
struct HostSimd {
    level: Level,
    #[cfg(target_arch = "x86_64")]
    avx512_v4: Option<Avx512V4>,
}
static CACHED_HOST: OnceLock<HostSimd> = OnceLock::new();
fn cached_host() -> HostSimd {
    *CACHED_HOST.get_or_init(|| {
        let level = Level::new();
        #[cfg(target_arch = "x86_64")]
        let avx512_v4 = (level.as_avx2().is_some()
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma")
            && std::arch::is_x86_feature_detected!("bmi1")
            && std::arch::is_x86_feature_detected!("bmi2")
            && std::arch::is_x86_feature_detected!("f16c")
            && std::arch::is_x86_feature_detected!("lzcnt")
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512dq")
            && std::arch::is_x86_feature_detected!("avx512cd")
            && std::arch::is_x86_feature_detected!("avx512bw")
            && std::arch::is_x86_feature_detected!("avx512vl"))
        .then_some(Avx512V4(()));
        HostSimd {
            level,
            #[cfg(target_arch = "x86_64")]
            avx512_v4,
        }
    })
}
fn capabilities_from_host(host: HostSimd) -> CpuCapabilities {
    let mut c = CpuCapabilities {
        sse2: false,
        avx2: false,
        avx512: false,
        neon: false,
    };
    #[cfg(target_arch = "x86_64")]
    {
        c.sse2 = !STATIC_AVX2 && host.level.as_sse2().is_some();
        c.avx2 = host.level.as_avx2().is_some();
        c.avx512 = host.avx512_v4.is_some();
    }
    #[cfg(target_arch = "aarch64")]
    {
        c.neon = host.level.as_neon().is_some();
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = host;
    c
}
/// Returns the process-cached host SIMD capability set.
pub fn detect_capabilities() -> CpuCapabilities {
    capabilities_from_host(cached_host())
}
fn select_policy_kind(
    policy: SimdPolicy,
    caps: CpuCapabilities,
) -> Result<SelectedBackend, UnsupportedBackendError> {
    let err = || UnsupportedBackendError {
        requested: policy,
        capabilities: caps,
    };
    let pick = |ok: bool, kind| ok.then_some(kind).ok_or_else(err);
    #[cfg(target_arch = "x86_64")]
    match policy {
        SimdPolicy::Auto if caps.avx512_qualified_for_auto() => Ok(SelectedBackend::Avx512),
        SimdPolicy::Auto if caps.avx2 => Ok(SelectedBackend::Avx2),
        SimdPolicy::Auto | SimdPolicy::Sse2 => pick(caps.has_sse2(), SelectedBackend::Sse2),
        SimdPolicy::Avx2 => pick(caps.avx2, SelectedBackend::Avx2),
        SimdPolicy::Avx512 => pick(caps.avx512, SelectedBackend::Avx512),
        SimdPolicy::Neon => Err(err()),
    }
    #[cfg(target_arch = "aarch64")]
    match policy {
        SimdPolicy::Auto | SimdPolicy::Neon => pick(caps.neon, SelectedBackend::Neon),
        _ => Err(err()),
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    match policy {
        SimdPolicy::Auto => Ok(SelectedBackend::Fallback),
        _ => Err(err()),
    }
}
/// Validates and resolves `policy` against cached host SIMD capabilities.
///
/// # Errors
/// Returns [`UnsupportedBackendError`] when the host CPU or build cannot satisfy `policy`.
pub fn resolve_backend(policy: SimdPolicy) -> Result<ResolvedBackend, UnsupportedBackendError> {
    let host = cached_host();
    let capabilities = capabilities_from_host(host);
    let selected = select_policy_kind(policy, capabilities)?;
    let err = || UnsupportedBackendError {
        requested: policy,
        capabilities,
    };
    #[cfg(target_arch = "x86_64")]
    match selected {
        SelectedBackend::Avx2 | SelectedBackend::Avx512 => host
            .level
            .as_avx2()
            .map(|t| ResolvedBackend {
                backend: SimdBackend(X86Simd::Avx2(t)),
                wide: host
                    .avx512_v4
                    .filter(|_| selected == SelectedBackend::Avx512),
                icelake: host
                    .level
                    .as_avx512()
                    .filter(|_| selected == SelectedBackend::Avx512),
            })
            .ok_or_else(err),
        SelectedBackend::Sse2 => {
            use sse2_floor::Sse2Support as _;
            host.level
                .as_sse2()
                .zip(sse2_floor::BuildFloor::AVAILABLE)
                .map(|t| ResolvedBackend {
                    backend: SimdBackend(X86Simd::Sse2(Sse2Floor(t))),
                    wide: None,
                    icelake: None,
                })
                .ok_or_else(err)
        }
        _ => Err(err()),
    }
    #[cfg(target_arch = "aarch64")]
    match selected {
        SelectedBackend::Neon => host
            .level
            .as_neon()
            .map(|t| ResolvedBackend {
                backend: SimdBackend(t),
                wide: None,
            })
            .ok_or_else(err),
        _ => Err(err()),
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    match selected {
        SelectedBackend::Fallback => Ok(ResolvedBackend {
            backend: SimdBackend(match host.level {
                Level::Fallback(t) => t,
                _ => fearless_simd::Fallback::new(),
            }),
            wide: None,
        }),
        _ => Err(err()),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capability_detection_and_backend_resolution() {
        let caps = detect_capabilities();
        assert_eq!(caps, detect_capabilities());
        assert_eq!(
            caps.avx512_qualified_for_auto(),
            caps.has_avx512() && caps.has_avx2()
        );
        let auto = resolve_backend(SimdPolicy::Auto).expect("supported host baseline");
        let backend = auto.backend();
        let expected_be = match auto.kind() {
            SelectedBackend::Avx512 => SelectedBackend::Avx2,
            other => other,
        };
        assert_eq!(
            (backend.kind(), backend.scope(|| backend.kind())),
            (expected_be, expected_be)
        );
        #[cfg(target_arch = "x86_64")]
        {
            let avx2 = CpuCapabilities::from_flags(true, true, false, false);
            assert_eq!(
                select_policy_kind(SimdPolicy::Auto, avx2),
                Ok(SelectedBackend::Avx2)
            );
            assert_eq!(
                select_policy_kind(SimdPolicy::Avx2, avx2),
                Ok(SelectedBackend::Avx2)
            );
            assert_eq!(
                select_policy_kind(SimdPolicy::Avx512, avx2),
                Err(UnsupportedBackendError {
                    requested: SimdPolicy::Avx512,
                    capabilities: avx2
                })
            );
            assert!(select_policy_kind(SimdPolicy::Neon, avx2).is_err());
            let dual = CpuCapabilities::from_flags(true, true, true, false);
            assert_eq!(
                select_policy_kind(SimdPolicy::Auto, dual),
                Ok(SelectedBackend::Avx512)
            );
            assert_eq!(
                select_policy_kind(SimdPolicy::Avx512, dual),
                Ok(SelectedBackend::Avx512)
            );
            let sse2 = CpuCapabilities::from_flags(true, false, false, false);
            for p in [SimdPolicy::Auto, SimdPolicy::Sse2] {
                assert_eq!(
                    select_policy_kind(p, sse2).ok(),
                    sse2.has_sse2().then_some(SelectedBackend::Sse2)
                );
            }
            for p in [SimdPolicy::Avx2, SimdPolicy::Avx512, SimdPolicy::Neon] {
                assert!(select_policy_kind(p, sse2).is_err());
            }
            let none = CpuCapabilities::from_flags(false, false, false, false);
            for p in [
                SimdPolicy::Auto,
                SimdPolicy::Sse2,
                SimdPolicy::Avx2,
                SimdPolicy::Avx512,
            ] {
                assert!(select_policy_kind(p, none).is_err());
            }
            assert_eq!(caps.has_sse2(), Level::baseline().as_avx2().is_none());
            assert_eq!(
                resolve_backend(SimdPolicy::Sse2)
                    .map(ResolvedBackend::kind)
                    .ok(),
                caps.has_sse2().then_some(SelectedBackend::Sse2)
            );
            let exp = if caps.has_avx512() {
                SelectedBackend::Avx512
            } else if caps.has_avx2() {
                SelectedBackend::Avx2
            } else {
                SelectedBackend::Sse2
            };
            assert_eq!(
                (auto.kind(), resolve_backend(SimdPolicy::Avx2).is_ok()),
                (exp, caps.has_avx2())
            );
            assert_eq!(
                resolve_backend(SimdPolicy::Avx512).is_ok(),
                caps.has_avx512()
            );
            assert!(resolve_backend(SimdPolicy::Neon).is_err());
            assert_eq!(
                backend.avx2_token().is_some(),
                backend.kind() != SelectedBackend::Sse2
            );
            assert_eq!(
                auto.avx512_v4_token().is_some(),
                auto.kind() == SelectedBackend::Avx512
            );
            assert_eq!(
                auto.avx512_token().is_some(),
                auto.kind() == SelectedBackend::Avx512 && cached_host().level.as_avx512().is_some()
            );
            if let Ok(avx2) = resolve_backend(SimdPolicy::Avx2) {
                assert!(avx2.avx512_v4_token().is_none() && avx2.avx512_token().is_none());
            }
            assert_eq!(core::mem::size_of::<Avx512V4>(), 0);
            if STATIC_AVX2 {
                assert_eq!(core::mem::size_of::<SimdBackend>(), 0);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let neon = CpuCapabilities::from_flags(false, false, false, true);
            assert_eq!(
                (
                    select_policy_kind(SimdPolicy::Auto, neon),
                    select_policy_kind(SimdPolicy::Neon, neon)
                ),
                (Ok(SelectedBackend::Neon), Ok(SelectedBackend::Neon))
            );
            for p in [SimdPolicy::Sse2, SimdPolicy::Avx2, SimdPolicy::Avx512] {
                assert!(select_policy_kind(p, neon).is_err());
            }
            let none = CpuCapabilities::from_flags(false, false, false, false);
            assert!(
                select_policy_kind(SimdPolicy::Auto, none).is_err()
                    && select_policy_kind(SimdPolicy::Neon, none).is_err()
            );
            assert!(
                caps.has_neon() && auto.kind() == SelectedBackend::Neon && auto.name() == "neon"
            );
            assert_eq!(
                resolve_backend(SimdPolicy::Neon).map(ResolvedBackend::kind),
                Ok(SelectedBackend::Neon)
            );
            for p in [SimdPolicy::Sse2, SimdPolicy::Avx2, SimdPolicy::Avx512] {
                assert!(resolve_backend(p).is_err());
            }
            assert!(backend.neon_token().is_some());
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            assert!(
                auto.kind() == SelectedBackend::Fallback
                    && resolve_backend(SimdPolicy::Sse2).is_err()
            );
        }
    }
}
