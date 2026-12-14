// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::error::Error;
use crate::headers::frame::filtering::InterpolationFilter;
use crate::headers::frame::inter::{InterStop, MvPrecision, NUM_REF_FRAMES};
use crate::headers::frame::ref_state::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use crate::headers::frame::restoration::FrameRestorationType;
use crate::headers::frame::tail::TxMode;
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use crate::span::ByteOffset;
use crate::test_bits::{Bits, bits_bytes, tbits};

fn base_seq() -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(4096, 2304).unwrap();
    let inter = seq.inter.as_mut().unwrap();
    inter.order_hint_bits = 4;
    inter.num_ref_frames = 8;
    seq
}

fn single_pic_seq() -> SequenceHeader {
    let mut seq = base_seq();
    seq.general.single_picture_header_flag = true;
    seq
}

fn ref_with_slot(slot: usize, w: u32, h: u32, oh: u32, q: u32) -> ReferenceHeaderState {
    let mut rs = ReferenceHeaderState::empty(NUM_REF_FRAMES);
    let mut f = RefSlotFacts::minimal(w, h, oh);
    f.base_q_idx = q;
    rs.slots[slot] = RefSlotState::Valid(f);
    rs
}

fn parse_body_with_ref(
    data: &[u8],
    obu_type: ObuType,
    first_picture_in_tu: bool,
    seq: &SequenceHeader,
    mfh_view: Option<&MultiFrameHeaderRecord>,
    reference_state: Option<&ReferenceHeaderState>,
) -> Result<(FrameHeaderCore, u64)> {
    let mut reader = BitReader::new(data, ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut reader, obu_type, Some(first_picture_in_tu))?;
    let mut core = init_core_from_prefix(&prefix, obu_type, first_picture_in_tu);
    parse_core_body(&mut reader, &mut core, seq, mfh_view, reference_state)?;
    Ok((core, reader.consumed_bits()))
}

fn parse_body(
    data: &[u8],
    obu: ObuType,
    first: bool,
    seq: &SequenceHeader,
) -> Result<(FrameHeaderCore, u64)> {
    parse_body_with_ref(data, obu, first, seq, None, None)
}

fn run_clk(seq: &SequenceHeader, build: impl FnOnce(&mut Bits)) -> (FrameHeaderCore, u64) {
    parse_body(&bits_bytes(build), ObuType::ClosedLoopKey, true, seq).unwrap()
}

fn mfh_size_1080p() -> crate::hls::MfhFrameSize {
    crate::hls::MfhFrameSize {
        width_bits: 12,
        height_bits: 12,
        width_minus_1: 1920 - 1,
        height_minus_1: 1080 - 1,
    }
}

#[expect(clippy::large_types_passed_by_value, reason = "test builder helper")]
fn mfh_record(
    mfh_frame_size: Option<crate::hls::MfhFrameSize>,
    seg: Option<(bool, bool, SegmentInfo)>,
) -> MultiFrameHeaderRecord {
    let (present, ext, allow, info) = match seg {
        Some((ext, allow, info)) => (true, Some(ext), Some(allow), Some(info)),
        None => (false, None, None, None),
    };
    MultiFrameHeaderRecord {
        mfh_id: MfhId::from_raw(1),
        mfh_seq_header_id: SequenceHeaderId::try_new(0).unwrap(),
        mfh_tlayer_id: crate::types::TemporalLayerId::from_bits(0),
        mfh_mlayer_id: crate::types::EmbeddedLayerId::from_bits(0),
        mfh_frame_size,
        mfh_seg_info_present_flag: present,
        mfh_ext_seg_flag: ext,
        mfh_allow_seg_info_change: allow,
        mfh_segment_info: info,
        mfh_deblocking_filter_update: false,
        mfh_apply_deblocking_filter: [false; 4],
        offset: ByteOffset::new(0),
    }
}

fn mfh_seg_3_7() -> (bool, bool, SegmentInfo) {
    let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
    features[3][0] = SegmentFeature {
        enabled: true,
        data: 7,
    };
    (
        false,
        false,
        SegmentInfo {
            num_segments: 8,
            features,
        },
    )
}

fn byte_aligned_filter_seq() -> SequenceHeader {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 5;
    seq
}

fn intra_body_up_to_filter_cluster() -> Bits {
    let mut bits = Bits::default();
    tbits! { bits; uvlc(0), uvlc(0), raw("001"), f(5, 5), f(15, 12), f(15, 12), raw("001"), f(90, 8), raw("000") }
    bits
}

fn check_filter_cluster_eof(
    seq: &SequenceHeader,
    extra: &str,
    trunc: usize,
    expect_df: bool,
    expect_gdf_false: bool,
    expect_lr: bool,
) -> FrameHeaderCore {
    let mut bits = intra_body_up_to_filter_cluster();
    assert_eq!(bits.bit_len(), 48);
    bits.raw(extra);
    let mut data = bits.into_bytes();
    data.truncate(trunc);
    let (core, _) = parse_body(&data, ObuType::ClosedLoopKey, true, seq).unwrap();
    assert_eq!(
        core.status,
        FrameHeaderParseStatus::StoppedInsideFilterParams
    );
    assert_eq!(core.frame_size, Some(FrameSize::new(16, 16)));
    assert_eq!(
        (core.immediate_output_frame, core.implicit_output_frame),
        (Some(false), Some(false))
    );
    assert!(core.quantization_params.is_some() && core.tile_info.is_some());
    assert_eq!(core.deblocking_filter_params.is_some(), expect_df);
    if expect_gdf_false {
        assert_eq!(
            core.gdf_params.as_ref().map(|g| g.gdf_frame_enable),
            Some(false)
        );
    } else {
        assert_eq!(core.gdf_params, None);
    }
    assert_eq!(core.lr_params.is_some(), expect_lr);
    core
}

#[test]
fn frame_header_core_reads_direct_sequence_reference() {
    let (core, consumed) = run_clk(&base_seq(), |b| {
        tbits! { b; uvlc(0), uvlc(1), raw("001"), f(5, 4), f(1919, 12), f(1079, 12), raw("00100"), f(90, 8), raw("000000"), f(0, 2) }
    });
    assert_eq!(core.status, FrameHeaderParseStatus::IntraHeaderComplete);
    assert!(core.cur_mfh_id.is_zero());
    assert_eq!(
        (
            core.seq_header_id_in_frame_header,
            core.frame_type,
            core.frame_is_intra,
            core.immediate_output_frame,
            core.implicit_output_frame,
            core.order_hint_lsb,
        ),
        (
            Some(1),
            Some(FrameType::Key),
            Some(true),
            Some(false),
            Some(false),
            Some(5)
        )
    );
    assert_eq!(
        (
            core.refresh_frame_flags,
            core.frame_size,
            core.allow_screen_content_tools,
            core.allow_intrabc,
            core.disable_cdf_update,
        ),
        (
            Some(0xff),
            Some(FrameSize::new(1920, 1080)),
            Some(false),
            Some(false),
            Some(false)
        )
    );
    let t = core.tile_info.as_ref().unwrap();
    assert_eq!(
        (
            t.tile_cols,
            t.tile_rows,
            t.context_update_tile_id,
            t.tile_size_bytes
        ),
        (1, 1, 0, None)
    );
    assert_eq!(core.quantization_params.unwrap().base_q_idx, 90);
    assert!(!core.segmentation_params.unwrap().segmentation_enabled);
    assert!(!core.setup_qm_params.unwrap().using_qmatrix);
    assert!(!core.delta_q_params.unwrap().delta_q_present);
    let ll = core.lossless_info.unwrap();
    assert!(
        !ll.coded_lossless && !ll.has_lossless_segment && !ll.allow_tcq && !ll.allow_parity_hiding
    );
    assert_eq!(
        core.deblocking_filter_params
            .unwrap()
            .apply_deblocking_filter,
        [false; 4]
    );
    assert!(
        !core.gdf_params.unwrap().gdf_frame_enable && !core.cdef_params.unwrap().cdef_frame_enable
    );
    let tail = core.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.film_grain.apply_grain
        ),
        (TxMode::Largest, 0, false)
    );
    assert_eq!(consumed, 4 + 33 + 14 + 2 + 3);
}

