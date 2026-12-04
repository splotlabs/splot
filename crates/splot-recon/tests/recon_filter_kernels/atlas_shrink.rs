// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    AtlasSample, BitDepth, ResolvedBackend, black_box, check_output, measure, prime_output,
};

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
        let expected: Vec<_> = (0..count).map(|i| source[coordinate(i)].to_u16()).collect();
        let mut out = vec![poison; count + 2];
        let run = |out: &mut [T]| {
            T::nearest_atlas_row(host.backend(), out, &source, width, first, subsampled_x).unwrap();
        };
        prime_output(&mut out[1..=count], &expected);
        run(&mut out[1..=count]);
        check_output(&out[1..=count], &expected);
        assert_eq!(out[0].to_u16(), guard);
        assert_eq!(out[count + 1].to_u16(), guard);
        measure(
            &format!(
                "recon/atlas_shrink/{}bit/{source_width}to{width}/step{step}/first{first}/{count}",
                depth.bits()
            ),
            || run(black_box(&mut out[1..=count])),
        );
    }
}
