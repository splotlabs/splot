// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Switch and RAS frames (§ 5.18.2, § 7.4.5) through the encoder.

use super::carry::{encoder_packets, obu_types, stream_bytes};
use super::*;
use crate::Packet;
use crate::gop::{GopPlanner, GopStep, SwitchKind};
use splot_core::headers::frame::{FrameHeaderCore, RESTRICTED_ORDER_HINT, TipFrameMode};
use splot_core::types::ObuType;

/// `(chroma, bit depth, switch_type)` of the switch streams.
const SWITCH_CASES: [(PixelFormat, BitDepth, u8); 6] = [
    (PixelFormat::Yuv420, BitDepth::Eight, 0),
    (PixelFormat::Yuv444, BitDepth::Ten, 0),
    (PixelFormat::Yuv420, BitDepth::Eight, 1),
    (PixelFormat::Yuv444, BitDepth::Ten, 1),
    (PixelFormat::Yuv420, BitDepth::Eight, 2),
    (PixelFormat::Yuv444, BitDepth::Ten, 2),
];

/// The preset overrides of `switch_type` on every second mini-GOP; a RAS
/// frame needs long-term ids.
fn switch_overrides(switch_type: u8) -> Vec<(String, String)> {
    let mut overrides = vec![
        ("switch_frames".to_owned(), "2".to_owned()),
        ("switch_type".to_owned(), switch_type.to_string()),
    ];
    if switch_type == 1 {
        overrides.push(("long_term_id_bits".to_owned(), "3".to_owned()));
    }
    overrides
}

/// 26 panning frames at preset 6 (mini-GOPs of 8) with a key frame every 24
/// frames and the switch frames of [`switch_overrides`], plus `extra`
/// overrides, in `mode` on `threads`: the config, the packets and the
/// encoder recon in display order. The anchors 16 and 22 (hidden) and 25
/// (shown) are the switch frames.
fn switch_stream(
    (chroma, bit_depth, switch_type): (PixelFormat, BitDepth, u8),
    mode: RateControlMode,
    threads: usize,
    extra: &[(&str, &str)],
) -> (Config, Vec<Packet>, Vec<u8>) {
    let mut config = config(24, 16, bit_depth, 6, 150);
    config.chroma = chroma;
    config.rate_control = mode;
    config.keyint = core::num::NonZeroU32::new(24).unwrap();
    config.preset_overrides = switch_overrides(switch_type);
    for &(name, value) in extra {
        config
            .preset_overrides
            .push((name.to_owned(), value.to_owned()));
    }
    config.threads = splot_parallel::ThreadCount::from(threads);
    let (packets, expected) = encoder_packets(&config, 26, panning_frame);
    (config, packets, expected)
}

/// The OBU type of the switch frames of `switch_type`.
const fn switch_obu(switch_type: u8) -> ObuType {
    if switch_type == 1 {
        ObuType::RasFrame
    } else {
        ObuType::Switch
    }
}

/// With `switch_frames = 2` the layer-0 frames 16, 22 and 25 are `OBU_SWITCH`
/// or `OBU_RAS_FRAME` frames. The 4:2:0 8-bit and 4:4:4 10-bit streams decode to
/// the encoder recon with the same bytes on 1, 2 and 8 threads.
#[test]
fn switch_streams_decode_alike_on_any_thread_count() {
    each_case(SWITCH_CASES, |case| {
        let qp = RateControlMode::ConstantQp { qp: 150 };
        let (_, packets, expected) = switch_stream(case, qp, 1, &[]);
        let types = obu_types(&packets);
        let count = |kind| types.iter().filter(|&&obu| obu == kind).count();
        assert_eq!(count(switch_obu(case.2)), 3, "{case:?}");
        for unit in types.split(|&obu| obu == ObuType::TemporalDelimiter) {
            if unit.contains(&ObuType::RasFrame) {
                assert_eq!(unit.first(), Some(&ObuType::SequenceHeader), "{case:?}");
            }
        }
        let units = stream_bytes(&packets);
        assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
        for threads in [2, 8] {
            let other = stream_bytes(&switch_stream(case, qp, threads, &[]).1);
            assert!(other == units, "{case:?}: {threads} threads");
        }
    });
}

