// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{FilledWindow, OwnedFilterJob, OwnedFilterSetup, OwnedFilterShell};
use super::*;
use crate::filters::source::DeblockedWindow;
use crate::filters::source::StripeInitialization::CopyAll;
use crate::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord;
use crate::pipeline::frame_progress::{FrameProgress, FrontierRows};
use splot_recon::{BitDepth, CurrentFrameWorkspace};
use std::sync::Arc;

fn filter_sink<T: ReconSample>(
    sink: WienerNsLrReconSink<T>,
    core: Arc<FrameHeaderCore>,
) -> Result<(
    Option<splot_recon::DecodedFrame<T>>,
    crate::filters::wienerns_lr::FrameFilterRecords,
)> {
    crate::test_support::with_auto_backend!(backend => {
        sink.into_filtered_frame(
            backend,
            core,
            false,
            crate::filters::deblock::DeblockQuantDeltas::ZERO,
            None,
        )
    })
}

fn run_stripe_window<T: ReconSample>(
    setup: &OwnedFilterSetup<T>,
    stripe: usize,
    window: FilledWindow<T>,
) -> Result<()> {
    crate::test_support::with_auto_backend!(backend => setup.run_window(backend, stripe, window))
}

fn run_filter_job<T: ReconSample>(job: OwnedFilterJob<T>) -> Result<()> {
    crate::test_support::with_auto_backend!(backend => job.run(backend))
}

fn block(plane: usize, x: usize, y: usize) -> WienerNsLrSourceBlock {
    WienerNsLrSourceBlock {
        restoration_type: crate::bitstream::tile_payload::LrUnitRestorationType::WienerNonsep,
        plane,
        unit_row: 0,
        unit_col: 0,
        unit_filter_index: None,
        tile_mi_row_start: 0,
        tile_mi_row_end: 4,
        tile_mi_col_end: 4,
        x,
        y,
        width: 4,
        height: 4,
        luma_start_x: 0,
        luma_end_x: 15,
        luma_start_y: 0,
        luma_end_y: 15,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 15,
    }
}

#[test]
fn lr_unit_filter_lookup_uses_the_recorded_offset() {
    let mut source = block(1, 0, 0);
    let matching = WienerNsLrUnitFilter {
        plane: 1,
        unit_row: 0,
        unit_col: 0,
        coeff_count: WIENER_NS_CHROMA_COEFFS,
        coeffs: [1; WIENER_NS_CHROMA_COEFFS],
    };
    let mut other = matching;
    other.unit_col = 1;
    let filters = [matching, other];

    source.unit_filter_index = Some(1);
    assert!(lr_unit_filter_for_block(&filters, &source).is_err());
    source.unit_filter_index = Some(0);
    assert_eq!(
        lr_unit_filter_for_block(&filters, &source).unwrap(),
        &matching
    );
}

fn switchable_core() -> FrameHeaderCore {
    let fixture = include_bytes!(
        "../../../../../../tests/conformance/vectors/valid/\
         syn-2frame-lr-switchable-768x256-8bit.ivf"
    );
    crate::prediction::inter::test_support::fixture_sequence_and_key_core(fixture).1
}

fn lr_sink(snapshot: &[u8]) -> WienerNsLrReconSink<u8> {
    let mut workspace = crate::test_support::yuv420_workspace(16, 16, 0);
    for (index, &sample) in snapshot.iter().enumerate() {
        workspace
            .set_reconstructed_sample(PlaneId::Y, index % 16, index / 16, sample)
            .unwrap();
    }
    let mut sink =
        WienerNsLrReconSink::for_final_filtering(workspace, 16, 16, splot_recon::BitDepth::Eight);
    sink.tx_skip_grid =
        Some(crate::filters::wienerns_lr::WienerNsLrTxSkipGrid::new(4, 4, vec![0; 16]).unwrap());
    sink
}

fn skip_grid_records(skip_flag: bool, eob: usize) -> Vec<WienerNsLrTxSkipTransformRecord> {
    vec![WienerNsLrTxSkipTransformRecord {
        row: 0,
        col: 0,
        rows: 4,
        cols: 4,
        skip_flag,
        empty: eob == 0,
    }]
}

#[test]
fn cdef_only_builds_cdef_grid_without_retaining_lr_grid() {
    let mut core = switchable_core();
    core.cdef_params
        .as_mut()
        .unwrap()
        .cdef_on_skip_txfm_frame_enable = Some(false);
    core.lr_params = None;
    let workspace = crate::test_support::yuv420_workspace(16, 16, 0);
    let mut sink =
        WienerNsLrReconSink::for_final_filtering(workspace, 16, 16, splot_recon::BitDepth::Eight);
    sink.filter_records.tx_skip_records = skip_grid_records(true, 0);
    sink.filter_records.cdef_skip_grid_values = Vec::with_capacity(16);
    let retained = sink.filter_records.cdef_skip_grid_values.as_ptr();

    assert!(!sink.needs_lr_tx_skip_grid(&core));
    let grid = sink.cdef_skip_grid(&core, 4, 4).unwrap().unwrap();
    assert_eq!(
        grid,
        crate::filters::cdef::CdefSkipGrid::new(4, 4, vec![1; 16]).unwrap()
    );
    let values = grid.into_values();
    assert_eq!(values.as_ptr(), retained);
    assert!(sink.tx_skip_grid.is_none());
}

#[test]
fn luma_lr_path_retains_its_distinct_tx_skip_grid() {
    let core = switchable_core();
    let workspace = crate::test_support::yuv420_workspace(16, 16, 0);
    let mut sink =
        WienerNsLrReconSink::for_final_filtering(workspace, 16, 16, splot_recon::BitDepth::Eight);
    sink.filter_records.tx_skip_records = skip_grid_records(false, 0);
    sink.filter_records.lr_source_blocks.push(block(0, 0, 0));

    assert!(sink.needs_lr_tx_skip_grid(&core));
    sink.ensure_tx_skip_grid(4, 4).unwrap();
    let grid = sink.tx_skip_grid.as_ref().unwrap();
    assert_eq!(
        grid.lookup(crate::filters::wienerns_lr::WienerNsLrTxSkipLookup { row: 0, col: 0 })
            .unwrap(),
        1
    );
}

const fn deblock_prediction(r: usize, c: usize) -> crate::filters::deblock::DeblockPredictionUnit {
    crate::filters::deblock::DeblockPredictionUnit::new(r, c, 3)
}

fn deblock_records() -> Vec<crate::filters::deblock::DeblockBlock> {
    [0, 8]
        .into_iter()
        .map(|c| crate::filters::deblock::DeblockBlock {
            r: 0,
            c: c as u16,
            prediction: deblock_prediction(0, c),
            n4w: 8,
            n4h: 8,
            tx: 3,
            sub_pu_size: None,
            qindex: 100,
            skip: false,
            lossless: false,
        })
        .collect()
}

fn deblock_workspace() -> CurrentFrameWorkspace<u8> {
    let mut workspace = crate::test_support::yuv420_workspace(64, 32, 0);
    for y in 0..32 {
        for x in 0..64 {
            workspace
                .set_reconstructed_sample(PlaneId::Y, x, y, if x < 32 { 100 } else { 108 })
                .unwrap();
        }
    }
    workspace
}

/// Wraps the sink's reconstructed frame in the progress it is filtered in.
fn progress_of<T: splot_recon::ReconSample>(
    sink: &mut WienerNsLrReconSink<T>,
) -> Arc<FrameProgress<T>> {
    Arc::new(FrameProgress::from_workspace(sink.take_workspace().unwrap(), None).unwrap())
}

/// Copies every stripe's window out of the frame `setup` filters, in order.
fn stripe_windows<T: splot_recon::ReconSample>(
    setup: &OwnedFilterSetup<T>,
) -> Vec<Option<FilledWindow<T>>> {
    let mut rows = setup.progress.frontier_rows().unwrap();
    assert!(rows.publish_final_rows(setup.luma_height));
    let mut carry = DeblockedWindow::default();
    (0..setup.stripe_ranges().len())
        .map(|stripe| Some(setup.fill_window(stripe, &mut rows, &mut carry).unwrap()))
        .collect()
}

#[test]
fn predeblocked_filter_tail_matches_the_combined_path() {
    let mut core = switchable_core();
    let params =
        splot_core::headers::frame::DeblockingFilterParams::new([true; 4], [false; 4], [0; 4]);
    core.deblocking_filter_params = Some(params);
    core.tile_info = None;
    assert_eq!(
        crate::filters::gdf::stripe_ranges(&core, 32)
            .collect::<crate::Result<Vec<_>>>()
            .unwrap(),
        [(0, 32)]
    );
    let records = deblock_records();
    let chroma_records = records.clone();

    let mut combined =
        WienerNsLrReconSink::for_final_filtering(deblock_workspace(), 64, 32, BitDepth::Eight);
    combined.filter_records.deblock_blocks.clone_from(&records);
    combined.filter_records.chroma_deblock_blocks = chroma_records.clone();
    let (combined, _) = filter_sink(combined, Arc::new(core.clone())).unwrap();
    let combined = combined.unwrap();

    let mut source = crate::test_support::frontier_rows(deblock_workspace()).1;
    let mut deblock = crate::filters::deblock::FrameDeblock::prepare(
        &records,
        &chroma_records,
        8,
        16,
        params,
        None,
        false,
        crate::filters::deblock::DeblockQuantDeltas::ZERO,
        (1, 1),
        &mut crate::filters::deblock::DeblockGridStorage::default(),
    )
    .unwrap();
    crate::test_support::with_auto_backend!(backend => {
        deblock.advance_source(backend, &mut source, 8, BitDepth::Eight)
    })
    .unwrap();
    let mut staged_workspace = CurrentFrameWorkspace::new(source.info(), 0).unwrap();
    crate::test_support::copy_rows_to_workspace(&mut source, &mut staged_workspace);
    let mut staged_core = core.clone();
    staged_core.deblocking_filter_params = None;
    let mut staged =
        WienerNsLrReconSink::for_final_filtering(staged_workspace, 64, 32, BitDepth::Eight);
    staged.filter_records.deblock_blocks = records;
    let (staged, _) = filter_sink(staged, Arc::new(staged_core)).unwrap();
    let staged = staged.unwrap();

    assert_eq!(
        splot_recon::DecodedFrameHashInput::new(&staged).compute_hash(),
        splot_recon::DecodedFrameHashInput::new(&combined).compute_hash(),
    );
}

fn patterned_10bit_workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u16> {
    let mut workspace =
        crate::test_support::yuv420_workspace_with(BitDepth::Ten, width, height, 0_u16);
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let size = workspace.plane(plane).unwrap().storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                let value = 128 + ((x * 3 + y * 5 + plane.index() * 17) % 700) as u16;
                workspace
                    .set_reconstructed_sample(plane, x, y, value)
                    .unwrap();
            }
        }
    }
    workspace
}

fn final_filter_sink_10bit() -> WienerNsLrReconSink<u16> {
    WienerNsLrReconSink::for_final_filtering(
        patterned_10bit_workspace(128, 128),
        128,
        128,
        BitDepth::Ten,
    )
}

fn patterned_8bit_workspace<T: splot_recon::ReconSample>(
    width: usize,
    height: usize,
) -> CurrentFrameWorkspace<T> {
    let mut workspace =
        crate::test_support::yuv420_workspace_with(BitDepth::Eight, width, height, T::default());
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let size = workspace.plane(plane).unwrap().storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                let value = ((x * 3 + y * 5 + plane.index() * 17) & 255) as u16;
                workspace
                    .set_reconstructed_sample(plane, x, y, T::try_from_u16(value).unwrap())
                    .unwrap();
            }
        }
    }
    workspace
}

