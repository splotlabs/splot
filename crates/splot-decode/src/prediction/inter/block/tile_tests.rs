// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile parse, reconstruction-state, and production-path determinism tests.

use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;
use splot_core::symbol_encoder::SymbolEncoder;

use super::*;

fn malformed_tile_error(offset: ByteOffset) -> crate::DecodeError {
    finish_tile_symbols(
        SymbolDecoder::new(&[]).expect("empty payload initializes bounded decoder"),
        offset,
    )
    .expect_err("empty payload must fail exit validation")
}

fn assert_tile_payload_error(error: &crate::DecodeError, offset: ByteOffset) {
    assert!(matches!(
        error,
        crate::DecodeError::MalformedSource { issue }
            if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError
                && issue.spec_section() == Some("8.2.4")
                && issue.offset() == Some(offset)
    ));
}

fn assert_invalid_tile_traversal(error: &crate::DecodeError) {
    assert!(matches!(
        error,
        crate::DecodeError::HeaderState {
            source: crate::DecodeHeaderStateError::InvalidInterTileTraversalState,
        }
    ));
}

#[test]
fn tile_symbol_exit_accepts_writer_output_and_reports_eof_as_malformed() {
    let offset = ByteOffset::new(37);
    let payload = SymbolEncoder::new()
        .finish()
        .expect("empty symbol stream must finalize")
        .into_bytes();
    finish_tile_symbols(
        SymbolDecoder::new(&payload).expect("writer output must initialize"),
        offset,
    )
    .expect("writer output must pass exit validation");
    assert_tile_payload_error(&malformed_tile_error(offset), offset);
}

fn assert_terminal_failure_wins(precompute_first: bool) {
    let mut failure = ReconRowFailure::default();
    if precompute_first {
        failure.record_precompute(
            13,
            crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into(),
        );
    }
    failure.record_terminal(crate::DecodeHeaderStateError::InvalidInterTileTraversalState.into());
    failure.record_terminal(crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into());
    if !precompute_first {
        failure.record_precompute(
            11,
            crate::DecodeHeaderStateError::InvalidInterTileSchedulingState.into(),
        );
    }
    let terminal = failure.take_terminal().expect("terminal failure retained");
    assert_invalid_tile_traversal(&terminal);
    assert!(failure.take_precompute().is_none());
}

#[test]
fn terminal_failure_cannot_be_overwritten_by_precompute_failure() {
    assert_terminal_failure_wins(false);
}

#[test]
fn terminal_failure_replaces_precompute_failure() {
    assert_terminal_failure_wins(true);
}

#[test]
fn tile_parser_walk_reuse_and_second_finish_are_typed_errors() {
    let mut walk = TileParserWalk::Active(23);
    assert_eq!(*walk.active_mut().expect("walk starts active"), 23);
    assert_eq!(walk.finish().expect("active walk finishes once"), 23);

    for error in [
        walk.active_mut()
            .expect_err("finished walk cannot be reused"),
        walk.finish()
            .expect_err("finished walk cannot finish twice"),
    ] {
        assert_invalid_tile_traversal(&error);
    }
}

#[test]
fn no_decoded_block_error_is_typed_and_has_no_diagnostic() {
    let error = no_decoded_block_error();
    assert_invalid_tile_traversal(&error);
    assert!(crate::DecodeDiagnosticReport::from_decode_error(&error).is_none());
}

#[test]
fn recon_entries_keep_contiguous_superblock_order() {
    use crate::bitstream::tile_payload::{BlockSize, TilePartitionCall};
    let size = BlockSize::new(0).expect("4x4 block");
    let mut superblocks = Vec::new();
    let mut entries = Vec::new();
    for columns in [&[0, 1][..], &[16], &[], &[0]] {
        let first = entries.len();
        for &col in columns {
            let call = TilePartitionCall::root(0, col, size, true);
            entries.push(ReconRowEntry::new(
                DecodedLeafPublication::new(call, size, 15),
                EntryState::Spent,
            ));
        }
        let col = columns.first().copied().unwrap_or_default();
        superblocks.extend(ReconSuperblock::new([0, col & !15], first..entries.len()));
    }

    assert_eq!(
        superblocks
            .iter()
            .map(|superblock| (superblock.origin, superblock.entries.clone()))
            .collect::<Vec<_>>(),
        [([0, 0], 0..2), ([0, 16], 2..3), ([0, 0], 3..4)]
    );
}