/// CRF, VBR and CBR streams with switch and RAS frames decode to the
/// encoder recon.
#[test]
fn rate_controlled_switch_streams_decode_to_the_encoder_recon() {
    let modes = [
        RateControlMode::Crf { crf: 32 },
        RateControlMode::Vbr { bitrate_kbps: 200 },
        RateControlMode::Cbr {
            bitrate_kbps: 200,
            buffer_ms: 1000,
            initial_ms: 500,
        },
    ];
    let cases = modes
        .into_iter()
        .flat_map(|mode| [0, 1, 2].map(|switch_type| (mode, switch_type)));
    each_case(cases, |(mode, switch_type)| {
        let case = (PixelFormat::Yuv420, BitDepth::Eight, switch_type);
        let (_, packets, expected) = switch_stream(case, mode, 1, &[]);
        let name = format!("{mode:?} {switch_type}");
        assert_same_samples(&decode(&stream_bytes(&packets)), &expected, &name);
    });
}

/// `OBU_SWITCH` frames, restricted or not, combine with open-loop key
/// frames: the mini-GOP of the open-loop key frame 24 codes no switch frame,
/// and the stream decodes to the encoder recon.
#[test]
fn switch_frames_combine_with_open_loop_keys() {
    for switch_type in [0, 2] {
        let case = (PixelFormat::Yuv420, BitDepth::Eight, switch_type);
        let qp = RateControlMode::ConstantQp { qp: 150 };
        let (_, packets, expected) = switch_stream(case, qp, 1, &[("open_loop_key", "1")]);
        let types = obu_types(&packets);
        let count = |kind| types.iter().filter(|&&obu| obu == kind).count();
        assert_eq!(
            (count(ObuType::OpenLoopKey), count(ObuType::Switch)),
            (1, 2)
        );
        assert_same_samples(&decode(&stream_bytes(&packets)), &expected, "olk");
    }
}

/// `switch_type` needs `switch_frames > 0`; a RAS frame needs
/// `long_term_id_bits > 0`, so it cannot combine with open-loop key frames,
/// and a keyint of at most 65536 (§ 7.4.5). A restricted switch frame needs
/// neither.
#[test]
fn switch_types_refuse_what_they_cannot_code() {
    let validates = |overrides: &[(&str, &str)], keyint: u32| {
        let mut config = config(72, 40, BitDepth::Eight, 6, 150);
        config.keyint = core::num::NonZeroU32::new(keyint).unwrap();
        config.preset_overrides.extend(
            overrides
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned())),
        );
        config.validate().is_ok()
    };
    let ras = [
        ("switch_frames", "2"),
        ("switch_type", "1"),
        ("long_term_id_bits", "3"),
    ];
    for (slots, valid) in [("4", false), ("5", true)] {
        let mut overrides = ras.to_vec();
        overrides.extend([
            ("mini_gop_size", "12"),
            ("bitrate_mini_gop_size", "12"),
            ("lookahead_frames", "13"),
            ("implicit_output", "true"),
            ("num_ref_frames", slots),
        ]);
        assert_eq!(validates(&overrides, 36), valid);
    }
    assert!(validates(&ras, 256));
    assert!(validates(&ras, 300));
    assert!(validates(&ras, 65536));
    assert!(!validates(&ras, 65537));
    assert!(!validates(&ras[..2], 30));
    assert!(!validates(&[("switch_type", "1"), ras[2]], 30));
    assert!(!validates(&[ras[0], ("switch_type", "3"), ras[2]], 30));
    assert!(validates(&[ras[0], ("switch_type", "2")], 300));
    assert!(validates(
        &[ras[0], ("switch_type", "2"), ("open_loop_key", "1")],
        30
    ));
    assert!(!validates(&[("switch_type", "2")], 30));
    assert!(!validates(
        &[ras[0], ras[1], ras[2], ("open_loop_key", "1")],
        30
    ));
    assert!(validates(&[ras[0], ("open_loop_key", "1")], 30));
}