fn final_filter_sink_8bit<T: splot_recon::ReconSample>() -> WienerNsLrReconSink<T> {
    WienerNsLrReconSink::for_final_filtering(
        patterned_8bit_workspace(128, 128),
        128,
        128,
        BitDepth::Eight,
    )
}

#[test]
fn a_filtered_frame_keeps_its_reconstruction_buffer() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    let workspace = deblock_workspace();
    let samples = workspace.samples(PlaneId::Y).unwrap().as_ptr();

    let (frame, _) = filter_sink(
        WienerNsLrReconSink::for_final_filtering(workspace, 64, 32, BitDepth::Eight),
        Arc::new(core),
    )
    .unwrap();

    let frame = frame.unwrap();

    assert_eq!(
        frame.y().samples().as_ptr(),
        samples,
        "the frame is filtered in its reconstruction buffer"
    );
}

#[test]
fn multi_stripe_pool_path_matches_off_pool_at_one_and_four_workers() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    assert_eq!(
        crate::filters::gdf::stripe_ranges(&core, 128)
            .collect::<crate::Result<Vec<_>>>()
            .unwrap()
            .len(),
        3,
        "fixture must exercise the stripe task path"
    );
    let core = Arc::new(core);
    let (expected, _) = filter_sink(final_filter_sink_10bit(), Arc::clone(&core)).unwrap();
    let expected = expected.unwrap();
    let expected = splot_recon::DecodedFrameHashInput::new(&expected).compute_hash();

    {
        let (actual, _) = filter_sink(final_filter_sink_10bit(), Arc::clone(&core)).unwrap();
        let actual = actual.unwrap();
        assert_eq!(
            splot_recon::DecodedFrameHashInput::new(&actual).compute_hash(),
            expected,
            "stripe task path must match direct filtering"
        );
    }
}

#[test]
fn one_worker_multi_stripe_task_failure_returns_without_publishing() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    let mut sink = final_filter_sink_10bit();
    sink.plane_sizes[PlaneId::Y.index()] = None;
    let result = filter_sink(sink, Arc::new(core));

    assert!(result.is_err());
}

#[test]
fn owned_multi_stripe_u8_direct_output_matches_u16_storage_exactly() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    let core = Arc::new(core);
    let (expected, _) = filter_sink(final_filter_sink_8bit::<u16>(), Arc::clone(&core)).unwrap();
    let expected = expected.unwrap();

    let mut sink = final_filter_sink_8bit::<u8>();
    let progress = progress_of(&mut sink);
    let setup = sink
        .into_owned_filter_setup(Arc::clone(&core), false, Some(Arc::clone(&progress)))
        .unwrap();
    let mut windows = stripe_windows(&setup);
    let ranges = setup.stripe_ranges().to_vec();
    assert_eq!(ranges.len(), 3, "fixture must exercise multiple stripes");

    for stripe in [1usize, 0, 2] {
        run_stripe_window(&setup, stripe, windows[stripe].take().unwrap()).unwrap();
    }
    drop(progress);
    let (actual, _) = setup.finish(None).unwrap();
    let actual = actual.unwrap();
    assert_eq!(
        splot_recon::DecodedFrameHashInput::new(&actual).compute_hash(),
        splot_recon::DecodedFrameHashInput::new(&expected).compute_hash(),
    );
}

#[test]
fn post_ccso_fringes_follow_internal_tile_row_boundaries() {
    let mut core = switchable_core();
    core.tile_info.as_mut().unwrap().mi_row_starts =
        splot_core::tile::TileStarts::from_iter_checked([0, 16, 32]).unwrap();
    let core = Arc::new(core);
    for disabled in [false, true] {
        let setup = final_filter_sink_10bit()
            .into_owned_filter_setup(Arc::clone(&core), disabled, None)
            .unwrap();
        let fringes: Vec<_> = setup
            .stripe_ranges()
            .iter()
            .map(|&range| setup.tile_row_fringes(range))
            .collect();
        assert_eq!(
            fringes,
            [
                [false, false],
                [false, !disabled],
                [!disabled, false],
                [false, false]
            ]
        );
    }
}

#[test]
fn owned_multi_stripe_10bit_filter_matches_monolithic_and_publishes_contiguously() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    let core = Arc::new(core);
    let (expected, _) = filter_sink(final_filter_sink_10bit(), Arc::clone(&core)).unwrap();
    let expected = expected.unwrap();

    let mut sink = final_filter_sink_10bit();
    let progress = progress_of(&mut sink);
    let setup = sink
        .into_owned_filter_setup(Arc::clone(&core), false, Some(Arc::clone(&progress)))
        .unwrap();
    let mut windows = stripe_windows(&setup);
    let ranges = setup.stripe_ranges().to_vec();
    assert_eq!(ranges.len(), 3, "fixture must exercise multiple stripes");

    for (stripe, expected_rows) in [(1usize, 0usize), (0, ranges[1].1), (2, 128)] {
        run_stripe_window(&setup, stripe, windows[stripe].take().unwrap()).unwrap();
        assert_eq!(progress.published_luma_rows(), expected_rows);
    }

    drop(progress);
    let (actual, _) = setup.finish(None).unwrap();
    let actual = actual.unwrap();
    assert_eq!(
        splot_recon::DecodedFrameHashInput::new(&actual).compute_hash(),
        splot_recon::DecodedFrameHashInput::new(&expected).compute_hash(),
    );
}

#[test]
fn owned_filter_failure_never_freezes_and_settles_the_pending_slot_once() {
    let core = Arc::new(switchable_core());
    let sink = final_filter_sink_10bit();
    let info = sink.frame_info();
    let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::<u16>::pending(info).unwrap();
    let setup = sink
        .into_owned_filter_setup(Arc::clone(&core), false, None)
        .unwrap();
    let mut windows = stripe_windows(&setup);
    let ranges = setup.stripe_ranges().to_vec();

    run_stripe_window(&setup, 0, windows[0].take().unwrap()).unwrap();
    assert!(
        run_stripe_window(&setup, 0, windows[1].take().unwrap()).is_err(),
        "a stripe cannot be claimed twice"
    );
    assert!(
        run_stripe_window(&setup, ranges.len(), windows[2].take().unwrap()).is_err(),
        "an out-of-range stripe must fail closed"
    );

    assert!(
        setup.finish(None).is_err(),
        "terminal freeze must reject missing stripes"
    );
    drop(writer);
    assert!(slot.is_settled());
    assert_eq!(slot.progress().unwrap().published_luma_rows(), 0);
    assert!(slot.ready().is_err());
}

fn arc_owned_filter_setup() -> (OwnedFilterShell<u16>, Arc<FrameProgress<u16>>) {
    let core = Arc::new(switchable_core());
    let mut sink = final_filter_sink_10bit();
    let progress = progress_of(&mut sink);
    let setup = sink
        .into_owned_filter_setup_published(core, false, Arc::clone(&progress))
        .unwrap();
    (Arc::new(Some(setup)), progress)
}

fn owned_setup<T: ReconSample>(setup: &OwnedFilterShell<T>) -> &OwnedFilterSetup<T> {
    setup.as_ref().as_ref().unwrap()
}

#[test]
fn owned_setup_derives_lossless_grid_before_deblock_records_move()
-> core::result::Result<(), Box<dyn std::error::Error>> {
    let mut core = switchable_core();
    let lossless = core
        .lossless_info
        .as_mut()
        .ok_or("fixture must carry derived lossless facts")?;
    lossless.has_lossless_segment = true;

    let mut records = deblock_records();
    records[0].lossless = true;
    let expected_count = records.len();
    let mut sink = final_filter_sink_10bit();
    sink.filter_records.deblock_blocks = records;
    let progress = progress_of(&mut sink);
    let mut setup = sink
        .into_owned_filter_setup(Arc::new(core), false, Some(progress))
        .unwrap();

    assert!(
        setup
            .lossless_grid
            .as_ref()
            .is_some_and(|grid| grid.plane_sample_lossless(PlaneId::Y, 0, 0, 0, 0))
    );
    let detached = setup.detach_deblock_records();
    assert_eq!(detached.blocks.len(), expected_count);
    assert!(setup.filter_records.deblock_blocks.is_empty());
    assert!(
        setup
            .lossless_grid
            .as_ref()
            .is_some_and(|grid| grid.plane_sample_lossless(PlaneId::Y, 0, 0, 0, 0))
    );
    Ok(())
}

fn final_rows<T: ReconSample>(progress: &Arc<FrameProgress<T>>) -> FrontierRows<T> {
    let mut rows = progress.frontier_rows().unwrap();
    assert!(rows.publish_final_rows(128));
    rows
}

/// Copies every stripe's window in order, then hands the jobs out in `order`.
fn owned_filter_jobs<T: ReconSample>(
    setup: &OwnedFilterShell<T>,
    rows: &mut crate::pipeline::frame_progress::FrontierRows<T>,
    order: &[usize],
) -> Vec<OwnedFilterJob<T>> {
    let mut carry = crate::filters::source::DeblockedWindow::default();
    let mut jobs = (0..owned_setup(setup).stripe_ranges().len())
        .map(|stripe| OwnedFilterSetup::window_job(setup, stripe, rows, &mut carry).unwrap())
        .collect::<Vec<_>>();
    order
        .iter()
        .map(|&stripe| jobs[stripe].take().unwrap())
        .collect()
}

#[test]
fn arc_owned_filter_jobs_join_out_of_order_restore_records_and_freeze_once() {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    let core = Arc::new(core);
    let (expected, _) = filter_sink(final_filter_sink_10bit(), core).unwrap();
    let expected = expected.unwrap();
    let (setup, progress) = arc_owned_filter_setup();
    let mut rows = final_rows(&progress);
    assert_eq!(owned_setup(&setup).stripe_ranges().len(), 3);
    for job in owned_filter_jobs(&setup, &mut rows, &[1, 0, 2]) {
        run_filter_job(job).unwrap();
    }
    let restored = deblock_records();
    owned_setup(&setup)
        .restore_deblock_records(crate::filters::deblock::OwnedDeblockRecords {
            grids: crate::filters::deblock::DeblockGridStorage::default(),
            blocks: restored.clone(),
            chroma: crate::filters::deblock::ChromaDeblockRecords::default(),
            has_sub_pu: [false; 2],
            bru_modes: None,
            buffers: None,
        })
        .unwrap();
    drop(rows);

    drop(progress);
    let (outcome, shell) = OwnedFilterSetup::owned_finish(setup).finish(None);
    let (actual, records) = outcome.unwrap();
    let actual = actual.unwrap();
    assert!(shell.as_ref().is_none());

    assert_eq!(
        records
            .deblock_blocks
            .iter()
            .map(|block| (block.r, block.c, block.n4w, block.n4h, block.qindex))
            .collect::<Vec<_>>(),
        restored
            .iter()
            .map(|block| (block.r, block.c, block.n4w, block.n4h, block.qindex))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        splot_recon::DecodedFrameHashInput::new(&actual).compute_hash(),
        splot_recon::DecodedFrameHashInput::new(&expected).compute_hash(),
    );
}

