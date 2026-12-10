// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The choice between the `usdot`, the `sdot` and the multiply-accumulate kernels, and the `usdot` instruction, which has no intrinsic yet.

#![allow(
    unsafe_code,
    reason = "enters the dot-product kernels on a CPU detected to have them"
)]

use super::{Block, ByteOut, Compound, Programs, Strip, Strips, Windows};
use core::arch::aarch64::{int8x16_t, int32x4_t, uint8x16_t};
use fearless_simd::Neon;

pub(super) trait Job {
    type Output;

    fn usdot_wins(&self) -> bool;

    fn mla(self, t: Neon) -> Self::Output;

    unsafe fn sdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified dotprod.

    unsafe fn usdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified i8mm.
}

mod selection {
    use super::{Job, families};
    use fearless_simd::Neon;

    #[cfg(test)]
    use super::super::{Block, Put, Strip};
    #[cfg(test)]
    use super::strip_usdot_wins;

    #[inline(always)]
    #[expect(clippy::inline_always, reason = "one dispatch per kernel call")]
    pub(in crate::subpel_mc) fn run<J: Job>(t: Neon, job: J) -> J::Output {
        select(families(), || job.usdot_wins()).run(t, job)
    }

    struct SelectedFamily(Family);

    #[inline(always)]
    #[expect(clippy::inline_always, reason = "one dispatch per kernel call")]
    fn select(cap: u8, usdot_wins: impl FnOnce() -> bool) -> SelectedFamily {
        let family = if !std::arch::is_aarch64_feature_detected!("dotprod") || cap == 0 {
            Family::Mla
        } else if usdot_wins() && std::arch::is_aarch64_feature_detected!("i8mm") && cap > 1 {
            Family::Usdot
        } else {
            Family::Sdot
        };
        SelectedFamily(family)
    }

    macro_rules! register {
        ($($family:ident = $cap:literal => $call:ident),+ $(,)?) => {
            #[derive(Clone, Copy, Eq, PartialEq)]
            #[repr(u8)]
            enum Family { $($family = $cap),+ }

            impl SelectedFamily {
                #[inline(always)]
                #[allow(clippy::inline_always, reason = "keep direct calls to each job method")]
                fn run<J: Job>(&self, t: Neon, job: J) -> J::Output {
                    // SAFETY: select checks the CPU features for the chosen job method.
                    unsafe { match self.0 { $(Family::$family => job.$call(t)),+ } }
                }
            }

            #[cfg(test)]
            impl Family {
                const fn implementation(self) -> &'static str {
                    match self { $(Self::$family => concat!("subpel.byte.neon.", stringify!($call))),+ }
                }
            }

            #[cfg(test)]
            pub(in crate::subpel_mc) fn for_each_byte_put(
                block: &Block<'_, u8>,
                t: Neon,
                stride: usize,
                cases: &mut impl BytePutCases,
            ) {
                $(if select($cap, || strip_usdot_wins(block)).0 == Family::$family {
                    cases.case(Family::$family.implementation(), |output| {
                        SelectedFamily(Family::$family).run(t, Strip(block, &mut Put { output, stride }));
                    });
                })+
            }
        };
    }

    register! { Mla = 0 => mla, Sdot = 1 => sdot, Usdot = 2 => usdot }

    #[cfg(test)]
    pub(in crate::subpel_mc) trait BytePutCases {
        fn case(&mut self, implementation: &'static str, put: impl FnMut(&mut [u8]));
    }

    #[cfg(test)]
    pub(in crate::subpel_mc) fn byte_put_implementation(block: &Block<'_, u8>) -> &'static str {
        select(families(), || strip_usdot_wins(block))
            .0
            .implementation()
    }
}
pub(super) use selection::run;
#[cfg(test)]
pub(in crate::subpel_mc) use selection::{
    BytePutCases, byte_put_implementation, for_each_byte_put,
};

#[inline]
fn strip_usdot_wins(block: &Block<'_, u8>) -> bool {
    block.horizontal.is_some() && block.w >= 8
}

#[inline]
#[target_feature(enable = "neon,i8mm")]
pub(super) fn usdot_lane<const L: usize>(
    mut acc: int32x4_t,
    samples: uint8x16_t,
    taps: int8x16_t,
) -> int32x4_t {
    // SAFETY: one `usdot` on the named registers; `i8mm` is enabled here.
    unsafe {
        core::arch::asm!(
            "usdot {acc:v}.4s, {a:v}.16b, {b:v}.4b[{l}]",
            acc = inout(vreg) acc,
            a = in(vreg) samples,
            b = in(vreg) taps,
            l = const L,
            options(pure, nomem, nostack, preserves_flags),
        );
    }
    acc
}

impl<O: ByteOut> Job for Strip<'_, '_, O> {
    type Output = ();

    #[inline]
    fn usdot_wins(&self) -> bool {
        strip_usdot_wins(self.0)
    }

    #[inline]
    fn mla(self, t: Neon) {
        super::mla_strips(t, self.0, self.1);
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) {
        super::sdot::strips(t, self.0, self.1);
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) {
        super::usdot::strips(t, self.0, self.1);
    }
}

impl<O: ByteOut> Job for Strips<'_, '_, O> {
    type Output = ();

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.0[0].usdot_wins()
    }

    #[inline]
    fn mla(self, t: Neon) {
        for Strip(block, out) in self.0 {
            super::mla_strips(t, block, out);
        }
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) {
        for Strip(block, out) in self.0 {
            super::sdot::strips(t, block, out);
        }
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) {
        for Strip(block, out) in self.0 {
            super::usdot::strips(t, block, out);
        }
    }
}

