// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

type Sides = [[u16; GROUP]; 2];

/// The `qThr` and `side` words of each lane of `sides`, looked up lane by
/// lane in `cache`.
fn oracle(cache: &StrengthCache, sides: Sides) -> [[u16; GROUP]; 4] {
    let mut words = [[0; GROUP]; 4];
    for (index, qindexes) in sides.iter().enumerate() {
        for (lane, &qindex) in qindexes.iter().enumerate() {
            let (q_thr, side) = cache.get(u32::from(qindex));
            words[2 * index][lane] = q_thr.clamp(0, 0x7fff) as u16;
            words[2 * index + 1][lane] = side.clamp(0, 0x7fff) as u16;
        }
    }
    words
}

/// Asserts that one [`Strengths`] over `cache` gives every group of `groups`,
/// in order, the words of [`oracle`].
fn assert_groups_match<S: Simd>(simd: S, cache: &StrengthCache, groups: &[Sides]) {
    let mut strengths = Strengths::new(cache);
    for &sides in groups {
        let [curr, prev] = sides.map(|side| u16x16::from_slice(simd, &side));
        let words = strengths.of(simd, curr, prev).map(SimdBase::to_array);
        assert_eq!(words, oracle(cache, sides), "qindex lanes {sides:?}");
    }
}

fn lcg(state: &mut u64) -> usize {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    (*state >> 33) as usize
}

/// `qindex` values past both bit depths' `MaxQ`, at it and at zero.
const EXTREMES: [u16; 10] = [0, 1, 254, 255, 256, 302, 303, 304, 1000, u16::MAX - 1];

/// Lane groups of every shape: all lanes equal, each side uniform, all 32
/// lanes distinct, the [`EXTREMES`], and random draws from pools of 1 to 32
/// values.
fn groups() -> Vec<Sides> {
    let uniform = |curr: u16, prev: u16| [[curr; GROUP], [prev; GROUP]];
    let distinct = |index: usize| 3 + 9 * index as u16;
    let extremes = |shift: usize| {
        let lane = |index: usize| EXTREMES[(index + shift) % EXTREMES.len()];
        [
            core::array::from_fn(lane),
            core::array::from_fn(|index| lane(index + 3)),
        ]
    };
    let mut groups = vec![
        uniform(0, 0),
        uniform(120, 120),
        uniform(120, 120),
        uniform(303, 303),
        uniform(40, 200),
        uniform(200, 40),
        uniform(40, 40),
        [
            core::array::from_fn(distinct),
            core::array::from_fn(|index| distinct(index + GROUP)),
        ],
        extremes(0),
        extremes(5),
    ];
    let mut state = 0x5eed;
    for _ in 0..400 {
        let pool: [u16; 2 * GROUP] = core::array::from_fn(|_| (lcg(&mut state) % 304) as u16);
        let size = 1 + lcg(&mut state) % pool.len();
        let mut side = || core::array::from_fn(|_| pool[lcg(&mut state) % size]);
        groups.push([side(), side()]);
    }
    groups
}

#[test]
fn lane_strengths_match_the_lane_by_lane_lookup() {
    let groups = groups();
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let cache = StrengthCache::new(-6, 3, bit_depth);
        baseline_simd!(simd => assert_groups_match(simd, &cache, &groups));
    }
}

#[test]
fn lane_strengths_keep_to_15_bits() {
    let cache = StrengthCache::new(0, 0, BitDepth::Ten);
    for (qindex, strengths) in [
        (7, (i32::MAX, i32::MAX)),
        (9, (0x8001, 3)),
        (11, (4, 0x8000)),
    ] {
        cache.values[qindex].store(
            u64::from(strengths.0 as u32) | (u64::from(strengths.1 as u32) << 32),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    let lane = |index: usize| [7, 9, 11][index % 3];
    let sides = [
        core::array::from_fn(lane),
        core::array::from_fn(|index| lane(index + 1)),
    ];
    baseline_simd!(simd => assert_groups_match(simd, &cache, &[sides]));
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_strengths() {
    use crate::kernel_timing::{Fixture, checked_case, fingerprint};
    use std::hint::black_box;

    fn cases<S: Simd>(
        simd: S,
        depth: BitDepth,
        policy: &str,
        resolved: splot_core::simd::ResolvedBackend,
    ) {
        use std::sync::atomic::Ordering;
        let cache = StrengthCache::new(-6, 3, depth);
        for (name, distinct) in [("cached", 1), ("four", 4), ("distinct", 32)] {
            let sides: Sides = core::array::from_fn(|side| {
                core::array::from_fn(|lane| 20 + ((side * GROUP + lane) % distinct) as u16)
            });
            let expected = oracle(&cache, sides);
            let final_qindex = 20 + distinct as u16 - 1;
            let (q_thr, side) = cache.get(u32::from(final_qindex));
            let expected_last = (final_qindex, [q_thr as u16, side as u16]);
            let [curr, prev] = sides.map(|side| u16x16::from_slice(simd, &side));
            for first in [false, true] {
                if first && distinct != 1 {
                    continue;
                }
                let suffix = if first { "/first-lookup" } else { "" };
                let label = format!("deblock/strengths/{depth:?}/{name}{suffix}");
                let route = if first {
                    "first-lookup"
                } else if distinct == 1 {
                    "last-hit"
                } else {
                    "distinct"
                };
                let id = format!("deblock.strengths.{route}.{}", resolved.backend().kind());
                let descriptor = format!(
                    r#"{{"version":1,"operation":"deblock.strengths","bit_depth":{},"shape":[2,16],"q_delta":-6,"side_delta":3,"distinct_qindexes":{distinct},"first_lookup":{first},"samples_per_call":32,"parity":true}}"#,
                    depth.bits()
                );
                let mut strengths = Strengths::new(&cache);
                if !first {
                    strengths.last = expected_last;
                }
                let initial = strengths.last;
                let entry = &cache.values[usize::from(sides[0][0])];
                let packed = entry.load(Ordering::Relaxed);
                let initial_entry = if first { 0 } else { packed };
                let fixture = Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(
                        sides
                            .iter()
                            .flatten()
                            .flat_map(|x| x.to_le_bytes())
                            .chain(initial.0.to_le_bytes())
                            .chain(initial.1.iter().flat_map(|x| x.to_le_bytes()))
                            .chain(initial_entry.to_le_bytes()),
                    ),
                    implementation: &id,
                    requested_policy: policy,
                    resolved_backend: resolved.name(),
                    production_dispatch: false,
                };
                checked_case(
                    &label,
                    &fixture,
                    &mut strengths,
                    |s| {
                        if first {
                            s.last = initial;
                            entry.store(0, Ordering::Relaxed);
                        }
                        s.of(simd, black_box(curr), black_box(prev))
                    },
                    |s, got| {
                        assert_eq!(got.map(SimdBase::to_array), expected, "{label}");
                        assert_eq!(s.last, expected_last, "{label}");
                        assert_eq!(entry.load(Ordering::Relaxed), packed, "{label}");
                    },
                );
            }
        }
    }
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        splot_core::with_simd!(resolved.backend(), simd => cases(simd, depth, policy.as_str(), resolved));
    }
}