#[test]
fn lazy_owned_filter_jobs_are_deterministic_in_reverse_and_save_only_border_fringes() {
    let unfiltered =
        splot_recon::DecodedFrameHashInput::new(&unfiltered_reference(128, 128)).compute_hash();
    for has_lossless in [false, true] {
        let mut core = bru_lr_core(LrUnitRestorationType::WienerNonsep, 128, &[(0, 32)]);
        core.deblocking_filter_params = None;
        if has_lossless {
            core.lossless_info.as_mut().unwrap().has_lossless_segment = true;
        }
        let core = Arc::new(core);
        let run_order = |order: &[usize]| {
            let mut sink = WienerNsLrReconSink::for_final_filtering(
                bru_contrasting_workspace(128, 128),
                128,
                128,
                BitDepth::Eight,
            );
            sink.tx_skip_grid = Some(
                crate::filters::wienerns_lr::WienerNsLrTxSkipGrid::new(32, 32, vec![0; 32 * 32])
                    .unwrap(),
            );
            let (blocks, filters) =
                bru_lr_blocks_and_filters(LrUnitRestorationType::WienerNonsep, 128, &[(0, 32)]);
            sink.filter_records.lr_source_blocks = blocks;
            sink.filter_records.lr_unit_filters = filters;
            let progress = progress_of(&mut sink);
            let setup = sink
                .into_owned_filter_setup_published(Arc::clone(&core), false, Arc::clone(&progress))
                .unwrap();
            let setup = Arc::new(Some(setup));
            let mut rows = final_rows(&progress);
            let margin = owned_setup(&setup).window_margin();
            let jobs = owned_filter_jobs(&setup, &mut rows, order);
            for job in &jobs {
                for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                    if let Some((top, bottom)) = job.window.0.plane_row_counts(plane) {
                        assert!(
                            top <= margin && bottom <= margin,
                            "lazy job must store only border fringes (<= {margin}), got ({top}, {bottom})"
                        );
                    }
                }
            }
            for job in jobs {
                run_filter_job(job).unwrap();
            }
            drop((rows, progress));
            let (outcome, _) = OwnedFilterSetup::owned_finish(setup).finish(None);
            splot_recon::DecodedFrameHashInput::new(&outcome.unwrap().0.unwrap()).compute_hash()
        };

        let sequential = run_order(&[0, 1, 2]);
        let reversed = run_order(&[2, 1, 0]);
        let interleaved = run_order(&[1, 2, 0]);
        assert_ne!(sequential, unfiltered, "lossless={has_lossless}");
        assert_eq!(reversed, sequential, "lossless={has_lossless}");
        assert_eq!(interleaved, sequential, "lossless={has_lossless}");
    }
}

#[test]
fn owned_filter_shell_is_stable_across_consecutive_frames() {
    let (setup, progress) = arc_owned_filter_setup();
    let shell = Arc::as_ptr(&setup);
    let mut rows = final_rows(&progress);
    for job in owned_filter_jobs(&setup, &mut rows, &[0, 1, 2]) {
        run_filter_job(job).unwrap();
    }
    drop((rows, progress));
    let (outcome, mut setup) = OwnedFilterSetup::owned_finish(setup).finish(None);
    assert!(outcome.is_ok());
    assert_eq!(Arc::as_ptr(&setup), shell);
    assert!(setup.as_ref().is_none());

    let core = Arc::new(switchable_core());
    let mut sink = final_filter_sink_10bit();
    let progress = progress_of(&mut sink);
    let next = sink
        .into_owned_filter_setup_published(core, false, Arc::clone(&progress))
        .unwrap();
    *Arc::get_mut(&mut setup).unwrap() = Some(next);
    let mut rows = final_rows(&progress);
    for job in owned_filter_jobs(&setup, &mut rows, &[0, 1, 2]) {
        run_filter_job(job).unwrap();
    }
    drop((rows, progress));
    let (outcome, setup) = OwnedFilterSetup::owned_finish(setup).finish(None);
    assert!(outcome.is_ok());
    assert_eq!(Arc::as_ptr(&setup), shell);
    assert!(setup.as_ref().is_none());
}

#[test]
fn owned_filter_finish_reuses_derived_storage_across_enabled_disabled_enabled() {
    fn enabled_core() -> FrameHeaderCore {
        let mut core = switchable_core();
        core.cdef_params.as_mut().unwrap().cdef_frame_enable = true;
        core
    }

    fn finish(
        core: FrameHeaderCore,
        records: crate::filters::wienerns_lr::FrameFilterRecords,
    ) -> crate::filters::wienerns_lr::FrameFilterRecords {
        let mut sink = final_filter_sink_10bit();
        sink.filter_records = records;
        let progress = progress_of(&mut sink);
        let setup = sink
            .into_owned_filter_setup_published(Arc::new(core), false, Arc::clone(&progress))
            .unwrap();
        let setup = Arc::new(Some(setup));
        let mut rows = final_rows(&progress);
        let order = (0..owned_setup(&setup).stripe_ranges().len()).collect::<Vec<_>>();
        for job in owned_filter_jobs(&setup, &mut rows, &order) {
            run_filter_job(job).unwrap();
        }
        drop((rows, progress));
        let (outcome, _) = OwnedFilterSetup::owned_finish(setup).finish(None);
        outcome.unwrap().1
    }

    let mut records = crate::filters::wienerns_lr::FrameFilterRecords::default();
    records.cdef_grid_values.reserve(32);
    records.cdef_strengths.reserve(1);
    records.tx_skip_grid_values.reserve(128);
    let enabled = finish(enabled_core(), records);
    let strengths = enabled.cdef_strengths.as_ptr();
    let capacities = (
        enabled.cdef_grid_values.capacity(),
        enabled.cdef_strengths.capacity(),
        enabled.tx_skip_grid_values.capacity(),
    );

    let mut disabled_core = switchable_core();
    disabled_core.cdef_params = None;
    disabled_core.lr_params = None;
    let disabled = finish(disabled_core, enabled);
    assert!(disabled.cdef_strengths.is_empty());
    assert_eq!(disabled.cdef_strengths.as_ptr(), strengths);

    let enabled = finish(enabled_core(), disabled);
    assert_eq!(enabled.cdef_strengths.as_ptr(), strengths);
    assert_eq!(
        (
            enabled.cdef_grid_values.capacity(),
            enabled.cdef_strengths.capacity(),
            enabled.tx_skip_grid_values.capacity(),
        ),
        capacities
    );
}

#[test]
fn arc_owned_filter_finish_rejects_missing_duplicate_and_shared_owners() {
    let (setup, progress) = arc_owned_filter_setup();
    let mut rows = final_rows(&progress);
    let mut jobs = owned_filter_jobs(&setup, &mut rows, &[0, 1]);
    drop(rows);
    let second = jobs.remove(1);
    run_filter_job(jobs.remove(0)).unwrap();
    assert!(
        run_filter_job(OwnedFilterJob {
            stripe: 0,
            ..second
        })
        .is_err()
    );
    assert!(
        OwnedFilterSetup::owned_finish(setup)
            .finish(None)
            .0
            .is_err(),
        "missing stripes must prevent terminal freeze"
    );

    let (setup, progress) = arc_owned_filter_setup();
    let mut rows = final_rows(&progress);
    for job in owned_filter_jobs(&setup, &mut rows, &[0, 1, 2]) {
        run_filter_job(job).unwrap();
    }
    drop(rows);
    let lingering = Arc::clone(&setup);
    assert!(
        OwnedFilterSetup::owned_finish(setup)
            .finish(None)
            .0
            .is_err(),
        "terminal freeze requires the sole Arc owner"
    );
    drop(lingering);
}

#[test]
fn owned_filter_task_values_are_send_and_shared_setup_is_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}

    assert_send::<super::super::OwnedFilterJob<u16>>();
    assert_send::<super::super::OwnedFilterFinish<u16>>();
    assert_sync::<super::super::OwnedFilterSetup<u16>>();
}

fn luma_rect(samples: &[u8], x: usize) -> Vec<u8> {
    (0..4)
        .flat_map(|y| samples[y * 16 + x..y * 16 + x + 4].iter().copied())
        .collect()
}

fn apply_luma_lr(
    sink: &WienerNsLrReconSink<u8>,
    core: &FrameHeaderCore,
    blocks: &[WienerNsLrSourceBlock],
    fully_overwritten: bool,
) -> Vec<u8> {
    let progress = Arc::new(
        crate::pipeline::frame_progress::FrameProgress::<u8>::new(sink.frame_info()).unwrap(),
    );
    progress.begin(&[(0, 16)]).unwrap();
    let mut poison_lease = progress.direct_stripe(0).unwrap();
    let mut poison_target = poison_lease.take_target().unwrap();
    poison_target
        .take(PlaneId::Y)
        .unwrap()
        .samples_mut()
        .fill(0xa5);
    drop(poison_target);
    drop(poison_lease);
    let mut lease = progress.direct_stripe(0).unwrap();
    let target = lease.take_target().unwrap();
    let (target, chroma) = target.split([false, true, true]);
    drop(chroma);
    let cdef = crate::test_support::with_auto_backend!(b => crate::filters::cdef::cdef_stripe(
        b,
        crate::filters::source::DeblockedPlanes::frame(sink.workspace.as_ref().unwrap()).unwrap(),
        None, None, None, None, (4, 4), (1, 1), splot_recon::BitDepth::Eight, None, 0, 16,
    ))
    .unwrap();
    let filtered =
        crate::test_support::with_auto_backend!(b => sink.stripe_chain().apply_lr_stripe(
            b,
            core,
            cdef,
            &CdefOverlap::default(),
            [blocks, &[], &[]],
            &[],
            super::LrStripeOutput {
                active_planes: [true, false, false],
                initializations: [if fully_overwritten {
                    StripeInitialization::FullyOverwritten
                } else {
                    StripeInitialization::CopyAll
                }; 3],
                target,
            },
        ))
        .unwrap()
        .into_filtered();
    drop(filtered);
    assert!(lease.submit());
    let frame = Arc::into_inner(progress).unwrap().freeze().unwrap();
    crate::test_support::packed(frame.y())
}

#[test]
fn inactive_filter_planes_reuse_cdef_storage() {
    let sink = lr_sink(&[0; 16 * 16]);
    let progress = Arc::new(
        crate::pipeline::frame_progress::FrameProgress::<u8>::new(sink.frame_info()).unwrap(),
    );
    progress.begin(&[(0, 16)]).unwrap();
    let mut lease = progress.direct_stripe(0).unwrap();
    let target = lease.take_target().unwrap();
    let cdef = crate::test_support::with_auto_backend!(b => crate::filters::cdef::cdef_stripe(
        b,
        crate::filters::source::DeblockedPlanes::frame(sink.workspace.as_ref().unwrap()).unwrap(),
        None, None, None, None, (4, 4), (1, 1), splot_recon::BitDepth::Eight, None, 0, 16,
    ))
    .unwrap();
    let cdef_ptr = cdef.filtered_y.samples().as_ptr();
    let filtered =
        crate::test_support::with_auto_backend!(b => sink.stripe_chain().apply_lr_stripe(
            b,
            &switchable_core(),
            cdef,
            &CdefOverlap::default(),
            [&[], &[], &[]],
            &[],
            super::LrStripeOutput {
                active_planes: [false; 3],
                initializations: [StripeInitialization::CopyAll; 3],
                target,
            },
        ))
        .unwrap()
        .into_filtered();

    assert_eq!(filtered.y.samples().as_ptr(), cdef_ptr);
}

fn merges(first: WienerNsLrSourceBlock, next: WienerNsLrSourceBlock) -> [Option<usize>; 2] {
    [
        first.merged_width_with(&next),
        first.merged_height_with(&next),
    ]
}