#[test]
fn reconstruction_worker_reuses_owned_scratch() {
    let workers = InterReconScratchPool::<u8>::new(1);
    let first = workers
        .with_scratch(0, core::ptr::from_mut)
        .expect("available scratch");
    let second = workers
        .with_scratch(0, core::ptr::from_mut)
        .expect("available scratch");
    assert_eq!(first, second);
}

const ORDERHINT_WRAP_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf"
);
const LARGE_INTER_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-2frame-lr-switchable-768x256-8bit.ivf"
);
const TWO_TILE_INTER_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-2tile-inter-128x64-q80.ivf"
);
const TEN_BIT_MULTIROW_FIXTURE: &[u8] = include_bytes!(
    "../../../../../../tests/conformance/vectors/valid/syn-2frame-multirow-inter-64x256-10bit-q100.ivf"
);

fn decode_hashes(bytes: &[u8], threads: usize) -> Vec<String> {
    let options = crate::DecodeOptions::default();
    crate::pipeline::decode_frames_from_plan_on_threads(bytes, &options, threads)
        .expect("decode")
        .iter()
        .map(|output| match output {
            crate::pipeline::PipelineDecodedFrame::Eight(frame) => {
                splot_recon::DecodedFrameHashInput::new(frame)
                    .compute_hash()
                    .to_hex()
            }
            crate::pipeline::PipelineDecodedFrame::Ten(frame) => {
                splot_recon::DecodedFrameHashInput::new(frame)
                    .compute_hash()
                    .to_hex()
            }
        })
        .collect()
}

#[test]
fn orderhint_wrap_fixture_decodes_identically_across_thread_counts() {
    let single = decode_hashes(ORDERHINT_WRAP_FIXTURE, 1);
    assert_eq!(single.len(), 121, "fixture decodes 121 output frames");
    for threads in [4, 8, 10] {
        assert_eq!(
            single,
            decode_hashes(ORDERHINT_WRAP_FIXTURE, threads),
            "mismatch at {threads} threads"
        );
    }
}

#[test]
fn bounded_admission_fixture_decodes_identically_across_thread_counts() {
    let single = decode_hashes(LARGE_INTER_FIXTURE, 1);
    assert_eq!(single.len(), 2, "fixture decodes two output frames");
    for threads in [2, 4] {
        assert_eq!(
            single,
            decode_hashes(LARGE_INTER_FIXTURE, threads),
            "mismatch at {threads} threads"
        );
    }
}

#[test]
fn two_tile_fixture_decodes_identically_across_worker_widths() {
    let single = decode_hashes(TWO_TILE_INTER_FIXTURE, 1);
    assert_eq!(single.len(), 2, "fixture decodes two output frames");
    for threads in [2, 3, 4, 8, 10] {
        assert_eq!(
            single,
            decode_hashes(TWO_TILE_INTER_FIXTURE, threads),
            "mismatch at {threads} threads"
        );
    }
}

fn corrupted_tile_payload_error(bytes: &[u8], threads: usize) -> crate::DecodeError {
    let mut corrupted = bytes.to_vec();
    let last = corrupted.len() - 1;
    corrupted[last] ^= u8::MAX;
    let options = crate::DecodeOptions::default();
    crate::pipeline::decode_frames_from_plan_on_threads(&corrupted, &options, threads)
        .expect_err("planner-valid tile payload corruption must fail during decode")
}

#[test]
fn corrupted_multi_tile_payload_has_the_same_error_across_worker_widths() {
    let expected = corrupted_tile_payload_error(TWO_TILE_INTER_FIXTURE, 1);
    assert_tile_payload_error(&expected, ByteOffset::new(124));
    for threads in [2, 3, 4, 8, 10] {
        let actual = corrupted_tile_payload_error(TWO_TILE_INTER_FIXTURE, threads);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        assert_eq!(actual.to_string(), expected.to_string());
    }
}

#[test]
fn merged_tiles_reuse_storage_even_while_the_parser_is_busy() {
    use crate::bitstream::tile_payload::TileTraversalStorage;
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut progress = ParseProgress::default();
    assert!(progress.reset(&buffers));
    let mut addresses = Vec::new();
    for _ in 0..8 {
        let mut storage = TileTraversalStorage::default();
        storage.active_source_blocks.reserve(1);
        addresses.push(storage.active_source_blocks.as_ptr());
        progress.recycle_traversal(storage, None);
    }
    for address in addresses.into_iter().rev() {
        let stored = progress.take_parse_state().traversal;
        assert_eq!(stored.active_source_blocks.as_ptr(), address);
    }
    assert_eq!(
        progress
            .take_parse_state()
            .traversal
            .active_source_blocks
            .capacity(),
        0
    );
}

