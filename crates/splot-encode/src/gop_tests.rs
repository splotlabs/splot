// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

/// Plans `frames` input frames that arrive one at a time.
fn run(keyint: u32, mini_gop_size: u8, frames: u64) -> Vec<GopStep> {
    let mut planner = GopPlanner::new(NonZeroU32::new(keyint).unwrap(), mini_gop_size);
    let mut steps = Vec::new();
    let mut queued = 0;
    let mut drain = |queued: &mut usize, ended: bool| {
        while let Some(len) = planner.next_len(*queued, ended) {
            steps.extend(planner.plan(len).unwrap());
            *queued -= len;
        }
    };
    for _ in 0..frames {
        queued += 1;
        drain(&mut queued, false);
    }
    drain(&mut queued, true);
    steps
}

/// Replays `steps` on a model of the reference slots and checks the plan.
fn check(keyint: u32, mini_gop_size: u8, frames: u64) {
    let case = format!("keyint {keyint} mini-GOP {mini_gop_size} frames {frames}");
    let steps = run(keyint, mini_gop_size, frames);
    let mut slots: [Option<u64>; DEFAULT_REF_SLOTS] = [None; DEFAULT_REF_SLOTS];
    let (mut hidden, mut refs, mut outputs) = (Vec::new(), Vec::new(), Vec::new());
    let (mut coded_count, mut key_display, mut after_output) = (0, 0, true);
    let mut shown = Vec::new();
    for step in &steps {
        match *step {
            GopStep::Code(frame) => {
                let display = frame.display_index;
                assert_eq!(frame.frame_index, coded_count, "{case}");
                assert_eq!(frame.opens_temporal_unit, after_output, "{case}");
                assert_eq!(
                    frame.frame_type == FrameType::Key,
                    display % u64::from(keyint) == 0,
                    "{case}: frame {display}"
                );
                if frame.frame_type == FrameType::Key {
                    assert!(frame.show_frame && hidden.is_empty(), "{case}");
                    assert_eq!(frame.refresh_frame_flags, 0xff, "{case}");
                    (key_display, slots) = (display, [None; DEFAULT_REF_SLOTS]);
                    slots[0] = Some(display);
                    refs.clear();
                } else {
                    let valid = (0..DEFAULT_REF_SLOTS)
                        .filter(|&slot| slots[slot].is_some())
                        .fold(0, |mask, slot| mask | 1 << slot);
                    assert_eq!(frame.ref_slots, valid, "{case}: frame {display}");
                    let closest_past = refs.iter().filter(|&&d| d < display).max();
                    let closest_future = refs.iter().filter(|&&d| d > display).min();
                    assert!(closest_past.is_some(), "{case}: frame {display}");
                    for closest in [closest_past, closest_future].into_iter().flatten() {
                        assert!(
                            slots.contains(&Some(*closest)),
                            "{case}: frame {display} lost reference {closest}"
                        );
                    }
                    let newest_shown = slots.iter().flatten().filter(|d| shown.contains(*d)).max();
                    assert!(
                        newest_shown.is_some_and(|&d| display.abs_diff(d) < 128),
                        "{case}: frame {display} cannot derive its OrderHint"
                    );
                    let leaf = frame.show_frame && frame.layer > 0;
                    let refreshed = frame.refresh_frame_flags.count_ones();
                    assert!(
                        refreshed == 1 || leaf && refreshed == 0,
                        "{case}: {display}"
                    );
                    let slot = frame.refresh_frame_flags.trailing_zeros() as usize;
                    if let Some(evicted) = slots.get(slot).copied().flatten() {
                        assert!(
                            !hidden.contains(&evicted),
                            "{case}: frame {display} evicts hidden frame {evicted}"
                        );
                    }
                    if refreshed == 1 {
                        slots[slot] = Some(display);
                    }
                }
                assert_eq!(u64::from(frame.order_hint), display - key_display, "{case}");
                if frame.refresh_frame_flags != 0 {
                    refs.push(display);
                }
                if frame.show_frame {
                    shown.push(display);
                } else {
                    hidden.push(display);
                }
                coded_count += 1;
            }
            GopStep::ShowExisting {
                slot,
                display_index,
                ..
            } => {
                assert!(after_output, "{case}: a show-existing frame opens its unit");
                assert_eq!(slots[slot as usize], Some(display_index), "{case}");
                let at = hidden.iter().position(|&d| d == display_index);
                assert!(at.is_some(), "{case}: {display_index} is not waiting");
                hidden.retain(|&d| d != display_index);
            }
        }
        if let Some(display) = step.output() {
            outputs.push(display);
        }
        after_output = step.output().is_some();
    }
    assert!(hidden.is_empty() && after_output, "{case}");
    assert_eq!(outputs, (0..frames).collect::<Vec<_>>(), "{case}");
    assert_eq!(coded_count, frames, "{case}");
}

#[test]
fn every_plan_shows_frames_in_input_order_from_the_right_slots() {
    for keyint in [1, 2, 3, 5, 7, 8, 9, 16, 17, 30, 64] {
        for mini_gop_size in (1..=8).chain([15, 16, 31, 32]) {
            for frames in 1..=70 {
                check(keyint, mini_gop_size, frames);
            }
        }
    }
    for mini_gop_size in (1..=8).chain([16, 32]) {
        check(600, mini_gop_size, 520);
    }
}

#[test]
fn plans_a_hierarchical_mini_gop_and_a_short_last_one() {
    let order: Vec<_> = run(100, 4, 7)
        .iter()
        .map(|step| match *step {
            GopStep::Code(frame) => (frame.display_index, frame.show_frame),
            GopStep::ShowExisting { display_index, .. } => (display_index, true),
        })
        .collect();
    assert_eq!(
        order,
        [
            (0, true),
            (4, false),
            (2, false),
            (1, true),
            (2, true),
            (3, true),
            (4, true),
            (6, false),
            (5, true),
            (6, true),
        ]
    );
}

#[test]
fn waits_for_a_full_mini_gop_unless_the_input_ended() {
    let mut planner = GopPlanner::new(NonZeroU32::new(10).unwrap(), 4);
    assert_eq!(planner.next_len(0, true), None);
    assert_eq!(planner.next_len(1, false), Some(1));
    planner.plan(1).unwrap();
    assert_eq!(planner.next_len(3, false), None);
    assert_eq!(planner.next_len(3, true), Some(2));
    assert_eq!(planner.next_len(9, false), Some(4));
    planner.plan(4).unwrap();
    planner.plan(4).unwrap();
    assert_eq!(planner.next_display(), 9);
    assert_eq!(
        planner.next_len(5, false),
        Some(1),
        "stops before the key frame"
    );
}

/// A mini-GOP that a key frame or the end of the input cuts short splits into
/// powers of two, also when the frames arrive one at a time. One up to an
/// open-loop key frame or with repeats stays whole.
#[test]
fn incomplete_mini_gops_split_into_powers_of_two() {
    let lens = |mut planner: GopPlanner, frames: usize, arrivals: usize| {
        let (mut lens, mut queued) = (Vec::new(), 0);
        for sent in (0..=frames).step_by(arrivals) {
            queued += if sent == 0 { 0 } else { arrivals };
            while let Some(len) = planner.next_len(queued, sent == frames) {
                planner.plan(len).unwrap();
                lens.push(len);
                queued -= len;
            }
        }
        lens
    };
    let planner = GopPlanner::new(NonZeroU32::new(30).unwrap(), 16);
    for arrivals in [1, 44] {
        assert_eq!(
            lens(planner.clone(), 44, arrivals),
            [1, 16, 8, 4, 1, 1, 8, 4, 1]
        );
    }
    let open_loop = planner.clone().with_open_loop_key(1);
    assert_eq!(lens(open_loop, 31, 31), [1, 16, 14]);
    let mut repeats = planner.with_sef_repeat(true);
    repeats.repeat(3);
    assert_eq!(lens(repeats, 14, 14), [1, 13]);
}

/// A change of the scene that the frame `after` frames past `flash` shows.
pub(crate) fn change(flash: core::ops::Range<u64>, kind: ChangeKind, after: u64) -> SceneChange {
    SceneChange {
        shown_by: flash.end + after,
        flash: flash.into(),
        kind,
    }
}

