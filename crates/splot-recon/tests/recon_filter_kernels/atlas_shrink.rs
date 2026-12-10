// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{AtlasSample, BitDepth, ResolvedBackend, nearest};

pub(super) fn run<T: AtlasSample>(host: ResolvedBackend, depth: BitDepth) {
    for (source_width, width, first, count, subsampled_x) in [
        (1920usize, 960u32, 951u32, 9usize, false),
        (1920, 960, 0, 960, false),
        (1920, 1279, 1265, 7, true),
        (1920, 1279, 1, 1278, false),
        (960, 1279, 1, 639, true),
    ] {
        let step = 1 + u64::from(subsampled_x);
        let coordinate = |i: usize| {
            let x = u64::from(first) + i as u64 * step;
            (x * source_width as u64 / u64::from(width)) as usize
        };
        let guard = depth.max_sample();
        let poison = T::try_from_u16(guard).unwrap();
        let mut source = vec![poison; source_width];
        for i in 0..count {
            let value = ((i * 193 + 37) % usize::from(guard)) as u16;
            source[coordinate(i)] = T::try_from_u16(value).unwrap();
        }
        let label = format!(
            "recon/atlas_shrink/{}bit/{source_width}to{width}/step{step}/first{first}/{count}",
            depth.bits()
        );
        nearest(
            host,
            depth,
            &label,
            &source,
            0,
            width,
            first,
            step as u32,
            count,
        );
    }
}