#[test]
fn rows_survive_bursts_above_the_old_byte_and_count_limits() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut rows = Vec::new();
    for index in 0..1032 {
        let (mut row, lease) = buffers.checkout_unit_buffers();
        row.reserve_for_test(if index < 17 {
            (2 << 20) / size_of::<i32>() + 1
        } else {
            64
        });
        rows.push((row, lease));
    }
    let addresses: Vec<_> = rows
        .iter()
        .map(|(row, _)| row.residual_coeffs.as_ptr())
        .collect();
    for (row, _) in rows {
        buffers.give_unit_buffers(row);
    }
    assert_eq!(buffers.live_units(), 0);
    for address in addresses.into_iter().rev() {
        assert_eq!(
            buffers
                .take_unit_buffers()
                .unwrap()
                .residual_coeffs
                .as_ptr(),
            address
        );
    }
    assert!(buffers.take_unit_buffers().is_none());
}

#[test]
fn cancelled_large_rows_release_all_pending_leases() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut progress = super::ParseProgress::default();
    assert!(progress.reset(&buffers));
    progress.reserve(16).unwrap();
    for index in 0..16 {
        let (mut row, lease) = progress.take_row_buffers();
        row.ordinal = index;
        row.reserve_for_test((2 << 20) / size_of::<i32>());
        progress.publish_row(row, lease).unwrap();
    }
    assert_eq!(buffers.live_units(), 16);
    drop(progress.take_row(0).unwrap());
    assert_eq!(buffers.live_units(), 15);
    progress.fail();
    assert_eq!(buffers.live_units(), 0);
}

#[test]
fn committed_unit_buffers_return_to_the_decode_pool() {
    use crate::support::decode_buffers::DecodeBuffers;

    let buffers = DecodeBuffers::new();
    let mut frames = [
        super::ParseProgress::default(),
        super::ParseProgress::default(),
    ];
    for frame in &mut frames {
        assert!(frame.reset(&buffers));
    }
    let mut spent = super::ReconRow::default();
    spent.residual_coeffs.reserve_exact(1024);
    let retained = spent.residual_coeffs.as_ptr();
    frames[0].return_row_buffers(spent);
    for cycle in 0..128 {
        let frame = &frames[cycle % 2];
        let (unit, lease) = frame.take_row_buffers();
        assert_eq!(unit.residual_coeffs.as_ptr(), retained);
        assert!(buffers.take_unit_buffers().is_none());
        frame.return_row_buffers(unit);
        drop(lease);
    }
}

#[test]
fn failed_frame_rows_left_unclaimed_do_not_pin_the_parse_slot() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut progress = ParseProgress::default();
    assert!(progress.reset(&buffers));
    let row = |ordinal| ReconRow {
        ordinal,
        tile: 0,
        ..Default::default()
    };
    progress.reserve(2).expect("parsed rows");
    progress.publish_row(row(0), None).expect("first unit");
    progress.publish_row(row(1), None).expect("second unit");
    let claimed = progress.take_row(0).expect("published row");
    assert!(progress.reset(&buffers));
    drop(claimed);
    assert!(progress.take_row(1).is_none());
}

/// A left tile column's units, then the right column's, of a 2x2-superblock
/// frame plus its trailing unit.
#[test]
fn out_of_order_units_publish_only_their_contiguous_prefix() {
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut progress = ParseProgress::default();
    assert!(progress.reset(&buffers));
    let row = |ordinal| ReconRow {
        ordinal,
        tile: ordinal % 2,
        ..Default::default()
    };
    progress.reserve(5).expect("parsed rows");
    for (ordinal, watermark) in [(0, 1), (2, 1), (1, 3), (3, 4), (4, 5)] {
        progress.publish_row(row(ordinal), None).expect("unit slot");
        assert_eq!(progress.cell().current(), watermark);
    }
    assert!(progress.take_row(0).is_some());
    assert!(
        progress.publish_row(row(0), None).is_err(),
        "a claimed slot stays closed"
    );
    assert!(
        progress.publish_row(row(3), None).is_err(),
        "a unit publishes once"
    );
    assert!(
        progress.publish_row(row(5), None).is_err(),
        "no slot past the frame"
    );
    assert_eq!(progress.take_row(2).map(|(row, _)| row.tile), Some(0));
}

