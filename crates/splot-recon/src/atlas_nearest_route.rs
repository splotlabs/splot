// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NearestRoute {
    Copy,
    Unzip,
    Shuffle,
    Gather,
}

#[inline]
pub(super) fn nearest_route(source: u32, width: u32, step: u32) -> NearestRoute {
    if width == source {
        return if step == 1 {
            NearestRoute::Copy
        } else {
            NearestRoute::Unzip
        };
    }
    if u64::from(step) * u64::from(source) <= u64::from(width) {
        NearestRoute::Shuffle
    } else {
        NearestRoute::Gather
    }
}
