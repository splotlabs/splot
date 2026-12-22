// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The kernels a decoder selects once, at its start, beyond those its backend runs.

#[cfg(all(test, target_arch = "x86_64"))]
use {crate::IntraRectBlockSize, splot_core::simd::Avx512V4, std::sync::OnceLock};

#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) type PaethFn<O> = fn(IntraRectBlockSize, (&[O], &[O], u16), &mut [O], usize);
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) type PaletteFn<O> = fn([u8; 16], Option<[u8; 16]>, &[u8], &mut [O]) -> u8;
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) type IstSumsFn = fn(
    &[[i16; 2 * crate::secondary_transform::IST_8X8_WIDTH];
         crate::secondary_transform::IST_8X8_HEIGHT / 2],
    &[i32],
    bool,
) -> [i32; crate::secondary_transform::IST_8X8_WIDTH];

#[cfg(all(test, target_arch = "x86_64"))]
macro_rules! wide_kernels {
    ($( $field:ident: $pointer:ty => $binder:path; )*) => {
        /// One entry per kernel and sample type.
        pub(crate) struct WideKernels {
            $(pub(crate) $field: $pointer,)*
        }

        impl WideKernels {
            fn cases(selection: catalog::Selection, wide: Option<&Self>) {
                $(<$pointer as catalog::RegisteredFixture>::cases(
                    &catalog::Row { selection, field: stringify!($field) }, wide.map(|set| set.$field)
                );)*
            }

            /// The set for `token`, bound on first use.
            pub(crate) fn of(token: Avx512V4) -> &'static Self {
                static SET: OnceLock<WideKernels> = OnceLock::new();
                SET.get_or_init(|| Self { $($field: $binder(token),)* })
            }
        }
    };
}

#[cfg(all(test, target_arch = "x86_64"))]
wide_kernels! {
    paeth_u8: PaethFn<u8> => crate::avx512_v4::bind_paeth_u8;
    paeth_u16: PaethFn<u16> => crate::avx512_v4::bind_paeth_u16;
    palette_u8: PaletteFn<u8> => crate::avx512_v4::bind_palette_u8;
    palette_u16: PaletteFn<u16> => crate::avx512_v4::bind_palette_u16;
    ist_8x8_sums: IstSumsFn => crate::avx512_v4::bind_ist_8x8_sums;
}

/// What a decoder selected beyond its backend: the `x86-64-v4` AVX-512 proof token when selected, nothing otherwise.
#[derive(Clone, Copy, Default)]
pub struct KernelSelection {
    #[cfg(target_arch = "x86_64")]
    avx512_v4: Option<splot_core::simd::Avx512V4>,
}

impl PartialEq for KernelSelection {
    fn eq(&self, other: &Self) -> bool {
        self.holds_avx512() == other.holds_avx512()
    }
}
impl Eq for KernelSelection {}
impl core::fmt::Debug for KernelSelection {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("KernelSelection")
            .field("avx512", &self.holds_avx512())
            .finish()
    }
}

impl KernelSelection {
    /// The selection of a decoder that resolved `backend`.
    #[must_use]
    pub const fn of(backend: splot_core::simd::ResolvedBackend) -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            Self {
                avx512_v4: backend.avx512_v4_token(),
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = backend;
            Self {}
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[inline]
    pub(crate) const fn avx512_v4(self) -> Option<splot_core::simd::Avx512V4> {
        self.avx512_v4
    }

    #[cfg(all(test, target_arch = "x86_64"))]
    pub(crate) fn wide(self) -> Option<&'static WideKernels> {
        self.avx512_v4.map(WideKernels::of)
    }

    /// Whether this selection enables `x86-64-v4` AVX-512 kernels.
    #[doc(hidden)]
    #[inline]
    pub const fn has_avx512_v4(self) -> bool {
        self.holds_avx512()
    }

    const fn holds_avx512(self) -> bool {
        #[cfg(target_arch = "x86_64")]
        {
            self.avx512_v4.is_some()
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = self;
            false
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::KernelSelection;
    #[cfg(target_arch = "x86_64")]
    use splot_core::simd::{Avx512V4, SimdPolicy, resolve_backend};

    /// The baseline selection, then the AVX-512 one on a host that has it.
    pub(crate) fn kernel_selections() -> impl Iterator<Item = KernelSelection> {
        #[cfg(target_arch = "x86_64")]
        let wide = native_avx512()
            .and_then(|_| resolve_backend(SimdPolicy::Avx512).ok())
            .map(KernelSelection::of);
        #[cfg(not(target_arch = "x86_64"))]
        let wide = None;
        core::iter::once(KernelSelection::default()).chain(wide)
    }

    /// The host's `x86-64-v4` AVX-512 proof token; a run with
    /// `SPLOT_REQUIRE_AVX512` set fails on a host without one.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn native_avx512() -> Option<Avx512V4> {
        let native = resolve_backend(SimdPolicy::Avx512)
            .ok()
            .and_then(splot_core::simd::ResolvedBackend::avx512_v4_token);
        assert!(
            native.is_some() || std::env::var_os("SPLOT_REQUIRE_AVX512").is_none(),
            "SPLOT_REQUIRE_AVX512 is set on a host without AVX-512"
        );
        native
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use splot_core::simd::{SelectedBackend, SimdPolicy, resolve_backend};

    /// A decoder holds the AVX-512 kernels exactly when it selected AVX-512.
    #[test]
    fn selection_follows_the_resolved_policy() {
        assert_eq!(core::mem::size_of::<KernelSelection>(), 1);
        let forced = resolve_backend(SimdPolicy::Avx2).expect("x86-64-v3 host");
        assert_eq!(KernelSelection::of(forced), KernelSelection::default());
        let auto = resolve_backend(SimdPolicy::Auto).expect("supported host");
        assert_eq!(
            KernelSelection::of(auto).avx512_v4().is_some(),
            auto.kind() == SelectedBackend::Avx512
        );
        if let Ok(wide) = resolve_backend(SimdPolicy::Avx512) {
            assert_ne!(KernelSelection::of(wide), KernelSelection::default());
        }
        assert_eq!(
            resolve_backend(SimdPolicy::Avx512).is_ok(),
            test_support::native_avx512().is_some()
        );
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) mod catalog;