/// One coded frame of [`planned_switch_stream`]: its plan, its header, and
/// the `RefValid` and `RefOrderHint` of the decoder's § 7.23 buffer after it.
type PlannedFrame = (crate::gop::GopFrame, FrameHeaderCore, Vec<bool>, Vec<u32>);

/// `count` frames built by `frame` through the planner and the frame coder of
/// `config`: the temporal units, the encoder recon in display order and every
/// coded frame.
fn planned_stream(
    config: &Config,
    count: usize,
    frame: impl Fn(&Config, u32) -> SourceFrame,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<PlannedFrame>) {
    let preset = config
        .override_preset(crate::test_support::tool_row(config.preset.get()))
        .unwrap();
    let qp = match config.rate_control {
        RateControlMode::ConstantQp { qp } => qp,
        _ => 150,
    };
    let mut coder = IntraFrameCoder::with_preset(config, &preset).unwrap();
    let switch_kind = SwitchKind::from_preset(preset.switch_type).unwrap();
    let mut planner = GopPlanner::new(config.keyint, preset.mini_gop_size)
        .with_switch_frames(preset.switch_frames, switch_kind);
    let (mut units, mut recons, mut frames) = (Vec::new(), BTreeMap::new(), Vec::new());
    let mut queued = count;
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            match step {
                GopStep::Code(plan) => {
                    coder.start_wave(&plan).unwrap();
                    let source = frame(config, plan.display_index as u32);
                    let mut coded = coder
                        .code_frame(&coder.state, &source, &plan, qp, &[])
                        .unwrap();
                    let core = coded.reference.as_ref().unwrap().0.clone();
                    coder.commit(&mut coded).unwrap();
                    let view = coder.state.references.header_view();
                    let valid: Vec<bool> = (0..view.active_len())
                        .map(|i| view.valid_facts(i).is_some())
                        .collect();
                    let hints: Vec<u32> = (0..view.active_len())
                        .map(|i| view.slot_facts_or_default(i).map_or(0, |f| f.order_hint))
                        .collect();
                    frames.push((plan, core, valid, hints));
                    recons.insert(plan.display_index, recon_bytes(&coded, config.bit_depth));
                    units.push(coded.temporal_unit);
                }
                GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    let unit = coder.show_existing_frame(
                        slot,
                        None,
                        crate::gop::ShowExistingFlags::REGULAR,
                        display_index,
                    );
                    units.push(unit.unwrap());
                }
            }
        }
    }
    (units, recons.into_values().flatten().collect(), frames)
}

/// 26 panning frames of `switch_type` through the planner and the frame
/// coder at preset 6 with a key frame every 24 frames: the units, the recon
/// in display order and every coded frame.
fn planned_switch_stream(
    switch_type: u8,
    extra: &[(&str, &str)],
) -> (Vec<u8>, Vec<u8>, Vec<PlannedFrame>) {
    let mut config = config(72, 40, BitDepth::Eight, 6, 120);
    config.keyint = core::num::NonZeroU32::new(24).unwrap();
    config.preset_overrides = switch_overrides(switch_type);
    for &(name, value) in extra {
        config
            .preset_overrides
            .push((name.to_owned(), value.to_owned()));
    }
    let (units, expected, frames) = planned_stream(&config, 26, panning_frame);
    (units.concat(), expected, frames)
}

