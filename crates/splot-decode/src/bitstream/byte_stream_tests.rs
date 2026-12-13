// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::DecodeUnsupportedReason;
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};

fn units(bytes: &[u8], options: &DecodeOptions) -> Result<(Vec<(u64, usize)>, usize)> {
    let mut source = ReaderUnits::new(bytes, options.limits());
    let mut buffers = Vec::new();
    let mut seen = Vec::new();
    while let Some(unit) = source.next_unit(&mut buffers)? {
        let mut obus = Vec::new();
        runtime_obus(unit_obus(unit.bytes.view()), &mut obus)?;
        seen.push((unit.bytes.view().base(), obus.len()));
    }
    Ok((seen, buffers.len()))
}

#[test]
fn ivf_records_are_read_one_at_a_time_and_share_reused_buffers() {
    let mut bytes = Vec::new();
    let header = IvfHeader::new(*b"AV02", 16, 16, 24, 1, 3);
    write_ivf_header(&mut bytes, &header).unwrap();
    write_ivf_frame(&mut bytes, 0, &[0x01, 0x08, 0x01, 0x04]).unwrap();
    write_ivf_frame(&mut bytes, 1, &[]).unwrap();
    write_ivf_frame(&mut bytes, 2, &[0x01, 0x10]).unwrap();
    let (seen, buffers) = units(&bytes, &DecodeOptions::default()).unwrap();
    assert_eq!(seen, [(44, 2), (72, 1)]);
    assert_eq!(buffers, 1);
}

#[test]
fn ivf_payload_storage_moves_through_the_pool_without_touching_a_live_unit() {
    let mut input = Vec::new();
    write_ivf_header(&mut input, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 2)).unwrap();
    write_ivf_frame(&mut input, 7, &[0x01, 0x08]).unwrap();
    write_ivf_frame(&mut input, 8, &[0x01, 0x04]).unwrap();
    let mut source = ReaderUnits::new(input.as_slice(), DecodeLimits::unlimited());
    let spare = Vec::with_capacity(64);
    let spare_ptr = spare.as_ptr();
    let mut buffers = vec![Arc::new(spare)];
    let first = source.next_unit(&mut buffers).unwrap().unwrap();
    let second = source.next_unit(&mut buffers).unwrap().unwrap();
    assert_eq!(first.bytes.view().bytes(), &[0x01, 0x08]);
    assert_eq!(second.bytes.view().bytes(), &[0x01, 0x04]);
    assert_eq!(second.bytes.view().bytes().as_ptr(), spare_ptr);
    assert_eq!(buffers.len(), 2);
}

#[test]
fn annex_b_input_splits_into_units_at_temporal_delimiters() {
    let delimiter = [0x01, 0x08];
    let padding = [0x01, 0x04];
    let bytes = [
        delimiter.as_slice(),
        &padding,
        &padding,
        &delimiter,
        &padding,
        &delimiter,
    ]
    .concat();
    let (seen, _) = units(&bytes, &DecodeOptions::default()).unwrap();
    assert_eq!(seen, [(0, 3), (6, 2), (10, 1)]);
}

#[test]
fn an_empty_annex_b_input_is_refused_and_an_empty_ivf_input_has_no_units() {
    let error = units(&[], &DecodeOptions::default()).unwrap_err();
    assert!(matches!(error, DecodeError::UnsupportedFeature { .. }));
    let mut ivf = Vec::new();
    write_ivf_header(&mut ivf, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 0)).unwrap();
    assert!(units(&ivf, &DecodeOptions::default()).unwrap().0.is_empty());
}

#[test]
fn input_limit_holds_for_the_bytes_read() {
    let mut ivf = Vec::new();
    write_ivf_header(&mut ivf, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 2)).unwrap();
    write_ivf_frame(&mut ivf, 0, &[0x01, 0x08, 0x01, 0x04]).unwrap();
    let annex_b = [0x01, 0x08, 0x05, 0x10];
    let options = DecodeOptions::new(
        DecodeLimits::unlimited().with_max_input_bytes(crate::DecodeLimitThreshold::Max(2)),
    );
    for bytes in [ivf.as_slice(), annex_b.as_slice()] {
        let error = units(bytes, &options).unwrap_err();
        assert!(matches!(
            error,
            DecodeError::Limit { source } if source.name() == DecodeLimitName::MaxInputBytes
        ));
    }
}

