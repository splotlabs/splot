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
    avx512_icelake: bool,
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
    /// Whether the Ice Lake AVX-512 extensions are available too.
    pub const fn has_avx512_icelake(self) -> bool {
        self.avx512_icelake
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
            avx512_icelake: false,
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
/// Proof token that the host x86-64 CPU supports `x86-64-v4` base AVX-512
/// (`avx512f`, `avx512dq`, `avx512cd`, `avx512bw`, `avx512vl`) with `x86-64-v3`.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Avx512V4(());
#[cfg(target_arch = "x86_64")]
type WideToken = Option<(Avx512V4, Option<fearless_simd::Avx512>)>;
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
struct NeonDot {
    i8mm: bool,
}
/// CPU features and SIMD tokens selected once at startup.
#[derive(Clone, Copy)]
pub struct SimdBackend {
    #[cfg(target_arch = "aarch64")]
    dot: Option<NeonDot>,
    tokens: Tokens,
    #[cfg(target_arch = "x86_64")]
    wide: WideToken,
}
impl SimdBackend {
    /// Observation tag of the widest level this backend runs.
    pub const fn kind(self) -> SelectedBackend {
        #[cfg(target_arch = "x86_64")]
        match self.tokens {
            X86Simd::Avx2(_) if self.wide.is_some() => SelectedBackend::Avx512,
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
    /// Lowercase name matching [`SelectedBackend::as_str`].
    pub const fn name(self) -> &'static str {
        self.kind().as_str()
    }
    /// This backend without its AVX-512 kernels, for work they do not speed up.
    #[must_use]
    #[inline]
    pub const fn without_avx512(self) -> Self {
        Self {
            #[cfg(target_arch = "x86_64")]
            wide: None,
            ..self
        }
    }
    /// The `x86-64-v4` AVX-512 proof token of an AVX-512 selection.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub const fn avx512_v4(self) -> Option<Avx512V4> {
        match self.wide {
            Some((v4, _)) => Some(v4),
            None => None,
        }
    }
    /// The Ice Lake token when both the selected policy and host allow it.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub fn avx512_token(self) -> Option<fearless_simd::Avx512> {
        self.wide?.1
    }
    /// The `Avx2` token of an x86-64 backend that runs AVX2.
    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub fn avx2_token(self) -> Option<fearless_simd::Avx2> {
        match self.tokens {
            X86Simd::Avx2(t) => Some(t),
            X86Simd::Sse2(_) => None,
        }
    }
    /// The host can run signed byte dot products.
    #[cfg(target_arch = "aarch64")]
    pub const fn has_dotprod(self) -> bool {
        cfg!(target_feature = "dotprod") || self.dot.is_some()
    }
    /// The host can also run mixed-sign byte dot products.
    #[cfg(target_arch = "aarch64")]
    pub const fn has_i8mm(self) -> bool {
        matches!(self.dot, Some(NeonDot { i8mm: true }))
    }
    /// The `Neon` token of an AArch64 backend.
    #[cfg(target_arch = "aarch64")]
    #[inline]
    pub fn neon_token(self) -> Option<fearless_simd::Neon> {
        Some(self.tokens)
    }
    /// The tokens [`with_simd!`] matches on.
    #[cfg(target_arch = "x86_64")]
    #[doc(hidden)]
    #[inline]
    pub fn x86_simd(self) -> X86Simd {
        self.tokens
    }
    /// The token [`with_simd!`] runs its body with.
    #[cfg(not(target_arch = "x86_64"))]
    #[doc(hidden)]
    #[inline]
    pub fn token(self) -> Tokens {
        self.tokens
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
#[derive(Clone, Copy)]
struct HostSimd {
    #[cfg(target_arch = "aarch64")]
    dot: Option<NeonDot>,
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
            #[cfg(target_arch = "aarch64")]
            dot: std::arch::is_aarch64_feature_detected!("dotprod").then(|| NeonDot {
                i8mm: std::arch::is_aarch64_feature_detected!("i8mm"),
            }),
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
        avx512_icelake: false,
        neon: false,
    };
    #[cfg(target_arch = "x86_64")]
    {
        c.sse2 = !STATIC_AVX2 && host.level.as_sse2().is_some();
        c.avx2 = host.level.as_avx2().is_some();
        c.avx512 = host.avx512_v4.is_some();
        c.avx512_icelake = c.avx512 && host.level.as_avx512().is_some();
    }
    #[cfg(target_arch = "aarch64")]
    {
        c.neon = host.level.as_neon().is_some();
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    let _ = host.level;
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
    match policy {
        SimdPolicy::Auto if caps.avx512_qualified_for_auto() => Ok(SelectedBackend::Avx512),
        SimdPolicy::Avx512 if caps.avx512 => Ok(SelectedBackend::Avx512),
        SimdPolicy::Auto | SimdPolicy::Avx2 if caps.avx2 => Ok(SelectedBackend::Avx2),
        SimdPolicy::Auto | SimdPolicy::Sse2 if caps.sse2 => Ok(SelectedBackend::Sse2),
        SimdPolicy::Auto | SimdPolicy::Neon if caps.neon => Ok(SelectedBackend::Neon),
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        SimdPolicy::Auto => Ok(SelectedBackend::Fallback),
        _ => Err(UnsupportedBackendError {
            requested: policy,
            capabilities: caps,
        }),
    }
}
/// Validates and resolves `policy` against cached host SIMD capabilities.
///
/// # Errors
/// Returns [`UnsupportedBackendError`] when the host CPU or build cannot satisfy `policy`.
pub fn resolve_backend(policy: SimdPolicy) -> Result<SimdBackend, UnsupportedBackendError> {
    let host = cached_host();
    let capabilities = capabilities_from_host(host);
    let selected = select_policy_kind(policy, capabilities)?;
    match selected {
        #[cfg(target_arch = "x86_64")]
        SelectedBackend::Avx2 | SelectedBackend::Avx512 => {
            host.level.as_avx2().map(|t| SimdBackend {
                tokens: X86Simd::Avx2(t),
                wide: host
                    .avx512_v4
                    .filter(|_| selected == SelectedBackend::Avx512)
                    .map(|v4| (v4, host.level.as_avx512())),
            })
        }
        #[cfg(target_arch = "x86_64")]
        SelectedBackend::Sse2 => {
            use sse2_floor::Sse2Support as _;
            host.level
                .as_sse2()
                .zip(sse2_floor::BuildFloor::AVAILABLE)
                .map(|t| SimdBackend {
                    tokens: X86Simd::Sse2(Sse2Floor(t)),
                    wide: None,
                })
        }
        #[cfg(target_arch = "aarch64")]
        SelectedBackend::Neon => host.level.as_neon().map(|tokens| SimdBackend {
            tokens,
            dot: host.dot,
        }),
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        SelectedBackend::Fallback => Some(SimdBackend {
            tokens: fearless_simd::Fallback::new(),
        }),
        _ => None,
    }
    .ok_or(UnsupportedBackendError {
        requested: policy,
        capabilities,
    })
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
        let base = auto.without_avx512();
        let expected_base = match auto.kind() {
            SelectedBackend::Avx512 => SelectedBackend::Avx2,
            other => other,
        };
        assert_eq!((base.kind(), auto.scope(|| base)), (expected_base, base));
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
                    .map(SimdBackend::kind)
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
                auto.avx2_token().is_some(),
                auto.kind() != SelectedBackend::Sse2
            );
            for (backend, wide) in [(auto, caps.has_avx512()), (base, false)] {
                assert_eq!(backend.avx512_v4().is_some(), wide);
                assert_eq!(
                    backend.avx512_token().is_some(),
                    wide && caps.has_avx512_icelake()
                );
                assert_eq!(backend == base, !wide);
            }
            if let Ok(avx2) = resolve_backend(SimdPolicy::Avx2) {
                assert_eq!(avx2, base);
            }
            if let Ok(wide) = resolve_backend(SimdPolicy::Avx512) {
                assert_eq!(wide, auto);
            }
            assert_eq!(core::mem::size_of::<Avx512V4>(), 0);
            if STATIC_AVX2 {
                assert_eq!(core::mem::size_of::<SimdBackend>(), 1);
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let neon = CpuCapabilities::from_flags(false, false, false, true);
            let none = CpuCapabilities::from_flags(false, false, false, false);
            let dot = std::arch::is_aarch64_feature_detected!("dotprod");
            let mixed = dot && std::arch::is_aarch64_feature_detected!("i8mm");
            assert!(caps.has_neon() && auto.name() == "neon");
            for policy in [SimdPolicy::Auto, SimdPolicy::Neon] {
                assert_eq!(select_policy_kind(policy, neon), Ok(SelectedBackend::Neon));
                assert!(select_policy_kind(policy, none).is_err());
                let backend = resolve_backend(policy).unwrap();
                assert_eq!(backend.kind(), SelectedBackend::Neon);
                assert!(backend.neon_token().is_some());
                assert_eq!((backend.has_dotprod(), backend.has_i8mm()), (dot, mixed));
            }
            for p in [SimdPolicy::Sse2, SimdPolicy::Avx2, SimdPolicy::Avx512] {
                assert!(select_policy_kind(p, neon).is_err());
                assert!(resolve_backend(p).is_err());
            }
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