#[test]
fn frame_header_core_mfh_deblocking_update_copies_apply_no_apply_bits() {
    let mut rec = mfh_record(Some(mfh_size_1080p()), None);
    rec.mfh_deblocking_filter_update = true;
    rec.mfh_apply_deblocking_filter = [true, false, true, true];
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(70, 8), raw("0000000"), f(0, 2) }
    });
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    let df = core.deblocking_filter_params.unwrap();
    assert_eq!(
        (df.apply_deblocking_filter, df.df_delta_q),
        ([true, false, true, true], [0; 4])
    );
    assert_eq!(core.status, FrameHeaderParseStatus::IntraHeaderComplete);
    assert!(core.intra_tail.is_some());
}

#[test]
fn frame_header_core_eof_inside_deblocking_filter_params_preserves_facts() {
    let core = check_filter_cluster_eof(&byte_aligned_filter_seq(), "0", 6, false, false, false);
    assert_eq!(core.cdef_params, None);
}

#[test]
fn frame_header_core_eof_inside_gdf_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.as_mut().unwrap().enable_gdf = true;
    let core = check_filter_cluster_eof(&seq, "111100001", 7, true, false, false);
    assert_eq!(core.cdef_params, None);
}

#[test]
fn frame_header_core_eof_inside_cdef_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.as_mut().unwrap().enable_cdef = true;
    let core = check_filter_cluster_eof(&seq, "111100001", 7, true, true, false);
    assert_eq!(core.cdef_params, None);
}

#[test]
fn frame_header_core_intra_tail_parses_lr_ccso_and_tail_to_completion() {
    let mut seq = byte_aligned_filter_seq();
    let flt = seq.filter.as_mut().unwrap();
    (
        flt.enable_restoration,
        flt.lr_uv_pc_wiener_disabled,
        flt.enable_ccso,
    ) = (true, true, true);
    let mut bits = intra_body_up_to_filter_cluster();
    tbits! { bits; raw("00"), ns(0, 4), ns(0, 2), ns(0, 2), raw("10001"), f(3, 2) }
    let (core, _) = parse_body(&bits.into_bytes(), ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(core.status, FrameHeaderParseStatus::IntraHeaderComplete);
    let lr = core.lr_params.as_ref().unwrap();
    assert!(!lr.uses_lr && lr.planes.len() == 3);
    assert!(
        lr.planes
            .iter()
            .all(|p| p.restoration_type == FrameRestorationType::None)
    );
    let ccso = core.ccso_params.as_ref().unwrap();
    assert_eq!((ccso.ccso_frame_flag, ccso.planes.len()), (Some(true), 3));
    assert!(ccso.planes.iter().all(|p| !p.ccso_planes));
    let tail = core.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.reference_select,
            tail.skip_mode_present,
            tail.allow_bawp,
            tail.use_global_motion,
            tail.film_grain.apply_grain,
        ),
        (TxMode::Select, 3, false, false, false, false, false)
    );
}

#[test]
fn frame_header_core_frame_filters_on_parses_wienerns_bank() {
    let mut seq = byte_aligned_filter_seq();
    let flt = seq.filter.as_mut().unwrap();
    flt.enable_restoration = true;
    flt.lr_pc_wiener_disabled = true;
    flt.lr_uv_pc_wiener_disabled = true;
    flt.enable_ccso = true;
    let mut bits = intra_body_up_to_filter_cluster();
    tbits! { bits; raw("00"), ns(1, 2), bit(1), f(1, 3), ns(0, 2), ns(0, 2), raw("101110001"), f(3, 2) }
    let (core, _) = parse_body(&bits.into_bytes(), ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(
        (core.status, core.frame_size),
        (
            FrameHeaderParseStatus::IntraHeaderComplete,
            Some(FrameSize::new(16, 16))
        )
    );
    let lr = core.lr_params.as_ref().unwrap();
    assert!(lr.uses_lr && lr.planes.len() == 3 && lr.loop_restoration_size[0] == 256);
    assert_eq!(
        (
            lr.planes[0].restoration_type,
            lr.planes[0].frame_filters_on,
            lr.planes[0].num_filter_classes
        ),
        (FrameRestorationType::WienerNonsep, true, Some(2))
    );
    let bank = lr.planes[0].frame_filter_bank.as_ref().unwrap();
    assert_eq!((bank.classes.len(), bank.classes[1].match_index), (2, 1));
    assert!(bank.classes.iter().all(|c| c.merged));
    assert_eq!(
        (lr.planes[1].restoration_type, lr.planes[1].frame_filters_on),
        (FrameRestorationType::None, false)
    );
    assert!(
        core.deblocking_filter_params.is_some()
            && core.ccso_params.is_some()
            && core.intra_tail.is_some()
    );
}

#[test]
fn frame_header_core_eof_inside_ccso_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.as_mut().unwrap().enable_ccso = true;
    let core = check_filter_cluster_eof(&seq, "111100001", 7, true, true, true);
    assert_eq!(core.ccso_params, None);
}

#[test]
fn frame_header_core_eof_inside_intra_tail_preserves_cluster_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.as_mut().unwrap().enable_ccso = true;
    let mut bits = intra_body_up_to_filter_cluster();
    bits.raw("00100000");
    let keep = bits.bit_len() / 8;
    let mut data = bits.into_bytes();
    data.truncate(keep);
    let (core, _) = parse_body(&data, ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(
        (core.status, core.frame_size, core.intra_tail),
        (
            FrameHeaderParseStatus::StoppedInsideIntraTail,
            Some(FrameSize::new(16, 16)),
            None
        )
    );
    assert!(
        core.deblocking_filter_params.is_some()
            && core.lr_params.is_some()
            && core.ccso_params.is_some()
    );
}

#[test]
fn frame_header_core_intra_tail_with_grain_present_reads_id_and_seed() {
    let mut seq = base_seq();
    seq.film_grain_params_present = Some(true);
    let (core, _) = run_clk(&seq, |b| {
        tbits! { b; uvlc(0), uvlc(0), raw("10"), f(3, 4), raw("00100"), f(90, 8), raw("000001"), f(1, 2), bit(1), f(4, 3), f(0xC0DE, 16) }
    });
    assert_eq!(
        (core.immediate_output_frame, core.status),
        (Some(true), FrameHeaderParseStatus::IntraHeaderComplete)
    );
    let tail = core.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.film_grain.apply_grain,
            tail.film_grain.fgm_id,
            tail.film_grain.grain_seed
        ),
        (TxMode::Select, 1, true, Some(4), Some(0xC0DE))
    );
}

