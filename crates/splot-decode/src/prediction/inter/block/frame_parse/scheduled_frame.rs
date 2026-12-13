// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multi-row scheduled-frame exactness tests.
//!
//! Feature tracking: `INFRA-DECODE-FRAME-PIPELINING`.

#[cfg(test)]
mod tests {
    use crate::test_support::sha256::picture_digest;
    use crate::{DecodeContext, DecodeOptions, DecodeRuntimeConfig};
    use splot_parallel::ThreadCount;

    #[test]
    fn parser_continuations_are_send_at_both_sample_depths() {
        fn requires_send<T: Send>() {}
        requires_send::<crate::prediction::inter::frame_walk::PendingInterWalk>();
    }

    const MULTIROW_FIXTURE: &[u8] = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/\
         syn-2frame-multirow-inter-64x256-10bit-q100.ivf"
    );
    const DEBLOCK_FIXTURE: &[u8] = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/\
         syn-2frame-multirow-deblock-inter-64x256-10bit-q158.ivf"
    );
    const WIDE_THREE_FRAME_FIXTURE: &[u8] = include_bytes!(
        "../../../../../../../tests/conformance/vectors/valid/\
         syn-3frame-derived-smvp-96x64-q100.ivf"
    );
    #[test]
    fn per_row_admission_matches_serial_on_multirow_multistripe_inter()
    -> Result<(), Box<dyn std::error::Error>> {
        let serial = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
        let serial = serial.decode_frame_report_bytes(
            MULTIROW_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        let parallel = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(8usize)))?;
        let parallel = parallel.decode_frame_report_bytes(
            MULTIROW_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        assert_eq!(serial.frames[1].value, parallel.frames[1].value);
        assert_eq!(parallel.frames[1].visible_luma_height, 256);
        assert!(
            parallel.frames[1].visible_luma_height > 56,
            "fixture must retain multiple final-filter stripes"
        );
        Ok(())
    }

    #[test]
    fn scheduled_deblock_matches_serial_on_multirow_inter() -> Result<(), Box<dyn std::error::Error>>
    {
        let serial = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
        let serial = serial.decode_frame_report_bytes(
            DEBLOCK_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        let parallel = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(8usize)))?;
        let parallel = parallel.decode_frame_report_bytes(
            DEBLOCK_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        assert_eq!(serial.frames[1].value, parallel.frames[1].value);
        Ok(())
    }

    #[test]
    fn scheduled_wide_frame_matches_serial() -> Result<(), Box<dyn std::error::Error>> {
        let serial = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
        let serial = serial.decode_frame_report_bytes(
            WIDE_THREE_FRAME_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        let parallel = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(8usize)))?;
        let parallel = parallel.decode_frame_report_bytes(
            WIDE_THREE_FRAME_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )?;

        assert_eq!(serial.frames.len(), 3);
        assert_eq!(serial.frames.len(), parallel.frames.len());
        for (serial, parallel) in serial.frames.iter().zip(&parallel.frames) {
            assert_eq!(serial.value, parallel.value);
        }
        assert_eq!(parallel.frames[2].visible_luma_width, 96);
        Ok(())
    }

    /// Multi-tile frames: 1 thread keeps the fused tile loop, 8 threads run the
    /// split path, whose units arrive out of frame raster order.
    #[test]
    fn scheduled_multi_tile_frames_match_serial() -> Result<(), Box<dyn std::error::Error>> {
        let fixtures: [&[u8]; 6] = [
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-4frame-bawp-tile-column-256x128.ivf"
            ),
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-tip-output-deblock-2tile-mono-128x64-q160.ivf"
            ),
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-4tile-gdf-intra-128x128-q120.ivf"
            ),
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-gdf-2x2-tiles-intra-256x128.ivf"
            ),
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-wienerns-tilerows-intra-256x128.ivf"
            ),
            include_bytes!(
                "../../../../../../../tests/conformance/vectors/valid/\
                 syn-multi-tile-group-intra-256x128.ivf"
            ),
        ];
        let serial = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
        let parallel = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(8usize)))?;
        for fixture in fixtures {
            let serial = serial.decode_frame_report_bytes(
                fixture,
                DecodeOptions::default(),
                picture_digest,
            )?;
            let parallel = parallel.decode_frame_report_bytes(
                fixture,
                DecodeOptions::default(),
                picture_digest,
            )?;
            assert!(!serial.frames.is_empty());
            assert_eq!(serial.frames.len(), parallel.frames.len());
            for (serial, parallel) in serial.frames.iter().zip(&parallel.frames) {
                assert_eq!(serial.value, parallel.value);
            }
        }
        Ok(())
    }

    #[test]
    fn single_tile_chunked_suspend_resume_matches_continuous_parse()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::num::NonZeroUsize;
        use std::sync::Arc;

        use crate::bitstream::byte_stream::{UnitBytes, plan_byte_stream};
        use crate::bitstream::tile_payload::FrameQuantizerSnapshot;
        use crate::filters::wienerns_lr::FrameFilterRecords;
        use crate::prediction::inter::{
            FrameDecodeGeometry, FrameProductWriters, InterFrameStart, InterReferenceState,
            MotionFieldHandle, ParseProgress, ScheduledTileWorkspace, test_support,
        };
        use crate::support::decode_buffers::DecodeBuffers;
        use splot_core::types::ObuType;
        use splot_recon::BitDepth;

        let options = DecodeOptions::default();
        let (sequence, core) = test_support::fixture_sequence_and_key_core(MULTIROW_FIXTURE);
        let plan = plan_byte_stream(MULTIROW_FIXTURE, &options)?;
        let candidate = plan
            .frame_candidates_all()
            .find(|obu| obu.obu_type() == ObuType::ClosedLoopKey)
            .cloned()
            .ok_or("missing key candidate")?;
        let sequence = Arc::new(sequence);
        let core = Arc::new(core);
        let geometry = FrameDecodeGeometry::new(&core, &sequence, BitDepth::Ten, true)?;
        let unit = UnitBytes::new(Arc::new(MULTIROW_FIXTURE.to_vec()), 0);

        let start_walk = |buffers: &Arc<DecodeBuffers>| {
            let mut progress = ParseProgress::default();
            assert!(progress.reset(buffers));
            let parse_progress = Arc::new(progress);
            let mut workspace = ScheduledTileWorkspace::<u16>::default();
            let start = InterFrameStart {
                records: FrameFilterRecords::default(),
                candidate: candidate.clone(),
                core: Arc::clone(&core),
                sequence: Arc::clone(&sequence),
                options: &options,
                reference: Arc::new(InterReferenceState::<u16>::empty()?),
                bit_depth: BitDepth::Ten,
                geometry,
                motion: MotionFieldHandle::pending_with_layout(geometry.motion_layout()),
                parse_progress: Arc::clone(&parse_progress),
                quantizer: FrameQuantizerSnapshot::capture(),
                products: FrameProductWriters::fresh().expect("fresh product writers"),
            };
            let (_early, pending) = start.run(unit.clone(), &mut workspace)?;
            Ok::<_, crate::DecodeError>((parse_progress, pending))
        };

        let buffers_cont = DecodeBuffers::new();
        let (progress_cont, mut pending_cont) = start_walk(&buffers_cont)?;
        assert!(pending_cont.parse_units_while(NonZeroUsize::MAX, || true)?);
        let mut deferred_cont = pending_cont.finish()?;
        deferred_cont.publish_products()?;

        let buffers_step = DecodeBuffers::new();
        let (progress_step, mut pending_step) = start_walk(&buffers_step)?;
        let mut pauses = 0usize;
        while !pending_step.parse_units_while(NonZeroUsize::MIN, || false)? {
            pauses += 1;
        }
        assert!(
            pauses >= 3,
            "expected multi-row fixture to suspend and resume across superblock rows, got {pauses}"
        );
        let mut deferred_step = pending_step.finish()?;
        deferred_step.publish_products()?;

        let unit_count = progress_cont.cell().current();
        assert_eq!(progress_step.cell().current(), unit_count);
        assert!(unit_count >= 5);
        for index in 0..unit_count {
            let cont = progress_cont.take_row(index).ok_or("continuous row")?;
            let step = progress_step.take_row(index).ok_or("resumed row")?;
            assert_rows_match(&cont, &step);
        }
        assert_eq!(buffers_cont.live_units(), 0);
        assert_eq!(buffers_step.live_units(), 0);
        Ok(())
    }

    fn assert_rows_match(cont: &super::super::tile::ReconRow, step: &super::super::tile::ReconRow) {
        use super::super::tile::EntryState;

        assert_eq!(cont.ordinal, step.ordinal);
        assert_eq!(cont.tile, step.tile);
        assert!(cont.superblocks.len() <= 1 && step.superblocks.len() <= 1);
        assert_eq!(cont.intrabc_end, step.intrabc_end);
        assert_eq!(cont.superblocks.len(), step.superblocks.len());
        for (c_sb, s_sb) in cont.superblocks.iter().zip(&step.superblocks) {
            assert_eq!(c_sb.origin, s_sb.origin);
            assert_eq!(c_sb.entries, s_sb.entries);
            assert_eq!(c_sb.allow_extra_ibc_range, s_sb.allow_extra_ibc_range);
            assert_eq!(c_sb.bru_inactive, s_sb.bru_inactive);
        }
        assert_eq!(cont.entries.len(), step.entries.len());
        for (c_entry, s_entry) in cont.entries.iter().zip(&step.entries) {
            assert_eq!(c_entry.publication, s_entry.publication);
            assert_eq!(
                core::mem::discriminant(&c_entry.state),
                core::mem::discriminant(&s_entry.state)
            );
            if let (EntryState::Slot(c_slot), EntryState::Slot(s_slot)) =
                (&c_entry.state, &s_entry.state)
            {
                assert_eq!(c_slot, s_slot);
            }
        }
        assert_eq!(cont.slots.len(), step.slots.len());
        for (c_slot, s_slot) in cont.slots.iter().zip(&step.slots) {
            assert_eq!(
                core::mem::discriminant(c_slot),
                core::mem::discriminant(s_slot)
            );
        }
        assert_eq!(cont.residual_coeffs, step.residual_coeffs);
        assert_eq!(cont.residual_blocks.len(), step.residual_blocks.len());
        for (c_blk, s_blk) in cont.residual_blocks.iter().zip(&step.residual_blocks) {
            assert_eq!(
                (
                    c_blk.plane,
                    c_blk.x,
                    c_blk.y,
                    c_blk.tx_size,
                    c_blk.cctx_pair_delta
                ),
                (
                    s_blk.plane,
                    s_blk.x,
                    s_blk.y,
                    s_blk.tx_size,
                    s_blk.cctx_pair_delta
                )
            );
        }
        assert_eq!(
            cont.filter_records.deblock_blocks,
            step.filter_records.deblock_blocks
        );
        assert_eq!(
            cont.filter_records.chroma_deblock_blocks,
            step.filter_records.chroma_deblock_blocks
        );
    }

    #[test]
    fn multi_tile_jobs_suspend_and_resume_with_identical_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use crate::bitstream::byte_stream::{UnitBytes, plan_byte_stream};
        use crate::bitstream::tile_payload::FrameQuantizerSnapshot;
        use crate::filters::wienerns_lr::FrameFilterRecords;
        use crate::prediction::inter::{
            FrameDecodeGeometry, FrameProductWriters, InterFrameStart, InterReferenceState,
            MotionFieldHandle, ParseProgress, ScheduledTileWorkspace, TileParseOutcome,
            test_support,
        };
        use crate::support::decode_buffers::DecodeBuffers;
        use splot_core::types::ObuType;
        use splot_recon::BitDepth;

        const MULTITILE_FIXTURE: &[u8] = include_bytes!(
            "../../../../../../../tests/conformance/vectors/valid/syn-gdf-xtile-lr-512x256-q190.ivf"
        );
        let options = DecodeOptions::default();
        let (sequence, core) = test_support::fixture_sequence_and_key_core(MULTITILE_FIXTURE);
        let plan = plan_byte_stream(MULTITILE_FIXTURE, &options)?;
        let candidate = plan
            .frame_candidates_all()
            .find(|obu| obu.obu_type() == ObuType::ClosedLoopKey)
            .cloned()
            .ok_or("missing key candidate")?;
        let sequence = Arc::new(sequence);
        let core = Arc::new(core);
        let geometry = FrameDecodeGeometry::new(&core, &sequence, BitDepth::Eight, true)?;
        let unit = UnitBytes::new(Arc::new(MULTITILE_FIXTURE.to_vec()), 0);

        let start_jobs =
            |buffers: &Arc<DecodeBuffers>, unit: UnitBytes, mut progress: ParseProgress| {
                assert!(progress.reset(buffers));
                let parse_progress = Arc::new(progress);
                let mut workspace = ScheduledTileWorkspace::<u8>::default();
                let start = InterFrameStart {
                    records: FrameFilterRecords::default(),
                    candidate: candidate.clone(),
                    core: Arc::clone(&core),
                    sequence: Arc::clone(&sequence),
                    options: &options,
                    reference: Arc::new(InterReferenceState::<u8>::empty()?),
                    bit_depth: BitDepth::Eight,
                    geometry,
                    motion: MotionFieldHandle::pending_with_layout(geometry.motion_layout()),
                    parse_progress: Arc::clone(&parse_progress),
                    quantizer: FrameQuantizerSnapshot::capture(),
                    products: FrameProductWriters::fresh().expect("fresh product writers"),
                };
                let (_early, pending) = start.run(unit, &mut workspace)?;
                assert!(pending.tiles() > 1);
                Ok::<_, crate::DecodeError>((parse_progress, pending.into_tile_jobs()?))
            };

        let mut damaged = MULTITILE_FIXTURE.to_vec();
        let end = usize::try_from(candidate.offset().get())? + usize::try_from(candidate.size())?;
        damaged[end - 1] ^= u8::MAX;
        let (progress, jobs) = start_jobs(
            &DecodeBuffers::new(),
            UnitBytes::new(Arc::new(damaged), 0),
            ParseProgress::default(),
        )?;
        let last = jobs.len() - 1;
        let before = progress.cell().current();
        assert!(matches!(
            jobs.parse_tile(last, || true),
            Err(crate::DecodeError::MalformedSource { issue })
                if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError
        ));
        assert_eq!(progress.cell().current(), before);
        assert!(matches!(
            jobs.parse_tile(0, || true)?,
            TileParseOutcome::TileDone
        ));

        let buffers_cont = DecodeBuffers::new();
        let (progress_cont, jobs_cont) =
            start_jobs(&buffers_cont, unit.clone(), ParseProgress::default())?;
        assert_eq!(jobs_cont.initial_chunk_units(0), Some(4));
        let mut sb128_seq = (*sequence).clone();
        if let Some(partition) = &mut sb128_seq.partition {
            partition.use_128x128_superblock = true;
        }
        let sb128_geom = FrameDecodeGeometry::new(&core, &sb128_seq, BitDepth::Eight, true)?;
        assert_eq!(sb128_geom.sb_h4(), 32);
        assert_eq!(
            crate::prediction::inter::frame_walk::tile_chunk_units(
                0..64,
                sb128_geom.mi_dimensions().1,
                sb128_geom.sb_h4(),
            )
            .get(),
            2
        );
        assert_eq!(
            crate::prediction::inter::frame_walk::tile_chunk_units(32..64, 48, 32).get(),
            1
        );
        assert_eq!(progress_cont.jobs.lock().len(), jobs_cont.len());
        let slots = progress_cont.jobs.lock().as_ptr();
        let mut deferred_cont = None;
        for tile in 0..jobs_cont.len() {
            if let TileParseOutcome::FrameDone(done) = jobs_cont.parse_tile(tile, || true)? {
                deferred_cont = Some(done);
            }
        }
        deferred_cont
            .ok_or("missing cont frame")?
            .publish_products()?;

        assert!(progress_cont.jobs.lock().is_empty());
        assert_eq!(progress_cont.jobs.lock().as_ptr(), slots);
        let buffers_step = DecodeBuffers::new();
        let (progress_step, jobs_step) =
            start_jobs(&buffers_step, unit.clone(), ParseProgress::default())?;
        let mut paused = 0usize;
        let mut deferred_step = None;
        for tile in (0..jobs_step.len()).rev() {
            loop {
                match jobs_step.parse_tile(tile, || false)? {
                    TileParseOutcome::Paused => paused += 1,
                    TileParseOutcome::TileDone => break,
                    TileParseOutcome::FrameDone(done) => {
                        deferred_step = Some(done);
                        break;
                    }
                }
            }
        }
        assert!(
            paused > 0,
            "expected multi-tile fixture to suspend when the callback stops parsing"
        );
        deferred_step
            .ok_or("missing stepped frame")?
            .publish_products()?;

        let unit_count = progress_cont.cell().current();
        assert_eq!(progress_step.cell().current(), unit_count);
        for index in 0..unit_count {
            let cont = progress_cont.take_row(index).ok_or("cont row")?;
            let step = progress_step.take_row(index).ok_or("step row")?;
            assert_rows_match(&cont, &step);
        }
        assert_eq!(buffers_cont.live_units(), 0);
        assert_eq!(buffers_step.live_units(), 0);
        drop(jobs_cont);
        let progress = Arc::into_inner(progress_cont).ok_or("tile progress still held")?;
        let (failed, merge) = start_jobs(&buffers_cont, unit.clone(), ParseProgress::default())?;
        for tile in 0..last {
            assert!(matches!(
                merge.parse_tile(tile, || true)?,
                TileParseOutcome::TileDone
            ));
        }
        assert!(failed.jobs.lock()[0].take().is_some());
        assert!(merge.parse_tile(last, || true).is_err());
        assert!(failed.jobs.lock().is_empty());

        let (reused, jobs) = start_jobs(&buffers_cont, unit, progress)?;
        assert_eq!(reused.jobs.lock().len(), jobs.len());
        assert_eq!(reused.jobs.lock().as_ptr(), slots);
        let bytes = size_of_val(&reused.jobs.lock()[0]);
        let limit = 2 << 20;
        reused.jobs.lock().reserve_exact(limit / bytes + 1);
        let large = reused.jobs.lock().as_ptr();
        jobs.fail();
        assert!(reused.jobs.lock().is_empty());
        assert_eq!(reused.jobs.lock().as_ptr(), large);
        Ok(())
    }
}