/// A procedural natural-like frame with zooming motion, local contrast,
/// lighting drift and fine grain so inter frames exercise optical flow,
/// vector refinement, BAWP, temporal MV projection and loop filters.
fn natural_frame(config: &Config, index: u32) -> SourceFrame {
    let max = i64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let frame_idx = i64::from(index);
    let scale = 64 + frame_idx;
    let gain = 56 + (frame_idx % 5) * 4;
    let offset = (frame_idx % 4) * (max / 48);
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (width, height) = (size.width() as i64, size.height() as i64);
        let (cx, cy) = (width / 2, height / 2);
        let (sx, sy) = match plane {
            0 => (0, 0),
            _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
        };
        let (dx, dy) = ((3 * frame_idx) >> sx, (2 * frame_idx) >> sy);
        let mut samples = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let src_x = (x - cx) * scale / 64 + cx + dx;
                let src_y = (y - cy) * scale / 64 + cy + dy;
                let base = i64::from(texture(src_x, src_y, plane, max as u32));
                let band = ((src_x * 3 - src_y * 2 + plane as i64 * 19).rem_euclid(47)) * max / 140;
                let grain = ((src_x.wrapping_mul(0x27D4_EB2D)
                    ^ src_y.wrapping_mul(0x1656_67B1)
                    ^ frame_idx.wrapping_mul(0x9E37_79B9)) as u32
                    >> 20) as i64
                    % (max / 18 + 1);
                let val = ((base * gain / 64 + band / 2 + offset + grain).clamp(0, max)) as u16;
                samples.push(val);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// A switch frame after a frame with optical flow, DMVR and BAWP codes none
/// of them (§ 5.20, `opfl_allowed_for_refs`, `is_refinemv_allowed_reference`,
/// `use_bawp`), and the stream decodes to the encoder recon.
#[test]
fn switch_frames_after_refined_frames_decode_to_the_encoder_recon() {
    let tools = [("refinemv", "true"), ("bawp_search", "2")];
    for switch_type in [0, 1, 2] {
        let (units, expected, frames) = planned_switch_stream(switch_type, &tools);
        assert_same_samples(&decode(&units), &expected, "refined");
        let at = frames
            .iter()
            .position(|(plan, ..)| plan.switch.is_some())
            .unwrap();
        assert_eq!(
            frames[at].1.frame_type,
            Some(splot_core::headers::frame::FrameType::Switch)
        );
        let before = &frames[at - 1].1;
        let inter = before.inter.as_ref().unwrap();
        assert!(inter.opfl_refine_type.is_some_and(|refine| refine > 0));
        assert!(before.inter_tail.as_ref().unwrap().allow_bawp);
    }
}

/// Switch frames in a sequence with `df_sub_pu` and `ccso_reuse` omit
/// `allow_df_sub_pu` (§ 5.18.5.2) and CCSO reuse flags (§ 5.18.7.12) while
/// inter frames still use them, and the stream decodes to the encoder recon.
#[test]
fn switch_frames_omit_df_sub_pu_and_ccso_reuse() {
    let tools = [("df_sub_pu", "true"), ("ccso_reuse", "2")];
    for switch_type in [0, 1, 2] {
        crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(true));
        let (units, expected, frames) = planned_switch_stream(switch_type, &tools);
        crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(false));
        assert_same_samples(&decode(&units), &expected, "switch df_sub_pu + ccso_reuse");
        let switches: Vec<_> = frames
            .iter()
            .filter(|(plan, ..)| plan.switch.is_some())
            .collect();
        assert!(!switches.is_empty(), "switch_type={switch_type}");
        for (_, core, ..) in switches {
            assert_eq!(
                core.frame_type,
                Some(splot_core::headers::frame::FrameType::Switch)
            );
            assert!(
                !core
                    .deblocking_filter_params
                    .as_ref()
                    .unwrap()
                    .allow_df_sub_pu
            );
            if let Some(ccso) = core.ccso_params.as_ref() {
                assert!(
                    ccso.planes
                        .iter()
                        .all(|plane| !plane.reuse_ccso && !plane.sb_reuse_ccso)
                );
            }
        }
        assert!(frames.iter().any(|(plan, core, ..)| {
            plan.switch.is_none()
                && core.ccso_params.as_ref().is_some_and(|ccso| {
                    ccso.planes
                        .iter()
                        .any(|plane| plane.reuse_ccso || plane.sb_reuse_ccso)
                })
        }));
    }
}