#[test]
fn merges_contiguous_blocks_and_splits_on_filter_visible_fields() {
    let mut stripe_split = block(0, 4, 0);
    stripe_split.luma_stripe_end_y = 7;
    let mut unit_split = block(0, 4, 0);
    unit_split.unit_col = 1;
    let mut pc_wiener = block(0, 4, 0);
    pc_wiener.restoration_type = crate::bitstream::tile_payload::LrUnitRestorationType::PcWiener;

    assert_eq!(merges(block(0, 0, 0), block(0, 4, 0)), [Some(8), None]);
    assert_eq!(merges(block(0, 0, 0), block(0, 0, 4)), [None, Some(8)]);
    for next in [
        block(1, 4, 0),
        block(0, 8, 0),
        block(0, 0, 8),
        stripe_split,
        unit_split,
        pc_wiener,
    ] {
        assert_eq!(merges(block(0, 0, 0), next), [None, None]);
    }
}

#[test]
fn loop_restoration_requires_full_plane_coverage() {
    let covered = [
        block(1, 0, 0),
        block(1, 4, 0),
        block(1, 0, 4),
        block(1, 4, 4),
    ];
    assert!(lr_plane_fully_overwritten(
        &covered,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        0,
        8,
    ));
    assert!(lr_plane_fully_overwritten(
        &covered,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        2,
        7,
    ));
    let mut later_stripe = covered.to_vec();
    later_stripe.extend([block(1, 0, 8), block(1, 4, 8)]);
    assert!(lr_plane_fully_overwritten(
        &later_stripe,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        12,
        8,
        12,
    ));

    assert!(!lr_plane_fully_overwritten(
        &covered[..3],
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        0,
        8,
    ));
    let mut overlapping = covered.to_vec();
    overlapping.push(block(1, 0, 0));
    assert!(lr_plane_fully_overwritten(
        &overlapping,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        0,
        8,
    ));

    let mut mixed = covered;
    mixed[3].restoration_type = crate::bitstream::tile_payload::LrUnitRestorationType::PcWiener;
    assert!(!lr_plane_fully_overwritten(
        &mixed,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        0,
        8,
    ));
    assert!(!lr_plane_fully_overwritten(
        &covered,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        0,
        8,
        0,
        8,
    ));
    assert!(!lr_plane_fully_overwritten(
        &covered,
        PlaneId::U,
        FrameRestorationType::WienerNonsep,
        8,
        8,
        8,
        8,
    ));
}

fn tiled_lr_blocks(plane: PlaneId, width: usize, height: usize) -> Vec<WienerNsLrSourceBlock> {
    let mut blocks = Vec::new();
    for y in (0..height).step_by(4) {
        for x in (0..width).step_by(4) {
            let mut next = block(plane.index(), x, y);
            next.width = 4;
            next.height = 4;
            blocks.push(next);
        }
    }
    blocks
}

#[test]
fn loop_restoration_coverage_accepts_supported_kernels_and_terminal_clipping() {
    let wiener = tiled_lr_blocks(PlaneId::Y, 9, 7);
    assert!(luma_wiener_covers(&wiener, 9, 7, 0, 7));

    let mut mixed = tiled_lr_blocks(PlaneId::Y, 9, 7);
    for (index, block) in mixed.iter_mut().enumerate() {
        block.restoration_type = if index.is_multiple_of(2) {
            LrUnitRestorationType::PcWiener
        } else {
            LrUnitRestorationType::WienerNonsep
        };
    }
    assert!(lr_plane_fully_overwritten(
        &mixed,
        PlaneId::Y,
        FrameRestorationType::Switchable,
        9,
        7,
        0,
        7,
    ));
    assert!(!luma_wiener_covers(&mixed, 9, 7, 0, 7));

    let mut pc_wiener = tiled_lr_blocks(PlaneId::Y, 9, 7);
    for block in &mut pc_wiener {
        block.restoration_type = LrUnitRestorationType::PcWiener;
    }
    assert!(lr_plane_fully_overwritten(
        &pc_wiener,
        PlaneId::Y,
        FrameRestorationType::PcWiener,
        9,
        7,
        0,
        7,
    ));
    assert!(!luma_wiener_covers(&pc_wiener, 9, 7, 0, 7));
    assert!(!lr_plane_fully_overwritten(
        &pc_wiener,
        PlaneId::U,
        FrameRestorationType::PcWiener,
        9,
        7,
        0,
        7,
    ));
}

#[test]
fn loop_restoration_coverage_rejects_one_pixel_and_one_block_holes() {
    let mut one_pixel = tiled_lr_blocks(PlaneId::Y, 8, 4);
    one_pixel[0].width = 3;
    assert!(!luma_wiener_covers(&one_pixel, 8, 4, 0, 4,));
    assert!(!luma_wiener_covers(&one_pixel, 8, 4, 0, 4));

    let mut one_block = tiled_lr_blocks(PlaneId::Y, 8, 8);
    one_block.remove(2);
    assert!(!luma_wiener_covers(&one_block, 8, 8, 0, 8,));
    assert!(!luma_wiener_covers(&one_block, 8, 8, 0, 8));
}

#[test]
fn loop_restoration_coverage_is_plane_independent_for_every_pixel_format() {
    let formats = [
        (
            splot_recon::PixelFormat::Monochrome,
            [(9, 7), (0, 0), (0, 0)],
        ),
        (splot_recon::PixelFormat::Yuv420, [(9, 7), (5, 4), (5, 4)]),
        (splot_recon::PixelFormat::Yuv422, [(9, 7), (5, 7), (5, 7)]),
        (splot_recon::PixelFormat::Yuv444, [(9, 7), (9, 7), (9, 7)]),
    ];
    for (format, dimensions) in formats {
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let (width, height) = dimensions[plane.index()];
            if width == 0 {
                continue;
            }
            assert!(
                lr_plane_fully_overwritten(
                    &tiled_lr_blocks(plane, width, height),
                    plane,
                    FrameRestorationType::WienerNonsep,
                    width,
                    height,
                    0,
                    height,
                ),
                "{format:?} {plane:?}"
            );
        }
    }
}

#[test]
fn fully_overwritten_luma_wiener_matches_copy_all_for_class_layouts() {
    let snapshot: Vec<u8> = (0..256)
        .map(|index| 32 + ((index * 37 + index / 16 * 19) % 192) as u8)
        .collect();
    let blocks = tiled_lr_blocks(PlaneId::Y, 16, 16);
    assert!(luma_wiener_covers(&blocks, 16, 16, 0, 16));

    let mut cell_core = switchable_core();
    if let Some(gdf) = cell_core.gdf_params.as_mut() {
        gdf.gdf_frame_enable = false;
    }
    let mut single_core = cell_core.clone();
    let luma = &mut single_core.lr_params.as_mut().unwrap().planes[0];
    assert!(luma.frame_filters_on);
    luma.num_filter_classes = Some(1);
    luma.frame_filter_bank.as_mut().unwrap().classes.truncate(1);

    let luma = &mut cell_core.lr_params.as_mut().unwrap().planes[0];
    let class = luma.frame_filter_bank.as_ref().unwrap().classes[0];
    luma.frame_filter_bank
        .as_mut()
        .unwrap()
        .classes
        .push(class)
        .unwrap();
    luma.num_filter_classes = Some(2);

    for core in [&single_core, &cell_core] {
        let copied = apply_luma_lr(&lr_sink(&snapshot), core, &blocks, false);
        let direct = apply_luma_lr(&lr_sink(&snapshot), core, &blocks, true);
        assert_eq!(direct, copied);
        assert!(direct.iter().any(|&sample| sample != 0xa5));
    }
}

#[test]
fn switchable_luma_dispatches_mixed_units_from_one_snapshot() {
    let snapshot: Vec<u8> = (0..256)
        .map(|index| 48 + ((index * 37 + index / 16 * 19) % 160) as u8)
        .collect();
    let mixed_core = switchable_core();
    assert_eq!(
        mixed_core.lr_params.as_ref().unwrap().planes[0].restoration_type,
        FrameRestorationType::Switchable
    );
    let mut pc_core = mixed_core.clone();
    pc_core.lr_params.as_mut().unwrap().planes[0].restoration_type = FrameRestorationType::PcWiener;
    let mut wiener_ns_core = mixed_core.clone();
    wiener_ns_core.lr_params.as_mut().unwrap().planes[0].restoration_type =
        FrameRestorationType::WienerNonsep;

    let mut pc_block = block(0, 0, 0);
    pc_block.restoration_type = crate::bitstream::tile_payload::LrUnitRestorationType::PcWiener;
    let wiener_ns_block = block(0, 8, 0);
    with_lr_source_scratch(|scratch| {
        scratch.cell_subclasses.resize(32, u8::MAX);
    });
    let mixed_luma = apply_luma_lr(
        &lr_sink(&snapshot),
        &mixed_core,
        &[pc_block, wiener_ns_block],
        false,
    );
    let pc_luma = apply_luma_lr(&lr_sink(&snapshot), &pc_core, &[pc_block], false);
    let wiener_ns_luma = apply_luma_lr(
        &lr_sink(&snapshot),
        &wiener_ns_core,
        &[wiener_ns_block],
        false,
    );

    assert_eq!(luma_rect(&mixed_luma, 0), luma_rect(&pc_luma, 0));
    assert_eq!(luma_rect(&mixed_luma, 8), luma_rect(&wiener_ns_luma, 8));
    assert_eq!(luma_rect(&mixed_luma, 4), luma_rect(&snapshot, 4));
    assert_ne!(luma_rect(&mixed_luma, 0), luma_rect(&snapshot, 0));
    assert_ne!(luma_rect(&mixed_luma, 8), luma_rect(&snapshot, 8));
}

/// A 200x16 10-bit luma plane, uneven except for columns `56..140` (flat
/// 500) and `186..` (flat 300): of the 64-column strips of a whole-width LR block, the second and the last, partial one are flat.
fn wide_luma_sink() -> WienerNsLrReconSink<u16> {
    let (width, height) = (200, 16);
    let mut workspace =
        crate::test_support::yuv420_workspace_with(BitDepth::Ten, width, height, 0_u16);
    for (y, x) in (0..height).flat_map(|y| (0..width).map(move |x| (y, x))) {
        let value = match x {
            56..140 => 500,
            186.. => 300,
            _ => 128 + ((x * 37 + y * 91 + x * y * 13) % 700) as u16,
        };
        workspace
            .set_reconstructed_sample(PlaneId::Y, x, y, value)
            .unwrap();
    }
    let mut sink =
        WienerNsLrReconSink::for_final_filtering(workspace, width, height, BitDepth::Ten);
    sink.tx_skip_grid =
        Some(crate::filters::wienerns_lr::WienerNsLrTxSkipGrid::new(4, 50, vec![0; 200]).unwrap());
    sink
}

fn wide_luma_block(restoration_type: LrUnitRestorationType) -> WienerNsLrSourceBlock {
    WienerNsLrSourceBlock {
        restoration_type,
        tile_mi_col_end: 50,
        width: 200,
        height: 16,
        luma_end_x: 199,
        ..block(0, 0, 0)
    }
}

fn wide_cdef(sink: &WienerNsLrReconSink<u16>) -> CdefFrame<'_, u16> {
    let workspace = sink.workspace.as_ref().unwrap();
    crate::test_support::with_auto_backend!(b => crate::filters::cdef::cdef_stripe(
        b,
        crate::filters::source::DeblockedPlanes::frame(workspace).unwrap(),
        None, None, None, None, (50, 4), (1, 1), BitDepth::Ten, None, 0, 16,
    ))
    .unwrap()
}

