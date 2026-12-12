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

pub(crate) trait Job {
    type Output;

    #[cfg(test)]
    const CALLABLE: &'static str;

    fn usdot_wins(&self) -> bool;

    #[cfg(test)]
    fn direct_rank(&self) -> u8;

    fn mla(self, t: Neon) -> Self::Output;

    unsafe fn sdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified dotprod.

    unsafe fn usdot(self, t: Neon) -> Self::Output; // SAFETY: caller verified i8mm.
}

mod selection {
    use super::{Job, families};
    use fearless_simd::Neon;

    #[inline(always)]
    #[expect(clippy::inline_always, reason = "one dispatch per kernel call")]
    pub(crate) fn run<J: Job>(t: Neon, job: J) -> J::Output {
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

    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(in crate::subpel_mc) struct NeonFamilyDecl {
        pub(in crate::subpel_mc) cap: u8,
        pub(in crate::subpel_mc) variant: &'static str,
        pub(in crate::subpel_mc) isa: &'static str,
        pub(in crate::subpel_mc) required_features: &'static [&'static str],
        pub(in crate::subpel_mc) constraints: &'static str,
    }

    macro_rules! declare_neon_families {
        (
            shared: {
                variant: $shared_variant:literal,
                isa: $shared_isa:literal,
                features: [$($shared_feat:literal),+ $(,)?],
                constraints: $shared_constraints:literal $(,)?
            },
            families: [
                $(
                    $name:ident => {
                        cap: $cap:literal,
                        variant: $variant:literal,
                        isa: $isa:literal,
                        features: [$($feat:literal),+ $(,)?],
                        constraints: $constraints:literal,
                        method: $method:ident $(,)?
                    }
                ),+ $(,)?
            ]
        ) => {
            #[derive(Clone, Copy, Eq, PartialEq)]
            enum Family {
                $($name,)+
            }

            impl SelectedFamily {
                #[inline(always)]
                #[allow(clippy::inline_always, reason = "keep direct calls to each job method")]
                fn run<J: Job>(&self, t: Neon, job: J) -> J::Output {
                    // SAFETY: select checks the CPU features before production or direct test use.
                    unsafe {
                        match self.0 {
                            $(Family::$name => job.$method(t),)+
                        }
                    }
                }
            }

            #[cfg(test)]
            pub(in crate::subpel_mc) const NEON_SHARED_FAMILY: NeonFamilyDecl = NeonFamilyDecl {
                cap: 0,
                variant: $shared_variant,
                isa: $shared_isa,
                required_features: &[$($shared_feat),+],
                constraints: $shared_constraints,
            };

            #[cfg(test)]
            pub(in crate::subpel_mc) const NEON_FAMILIES: &[NeonFamilyDecl] = &[
                $(
                    NeonFamilyDecl {
                        cap: $cap,
                        variant: $variant,
                        isa: $isa,
                        required_features: &[$($feat),+],
                        constraints: $constraints,
                    },
                )+
            ];

            #[cfg(test)]
            impl<const CAP: u8> DirectFamily<CAP> {
                const FAMILY: Family = [$(Family::$name),+][CAP as usize];
            }

            #[cfg(test)]
            fn info_for<J: Job>(job: &J, family: Family) -> FamilyInfo {
                let (variant, isa) = if job.direct_rank() == 0 {
                    ($shared_variant, $shared_isa)
                } else {
                    match family {
                        $(Family::$name => ($variant, $isa),)+
                    }
                };
                FamilyInfo {
                    callable: J::CALLABLE,
                    variant,
                    isa,
                }
            }

            #[cfg(test)]
            macro_rules! for_each_registered {
                ($job:expr, |$info:ident, $family:ident| $body:block) => {{
                    let job = $job;
                    $(if let Some(($family, $info)) =
                        $crate::subpel_mc::eight_bit::neon::dot::DirectFamily::<$cap>::admit(job)
                    {
                        $body
                    })+
                }};
            }
        };
    }

    declare_neon_families! {
        shared: {
            variant: "shared",
            isa: "neon",
            features: ["neon"],
            constraints: "vertical-only byte motion; shared across dot families",
        },
        families: [
            Mla => {
                cap: 0,
                variant: "mla",
                isa: "neon",
                features: ["neon"],
                constraints: "horizontal filtered byte motion; fallback without dotprod",
                method: mla,
            },
            Sdot => {
                cap: 1,
                variant: "sdot",
                isa: "neon+dotprod",
                features: ["neon", "dotprod"],
                constraints: "horizontal filtered byte motion; dotprod baseline",
                method: sdot,
            },
            Usdot => {
                cap: 2,
                variant: "usdot",
                isa: "neon+dotprod+i8mm",
                features: ["neon", "dotprod", "i8mm"],
                constraints: "direct: horizontal filtered w>=8; production prefers w>=8 strips/programs/compound strips, 8x8 windows",
                method: usdot,
            },
        ]
    }