#[test]
fn frame_geometry_waits_for_readers_then_reuses_hidden_backing() {
    use crate::support::decode_buffers::DecodeBuffers;

    let buffers = DecodeBuffers::new();
    let mut progress = super::ParseProgress::default();
    assert!(progress.reset(&buffers));
    progress
        .publish_geometry(|geometry| {
            geometry.unit_count = 2;
            geometry.tiles.push(super::tile::GeometryTile {
                tile_offset: ByteOffset::new(3),
                mi_rows: 0..2,
                mi_cols: 0..3,
            });
            Ok(())
        })
        .expect("first geometry publication");
    let held = progress.geometry().expect("published geometry");
    let identity = Arc::as_ptr(&held);
    let tiles_capacity = held.tiles.capacity();
    assert!(!progress.reset(&buffers));
    assert_eq!(
        progress
            .geometry()
            .expect("held geometry remains visible")
            .tiles[0]
            .tile_offset,
        ByteOffset::new(3)
    );
    drop(held);

    assert!(progress.reset(&buffers));
    assert!(progress.geometry().is_none());
    progress
        .publish_geometry(|geometry| {
            assert_eq!(geometry.tiles.capacity(), tiles_capacity);
            geometry.unit_count = 4;
            geometry.tiles[0].tile_offset = ByteOffset::new(9);
            Ok(())
        })
        .expect("reused geometry publication");
    let reused = progress.geometry().expect("republished geometry");
    assert_eq!(Arc::as_ptr(&reused), identity);
    assert_eq!(reused.tiles[0].tile_offset, ByteOffset::new(9));
    assert_eq!(reused.unit_count, 4);
}

#[test]
fn each_worker_reuses_its_own_reconstruction_scratch() {
    let workers = InterReconScratchPool::<u16>::new(12);
    let held: Vec<_> = (0..12)
        .map(|worker| {
            workers
                .with_scratch(worker, core::ptr::from_mut)
                .expect("scratch")
        })
        .collect();
    for (worker, &scratch) in held.iter().enumerate() {
        assert_eq!(held.iter().filter(|&&other| other == scratch).count(), 1);
        let again = workers.with_scratch(worker + 12, core::ptr::from_mut);
        assert_eq!(again.expect("scratch"), scratch);
    }
    assert!(
        InterReconScratchPool::<u16>::default()
            .with_scratch(0, |_| ())
            .is_err()
    );
}

#[test]
fn superblock_coefficients_reserve_plane_coverage_once() {
    for (chroma, samples) in [
        (ChromaFormatIdc::Monochrome, 4096),
        (ChromaFormatIdc::Yuv420, 6144),
        (ChromaFormatIdc::Yuv422, 8192),
        (ChromaFormatIdc::Yuv444, 12288),
    ] {
        let capacity = superblock_coefficient_capacity(16, chroma).expect("coefficient bound");
        assert_eq!(capacity, samples);
        let mut row = ReconRow::default();
        row.reserve_unit(capacity).expect("reserve coefficients");
        assert!(row.entries.capacity() >= capacity / 16);
        assert!(row.residual_blocks.capacity() >= capacity / 16);
        let storage = row.residual_coeffs.as_ptr();
        for cycle in 0..1200 {
            row.residual_coeffs.clear();
            row.reserve_unit(capacity).expect("reuse coefficients");
            row.residual_coeffs
                .resize(if cycle % 2 == 0 { samples } else { 16 }, 1);
            assert_eq!(row.residual_coeffs.as_ptr(), storage);
        }
    }
    assert!(superblock_coefficient_capacity(usize::MAX, ChromaFormatIdc::Yuv444).is_err());
}

#[test]
fn resolved_record_publication_keeps_the_unit_capacity() {
    let mut progress = ParseProgress::default();
    let buffers = crate::support::decode_buffers::DecodeBuffers::new();
    let mut records = TileFilterRecords::default();
    records.deblock_blocks.reserve_exact(32);
    records.chroma_deblock_blocks.reserve_exact(32);
    records.tx_skip_records.reserve_exact(32);
    let storage = records.tx_skip_records.as_ptr();
    for cycle in 0..1200 {
        assert!(progress.reset(&buffers));
        records.tx_skip_records.push(
            crate::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord {
                row: cycle,
                col: 0,
                rows: 1,
                cols: 1,
                skip_flag: false,
                empty: false,
            },
        );
        progress.reserve(1).expect("parsed rows");
        let row = ReconRow {
            filter_records: core::mem::take(&mut records),
            ..Default::default()
        };
        let mut row = row;
        progress
            .publish_records(&mut row, ChromaFormatIdc::Yuv420)
            .expect("publish records");
        records = core::mem::take(&mut row.filter_records);
        progress.publish_row(row, None).expect("unit slot");
        assert!(records.tx_skip_records.is_empty());
        assert_eq!(records.tx_skip_records.as_ptr(), storage);
        assert!(records.deblock_blocks.capacity() >= 32);
        assert!(records.chroma_deblock_blocks.capacity() >= 32);
        let _delayed_row = progress.take_row(0).expect("published row");
        let frame = progress.records.lock();
        assert_eq!(frame.tx_skip_records.len(), 1);
        assert_eq!(frame.tx_skip_records[0].row, cycle);
    }
}

