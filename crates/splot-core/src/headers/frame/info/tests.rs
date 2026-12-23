// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::error::Error;
use crate::headers::frame::filtering::InterpolationFilter;
use crate::headers::frame::inter::{InterStop, MvPrecision};
use crate::headers::frame::ref_state::{RefSlotFacts, RefSlotState, ReferenceHeaderState};
use crate::headers::frame::restoration::FrameRestorationType;
use crate::headers::frame::tail::TxMode;
use crate::headers::sequence::MAX_REF_FRAMES;
use crate::hls::MfhFrameSize;
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use crate::span::ByteOffset;
use crate::test_bits::{Bits, bits_bytes, tbits};
fn base_seq() -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(4096, 2304).unwrap();
    let ic = &mut seq.inter;
    (ic.order_hint_bits, ic.num_ref_frames) = (4, 8);
    seq
}
fn single_pic_seq() -> SequenceHeader {
    let mut seq = base_seq();
    seq.general.single_picture_header_flag = true;
    seq
}
fn ref_with_slot(slot: usize, w: u32, h: u32, oh: u32, q: u32) -> ReferenceHeaderState {
    let mut rs = ReferenceHeaderState::empty(MAX_REF_FRAMES);
    let mut f = RefSlotFacts::minimal(w, h, oh);
    f.base_q_idx = q;
    rs.slots[slot] = RefSlotState::Valid(f);
    rs
}
fn parse_body_with_ref(
    data: &[u8],
    obu: ObuType,
    first: bool,
    seq: &SequenceHeader,
    mfh: Option<&MultiFrameHeaderRecord>,
    rs: Option<&ReferenceHeaderState>,
) -> Result<(FrameHeaderCore, u64)> {
    let mut r = BitReader::new(data, ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut r, obu, Some(first))?;
    let mut core = init_core_from_prefix(&prefix, obu, first);
    parse_core_body(&mut r, &mut core, seq, mfh, rs)?;
    Ok((core, r.consumed_bits()))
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
fn mfh_size_1080p() -> MfhFrameSize {
    MfhFrameSize {
        width_bits: 12,
        height_bits: 12,
        width_minus_1: 1919,
        height_minus_1: 1079,
    }
}
fn mfh_record(mfh_frame_size: Option<MfhFrameSize>, with_seg: bool) -> MultiFrameHeaderRecord {
    let mut rec = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), SequenceHeaderId::ZERO);
    rec.mfh_frame_size = mfh_frame_size;
    if with_seg {
        let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
        features[3][0] = SegmentFeature {
            enabled: true,
            data: 7,
        };
        (
            rec.mfh_seg_info_present_flag,
            rec.mfh_ext_seg_flag,
            rec.mfh_allow_seg_info_change,
        ) = (true, Some(false), Some(false));
        rec.mfh_segment_info = Some(SegmentInfo {
            num_segments: 8,
            features,
        });
    }
    rec
}
fn byte_aligned_filter_seq() -> SequenceHeader {
    let mut seq = base_seq();
    seq.inter.order_hint_bits = 5;
    seq
}
fn intra_body_up_to_filter_cluster() -> Bits {
    let mut b = Bits::default();
    tbits! { b; uvlc(0), uvlc(0), raw("001"), f(5, 5), f(15, 12), f(15, 12), raw("001"), f(90, 8), raw("000") }
    b
}
fn check_filter_eof(
    seq: &SequenceHeader,
    extra: &str,
    trunc: usize,
    exp_df: bool,
    exp_gdf_false: bool,
    exp_lr: bool,
) -> FrameHeaderCore {
    let mut b = intra_body_up_to_filter_cluster();
    assert_eq!(b.bit_len(), 48);
    b.raw(extra);
    let mut data = b.into_bytes();
    data.truncate(trunc);
    let (c, _) = parse_body(&data, ObuType::ClosedLoopKey, true, seq).unwrap();
    assert_eq!(c.status, FrameHeaderParseStatus::StoppedInsideFilterParams);
    assert_eq!(
        (
            c.frame_size,
            c.immediate_output_frame,
            c.implicit_output_frame
        ),
        (Some(FrameSize::new(16, 16)), Some(false), Some(false))
    );
    assert!(c.quantization_params.is_some() && c.tile_info.is_some());
    assert_eq!(
        (c.deblocking_filter_params.is_some(), c.lr_params.is_some()),
        (exp_df, exp_lr)
    );
    assert_eq!(
        c.gdf_params.as_ref().map(|g| g.gdf_frame_enable),
        exp_gdf_false.then_some(false)
    );
    c
}
#[test]
fn frame_header_core_reads_direct_sequence_reference() {
    let (c, n) = run_clk(&base_seq(), |b| {
        tbits! { b; uvlc(0), uvlc(1), raw("001"), f(5, 4), f(1919, 12), f(1079, 12), raw("00100"), f(90, 8), raw("000000"), f(0, 2) }
    });
    assert_eq!(c.status, FrameHeaderParseStatus::IntraHeaderComplete);
    assert!(c.cur_mfh_id.is_zero());
    assert_eq!(
        (
            c.seq_header_id_in_frame_header,
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.implicit_output_frame,
            c.order_hint_lsb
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
            c.refresh_frame_flags,
            c.frame_size,
            c.allow_screen_content_tools,
            c.allow_intrabc,
            c.disable_cdf_update
        ),
        (
            Some(0xff),
            Some(FrameSize::new(1920, 1080)),
            Some(false),
            Some(false),
            Some(false)
        )
    );
    let t = c.tile_info.as_ref().unwrap();
    assert_eq!(
        (
            t.tile_cols,
            t.tile_rows,
            t.context_update_tile_id,
            t.tile_size_bytes
        ),
        (1, 1, 0, None)
    );
    assert_eq!(c.quantization_params.unwrap().base_q_idx, 90);
    assert!(
        !c.segmentation_params.unwrap().segmentation_enabled
            && !c.setup_qm_params.unwrap().using_qmatrix
            && !c.delta_q_params.unwrap().delta_q_present
    );
    let ll = c.lossless_info.unwrap();
    assert!(
        !ll.coded_lossless && !ll.has_lossless_segment && !ll.allow_tcq && !ll.allow_parity_hiding
    );
    assert_eq!(
        c.deblocking_filter_params.unwrap().apply_deblocking_filter,
        [false; 4]
    );
    assert!(!c.gdf_params.unwrap().gdf_frame_enable && !c.cdef_params.unwrap().cdef_frame_enable);
    let tail = c.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            c.film_grain.unwrap().apply_grain,
            n
        ),
        (TxMode::Largest, 0, false, 56)
    );
}
#[test]
fn frame_header_core_mfh_deblocking_update_copies_apply_no_apply_bits() {
    let mut rec = mfh_record(Some(mfh_size_1080p()), false);
    rec.mfh_deblocking_filter_update = true;
    rec.mfh_apply_deblocking_filter = [true, false, true, true];
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(70, 8), raw("0000000"), f(0, 2) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    let df = c.deblocking_filter_params.unwrap();
    assert_eq!(
        (
            df.apply_deblocking_filter,
            df.df_delta_q,
            c.status,
            c.intra_tail.is_some()
        ),
        (
            [true, false, true, true],
            [0; 4],
            FrameHeaderParseStatus::IntraHeaderComplete,
            true
        )
    );
}
#[test]
fn frame_header_core_eof_inside_deblocking_filter_params_preserves_facts() {
    assert_eq!(
        check_filter_eof(&byte_aligned_filter_seq(), "0", 6, false, false, false).cdef_params,
        None
    );
}
#[test]
fn frame_header_core_eof_inside_gdf_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.enable_gdf = true;
    assert_eq!(
        check_filter_eof(&seq, "111100001", 7, true, false, false).cdef_params,
        None
    );
}
#[test]
fn frame_header_core_eof_inside_cdef_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.enable_cdef = true;
    assert_eq!(
        check_filter_eof(&seq, "111100001", 7, true, true, false).cdef_params,
        None
    );
}
#[test]
fn frame_header_core_intra_tail_parses_lr_ccso_and_tail_to_completion() {
    let mut seq = byte_aligned_filter_seq();
    let flt = &mut seq.filter;
    (
        flt.enable_restoration,
        flt.lr_uv_pc_wiener_disabled,
        flt.enable_ccso,
    ) = (true, true, true);
    let mut b = intra_body_up_to_filter_cluster();
    tbits! { b; raw("00"), ns(0, 4), ns(0, 2), ns(0, 2), raw("10001"), f(3, 2) }
    let (c, _) = parse_body(&b.into_bytes(), ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(c.status, FrameHeaderParseStatus::IntraHeaderComplete);
    let lr = c.lr_params.as_ref().unwrap();
    assert!(
        !lr.uses_lr
            && lr.planes.len() == 3
            && lr
                .planes
                .iter()
                .all(|p| p.restoration_type == FrameRestorationType::None)
    );
    let ccso = c.ccso_params.as_ref().unwrap();
    assert_eq!((ccso.ccso_frame_flag, ccso.planes.len()), (Some(true), 3));
    assert!(ccso.planes.iter().all(|p| !p.ccso_planes));
    let tail = c.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            tail.reference_select,
            tail.skip_mode_present,
            tail.allow_bawp,
            tail.use_global_motion,
            c.film_grain.unwrap().apply_grain
        ),
        (TxMode::Select, 3, false, false, false, false, false)
    );
}
#[test]
fn frame_header_core_frame_filters_on_parses_wienerns_bank() {
    let mut seq = byte_aligned_filter_seq();
    let flt = &mut seq.filter;
    (
        flt.enable_restoration,
        flt.lr_pc_wiener_disabled,
        flt.lr_uv_pc_wiener_disabled,
        flt.enable_ccso,
    ) = (true, true, true, true);
    let mut b = intra_body_up_to_filter_cluster();
    tbits! { b; raw("00"), ns(1, 2), bit(1), f(1, 3), ns(0, 2), ns(0, 2), raw("101110001"), f(3, 2) }
    let (c, _) = parse_body(&b.into_bytes(), ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(
        (c.status, c.frame_size),
        (
            FrameHeaderParseStatus::IntraHeaderComplete,
            Some(FrameSize::new(16, 16))
        )
    );
    let lr = c.lr_params.as_ref().unwrap();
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
    assert!(bank.classes.iter().all(|cl| cl.merged));
    assert_eq!(
        (lr.planes[1].restoration_type, lr.planes[1].frame_filters_on),
        (FrameRestorationType::None, false)
    );
    assert!(
        c.deblocking_filter_params.is_some() && c.ccso_params.is_some() && c.intra_tail.is_some()
    );
}
#[test]
fn frame_header_core_eof_inside_ccso_params_preserves_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.enable_ccso = true;
    assert_eq!(
        check_filter_eof(&seq, "111100001", 7, true, true, true).ccso_params,
        None
    );
}
#[test]
fn frame_header_core_eof_inside_intra_tail_preserves_cluster_facts() {
    let mut seq = byte_aligned_filter_seq();
    seq.filter.enable_ccso = true;
    let mut b = intra_body_up_to_filter_cluster();
    b.raw("00100000");
    let keep = b.bit_len() / 8;
    let mut data = b.into_bytes();
    data.truncate(keep);
    let (c, _) = parse_body(&data, ObuType::ClosedLoopKey, true, &seq).unwrap();
    assert_eq!(
        (c.status, c.frame_size, c.intra_tail),
        (
            FrameHeaderParseStatus::StoppedInsideIntraTail,
            Some(FrameSize::new(16, 16)),
            None
        )
    );
    assert!(
        c.deblocking_filter_params.is_some() && c.lr_params.is_some() && c.ccso_params.is_some()
    );
}
#[test]
fn frame_header_core_intra_tail_with_grain_present_reads_id_and_seed() {
    let mut seq = base_seq();
    seq.film_grain_params_present = Some(true);
    let (c, _) = run_clk(&seq, |b| {
        tbits! { b; uvlc(0), uvlc(0), raw("10"), f(3, 4), raw("00100"), f(90, 8), raw("000001"), f(1, 2), bit(1), f(4, 3), f(0xC0DE, 16) }
    });
    let t = c.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            c.immediate_output_frame,
            c.status,
            t.tx_mode,
            t.reduced_tx_set,
            c.film_grain.unwrap().apply_grain,
            c.film_grain.unwrap().fgm_id,
            c.film_grain.unwrap().grain_seed
        ),
        (
            Some(true),
            FrameHeaderParseStatus::IntraHeaderComplete,
            TxMode::Select,
            1,
            true,
            Some(4),
            Some(0xC0DE)
        )
    );
}
#[test]
fn frame_header_core_intra_unknown_grain_flag_parses_control_region_then_stops() {
    let mut seq = base_seq();
    seq.film_grain_params_present = None;
    let (c, _) = run_clk(
        &seq,
        |b| tbits! { b; uvlc(0), uvlc(0), raw("10"), f(3, 4), raw("00100"), f(90, 8), raw("00000") },
    );
    assert_eq!(
        (
            c.immediate_output_frame,
            c.order_hint_lsb,
            c.frame_size,
            c.intra_tail
        ),
        (Some(true), Some(3), Some(FrameSize::new(4096, 2304)), None)
    );
    assert!(c.quantization_params.is_some() && c.deblocking_filter_params.is_some());
    assert!(
        matches!(
            c.status,
            FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
        ) && !c.status.is_truncated_in_modeled_region()
    );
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
    let c = parse_sef(
        None,
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), bit(0), f(11, 4) },
    );
    assert_eq!(
        (
            c.show_existing_frame,
            c.frame_to_show_map_idx,
            c.derive_sef_order_hint,
            c.order_hint_lsb,
            c.refresh_frame_flags,
            c.film_grain,
            c.sef_trailing_bits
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
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}
#[test]
fn frame_header_core_sef_with_grain_reads_apply_grain_then_completes() {
    let c = parse_sef(
        Some(true),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0x1357, 16), bit(1) },
    );
    let fg = c.film_grain.unwrap();
    assert_eq!(
        (
            c.show_existing_frame,
            c.derive_sef_order_hint,
            c.status,
            c.sef_trailing_bits,
            fg.apply_grain,
            fg.fgm_id,
            fg.grain_seed
        ),
        (
            Some(true),
            Some(true),
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            Some(SefTrailingBits::Valid),
            true,
            Some(2),
            Some(0x1357)
        )
    );
}
#[test]
fn frame_header_core_sef_eof_inside_film_grain_preserves_facts() {
    let c = parse_sef(
        Some(true),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0, 8) },
    );
    assert_eq!(
        (
            c.show_existing_frame,
            c.frame_to_show_map_idx,
            c.status,
            c.film_grain,
            c.sef_trailing_bits
        ),
        (
            Some(true),
            Some(6),
            FrameHeaderParseStatus::StoppedInsideShowExistingFrame,
            None,
            None
        )
    );
    assert!(c.status.is_truncated_in_modeled_region());
}
#[test]
fn frame_header_core_sef_nonzero_bits_after_fields_flag_trailing_bits() {
    let c = parse_sef(
        Some(false),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("10"), f(0b1011, 4) },
    );
    assert_eq!(
        (c.show_existing_frame, c.status, c.sef_trailing_bits),
        (
            Some(true),
            FrameHeaderParseStatus::ShowExistingFrameComplete,
            Some(SefTrailingBits::MissingOneBit)
        )
    );
}
#[test]
fn frame_header_core_sef_grain_seed_short_one_bit_eats_trailing_marker() {
    let c = parse_sef(
        Some(true),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), raw("11"), f(2, 3), f(0, 15), bit(1) },
    );
    assert_eq!(
        (c.status, c.film_grain.unwrap().grain_seed),
        (FrameHeaderParseStatus::ShowExistingFrameComplete, Some(1))
    );
    assert!(matches!(
        c.sef_trailing_bits,
        Some(SefTrailingBits::MissingOneBit | SefTrailingBits::Empty)
    ));
}
#[test]
fn frame_header_core_unresolvable_mfh_default_size_stays_unsupported() {
    let (c, _) = run_clk(
        &base_seq(),
        |b| tbits! { b; uvlc(2), raw("000"), f(7, 4), raw("00") },
    );
    assert_eq!(
        (
            c.cur_mfh_id.get(),
            c.seq_header_id_in_frame_header,
            c.order_hint_lsb,
            c.frame_size,
            c.status,
            c.tile_info,
            c.quantization_params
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
            None
        )
    );
}
#[test]
fn frame_header_core_unresolvable_mfh_with_explicit_size_stops_before_segmentation() {
    let (c, n) = run_clk(
        &base_seq(),
        |b| tbits! { b; uvlc(1), raw("001"), f(7, 4), f(1919, 12), f(1079, 12), raw("00100"), f(70, 8) },
    );
    assert_eq!(
        (
            c.cur_mfh_id.get(),
            c.frame_size,
            c.frame_size_override_flag,
            c.tile_info.as_ref().unwrap().tile_cols,
            c.quantization_params.unwrap().base_q_idx
        ),
        (1, Some(FrameSize::new(1920, 1080)), Some(true), 1, 70)
    );
    assert_eq!(
        (c.segmentation_params, c.setup_qm_params, c.status, n),
        (
            None,
            None,
            FrameHeaderParseStatus::UnsupportedUntilFeature {
                feature_id: "AV2-5.18.2-FRAME-HEADER-INFO"
            },
            47
        )
    );
}
#[test]
fn frame_header_core_mfh_default_dims_parse_through_tile_info() {
    let rec = mfh_record(Some(mfh_size_1080p()), false);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(70, 8), raw("000000"), f(0, 2) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    assert_eq!(
        (
            c.cur_mfh_id.get(),
            c.frame_size,
            c.frame_size_override_flag,
            c.tile_info.as_ref().unwrap().tile_cols,
            c.quantization_params.unwrap().base_q_idx,
            c.segmentation_params.unwrap().segmentation_enabled,
            c.status
        ),
        (
            1,
            Some(FrameSize::new(1920, 1080)),
            Some(false),
            1,
            70,
            false,
            FrameHeaderParseStatus::IntraHeaderComplete
        )
    );
}
#[test]
fn frame_header_core_mfh_omitted_size_infers_sequence_maxima() {
    let rec = mfh_record(None, false);
    assert_eq!(rec.default_dims(&base_seq()), (4096, 2304));
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("000"), f(7, 4), raw("00100"), f(0, 8), raw("00"), f(0, 2) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    let t = c.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            c.frame_size,
            c.lossless_info.as_ref().unwrap().coded_lossless,
            c.deblocking_filter_params.unwrap().apply_deblocking_filter,
            c.status,
            t.tx_mode,
            t.reduced_tx_set
        ),
        (
            Some(FrameSize::new(4096, 2304)),
            true,
            [false; 4],
            FrameHeaderParseStatus::IntraHeaderComplete,
            TxMode::Only4x4,
            0
        )
    );
}
#[test]
fn frame_header_core_mfh_segmentation_arm_reuses_mfh_feature_data() {
    let rec = mfh_record(None, true);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("001"), f(7, 4), f(1919, 12), f(1079, 12), raw("00100"), f(70, 8), raw("100000"), f(0, 2) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::ClosedLoopKey,
        true,
        &base_seq(),
        Some(&rec),
        None,
    )
    .unwrap();
    let seg = c.segmentation_params.unwrap();
    assert_eq!(
        (
            seg.segmentation_enabled,
            seg.reuse_seg_info,
            seg.features[3][0].enabled,
            seg.features[3][0].data,
            seg.last_active_seg_id,
            c.status,
            c.intra_tail.is_some()
        ),
        (
            true,
            true,
            true,
            7,
            3,
            FrameHeaderParseStatus::IntraHeaderComplete,
            true
        )
    );
}
#[test]
fn frame_header_core_intra_tail_parses_full_structure_cluster() {
    let mut seq = base_seq();
    let tq = &mut seq.transform_quant_entropy;
    (tq.choose_tcq_per_frame, tq.enable_parity_hiding) = (true, true);
    let flt = &mut seq.filter;
    (flt.enable_gdf, flt.enable_cdef) = (true, true);
    let (c, n) = run_clk(&seq, |b| {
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
        (c.status, n),
        (FrameHeaderParseStatus::IntraHeaderComplete, 132)
    );
    let t = c.tile_info.as_ref().unwrap();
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
    for (tile_col, tile_row, sb_units, intra, log2) in [
        (64, 128, false, true, 8),
        (32, 64, false, true, 7),
        (64, 16, false, true, 6),
        (16, 16, true, true, 7),
        (16, 16, true, false, 8),
    ] {
        let (mut c, mut seq) = (c.clone(), seq.clone());
        c.frame_is_intra = Some(intra);
        let t = c.tile_info.as_mut().unwrap();
        t.mi_col_starts[1] = tile_col;
        t.mi_row_starts = crate::tile::InlineVec::from_array(0, [0, tile_row, 270]);
        t.tile_rows = 2;
        seq.filter.ccso_unit_matches_sb_size = sb_units;
        seq.partition.use_256x256_superblock = true;
        assert_eq!(c.ccso_luma_size_log2(&seq), Some(log2));
    }
    assert_eq!(c.quantization_params.unwrap().base_q_idx, 40);
    let seg = c.segmentation_params.unwrap();
    assert_eq!(
        (
            seg.segmentation_enabled,
            seg.segmentation_update_map,
            seg.segmentation_temporal_update
        ),
        (true, true, false)
    );
    let qm = c.setup_qm_params.unwrap();
    assert_eq!(
        (
            qm.using_qmatrix,
            qm.pic_qm_num_minus_1,
            qm.levels[0].qm_y,
            qm.levels[1].qm_y
        ),
        (true, 1, 3, 5)
    );
    assert!(!c.delta_q_params.unwrap().delta_q_present);
    let ll = c.lossless_info.unwrap();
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
    let df = c.deblocking_filter_params.unwrap();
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
    let gdf = c.gdf_params.unwrap();
    assert_eq!(
        (
            gdf.gdf_frame_enable,
            gdf.gdf_per_block,
            gdf.gdf_pic_qc_idx,
            gdf.gdf_pic_scale_idx
        ),
        (true, Some(false), Some(2), Some(3))
    );
    let cdef = c.cdef_params.unwrap();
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
    let (lr, ccso, tail) = (
        c.lr_params.as_ref().unwrap(),
        c.ccso_params.as_ref().unwrap(),
        c.intra_tail.as_ref().unwrap(),
    );
    assert!(
        !lr.uses_lr
            && lr.planes.is_empty()
            && ccso.ccso_frame_flag.is_none()
            && ccso.planes.is_empty()
    );
    assert_eq!(
        (
            tail.tx_mode,
            tail.reduced_tx_set,
            c.film_grain.unwrap().apply_grain
        ),
        (TxMode::Select, 2, false)
    );
}
#[test]
fn frame_header_core_intra_only_single_picture_and_eof_cases() {
    let eof = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("001"), f(5, 4), f(1919, 12), f(1079, 12), raw("00") },
    );
    assert!(matches!(
        parse_body(&eof, ObuType::ClosedLoopKey, true, &base_seq()),
        Err(Error::UnexpectedEof { .. })
    ));
    let io = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("0000"), f(3, 4), f(5, 8), raw("00100"), f(45, 8), raw("000000"), f(0, 2) },
    );
    let (c, _) = parse_body(&io, ObuType::RegularTileGroup, true, &base_seq()).unwrap();
    assert_eq!(
        (
            c.frame_type,
            c.frame_is_intra,
            c.refresh_frame_flags,
            c.frame_size,
            c.quantization_params.unwrap().base_q_idx,
            c.status,
            c.intra_tail.is_some()
        ),
        (
            Some(FrameType::IntraOnly),
            Some(true),
            Some(5),
            Some(FrameSize::new(4096, 2304)),
            45,
            FrameHeaderParseStatus::IntraHeaderComplete,
            true
        )
    );
    let (sp, _) = run_clk(
        &single_pic_seq(),
        |b| tbits! { b; uvlc(0), uvlc(0), f(9, 4), raw("00100"), f(45, 8), raw("000000"), f(1, 2) },
    );
    let t = sp.intra_tail.as_ref().unwrap();
    assert_eq!(
        (
            sp.show_existing_frame,
            sp.frame_type,
            sp.immediate_output_frame,
            sp.implicit_output_frame,
            sp.order_hint_lsb,
            sp.frame_size,
            sp.status,
            t.tx_mode,
            t.reduced_tx_set,
            sp.film_grain.unwrap().apply_grain
        ),
        (
            Some(false),
            Some(FrameType::Key),
            Some(true),
            Some(false),
            Some(9),
            Some(FrameSize::new(4096, 2304)),
            FrameHeaderParseStatus::IntraHeaderComplete,
            TxMode::Largest,
            1,
            false
        )
    );
}
#[test]
fn frame_header_core_single_picture_bridge_reads_prefix_then_bridge_return() {
    let d = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(31, 12), f(47, 12), bit(0) });
    let rs = ref_with_slot(5, 64, 64, 9, 21);
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::BridgeFrame,
        true,
        &single_pic_seq(),
        None,
        Some(&rs),
    )
    .unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.is_bridge,
            c.bridge_frame_ref_idx,
            c.show_existing_frame,
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.implicit_output_frame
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
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            i.num_total_refs,
            i.primary_ref_frame,
            c.refresh_frame_flags,
            c.frame_size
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
            c.allow_screen_content_tools,
            c.allow_intrabc,
            c.disable_cdf_update,
            c.quantization_params.map(|q| q.base_q_idx),
            i.stop,
            c.status
        ),
        (
            Some(false),
            Some(false),
            Some(true),
            Some(21),
            Some(InterStop::BruInactiveOrBridgeReturn),
            FrameHeaderParseStatus::InterHeaderComplete
        )
    );
    assert!(c.tile_info.is_some() && c.intra_tail.is_none());
}
#[test]
fn frame_header_core_single_picture_bridge_reads_scc_and_intrabc_conditionals() {
    let mut seq = single_pic_seq();
    seq.inter.enable_short_refresh_frame_flags = true;
    let scc = &mut seq.screen_content;
    (scc.seq_force_screen_content_tools, scc.seq_force_integer_mv) = (2, 2);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), raw("11"), f(5, 3), f(63, 12), f(63, 12), raw("11110") },
    );
    let (c, _) = parse_body(&d, ObuType::BridgeFrame, true, &seq).unwrap();
    let (i, ibc) = (c.inter.as_ref().unwrap(), c.intrabc.as_ref().unwrap());
    assert_eq!(
        (
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            c.allow_screen_content_tools,
            c.force_integer_mv,
            c.allow_intrabc,
            ibc.allow_global_intrabc,
            ibc.allow_local_intrabc,
            i.stop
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
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}
#[test]
fn frame_header_core_single_picture_bridge_eof_in_prefix_is_truncation() {
    let d = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(1) });
    let (c, _) = parse_body(&d, ObuType::BridgeFrame, true, &single_pic_seq()).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.status,
            i.bridge_frame_overwrite_flag,
            i.refresh_frame_flags,
            i.stop,
            c.frame_size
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
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(63, 12), f(63, 12), bit(0), f(5, 3), f(0xBEEF, 16) },
    );
    let rs = ref_with_slot(5, 64, 64, 0, 21);
    let (c, n) =
        parse_body_with_ref(&d, ObuType::BridgeFrame, true, &seq, None, Some(&rs)).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.is_bridge,
            i.refresh_frame_flags,
            i.stop,
            c.status,
            n,
            c.film_grain
        ),
        (
            true,
            Some(1 << 5),
            Some(InterStop::BruInactiveOrBridgeReturn),
            FrameHeaderParseStatus::InterHeaderComplete,
            49,
            Some(FilmGrainConfig {
                apply_grain: true,
                fgm_id: Some(5),
                grain_seed: Some(0xBEEF)
            })
        )
    );
}
#[test]
fn frame_header_core_bridge_and_sef_basic_cases() {
    let mut sp_fg = single_pic_seq();
    sp_fg.film_grain_params_present = Some(true);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(63, 12), f(63, 12), bit(0), f(5, 3) },
    );
    let (c, _) = parse_body(&d, ObuType::BridgeFrame, true, &sp_fg).unwrap();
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
            c.film_grain
        ),
        (Some(false), Some(1 << 5), None, None)
    );
    let rs1280 = ref_with_slot(5, 1280, 720, 0, 0);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(4), f(5, 3), bit(0), f(1919, 12), f(1079, 12), raw("100") },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::BridgeFrame,
        true,
        &base_seq(),
        None,
        Some(&rs1280),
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
    let d = bits_bytes(
        |b| tbits! { b; uvlc(4), f(5, 3), bit(1), f(0b1010_0101, 8), f(1919, 12), f(1079, 12), raw("100") },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::BridgeFrame,
        true,
        &base_seq(),
        None,
        Some(&rs1280),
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
    let d = bits_bytes(|b| tbits! { b; uvlc(4), f(5, 3), bit(0), f(1919, 12), f(1079, 12) });
    let (c, _) = parse_body_with_ref(
        &d,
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
            c.film_grain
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
            })
        )
    );
    let d = bits_bytes(|b| tbits! { b; uvlc(0), f(5, 3), bit(0), f(0b1111, 4) });
    let (c, _) = parse_body(&d, ObuType::BridgeFrame, true, &base_seq()).unwrap();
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
    let c = parse_sef(
        Some(false),
        |b| tbits! { b; uvlc(0), uvlc(0), f(6, 3), bit(0), f(11, 4), bit(1) },
    );
    assert_eq!(
        (
            c.show_existing_frame,
            c.frame_to_show_map_idx,
            c.order_hint_lsb,
            c.refresh_frame_flags,
            c.frame_type,
            c.status,
            c.sef_trailing_bits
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
            c.film_grain.unwrap().apply_grain,
            c.film_grain.unwrap().fgm_id
        ),
        (false, None)
    );
    let rs_sef = ref_with_slot(2, 64, 64, 7, 0);
    let d = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), f(2, 3), raw("11") });
    let (c, _) = parse_body_with_ref(
        &d,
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
            c.film_grain.is_some(),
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
    let d =
        bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(5, 4), raw("00"), f(0, 8) });
    let (c, _) = parse_body(&d, ObuType::RegularTileGroup, true, &base_seq()).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.order_hint_lsb,
            i.explicit_ref_frame_map,
            i.stop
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
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}
#[test]
fn frame_header_core_inter_explicit_map_reaches_shared_tail() {
    let mut seq = base_seq();
    let ic = &mut seq.inter;
    (ic.explicit_ref_frame_map, ic.enable_ref_frame_mvs) = (true, true);
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(7, 4), raw("00"), f(0, 8), bit(1), f(1, 3), f(2, 3), raw("000010") },
    );
    let (c, _) = parse_body(&d, ObuType::RegularTileGroup, true, &seq).unwrap();
    let i = c.inter.as_ref().unwrap();
    assert_eq!(
        (
            c.frame_type,
            i.explicit_ref_frame_map,
            i.num_total_refs,
            i.ref_frame_idx.as_slice(),
            i.frame_size,
            i.mv_precision
        ),
        (
            Some(FrameType::Inter),
            Some(true),
            Some(1),
            &[2u32][..],
            Some(FrameSize::new(4096, 2304)),
            Some(MvPrecision::HalfPel)
        )
    );
    assert_eq!(
        (
            i.interpolation_filter,
            i.disable_cdf_update,
            c.disable_cdf_update,
            i.stop,
            c.status
        ),
        (
            Some(InterpolationFilter::Switchable),
            Some(false),
            Some(false),
            Some(InterStop::ReachedSharedTail),
            FrameHeaderParseStatus::StoppedInsideInterControl
        )
    );
    assert!(c.status.is_truncated_in_modeled_region());
}
fn minimal_inter_seq_64() -> SequenceHeader {
    let mut seq = SequenceHeader::minimal_intra(64, 64).unwrap();
    let ic = &mut seq.inter;
    (
        ic.explicit_ref_frame_map,
        ic.enable_ref_frame_mvs,
        ic.enable_df_sub_pu,
    ) = (false, true, true);
    let tile = &mut seq.tile;
    (tile.seq_tile_info_present_flag, tile.allow_tile_info_change) = (true, Some(false));
    tile.params = Some(crate::tile::TileParams {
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
    let d = bits_bytes(minimal_inter_control_prefix);
    let mut rs = ReferenceHeaderState::empty(MAX_REF_FRAMES);
    for (slot, hint) in [(0, 127), (1, 126)] {
        let mut f = RefSlotFacts::minimal(64, 64, hint);
        f.base_q_idx = 40;
        (rs.slots[slot], rs.counters[slot]) = (RefSlotState::Valid(f), slot as u32);
    }
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::RegularTileGroup,
        false,
        &minimal_inter_seq_64(),
        None,
        Some(&rs),
    )
    .unwrap();
    assert_eq!((c.order_hint_lsb, c.order_hint), (Some(1), Some(129)));
    assert_eq!(c.inter.unwrap().ref_frame_idx, vec![0, 1]);
}
#[test]
fn frame_header_core_tip_output_cases() {
    let mut seq = SequenceHeader::minimal_intra(64, 64).unwrap();
    let ic = &mut seq.inter;
    (
        ic.explicit_ref_frame_map,
        ic.enable_ref_frame_mvs,
        ic.enable_tip,
        ic.enable_tip_output,
    ) = (true, true, true, true);
    (
        ic.enable_tip_hole_fill,
        ic.enable_tip_explicit_qp,
        ic.enable_tip_refinemv,
        ic.enable_opfl_refine,
        ic.enable_df_sub_pu,
    ) = (true, true, true, 1, true);
    seq.film_grain_params_present = Some(true);
    let mut rs = ref_with_slot(0, 64, 64, 2, 0);
    rs.slots[1] = RefSlotState::Valid(RefSlotFacts::minimal(64, 64, 6));
    let tip_prefix = |b: &mut Bits| tbits! { b; uvlc(0), uvlc(0), raw("10"), f(4, 4), bit(0), f(0, 8), bit(1), f(2, 3), f(0, 3), f(1, 3), raw("10011") };
    let d1 = bits_bytes(|b| {
        tip_prefix(b);
        tbits! { b; f(77, 8), raw("1110") }
    });
    let (c, n) =
        parse_body_with_ref(&d1, ObuType::RegularTip, false, &seq, None, Some(&rs)).unwrap();
    let (i, t) = (c.inter.as_ref().unwrap(), c.tile_info.as_ref().unwrap());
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
            c.film_grain.unwrap().apply_grain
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
        (i.stop, i.allow_df_sub_pu, c.film_grain, n),
        (Some(InterStop::TipAsOutputReturn), None, None, 32)
    );
    let ic2 = &mut seq.inter;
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
            c.film_grain.unwrap().apply_grain,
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
fn frame_header_core_inactive_bru_sized_by_invalid_reference_is_not_complete() {
    let mut seq = SequenceHeader::minimal_intra(64, 64).unwrap();
    (seq.inter.explicit_ref_frame_map, seq.inter.enable_bru) = (true, true);
    seq.film_grain_params_present = Some(false);
    let rs = ref_with_slot(0, 64, 64, 2, 21);
    for (sized_by, size) in [(0, Some(FrameSize::new(64, 64))), (2, None)] {
        let d = bits_bytes(
            |b| tbits! { b; uvlc(0), uvlc(0), raw("111"), f(4, 4), raw("00"), f(0, 8), bit(1), f(2, 3), f(sized_by, 3), f(0, 3), raw("1111") },
        );
        let obu = ObuType::RegularTileGroup;
        let (c, _) = parse_body_with_ref(&d, obu, false, &seq, None, Some(&rs)).unwrap();
        assert_eq!(
            (
                c.inter.unwrap().bru_inactive,
                c.frame_size,
                c.status == FrameHeaderParseStatus::InterHeaderComplete
            ),
            (Some(true), size, size.is_some())
        );
    }
}
#[test]
fn frame_header_core_inter_shared_tail_reads_inter_arms_with_asymmetric_values() {
    let mut seq = minimal_inter_seq_64();
    seq.film_grain_params_present = Some(true);
    let d = bits_bytes(|b| {
        minimal_inter_control_prefix(b);
        minimal_inter_shared_tail_before_lr(b);
        tbits! { b; raw("111"), f(2, 2), bit(1), f(5, 3), f(0x1234, 16) }
    });
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::RegularTileGroup,
        false,
        &seq,
        None,
        Some(&one_valid_ref_64()),
    )
    .unwrap();
    let t = c.inter_tail.as_ref().unwrap();
    assert_eq!(
        (
            c.status,
            c.quantization_params.unwrap().base_q_idx,
            t.tx_mode,
            t.reference_select,
            t.skip_mode_present,
            t.allow_bawp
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
            t.allow_warpmv_mode,
            t.reduced_tx_set,
            t.global_motion.use_global_motion,
            c.film_grain.unwrap().apply_grain,
            c.film_grain.unwrap().fgm_id,
            c.film_grain.unwrap().grain_seed
        ),
        (false, 2, false, true, Some(5), Some(0x1234))
    );
}
#[test]
fn frame_header_core_inter_missing_lr_reference_taps_is_a_coverage_stop() {
    let mut seq = minimal_inter_seq_64();
    let flt = &mut seq.filter;
    (
        flt.enable_restoration,
        flt.lr_pc_wiener_disabled,
        flt.lr_uv_pc_wiener_disabled,
    ) = (true, true, true);
    let d = bits_bytes(|b| {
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
        MAX_REF_FRAMES
    ]));
    let (c, _) =
        parse_body_with_ref(&d, ObuType::RegularTileGroup, false, &seq, None, Some(&rs)).unwrap();
    assert_eq!(
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature {
            feature_id: "lr_temporal_reference_filter_match"
        }
    );
    assert!(!c.status.is_truncated_in_modeled_region());
    assert!(
        c.quantization_params.is_some()
            && c.deblocking_filter_params.is_some()
            && c.lr_params.is_none()
    );
}
#[test]
fn frame_header_core_inter_shared_tail_segmentation_on_stops_unmodeled() {
    let mut seq = minimal_inter_seq_64();
    seq.inter.explicit_ref_frame_map = true;
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("110"), f(1, 4), raw("00"), f(0, 8), bit(1), f(1, 3), f(0, 3), raw("000010"), f(90, 8), bit(1), f(0, 8) },
    );
    let (c, _) = parse_body(&d, ObuType::RegularTileGroup, false, &seq).unwrap();
    assert!(
        matches!(
            c.status,
            FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
        ) && !c.status.is_truncated_in_modeled_region()
    );
    assert_eq!(
        (c.inter.as_ref().unwrap().stop, c.inter_tail.is_none()),
        (Some(InterStop::ReachedSharedTail), true)
    );
}
#[test]
fn frame_header_core_inter_mfh_ccso_and_eof_cases() {
    let seq = minimal_inter_seq_64();
    let mut rec = mfh_record(None, true);
    rec.mfh_deblocking_filter_update = true;
    rec.mfh_apply_deblocking_filter = [true, false, true, true];
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("111"), f(1, 4), raw("00"), f(0, 8), raw("1000010"), f(90, 8), raw("1000000111"), f(2, 2), bit(0) },
    );
    let (c, _) = parse_body_with_ref(
        &d,
        ObuType::RegularTileGroup,
        false,
        &seq,
        Some(&rec),
        Some(&ref_with_slot(0, 64, 64, 0, 90)),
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
    let d = bits_bytes(
        |b| tbits! { b; uvlc(1), raw("111"), f(1, 4), raw("00"), f(0, 8), raw("1000010"), f(90, 8), bit(1) },
    );
    let rs = one_valid_ref_64();
    let (c, _) =
        parse_body_with_ref(&d, ObuType::RegularTileGroup, false, &seq, None, Some(&rs)).unwrap();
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
    seq_ccso.filter.enable_ccso = true;
    let d = bits_bytes(|b| {
        minimal_inter_control_prefix(b);
        b.f(0, 16);
    });
    let (c, _) = parse_body_with_ref(
        &d,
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
    seq_exp.inter.explicit_ref_frame_map = true;
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), raw("1000"), f(7, 4), raw("00"), f(0, 8), bit(1), f(2, 3) },
    );
    assert_eq!(d.len(), 3);
    let (c, _) = parse_body(&d, ObuType::RegularTileGroup, true, &seq_exp).unwrap();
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
    seq.inter.long_term_frame_id_bits = 4;
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(2, 3), f(5, 4), f(9, 4), raw("00"), f(3, 4) },
    );
    let (c, _) = parse_body(&d, ObuType::RasFrame, true, &seq).unwrap();
    assert_eq!(
        (
            c.frame_type,
            c.frame_is_intra,
            c.order_hint_lsb,
            c.frame_size_override_flag,
            c.forbidden_ref_long_term_id,
            c.inter.as_ref().unwrap().stop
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
        c.status,
        FrameHeaderParseStatus::UnsupportedUntilFeature { .. }
    ));
}
#[test]
fn frame_header_core_eof_in_ref_long_term_id_loop() {
    let mut seq = base_seq();
    seq.inter.long_term_frame_id_bits = 4;
    let d = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(7, 3) });
    assert!(matches!(
        parse_body(&d, ObuType::RasFrame, true, &seq),
        Err(Error::UnexpectedEof { .. })
    ));
}
#[test]
fn frame_header_core_long_term_id_and_olk_cases() {
    let mut seq = base_seq();
    seq.inter.long_term_frame_id_bits = 4;
    let d = bits_bytes(|b| tbits! { b; uvlc(0), uvlc(0), bit(0), f(1, 3), f(15, 4) });
    assert!(
        parse_body(&d, ObuType::RasFrame, true, &seq)
            .unwrap()
            .0
            .forbidden_ref_long_term_id
    );
    let d = bits_bytes(
        |b| tbits! { b; uvlc(0), uvlc(0), f(1, 4), f(1, 3), f(3, 4), raw("00"), f(2, 4), f(5, 8), raw("00100"), f(45, 8), raw("000000"), f(0, 2) },
    );
    let (c, _) = parse_body(&d, ObuType::OpenLoopKey, true, &seq).unwrap();
    assert_eq!(
        (
            c.frame_type,
            c.frame_is_intra,
            c.immediate_output_frame,
            c.implicit_output_frame,
            c.order_hint_lsb,
            c.refresh_frame_flags,
            c.frame_size,
            c.status,
            c.intra_tail.is_some()
        ),
        (
            Some(FrameType::Key),
            Some(true),
            Some(false),
            Some(false),
            Some(2),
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
    seq.inter.order_hint_bits = 7;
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
                FrameLayerIds::BASE
            ),
            Some(expected)
        );
    }
}
mod tail;