/// After a RAS frame the decoder's buffer holds only the RAS frame and the
/// key frame (§ 7.23), the RAS frame lists the key frame's long-term id, and
/// the frames up to the next key frame reference only the key frame, the RAS
/// frame and the frames coded after it.
#[test]
fn frames_after_a_ras_frame_reference_only_it_and_the_key_frame() {
    let (units, expected, frames) = planned_switch_stream(1, &[]);
    assert_same_samples(&decode(&units), &expected, "ras");
    let ras: Vec<usize> = (0..frames.len())
        .filter(|&at| frames[at].0.switch == Some(SwitchKind::Ras))
        .collect();
    assert_eq!(ras.len(), 3);
    for &at in &ras {
        let (plan, core, valid, _) = &frames[at];
        assert_eq!(core.obu_type, ObuType::RasFrame);
        let key = frames[..at]
            .iter()
            .rfind(|(plan, ..)| plan.frame_type == FrameType::Key)
            .unwrap();
        let id = key.1.long_term_id.and_then(|id| u32::try_from(id).ok());
        assert!(
            id.is_some(),
            "key frame {} has no long-term id",
            key.0.display_index
        );
        assert_eq!(core.ref_long_term_ids, id.into_iter().collect::<Vec<_>>());
        let held: Vec<usize> = (0..valid.len()).filter(|&slot| valid[slot]).collect();
        assert_eq!(held, [0, 1], "after {}", plan.display_index);
        let mut holder = [None; 16];
        for (index, (frame, core, ..)) in frames.iter().enumerate() {
            if index > at && frame.frame_type == FrameType::Key {
                break;
            }
            if index > at {
                let inter = core.inter.as_ref().unwrap();
                let count = inter.num_total_refs.unwrap() as usize;
                for &slot in &inter.ref_frame_idx[..count] {
                    let source: usize = holder[slot as usize].unwrap();
                    assert!(
                        source >= at || frames[source].0.frame_type == FrameType::Key,
                        "{} references frame {source}",
                        frame.display_index
                    );
                }
            }
            for (slot, held) in holder.iter_mut().enumerate() {
                if frame.refresh_frame_flags >> slot & 1 == 1 {
                    *held = Some(index);
                }
            }
        }
    }
}

/// The frames between the key frame's mini-GOP and a switch frame that
/// follows them in display order reference it as a future frame and code
/// TIP (§ 7.12.2): the switch frame is an inter frame for
/// `ref_is_intra_frame`. The stream decodes to the encoder recon.
#[test]
fn frames_before_a_switch_frame_code_tip() {
    let (units, expected, frames) = planned_switch_stream(0, &[]);
    assert_same_samples(&decode(&units), &expected, "switch");
    let switch = frames
        .iter()
        .find(|(plan, ..)| plan.switch.is_some())
        .map(|(plan, ..)| *plan)
        .unwrap();
    let slot = switch.refresh_frame_flags.trailing_zeros();
    let tip = frames.iter().filter(|(plan, core, ..)| {
        plan.frame_index > switch.frame_index
            && plan.display_index < switch.display_index
            && core.inter.as_ref().is_some_and(|inter| {
                inter.tip_frame_mode == Some(TipFrameMode::AsRef)
                    && inter.ref_frame_idx.contains(&slot)
            })
    });
    assert!(
        tip.count() > 0,
        "no TIP frame before {}",
        switch.display_index
    );
}

