// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The AVX-512 kernels bound for the registered fixtures, and the backends of the host the tests loop over.

#[cfg(target_arch = "x86_64")]
use {crate::IntraRectBlockSize, splot_core::simd::Avx512V4, std::sync::OnceLock};

#[cfg(target_arch = "x86_64")]
pub(crate) type PaethFn<O> = fn(IntraRectBlockSize, (&[O], &[O], u16), &mut [O], usize);
#[cfg(target_arch = "x86_64")]
pub(crate) type PaletteFn<O> = fn([u8; 16], Option<[u8; 16]>, &[u8], &mut [O]) -> u8;
#[cfg(target_arch = "x86_64")]
pub(crate) type IstSumsFn = fn(
    &[[i16; 2 * crate::secondary_transform::IST_8X8_WIDTH];
         crate::secondary_transform::IST_8X8_HEIGHT / 2],
    &[i32],
    bool,
) -> [i32; crate::secondary_transform::IST_8X8_WIDTH];

#[cfg(target_arch = "x86_64")]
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

#[cfg(target_arch = "x86_64")]
wide_kernels! {
    paeth_u8: PaethFn<u8> => crate::avx512_v4::bind_paeth_u8;
    paeth_u16: PaethFn<u16> => crate::avx512_v4::bind_paeth_u16;
    palette_u8: PaletteFn<u8> => crate::avx512_v4::bind_palette_u8;
    palette_u16: PaletteFn<u16> => crate::avx512_v4::bind_palette_u16;
    ist_8x8_sums: IstSumsFn => crate::avx512_v4::bind_ist_8x8_sums;
}

pub(crate) mod test_support {
    use splot_core::simd::SimdBackend;

    /// The baseline backend, then the AVX-512 one on a host that has it.
    pub(crate) fn host_backends() -> impl Iterator<Item = SimdBackend> {
        #[cfg(target_arch = "x86_64")]
        let wide = avx512_backend();
        #[cfg(not(target_arch = "x86_64"))]
        let wide = None;
        core::iter::once(crate::test_backend()).chain(wide)
    }

    /// The host's `x86-64-v4` AVX-512 backend; a run with
    /// `SPLOT_REQUIRE_AVX512` set fails on a host without one.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn avx512_backend() -> Option<SimdBackend> {
        let native = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512).ok();
        assert!(
            native.is_some() || std::env::var_os("SPLOT_REQUIRE_AVX512").is_none(),
            "SPLOT_REQUIRE_AVX512 is set on a host without AVX-512"
        );
        native
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) mod catalog;