#[test]
fn frame_header_core_intra_unknown_grain_flag_parses_control_region_then_stops() {
    let mut seq = base_seq();
    seq.film_grain_params_present = None;
    let (core, _) = run_clk(&seq, |b| {
        tbits! { b; uvlc(0), uvlc(0), raw("10"), f(3, 4), raw("00100"), f(90, 8), raw("00000") }
    });
    assert_eq!(
        (
            core.immediate_output_frame,
            core.order_hint_lsb,
            core.frame_size,
            core.intra_tail
        ),
        (Some(true), Some(3), Some(FrameSize::new(4096, 2304)), None)
    );
    assert!(core.quantization_params.is_some() && core.deblocking_filter_params.is_some());
    assert!(matches!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
    assert!(!core.status.is_truncated_in_modeled_region());
}

fn parse_sef(grain_flag: Option<bool>, build: impl FnOnce(&mut Bits)) -> FrameHeaderCore {
    let mut seq = base_seq();
    seq.film_grain_params_present = grain_flag;
    parse_body(&bits_bytes(build), ObuType::RegularSef, true, &seq)
        .unwrap()
        .0
}

#[test]
fn frame_header_core_sef_unknown_grain_flag_preserves_facts_then_stops() {
    let core = parse_sef(
        None,
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), bit(0), f(11, 4) },
    );
    assert_eq!(
        (
            core.show_existing_frame,
            core.frame_to_show_map_idx,
            core.derive_sef_order_hint,
            core.order_hint_lsb,
            core.refresh_frame_flags,
            core.sef_film_grain,
            core.sef_trailing_bits,
        ),
        (
            Some(true),
            Some(6),
            Some(false),
            Some(11),
            Some(0),
            None,
            None
        )
    );
    assert!(matches!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}

#[test]
fn frame_header_core_sef_with_grain_reads_apply_grain_then_completes() {
    let core = parse_sef(Some(true), |b| {
        tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0x1357, 16), bit(1) }
    });
    assert_eq!(
        (
            core.show_existing_frame,
            core.derive_sef_order_hint,
            core.status,
            core.sef_trailing_bits
        ),
        (
            Some(true),
            Some(true),
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            Some(SefTrailingBits::Valid)
        )
    );
    let fg = core.sef_film_grain.unwrap();
    assert_eq!(
        (fg.apply_grain, fg.fgm_id, fg.grain_seed),
        (true, Some(2), Some(0x1357))
    );
}

#[test]
fn frame_header_core_sef_eof_inside_film_grain_preserves_facts() {
    let core = parse_sef(Some(true), |b| {
        tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0, 8) }
    });
    assert_eq!(
        (
            core.show_existing_frame,
            core.frame_to_show_map_idx,
            core.status,
            core.sef_film_grain,
            core.sef_trailing_bits
        ),
        (
            Some(true),
            Some(6),
            FrameHeaderParseStatus::StoppedInsideShowExistingFrame,
            None,
            None
        )
    );
    assert!(core.status.is_truncated_in_modeled_region());
}

#[test]
fn frame_header_core_sef_nonzero_bits_after_fields_flag_trailing_bits() {
    let core = parse_sef(Some(false), |b| {
        tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("10"), f(0b1011, 4) }
    });
    assert_eq!(
        (
            core.show_existing_frame,
            core.status,
            core.sef_trailing_bits
        ),
        (
            Some(true),
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            Some(SefTrailingBits::MissingOneBit)
        )
    );
}

#[test]
fn frame_header_core_sef_grain_seed_short_one_bit_eats_trailing_marker() {
    let core = parse_sef(Some(true), |b| {
        tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0, 15), bit(1) }
    });
    assert_eq!(
        core.status,
        FrameHeaderParseStatus::ShowExistingFrameComplete
    );
    assert_eq!(core.sef_film_grain.unwrap().grain_seed, Some(1));
    assert!(matches!(
        core.sef_trailing_bits,
        Some(SefTrailingBits::MissingOneBit | SefTrailingBits::Empty)
    ));
}

#[test]
fn frame_header_core_unresolvable_mfh_default_size_stays_unsupported() {
    let (core, _) = run_clk(
        &base_seq(),
        |b| tbits! { b; uvlc(2), raw("000"), f(7, 4), raw("00") },
    );
    assert_eq!(
        (
            core.cur_mfh_id.get(),
            core.seq_header_id_in_frame_header,
            core.order_hint_lsb,
            core.frame_size,
            core.status,
            core.tile_info,
            core.quantization_params,
        ),
        (
            2,
            None,
            Some(7),
            None,
            FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: "AV2-5.18.2-FRAME-HEADER-INFO"
            },
            None,
            None,
        )
    );
}

#[test]
fn frame_header_core_unresolvable_mfh_with_explicit_size_stops_before_segmentation() {
    let (core, consumed) = run_clk(&base_seq(), |b| {
        tbits! { b; uvlc(1), raw("001"), f(7, 4), f(1919, 12), f(1079, 12), raw("00100"), f(70, 8) }
    });
    assert_eq!(
        (
            core.cur_mfh_id.get(),
            core.frame_size,
            core.frame_size_override_flag,
            core.tile_info.as_ref().unwrap().tile_cols,
            core.quantization_params.unwrap().base_q_idx,
        ),
        (1, Some(FrameSize::new(1920, 1080)), Some(true), 1, 70)
    );
    assert_eq!(
        (
            core.segmentation_params,
            core.setup_qm_params,
            core.status,
            consumed
        ),
        (
            None,
            None,
            FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: "AV2-5.18.2-FRAME-HEADER-INFO"
            },
            3 + 33 + 3 + 8,
        )
    );
}

#[test]
fn frame_header_core_mfh_default_dims_parse_through_tile_info() {
    let rec = mfh_record(Some(mfh_size_1080p()), None);
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(70, 8), raw("000000"), f(0, 2) }
    });
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    assert_eq!(
        (
            core.cur_mfh_id.get(),
            core.frame_size,
            core.frame_size_override_flag,
            core.tile_info.as_ref().unwrap().tile_cols,
            core.quantization_params.unwrap().base_q_idx,
            core.segmentation_params.unwrap().segmentation_enabled,
            core.status,
        ),
        (
            1,
            Some(FrameSize::new(1920, 1080)),
            Some(false),
            1,
            70,
            false,
            FrameHeaderParseStatus::IntraHeaderComplete,
        )
    );
}

#[test]
fn frame_header_core_mfh_omitted_size_infers_sequence_maxima() {
    let rec = mfh_record(None, None);
    assert_eq!(rec.default_dims(&base_seq()), (4096, 2304));
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(0, 8), raw("00"), f(0, 2) }
    });
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    assert_eq!(
        (
            core.frame_size,
            core.lossless_info.as_ref().unwrap().coded_lossless,
            core.deblocking_filter_params
                .unwrap()
                .apply_deblocking_filter,
            core.status,
        ),
        (
            Some(FrameSize::new(4096, 2304)),
            true,
            [false; 4],
            FrameHeaderParseStatus::IntraHeaderComplete
        )
    );
    let tail = core.intra_tail.as_ref().unwrap();
    assert_eq!((tail.tx_mode, tail.reduced_tx_set), (TxMode::Only4x4, 0));
}