/// Insert a hidden copy of the key frame after the RAS headers (§ 7.3.9.1).
/// With monotonic output and no film grain, clearing `immediate_output_frame`
/// changes no other syntax element.
fn with_hidden_key(units: &[u8], ras: &[u8]) -> Vec<u8> {
    let mut hidden = units.to_vec();
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(units);
    let [_, seq, key, ..] = &parsed.obus[..] else {
        panic!("missing key frame")
    };
    assert_eq!(seq.header.obu_type, ObuType::SequenceHeader);
    assert_eq!(key.header.obu_type, ObuType::ClosedLoopKey);
    let end = seq.offset.get() as usize + seq.size as usize;
    let start = key.payload_offset().get() as usize;
    let mut reader =
        splot_core::bitio::BitReader::new(key.payload, splot_core::span::ByteOffset::new(0));
    assert_eq!(reader.read_bit().unwrap(), 1, "is_first_tile_group");
    if reader.read_uvlc().unwrap() == 0 {
        reader.read_uvlc().unwrap(); // seq_header_id_in_frame_header
    }
    reader.read_bits(3).unwrap(); // long_term_id_plus_1
    let bit = reader.consumed_bits() as usize;
    let mask = 0x80 >> (bit % 8);
    assert_ne!(hidden[start + bit / 8] & mask, 0, "immediate_output_frame");
    hidden[start + bit / 8] &= !mask;
    hidden.extend_from_slice(ras.strip_prefix(&units[..end]).unwrap());
    hidden
}

/// A restricted switch frame codes `restricted_prediction_switch = 1` and
/// resets the quantizer matrix levels (`reset_qm()`, here with
/// `quant_matrices` on). In the decoder's § 7.23 buffer after it the slot it
/// refreshes holds its `OrderHint`, which restarts at the frame before its
/// mini-GOP, and every other valid slot holds `RESTRICTED_OH`. Later frames
/// read restricted slots, never as the primary reference, and the stream
/// decodes to the encoder recon.
#[test]
fn restricted_switch_frames_restrict_every_older_slot() {
    let (units, expected, frames) = planned_switch_stream(2, &[("quant_matrices", "2")]);
    assert_same_samples(&decode(&units), &expected, "restricted");
    let restricted = |hints: &[u32], slot: u32| hints[slot as usize] == RESTRICTED_ORDER_HINT;
    let mut switches = 0;
    for (at, (plan, core, valid, hints)) in frames.iter().enumerate().skip(1) {
        let Some(inter) = core.inter.as_ref() else {
            continue;
        };
        let before = &frames[at - 1];
        if let Some(primary) = inter.primary_ref_frame.filter(|&primary| primary < 7) {
            let slot = inter.ref_frame_idx[usize::from(primary)];
            assert!(!restricted(&before.3, slot), "{}", plan.display_index);
        }
        if plan.switch.is_none() {
            continue;
        }
        switches += 1;
        assert_eq!(plan.switch, Some(SwitchKind::Restricted));
        assert_eq!(core.obu_type, ObuType::Switch);
        assert_eq!(core.restricted_prediction_switch, Some(true));
        assert!(core.reached_qm_reset);
        assert!(core.setup_qm_params.is_some_and(|qm| qm.using_qmatrix));
        assert_eq!(core.display_order_hint(), Some(plan.order_hint));
        let anchor = frames[..at].iter().map(|frame| frame.0.display_index).max();
        assert_eq!(
            Some(plan.display_index - u64::from(plan.order_hint)),
            anchor
        );
        for slot in (0..8).filter(|&slot| valid[slot as usize]) {
            let refreshed = plan.refresh_frame_flags >> slot & 1 == 1;
            let hint = if refreshed {
                plan.order_hint
            } else {
                RESTRICTED_ORDER_HINT
            };
            assert_eq!(
                hints[slot as usize], hint,
                "{} slot {slot}",
                plan.display_index
            );
        }
    }
    assert_eq!(switches, 3);
    let reads = frames.iter().any(|(plan, core, ..)| {
        core.inter.as_ref().is_some_and(|inter| {
            let count = inter.num_total_refs.unwrap_or(0) as usize;
            plan.switch.is_none() && inter.order_hints[..count].contains(&RESTRICTED_ORDER_HINT)
        })
    });
    assert!(reads, "no frame reads a restricted slot");
}