#[test]
fn raw_obu_limit_is_checked_before_parsing_next_obu() {
    let bytes = [0x01, 0x08, 0x05, 0x10];
    let options = DecodeOptions::new(
        DecodeLimits::unlimited().with_max_obus(crate::DecodeLimitThreshold::Max(1)),
    );
    let error = plan_byte_stream(&bytes, &options).unwrap_err();
    assert!(matches!(
        error,
        crate::DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxObus
    ));
    let bytes = [0x02, 0xD0, 0x03, 0x01, 0x08];
    let error = plan_byte_stream(&bytes, &options).unwrap_err();
    assert!(matches!(
        error,
        crate::DecodeError::UnsupportedStructure {
            unsupported
        } if unsupported.reason() == DecodeUnsupportedReason::InvalidLayerScope
    ));
}

#[test]
fn malformed_suffix_is_reported_after_unsupported_prefix() {
    for bytes in [[0x01, 0x14, 0x05, 0x10], [0x01, 0x1D, 0x05, 0x10]] {
        let error = plan_byte_stream(&bytes, &DecodeOptions::default()).unwrap_err();
        assert!(matches!(
            error,
            crate::DecodeError::MalformedSource {
                issue
            } if issue.kind() == crate::DecodeSourceIssueKind::AnnexBParseError
        ));
    }
}

#[test]
fn raw_frame_candidate_limit_is_checked_before_later_malformed_bytes() {
    let bytes = [0x01, 0x10, 0x01, 0x10, 0x05, 0x10];
    let options = DecodeOptions::new(
        DecodeLimits::unlimited().with_max_frames_to_decode(crate::DecodeLimitThreshold::Max(1)),
    );
    let error = plan_byte_stream(&bytes, &options).unwrap_err();
    assert!(matches!(
        error,
        crate::DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));
}

#[test]
fn raw_regular_tip_counts_toward_frame_candidate_limit() {
    let bytes = [0x01, 0x10, 0x01, 0x38];
    let options = DecodeOptions::new(
        DecodeLimits::unlimited().with_max_frames_to_decode(crate::DecodeLimitThreshold::Max(1)),
    );
    let error = plan_byte_stream(&bytes, &options).unwrap_err();
    assert!(matches!(
        error,
        crate::DecodeError::Limit {
            source
        } if source.name() == DecodeLimitName::MaxFramesToDecode
    ));
}

#[test]
fn fill_buffer_reuses_keyframe_slot_without_inflating_inter_buffers() {
    let keyframe_bytes = vec![0xAA; 512 * 1024];
    let inter_small = vec![0x11; 8 * 1024];
    let inter_medium = vec![0x22; 12 * 1024];
    let mut buffers = Vec::new();
    let keyframe = fill_buffer(&mut buffers, &keyframe_bytes);
    let keyframe_ptr = keyframe.as_ptr();
    let inter_a = fill_buffer(&mut buffers, &inter_small);
    let inter_b = fill_buffer(&mut buffers, &inter_small);
    let inter_c = fill_buffer(&mut buffers, &inter_small);
    drop(keyframe);
    drop(inter_a);
    let reused_inter = fill_buffer(&mut buffers, &inter_medium);
    assert_ne!(reused_inter.as_ptr(), keyframe_ptr);
    let next_keyframe = fill_buffer(&mut buffers, &keyframe_bytes);
    assert_eq!(next_keyframe.as_ptr(), keyframe_ptr);
    drop((inter_b, inter_c, reused_inter, next_keyframe));
    let large_slots = buffers
        .iter()
        .filter(|buf| buf.capacity() >= keyframe_bytes.len())
        .count();
    assert_eq!(large_slots, 1);
    let overlap_a = fill_buffer(&mut buffers, &keyframe_bytes);
    let overlap_b = fill_buffer(&mut buffers, &keyframe_bytes);
    drop((overlap_a, overlap_b));
    let _small = fill_buffer(&mut buffers, &inter_small);
    let retained_large = buffers
        .iter()
        .filter(|buf| buf.capacity() >= keyframe_bytes.len())
        .count();
    assert_eq!(retained_large, 1);
}