pub(crate) fn cut(display_index: u64) -> SceneChange {
    change(display_index..display_index, ChangeKind::Cut, 0)
}

/// A cut to `flash` and the return to the scene before it.
fn flash(flash: core::ops::Range<u64>) -> [SceneChange; 2] {
    [cut(flash.start), change(flash, ChangeKind::Return, 0)]
}

#[test]
fn a_limit_shortens_the_next_plans_but_not_the_mini_gop_size() {
    let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 8);
    let mut plan = |limit| {
        planner.set_mini_gop_limit(limit);
        let len = planner.next_len(50, false).unwrap();
        planner.plan(len).unwrap();
        assert_eq!(planner.mini_gop_size(), 8);
        len
    };
    assert_eq!([255, 255, 2, 2, 255].map(&mut plan), [1, 8, 2, 2, 8]);
}

/// No mini-GOP ends in a flash, except one that a flash fills. One with repeats
/// or up to an open-loop key frame keeps its length.
#[test]
fn no_mini_gop_ends_in_a_flash() {
    let lens = |mut planner: GopPlanner, flashes: &[u64], length, frames: usize, window: usize| {
        for &at in flashes {
            for change in flash(at..at + length) {
                planner.add_scene_change(change);
            }
        }
        let (mut lens, mut queued) = (Vec::new(), frames);
        loop {
            planner.set_window(window);
            let Some(len) = planner.next_len(queued, true) else {
                return lens;
            };
            planner.plan(len).unwrap();
            lens.push(len);
            queued -= len;
        }
    };
    let planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 8);
    for (flashes, length, frames, window, expected) in [
        (&[][..], 1, 17, 16, &[1, 8, 8][..]),
        (&[5], 1, 17, 16, &[1, 8, 8]),
        (&[5], 3, 17, 16, &[1, 8, 8]),
        (&[8], 1, 17, 16, &[1, 4, 8, 4]),
        (&[6], 4, 17, 16, &[1, 4, 8, 4]),
        (&[8], 4, 17, 16, &[1, 4, 8, 4]),
        (&[3], 6, 10, 16, &[1, 2, 4, 2, 1]),
        (&[4, 8], 1, 17, 16, &[1, 2, 8, 4, 2]),
        (&[8, 16], 1, 17, 16, &[1, 4, 8, 2, 1, 1]),
        (&[7], 1, 8, 16, &[1, 4, 2, 1]),
        (&[4], 1, 8, 16, &[1, 2, 4, 1]),
        (&[8], 1, 17, 8, &[1, 4, 8, 4]),
        (&[8], 1, 17, 4, &[1, 4, 2, 8, 2]),
        (&[8], 1, 10, 1, &[1, 4, 2, 1, 1, 1]),
    ] {
        let lens = lens(planner.clone(), flashes, length, frames, window);
        assert_eq!(lens, expected, "{flashes:?} {length} {window}");
    }
    let open_loop = GopPlanner::new(NonZeroU32::new(8).unwrap(), 8).with_open_loop_key(1);
    assert_eq!(lens(open_loop, &[8], 1, 9, 16), [1, 8]);
    assert_eq!(lens(planner.with_sef_repeat(true), &[8], 1, 9, 16), [1, 8]);
}

#[test]
fn plans_ippp_with_key_frames_every_keyint() {
    let keyint = NonZeroU32::MIN.saturating_add(2);
    let frames: Vec<_> = (0..7)
        .map(|index| {
            let frame = plan(index, keyint);
            (frame.frame_type, frame.order_hint, frame.show_frame)
        })
        .collect();
    assert_eq!(
        frames,
        [
            (FrameType::Key, 0, true),
            (FrameType::Inter, 1, true),
            (FrameType::Inter, 2, true),
            (FrameType::Key, 0, true),
            (FrameType::Inter, 1, true),
            (FrameType::Inter, 2, true),
            (FrameType::Key, 0, true),
        ]
    );
    assert!((0..5).all(|index| plan(index, NonZeroU32::MIN).frame_type == FrameType::Key));
}

/// Scene cuts are key frames and restart the count of `keyint`. A cut near a
/// key frame is an intra-only frame. No mini-GOP crosses a cut, and no frame
/// references one of another scene. Each case has the changes of the scene, the
/// key frames and the intra-only frames.
#[test]
fn scene_cuts_start_key_frames_or_intra_only_frames() {
    let planner = GopPlanner::new(NonZeroU32::new(40).unwrap(), 8);
    let is_key = |frame: &GopFrame| frame.frame_type == FrameType::Key;
    let cuts = |cuts: &[u64]| cuts.iter().map(|&at| cut(at)).collect::<Vec<_>>();
    let fade = |at| change(at..at + 1, ChangeKind::Fade, 0);
    let cases: [(Vec<SceneChange>, &[u64], &[u64]); 15] = [
        (vec![], &[0, 40, 80], &[]),
        (cuts(&[16, 30]), &[0, 16, 56, 96], &[30]),
        (cuts(&[15, 31]), &[0, 31, 71], &[15]),
        (cuts(&[3, 6, 9, 20, 22]), &[0, 20, 60, 100], &[3, 6, 9, 22]),
        (cuts(&[43, 90]), &[0, 40, 80], &[43, 90]),
        (cuts(&[40, 57]), &[0, 40, 57, 97], &[]),
        (
            [&flash(20..21)[..], &cuts(&[21, 27])].concat(),
            &[0, 21, 61, 101],
            &[27],
        ),
        (
            [&flash(20..24)[..], &cuts(&[22])].concat(),
            &[0, 40, 80],
            &[],
        ),
        (flash(20..37).to_vec(), &[0, 20, 37, 77], &[]),
        (flash(38..42).to_vec(), &[0, 40, 80], &[42]),
        (flash(40..43).to_vec(), &[0, 40, 80], &[43]),
        (
            vec![cut(20), change(20..21, ChangeKind::Cut, 1)],
            &[0, 21, 61, 101],
            &[],
        ),
        (vec![cut(20), fade(20)], &[0, 40, 80], &[]),
        (vec![cut(40), fade(40)], &[0, 40, 80], &[]),
        (
            vec![
                change(20..20, ChangeKind::Cut, 8),
                change(50..50, ChangeKind::Cut, 16),
            ],
            &[0, 20, 60, 100],
            &[],
        ),
    ];
    for (changes, keys, intra_only) in cases {
        let mut planner = planner.clone();
        let cuts = format!("{changes:?}");
        for change in changes {
            planner.add_scene_change(change);
        }
        let mut coded: Vec<GopFrame> = Vec::new();
        let mut slots = [None; 16];
        while planner.next_display() < 104 {
            planner.set_window(16);
            let len = planner.next_len(100, false).unwrap();
            for step in planner.plan(len).unwrap() {
                let GopStep::Code(frame) = step else { continue };
                let references: Vec<u64> = (0..16)
                    .filter(|slot| frame.ref_slots >> slot & 1 == 1)
                    .filter_map(|slot: usize| slots[slot])
                    .collect();
                if !frame.starts_scene() {
                    let scene = frame.scene;
                    assert!(scene.contains(&frame.display_index), "{cuts:?} {frame:?}");
                    assert!(!references.is_empty(), "{cuts:?} {frame:?}");
                    assert!(references.iter().all(|frame| scene.contains(frame)));
                }
                for (slot, held) in slots.iter_mut().enumerate() {
                    if frame.refresh_frame_flags >> slot & 1 == 1 {
                        *held = Some(frame.display_index);
                    }
                }
                coded.push(frame);
            }
        }
        assert_eq!(shown(&coded, is_key), keys, "{cuts}");
        assert_eq!(
            shown(&coded, |frame| frame.intra_only),
            intra_only,
            "{cuts}"
        );
    }
    let options = [
        (None, 0, &[0, 20, 60][..], &[3, 25][..]),
        (Some(3), 0, &[0, 3, 20, 25, 65], &[]),
        (Some(21), 0, &[0, 25, 65], &[3, 20]),
        (Some(40), 0, &[0, 40], &[3, 20, 25]),
        (None, 1, &[0, 3, 20, 25, 65], &[]),
        (Some(40), 1, &[0, 40], &[]),
    ];
    for (min_keyint, layers, keys, intra_only) in options {
        let mut planner = planner
            .clone()
            .with_max_tlayer_id(layers)
            .with_min_keyint(min_keyint.and_then(NonZeroU32::new));
        for change in cuts(&[3, 20, 25]) {
            planner.add_scene_change(change);
        }
        let coded = coded_frames(planner, 70);
        let context = format!("{min_keyint:?} {layers}");
        assert_eq!(shown(&coded, is_key), keys, "{context}");
        assert_eq!(
            shown(&coded, |frame| frame.intra_only),
            intra_only,
            "{context}"
        );
    }
    let mut planner = planner;
    planner.request_key(3);
    assert_eq!(planner.key_distance(), 3);
    planner.plan(1).unwrap();
    assert_eq!(planner.next_key(), 3, "a requested key frame is never near");
    let mut planner = GopPlanner::new(NonZeroU32::new(8).unwrap(), 8).with_open_loop_key(1);
    planner.plan(1).unwrap();
    planner.add_scene_change(cut(8));
    assert_eq!(planner.next_len(20, false), Some(4), "no mini-GOP crosses");
}