#[test]
fn frame_header_core_mfh_segmentation_arm_reuses_mfh_feature_data() {
    let rec = mfh_record(None, Some(mfh_seg_3_7()));
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(1), raw("001"), f(7, 4), f(1919, 12), f(1079, 12), raw("00100"), f(70, 8), raw("100000"), f(0, 2) }
    });
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    let seg = core.segmentation_params.unwrap();
    assert_eq!(
        (
            seg.segmentation_enabled,
            seg.reuse_seg_info,
            seg.features[3][0].enabled,
            seg.features[3][0].data,
            seg.last_active_seg_id
        ),
        (true, true, true, 7, 3)
    );
    assert_eq!(core.status, FrameHeaderParseStatus::IntraHeaderComplete);
    assert!(core.intra_tail.is_some());
}

#[test]
fn frame_header_core_intra_tail_parses_full_structure_cluster() {
    let mut seq = base_seq();
    let tq = seq.transform_quant_entropy.as_mut().unwrap();
    (tq.choose_tcq_per_frame, tq.enable_parity_hiding) = (true, true);
    let flt = seq.filter.as_mut().unwrap();
    (flt.enable_gdf, flt.enable_cdef) = (true, true);
    let (core, consumed) = run_clk(&seq, |b| {
        tbits! { b; uvlc(0), uvlc(0), raw("001"), f(5, 4), f(1919, 12), f(1079, 12), raw("001100"), f(1, 1), f(3, 2), f(40, 8), bit(1) }
        for _ in 0..8 {
            b.f(0, 3);
        }
        tbits! { b; bit(1), f(1, 2), f(3, 4), bit(1), f(5, 4), raw("10") }
        for _ in 0..8 {
            b.bit(1);
        }
        tbits! { b; raw("0110001"), f(3, 2), raw("10"), f(2, 2), f(3, 2), bit(1), f(1, 2), f(0, 3), raw("10"), f(9, 4), f(1, 2), bit(1), f(3, 2), bit(1), f(2, 2) }
    });
    assert_eq!(
        (core.status, consumed),
        (
            FrameHeaderParseStatus::IntraHeaderComplete,
            2 + 33 + 64 + 30 + 3
        )
    );
    let t = core.tile_info.as_ref().unwrap();
    assert_eq!(
        (
            t.tile_cols,
            t.tile_rows,
            t.tile_cols_log2,
            t.context_update_tile_id,
            t.tile_size_bytes
        ),
        (2, 1, 1, 1, Some(4))
    );
    assert_eq!(
        (t.mi_col_starts.as_ref(), t.mi_row_starts.as_ref()),
        ([0, 256, 480].as_slice(), [0, 270].as_slice())
    );
    assert_eq!(core.quantization_params.unwrap().base_q_idx, 40);
    let seg = core.segmentation_params.unwrap();
    assert_eq!(
        (
            seg.segmentation_enabled,
            seg.segmentation_update_map,
            seg.segmentation_temporal_update
        ),
        (true, true, false)
    );
    let qm = core.setup_qm_params.unwrap();
    assert_eq!(
        (
            qm.using_qmatrix,
            qm.pic_qm_num_minus_1,
            qm.levels[0].qm_y,
            qm.levels[1].qm_y
        ),
        (true, 1, 3, 5)
    );
    assert!(!core.delta_q_params.unwrap().delta_q_present);
    let ll = core.lossless_info.unwrap();
    assert_eq!(
        (
            ll.coded_lossless,
            ll.has_lossless_segment,
            ll.allow_tcq,
            ll.allow_parity_hiding
        ),
        (false, false, false, true)
    );
    assert!(ll.seg_qm_levels[..8].iter().all(|l| *l == [5, 5, 5]));
    let df = core.deblocking_filter_params.unwrap();
    assert_eq!(
        (
            df.apply_deblocking_filter,
            df.df_delta_q_present,
            df.df_delta_q
        ),
        (
            [true, false, false, false],
            [true, false, false, false],
            [1, 0, 0, 0]
        )
    );
    let gdf = core.gdf_params.unwrap();
    assert_eq!(
        (
            gdf.gdf_frame_enable,
            gdf.gdf_per_block,
            gdf.gdf_pic_qc_idx,
            gdf.gdf_pic_scale_idx
        ),
        (true, Some(false), Some(2), Some(3))
    );
    let cdef = core.cdef_params.unwrap();
    assert_eq!(
        (
            cdef.cdef_frame_enable,
            cdef.cdef_damping,
            cdef.cdef_strengths,
            cdef.strengths.len(),
            cdef.cdef_on_skip_txfm_frame_enable
        ),
        (true, Some(4), Some(1), 1, Some(true))
    );
    let s = &cdef.strengths.as_slice()[0];
    assert_eq!(
        (
            s.y_pri_strength,
            s.y_sec_strength,
            s.uv_pri_strength,
            s.uv_sec_strength
        ),
        (9, 1, 0, 4)
    );
    let lr = core.lr_params.as_ref().unwrap();
    let ccso = core.ccso_params.as_ref().unwrap();
    assert!(
        !lr.uses_lr
            && lr.planes.is_empty()
            && ccso.ccso_frame_flag.is_none()
            && ccso.planes.is_empty()
    );
    let tail = core.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.film_grain.apply_grain
        ),
        (TxMode::Select, 2, false)
    );
}

#[test]
fn frame_header_core_intra_only_single_picture_and_eof_cases() {
    let eof_data = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("001"), f(5, 4), f(1919, 12), f(1079, 12), raw("00") },
    );
    assert!(matches!(
        parse_body(&eof_data, ObuType::ClosedLoopKey, true, &base_seq()),
        Err(Error::UnexpectedEof { .. })
    ));

    let io_data = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("0000"), f(3, 4), f(5, 8), raw("00100"), f(45, 8), raw("000000"), f(0, 2) },
    );
    let (core, _) = parse_body(&io_data, ObuType::RegularTileGroup, true, &base_seq()).unwrap();
    assert_eq!(
        (
            core.frame_type,
            core.frame_is_intra,
            core.refresh_frame_flags,
            core.frame_size,
            core.quantization_params.unwrap().base_q_idx,
            core.status
        ),
        (
            Some(FrameType::IntraOnly),
            Some(true),
            Some(5),
            Some(FrameSize::new(4096, 2304)),
            45,
            FrameHeaderParseStatus::IntraHeaderComplete
        )
    );
    assert!(core.intra_tail.is_some());

    let (sp, _) = run_clk(
        &single_pic_seq(),
        |b| tbits! { b; uvlc(0), uvlc(0), f(9, 4), raw("00100"), f(45, 8), raw("000000"), f(1, 2) },
    );
    assert_eq!(
        (
            sp.show_existing_frame,
            sp.frame_type,
            sp.immediate_output_frame,
            sp.implicit_output_frame,
            sp.order_hint_lsb,
            sp.frame_size,
            sp.status
        ),
        (
            Some(false),
            Some(FrameType::Key),
            Some(true),
            Some(false),
            Some(9),
            Some(FrameSize::new(4096, 2304)),
            FrameHeaderParseStatus::IntraHeaderComplete
        )
    );
    let tail = sp.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.film_grain.apply_grain
        ),
        (TxMode::Largest, 1, false)
    );
}