/// AVM decodes the switch streams like splot. A decode that starts at the
/// temporal unit of the first RAS frame, after a hidden copy of the key frame
/// (§ 7.3.9.1, § 7.4.5), outputs the frames of the RAS frame's mini-GOP and
/// all later frames, equal to the sequential decode.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_switch_streams_from_the_start_and_from_the_ras_frame() {
    let avmdec = required_avm_decoder();
    for case in SWITCH_CASES {
        let qp = RateControlMode::ConstantQp { qp: 150 };
        let (config, packets, expected) = switch_stream(case, qp, 1, &[]);
        let size = (config.width, config.height);
        let units: Vec<Vec<u8>> = packets.iter().map(|packet| packet.data.clone()).collect();
        let name = format!("switch{}{}", case.1 as u8, case.2);
        let avm = avm_decode(&avmdec, &units, size, config.bit_depth, &name);
        assert!(avm == expected, "{case:?}: AVM output differs");
        if case.2 != 1 {
            continue;
        }
        let start = packets
            .iter()
            .position(|packet| {
                obu_types(core::slice::from_ref(packet)).contains(&ObuType::RasFrame)
            })
            .unwrap();
        let mut access = vec![with_hidden_key(&units[0], &units[start])];
        access.extend_from_slice(&units[start + 1..]);
        let frame_bytes = expected.len() / 26;
        let avm = avm_decode(&avmdec, &access, size, config.bit_depth, &name);
        assert!(
            avm == expected[9 * frame_bytes..],
            "{case:?}: random access differs"
        );
        let splot = decode(&access.concat());
        assert!(
            splot == expected[9 * frame_bytes..],
            "{case:?}: splot random access differs"
        );
    }
}