/// The display indices of the coded frames of each wave with coded frames of
/// the mini-GOP after the key frame, and the display indices of its non-reference frames.
fn mini_gop_waves(mini_gop_size: u8) -> (Vec<Vec<u64>>, Vec<u64>) {
    let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), mini_gop_size);
    planner.plan(1).unwrap();
    let steps = planner.plan(usize::from(mini_gop_size)).unwrap();
    let frames = |wave: &[GopStep]| -> Vec<GopFrame> {
        wave.iter()
            .filter_map(|step| match *step {
                GopStep::Code(frame) => Some(frame),
                GopStep::ShowExisting { .. } => None,
            })
            .collect()
    };
    let leaves = frames(&steps)
        .into_iter()
        .filter(|frame| frame.refresh_frame_flags == 0)
        .map(|frame| {
            assert!(frame.show_frame && frame.layer > 0, "{frame:?}");
            frame.display_index
        })
        .collect();
    let mut waves = Vec::new();
    let mut left = steps.as_slice();
    while !left.is_empty() {
        let wave = next_wave(left, false);
        left = &left[wave.len()..];
        let coded: Vec<u64> = frames(wave).iter().map(|f| f.display_index).collect();
        if !coded.is_empty() {
            waves.push(coded);
        }
    }
    (waves, leaves)
}

/// With a pyramid limit of 0 the frames between two bases follow in display
/// order and refresh no slot.
#[test]
fn a_reference_limit_leaves_only_bases_in_the_slots() {
    let mut planner = GopPlanner::new(NonZeroU32::new(20).unwrap(), 4).with_reference_layers(0);
    planner.plan(1).unwrap();
    let coded: Vec<(u64, bool)> = planner
        .plan(4)
        .unwrap()
        .iter()
        .filter_map(|step| match step {
            GopStep::Code(frame) => Some((frame.display_index, frame.refresh_frame_flags != 0)),
            GopStep::ShowExisting { .. } => None,
        })
        .collect();
    assert_eq!(coded, [(4, true), (1, false), (2, false), (3, false)]);
}

#[test]
fn leaf_frames_refresh_no_slot_and_code_in_waves() {
    let (waves, leaves) = mini_gop_waves(4);
    assert_eq!(waves, [vec![4], vec![2], vec![1, 3]]);
    assert_eq!(leaves, [1]);
    let (waves, leaves) = mini_gop_waves(8);
    assert_eq!(
        waves,
        [vec![8], vec![4], vec![2], vec![1, 3, 6], vec![5, 7]]
    );
    assert_eq!(leaves, [1, 3, 5]);
    let (waves, leaves) = mini_gop_waves(1);
    assert_eq!(waves, [vec![1]]);
    assert!(leaves.is_empty());
}

/// With overlap, the frames between two base frames code with the second one,
/// and alone when none follows.
#[test]
fn overlapping_waves_end_after_the_last_base_frame() {
    for (layers, expected) in [
        (
            0,
            [
                &[8][..],
                &[1, 2, 3, 4, 5, 6, 7, 16],
                &[9, 10, 11, 12, 13, 14, 15],
            ],
        ),
        (
            1,
            [
                &[8][..],
                &[4, 1, 2, 3, 5, 6, 7, 16],
                &[12, 9, 10, 11, 13, 14, 15],
            ],
        ),
    ] {
        let mut planner =
            GopPlanner::new(NonZeroU32::new(100).unwrap(), 8).with_reference_layers(layers);
        planner.plan(1).unwrap();
        let mut steps = Vec::new();
        let mut waves = Vec::new();
        for len in [8, 8, 0] {
            steps.extend(planner.plan(len).unwrap());
            let wave = next_wave(&steps, true).len();
            let coded = steps
                .drain(..wave)
                .filter(|step| matches!(step, GopStep::Code(_)));
            waves.push(coded.map(|step| step.display_index()).collect::<Vec<_>>());
        }
        assert!(steps.is_empty());
        assert_eq!(waves, expected, "{layers} layers");
    }
}

/// Under [`GopPlanner::with_free_siblings`] a frame reaches the closest stored
/// frame of a lower layer on each side, a base frame the last base frame, and
/// no frame of its own layer in its mini-GOP.
#[test]
fn frames_do_not_reference_their_siblings() {
    use std::collections::{BTreeMap, BTreeSet};
    for (size, layers) in [4, 8, 16]
        .into_iter()
        .flat_map(|s| (0..=3).map(move |l| (s, l)))
    {
        let planner = GopPlanner::new(NonZeroU32::new(40).unwrap(), size)
            .with_reference_layers(layers)
            .with_free_siblings(true);
        let mut slots: [Option<u64>; DEFAULT_REF_SLOTS] = [None; DEFAULT_REF_SLOTS];
        let mut stored: BTreeMap<u64, u8> = BTreeMap::new();
        let mut bases = [0; 2];
        let mut masked = 0;
        for frame in coded_frames(planner, 100) {
            let (display, case) = (frame.display_index, format!("{size} {layers} {frame:?}"));
            if frame.frame_type == FrameType::Key {
                slots = [None; DEFAULT_REF_SLOTS];
                slots[0] = Some(display);
                stored = BTreeMap::from([(display, 0)]);
                bases = [display; 2];
                continue;
            }
            let above = |&(_, &layer): &(&u64, &u8)| layer < frame.layer.max(1);
            let direct = [
                stored.range(..display).rfind(above),
                stored.range(display..).find(above),
            ];
            let direct: BTreeSet<u64> = direct.into_iter().flatten().map(|(&d, _)| d).collect();
            let held: BTreeSet<u64> = slots.iter().copied().flatten().collect();
            let reached: BTreeSet<u64> = (0..DEFAULT_REF_SLOTS)
                .filter(|slot| frame.ref_slots >> slot & 1 == 1)
                .map(|slot| slots[slot].unwrap())
                .collect();
            assert!(direct.is_subset(&reached), "{case}");
            if frame.layer > 0 {
                let sibling = |&other: &u64| other > bases[0] && stored[&other] == frame.layer;
                assert!(!reached.iter().any(sibling), "{case}");
            } else {
                bases = [bases[1], display];
            }
            assert_eq!(frame.explicit_map, reached != held, "{case}");
            let primary = frame.primary_slot.unwrap();
            assert_eq!(frame.ref_slots >> primary & 1, 1, "{case}");
            masked += usize::from(frame.explicit_map);
            if let Some(slot) = frame.first_refresh_slot() {
                slots[slot as usize] = Some(display);
                stored.insert(display, frame.layer);
            }
        }
        assert_eq!(masked > 0, layers > 0, "{size} {layers}");
    }
}