    #[cfg(test)]
    #[allow(
        clippy::single_component_path_imports,
        reason = "re-export macro from selection module"
    )]
    pub(in crate::subpel_mc) use for_each_registered;

    #[cfg(test)]
    #[derive(Clone, Copy)]
    pub(crate) struct FamilyInfo {
        callable: &'static str,
        pub(in crate::subpel_mc) variant: &'static str,
        pub(in crate::subpel_mc) isa: &'static str,
    }

    #[cfg(test)]
    impl FamilyInfo {
        pub(in crate::subpel_mc) fn implementation(self) -> String {
            format!("{}.{}", self.callable, self.variant)
        }
    }

    #[cfg(test)]
    pub(crate) struct DirectFamily<const CAP: u8>(());

    #[cfg(test)]
    impl<const CAP: u8> DirectFamily<CAP> {
        pub(crate) fn admit(job: &impl Job) -> Option<(Self, FamilyInfo)> {
            (CAP <= job.direct_rank() && select(CAP, || true).0 == Self::FAMILY)
                .then(|| (Self(()), info_for(job, Self::FAMILY)))
        }

        #[inline]
        #[expect(
            clippy::unused_self,
            reason = "the receiver proves CPU feature admission"
        )]
        pub(crate) fn run<J: Job>(&self, t: Neon, job: J) -> J::Output {
            SelectedFamily(Self::FAMILY).run(t, job)
        }
    }

    #[cfg(test)]
    pub(in crate::subpel_mc) fn family_info(job: &impl Job) -> FamilyInfo {
        info_for(job, select(families(), || job.usdot_wins()).0)
    }
}
pub(crate) use selection::run;
#[cfg(test)]
pub(in crate::subpel_mc) use selection::{
    DirectFamily, FamilyInfo, NEON_FAMILIES, NEON_SHARED_FAMILY, family_info, for_each_registered,
};

#[cfg(test)]
fn rank(w: usize, horizontal: bool) -> u8 {
    if !horizontal {
        0
    } else if w == 4 {
        1
    } else {
        2
    }
}

