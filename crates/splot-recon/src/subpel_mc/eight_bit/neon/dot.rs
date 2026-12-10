// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The choice between the `usdot`, the `sdot` and the multiply-accumulate kernels, and the `usdot` instruction, which has no intrinsic yet.

#![allow(
    unsafe_code,
    reason = "enters the dot-product kernels on a CPU detected to have them"
)]

use super::{ByteOut, Compound, Programs, Strip, Strips, Windows};
use core::arch::aarch64::{int8x16_t, int32x4_t, uint8x16_t};
use fearless_simd::Neon;

pub(super) trait Job {
    type Output;

    fn usdot_wins(&self) -> bool;

    fn mla(self, t: Neon) -> Self::Output;

    unsafe fn sdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified dotprod.

    unsafe fn usdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified i8mm.
}

#[allow(clippy::inline_always, reason = "one dispatch per kernel call")]
#[inline(always)]
pub(super) fn run<J: Job>(t: Neon, job: J) -> J::Output {
    dispatch(t, job, 2, |_| ())
}

#[allow(clippy::inline_always, reason = "one dispatch per kernel call")]
#[inline(always)]
pub(super) fn dispatch<J: Job>(
    t: Neon,
    job: J,
    cap: u8,
    observe: impl FnOnce(&'static str),
) -> J::Output {
    let cap = families().min(cap);
    if !std::arch::is_aarch64_feature_detected!("dotprod") || cap == 0 {
        observe("subpel.byte.neon.mla");
        return job.mla(t);
    }
    let i8mm = job.usdot_wins() && std::arch::is_aarch64_feature_detected!("i8mm");
    // SAFETY: the CPU has `FEAT_DotProd`, and with `i8mm` `FEAT_I8MM`, detected above.
    unsafe {
        if i8mm && cap > 1 {
            observe("subpel.byte.neon.usdot");
            job.usdot(t)
        } else {
            observe("subpel.byte.neon.sdot");
            job.sdot(t)
        }
    }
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
        self.0.horizontal.is_some() && self.0.w >= 8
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
    use super::{Strip, dispatch, families, with_family_cap};
    use crate::subpel_mc::{InterpolationFilter, block::Window, rows::Put};

    #[test]
    fn neon_dot_family_dispatch() {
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
                let mut observed = None;
                with_family_cap(cap, || {
                    let mut put = Put {
                        output: &mut output,
                        stride: 8,
                    };
                    dispatch(neon, Strip(&block, &mut put), 2, |family| {
                        observed = Some(family);
                    });
                });
                let observed = observed.unwrap().strip_prefix("subpel.byte.neon.").unwrap();
                assert_eq!(observed, expected);
                assert_eq!(families(), saved);
                if cap == 0 {
                    assert!(output.iter().any(|&pixel| pixel != 0));
                    reference = output;
                }
                assert_eq!(output, reference);
                println!(
                    "backend={} shape={shape} cap={cap} requested_max={requested} observed_dispatch={observed} fallback={} dotprod={dotprod} i8mm={i8mm}",
                    backend.kind().as_str(),
                    observed != requested,
                );
            }
        }
    }
}