/// Once the key frame has left the slots, a base frame references the last two
/// base frames alone. It still waits for the leaf that its order hint counts from.
#[test]
fn base_frames_reference_the_last_two_base_frames() {
    for (size, layers) in [(8, 2), (16, u8::MAX), (32, u8::MAX)] {
        let planner = GopPlanner::new(NonZeroU32::new(600).unwrap(), size)
            .with_reference_layers(layers)
            .with_free_siblings(true);
        let mut slots = [None; DEFAULT_REF_SLOTS];
        let mut frames: Vec<GopFrame> = Vec::new();
        let (mut bases, mut without_key) = (vec![0], 0);
        for frame in coded_frames(planner, 400) {
            let displays = |mask: u32| -> Vec<u64> {
                let held = (0..DEFAULT_REF_SLOTS).filter(|slot| mask >> slot & 1 == 1);
                let mut displays: Vec<u64> = held.filter_map(|slot| slots[slot]).collect();
                displays.sort_unstable();
                displays
            };
            let last_two = bases[bases.len().saturating_sub(2)..].to_vec();
            if frame.layer == 0 && !slots.contains(&Some(0)) && frame.display_index > 0 {
                assert_eq!(displays(frame.ref_slots), last_two, "{size} {frame:?}");
                let leaf = displays(frame.hint_slots).pop().unwrap();
                let coded = frames.iter().position(|f| f.display_index == leaf);
                assert!(frames_before(frames.iter(), &frame).contains(&coded.unwrap()));
                without_key += 1;
            }
            if frame.layer == 0 && frame.display_index > 0 {
                bases.push(frame.display_index);
            }
            for (slot, held) in slots.iter_mut().enumerate() {
                if frame.refresh_frame_flags >> slot & 1 == 1 {
                    let is_first = frame.frame_type != FrameType::Key || slot == 0;
                    *held = is_first.then_some(frame.display_index);
                }
            }
            frames.push(frame);
        }
        assert!(without_key > 5, "{size}");
    }
}

/// The frames that each frame waits for, and whether it codes its reference
/// map: the second mini-GOP starts after the base frame of the first one.
#[test]
fn frames_wait_only_for_their_references() {
    let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 8)
        .with_reference_layers(2)
        .with_free_siblings(true);
    let mut frames: Vec<GopFrame> = Vec::new();
    let mut waits = Vec::new();
    for len in [1, 8, 8] {
        for step in planner.plan(len).unwrap() {
            if let GopStep::Code(frame) = step {
                let before = frames_before(frames.iter(), &frame);
                let display = |index: usize| frames[index].display_index;
                let before: Vec<u64> = before.into_iter().map(display).collect();
                waits.push((frame.display_index, before, frame.explicit_map));
                frames.push(frame);
            }
        }
    }
    let expected: [(u64, &[u64], bool); 17] = [
        (0, &[], false),
        (8, &[0], false),
        (4, &[0, 8], false),
        (2, &[0, 8, 4], false),
        (1, &[0, 8, 4, 2], false),
        (3, &[0, 8, 4, 2], false),
        (6, &[0, 8, 4], true),
        (5, &[0, 8, 4, 2, 6], false),
        (7, &[0, 8, 4, 2, 6], false),
        (16, &[0, 8], true),
        (12, &[0, 8, 4, 2, 6, 16], false),
        (10, &[0, 8, 4, 2, 6, 16, 12], false),
        (9, &[0, 8, 4, 2, 6, 16, 12, 10], false),
        (11, &[0, 8, 4, 2, 6, 16, 12, 10], false),
        (14, &[0, 8, 4, 2, 6, 16, 12], true),
        (13, &[0, 8, 4, 6, 16, 12, 10, 14], false),
        (15, &[0, 8, 4, 6, 16, 12, 10, 14], false),
    ];
    assert_eq!(
        waits,
        expected.map(|(frame, before, map)| (frame, before.to_vec(), map))
    );
}

/// Each inter frame's primary reference is at or below its layer: the closest
/// layer, an inter frame over the key frame, then the closest display index;
/// key frames have none.
#[test]
fn primary_reference_is_the_closest_layer_at_or_below_the_frame() {
    let mut slots: [Option<u64>; DEFAULT_REF_SLOTS] = [None; DEFAULT_REF_SLOTS];
    let mut primaries = Vec::new();
    for step in run(100, 4, 7) {
        if let GopStep::Code(frame) = step {
            let primary = frame.primary_slot.map(|slot| slots[slot as usize].unwrap());
            primaries.push((frame.display_index, primary));
            for (slot, held) in slots.iter_mut().enumerate() {
                if frame.refresh_frame_flags & 1 << slot != 0 {
                    *held = Some(frame.display_index);
                }
            }
        }
    }
    assert_eq!(
        primaries,
        [
            (0, None),
            (4, Some(0)),
            (2, Some(4)),
            (1, Some(2)),
            (3, Some(2)),
            (6, Some(4)),
            (5, Some(2)),
        ]
    );
}

/// With 3 slots the planner refreshes only slots 0..3 and a key frame
/// refreshes all three; a mini-GOP of 4 needs more than 1 slot, and IPPP
/// codes over 1 slot.
#[test]
fn planners_use_only_their_slots() {
    let keyint = NonZeroU32::new(30).unwrap();
    let mut planner = GopPlanner::new(keyint, 4).with_ref_slots(3);
    for _ in 0..4 {
        let len = planner.next_len(usize::MAX, true).unwrap();
        for step in planner.plan(len).unwrap() {
            if let GopStep::Code(frame) = step {
                assert_eq!(frame.refresh_frame_flags >> 3, 0, "{frame:?}");
                assert_eq!(frame.ref_slots >> 3, 0, "{frame:?}");
                if frame.frame_type == FrameType::Key {
                    assert_eq!(frame.refresh_frame_flags, 0b111);
                }
            }
        }
    }
    let mut small = GopPlanner::new(keyint, 4).with_ref_slots(1);
    let len = small.next_len(usize::MAX, true).unwrap();
    small.plan(len).unwrap();
    let len = small.next_len(usize::MAX, true).unwrap();
    assert!(small.plan(len).is_err());
    let mut ippp = GopPlanner::new(keyint, 1).with_ref_slots(1);
    for _ in 0..4 {
        let len = ippp.next_len(usize::MAX, true).unwrap();
        assert!(
            matches!(&ippp.plan(len).unwrap()[..], [GopStep::Code(frame)] if frame.refresh_frame_flags == 1)
        );
    }
}

/// The fewest slots each mini-GOP size plans over: 1 slot for size 1, 2 for
/// 2, 3 for 4 and 4 for 8; one slot less fails.
#[test]
fn mini_gops_plan_over_their_fewest_slots() {
    let fits = |slots: u8, mini_gop: u8| {
        let mut planner =
            GopPlanner::new(NonZeroU32::new(30).unwrap(), mini_gop).with_ref_slots(slots);
        (0..4).all(|_| {
            let len = planner.next_len(usize::MAX, true).unwrap_or(1);
            planner.plan(len).is_ok()
        })
    };
    for (slots, mini_gop) in [(1, 1), (2, 2), (3, 4), (4, 8)] {
        assert!(fits(slots, mini_gop), "{slots} slots, mini-GOP {mini_gop}");
        if slots > 1 {
            assert!(
                !fits(slots - 1, mini_gop),
                "{} slots, mini-GOP {mini_gop}",
                slots - 1
            );
        }
    }
}

/// The steps of `frames` input frames, queued all at once, with `repeats`
/// marked as repeats in display order.
fn run_repeats(keyint: u32, mini_gop_size: u8, frames: u64, repeats: &[u64]) -> Vec<GopStep> {
    let mut planner =
        GopPlanner::new(NonZeroU32::new(keyint).unwrap(), mini_gop_size).with_sef_repeat(true);
    for &repeat in repeats {
        planner.repeat(repeat);
    }
    let mut steps = Vec::new();
    let mut queued = frames as usize;
    while let Some(len) = planner.next_len(queued, true) {
        steps.extend(planner.plan(len).unwrap());
        queued -= len;
    }
    steps
}