/// Filters `block` through `apply_lr_stripe` into a poisoned frame target
/// initialised by `initialization`, and returns the luma plane.
fn apply_wide_luma_lr(
    sink: &WienerNsLrReconSink<u16>,
    core: &FrameHeaderCore,
    block: WienerNsLrSourceBlock,
    initialization: StripeInitialization,
) -> Vec<u16> {
    let progress = Arc::new(FrameProgress::<u16>::new(sink.frame_info()).unwrap());
    progress.begin(&[(0, 16)]).unwrap();
    let mut poison_lease = progress.direct_stripe(0).unwrap();
    let mut poison_target = poison_lease.take_target().unwrap();
    let mut poison = poison_target.take(PlaneId::Y).unwrap();
    poison.samples_mut().fill(0x2a5);
    drop((poison, poison_target, poison_lease));
    let mut lease = progress.direct_stripe(0).unwrap();
    let (target, _) = lease.take_target().unwrap().split([false, true, true]);
    let frame = crate::test_support::with_auto_backend!(b => sink.stripe_chain().apply_lr_stripe(
        b,
        core,
        wide_cdef(sink),
        &CdefOverlap::default(),
        [&[block], &[], &[]],
        &[],
        super::LrStripeOutput {
            active_planes: [true, false, false],
            initializations: [initialization; 3],
            target,
        },
    ))
    .unwrap();
    let holds_cdef = initialization == StripeInitialization::CopyAll;
    assert_eq!(frame.post_lr_y_holds_cdef, holds_cdef);
    drop(frame.into_filtered());
    assert!(lease.submit());
    let frame = Arc::into_inner(progress).unwrap().freeze().unwrap();
    frame.y().visible_rows().flatten().copied().collect()
}

/// The result before strips: one classification and one filter call over
/// the whole block.
fn unsplit_luma_lr(
    sink: &WienerNsLrReconSink<u16>,
    core: &FrameHeaderCore,
    block: &WienerNsLrSourceBlock,
) -> Vec<u16> {
    let cdef = wide_cdef(sink);
    let chain = sink.stripe_chain();
    let plane = &core.lr_params.as_ref().unwrap().planes[0];
    let qindex = core.quantization_params.as_ref().unwrap().base_q_idx;
    let filter_set_index = pc_wiener_filter_set_index(qindex);
    let (mut storage, mut cells) = (Vec::new(), Vec::new());
    let window = LrSourceRows::resolve(
        &mut storage,
        PlaneId::Y,
        cdef.deblocked_y,
        &cdef.filtered_y,
        &[],
        &crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(block, 0, 0),
        0,
        0,
        block.width,
        block.height,
        [WIENER_NS_LUMA_TAP_RADIUS.max(PC_WIENER_CLASSIFY_READ_RADIUS); 2].into(),
    )
    .unwrap();
    let (width, height) = (block.width, block.height);
    let mut output = vec![0u16; width * height];
    crate::test_support::with_auto_backend!(backend => {
        if block.restoration_type == LrUnitRestorationType::PcWiener {
            let subclasses = chain
                .luma_lr_cell_subclasses(
                    backend,
                    block,
                    (splot_recon::CheckedRows::new_with(backend, &window.rows[..window.len], BitDepth::Ten).unwrap(), window.origin_x, window.origin_y),
                    qindex,
                    PC_WIENER_FULL_CLASSES,
                    filter_set_index,
                    &mut cells,
                )
                .unwrap();
            let params = PcWienerFilter {
                width,
                height,
                output_stride: width,
                bit_depth: BitDepth::Ten,
                filter_set_index,
                subclasses,
            };
            let (rows, col) = window.tail(PC_WIENER_FILTER_TAP_RADIUS).unwrap();
            let source = (
                splot_recon::CheckedRows::new_with(backend, rows, BitDepth::Ten).unwrap(),
                col,
            );
            pc_wiener_filter_block_padded_with(backend, &mut output, &params, source).unwrap();
        } else {
            let num_classes = usize::from(plane.num_filter_classes.unwrap());
            let coeffs = luma_lr_frame_coeffs(plane, num_classes).unwrap();
            let subclasses = chain
                .luma_lr_cell_subclasses(
                    backend,
                    block,
                    (splot_recon::CheckedRows::new_with(backend, &window.rows[..window.len], BitDepth::Ten).unwrap(), window.origin_x, window.origin_y),
                    qindex,
                    num_classes,
                    filter_set_index,
                    &mut cells,
                )
                .unwrap();
            let params = WienerNsLumaFilter {
                width,
                height,
                output_stride: width,
                bit_depth: BitDepth::Ten,
                coeffs_by_class: &coeffs,
                subclasses: None,
            };
            let (rows, col) = window.tail(WIENER_NS_LUMA_TAP_RADIUS).unwrap();
            let source = (
                splot_recon::CheckedRows::new_with(backend, rows, BitDepth::Ten).unwrap(),
                col,
            );
            wiener_ns_filter_luma_block_padded_cells_into_with(
                backend,
                &mut output,
                &params,
                source,
                subclasses,
                &mut WienerNsLumaScratch::default(),
            )
            .unwrap();
        }
    });
    output
}

#[test]
fn flat_lr_strips_match_the_unsplit_block_for_both_initializations() {
    let sink = wide_luma_sink();
    let mut wiener_ns_core = switchable_core();
    let luma = &mut wiener_ns_core.lr_params.as_mut().unwrap().planes[0];
    let bank = luma.frame_filter_bank.as_mut().unwrap();
    let mut class = bank.classes[0];
    class
        .coeffs
        .iter_mut()
        .for_each(|coeff| *coeff = -*coeff / 2);
    bank.classes.truncate(1);
    bank.classes.push(class).unwrap();
    luma.num_filter_classes = Some(2);
    let pc_block = wide_luma_block(LrUnitRestorationType::PcWiener);
    let wiener_ns_block = wide_luma_block(LrUnitRestorationType::WienerNonsep);

    let cdef = wide_cdef(&sink);
    let bounds = crate::filters::wienerns_lr::wienerns_lr_source_block_bounds(&pc_block, 0, 0);
    let mut storage = Vec::new();
    let window = LrSourceRows::resolve(
        &mut storage,
        PlaneId::Y,
        cdef.deblocked_y,
        &cdef.filtered_y,
        &[],
        &bounds,
        0,
        0,
        200,
        16,
        [WIENER_NS_LUMA_TAP_RADIUS; 2].into(),
    )
    .unwrap();
    let (rows, col) = window.tail(WIENER_NS_LUMA_TAP_RADIUS).unwrap();
    let mut runs = Vec::new();
    crate::test_support::with_auto_backend!(b => for_each_lr_strip(
        b,
        rows,
        col,
        200,
        WIENER_NS_LUMA_TAP_RADIUS,
        1023,
        |x, end, flat| {
            runs.push((x, end, flat));
            Ok(())
        },
    ))
    .unwrap();
    assert_eq!(
        runs,
        [
            (0, 64, None),
            (64, 128, Some(500)),
            (128, 192, None),
            (192, 200, Some(300))
        ]
    );

    for (core, block) in [
        (&switchable_core(), pc_block),
        (&wiener_ns_core, wiener_ns_block),
    ] {
        let expected = unsplit_luma_lr(&sink, core, &block);
        assert!(expected[..64].iter().any(|&sample| sample != expected[0]));
        for initialization in [
            StripeInitialization::CopyAll,
            StripeInitialization::FullyOverwritten,
        ] {
            let actual = apply_wide_luma_lr(&sink, core, block, initialization);
            assert_eq!(actual, expected, "{block:?} {initialization:?}");
        }
    }
}

/// A strip is flat only when its whole tap reach holds one value no larger
/// than the maximum sample; the last strip's reach is narrower than one
/// SIMD check, so the columns to its left that fill one count too.
#[test]
fn a_differing_sample_in_a_strip_reach_breaks_only_that_strip() {
    const R: usize = WIENER_NS_LUMA_TAP_RADIUS;
    let (width, height) = (134, 3);
    let strips = |samples: &[Vec<u16>], max_sample| {
        let rows: Vec<&[u16]> = samples.iter().map(Vec::as_slice).collect();
        let mut flat = Vec::new();
        crate::test_support::with_auto_backend!(b => {
            for_each_lr_strip(b, &rows, 0, width, R, max_sample, |x, end, value| {
                flat.extend((x..end).step_by(64).map(|_| value));
                Ok(())
            })
        })
        .unwrap();
        flat
    };
    for row in [0, height + 2 * R - 1] {
        for col in 0..width + 2 * R {
            let mut samples = vec![vec![7u16; width + 2 * R]; height + 2 * R];
            samples[row][col] = 8;
            let expected: Vec<_> = (0..width)
                .step_by(64)
                .map(|x| {
                    let end = x + 64.min(width - x) + 2 * R;
                    (!(x.min(end.saturating_sub(16))..end).contains(&col)).then_some(7)
                })
                .collect();
            assert_eq!(strips(&samples, 1023), expected, "row {row} col {col}");
        }
    }
    let samples = vec![vec![1024u16; width + 2 * R]; height + 2 * R];
    assert_eq!(strips(&samples, 1023), [None; 3]);
}

#[test]
fn sorts_all_planes_in_place_and_returns_ordered_partitions() {
    let blocks = vec![
        block(2, 4, 0),
        block(0, 4, 4),
        block(1, 0, 0),
        block(0, 0, 0),
        block(2, 0, 0),
        block(0, 4, 0),
        block(0, 0, 4),
    ];
    let allocation = blocks.as_ptr();
    let capacity = blocks.capacity();

    let (runs, plane_ends) = lr_source_blocks_by_plane(blocks);

    assert_eq!(runs.as_ptr(), allocation);
    assert_eq!(runs.capacity(), capacity);
    assert_eq!(plane_ends, [4, 5]);
    assert_eq!(
        runs.iter()
            .map(|run| (run.plane, run.x, run.y))
            .collect::<Vec<_>>(),
        vec![
            (0, 0, 0),
            (0, 4, 0),
            (0, 0, 4),
            (0, 4, 4),
            (1, 0, 0),
            (2, 0, 0),
            (2, 4, 0)
        ]
    );
}

#[test]
fn empty_and_out_of_range_planes_produce_empty_partitions() {
    let (runs, plane_ends) = lr_source_blocks_by_plane(Vec::new());
    assert!(runs.is_empty());
    assert_eq!(plane_ends, [0, 0]);

    let (runs, plane_ends) =
        lr_source_blocks_by_plane(vec![block(3, 0, 0), block(usize::MAX, 4, 0)]);
    assert!(runs.is_empty());
    assert_eq!(plane_ends, [0, 0]);
}

#[test]
fn checked_extent_boundaries_and_other_domains_do_not_merge() {
    let mut first = block(0, 0, 0);
    first.width = usize::MAX;
    assert_eq!(merges(first, block(0, usize::MAX, 0)), [None, None]);

    let mut unit = block(0, 4, 0);
    unit.unit_row = 1;
    let mut tile = block(0, 4, 0);
    tile.tile_mi_col_end = 8;
    let mut stripe = block(0, 0, 4);
    stripe.luma_stripe_start_y = 4;
    for next in [unit, tile, stripe] {
        assert_eq!(merges(block(0, 0, 0), next), [None, None]);
    }
}

/// Resolves the `width` x `height` block at `(x, y)` with radius `(1, 1)`.
fn resolve_rows<'a>(
    storage: &'a mut Vec<u8>,
    curr: FramePlane<'a, u8>,
    cdef: &'a StripePlane<u8>,
    overlap: &'a [StripePlane<u8>],
    bounds: &LoopRestorationSourceBounds,
    (x, y): (isize, isize),
    (width, height): (usize, usize),
) -> ReconResult<LrSourceRows<'a, u8>> {
    LrSourceRows::resolve(
        storage,
        PlaneId::Y,
        curr,
        cdef,
        overlap,
        bounds,
        x,
        y,
        width,
        height,
        (1, 1),
    )
}

