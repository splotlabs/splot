// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::test_support::{decode, moving_frames};
use crate::trace::{
    CommittedData, DecisionEvent, DecisionTrace, DecisionTraceStatus, FrameOutcome,
};
use crate::{
    Config, DecisionKind, DecisionTraceRequest, Encoder, FrameHash, Packet, Preset,
    RateControlMode, ThreadCount,
};

fn config() -> Config {
    let mut config = Config::new(72, 40);
    config.preset = Preset::new(6).unwrap();
    config.rate_control = RateControlMode::Crf { crf: 30 };
    config.frame_metadata.decoded_frame_hash = Some(FrameHash::PerPlane);
    config.threads = ThreadCount::from(1_usize);
    config
}

fn run(
    cfg: &Config,
    scope: Option<Scope>,
    batch: usize,
    trace: bool,
) -> (Vec<Packet>, Option<Study>, Option<DecisionTrace>) {
    let mut encoder = Encoder::new(cfg.clone()).unwrap();
    encoder.study = scope.map(Study::new);
    if trace {
        encoder.start_decision_trace(
            DecisionTraceRequest::new(0..u64::MAX, usize::MAX, usize::MAX)
                .with_kind(DecisionKind::CommittedBlocks)
                .with_kind(DecisionKind::PartitionTrials)
                .with_kind(DecisionKind::ModeTrials),
        );
    }
    let mut packets = Vec::new();
    let mut drain = |encoder: &mut Encoder| {
        while let Some(packet) = encoder.receive_packet().unwrap() {
            packets.push(packet);
        }
    };
    for (i, source) in moving_frames(cfg, 10).into_iter().enumerate() {
        encoder.send_frame(source).unwrap();
        if (i + 1) % batch == 0 {
            drain(&mut encoder);
        }
    }
    encoder.flush().unwrap();
    drain(&mut encoder);
    let trace = encoder.take_decision_trace();
    (packets, encoder.study, trace)
}

fn check_attempts(study: &mut Study, trace: &DecisionTrace, packets: &[Packet]) {
    assert_eq!(trace.status, DecisionTraceStatus::Complete);
    let mut attempts = study.attempts.iter();
    let mut reported = 0;
    let mut committed = 0;
    let mut written = 0;
    for event in &trace.events {
        match event {
            DecisionEvent::Frame(frame) => {
                let a = attempts.next().unwrap();
                assert_eq!(
                    (a.plan.frame_index, a.plan.display_index),
                    (frame.plan.frame_index, frame.plan.display_index)
                );
                assert_eq!(
                    (a.retry as u64, u32::from(a.qp)),
                    (u64::from(frame.attempt), frame.qindex)
                );
                assert_eq!(a.recoded, frame.outcome == FrameOutcome::Recoded);
                let leaves = a.work.as_ref().unwrap().partition.choices[Stage::Written as usize]
                    .iter()
                    .sum::<u64>();
                assert!(leaves > 0);
                if let FrameOutcome::Committed(c) = frame.outcome {
                    assert_eq!(a.tip, c.tip_output);
                    committed += 1;
                    if !a.tip {
                        reported += leaves;
                    }
                }
            }
            DecisionEvent::Committed(node) if matches!(node.data, CommittedData::Block(_)) => {
                written += 1;
            }
            _ => {}
        }
    }
    assert!(attempts.next().is_none());
    assert_eq!(reported, written);
    assert_eq!(
        committed,
        packets.iter().map(|p| p.stats.len()).sum::<usize>()
    );
    let mut rows = Vec::new();
    study.write(&mut rows).unwrap();
    assert_eq!(
        rows.split_inclusive(|&byte| byte == b'\n').count(),
        1 + packets.len() + study.attempts.len()
    );
}