/// A repeat is a show-existing frame with the display order hint of the slot
/// that holds the newest coded frame: right after a key frame, inside the
/// keyint (the mini-GOP stops before it), before a scheduled key frame and
/// at the end of the input. A repeat at a scheduled key frame is coded as
/// the key frame. Every input frame gets one output.
#[test]
fn repeats_show_the_newest_coded_frame_with_an_explicit_order_hint() {
    let steps = run_repeats(10, 4, 13, &[1, 2, 7, 9, 10, 12]);
    let mut slots = [None; MAX_REF_SLOTS];
    let (mut outputs, mut repeats) = (Vec::new(), Vec::new());
    for step in &steps {
        match *step {
            GopStep::Code(frame) => {
                assert_ne!(frame.display_index, 12);
                for slot in 0..MAX_REF_SLOTS {
                    if frame.refresh_frame_flags & 1 << slot != 0 {
                        slots[slot] = Some(frame.display_index);
                    }
                }
            }
            GopStep::ShowExisting {
                slot,
                display_index,
                order_hint: Some(hint),
                ..
            } => {
                let newest = slots.iter().flatten().max().copied();
                assert_eq!(slots[slot as usize], newest, "{display_index}");
                assert_eq!(
                    newest,
                    Some(display_index - 1 - u64::from(display_index == 2))
                );
                assert_eq!(u64::from(hint), display_index % 10, "{display_index}");
                repeats.push(display_index);
            }
            GopStep::ShowExisting { .. } => {}
        }
        outputs.extend(step.output());
    }
    assert_eq!(repeats, [1, 2, 7, 9, 12]);
    assert_eq!(outputs, (0..13).collect::<Vec<_>>());
    let key =
        |step: &GopStep| matches!(step, GopStep::Code(frame) if frame.frame_type == FrameType::Key);
    assert_eq!(steps.iter().filter(|step| key(step)).count(), 2);
}

/// A run of repeats stops where the next coded frame would leave half the
/// order-hint window of the frame it repeats; that frame is coded, and the
/// frames after it repeat it.
#[test]
fn a_repeat_run_stops_inside_half_the_order_hint_window() {
    let steps = run_repeats(300, 4, 140, &(1..140).collect::<Vec<_>>());
    let coded: Vec<u64> = steps
        .iter()
        .filter_map(|step| match step {
            GopStep::Code(frame) => Some(frame.display_index),
            GopStep::ShowExisting { .. } => None,
        })
        .collect();
    assert_eq!(coded, [0, 125]);
    assert_eq!(steps.len(), 140);
    let mut off = GopPlanner::new(NonZeroU32::new(300).unwrap(), 4);
    off.repeat(1);
    assert_eq!(off.next_len(3, true), Some(1));
    off.plan(1).unwrap();
    assert_eq!(off.next_len(3, true), Some(2));
}

/// Explicit open-loop keys share a temporal unit with the first output.
/// Leading frames must preserve both slots until the next regular unit.
#[test]
fn periodic_key_frames_open_their_mini_gops() {
    let mut planner = GopPlanner::new(NonZeroU32::new(12).unwrap(), 4).with_open_loop_key(1);
    planner.request_key(30);
    let mut steps = Vec::new();
    while let Some(len) = planner.next_len(usize::MAX, true) {
        steps.extend(planner.plan(len).unwrap());
        if planner.next_display() > 44 {
            break;
        }
    }
    let frames: Vec<GopFrame> = steps
        .iter()
        .filter_map(|step| match *step {
            GopStep::Code(frame) => Some(frame),
            GopStep::ShowExisting { .. } => None,
        })
        .collect();
    let keys: Vec<(u64, bool)> = frames
        .iter()
        .filter(|frame| frame.frame_type == FrameType::Key)
        .map(|frame| (frame.display_index, frame.open_loop))
        .collect();
    assert_eq!(
        keys,
        [(0, false), (12, true), (24, true), (30, false), (42, true)]
    );
    for olk in frames.iter().filter(|frame| frame.open_loop) {
        let key = olk.display_index;
        assert!(!olk.show_frame && olk.layer == 0 && olk.primary_slot.is_none());
        assert_eq!(olk.refresh_frame_flags.count_ones(), 1);
        let closed_loop = if key > 30 { 30 } else { 0 };
        assert_eq!(
            u64::from(olk.order_hint),
            key - closed_loop,
            "{key}: order hint"
        );
        let at = frames.iter().position(|frame| frame == olk).unwrap();
        let [output, hidden, shown, regular] = frames[at + 1..=at + 4] else {
            unreachable!()
        };
        assert!(output.show_frame && !output.leading && !output.opens_temporal_unit);
        assert!(output.closes_temporal_unit && output.display_index == key - 3);
        assert_eq!(output.ref_slots, olk.refresh_frame_flags);
        let retained = olk.refresh_frame_flags | output.refresh_frame_flags;
        assert_eq!(retained.count_ones(), 2);
        assert_eq!(
            (hidden.display_index, shown.display_index),
            (key - 1, key - 2)
        );
        for frame in [hidden, shown] {
            assert!(frame.leading);
            assert_eq!(frame.refresh_frame_flags & retained, 0);
        }
        assert!(!regular.leading && regular.display_index > key);
        assert_eq!(regular.ref_slots, retained);
    }
    let sefs: Vec<(u64, bool)> = steps
        .iter()
        .filter_map(|step| match *step {
            GopStep::ShowExisting {
                display_index,
                leading,
                ..
            } => Some((display_index, leading)),
            GopStep::Code(_) => None,
        })
        .filter(|&(display, _)| (9..=24).contains(&display))
        .collect();
    assert_eq!(
        sefs,
        [
            (11, true),
            (12, false),
            (14, false),
            (16, false),
            (18, false),
            (20, false),
            (23, true),
            (24, false)
        ]
    );
}

#[test]
fn explicit_open_loop_keys_fit_the_minimum_slots() {
    for size in 2u8..=32 {
        for repeat in [false, true] {
            let key = if repeat { 2 * size - 1 } else { size };
            let planner = GopPlanner::new(NonZeroU32::new(key.into()).unwrap(), size)
                .with_ref_slots(1 + size.ilog2() as u8)
                .with_open_loop_key(1)
                .with_sef_repeat(repeat);
            let repeats: Vec<_> = (2..u64::from(key)).step_by(2).filter(|_| repeat).collect();
            let steps = plan_all(planner, usize::from(key) + 1, &repeats);
            assert!(
                steps
                    .iter()
                    .filter_map(GopStep::output)
                    .eq(0..=u64::from(key))
            );
            assert!(
                steps
                    .iter()
                    .any(|s| matches!(s, GopStep::Code(f) if f.open_loop))
            );
            let outputs = steps.iter().filter_map(|s| match *s {
                GopStep::ShowExisting {
                    display_index,
                    order_hint: Some(_),
                    ..
                } => Some(display_index),
                _ => None,
            });
            assert!(outputs.eq(repeats));
        }
    }
}

/// A periodic key without an earlier picture in its mini-GOP stays closed-loop: with
/// mini-GOPs of one frame every periodic key frame is a closed-loop key frame.
#[test]
fn key_frames_without_leading_frames_stay_closed_loop() {
    let mut planner = GopPlanner::new(NonZeroU32::new(5).unwrap(), 1).with_open_loop_key(1);
    let mut keys = Vec::new();
    while planner.next_display() < 16 {
        let len = planner.next_len(usize::MAX, true).unwrap();
        for step in planner.plan(len).unwrap() {
            if let GopStep::Code(frame) = step {
                assert!(!frame.open_loop && !frame.leading);
                if frame.frame_type == FrameType::Key {
                    keys.push(frame.display_index);
                }
            }
        }
    }
    assert_eq!(keys, [0, 5, 10, 15]);
}

/// The input indices of the frames of `coded` that `keep` accepts.
fn shown(coded: &[GopFrame], keep: fn(&GopFrame) -> bool) -> Vec<u64> {
    let kept = coded.iter().filter(|&frame| keep(frame));
    kept.map(|frame| frame.display_index).collect()
}

/// The coded frames of `planner` over the first `frames` input frames.
fn coded_frames(mut planner: GopPlanner, frames: u64) -> Vec<GopFrame> {
    let mut coded = Vec::new();
    while planner.next_display() < frames {
        let len = planner.next_len(usize::MAX, true).unwrap();
        coded.extend(
            planner
                .plan(len)
                .unwrap()
                .into_iter()
                .filter_map(|step| match step {
                    GopStep::Code(frame) => Some(frame),
                    GopStep::ShowExisting { .. } => None,
                }),
        );
    }
    coded
}