/// AVM and splot decode restricted switch streams of natural-like 72x72
/// content identically to the encoder reconstruction, in 4:2:0 8-bit and
/// 4:4:4 10-bit with both 1 and 2 restricted switches per stream and with
/// optical flow, vector refinement, BAWP and temporal MV projection enabled.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_restricted_switch_streams_of_natural_content() {
    let avmdec = required_avm_decoder();
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, 2u8, 1usize),
        (PixelFormat::Yuv420, BitDepth::Eight, 1u8, 2usize),
        (PixelFormat::Yuv444, BitDepth::Ten, 2u8, 1usize),
        (PixelFormat::Yuv444, BitDepth::Ten, 1u8, 2usize),
    ];
    for (chroma, bit_depth, switch_frames, expected_switches) in cases {
        let mut cfg = config(72, 72, bit_depth, 6, 128);
        cfg.chroma = chroma;
        cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
        cfg.preset_overrides = [
            ("switch_frames", switch_frames.to_string()),
            ("switch_type", "2".to_owned()),
            ("opfl", "true".to_owned()),
            ("refinemv", "true".to_owned()),
            ("bawp", "true".to_owned()),
            ("bawp_search", "2".to_owned()),
            ("mv_prediction", "true".to_owned()),
            ("mv_traj", "true".to_owned()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let (units, expected, frames) = planned_stream(&cfg, 17, natural_frame);
        let switch_positions: Vec<usize> = frames
            .iter()
            .enumerate()
            .filter_map(|(at, (plan, ..))| {
                (plan.switch == Some(SwitchKind::Restricted)).then_some(at)
            })
            .collect();
        assert_eq!(
            switch_positions.len(),
            expected_switches,
            "{chroma:?} {bit_depth:?} sf={switch_frames}"
        );
        let first_switch = switch_positions[0];
        let post_switch_exercises = frames[first_switch + 1..].iter().any(|(plan, core, ..)| {
            plan.switch.is_none()
                && core.inter.as_ref().is_some_and(|inter| {
                    let count = inter.num_total_refs.unwrap_or(0) as usize;
                    inter.opfl_refine_type.is_some_and(|refine| refine > 0)
                        && inter.order_hints[..count].contains(&RESTRICTED_ORDER_HINT)
                })
                && core
                    .inter_tail
                    .as_ref()
                    .is_some_and(|tail| !tail.allow_bawp)
        });
        assert!(
            post_switch_exercises,
            "{chroma:?} {bit_depth:?} sf={switch_frames}: no post-switch frame exercised OPFL + restricted slot with allow_bawp = 0"
        );
        assert!(
            frames[first_switch + 1..]
                .iter()
                .filter(|(plan, ..)| !plan.is_intra() && plan.switch.is_none())
                .all(|(_, core, ..)| {
                    core.inter_tail
                        .as_ref()
                        .is_some_and(|tail| !tail.allow_bawp)
                }),
            "{chroma:?} {bit_depth:?} sf={switch_frames}: post-switch inter frame kept allow_bawp = 1"
        );
        let name = format!(
            "restricted-natural-{}-{}-sf{switch_frames}",
            bit_depth.bits(),
            if chroma == PixelFormat::Yuv420 {
                "420"
            } else {
                "444"
            }
        );
        assert_same_samples(&decode(&units.concat()), &expected, &name);
        let avm = avm_decode(&avmdec, &units, (cfg.width, cfg.height), bit_depth, &name);
        assert!(avm == expected, "{name}: AVM output differs");
    }
}

/// VCWG-G144: dependent inter frames after a restricted `OBU_SWITCH` code
/// `allow_bawp = 0` (and `allow_intrabc = 0` when `enable_refmvbank = 1`)
/// whenever optical flow or MV refinement is enabled, re-enable after a new
/// closed-loop key frame, and keep `allow_bawp = 1` when both refinement tools
/// are off.
#[test]
fn restricted_switch_enforces_vcwg_g144_bawp_and_intrabc() {
    let run = |extra: &[(&str, &str)]| {
        let mut cfg = config(24, 16, BitDepth::Eight, 6, 150);
        cfg.keyint = core::num::NonZeroU32::new(12).unwrap();
        cfg.preset_overrides = [
            ("mini_gop_size", "4"),
            ("switch_frames", "2"),
            ("switch_type", "2"),
            ("bawp", "true"),
            ("mv_prediction", "true"),
            ("intrabc_local", "true"),
            ("intrabc_inter", "true"),
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        planned_stream(&cfg, 17, panning_frame)
    };
    let (units, expected, frames) = run(&[("opfl", "true"), ("refinemv", "true")]);
    assert_same_samples(&decode(&units.concat()), &expected, "vcwg-g144");
    let sw = frames
        .iter()
        .position(|(p, ..)| p.switch == Some(SwitchKind::Restricted))
        .unwrap();
    let next_clk = frames[sw + 1..]
        .iter()
        .position(|(p, ..)| p.frame_type == FrameType::Key && !p.open_loop)
        .map(|i| sw + 1 + i)
        .unwrap();
    let post_switch: Vec<_> = frames[sw + 1..next_clk]
        .iter()
        .filter(|(p, ..)| !p.is_intra() && p.switch.is_none())
        .collect();
    assert!(!post_switch.is_empty());
    assert!(post_switch.iter().all(|(_, c, ..)| {
        c.inter_tail.as_ref().is_some_and(|t| !t.allow_bawp)
            && c.inter
                .as_ref()
                .is_some_and(|i| i.allow_intrabc != Some(true))
    }));
    let after_clk: Vec<_> = frames[next_clk + 1..]
        .iter()
        .filter(|(p, ..)| !p.is_intra() && p.switch.is_none())
        .collect();
    assert!(after_clk.iter().any(|(_, c, ..)| {
        c.inter_tail.as_ref().is_some_and(|t| t.allow_bawp)
            && c.inter
                .as_ref()
                .is_some_and(|i| i.allow_intrabc == Some(true))
    }));
    let (_, _, no_refine) = run(&[
        ("opfl", "false"),
        ("refinemv", "false"),
        ("tip_refinemv", "false"),
    ]);
    let sw2 = no_refine
        .iter()
        .position(|(p, ..)| p.switch == Some(SwitchKind::Restricted))
        .unwrap();
    assert!(no_refine[sw2 + 1..].iter().any(|(p, c, ..)| {
        !p.is_intra() && p.switch.is_none() && c.inter_tail.as_ref().is_some_and(|t| t.allow_bawp)
    }));
}