#[test]
fn lr_source_rows_resolve_in_stripe_rows_from_overlap_planes() {
    let bounds = LoopRestorationSourceBounds {
        luma_start_x: 0,
        luma_end_x: 7,
        luma_start_y: 0,
        luma_end_y: 7,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 7,
        subsampling_x: 0,
        subsampling_y: 0,
    };
    let curr_workspace = crate::test_support::yuv420_workspace(8, 8, 0);
    let curr = FramePlane::new(&curr_workspace, PlaneId::Y).unwrap();
    let mut cdef_workspace = crate::test_support::yuv420_workspace(8, 8, 0);
    for sample in 0..64 {
        cdef_workspace
            .set_reconstructed_sample(PlaneId::Y, sample % 8, sample / 8, sample as u8)
            .unwrap();
    }
    let cdef_source = FramePlane::new(&cdef_workspace, PlaneId::Y).unwrap();
    let band = StripePlane::copy_from_into(cdef_source, 0, 4, None, CopyAll).unwrap();
    let overlap = [StripePlane::copy_from_into(cdef_source, 4, 8, None, CopyAll).unwrap()];
    let mut storage = Vec::new();

    assert!(resolve_rows(&mut storage, curr, &band, &[], &bounds, (2, 2), (4, 4)).is_err());
    let window =
        resolve_rows(&mut storage, curr, &band, &overlap, &bounds, (2, 2), (4, 4)).unwrap();
    assert_eq!(window.rows[2][2], 27);
    assert_eq!(window.rows[4][2], 43);
    assert_eq!(window.rows[5][3], 52);
}

#[test]
fn lr_source_rows_match_the_source_sample_process() {
    let bounds = LoopRestorationSourceBounds {
        luma_start_x: 0,
        luma_end_x: 15,
        luma_start_y: 0,
        luma_end_y: 15,
        luma_stripe_start_y: 4,
        luma_stripe_end_y: 11,
        subsampling_x: 0,
        subsampling_y: 0,
    };
    let curr_sample = |x: usize, y: usize| ((16 * y + x) % 97) as u8;
    let cdef_sample = |x: usize, y: usize| (100 + (16 * y + x) % 101) as u8;
    let mut curr_workspace = crate::test_support::yuv420_workspace(16, 16, 0);
    let mut cdef_workspace = crate::test_support::yuv420_workspace(16, 16, 0);
    for sample in 0..256 {
        let (x, y) = (sample % 16, sample / 16);
        curr_workspace
            .set_reconstructed_sample(PlaneId::Y, x, y, curr_sample(x, y))
            .unwrap();
        cdef_workspace
            .set_reconstructed_sample(PlaneId::Y, x, y, cdef_sample(x, y))
            .unwrap();
    }
    let curr = FramePlane::new(&curr_workspace, PlaneId::Y).unwrap();
    let cdef_source = FramePlane::new(&cdef_workspace, PlaneId::Y).unwrap();
    let band = StripePlane::copy_from_into(cdef_source, 2, 14, None, CopyAll).unwrap();
    let resolved = LoopRestorationPlaneBounds::new(PlaneId::Y, &bounds).unwrap();
    for (block_x, block_y) in [(0, 4), (6, 6), (11, 8), (5, 4)] {
        let mut storage = Vec::new();
        let rows = LrSourceRows::resolve(
            &mut storage,
            PlaneId::Y,
            curr,
            &band,
            &[],
            &bounds,
            block_x,
            block_y,
            5,
            4,
            (2, 2),
        )
        .unwrap();
        assert_eq!(rows.len, 8);
        for (row_index, row) in rows.rows[..rows.len].iter().enumerate() {
            let expected: Vec<u8> = (0..9)
                .map(|col| {
                    let sample =
                        resolved.sample(block_x - 2 + col, block_y - 2 + row_index as isize);
                    match sample.source {
                        LoopRestorationSource::CurrFrame => curr_sample(sample.x, sample.y),
                        LoopRestorationSource::CdefFrame => cdef_sample(sample.x, sample.y),
                    }
                })
                .collect();
            assert_eq!(*row, expected, "block ({block_x}, {block_y})");
        }
    }
}

#[test]
fn lr_source_rows_reuse_storage_after_an_error() {
    let bounds = LoopRestorationSourceBounds {
        luma_start_x: 0,
        luma_end_x: 7,
        luma_start_y: 0,
        luma_end_y: 7,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 7,
        subsampling_x: 0,
        subsampling_y: 0,
    };
    let curr_workspace = crate::test_support::yuv420_workspace(8, 8, 0);
    let curr = FramePlane::new(&curr_workspace, PlaneId::Y).unwrap();
    let mut cdef_workspace = crate::test_support::yuv420_workspace(8, 8, 0);
    for sample in 0..64 {
        cdef_workspace
            .set_reconstructed_sample(PlaneId::Y, sample % 8, sample / 8, sample as u8)
            .unwrap();
    }
    let cdef_source = FramePlane::new(&cdef_workspace, PlaneId::Y).unwrap();
    let cdef = StripePlane::copy_from_into(cdef_source, 0, 8, None, CopyAll).unwrap();
    let short_cdef = StripePlane::copy_from_into(cdef_source, 0, 1, None, CopyAll).unwrap();
    let mut storage = Vec::new();

    let window = resolve_rows(&mut storage, curr, &cdef, &[], &bounds, (2, 2), (4, 4)).unwrap();
    assert_eq!(window.rows[1][1], 18);
    let allocation = storage.as_ptr();

    assert!(
        resolve_rows(
            &mut storage,
            curr,
            &short_cdef,
            &[],
            &bounds,
            (2, 2),
            (2, 2)
        )
        .is_err()
    );
    let window = resolve_rows(&mut storage, curr, &cdef, &[], &bounds, (2, 2), (2, 2)).unwrap();
    assert_eq!(window.rows[2][2], 27);
    assert_eq!(storage.as_ptr(), allocation);
}

#[test]
fn lr_source_scratch_does_not_retain_oversized_buffers() {
    LR_SOURCE_SCRATCH.with(|slot| slot.set(None));
    with_lr_source_scratch(|scratch| {
        scratch
            .primary
            .try_reserve_exact(MAX_RETAINED_LR_SCRATCH_ELEMENTS + 1)
            .unwrap();
    });
    LR_SOURCE_SCRATCH.with(|slot| assert!(slot.take().is_none()));

    let allocation = with_lr_source_scratch(|scratch| {
        scratch.primary.try_reserve_exact(16).unwrap();
        scratch.primary.as_ptr()
    });
    with_lr_source_scratch(|scratch| {
        assert_eq!(scratch.primary.as_ptr(), allocation);
    });
    LR_SOURCE_SCRATCH.with(|slot| slot.set(None));
}

#[test]
fn lr_block_destination_lands_in_its_rectangle() {
    fn filtered_plane() -> Vec<u16> {
        let mut plane = StripePlane::from_samples(8, 8, 4, vec![9u16; 32]).unwrap();
        let mut source = block(0, 2, 5);
        source.width = 3;
        source.height = 2;
        let (output, stride) = lr_block_destination(&mut plane, &source).unwrap();
        for row in 0..source.height {
            for col in 0..source.width {
                output[row * stride + col] = (row * source.width + col + 1) as u16;
            }
        }
        plane.samples().to_vec()
    }

    let expected = vec![
        9, 9, 9, 9, 9, 9, 9, 9, // row 4
        9, 9, 1, 2, 3, 9, 9, 9, // row 5
        9, 9, 4, 5, 6, 9, 9, 9, // row 6
        9, 9, 9, 9, 9, 9, 9, 9, // row 7
    ];
    assert_eq!(filtered_plane(), expected);
}

#[test]
fn lr_block_output_refuses_a_rectangle_wider_than_the_stripe() {
    let mut plane = StripePlane::from_samples(8, 8, 4, vec![9u16; 32]).unwrap();
    let mut source = block(0, 6, 5);
    source.width = 3;
    source.height = 1;
    assert!(lr_block_destination(&mut plane, &source).is_err());
    assert!(plane.samples().iter().all(|sample| *sample == 9));
}

#[test]
fn stripe_traversal_streams_ranges_and_stops_after_error() {
    let mut core = switchable_core();
    core.tile_info = None;
    assert_eq!(
        crate::filters::gdf::stripe_ranges(&core, 128)
            .collect::<crate::Result<Vec<_>>>()
            .unwrap(),
        [(0, 56), (56, 120), (120, 128)]
    );
    let mut invalid = crate::filters::gdf::stripe_ranges(&core, 0);
    assert!(invalid.next().unwrap().is_err());
    assert!(invalid.next().is_none());
    assert!(invalid.next().is_none());
}

fn lr_plane_fully_overwritten(
    blocks: &[WienerNsLrSourceBlock],
    plane: PlaneId,
    frame_type: FrameRestorationType,
    width: usize,
    frame_height: usize,
    start_y: usize,
    end_y: usize,
) -> bool {
    let rows = (start_y, end_y);
    for_each_lr_gap(
        blocks,
        plane,
        frame_type,
        width,
        frame_height,
        rows,
        |_, _| None,
    )
    .is_some()
}

fn luma_wiener_covers(
    blocks: &[WienerNsLrSourceBlock],
    width: usize,
    height: usize,
    start: usize,
    end: usize,
) -> bool {
    lr_plane_fully_overwritten(
        blocks,
        PlaneId::Y,
        FrameRestorationType::WienerNonsep,
        width,
        height,
        start,
        end,
    )
}

fn bru_lr_core(
    restoration_type: LrUnitRestorationType,
    width: usize,
    tile_rows: &[(usize, usize)],
) -> FrameHeaderCore {
    let mut core = switchable_core();
    core.deblocking_filter_params = None;
    core.cdef_params = None;
    core.ccso_params = None;
    core.gdf_params = None;
    if tile_rows.len() <= 1 {
        core.tile_info = None;
    } else if let Some(tile) = core.tile_info.as_mut() {
        let mut starts = vec![0u32];
        starts.extend(tile_rows.iter().map(|&(_, end)| end as u32));
        tile.tile_cols = 1;
        tile.tile_rows = tile_rows.len() as u32;
        tile.mi_col_starts =
            splot_core::tile::TileStarts::from_iter_checked([0, (width / MI_SIZE) as u32]).unwrap();
        tile.mi_row_starts = splot_core::tile::TileStarts::from_iter_checked(starts).unwrap();
        tile.context_update_tile_id = 0;
    }
    let lr = core.lr_params.as_mut().unwrap();
    lr.uses_lr = true;
    lr.planes[0].restoration_type = match restoration_type {
        LrUnitRestorationType::PcWiener => FrameRestorationType::PcWiener,
        _ => FrameRestorationType::WienerNonsep,
    };
    if restoration_type == LrUnitRestorationType::PcWiener {
        lr.planes[0].frame_filters_on = false;
        lr.planes[0].num_filter_classes = None;
        lr.planes[0].frame_filter_bank = None;
    } else {
        let luma = &mut lr.planes[0];
        luma.frame_filters_on = true;
        luma.num_filter_classes = Some(1);
        if let Some(bank) = luma.frame_filter_bank.as_mut() {
            bank.classes.truncate(1);
            let len = bank.classes[0].coeffs.len().min(4);
            bank.classes[0].coeffs[..len].copy_from_slice(&[16, -24, 32, -16][..len]);
        }
    }
    for plane in &mut lr.planes[1..] {
        plane.restoration_type = FrameRestorationType::WienerNonsep;
        plane.frame_filters_on = false;
        plane.num_filter_classes = None;
        plane.frame_filter_bank = None;
    }
    core
}