/// With `switch_frames = 2` the layer-0 frame of every second mini-GOP is a
/// switch frame with `PRIMARY_REF_NONE` that refreshes one slot, and the
/// other mini-GOPs keep their intra-only frames.
#[test]
fn every_second_mini_gop_opens_with_a_switch_frame() {
    let planner = GopPlanner::new(NonZeroU32::new(24).unwrap(), 4)
        .with_intra_only(1)
        .with_switch_frames(2, SwitchKind::Switch);
    let frames = coded_frames(planner, 24);
    let shown = |pick: fn(&GopFrame) -> bool| -> Vec<u64> {
        frames
            .iter()
            .filter(|frame| pick(frame))
            .map(|frame| frame.display_index)
            .collect()
    };
    assert_eq!(shown(|frame| frame.switch.is_some()), [8, 16, 22]);
    assert_eq!(shown(|frame| frame.intra_only), [4, 12, 20, 23]);
    for frame in frames.iter().filter(|frame| frame.switch.is_some()) {
        assert_eq!(frame.switch, Some(SwitchKind::Switch));
        assert_eq!((frame.layer, frame.primary_slot), (0, None));
        assert_eq!(frame.refresh_frame_flags.count_ones(), 1);
    }
}

/// A RAS frame references the key frame's slot alone and refreshes every
/// other slot; the frames after it reference only the key frame and the
/// RAS frame, and no frame of the key interval refreshes the key frame's
/// slot.
#[test]
fn ras_frames_keep_only_the_key_frame() {
    let planner =
        GopPlanner::new(NonZeroU32::new(24).unwrap(), 4).with_switch_frames(2, SwitchKind::Ras);
    let frames = coded_frames(planner, 30);
    let ras: Vec<usize> = (0..frames.len())
        .filter(|&at| frames[at].switch == Some(SwitchKind::Ras))
        .collect();
    let displays: Vec<u64> = ras.iter().map(|&at| frames[at].display_index).collect();
    assert_eq!(displays, [8, 16, 22, 28]);
    for &at in &ras {
        let frame = frames[at];
        assert_eq!((frame.ref_slots, frame.refresh_frame_flags), (1, 0xfe));
        assert!(!frame.show_frame && frame.primary_slot.is_none());
        assert_eq!(frames[at + 1].ref_slots, 0b11, "{}", frame.display_index);
    }
    let non_key = frames
        .iter()
        .filter(|frame| frame.frame_type != FrameType::Key);
    assert!(
        non_key
            .clone()
            .all(|frame| frame.refresh_frame_flags & 1 == 0)
    );
    assert!(non_key.clone().all(|frame| frame.ref_slots & 1 == 1));
}
/// Rule R of [`GopPlanner::with_max_tlayer_id`]: for each operating point
/// `n`, a decoder that drops the frames above temporal layer `n` sees, in
/// every frame it keeps, the same slots of that frame's layer or below as the
/// full decoder (§ 6.4.1: the same order hint and reference map). The
/// combinations that `PresetParams::validate` refuses are skipped. Each scene
/// cut is a key frame.
#[test]
fn temporal_layers_keep_the_slots_of_each_operating_point() {
    for max_tlayer_id in 1..=3u8 {
        for mini_gop_size in 1..=32u8 {
            for (slots_used, keyint) in [(8u8, 255u32), (4, 100), (16, 64)] {
                let case = format!(
                    "max_tlayer_id {max_tlayer_id} mini-GOP {mini_gop_size} slots {slots_used}"
                );
                let params = crate::preset::PresetParams {
                    mini_gop_size,
                    bitrate_mini_gop_size: mini_gop_size,
                    lookahead_frames: 32,
                    num_ref_frames: slots_used,
                    max_tlayer_id,
                    implicit_output: true,
                    ..*crate::preset::Preset::default().params()
                };
                if params.validate().is_err() {
                    eprintln!("refused: {case}");
                    continue;
                }
                let mut planner = GopPlanner::new(NonZeroU32::new(keyint).unwrap(), mini_gop_size)
                    .with_ref_slots(slots_used)
                    .with_implicit_output(true)
                    .with_max_tlayer_id(max_tlayer_id);
                for at in [5, 23, 24, 70, 75] {
                    planner.add_scene_change(cut(at));
                }
                let mut steps = Vec::new();
                let mut queued = 0;
                for ended in core::iter::repeat_n(false, 300).chain([true]) {
                    queued += usize::from(!ended);
                    while let Some(len) = planner.next_len(queued, ended) {
                        let planned = planner.plan(len);
                        let Ok(planned) = planned else {
                            panic!("{case}: {planned:?} at display {}", planner.next_display());
                        };
                        steps.extend(planned);
                        queued -= len;
                    }
                }
                let mut decoders = [[None::<(u64, u8)>; 16]; 4];
                let mut coded_layers = [0usize; 4];
                for step in &steps {
                    let GopStep::Code(frame) = *step else {
                        continue;
                    };
                    assert!(!frame.intra_only, "{case}: {frame:?}");
                    let tlayer = frame.tlayer.get();
                    assert_eq!(tlayer, frame.layer.min(max_tlayer_id), "{case}");
                    coded_layers[usize::from(tlayer)] += 1;
                    let visible = |slots: &[Option<(u64, u8)>; 16]| {
                        slots.map(|held| held.filter(|&(_, layer)| layer <= tlayer))
                    };
                    let full = visible(&decoders[3]);
                    for (n, slots) in decoders.iter_mut().enumerate().skip(usize::from(tlayer)) {
                        assert_eq!(
                            visible(slots),
                            full,
                            "{case}: operating point {n}, {frame:?}"
                        );
                        if frame.frame_type == FrameType::Key && !frame.open_loop {
                            *slots = [None; 16];
                            slots[0] = Some((frame.display_index, 0));
                        } else {
                            for (slot, held) in slots.iter_mut().enumerate() {
                                if frame.refresh_frame_flags >> slot & 1 == 1 {
                                    *held = Some((frame.display_index, tlayer));
                                }
                            }
                        }
                    }
                }
                let layers = (mini_gop_size.max(1) - 1)
                    .checked_ilog2()
                    .map_or(0, |log| log + 1);
                for layer in 0..=usize::from(max_tlayer_id).min(layers as usize) {
                    assert!(coded_layers[layer] > 0, "{case}: no frame in layer {layer}");
                }
            }
        }
    }
}

/// With `switch_type = 2`, with SEF or implicit output (and temporal layers
/// up to 2), the switch frame of every second mini-GOP is the
/// first frame of its plan after a key frame alone, finds no hidden frame
/// waiting for output, makes every held slot restricted and restarts
/// `OrderHint` at the frame before its mini-GOP, so the order hints stay
/// under 256 past display index 256 of one key interval. No frame takes a
/// restricted slot as its primary reference.
#[test]
fn restricted_switch_frames_restart_the_order_hint() {
    for (mini_gop_size, implicit) in [1u8, 4, 16]
        .into_iter()
        .flat_map(|size| [(size, false), (size, true)])
    {
        let mut planner = GopPlanner::new(NonZeroU32::new(600).unwrap(), mini_gop_size)
            .with_switch_frames(2, SwitchKind::Restricted)
            .with_implicit_output(implicit)
            .with_max_tlayer_id(if implicit { 2 } else { 0 });
        let (mut queued, mut base, mut switches) = (400, 0, 0);
        let mut restricted = [false; MAX_REF_SLOTS];
        while let Some(len) = planner.next_len(queued, true) {
            queued -= len;
            let held = planner.slots;
            let anchor = planner.next_display().saturating_sub(1);
            let steps = planner.plan(len).unwrap();
            for (at, step) in steps.iter().enumerate() {
                let GopStep::Code(frame) = *step else {
                    continue;
                };
                let case = format!(
                    "mini-GOP {mini_gop_size} implicit {implicit} frame {}",
                    frame.display_index
                );
                if frame.frame_type == FrameType::Key {
                    (base, restricted) = (frame.display_index, [false; MAX_REF_SLOTS]);
                }
                if frame.switch.is_some() {
                    assert_eq!(frame.switch, Some(SwitchKind::Restricted), "{case}");
                    assert_eq!(at, 0, "{case}");
                    assert!(held.iter().flatten().all(|slot| !slot.awaiting_show));
                    (base, restricted, switches) = (anchor, [true; MAX_REF_SLOTS], switches + 1);
                }
                assert_eq!(
                    u64::from(frame.order_hint),
                    frame.display_index - base,
                    "{case}"
                );
                assert!(frame.order_hint < 256, "{case}");
                if let Some(slot) = frame.primary_slot {
                    assert!(!restricted[slot as usize], "{case}");
                }
                for (slot, flag) in restricted.iter_mut().enumerate() {
                    *flag &= frame.refresh_frame_flags >> slot & 1 == 0;
                }
            }
        }
        assert!(
            switches >= 12,
            "mini-GOP {mini_gop_size}: {switches} switches"
        );
    }
    assert!(SwitchKind::from_preset(3).is_err());
}