#[test]
fn frame_header_core_single_picture_bridge_reads_prefix_then_bridge_return() {
    let data = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(31, 12), f(47, 12), bit(0) });
    let rs = ref_with_slot(5, 64, 64, 9, 21);
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::BridgeFrame,
        true,
        &single_pic_seq(),
        None,
        Some(&rs),
    )
    .unwrap();
    let inter = core.inter.as_ref().unwrap();
    assert_eq!(
        (
            core.is_bridge,
            core.bridge_frame_ref_idx,
            core.show_existing_frame,
            core.frame_type,
            core.frame_is_intra,
            core.immediate_output_frame,
            core.implicit_output_frame,
        ),
        (
            true,
            Some(5),
            Some(false),
            Some(FrameType::Key),
            Some(true),
            Some(true),
            Some(false)
        )
    );
    assert_eq!(
        (
            inter.bridge_frame_overwrite_flag,
            inter.refresh_frame_flags,
            inter.num_total_refs,
            inter.primary_ref_frame,
            core.refresh_frame_flags,
            core.frame_size,
        ),
        (
            Some(false),
            Some(1 << 5),
            Some(0),
            Some(7),
            Some(1 << 5),
            Some(FrameSize::new(32, 48))
        )
    );
    assert_eq!(
        (
            core.allow_screen_content_tools,
            core.allow_intrabc,
            core.disable_cdf_update,
            core.quantization_params.map(|q| q.base_q_idx),
            inter.stop,
            core.status,
        ),
        (
            Some(false),
            Some(false),
            Some(true),
            Some(21),
            Some(InterStop::BruInactiveOrBridgeReturn),
            FrameHeaderParseStatus::InterHeaderComplete,
        )
    );
    assert!(core.tile_info.is_some() && core.intra_tail.is_none());
}

#[test]
fn frame_header_core_single_picture_bridge_reads_scc_and_intrabc_conditionals() {
    let mut seq = single_pic_seq();
    seq.inter.as_mut().unwrap().enable_short_refresh_frame_flags = true;
    let scc = seq.screen_content.as_mut().unwrap();
    (scc.seq_force_screen_content_tools, scc.seq_force_integer_mv) = (2, 2);
    let data = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), raw("11"), f(5, 3), f(63, 12), f(63, 12), raw("11110") },
    );
    let (core, _) = parse_body(&data, ObuType::BridgeFrame, true, &seq).unwrap();
    let inter = core.inter.as_ref().unwrap();
    let ibc = core.intrabc.as_ref().unwrap();
    assert_eq!(
        (
            inter.bridge_frame_overwrite_flag,
            inter.refresh_frame_flags,
            core.allow_screen_content_tools,
            core.force_integer_mv,
            core.allow_intrabc,
            ibc.allow_global_intrabc,
            ibc.allow_local_intrabc,
            inter.stop,
        ),
        (
            Some(true),
            Some(1 << 5),
            Some(true),
            Some(true),
            Some(true),
            Some(true),
            Some(false),
            Some(InterStop::BruInactiveOrBridgeReturn)
        )
    );
    assert!(matches!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}

#[test]
fn frame_header_core_single_picture_bridge_eof_in_prefix_is_truncation() {
    let data = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(1) });
    let (core, _) = parse_body(&data, ObuType::BridgeFrame, true, &single_pic_seq()).unwrap();
    let inter = core.inter.as_ref().unwrap();
    assert_eq!(
        (
            core.status,
            inter.bridge_frame_overwrite_flag,
            inter.refresh_frame_flags,
            inter.stop,
            core.frame_size
        ),
        (
            FrameHeaderParseStatus::StoppedInsideInterControl,
            Some(true),
            None,
            None,
            None
        )
    );
}

#[test]
fn frame_header_core_single_picture_bridge_reads_film_grain_tail() {
    let mut seq = single_pic_seq();
    seq.film_grain_params_present = Some(true);
    let data = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(63, 12), f(63, 12), bit(0), f(5, 3), f(0xBEEF, 16) },
    );
    let rs = ref_with_slot(5, 64, 64, 0, 21);
    let (core, consumed) =
        parse_body_with_ref(&data, ObuType::BridgeFrame, true, &seq, None, Some(&rs)).unwrap();
    let inter = core.inter.as_ref().unwrap();
    assert_eq!(
        (
            core.is_bridge,
            inter.refresh_frame_flags,
            inter.stop,
            core.status,
            consumed
        ),
        (
            true,
            Some(1 << 5),
            Some(InterStop::BruInactiveOrBridgeReturn),
            FrameHeaderParseStatus::InterHeaderComplete,
            49
        )
    );
    assert_eq!(
        core.bridge_film_grain,
        Some(FilmGrainConfig {
            apply_grain: true,
            fgm_id: Some(5),
            grain_seed: Some(0xBEEF)
        })
    );
}