#[test]
fn observation_preserves_packets_hashes_and_trace_on_different_schedules() {
    let mut cfg = config();
    let (expected, _, trace) = run(&cfg, None, 1, true);
    let bytes = |packets: &[Packet]| {
        packets
            .iter()
            .flat_map(|p| p.data.iter().copied())
            .collect::<Vec<_>>()
    };
    let samples = decode(&bytes(&expected));
    for (scope, threads, batch, capture) in [
        (Scope::Legacy, 1, 16, false),
        (Scope::Observe, 1, 3, false),
        (Scope::Observe, 10, 1, true),
        (Scope::Candidate, 2, 2, true),
        (Scope::Screen, 1, 1, false),
        (Scope::Motion, 2, 4, true),
        (Scope::Budget, 4, 16, false),
    ] {
        cfg.threads = ThreadCount::from(threads as usize);
        let (actual, study, events) = run(&cfg, Some(scope), batch, capture);
        assert!(expected == actual, "{scope:?} {threads}");
        assert!(samples == decode(&bytes(&actual)));
        let mut study = study.unwrap();
        assert_eq!(study.received, 10);
        if scope == Scope::Legacy {
            assert!(study.attempts.iter().all(|a| a.work.is_none()));
            continue;
        }
        if capture {
            assert_eq!(trace, events);
        }
        check_attempts(&mut study, trace.as_ref().unwrap(), &actual);
        let seen = |metric: Metric| {
            study.attempts.iter().any(|a| {
                a.work.as_ref().unwrap().partition.events[metric as usize]
                    .is_some_and(|(_, n)| n > 0)
            })
        };
        for metric in [Metric::InterShortlist, Metric::InterPriceSkipped] {
            assert_eq!(
                seen(metric),
                matches!(scope, Scope::Observe | Scope::Candidate),
                "{metric:?}"
            );
        }
        assert_eq!(
            seen(Metric::MotionSearch),
            matches!(scope, Scope::Observe | Scope::Motion)
        );
        assert_eq!(
            seen(Metric::PartitionTrial),
            matches!(scope, Scope::Observe | Scope::Budget)
        );
        assert!(seen(Metric::Merged));
        assert_eq!(seen(Metric::MergeScored), seen(Metric::PartitionTrial));
    }
}