/// Plans `frames` input frames with `repeats` marked on `planner`.
fn plan_all(mut planner: GopPlanner, frames: usize, repeats: &[u64]) -> Vec<GopStep> {
    for &r in repeats {
        planner.repeat(r);
    }
    let mut steps = Vec::new();
    let mut queued = frames;
    while let Some(len) = planner.next_len(queued, true) {
        steps.extend(planner.plan(len).unwrap());
        queued -= len;
    }
    steps
}

/// A mini-GOP counts coded frames only and spans single and consecutive
/// repeats of both shown leaf frames and hidden frames. Each repeat's
/// `ShowExisting` follows the step that outputs its source (or the previous
/// repeat of that source), references the slot still holding that source,
/// and carries its display `order_hint`. Works with `implicit_output` too.
#[test]
fn mini_gop_spans_repeats_and_emits_each_after_its_source() {
    let repeats: &[u64] = &[2, 5, 6, 8, 10, 11, 14, 17, 20, 23, 25];
    for (mini_gop_size, implicit) in [(4u8, false), (8, false), (4, true), (8, true)] {
        let planner = GopPlanner::new(NonZeroU32::new(20).unwrap(), mini_gop_size)
            .with_sef_repeat(true)
            .with_implicit_output(implicit);
        let steps = plan_all(planner, 27, repeats);
        let (mut slots, mut last_output) = ([None::<u64>; MAX_REF_SLOTS], None::<u64>);
        let (mut outputs, mut explicit, mut layer0_inter) = (Vec::new(), Vec::new(), 0usize);
        for step in &steps {
            match *step {
                GopStep::Code(frame) => {
                    if frame.frame_type == FrameType::Key && !frame.open_loop {
                        slots = [None; MAX_REF_SLOTS];
                        slots[0] = Some(frame.display_index);
                    } else {
                        for (slot, held) in slots.iter_mut().enumerate() {
                            if frame.refresh_frame_flags >> slot & 1 == 1 {
                                *held = Some(frame.display_index);
                            }
                        }
                    }
                    layer0_inter +=
                        usize::from(frame.frame_type == FrameType::Inter && frame.layer == 0);
                    if frame.show_frame {
                        last_output = Some(frame.display_index);
                    }
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    order_hint: Some(hint),
                    leading,
                    ..
                } => {
                    assert!(!leading);
                    let source = (0..display_index)
                        .rev()
                        .find(|d| *d % 20 == 0 || !repeats.contains(d))
                        .unwrap();
                    assert_eq!(slots[slot as usize], Some(source), "repeat {display_index}");
                    assert_eq!(
                        u64::from(hint),
                        display_index % 20,
                        "repeat {display_index}"
                    );
                    if !implicit {
                        assert_eq!(
                            last_output,
                            Some(display_index - 1),
                            "repeat {display_index}"
                        );
                    }
                    last_output = Some(display_index);
                    explicit.push(display_index);
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    order_hint: None,
                    ..
                } => {
                    assert_eq!(slots[slot as usize], Some(display_index));
                    last_output = Some(display_index);
                }
            }
            outputs.extend(step.output());
        }
        let expected_repeats: Vec<u64> = repeats.iter().copied().filter(|&d| d % 20 != 0).collect();
        assert_eq!(explicit, expected_repeats);
        if implicit {
            outputs.sort_unstable();
        }
        assert_eq!(outputs, (0..27).collect::<Vec<_>>());
        assert_eq!(layer0_inter, if mini_gop_size == 8 { 3 } else { 4 });
    }
}

/// Repeats inside mini-GOPs respect the half order-hint window past display
/// index 256, preserve operating-point slot state with `max_tlayer_id`, emit
/// `OBU_LEADING_SEF` for leading frames of open-loop key frames, and work
/// with all three switch-frame kinds.
#[test]
fn repeats_inside_mini_gops_preserve_order_hint_window_and_features() {
    let mut long_reps: Vec<u64> = (202..=295).collect();
    long_reps.extend(298..=360);
    let mut max_shown = 0u64;
    let half_window = 1u64 << (DEFAULT_ORDER_HINT_BITS - 1);
    for step in plan_all(
        GopPlanner::new(NonZeroU32::new(600).unwrap(), 8).with_sef_repeat(true),
        380,
        &long_reps,
    ) {
        match step {
            GopStep::Code(frame) => {
                assert!(frame.display_index.saturating_sub(max_shown) <= half_window);
                if frame.show_frame {
                    max_shown = max_shown.max(frame.display_index);
                }
            }
            GopStep::ShowExisting {
                display_index,
                order_hint: Some(_),
                ..
            } => assert!(display_index.saturating_sub(max_shown) <= half_window),
            GopStep::ShowExisting { .. } => {}
        }
    }

    let reps: Vec<u64> = (1..60).filter(|d| d % 3 == 2).collect();
    for (max_tlayer_id, mini_gop_size) in [(2u8, 8u8), (3, 8), (2, 4)] {
        let planner = GopPlanner::new(NonZeroU32::new(40).unwrap(), mini_gop_size)
            .with_ref_slots(8)
            .with_implicit_output(true)
            .with_max_tlayer_id(max_tlayer_id)
            .with_sef_repeat(true);
        let mut decoders = [[None::<(u64, u8)>; 16]; 4];
        for step in plan_all(planner, 60, &reps) {
            match step {
                GopStep::Code(frame) => {
                    let tlayer = frame.tlayer.get();
                    let visible = |slots: &[Option<(u64, u8)>; 16]| {
                        slots.map(|held| held.filter(|&(_, layer)| layer <= tlayer))
                    };
                    let full = visible(&decoders[3]);
                    for slots in decoders.iter_mut().skip(usize::from(tlayer)) {
                        assert_eq!(visible(slots), full, "{frame:?}");
                        if frame.frame_type == FrameType::Key && !frame.open_loop {
                            *slots = [None; 16];
                            slots[0] = Some((frame.display_index, 0));
                        } else {
                            for (slot, held) in slots.iter_mut().enumerate() {
                                if frame.refresh_frame_flags >> slot & 1 == 1 {
                                    *held = Some((frame.display_index, tlayer));
                                }
                            }
                        }
                    }
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    order_hint: Some(_),
                    ..
                } => {
                    let (src, tlayer) = decoders[3][slot as usize].unwrap();
                    assert_eq!(src, display_index - 1);
                    for slots in decoders.iter().skip(usize::from(tlayer)) {
                        assert_eq!(slots[slot as usize], Some((src, tlayer)));
                    }
                }
                GopStep::ShowExisting { .. } => {}
            }
        }
    }

    let olk = GopPlanner::new(NonZeroU32::new(12).unwrap(), 4)
        .with_open_loop_key(1)
        .with_sef_repeat(true);
    let leading_repeats: Vec<(u64, bool)> = plan_all(olk, 16, &[2, 8, 10, 11, 13])
        .into_iter()
        .filter_map(|step| match step {
            GopStep::ShowExisting {
                display_index,
                order_hint: Some(_),
                leading,
                ..
            } => Some((display_index, leading)),
            _ => None,
        })
        .collect();
    assert_eq!(
        leading_repeats,
        [(2, false), (8, true), (10, true), (11, true), (13, false)]
    );

    let sw_reps: Vec<u64> = (1..320u64).filter(|d| d % 3 == 2).collect();
    for kind in [SwitchKind::Switch, SwitchKind::Ras, SwitchKind::Restricted] {
        let sw = GopPlanner::new(NonZeroU32::new(300).unwrap(), 4)
            .with_switch_frames(2, kind)
            .with_sef_repeat(true);
        let mut outputs = Vec::new();
        for step in plan_all(sw, 320, &sw_reps) {
            if let GopStep::Code(frame) = step
                && kind == SwitchKind::Restricted
            {
                assert!(frame.order_hint < 256);
            }
            outputs.extend(step.output());
        }
        assert_eq!(outputs, (0..320).collect::<Vec<_>>());
    }
    for bad in [0u8, 17, 255] {
        assert!(
            GopPlanner::new(NonZeroU32::new(60).unwrap(), 4)
                .with_order_hint_bits(bad)
                .is_err()
        );
    }
    assert!(
        GopPlanner::new(NonZeroU32::new(60).unwrap(), 4)
            .with_order_hint_bits(16)
            .is_ok()
    );
}