#[test]
fn frame_header_core_bridge_and_sef_basic_cases() {
    let mut sp_fg = single_pic_seq();
    sp_fg.film_grain_params_present = Some(true);
    let d_wait = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(63, 12), f(63, 12), bit(0), f(5, 3) },
    );
    let (c, _) = parse_body(&d_wait, ObuType::BridgeFrame, true, &sp_fg).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert!(matches!(
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
    assert_eq!(
        (
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            c.frame_size,
            c.bridge_film_grain
        ),
        (Some(false), Some(1 << 5), None, None)
    );

    let rs_1280 = ref_with_slot(5, 1280, 720, 0, 0);
    let d_br = bits_bytes(
        |b| tbits! { b; uvlc(4), f(5, 3), bit(0), f(1919, 12), f(1079, 12), raw("100") },
    );
    let (c, _) = parse_body_with_ref(
        &d_br,
        ObuType::BridgeFrame,
        true,
        &base_seq(),
        None,
        Some(&rs_1280),
    )
    .unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.is_bridge,
            c.bridge_frame_ref_idx,
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.implicit_output_frame,
            c.frame_size,
            c.status
        ),
        (
            true,
            Some(5),
            Some(FrameType::Inter),
            Some(false),
            Some(false),
            Some(false),
            Some(FrameSize::new(1280, 720)),
            FrameHeaderParseStatus::InterHeaderComplete
        )
    );
    assert_eq!(
        (
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            i.primary_ref_frame,
            i.explicit_ref_frame_map,
            i.num_total_refs,
            i.ref_frame_idx.as_slice(),
            i.stop
        ),
        (
            Some(false),
            Some(1 << 5),
            Some(7),
            Some(true),
            Some(1),
            &[5u32][..],
            Some(InterStop::BruInactiveOrBridgeReturn)
        )
    );

    let d_ow = bits_bytes(
        |b| tbits! { b; uvlc(4), f(5, 3), bit(1), f(0b1010_0101, 8), f(1919, 12), f(1079, 12), raw("100") },
    );
    let (c, _) = parse_body_with_ref(
        &d_ow,
        ObuType::BridgeFrame,
        true,
        &base_seq(),
        None,
        Some(&rs_1280),
    )
    .unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            c.frame_size,
            i.stop
        ),
        (
            Some(true),
            Some(0b1010_0101),
            Some(FrameSize::new(1280, 720)),
            Some(InterStop::BruInactiveOrBridgeReturn)
        )
    );

    let mut rs_q = ref_with_slot(5, 1280, 720, 0, 91);
    let fq = rs_q.slots[5].facts_mut().unwrap();
    (fq.delta_q_u_ac, fq.delta_q_v_ac) = (-3, 4);
    let d_q = bits_bytes(|b| tbits! { b; uvlc(4), f(5, 3), bit(0), f(1919, 12), f(1079, 12) });
    let (c, _) = parse_body_with_ref(
        &d_q,
        ObuType::BridgeFrame,
        true,
        &base_seq(),
        None,
        Some(&rs_q),
    )
    .unwrap();
    assert_eq!(
        (
            c.status,
            c.frame_size,
            c.tile_info.is_some(),
            c.quantization_params,
            c.bridge_film_grain
        ),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            Some(FrameSize::new(1280, 720)),
            true,
            Some(QuantizationParams::inferred_tip(91, -3, 4)),
            Some(FilmGrainConfig {
                apply_grain: false,
                fgm_id: None,
                grain_seed: None
            }),
        )
    );

    let d_br_eof = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(0b1111, 4) });
    let (c, _) = parse_body(&d_br_eof, ObuType::BridgeFrame, true, &base_seq()).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert!(
        c.status == FrameHeaderParseStatus::StoppedInsideInterControl
            && c.status.is_truncated_in_modeled_region()
    );
    assert_eq!(
        (
            c.is_bridge,
            c.bridge_frame_ref_idx,
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags
        ),
        (true, Some(5), Some(false), Some(1 << 5))
    );

    let c_sef = parse_sef(
        Some(false),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), bit(0), f(11, 4), bit(1) },
    );
    assert_eq!(
        (
            c_sef.show_existing_frame,
            c_sef.frame_to_show_map_idx,
            c_sef.order_hint_lsb,
            c_sef.refresh_frame_flags,
            c_sef.frame_type,
            c_sef.status,
            c_sef.sef_trailing_bits
        ),
        (
            Some(true),
            Some(6),
            Some(11),
            Some(0),
            None,
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            Some(SefTrailingBits::Valid)
        )
    );
    assert_eq!(
        (
            c_sef.sef_film_grain.unwrap().apply_grain,
            c_sef.sef_film_grain.unwrap().fgm_id
        ),
        (false, None)
    );

    let rs_sef = ref_with_slot(2, 64, 64, 7, 0);
    let d_sef2 = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), f(2, 3), raw("11") });
    let (c, _) = parse_body_with_ref(
        &d_sef2,
        ObuType::RegularSef,
        true,
        &base_seq(),
        None,
        Some(&rs_sef),
    )
    .unwrap();
    assert_eq!(
        (
            c.show_existing_frame,
            c.frame_to_show_map_idx,
            c.order_hint,
            c.order_hint_lsb,
            c.status,
            c.sef_film_grain.is_some(),
            c.sef_trailing_bits
        ),
        (
            Some(true),
            Some(2),
            Some(7),
            None,
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            true,
            Some(SefTrailingBits::Valid)
        )
    );
}

#[test]
fn frame_header_core_inter_implicit_map_stops_unmodeled() {
    let data =
        bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(5, 4), raw("00"), f(0, 8) });
    let (core, _) = parse_body(&data, ObuType::RegularTileGroup, true, &base_seq()).unwrap();
    let inter = core.inter.as_ref().unwrap();
    assert_eq!(
        (
            core.frame_type,
            core.frame_is_intra,
            core.immediate_output_frame,
            core.order_hint_lsb,
            inter.explicit_ref_frame_map,
            inter.stop
        ),
        (
            Some(FrameType::Inter),
            Some(false),
            Some(false),
            Some(5),
            Some(false),
            Some(InterStop::UnmodeledDerivation)
        )
    );
    assert!(matches!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}

#[test]
fn frame_header_core_inter_explicit_map_reaches_shared_tail() {
    let mut seq = base_seq();
    let ic = seq.inter.as_mut().unwrap();
    (ic.explicit_ref_frame_map, ic.enable_ref_frame_mvs) = (true, true);
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(7, 4), raw("00"), f(0, 8), bit(1), f(1, 3), f(2, 3), raw("000010") }
    });
    let (core, _) = parse_body(&data, ObuType::RegularTileGroup, true, &seq).unwrap();
    let inter = core.inter.as_ref().unwrap();
    assert_eq!(
        (
            core.frame_type,
            inter.explicit_ref_frame_map,
            inter.num_total_refs,
            inter.ref_frame_idx.as_slice(),
            inter.frame_size,
            inter.mv_precision,
        ),
        (
            Some(FrameType::Inter),
            Some(true),
            Some(1),
            &[2u32][..],
            Some(FrameSize::new(4096, 2304)),
            Some(MvPrecision::HalfPel),
        )
    );
    assert_eq!(
        (
            inter.interpolation_filter,
            inter.disable_cdf_update,
            core.disable_cdf_update,
            inter.stop,
            core.status,
        ),
        (
            Some(InterpolationFilter::Switchable),
            Some(false),
            Some(false),
            Some(InterStop::ReachedSharedTail),
            FrameHeaderParseStatus::StoppedInsideInterControl,
        )
    );
    assert!(core.status.is_truncated_in_modeled_region());
}

fn minimal_inter_seq_64() -> SequenceHeader {
    use crate::tile::TileParams;
    let mut seq = SequenceHeader::minimal_intra(64, 64).unwrap();
    let ic = seq.inter.as_mut().unwrap();
    (
        ic.explicit_ref_frame_map,
        ic.enable_ref_frame_mvs,
        ic.enable_df_sub_pu,
    ) = (false, true, true);
    let tile = seq.tile.as_mut().unwrap();
    tile.seq_tile_info_present_flag = true;
    tile.allow_tile_info_change = Some(false);
    tile.params = Some(TileParams {
        tile_cols: 1,
        tile_rows: 1,
        tile_cols_log2: 0,
        tile_rows_log2: 0,
        sb_cols: 1,
        sb_rows: 1,
        uniform_spacing: true,
        covers_cols: true,
        covers_rows: true,
    });
    seq
}

fn minimal_inter_control_prefix(b: &mut Bits) {
    tbits! { b; uvlc(0), uvlc(0), raw("110"), f(1, 4), raw("00"), f(0, 8), raw("000010") }
}

fn minimal_inter_shared_tail_before_lr(b: &mut Bits) {
    tbits! { b; f(90, 8), f(0, 6) }
}

fn one_valid_ref_64() -> ReferenceHeaderState {
    ref_with_slot(0, 64, 64, 0, 0)
}