#[test]
fn row_slots_clear_without_an_element_walk() {
    assert!(!core::mem::needs_drop::<LeafSlot>());
    assert!(
        size_of::<PendingIntrabcBlock>()
            <= size_of::<deferred_recon::InterReconCommand>()
                .max(size_of::<intrabc::IntrabcReconCommand>()),
        "an inline IntraBC block must not grow the row slot"
    );
}

#[test]
fn ten_bit_multirow_fixture_decodes_identically_across_thread_counts() {
    let single = decode_hashes(TEN_BIT_MULTIROW_FIXTURE, 1);
    assert_eq!(single.len(), 2, "fixture decodes two output frames");
    for threads in [2, 4] {
        assert_eq!(
            single,
            decode_hashes(TEN_BIT_MULTIROW_FIXTURE, threads),
            "mismatch at {threads} threads"
        );
    }
}

#[test]
fn recycled_unit_buffers_pop_lifo_and_keep_capacities_without_shrinking() {
    use crate::support::decode_buffers::DecodeBuffers;

    let buffers = DecodeBuffers::new();
    let mut progress = super::ParseProgress::default();
    assert!(progress.reset(&buffers));

    let mut first = super::ReconRow::default();
    first.residual_coeffs.reserve_exact(16_384);
    first.entries.reserve_exact(1024);
    first.slots.reserve_exact(1024);
    first.residual_blocks.reserve_exact(1024);
    first.temporal.reserve_exact(512);
    first.filter_records.deblock_blocks.reserve_exact(512);
    first
        .filter_records
        .chroma_deblock_blocks
        .reserve_exact(512);
    first.filter_records.tx_skip_records.reserve_exact(512);
    let first_ptrs = (
        first.residual_coeffs.as_ptr(),
        first.entries.as_ptr(),
        first.slots.as_ptr(),
        first.residual_blocks.as_ptr(),
        first.temporal.as_ptr(),
        first.filter_records.deblock_blocks.as_ptr(),
        first.filter_records.chroma_deblock_blocks.as_ptr(),
        first.filter_records.tx_skip_records.as_ptr(),
    );
    let first_caps = (
        first.residual_coeffs.capacity(),
        first.entries.capacity(),
        first.slots.capacity(),
        first.residual_blocks.capacity(),
        first.temporal.capacity(),
        first.filter_records.deblock_blocks.capacity(),
        first.filter_records.chroma_deblock_blocks.capacity(),
        first.filter_records.tx_skip_records.capacity(),
    );

    let mut second = super::ReconRow::default();
    second.residual_coeffs.reserve_exact(4096);
    let second_ptr = second.residual_coeffs.as_ptr();

    progress.return_row_buffers(first);
    progress.return_row_buffers(second);

    let (popped_second, second_lease) = progress.take_row_buffers();
    assert_eq!(popped_second.residual_coeffs.as_ptr(), second_ptr);
    drop(second_lease);

    for _ in 0..64 {
        let (popped, lease) = progress.take_row_buffers();
        assert_eq!(
            (
                popped.residual_coeffs.as_ptr(),
                popped.entries.as_ptr(),
                popped.slots.as_ptr(),
                popped.residual_blocks.as_ptr(),
                popped.temporal.as_ptr(),
                popped.filter_records.deblock_blocks.as_ptr(),
                popped.filter_records.chroma_deblock_blocks.as_ptr(),
                popped.filter_records.tx_skip_records.as_ptr(),
            ),
            first_ptrs
        );
        assert_eq!(
            (
                popped.residual_coeffs.capacity(),
                popped.entries.capacity(),
                popped.slots.capacity(),
                popped.residual_blocks.capacity(),
                popped.temporal.capacity(),
                popped.filter_records.deblock_blocks.capacity(),
                popped.filter_records.chroma_deblock_blocks.capacity(),
                popped.filter_records.tx_skip_records.capacity(),
            ),
            first_caps
        );
        progress.return_row_buffers(popped);
        drop(lease);
    }
}