#[test]
fn two_slot_oversized_pool_trims_excess_on_small_fill() {
    let keyframe = vec![0xAA; 512 * 1024];
    let inter = vec![0x11; 8 * 1024];
    let mut buffers = Vec::new();
    let first = fill_buffer(&mut buffers, &keyframe);
    let second = fill_buffer(&mut buffers, &keyframe);
    assert_eq!(buffers.len(), 2);
    drop((first, second));
    let live_small = fill_buffer(&mut buffers, &inter);
    assert_eq!(
        buffers
            .iter()
            .filter(|buf| buf.capacity() >= keyframe.len())
            .count(),
        1
    );
    drop(live_small);
}

#[test]
fn reader_units_bounds_oversized_keyframe_buffers_during_inter_frames() {
    let keyframe = vec![0x01; 512 * 1024];
    let inter = vec![0x01; 128];
    let mut input = Vec::new();
    write_ivf_header(&mut input, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 7)).unwrap();
    write_ivf_frame(&mut input, 0, &keyframe).unwrap();
    write_ivf_frame(&mut input, 1, &keyframe).unwrap();
    write_ivf_frame(&mut input, 2, &inter).unwrap();
    write_ivf_frame(&mut input, 3, &inter).unwrap();
    write_ivf_frame(&mut input, 4, &keyframe).unwrap();
    write_ivf_frame(&mut input, 5, &inter).unwrap();
    write_ivf_frame(&mut input, 6, &inter).unwrap();
    let mut source = ReaderUnits::new(input.as_slice(), DecodeLimits::unlimited());
    let mut buffers = Vec::new();
    let mut previous = None;
    while let Some(unit) = source.next_unit(&mut buffers).unwrap() {
        drop(previous.replace(unit));
    }
    drop(previous);
    let retained_oversized = buffers
        .iter()
        .filter(|buf| buf.capacity() >= keyframe.len())
        .count();
    assert!(retained_oversized <= 1);
}

#[test]
fn idle_scratch_tracks_record_demand_and_releases_outliers_after_drain() {
    let keyframe = vec![0xAA; 512 * 1024];
    let mut scratch = InputScratch::default();
    let live_a = fill_buffer(&mut scratch.records, &keyframe);
    let live_b = fill_buffer(&mut scratch.records, &keyframe);
    assert_eq!(scratch.records.len(), 2);
    drop((live_a, live_b));
    scratch.last_record_bytes = keyframe.len();
    scratch.trim_idle();
    assert!(
        scratch
            .records
            .iter()
            .all(|buf| buf.capacity() >= keyframe.len())
    );
    scratch.last_record_bytes = 128;
    scratch.trim_idle();
    assert!(scratch.records.iter().all(|buf| buf.capacity() == 0));
}

#[test]
fn idle_scratch_discards_outlier_records_and_envelopes_but_keeps_live_input() {
    let capacity = (16 << 20) + 1;
    let mut scratch = InputScratch::default();
    let live = Arc::new(Vec::with_capacity(capacity));
    scratch.records.push(Arc::clone(&live));
    scratch
        .obus
        .reserve(oversize_threshold(0) / size_of::<ObuEnvelope<'_>>() + 1);
    scratch.selected.reserve(8);
    scratch.trim_idle();
    assert_eq!(scratch.obus.capacity(), 0);
    assert!(scratch.selected.capacity() >= 8);
    assert!(live.capacity() >= capacity);
    drop(live);
    scratch.trim_idle();
    assert_eq!(scratch.records[0].capacity(), 0);
}