#[test]
fn wrapped_display_order_hint_drives_implicit_reference_ranking() {
    let data = bits_bytes(minimal_inter_control_prefix);
    let mut rs = ReferenceHeaderState::empty(NUM_REF_FRAMES);
    for (slot, hint) in [(0, 127), (1, 126)] {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.base_q_idx = 40;
        rs.slots[slot] = RefSlotState::Valid(f);
        rs.counters[slot] = slot as u32;
    }
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::RegularTileGroup,
        false,
        &minimal_inter_seq_64(),
        None,
        Some(&rs),
    )
    .unwrap();
    assert_eq!((core.order_hint_lsb, core.order_hint), (Some(1), Some(129)));
    assert_eq!(core.inter.unwrap().ref_frame_idx, vec![0, 1]);
}

#[test]
fn frame_header_core_tip_output_cases() {
    let mut seq = SequenceHeader::minimal_intra(64, 64).unwrap();
    let ic = seq.inter.as_mut().unwrap();
    ic.explicit_ref_frame_map = true;
    ic.enable_ref_frame_mvs = true;
    ic.enable_tip = true;
    ic.enable_tip_output = true;
    ic.enable_tip_hole_fill = true;
    ic.enable_tip_explicit_qp = true;
    ic.enable_tip_refinemv = true;
    ic.enable_opfl_refine = 1;
    ic.enable_df_sub_pu = true;
    seq.film_grain_params_present = Some(true);
    let mut rs = ref_with_slot(0, 64, 64, 2, 0);
    rs.slots[1] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 6));
    let tip_prefix = |b: &mut Bits| {
        tbits! { b; uvlc(0), uvlc(0), raw("10"), f(4, 4), bit(0), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("10011") }
    };

    let d1 = bits_bytes(|b| {
        tip_prefix(b);
        tbits! { b; f(77, 8), raw("1110") }
    });
    let (c, n) =
        parse_body_with_ref(&d1, ObuType::RegularTip, false, &seq, None, Some(&rs)).unwrap();
    let i = c.inter.as_ref().unwrap();
    let t = c.tile_info.as_ref().unwrap();
    assert_eq!(
        (
            c.status,
            c.quantization_params.unwrap().base_q_idx,
            t.tile_cols,
            t.tile_rows,
            n
        ),
        (FrameHeaderParseStatus::InterHeaderComplete, 77, 1, 1, 44)
    );
    assert_eq!(
        (
            i.stop,
            i.allow_df_sub_pu,
            i.apply_deblocking_filter_tip,
            i.tip_film_grain.unwrap().apply_grain
        ),
        (
            Some(InterStop::TipAsOutputReturn),
            Some(true),
            Some(true),
            false
        )
    );

    let d_trunc = bits_bytes(tip_prefix);
    let (c, n) =
        parse_body_with_ref(&d_trunc, ObuType::RegularTip, false, &seq, None, Some(&rs)).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert!(
        c.status == FrameHeaderParseStatus::StoppedInsideInterControl
            && c.status.is_truncated_in_modeled_region()
    );
    assert_eq!(
        (i.stop, i.allow_df_sub_pu, i.tip_film_grain, n),
        (Some(InterStop::TipAsOutputReturn), None, None, 32)
    );

    let ic2 = seq.inter.as_mut().unwrap();
    (ic2.enable_tip_explicit_qp, ic2.enable_df_sub_pu) = (false, false);
    seq.film_grain_params_present = Some(false);
    let (c, n) =
        parse_body_with_ref(&d_trunc, ObuType::RegularTip, false, &seq, None, Some(&rs)).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.status,
            c.quantization_params,
            c.tile_info,
            i.allow_df_sub_pu,
            i.apply_deblocking_filter_tip,
            i.tip_film_grain.unwrap().apply_grain,
            n
        ),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            None,
            None,
            Some(false),
            Some(false),
            false,
            32
        )
    );
}

#[test]
fn frame_header_core_inter_shared_tail_reads_inter_arms_with_asymmetric_values() {
    let mut seq = minimal_inter_seq_64();
    seq.film_grain_params_present = Some(true);
    let data = bits_bytes(|b| {
        minimal_inter_control_prefix(b);
        minimal_inter_shared_tail_before_lr(b);
        tbits! { b; raw("111"), f(2, 2), bit(1), f(5, 3), f(0x1234, 16) }
    });
    let rs = one_valid_ref_64();
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::RegularTileGroup,
        false,
        &seq,
        None,
        Some(&rs),
    )
    .unwrap();
    let tail = core.inter_tail.as_ref().unwrap();
    assert_eq!(
        (
            core.status,
            core.quantization_params.unwrap().base_q_idx,
            tail.tx_mode,
            tail.reference_select,
            tail.skip_mode_present,
            tail.allow_bawp,
        ),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            90,
            TxMode::Select,
            true,
            true,
            false
        )
    );
    assert_eq!(
        (
            tail.allow_warpmv_mode,
            tail.reduced_tx_set,
            tail.global_motion.use_global_motion,
            tail.film_grain.apply_grain,
            tail.film_grain.fgm_id,
            tail.film_grain.grain_seed,
        ),
        (false, 2, false, true, Some(5), Some(0x1234))
    );
}

#[test]
fn frame_header_core_inter_missing_lr_reference_taps_is_a_coverage_stop() {
    let mut seq = minimal_inter_seq_64();
    let flt = seq.filter.as_mut().unwrap();
    (
        flt.enable_restoration,
        flt.lr_pc_wiener_disabled,
        flt.lr_uv_pc_wiener_disabled,
    ) = (true, true, true);
    let data = bits_bytes(|b| {
        minimal_inter_control_prefix(b);
        minimal_inter_shared_tail_before_lr(b);
        tbits! { b; ns(1, 2), raw("10"), f(0, 3), ns(0, 2), ns(0, 2), raw("11") }
    });
    let mut rs = one_valid_ref_64();
    rs.slots[0]
        .facts_mut()
        .unwrap()
        .lr_frame_filter_class_counts = [1, 0, 0];
    rs.lr_frame_filter_taps = Some(std::sync::Arc::from(vec![
        crate::headers::frame::restoration::SlotFrameFilterTaps::default();
        NUM_REF_FRAMES
    ]));
    let (core, _) = parse_body_with_ref(
        &data,
        ObuType::RegularTileGroup,
        false,
        &seq,
        None,
        Some(&rs),
    )
    .unwrap();
    assert_eq!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: "lr_temporal_reference_filter_match",
        }
    );
    assert!(!core.status.is_truncated_in_modeled_region());
    assert!(
        core.quantization_params.is_some()
            && core.deblocking_filter_params.is_some()
            && core.lr_params.is_none()
    );
}

#[test]
fn frame_header_core_inter_shared_tail_segmentation_on_stops_unmodeled() {
    let mut seq = minimal_inter_seq_64();
    seq.inter.as_mut().unwrap().explicit_ref_frame_map = true;
    let data = bits_bytes(|b| {
        tbits! { b; uvlc(0), uvlc(0), raw("110"), f(1, 4), raw("00"), f(0, 8), bit(1), f(1, 3), f(0, 3), raw("000010"), f(90, 8), bit(1), f(0, 8) }
    });
    let (core, _) = parse_body(&data, ObuType::RegularTileGroup, false, &seq).unwrap();
    assert!(
        matches!(
            core.status,
            FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
        ) && !core.status.is_truncated_in_modeled_region()
    );
    assert_eq!(
        (core.inter.as_ref().unwrap().stop, core.inter_tail.is_none()),
        (Some(InterStop::ReachedSharedTail), true)
    );
}