impl<const CELL: bool, const P: usize> Job for Compound<'_, '_, CELL, P> {
    type Output = ();

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.0[0][0].w >= 16 && self.0[0][0].horizontal.is_some()
    }

    #[inline]
    fn mla(self, t: Neon) {
        let Compound(pairs, forward, outputs) = self;
        for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
            super::mla_compound(t, CELL, blocks, forward, output, stride);
        }
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) {
        let Compound(pairs, forward, outputs) = self;
        for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
            if CELL {
                super::sdot::compound_cell(t, blocks, forward, output, stride);
            } else {
                super::sdot::compound_strips(t, blocks, forward, output, stride);
            }
        }
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) {
        let Compound(pairs, forward, outputs) = self;
        for (blocks, (output, stride)) in pairs.into_iter().zip(outputs) {
            if CELL {
                super::usdot::compound_cell(t, blocks, forward, output, stride);
            } else {
                super::usdot::compound_strips(t, blocks, forward, output, stride);
            }
        }
    }
}

impl Job for Windows<'_, '_> {
    type Output = bool;

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.1
            .iter()
            .all(|window| window.w == 8 && window.horizontal.is_some() && window.vertical.is_some())
    }

    #[inline]
    fn mla(self, t: Neon) -> bool {
        super::mla_windows(t, self)
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) -> bool {
        if self.1[0].w == 4 {
            super::sdot::windows_cell::<4>(t, self)
        } else {
            super::sdot::windows_cell::<8>(t, self)
        }
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) -> bool {
        if self.1[0].w == 4 {
            super::usdot::windows_cell::<4>(t, self)
        } else {
            super::usdot::windows_cell::<8>(t, self)
        }
    }
}

impl Job for Programs<'_, '_> {
    type Output = ();

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.1 == 8
    }

    #[inline]
    fn mla(self, t: Neon) {
        super::mla_program(t, self);
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) {
        *self.2 = if self.1 == 4 {
            super::sdot::run_program::<4>(t, self.0)
        } else {
            super::sdot::run_program::<8>(t, self.0)
        };
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) {
        *self.2 = if self.1 == 4 {
            super::usdot::run_program::<4>(t, self.0)
        } else {
            super::usdot::run_program::<8>(t, self.0)
        };
    }
}

#[cfg(test)]
std::thread_local! {
    /// The kernel families this test thread may run past multiply-accumulates:
    /// 0, 1 (`sdot`) or 2 (`sdot` and `usdot`).
    static FAMILIES: core::cell::Cell<u8> = const { core::cell::Cell::new(2) };
}

#[cfg(test)]
pub(in crate::subpel_mc) fn with_family_cap<T>(cap: u8, test: impl FnOnce() -> T) -> T {
    struct Restore<'a>(&'a core::cell::Cell<u8>, u8);

    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }

    FAMILIES.with(|families| {
        let _restore = Restore(families, families.replace(cap));
        test()
    })
}

#[cfg(test)]
fn families() -> u8 {
    FAMILIES.with(core::cell::Cell::get)
}

#[cfg(not(test))]
const fn families() -> u8 {
    2
}

#[cfg(test)]
mod tests {
    use super::super::put;
    use super::{
        BytePutCases, byte_put_implementation, families, for_each_byte_put, with_family_cap,
    };
    use crate::subpel_mc::{InterpolationFilter, block::Window};

    #[test]
    fn neon_dot_family_dispatch() {
        struct CheckPuts<'a> {
            reference: &'a [u8; 64],
            available: Vec<&'static str>,
        }

        impl BytePutCases for CheckPuts<'_> {
            fn case(&mut self, implementation: &'static str, mut put: impl FnMut(&mut [u8])) {
                let mut output = [0; 64];
                put(&mut output);
                assert_eq!(&output, self.reference);
                assert!(!self.available.contains(&implementation));
                self.available.push(implementation);
            }
        }

        let backend = crate::test_backend();
        let neon = backend.neon_token().unwrap();
        let dotprod = std::arch::is_aarch64_feature_detected!("dotprod");
        let i8mm = std::arch::is_aarch64_feature_detected!("i8mm");
        let samples: [u8; 32 * 16] = core::array::from_fn(|i| (i * 73 + i / 32 * 29) as u8);
        let saved = families();
        for (shape, start) in [("horizontal", [64, 0]), ("vertical", [0, 64])] {
            let window = Window::new(InterpolationFilter::EightTap, 8, 8, start);
            let block = window.block(&samples, 32, 0);
            let mut reference = [0; 64];
            for (cap, requested) in [(0, "mla"), (1, "sdot"), (2, "usdot")] {
                let expected = match (cap, dotprod, i8mm, shape) {
                    (0, _, _, _) | (_, false, _, _) => "mla",
                    (2, true, true, "horizontal") => "usdot",
                    _ => "sdot",
                };
                let mut output = [0_u8; 64];
                let implementation = with_family_cap(cap, || {
                    assert!(put(neon, &block, &mut output, 8));
                    byte_put_implementation(&block)
                });
                let family = implementation.strip_prefix("subpel.byte.neon.").unwrap();
                assert_eq!(family, expected);
                assert_eq!(families(), saved);
                if cap == 0 {
                    assert!(output.iter().any(|&pixel| pixel != 0));
                    reference = output;
                }
                assert_eq!(output, reference);
                println!(
                    "backend={} shape={shape} cap={cap} requested_max={requested} selected_family={family} fallback={} dotprod={dotprod} i8mm={i8mm}",
                    backend.kind().as_str(),
                    family != requested,
                );
            }
            let mut check = CheckPuts {
                reference: &reference,
                available: Vec::new(),
            };
            for_each_byte_put(&block, neon, 8, &mut check);
            assert_eq!(
                check.available.len(),
                1 + usize::from(dotprod) + usize::from(dotprod && i8mm && shape == "horizontal")
            );
        }
    }
}
