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

pub(super) struct ShuffleSetup {
    pub(super) offsets: [u32; 8],
    pub(super) thresholds: [u32; 8],
    pub(super) advance: u64,
    pub(super) fraction: u64,
}

#[inline]
pub(super) fn shuffle_setup(width: u64, delta: u64) -> ShuffleSetup {
    let mut offsets = [0; 8];
    let mut thresholds = [0; 8];
    let (mut advance, mut fraction) = (0, 0);
    for (offset, threshold) in offsets.iter_mut().zip(&mut thresholds) {
        *offset = advance as u32;
        *threshold = (width - fraction) as u32;
        fraction += delta;
        if fraction >= width {
            fraction -= width;
            advance += 1;
        }
    }
    ShuffleSetup {
        offsets,
        thresholds,
        advance,
        fraction,
    }
}