#[test]
fn frame_header_core_inter_mfh_ccso_and_eof_cases() {
    let seq = minimal_inter_seq_64();
    let mut rec = mfh_record(None, Some(mfh_seg_3_7()));
    rec.mfh_deblocking_filter_update = true;
    rec.mfh_apply_deblocking_filter = [true, false, true, true];
    let d_mfh = bits_bytes(|b| {
        tbits! { b; uvlc(1), raw("111"), f(1, 4), raw("00"), f(0, 8), raw("1000010"), f(90, 8), raw("1000000111"), f(2, 2), bit(0) }
    });
    let rs_q = ref_with_slot(0, 64, 64, 0, 90);
    let (c, _) = parse_body_with_ref(
        &d_mfh,
        ObuType::RegularTileGroup,
        false,
        &seq,
        Some(&rec),
        Some(&rs_q),
    )
    .unwrap();
    let seg = c.segmentation_params.unwrap();
    assert_eq!(
        (
            c.status,
            seg.segmentation_enabled,
            seg.segmentation_update_map,
            seg.segmentation_temporal_update,
            seg.features[3][0].enabled,
            seg.features[3][0].data
        ),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            true,
            true,
            false,
            true,
            7
        )
    );
    assert_eq!(
        c.deblocking_filter_params.unwrap().apply_deblocking_filter,
        [true, false, true, true]
    );
    assert!(c.inter_tail.is_some());

    let d_no_mfh = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("111"), f(1, 4), raw("00"), f(0, 8), raw("1000010"), f(90, 8), bit(1) },
    );
    let rs = one_valid_ref_64();
    let (c, _) = parse_body_with_ref(
        &d_no_mfh,
        ObuType::RegularTileGroup,
        false,
        &seq,
        None,
        Some(&rs),
    )
    .unwrap();
    assert!(matches!(
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
    assert_eq!(
        (
            c.inter.as_ref().unwrap().stop,
            c.segmentation_params,
            c.deblocking_filter_params,
            c.inter_tail.is_none()
        ),
        (Some(InterStop::ReachedSharedTail), None, None, true)
    );

    let mut seq_ccso = minimal_inter_seq_64();
    seq_ccso.filter.as_mut().unwrap().enable_ccso = true;
    let d_ccso = bits_bytes(|b| {
        minimal_inter_control_prefix(b);
        b.f(0, 16);
    });
    let (c, _) = parse_body_with_ref(
        &d_ccso,
        ObuType::RegularTileGroup,
        false,
        &seq_ccso,
        None,
        Some(&rs),
    )
    .unwrap();
    assert_eq!(
        (c.status, c.inter.as_ref().unwrap().stop),
        (
            FrameHeaderParseStatus::InterHeaderComplete,
            Some(InterStop::ReachedSharedTail)
        )
    );
    assert!(
        c.quantization_params.is_some()
            && c.setup_qm_params.is_some()
            && c.ccso_params.is_some()
            && c.inter_tail.is_some()
    );

    let mut seq_exp = base_seq();
    seq_exp.inter.as_mut().unwrap().explicit_ref_frame_map = true;
    let d_eof = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(7, 4), raw("00"), f(0, 8), bit(1), f(2, 3) },
    );
    assert_eq!(d_eof.len(), 3);
    let (c, _) = parse_body(&d_eof, ObuType::RegularTileGroup, true, &seq_exp).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert!(
        c.status == FrameHeaderParseStatus::StoppedInsideInterControl
            && c.status.is_truncated_in_modeled_region()
    );
    assert_eq!(
        (
            c.frame_type,
            c.immediate_output_frame,
            c.order_hint_lsb,
            i.explicit_ref_frame_map,
            i.num_total_refs,
            i.ref_frame_idx.is_empty()
        ),
        (
            Some(FrameType::Inter),
            Some(false),
            Some(7),
            Some(true),
            Some(2),
            true
        )
    );
}

#[test]
fn frame_header_core_ras_with_unknown_reference_state_stops_after_long_term_ids() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().long_term_frame_id_bits = 4;
    let data = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(2, 3), f(5, 4), f(9, 4), raw("00"), f(3, 4) },
    );
    let (core, _) = parse_body(&data, ObuType::RasFrame, true, &seq).unwrap();
    assert_eq!(
        (
            core.frame_type,
            core.frame_is_intra,
            core.order_hint_lsb,
            core.frame_size_override_flag,
            core.forbidden_ref_long_term_id,
            core.inter.as_ref().unwrap().stop
        ),
        (
            Some(FrameType::Switch),
            Some(false),
            Some(3),
            Some(true),
            false,
            Some(InterStop::UnmodeledDerivation)
        )
    );
    assert!(matches!(
        core.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}

#[test]
fn frame_header_core_eof_in_ref_long_term_id_loop() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().long_term_frame_id_bits = 4;
    let data = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(7, 3) });
    assert!(matches!(
        parse_body(&data, ObuType::RasFrame, true, &seq),
        Err(Error::UnexpectedEof { .. })
    ));
}

#[test]
fn frame_header_core_long_term_id_and_olk_cases() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().long_term_frame_id_bits = 4;
    let d_forb = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(1, 3), f(15, 4) });
    assert!(
        parse_body(&d_forb, ObuType::RasFrame, true, &seq)
            .unwrap()
            .0
            .forbidden_ref_long_term_id
    );

    let d_olk = bits_bytes(|b| {
        tbits! { b; uvlc(0), uvlc(0), f(1, 4), f(1, 3), f(3, 4), raw("00"), f(2, 4), f(5, 8), raw("00100"), f(45, 8), raw("000000"), f(0, 2) }
    });
    let (c, _) = parse_body(&d_olk, ObuType::OpenLoopKey, true, &seq).unwrap();
    assert_eq!(
        (
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.implicit_output_frame,
            c.order_hint_lsb
        ),
        (
            Some(FrameType::Key),
            Some(true),
            Some(false),
            Some(false),
            Some(2)
        )
    );
    assert_eq!(
        (
            c.refresh_frame_flags,
            c.frame_size,
            c.status,
            c.intra_tail.is_some()
        ),
        (
            Some(5),
            Some(FrameSize::new(4096, 2304)),
            FrameHeaderParseStatus::IntraHeaderComplete,
            true
        )
    );
}

#[test]
fn display_order_hint_extends_past_the_coded_lsb_window() {
    let mut seq = base_seq();
    seq.inter.as_mut().unwrap().order_hint_bits = 7;
    for (immediate, expected) in [(true, 136), (false, 8)] {
        let mut rs = ReferenceHeaderState::empty(1);
        let mut f = RefSlotFacts::minimal(64, 64, 118);
        f.immediate_output_frame = immediate;
        rs.slots[0] = RefSlotState::Valid(f);
        assert_eq!(
            get_disp_order_hint(
                ObuType::RegularTileGroup,
                Some(FrameType::Inter),
                None,
                8,
                &seq,
                Some(&rs),
                FrameLayerIds::BASE,
            ),
            Some(expected)
        );
    }
}

mod tail;
