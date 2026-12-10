// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

pub(super) trait ObserveRoute {
    #[cfg(target_arch = "aarch64")]
    #[inline]
    fn family_cap(&self) -> u8 {
        2
    }

    #[inline]
    fn window(&mut self, _route: &'static str) {}

    #[inline]
    fn kernel(&mut self, _implementation: &'static str) {}
}

impl ObserveRoute for () {}

#[cfg(feature = "test-oracle")]
pub(super) mod probe;