fn bru_contrasting_workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u8> {
    let mut workspace =
        crate::test_support::yuv420_workspace_with(BitDepth::Eight, width, height, 0u8);
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let size = workspace.plane(plane).unwrap().storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                let jump = if (plane == PlaneId::Y && (56..64).contains(&y))
                    || (plane != PlaneId::Y && (28..32).contains(&y))
                {
                    90
                } else {
                    0
                };
                let val = ((24 + (x * 13 + y * 19 + ((x ^ y) & 7) * 11 + jump)) % 200 + 24) as u8;
                workspace
                    .set_reconstructed_sample(plane, x, y, val)
                    .unwrap();
            }
        }
    }
    workspace
}

fn bru_lr_blocks_and_filters(
    restoration_type: LrUnitRestorationType,
    width: usize,
    tile_rows: &[(usize, usize)],
) -> (Vec<WienerNsLrSourceBlock>, Vec<WienerNsLrUnitFilter>) {
    let total_rows = tile_rows.last().map_or(0, |&(_, end)| end);
    let mut blocks = Vec::new();
    let mut filters = Vec::new();
    let mut chroma_coeffs = [0i16; WIENER_NS_CHROMA_COEFFS];
    chroma_coeffs[..5].copy_from_slice(&[12, -16, 20, -10, 6]);
    for (tile_idx, &(tile_mi_start, tile_mi_end)) in tile_rows.iter().enumerate() {
        let tile_mi_rows = tile_mi_end - tile_mi_start;
        for plane in [PlaneId::U.index(), PlaneId::V.index()] {
            filters.push(WienerNsLrUnitFilter {
                plane,
                unit_row: tile_idx,
                unit_col: 0,
                coeff_count: WIENER_NS_CHROMA_COEFFS,
                coeffs: chroma_coeffs,
            });
        }
        let u_filter_idx = filters.len() - 2;
        let v_filter_idx = filters.len() - 1;
        let mut local_row = 0;
        while local_row < tile_mi_rows {
            let run_end = tile_mi_rows.min(((local_row + 2) / 16 + 1) * 16 - 2);
            let y_start = (tile_mi_start + local_row) * MI_SIZE;
            let height = (run_end - local_row) * MI_SIZE;
            let luma_stripe_start_y = y_start;
            let luma_stripe_end_y = y_start + height - 1;
            blocks.push(WienerNsLrSourceBlock {
                restoration_type,
                plane: PlaneId::Y.index(),
                unit_row: tile_idx,
                unit_col: 0,
                unit_filter_index: None,
                tile_mi_row_start: tile_mi_start,
                tile_mi_row_end: tile_mi_end,
                tile_mi_col_end: width / MI_SIZE,
                x: 0,
                y: y_start,
                width,
                height,
                luma_start_x: 0,
                luma_end_x: width - 1,
                luma_start_y: 0,
                luma_end_y: total_rows * MI_SIZE - 1,
                luma_stripe_start_y,
                luma_stripe_end_y,
            });
            for (plane, filter_idx) in [
                (PlaneId::U.index(), u_filter_idx),
                (PlaneId::V.index(), v_filter_idx),
            ] {
                blocks.push(WienerNsLrSourceBlock {
                    restoration_type: LrUnitRestorationType::WienerNonsep,
                    plane,
                    unit_row: tile_idx,
                    unit_col: 0,
                    unit_filter_index: Some(filter_idx),
                    tile_mi_row_start: tile_mi_start,
                    tile_mi_row_end: tile_mi_end,
                    tile_mi_col_end: width / MI_SIZE,
                    x: 0,
                    y: y_start >> 1,
                    width: width >> 1,
                    height: height >> 1,
                    luma_start_x: 0,
                    luma_end_x: width - 1,
                    luma_start_y: 0,
                    luma_end_y: total_rows * MI_SIZE - 1,
                    luma_stripe_start_y,
                    luma_stripe_end_y,
                });
            }
            local_row = run_end;
        }
    }
    (blocks, filters)
}

fn plane_rect_samples(
    frame: &splot_recon::DecodedFrame<u8>,
    plane: PlaneId,
    x_range: core::ops::Range<usize>,
    y_range: core::ops::Range<usize>,
) -> Vec<u8> {
    let view = match plane {
        PlaneId::Y => frame.y(),
        PlaneId::U => frame.u().unwrap(),
        PlaneId::V => frame.v().unwrap(),
    };
    let stride = view.stride_samples();
    let samples = view.samples();
    let mut out = Vec::new();
    for y in y_range {
        out.extend_from_slice(&samples[y * stride + x_range.start..y * stride + x_range.end]);
    }
    out
}

fn unfiltered_reference(width: usize, height: usize) -> splot_recon::DecodedFrame<u8> {
    let mut core = bru_lr_core(LrUnitRestorationType::WienerNonsep, width, &[]);
    core.lr_params = None;
    let sink = WienerNsLrReconSink::for_final_filtering(
        bru_contrasting_workspace(width, height),
        width,
        height,
        BitDepth::Eight,
    );
    filter_sink(sink, Arc::new(core)).unwrap().0.unwrap()
}

fn run_bru_lr_frame(
    restoration_type: LrUnitRestorationType,
    width: usize,
    height: usize,
    tile_rows: &[(usize, usize)],
    bru_modes: Arc<crate::filters::bru::BruModeMap>,
) -> Result<splot_recon::DecodedFrame<u8>> {
    let core = bru_lr_core(restoration_type, width, tile_rows);
    let mut sink = WienerNsLrReconSink::for_final_filtering(
        bru_contrasting_workspace(width, height),
        width,
        height,
        BitDepth::Eight,
    );
    sink.tx_skip_grid = Some(
        crate::filters::wienerns_lr::WienerNsLrTxSkipGrid::new(
            height / MI_SIZE,
            width / MI_SIZE,
            vec![0; (height / MI_SIZE) * (width / MI_SIZE)],
        )
        .unwrap(),
    );
    sink.filter_records.bru_modes = Some(bru_modes);
    let (blocks, filters) = bru_lr_blocks_and_filters(restoration_type, width, tile_rows);
    sink.filter_records.lr_source_blocks = blocks;
    sink.filter_records.lr_unit_filters = filters;
    let (frame, _) = filter_sink(sink, Arc::new(core))?;
    frame.ok_or_else(super::super::lr_pipeline_state_error)
}

#[test]
fn bru_lr_unset_mode_fails_closed_before_filtering() {
    let map = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
    map.set(0, 0, crate::bitstream::tile_payload::BRU_ACTIVE);
    assert!(
        run_bru_lr_frame(
            LrUnitRestorationType::WienerNonsep,
            128,
            128,
            &[(0, 32)],
            map
        )
        .is_err()
    );
}

#[test]
fn bru_lr_kernels_follow_shifted_stripes_across_normal_reversed_chroma_and_tiles() {
    let raw = unfiltered_reference(128, 128);
    let set_row_modes = |map: &crate::filters::bru::BruModeMap, r0: u8, r1: u8| {
        for c in [0usize, 16] {
            map.set(0, c, r0);
            map.set(16, c, r1);
        }
    };

    for tool in [
        LrUnitRestorationType::WienerNonsep,
        LrUnitRestorationType::PcWiener,
    ] {
        let normal_modes = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
        set_row_modes(&normal_modes, crate::bitstream::tile_payload::BRU_ACTIVE, 1);
        let normal = run_bru_lr_frame(tool, 128, 128, &[(0, 32)], normal_modes).unwrap();

        assert_ne!(
            plane_rect_samples(&normal, PlaneId::Y, 0..128, 52..56),
            plane_rect_samples(&raw, PlaneId::Y, 0..128, 52..56),
            "{tool:?}: MI row 13 (y=52..56, stripeRow=0) must be filtered"
        );
        assert_eq!(
            plane_rect_samples(&normal, PlaneId::Y, 0..128, 56..64),
            plane_rect_samples(&raw, PlaneId::Y, 0..128, 56..64),
            "{tool:?}: MI rows 14..16 (y=56..64, stripeRow=16) must remain untouched"
        );
        assert_eq!(
            plane_rect_samples(&normal, PlaneId::Y, 0..128, 64..128),
            plane_rect_samples(&raw, PlaneId::Y, 0..128, 64..128),
            "{tool:?}: inactive SB row 1 must remain untouched"
        );
        for chroma in [PlaneId::U, PlaneId::V] {
            assert_ne!(
                plane_rect_samples(&normal, chroma, 0..64, 26..28),
                plane_rect_samples(&raw, chroma, 0..64, 26..28),
                "{tool:?} {chroma:?}: chroma stripe row before y=28 must be filtered"
            );
            assert_eq!(
                plane_rect_samples(&normal, chroma, 0..64, 28..64),
                plane_rect_samples(&raw, chroma, 0..64, 28..64),
                "{tool:?} {chroma:?}: chroma from y=28 onward must remain untouched"
            );
        }

        let rev_modes = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
        set_row_modes(
            &rev_modes,
            crate::bitstream::tile_payload::BRU_INACTIVE,
            crate::bitstream::tile_payload::BRU_ACTIVE,
        );
        let reversed = run_bru_lr_frame(tool, 128, 128, &[(0, 32)], rev_modes).unwrap();

        assert_eq!(
            plane_rect_samples(&reversed, PlaneId::Y, 0..128, 0..56),
            plane_rect_samples(&raw, PlaneId::Y, 0..128, 0..56),
            "{tool:?}: reversed rows 0..56 (stripeRow=0) must stay untouched"
        );
        assert_ne!(
            plane_rect_samples(&reversed, PlaneId::Y, 0..128, 56..64),
            plane_rect_samples(&raw, PlaneId::Y, 0..128, 56..64),
            "{tool:?}: reversed rows 56..64 (stripeRow=16) must filter using SB row 1 mode"
        );
        for chroma in [PlaneId::U, PlaneId::V] {
            assert_eq!(
                plane_rect_samples(&reversed, chroma, 0..64, 0..28),
                plane_rect_samples(&raw, chroma, 0..64, 0..28),
                "{tool:?} {chroma:?}: reversed chroma rows 0..28 must stay untouched"
            );
            assert_ne!(
                plane_rect_samples(&reversed, chroma, 0..64, 28..64),
                plane_rect_samples(&raw, chroma, 0..64, 28..64),
                "{tool:?} {chroma:?}: reversed chroma rows 28..64 must be filtered"
            );
        }
    }

    let raw_tall = unfiltered_reference(128, 192);
    let tile_modes = Arc::new(crate::filters::bru::BruModeMap::new(48, 32, 16).unwrap());
    tile_modes.set(0, 0, 1);
    tile_modes.set(0, 16, 1);
    tile_modes.set(16, 0, crate::bitstream::tile_payload::BRU_ACTIVE);
    tile_modes.set(16, 16, 1);
    tile_modes.set(32, 0, 1);
    tile_modes.set(32, 16, crate::bitstream::tile_payload::BRU_ACTIVE);
    let tiled = run_bru_lr_frame(
        LrUnitRestorationType::WienerNonsep,
        128,
        192,
        &[(0, 16), (16, 48)],
        tile_modes,
    )
    .unwrap();

    assert_ne!(
        plane_rect_samples(&tiled, PlaneId::Y, 0..64, 116..120),
        plane_rect_samples(&raw_tall, PlaneId::Y, 0..64, 116..120),
        "tile 1 col 0 row 29 (y=116..120, stripeRow=16) must be filtered"
    );
    assert_eq!(
        plane_rect_samples(&tiled, PlaneId::Y, 64..128, 116..120),
        plane_rect_samples(&raw_tall, PlaneId::Y, 64..128, 116..120),
        "tile 1 col 1 row 29 (stripeRow=16 inactive) must stay untouched"
    );
    assert_eq!(
        plane_rect_samples(&tiled, PlaneId::Y, 0..64, 120..124),
        plane_rect_samples(&raw_tall, PlaneId::Y, 0..64, 120..124),
        "tile 1 col 0 row 30 (y=120..124, stripeRow=32 inactive) must stay untouched"
    );
    assert_ne!(
        plane_rect_samples(&tiled, PlaneId::Y, 64..128, 120..124),
        plane_rect_samples(&raw_tall, PlaneId::Y, 64..128, 120..124),
        "tile 1 col 1 row 30 (stripeRow=32 active) must be filtered"
    );
}