#[test]
fn fresh_fraction_includes_all_leaf_trials_in_the_partition_trace() {
    use crate::trace::{Partition, PartitionOutcome};

    for (level, md) in [(2, 0), (2, 1), (3, 1), (0, 1)] {
        let mut cfg = config();
        cfg.preset_overrides = vec![
            ("screen_detect".into(), "0".into()),
            ("fast_partition".into(), level.to_string()),
            ("fast_md".into(), md.to_string()),
        ];
        let (_, study, trace) = run(&cfg, Some(Scope::Budget), 3, true);
        let mut study = study.unwrap();
        let trace = trace.unwrap();
        assert_eq!(trace.status, DecisionTraceStatus::Complete);
        let visits = trace
            .events
            .iter()
            .filter(|event| {
                let DecisionEvent::Partition(p) = event else {
                    return false;
                };
                p.partition == Partition::None
                    && matches!(
                        p.outcome,
                        PartitionOutcome::Selected | PartitionOutcome::Rejected
                    )
            })
            .count();
        let fresh: u64 = study
            .attempts
            .iter()
            .map(|a| {
                let report = a.work.as_ref().unwrap();
                assert_eq!(report.setup.fast_partition, level);
                report.partition.get(Metric::Blocks)
            })
            .sum();
        let fraction = fresh as f64 / visits as f64;
        let mut report = Vec::new();
        study.write(&mut report).unwrap();
        let rows = String::from_utf8(report).unwrap();
        assert!(
            rows.lines()
                .next()
                .unwrap()
                .contains(&format!(r#""fresh_fraction":{fraction}"#)),
            "level {level}, fast_md {md}"
        );
        assert_eq!(rows.contains(r#""MergeScored":"#), level == 2);
    }
}

#[test]
fn extended_partitions_charge_cached_evaluations_separately_from_fresh_trials() {
    let mut cfg = config();
    cfg.width = 160;
    cfg.height = 64;
    cfg.preset_overrides = vec![
        ("fast_partition".into(), "0".into()),
        ("pd_window".into(), "255".into()),
        ("ext_partitions".into(), "2".into()),
        ("ext_three_way_margin".into(), "255".into()),
    ];
    let (packets, study, trace) = run(&cfg, Some(Scope::Observe), 3, true);
    let mut study = study.unwrap();
    check_attempts(&mut study, &trace.unwrap(), &packets);
    assert!(study.attempts.iter().any(|a| {
        let Report {
            setup,
            partition: counts,
            ..
        } = a.work.as_deref().unwrap();
        setup.fast_md == 1 && counts.get(Metric::Reused) > 0
    }));
}

#[test]
fn chroma_only_searches_count_as_fresh_leaves_without_motion() {
    let mut cfg = config();
    cfg.preset_overrides = [
        ("fast_md", "0"),
        ("sdp", "true"),
        ("cctx", "false"),
        ("sdp_chroma_search", "1"),
    ]
    .map(|(key, value)| (key.into(), value.into()))
    .into();
    let (packets, study, trace) = run(&cfg, Some(Scope::Observe), 1, true);
    let trace = trace.unwrap();
    let mut study = study.unwrap();
    check_attempts(&mut study, &trace, &packets);
    assert!(
        trace
            .events
            .iter()
            .any(|e| matches!(e, DecisionEvent::Committed(n)
        if n.block.tree == crate::trace::BlockEvidenceTree::Chroma
            && matches!(n.data, CommittedData::Block(_))))
    );
    let counts = &study.attempts[0].work.as_deref().unwrap().partition;
    let selected = counts.choices[Stage::Selected as usize].iter().sum::<u64>();
    assert_eq!(counts.get(Metric::Blocks), selected);
    assert_eq!(counts.get(Metric::MotionEligible), 0);
}

#[test]
fn rejected_split_trials_distinguish_unsupported_choices_from_coding_errors() {
    use crate::encoder_syntax::EncoderSyntaxError;
    use crate::tile_writer::TileWriterError;

    let (_, study, _) = run(&config(), Some(Scope::Candidate), 1, false);
    let setup = study.unwrap().attempts.remove(0).work.unwrap().setup;
    let frame = Arc::new(FrameWork {
        scope: Scope::Candidate,
        report: Mutex::new(Report {
            setup,
            partition: Counts::default(),
            refinement: None,
        }),
    });
    let worker = Worker::new(Some(Arc::clone(&frame)));
    for result in [
        Ok(crate::rd::RdCost::default()),
        Err(TileWriterError::Unsupported("tool")),
        Err(EncoderSyntaxError::Unsupported("syntax").into()),
        Err(TileWriterError::LevelOutOfRange(1 << 24)),
    ] {
        worker.trial(Metric::SplitTrial, LeafChoice::DC, &result);
    }
    drop(worker);
    let counts = &mut frame.report.lock().unwrap().partition;
    counts.finish_staged().unwrap();
    assert_eq!(counts.get(Metric::SplitTrial), 4);
    assert_eq!(counts.get(Metric::Unsupported), 2);
    assert_eq!(counts.get(Metric::CodingFailure), 1);
    assert_eq!(counts.choices[Stage::Scored as usize][0], 1);
}

#[test]
fn screen_searches_require_permission_and_discarded_leaves_do_not_count_as_written() {
    let mut cfg = config();
    for (level, enabled, drl) in [(1, false, 0), (1, true, 0), (0, true, 0), (0, true, 2)] {
        cfg.preset_overrides = vec![
            ("fast_md".into(), level.to_string()),
            ("palette".into(), enabled.to_string()),
            ("intrabc".into(), enabled.to_string()),
            ("intrabc_drl".into(), drl.to_string()),
            ("warp".into(), "1".into()),
            ("global_motion".into(), "0".into()),
        ];
        let (_, study, _) = run(&cfg, Some(Scope::Observe), 3, false);
        let study = study.unwrap();
        let mut eligible = 0;
        let mut searched = 0;
        let mut copies = 0;
        let mut warps = 0;
        let mut selected = 0;
        let mut written = 0;
        for attempt in &study.attempts {
            let Report {
                setup,
                partition: counts,
                ..
            } = attempt.work.as_deref().unwrap();
            assert_eq!(setup.fast_md, level);
            if level == 0 {
                let attempts = counts.choices[Stage::Tried as usize].iter().sum::<u64>();
                let kinds = [
                    Metric::EstimateTrial,
                    Metric::DeadzoneTrial,
                    Metric::FullTrial,
                ];
                assert_eq!(attempts, kinds.map(|m| counts.get(m)).iter().sum::<u64>());
                assert!(counts.get(Metric::SkipExit) <= counts.get(Metric::SkipTrial));
            }
            let trials = counts.get(Metric::PaletteSearch);
            let ibc = counts.get(Metric::IbcSearch);
            if ibc > 0 {
                assert!(setup.bv_index && setup.ibc);
            }
            copies += ibc;
            let searches = counts.get(Metric::WarpSearch);
            let scored = counts.get(Metric::WarpScored);
            let predictions = counts.get(Metric::WarpPredictions);
            assert!(setup.warp || searches == 0);
            assert!(searches <= scored + counts.get(Metric::WarpUnsupported));
            assert!(predictions <= scored);
            assert!(counts.get(Metric::WarpReturned) <= searches.min(predictions));
            warps += predictions;
            if trials > 0 {
                assert!(setup.screen && setup.palette);
            }
            eligible += counts.get(Metric::ScreenEligible);
            searched += trials;
            selected += counts.choices[Stage::Selected as usize].iter().sum::<u64>();
            written += counts.choices[Stage::Written as usize].iter().sum::<u64>();
        }
        assert_eq!(searched > 0, enabled, "palette, level {level}");
        assert_eq!(copies > 0, enabled, "IntraBC, level {level}, DRL {drl}");
        assert!(warps > 0, "warp, level {level}");
        assert!(eligible >= searched);
        assert!(selected > written && written > 0);
    }
}

#[test]
fn disabled_warp_cannot_report_a_model_search() {
    let mut cfg = config();
    for level in [0, 1] {
        cfg.preset_overrides = vec![
            ("fast_md".into(), level.to_string()),
            ("warp".into(), "1".into()),
            ("global_motion".into(), "1".into()),
        ];
        let (_, study, _) = run(&cfg, Some(Scope::Motion), 3, false);
        let mut blocked = 0;
        for attempt in &study.unwrap().attempts {
            let report = attempt.work.as_deref().unwrap();
            assert!(!report.setup.warp);
            blocked += report.partition.get(Metric::WarpBlocked);
            assert_eq!(report.partition.get(Metric::WarpSearch), 0, "level {level}");
            assert_eq!(report.partition.get(Metric::WarpScored), 0);
            assert_eq!(report.partition.get(Metric::WarpUnsupported), 0);
            assert_eq!(report.partition.get(Metric::WarpPredictions), 0);
        }
        assert!(blocked > 0, "level {level}");
    }
}

fn low_buffer() -> Config {
    let mut cfg = config();
    cfg.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 20,
        buffer_ms: 100,
        initial_ms: 50,
    };
    cfg
}

#[test]
fn retries_charge_work_and_only_final_trees_reach_the_packets() {
    let (packets, study, trace) = run(&low_buffer(), Some(Scope::Observe), 1, true);
    let mut study = study.unwrap();
    assert!(study.attempts.iter().any(|a| a.recoded));
    assert!(study.attempts.iter().any(|a| !a.plan.show_frame));
    check_attempts(&mut study, &trace.unwrap(), &packets);
}

#[test]
fn tip_vector_searches_count_even_when_the_near_vector_wins() {
    let mut cfg = config();
    cfg.bit_depth = crate::BitDepth::Ten;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 180 };
    let mut searches = [0; 2];
    for enabled in [false, true] {
        cfg.preset_overrides = vec![
            ("fast_md".into(), "0".into()),
            ("tip_newmv".into(), enabled.to_string()),
        ];
        crate::mode_decision::TIP_NEWMV_ON_NEAR.set(0);
        let (_, study, _) = run(&cfg, Some(Scope::Motion), 1, false);
        searches[usize::from(enabled)] = study
            .unwrap()
            .attempts
            .iter()
            .map(|a| a.work.as_ref().unwrap().partition.get(Metric::MotionSearch))
            .sum::<u64>();
        assert_eq!(crate::mode_decision::TIP_NEWMV_ON_NEAR.get() > 0, enabled);
    }
    assert!(searches[1] > searches[0], "{searches:?}");
}

#[test]
fn tip_replaces_the_normal_tree() {
    let mut cfg = config();
    cfg.bit_depth = crate::BitDepth::Ten;
    cfg.rate_control = RateControlMode::ConstantQp { qp: 250 };
    cfg.preset_overrides = vec![
        ("tip_output".to_owned(), "200".to_owned()),
        ("tip_refinemv".to_owned(), "false".to_owned()),
    ];
    let (packets, study, trace) = run(&cfg, Some(Scope::Observe), 1, true);
    let mut study = study.unwrap();
    assert!(study.attempts.iter().any(|a| a.tip));
    check_attempts(&mut study, &trace.unwrap(), &packets);
}

#[test]
fn repeats_have_no_search_and_reconfiguration_advances_generation_after_drain() {
    let mut cfg = config();
    cfg.preset_overrides
        .push(("sef_repeat".to_owned(), "true".to_owned()));
    let mut encoder = Encoder::new(cfg.clone()).unwrap();
    encoder.study = Some(Study::new(Scope::Observe));
    let first_frame = |cfg: &Config| moving_frames(cfg, 1).pop().unwrap();
    for _ in 0..4 {
        encoder.send_frame(first_frame(&cfg)).unwrap();
    }
    cfg.width = 80;
    cfg.preset_overrides = ["mini_gop_size", "bitrate_mini_gop_size", "lookahead_frames"]
        .map(|field| (field.to_owned(), "1".to_owned()))
        .to_vec();
    let drained = encoder.reconfigure(cfg.clone()).unwrap();
    assert_eq!(drained.len(), 4);
    encoder.send_frame(first_frame(&cfg)).unwrap();
    encoder.flush().unwrap();
    while encoder.receive_packet().unwrap().is_some() {}
    let study = encoder.study.unwrap();
    assert_eq!(study.sources.len(), 5);
    let receipt = study.sources[0].received.unwrap();
    assert!(
        study.sources[..4]
            .iter()
            .all(|s| s.received == Some(receipt))
    );
    assert!(receipt <= study.sources[4].sent);
    assert_eq!(study.sources.iter().filter(|s| s.show.is_some()).count(), 3);
    assert_eq!(study.attempts.len(), 2);
    for (a, id) in study.attempts.iter().zip([(0, 0), (1, 4)]) {
        assert_eq!((a.generation, a.plan.display_index), id);
    }
    assert!(study.attempts[0].wave.horizon > 1);
    let wave = study.attempts[1].wave;
    assert_eq!((wave.horizon, wave.overlap, wave.tpl), (1, false, 0));
}

#[test]
fn a_truncated_public_trace_does_not_stop_the_observer() {
    let cfg = config();
    let mut encoder = Encoder::new(cfg.clone()).unwrap();
    encoder.study = Some(Study::new(Scope::Observe));
    encoder.start_decision_trace(
        DecisionTraceRequest::new(0..10, 1, usize::MAX).with_kind(DecisionKind::CommittedBlocks),
    );
    for frame in moving_frames(&cfg, 10) {
        encoder.send_frame(frame).unwrap();
    }
    encoder.flush().unwrap();
    while encoder.receive_packet().unwrap().is_some() {}
    assert!(matches!(
        encoder.take_decision_trace().unwrap().status,
        DecisionTraceStatus::Partial(_)
    ));
    let study = encoder.study.unwrap();
    assert_eq!(study.attempts.len(), 10);
    assert!(study.attempts.iter().all(|a| a.work.is_some()));
}

#[test]
fn a_full_report_does_not_interrupt_drain_or_the_next_sequence() {
    let cfg = low_buffer();
    let (expected, _, _) = run(&cfg, None, usize::MAX, false);
    for (limit, cause) in [(9, "input limit"), (10, "coding attempt limit")] {
        let mut encoder = Encoder::new(cfg.clone()).unwrap();
        let mut study = Study::new(Scope::Observe);
        study.limit = limit;
        encoder.study = Some(study);
        for frame in moving_frames(&cfg, 10) {
            encoder.send_frame(frame).unwrap();
        }
        assert_eq!(encoder.reconfigure(cfg.clone()).unwrap(), expected);
        encoder
            .send_frame(moving_frames(&cfg, 1).pop().unwrap())
            .unwrap();
        encoder.flush().unwrap();
        assert!(encoder.receive_packet().unwrap().is_some());
        assert!(encoder.receive_packet().unwrap().is_none());
        let mut study = encoder.study.unwrap();
        assert!(study.sources.len() <= limit && study.attempts.len() <= limit);
        let mut output = Vec::new();
        let error = study.write(&mut output).unwrap_err();
        assert!(error.to_string().contains(cause), "{error}");
        assert!(output.is_empty());
    }
}

#[test]
fn reject_incomplete_or_duplicate_receipts_without_overwriting_the_first_time() {
    let (packets, study, _) = run(&config(), Some(Scope::Legacy), 1, false);
    let mut study = study.unwrap();
    let original = study.sources[0].received;
    study.packets(&packets[..1]);
    assert_eq!(study.sources[0].received, original);
    assert!(study.write(&mut Vec::new()).is_err());
    let mut missing = Study::new(Scope::Observe);
    missing.submit(0);
    assert!(missing.write(&mut Vec::new()).is_err());
    missing.packets(&packets[1..2]);
    assert!(
        missing
            .write(&mut Vec::new())
            .unwrap_err()
            .to_string()
            .contains("source frame")
    );
}

#[test]
fn report_rejects_bad_counts_in_the_last_attempt_before_writing() {
    let (_, study, _) = run(&config(), Some(Scope::Observe), 1, false);
    let mut study = study.unwrap();
    let Report {
        setup,
        partition: counts,
        ..
    } = study
        .attempts
        .last_mut()
        .unwrap()
        .work
        .as_deref_mut()
        .unwrap();
    assert_eq!(setup.fast_md, 1);
    counts.add(Metric::Blocks, 1);
    let mut output = Vec::new();
    let error = study.write(&mut output).unwrap_err();
    assert!(error.to_string().contains("staged search counts"));
    assert!(output.is_empty());
}

#[test]
fn report_names_the_planned_slot_even_with_default_cdfs() {
    let mut cfg = config();
    cfg.preset_overrides = ["cdf_carry", "primary_default_cdfs"]
        .map(|field| (field.to_owned(), "true".to_owned()))
        .into();
    let (packets, study, _) = run(&cfg, Some(Scope::Observe), 1, false);
    assert_eq!(packets, run(&cfg, None, 1, false).0);
    let mut output = Vec::new();
    study.unwrap().write(&mut output).unwrap();
    let rows = String::from_utf8(output).unwrap();
    assert!(rows.contains(r#""primary_slot":0"#));
    assert!(!rows.contains(r#""primary":"#));
}

#[test]
fn refinement_keeps_partition_trials_separate_and_counts_final_syntax_once() {
    for (scope, threads, gate) in [
        (Scope::Observe, 1_usize, "0"),
        (Scope::Candidate, 4, "0"),
        (Scope::Observe, 1, "255"),
    ] {
        let mut cfg = config();
        let overrides = [("leaf_refine", "true"), ("intra_gate", gate)];
        cfg.preset_overrides = overrides.map(|(k, v)| (k.into(), v.into())).to_vec();
        let (expected, _, trace) = run(&cfg, None, 1, true);
        cfg.threads = ThreadCount::from(threads);
        let (packets, study, observed) = run(&cfg, Some(scope), 3, true);
        assert_eq!(expected, packets);
        assert_eq!(trace, observed);
        let mut study = study.unwrap();
        check_attempts(&mut study, trace.as_ref().unwrap(), &packets);
        let mut recoded = 0;
        for a in &study.attempts {
            let report = a.work.as_deref().unwrap();
            assert!(report.setup.leaf_refine);
            let extra = report.refinement.as_deref().unwrap();
            let written = report.partition.choices[Stage::Written as usize]
                .iter()
                .sum::<u64>();
            assert_eq!(extra.get(Metric::Refined), written);
            assert!(extra.get(Metric::Changed) <= written);
            let searched = extra.choices[Stage::Selected as usize].iter().sum::<u64>();
            let key = report.setup.role == crate::preset::FrameKind::Key;
            let full = key || gate == "255";
            assert_eq!(searched, if full { written } else { 0 });
            let outcomes = [
                Metric::RankUnsupported,
                Metric::RankPruned,
                Metric::RankEqual,
                Metric::RecodeTrial,
            ];
            assert_eq!(
                extra.get(Metric::RankInput),
                outcomes.map(|m| extra.get(m)).iter().sum::<u64>()
            );
            let trials = [
                Metric::EstimateTrial,
                Metric::DeadzoneTrial,
                Metric::FullTrial,
                Metric::RecodeTrial,
            ];
            assert_eq!(
                extra.choices[Stage::Tried as usize].iter().sum::<u64>(),
                trials.map(|m| extra.get(m)).iter().sum::<u64>()
            );
            recoded += extra.get(Metric::RecodeTrial);
        }
        assert!(recoded > 0);
    }
}

/// The refinement tries no transform partition of an inter leaf without a
/// coded residual, so it codes such a leaf again at most once.
#[test]
fn refinement_stops_at_leaves_without_a_residual() {
    let mut cfg = config();
    cfg.rate_control = RateControlMode::ConstantQp { qp: 255 };
    cfg.preset_overrides = vec![("leaf_refine".into(), "true".into())];
    let (_, study, _) = run(&cfg, Some(Scope::Observe), 1, false);
    let study = study.unwrap();
    let extras = study.attempts[1..].iter().map(|a| {
        let extra = a.work.as_deref().unwrap().refinement.as_deref().unwrap();
        (extra.get(Metric::RecodeTrial), extra.get(Metric::Refined))
    });
    for (recoded, refined) in extras {
        assert!(recoded <= refined);
    }
}