#[cfg(test)]
fn block_rank(block: &super::Block<'_, u8>) -> u8 {
    rank(block.w, block.horizontal.is_some())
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

impl Job for crate::warp_prediction::WarpSums<'_, '_> {
    type Output = [[int32x4_t; 2]; 8];

    #[cfg(test)]
    const CALLABLE: &'static str = "warp.byte.neon";

    #[inline]
    fn usdot_wins(&self) -> bool {
        false
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        1
    }

    #[inline]
    fn mla(self, t: Neon) -> Self::Output {
        self.baseline(t)
    }

    /// Safety: caller verified dotprod.
    #[target_feature(enable = "neon,dotprod")]
    unsafe fn sdot(self, t: Neon) -> Self::Output {
        self.dot(t)
    }

    /// Safety: caller verified i8mm.
    #[target_feature(enable = "neon,dotprod,i8mm")]
    unsafe fn usdot(self, t: Neon) -> Self::Output {
        self.dot(t)
    }
}

impl<O: ByteOut> Job for Strip<'_, '_, O> {
    type Output = ();

    #[cfg(test)]
    const CALLABLE: &'static str = "subpel.byte.neon";

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.0.horizontal.is_some() && self.0.w >= 8
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        block_rank(self.0)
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

    #[cfg(test)]
    const CALLABLE: &'static str = "subpel.paired-put.neon";

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.0[0].usdot_wins()
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        self.0[0].direct_rank().max(self.0[1].direct_rank())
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

    #[cfg(test)]
    const CALLABLE: &'static str = if CELL {
        "subpel.compound-cell.neon"
    } else {
        "subpel.compound-strips.neon"
    };

    #[inline]
    fn usdot_wins(&self) -> bool {
        !CELL && self.0[0][0].w >= 8 && self.0[0][0].horizontal.is_some()
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        self.0
            .iter()
            .flatten()
            .map(|block| block_rank(block))
            .max()
            .unwrap_or(0)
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

    #[cfg(test)]
    const CALLABLE: &'static str = "subpel.cell-windows.neon";

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.1
            .iter()
            .all(|window| window.w == 8 && window.horizontal.is_some())
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        self.1
            .iter()
            .map(|window| rank(usize::from(window.w), window.horizontal.is_some()))
            .max()
            .unwrap_or(0)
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

    #[cfg(test)]
    const CALLABLE: &'static str = "subpel.cell-program.neon";

    #[inline]
    fn usdot_wins(&self) -> bool {
        self.1 == 8
    }

    #[cfg(test)]
    fn direct_rank(&self) -> u8 {
        let w = self.1;
        let filter = self.0.filter;
        rank(
            w,
            self.0.cells.iter().any(|(_, placements)| {
                placements.iter().any(|&(start, _)| {
                    super::Window::of_filters([filter; 2], w, w, start)
                        .horizontal
                        .is_some()
                })
            }),
        )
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
pub(crate) fn with_family_cap<T>(cap: u8, test: impl FnOnce() -> T) -> T {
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
    use super::super::{Put, Strip, put};
    use super::{
        Job, NEON_FAMILIES, NEON_SHARED_FAMILY, Neon, families, family_info, for_each_registered,
        run, with_family_cap,
    };
    use crate::subpel_mc::{InterpolationFilter, block::Window};

    struct FamilyProbe<'a, J>(&'a J);

    impl<J: Job> Job for FamilyProbe<'_, J> {
        type Output = &'static str;
        const CALLABLE: &'static str = J::CALLABLE;

        fn usdot_wins(&self) -> bool {
            self.0.usdot_wins()
        }

        fn direct_rank(&self) -> u8 {
            self.0.direct_rank()
        }

        fn mla(self, _: Neon) -> Self::Output {
            "mla"
        }

        /// Safety: The probe returns a label and executes no SDOT instruction.
        unsafe fn sdot(self, _: Neon) -> Self::Output {
            "sdot"
        }

        /// Safety: The probe returns a label and executes no USDOT instruction.
        unsafe fn usdot(self, _: Neon) -> Self::Output {
            "usdot"
        }
    }

    #[test]
    fn neon_dot_family_dispatch() {
        assert!(!NEON_SHARED_FAMILY.required_features.is_empty());
        assert!(!NEON_SHARED_FAMILY.constraints.is_empty());
        for (index, decl) in NEON_FAMILIES.iter().enumerate() {
            assert_eq!(usize::from(decl.cap), index);
            assert!(!decl.variant.is_empty());
            assert!(!decl.isa.is_empty());
            assert!(!decl.required_features.is_empty());
            assert!(!decl.constraints.is_empty());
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
            let job = &Strip(
                &block,
                &mut Put::<u8> {
                    output: &mut [],
                    stride: 8,
                },
            );
            for (cap, requested) in [(0, "mla"), (1, "sdot"), (2, "usdot")] {
                let expected = match (cap, dotprod, i8mm, shape) {
                    (0, _, _, _) | (_, false, _, _) => "mla",
                    (2, true, true, "horizontal") => "usdot",
                    _ => "sdot",
                };
                let mut output = [0_u8; 64];
                let (selected, info) = with_family_cap(cap, || {
                    assert!(put(neon, &block, &mut output, 8));
                    (run(neon, FamilyProbe(job)), family_info(job))
                });
                let family = info.variant;
                assert_eq!(selected, expected);
                assert_eq!(
                    family,
                    if shape == "vertical" {
                        "shared"
                    } else {
                        expected
                    }
                );
                assert_eq!(families(), saved);
                if cap == 0 {
                    assert!(output.iter().any(|&pixel| pixel != 0));
                    reference = output;
                }
                assert_eq!(output, reference);
                println!(
                    "backend={} shape={shape} cap={cap} requested_max={requested} selected_family={selected} implementation_family={family} fallback={} dotprod={dotprod} i8mm={i8mm}",
                    backend.kind().as_str(),
                    selected != requested,
                );
            }
            let mut available = Vec::new();
            for_each_registered!(job, |info, family| {
                let mut output = [0; 64];
                family.run(
                    neon,
                    Strip(
                        &block,
                        &mut Put {
                            output: &mut output,
                            stride: 8,
                        },
                    ),
                );
                assert_eq!(output, reference);
                let implementation = info.implementation();
                assert_eq!(implementation, format!("subpel.byte.neon.{}", info.variant));
                assert!(!available.contains(&implementation));
                available.push(implementation);
            });
            assert_eq!(
                available.len(),
                1 + usize::from(dotprod && shape == "horizontal")
                    + usize::from(dotprod && i8mm && shape == "horizontal")
            );
        }
    }
}