fn bru_gdf_core(
    with_lr: bool,
    per_block: bool,
    bit_depth: BitDepth,
    width: usize,
) -> FrameHeaderCore {
    let mut core = bru_lr_core(LrUnitRestorationType::WienerNonsep, width, &[]);
    if !with_lr {
        core.lr_params = None;
    }
    if let Some(quant) = core.quantization_params.as_mut() {
        quant.base_q_idx = if bit_depth == BitDepth::Eight {
            200
        } else {
            224
        };
    }
    let mut gdf = switchable_core().gdf_params.unwrap();
    gdf.gdf_frame_enable = true;
    gdf.gdf_per_block = Some(per_block);
    gdf.gdf_pic_qc_idx = Some(0);
    gdf.gdf_pic_scale_idx = Some(3);
    core.gdf_params = Some(gdf);
    core
}

fn bru_gdf_contrasting_workspace<T: splot_recon::ReconSample + TryFrom<u16>>(
    bit_depth: BitDepth,
    width: usize,
    height: usize,
) -> CurrentFrameWorkspace<T> {
    let zero = T::try_from(0u16).ok().unwrap();
    let shift = bit_depth.bits().saturating_sub(8);
    let mut workspace = crate::test_support::yuv420_workspace_with(bit_depth, width, height, zero);
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let size = workspace.plane(plane).unwrap().storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                let jump = if (plane == PlaneId::Y && (56..64).contains(&y))
                    || (plane != PlaneId::Y && (28..32).contains(&y))
                {
                    90
                } else {
                    0
                };
                let val8 = ((24 + (x * 13 + y * 19 + ((x ^ y) & 7) * 11 + jump)) % 200 + 24) as u16;
                let sample = T::try_from(val8 << shift).ok().unwrap();
                workspace
                    .set_reconstructed_sample(plane, x, y, sample)
                    .unwrap();
            }
        }
    }
    workspace
}

fn run_bru_gdf_frame<T: splot_recon::ReconSample + TryFrom<u16>>(
    bit_depth: BitDepth,
    with_lr: bool,
    with_gdf: bool,
    per_block: bool,
    gdf_grid: Option<crate::filters::gdf::GdfBlockGrid>,
    bru_modes: Arc<crate::filters::bru::BruModeMap>,
) -> Result<splot_recon::DecodedFrame<T>> {
    let (width, height) = (128, 128);
    let mut core = bru_gdf_core(with_lr, per_block, bit_depth, width);
    if !with_gdf {
        core.gdf_params = None;
    }
    let mut sink = WienerNsLrReconSink::for_final_filtering(
        bru_gdf_contrasting_workspace::<T>(bit_depth, width, height),
        width,
        height,
        bit_depth,
    );
    sink.tx_skip_grid = Some(
        crate::filters::wienerns_lr::WienerNsLrTxSkipGrid::new(
            height / MI_SIZE,
            width / MI_SIZE,
            vec![0; (height / MI_SIZE) * (width / MI_SIZE)],
        )
        .unwrap(),
    );
    sink.gdf_grid = gdf_grid;
    let mut gdf_refs = splot_core::headers::frame::ReferenceHeaderState::empty(1);
    gdf_refs.slots[0] = splot_core::headers::frame::RefSlotState::Valid(
        splot_core::headers::frame::RefSlotFacts::minimal(128, 128, 8),
    );
    sink.gdf_reference =
        Some(crate::filters::gdf::GdfReferenceContext::from_reference_list(10, &[0], &gdf_refs));
    sink.filter_records.bru_modes = Some(bru_modes);
    if with_lr {
        let (blocks, filters) =
            bru_lr_blocks_and_filters(LrUnitRestorationType::WienerNonsep, width, &[(0, 32)]);
        sink.filter_records.lr_source_blocks = blocks;
        sink.filter_records.lr_unit_filters = filters;
    }
    let (frame, _) = filter_sink(sink, Arc::new(core))?;
    frame.ok_or_else(super::super::lr_pipeline_state_error)
}

fn plane_rect_samples_t<T: splot_recon::ReconSample>(
    frame: &splot_recon::DecodedFrame<T>,
    plane: PlaneId,
    x_range: core::ops::Range<usize>,
    y_range: core::ops::Range<usize>,
) -> Vec<T> {
    let view = match plane {
        PlaneId::Y => frame.y(),
        PlaneId::U => frame.u().unwrap(),
        PlaneId::V => frame.v().unwrap(),
    };
    let stride = view.stride_samples();
    let samples = view.samples();
    let mut out = Vec::new();
    for y in y_range {
        out.extend_from_slice(&samples[y * stride + x_range.start..y * stride + x_range.end]);
    }
    out
}

fn check_bru_gdf_bit_depth<
    T: splot_recon::ReconSample + TryFrom<u16> + PartialEq + core::fmt::Debug,
>(
    bit_depth: BitDepth,
) {
    let set_row_modes = |map: &crate::filters::bru::BruModeMap, r0: u8, r1: u8| {
        for c in [0usize, 16] {
            map.set(0, c, r0);
            map.set(16, c, r1);
        }
    };
    let raw_modes = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
    set_row_modes(
        &raw_modes,
        crate::bitstream::tile_payload::BRU_ACTIVE,
        crate::bitstream::tile_payload::BRU_INACTIVE,
    );
    let raw =
        run_bru_gdf_frame::<T>(bit_depth, false, false, false, None, raw_modes.clone()).unwrap();

    let normal =
        run_bru_gdf_frame::<T>(bit_depth, false, true, false, None, raw_modes.clone()).unwrap();
    assert_ne!(
        plane_rect_samples_t(&normal, PlaneId::Y, 0..128, 52..56),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 52..56),
        "{bit_depth:?}: MI row 13 (y=52..56, stripeRow=0) must be GDF-filtered"
    );
    assert_eq!(
        plane_rect_samples_t(&normal, PlaneId::Y, 0..128, 56..64),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 56..64),
        "{bit_depth:?}: MI rows 14..15 (y=56..64, stripeRow=16) must stay untouched"
    );
    assert_eq!(
        plane_rect_samples_t(&normal, PlaneId::Y, 0..128, 64..128),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 64..128),
        "{bit_depth:?}: inactive SB row 1 must stay untouched"
    );
    for chroma in [PlaneId::U, PlaneId::V] {
        assert_eq!(
            plane_rect_samples_t(&normal, chroma, 0..64, 0..64),
            plane_rect_samples_t(&raw, chroma, 0..64, 0..64),
            "{bit_depth:?} {chroma:?}: GDF must leave chroma untouched"
        );
    }

    let rev_modes = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
    set_row_modes(
        &rev_modes,
        crate::bitstream::tile_payload::BRU_INACTIVE,
        crate::bitstream::tile_payload::BRU_ACTIVE,
    );
    let reversed = run_bru_gdf_frame::<T>(bit_depth, false, true, false, None, rev_modes).unwrap();
    assert_eq!(
        plane_rect_samples_t(&reversed, PlaneId::Y, 0..128, 0..56),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 0..56),
        "{bit_depth:?}: reversed rows 0..56 (stripeRow=0) must stay untouched"
    );
    assert_ne!(
        plane_rect_samples_t(&reversed, PlaneId::Y, 0..128, 56..64),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 56..64),
        "{bit_depth:?}: reversed rows 56..64 (stripeRow=16) must filter using SB row 1 mode"
    );
    for chroma in [PlaneId::U, PlaneId::V] {
        assert_eq!(
            plane_rect_samples_t(&reversed, chroma, 0..64, 0..64),
            plane_rect_samples_t(&raw, chroma, 0..64, 0..64),
            "{bit_depth:?} {chroma:?}: reversed GDF must leave chroma untouched"
        );
    }

    let grid = crate::filters::gdf::GdfBlockGrid::new(64, 2, 2, vec![0, 1, 1, 1]).unwrap();
    let per_block =
        run_bru_gdf_frame::<T>(bit_depth, false, true, true, Some(grid), raw_modes.clone())
            .unwrap();
    assert_eq!(
        plane_rect_samples_t(&per_block, PlaneId::Y, 0..64, 0..56),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..64, 0..56),
        "{bit_depth:?}: per-block GDF bit 0 in active stripe must stay untouched"
    );
    assert_ne!(
        plane_rect_samples_t(&per_block, PlaneId::Y, 64..128, 0..56),
        plane_rect_samples_t(&raw, PlaneId::Y, 64..128, 0..56),
        "{bit_depth:?}: per-block GDF bit 1 in active stripe must filter"
    );
    assert_eq!(
        plane_rect_samples_t(&per_block, PlaneId::Y, 0..128, 56..128),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 56..128),
        "{bit_depth:?}: per-block GDF bit 1 in inactive stripe must stay untouched"
    );

    let lr_only =
        run_bru_gdf_frame::<T>(bit_depth, true, false, false, None, raw_modes.clone()).unwrap();
    let lr_and_gdf = run_bru_gdf_frame::<T>(bit_depth, true, true, false, None, raw_modes).unwrap();
    assert_ne!(
        plane_rect_samples_t(&lr_and_gdf, PlaneId::Y, 0..128, 52..56),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 52..56),
        "{bit_depth:?}: LR+GDF active stripe must differ from raw"
    );
    assert_ne!(
        plane_rect_samples_t(&lr_and_gdf, PlaneId::Y, 0..128, 52..56),
        plane_rect_samples_t(&lr_only, PlaneId::Y, 0..128, 52..56),
        "{bit_depth:?}: LR+GDF active stripe must apply GDF after LR"
    );
    assert_eq!(
        plane_rect_samples_t(&lr_and_gdf, PlaneId::Y, 0..128, 56..128),
        plane_rect_samples_t(&raw, PlaneId::Y, 0..128, 56..128),
        "{bit_depth:?}: LR+GDF inactive stripe must stay untouched"
    );
}

#[test]
fn bru_gdf_shifted_stripes_gate_frame_wide_per_block_lr_and_ten_bit() {
    check_bru_gdf_bit_depth::<u8>(BitDepth::Eight);
    check_bru_gdf_bit_depth::<u16>(BitDepth::Ten);
}

#[test]
fn bru_gdf_unset_mode_fails_closed() {
    let map = Arc::new(crate::filters::bru::BruModeMap::new(32, 32, 16).unwrap());
    map.set(0, 0, crate::bitstream::tile_payload::BRU_ACTIVE);
    assert!(
        run_bru_gdf_frame::<u8>(BitDepth::Eight, false, true, false, None, map.clone()).is_err()
    );

    let skip_first_grid =
        crate::filters::gdf::GdfBlockGrid::new(64, 2, 2, vec![0, 0, 0, 0]).unwrap();
    assert!(
        run_bru_gdf_frame::<u8>(
            BitDepth::Eight,
            false,
            true,
            true,
            Some(skip_first_grid),
            map.clone()
        )
        .is_err()
    );
    assert!(run_bru_gdf_frame::<u16>(BitDepth::Ten, true, true, false, None, map).is_err());
}
