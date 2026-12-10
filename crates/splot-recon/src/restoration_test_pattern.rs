// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{BitDepth, ReconSample};

pub(crate) fn pattern_plane<T: ReconSample>(
    w: usize,
    h: usize,
    depth: BitDepth,
    kind: u8,
    mut state: u64,
) -> Vec<T> {
    let max = depth.max_sample();
    state ^= u64::from(kind);
    (0..w * h)
        .map(|i| {
            let v = match kind {
                0 => 0,
                1 => max,
                2 => {
                    if (i + (i / w)).is_multiple_of(2) {
                        0
                    } else {
                        max
                    }
                }
                _ => {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state as u16) % (max + 1)
                }
            };
            T::try_from_u16(v).unwrap()
        })
        .collect()
}