/// Low-delay (`mini_gop_size == 1`) assigns a cyclic 4-frame hierarchy with
/// dedicated rolling L1/L2 slots so L0 anchors persist across cycles, skips L2
/// refresh when only 3 slots are available, and stays flat under BRU, <3
/// slots, reference_layers < 2, or max_tlayer_id > 0.
#[test]
fn low_delay_hierarchy_retains_periodic_anchors_and_isolates_leaves() {
    let keyint = NonZeroU32::new(60).unwrap();
    let collect = |mut planner: GopPlanner, count: usize| -> Vec<GopFrame> {
        (0..count)
            .map(|_| match planner.plan(1).unwrap().as_slice() {
                [GopStep::Code(frame)] => *frame,
                other => panic!("expected one coded frame, got {other:?}"),
            })
            .collect()
    };
    let frames = collect(GopPlanner::new(keyint, 1).with_ref_slots(4), 13);
    assert!(frames.iter().all(|f| f.show_frame));
    let layers: Vec<u8> = frames.iter().map(|f| f.layer).collect();
    assert_eq!(layers, [0, 2, 1, 2, 0, 2, 1, 2, 0, 2, 1, 2, 0]);
    let l2_slots: Vec<u32> = [1, 3, 5, 7, 9, 11]
        .map(|i| frames[i].refresh_frame_flags)
        .to_vec();
    assert!(
        l2_slots
            .iter()
            .all(|&m| m == l2_slots[0] && m.is_power_of_two())
    );
    let l1_slots: Vec<u32> = [2, 6, 10].map(|i| frames[i].refresh_frame_flags).to_vec();
    assert!(
        l1_slots
            .iter()
            .all(|&m| m == l1_slots[0] && m != l2_slots[0])
    );
    let anchor4 = frames[4].refresh_frame_flags;
    assert_ne!(anchor4, l1_slots[0]);
    assert_ne!(anchor4, l2_slots[0]);
    assert!(
        frames[5..12]
            .iter()
            .all(|f| f.refresh_frame_flags & anchor4 == 0)
    );
    assert_eq!(frames[12].refresh_frame_flags, anchor4);
    let three = collect(GopPlanner::new(keyint, 1).with_ref_slots(3), 9);
    assert_eq!(
        three
            .iter()
            .map(|f| (f.layer, f.refresh_frame_flags != 0))
            .collect::<Vec<_>>(),
        [
            (0, true),
            (2, false),
            (1, true),
            (2, false),
            (0, true),
            (2, false),
            (1, true),
            (2, false),
            (0, true),
        ]
    );
    for planner in [
        GopPlanner::new(keyint, 1).with_bru(true),
        GopPlanner::new(keyint, 1).with_ref_slots(2),
        GopPlanner::new(keyint, 1).with_reference_layers(1),
        GopPlanner::new(keyint, 1).with_max_tlayer_id(1),
    ] {
        let flat = collect(planner, 6);
        assert!(flat.iter().all(|f| f.layer == 0));
    }
}

#[test]
fn sixteen_slot_dpb_retains_key_and_recent_bases_and_evicts_high_layers_first() {
    for mini_gop in [16u8, 32u8] {
        let mut planner = GopPlanner::new(NonZeroU32::new(600).unwrap(), mini_gop)
            .with_ref_slots(16)
            .with_reference_layers(4);
        let mut steps = Vec::new();
        let mut queued = 160usize;
        while let Some(len) = planner.next_len(queued, true) {
            steps.extend(planner.plan(len).unwrap());
            queued -= len;
        }
        let mut slots: [Option<(u64, u8)>; MAX_REF_SLOTS] = [None; MAX_REF_SLOTS];
        let mut refs = Vec::new();
        let mut outputs = Vec::new();
        let mut max_bases_held = 0usize;
        for step in &steps {
            match *step {
                GopStep::Code(frame) => {
                    let display = frame.display_index;
                    if frame.frame_type == FrameType::Key {
                        assert_eq!(frame.refresh_frame_flags, 0xffff);
                        slots = [None; MAX_REF_SLOTS];
                        slots[0] = Some((display, 0));
                        refs.clear();
                    } else {
                        assert_eq!(frame.refresh_frame_flags >> 16, 0);
                        assert_eq!(frame.ref_slots >> 16, 0);
                        if display >= u64::from(mini_gop) * 2 {
                            assert!(
                                slots.contains(&Some((0, 0))),
                                "mini-GOP {mini_gop}: key evicted before display {display}"
                            );
                        }
                        let closest_past = refs.iter().filter(|&&d| d < display).max();
                        let closest_future = refs.iter().filter(|&&d| d > display).min();
                        for closest in [closest_past, closest_future].into_iter().flatten() {
                            assert!(
                                slots.iter().flatten().any(|&(d, _)| d == *closest),
                                "mini-GOP {mini_gop}: frame {display} lost ref {closest}"
                            );
                        }
                        if let Some(slot) = frame.first_refresh_slot() {
                            slots[slot as usize] = Some((display, frame.layer));
                        }
                        let bases_held = slots
                            .iter()
                            .flatten()
                            .filter(|&&(d, l)| l == 0 && d > 0)
                            .count();
                        max_bases_held = max_bases_held.max(bases_held);
                    }
                    if frame.refresh_frame_flags != 0 {
                        refs.push(display);
                    }
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    assert_eq!(slots[slot as usize].map(|(d, _)| d), Some(display_index));
                }
            }
            outputs.extend(step.output());
        }
        assert_eq!(outputs, (0..160).collect::<Vec<_>>());
        assert!(
            max_bases_held >= 4,
            "mini-GOP {mini_gop}: expected >=4 L0 bases retained, got {max_bases_held}"
        );
    }
}

#[test]
fn deep_pyramid_16_slot_dpb_roundtrips_bit_exact_with_splot_decode() {
    use crate::config::{Config, RateControlMode};
    use crate::preset::Preset;
    use crate::test_support::{checked_stream, moving_frames};
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::sequence::parse_sequence_header;
    use splot_core::span::ByteOffset;
    use splot_core::types::ObuType;
    use splot_recon::BitDepth;

    for (bit_depth, keyint, count) in [
        (BitDepth::Eight, 60u32, 9usize),
        (BitDepth::Eight, 60, 33),
        (BitDepth::Eight, 17, 21),
        (BitDepth::Ten, 60, 17),
    ] {
        let mut config = Config::new(64, 48);
        config.bit_depth = bit_depth;
        config.preset = Preset::new(9).unwrap();
        config.keyint = NonZeroU32::new(keyint).unwrap();
        config.rate_control = RateControlMode::Crf { crf: 45 };
        config.preset_overrides = [
            ("num_ref_frames", "16"),
            ("mini_gop_size", "16"),
            ("lookahead_frames", "16"),
            ("reference_layers", "4"),
            ("delta_q_res", "1"),
            ("tpl_pyramid", "true"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec();
        let frames = moving_frames(&config, count);
        let stream = checked_stream(&config, &frames);
        let parsed = parse_annex_b_obus_partial(&stream);
        assert!(parsed.error.is_none());
        let seq = parsed
            .obus
            .iter()
            .find(|o| o.header.obu_type == ObuType::SequenceHeader)
            .map(|o| {
                parse_sequence_header(&mut BitReader::new(o.payload, ByteOffset::new(0))).unwrap()
            })
            .unwrap();
        assert_eq!(seq.inter.num_ref_frames, 16);
    }
}
