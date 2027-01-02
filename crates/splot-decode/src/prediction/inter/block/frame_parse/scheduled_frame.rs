// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Multi-row scheduled-frame exactness tests.
//!
//! Feature tracking: `INFRA-DECODE-FRAME-PIPELINING`.

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use crate::bitstream::byte_stream::UnitBytes;
    use crate::bitstream::tile_payload::FrameQuantizerSnapshot;
    use crate::filters::wienerns_lr::FrameFilterRecords;
    use crate::prediction::inter::{
        FrameDecodeGeometry, FrameProductWriters, InterFrameStart, InterReferenceState,
        MotionFieldHandle, ParseProgress, ScheduledTileWorkspace, TileParseOutcome, test_support,
    };
    use crate::support::decode_buffers::DecodeBuffers;
    use crate::test_support::sha256::picture_digest;
    use crate::{DecodeContext, DecodeOptions, DecodeRuntimeConfig};
    use splot_core::types::ObuType;
    use splot_parallel::ThreadCount;
    use splot_recon::BitDepth;

    macro_rules! vec_ivf {
        ($n:literal) => {
            include_bytes!(concat!(
                "../../../../../../../tests/conformance/vectors/valid/",
                $n,
                ".ivf"
            ))
            .as_slice()
        };
    }
    macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
    macro_rules! test_fns { ($(fn $n:ident() $(-> $r:ty)? $b:block)*) => { $(#[test] fn $n() $(-> $r)? $b)* }; }

    const MULTIROW_FIXTURE: &[u8] = vec_ivf!("syn-2frame-multirow-inter-64x256-10bit-q100");

    helpers! {
        type Res = Result<(), Box<dyn std::error::Error>>;

        fn assert_rows_match(cont: &super::super::tile::ReconRow, step: &super::super::tile::ReconRow) {
            use super::super::tile::EntryState;
            assert_eq!((cont.ordinal, cont.tile, cont.has_intrabc, cont.superblock.is_some()), (step.ordinal, step.tile, step.has_intrabc, step.superblock.is_some()));
            for (c, s) in cont.superblock.iter().zip(&step.superblock) {
                assert_eq!((c.origin, &c.entries, c.allow_extra_ibc_range, c.bru_inactive), (s.origin, &s.entries, s.allow_extra_ibc_range, s.bru_inactive));
            }
            assert_eq!(cont.entries.len(), step.entries.len());
            for (c, s) in cont.entries.iter().zip(&step.entries) {
                assert_eq!((c.publication, core::mem::discriminant(&c.state)), (s.publication, core::mem::discriminant(&s.state)));
                match (&c.state, &s.state) {
                    (EntryState::Inter(cs, cp), EntryState::Inter(ss, sp)) => assert_eq!((cs, cp), (ss, sp)),
                    (EntryState::Intrabc(cs), EntryState::Intrabc(ss)) => assert_eq!(cs, ss),
                    _ => {}
                }
            }
            assert_eq!(cont.slots.len(), step.slots.len());
            for (c, s) in cont.slots.iter().zip(&step.slots) { assert_eq!(core::mem::discriminant(c), core::mem::discriminant(s)); }
            assert_eq!((&cont.residual_coeffs, cont.residual_blocks.len()), (&step.residual_coeffs, step.residual_blocks.len()));
            for (c, s) in cont.residual_blocks.iter().zip(&step.residual_blocks) {
                assert_eq!((c.plane, c.x, c.y, c.tx_size, c.cctx_pair_delta), (s.plane, s.x, s.y, s.tx_size, s.cctx_pair_delta));
            }
        }

        fn assert_published_records_match(cont: &ParseProgress, step: &ParseProgress) {
            let (mut a, mut b) = (FrameFilterRecords::default(), FrameFilterRecords::default());
            cont.finish_records(&mut a);
            step.finish_records(&mut b);
            for rec in [&mut a, &mut b] {
                rec.deblock_blocks.sort_by_key(|x| (x.r, x.c, x.n4h, x.n4w, x.tx, x.flags));
                rec.chroma_deblock_blocks.sort_by_key(|x| (x.r, x.c, x.n4h, x.n4w, x.tx, x.flags));
                rec.tx_skip_records.sort_by_key(|x| (x.row, x.col, x.rows, x.cols));
            }
            assert_eq!((&a.deblock_blocks, &a.chroma_deblock_blocks, &a.tx_skip_records), (&b.deblock_blocks, &b.chroma_deblock_blocks, &b.tx_skip_records));
        }

        fn key_candidate(bytes: &[u8], options: &DecodeOptions) -> Result<crate::DecodePlannedObu, Box<dyn std::error::Error>> {
            crate::test_support::frame_candidates(bytes, options)?.into_iter().find(|o| o.obu_type() == ObuType::ClosedLoopKey).ok_or_else(|| "missing key candidate".into())
        }
    }

    test_fns! {
        fn parser_continuations_are_send_at_both_sample_depths() {
            fn requires_send<T: Send>() {}
            requires_send::<crate::prediction::inter::frame_walk::PendingInterWalk>();
        }

        fn damaged_tile_reports_the_first_serial_error() -> Res {
            for (threads, delay) in [(1usize, 0), (2, 0), (4, 0), (4, 1)] {
                let config = DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(splot_parallel::FrameDelay::from_count_or_auto(delay));
                let ctx = DecodeContext::new(config)?;
                for (fixture, byte, offset, section, message) in [
                    (vec_ivf!("syn-bru-inter-128x64-q220"), 305, 101, "6.19.7.12", "is_mv_valid"),
                    (vec_ivf!("syn-bru-10bit-128x64-q220"), 253, 91, "6.19.7.12", "is_mv_valid"),
                    (vec_ivf!("syn-bru-local-intrabc-multitile-8bit"), 2487, 2365, "6.19.7.12", "is_mv_valid"),
                    (vec_ivf!("syn-intrabc-extra-range-512x128"), 1850, 148, "6.19.7.23", "EOB"),
                ] {
                    let mut bytes = fixture.to_vec();
                    bytes[byte] ^= 1;
                    for _ in 0..4 {
                        let err = ctx.decode_discard_reader(bytes.as_slice(), DecodeOptions::default()).unwrap_err();
                        let crate::DecodeError::MalformedSource { issue } = err else { panic!("{err}") };
                        assert_eq!((issue.spec_section(), issue.offset().map(splot_core::span::ByteOffset::get)), (Some(section), Some(offset)), "{issue:?}");
                        assert!(issue.message().contains(message), "{issue:?}");
                    }
                }
            }
            Ok(())
        }

        fn scheduled_frames_match_serial() -> Res {
            let serial = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize)))?;
            let parallel = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(8usize)))?;
            let compare = |bytes: &[u8]| {
                let frames = serial.decode_frame_report_bytes(bytes, DecodeOptions::default(), picture_digest)?.frames;
                assert!(!frames.is_empty());
                assert_eq!(frames, parallel.decode_frame_report_bytes(bytes, DecodeOptions::default(), picture_digest)?.frames);
                Ok::<_, crate::DecodeError>(frames)
            };
            assert_eq!(compare(MULTIROW_FIXTURE)?[1].visible_luma_height, 256, "fixture must retain multiple final-filter stripes");
            assert_eq!(compare(vec_ivf!("syn-2frame-multirow-deblock-inter-64x256-10bit-q158"))?.len(), 2);
            let wide = compare(vec_ivf!("syn-3frame-derived-smvp-96x64-q100"))?;
            assert_eq!((wide.len(), wide[2].visible_luma_width), (3, 96));

            for fixture in [
                vec_ivf!("syn-4frame-bawp-tile-column-256x128"),
                vec_ivf!("syn-tip-output-deblock-2tile-mono-128x64-q160"),
                vec_ivf!("syn-4tile-gdf-intra-128x128-q120"),
                vec_ivf!("syn-gdf-2x2-tiles-intra-256x128"),
                vec_ivf!("syn-wienerns-tilerows-intra-256x128"),
                vec_ivf!("syn-multi-tile-group-intra-256x128"),
            ] {
                compare(fixture)?;
            }
            Ok(())
        }

        fn single_tile_chunked_suspend_resume_matches_continuous_parse() -> Res {
            let options = DecodeOptions::default();
            let (sequence, core) = test_support::fixture_sequence_and_key_core(MULTIROW_FIXTURE);
            let candidate = key_candidate(MULTIROW_FIXTURE, &options)?;
            let (sequence, core) = (Arc::new(sequence), Arc::new(core));
            let geometry = FrameDecodeGeometry::new(&core, &sequence, BitDepth::Ten, true)?;
            let unit = UnitBytes::new(Arc::new(MULTIROW_FIXTURE.to_vec()), 0);
            let be = crate::test_support::test_backend();
            let start_walk = |buffers: &Arc<DecodeBuffers>| {
                let mut progress = ParseProgress::default();
                assert!(progress.reset(buffers));
                let parse_progress = Arc::new(progress);
                let mut ws = ScheduledTileWorkspace::<u16>::default();
                let start = InterFrameStart {
                    records: FrameFilterRecords::default(), candidate: candidate.clone(), core: Arc::clone(&core),
                    sequence: Arc::clone(&sequence), options: &options, reference: Arc::new(InterReferenceState::<u16>::empty()?),
                    bit_depth: BitDepth::Ten, geometry, motion: MotionFieldHandle::pending_with_layout(geometry.motion_layout()),
                    parse_progress: Arc::clone(&parse_progress), quantizer: FrameQuantizerSnapshot::capture(),
                    products: FrameProductWriters::fresh().expect("fresh product writers"),
                };
                let (_early, pending) = start.run(be, unit.clone(), &mut ws)?;
                Ok::<_, crate::DecodeError>((parse_progress, pending))
            };
            let buffers_cont = DecodeBuffers::new();
            let (progress_cont, mut pending_cont) = start_walk(&buffers_cont)?;
            assert!(pending_cont.parse_units_while(NonZeroUsize::MAX, || true)?);
            pending_cont.finish(be)?.publish_products()?;

            let buffers_step = DecodeBuffers::new();
            let (progress_step, mut pending_step) = start_walk(&buffers_step)?;
            let mut pauses = 0usize;
            while !pending_step.parse_units_while(NonZeroUsize::MIN, || false)? { pauses += 1; }
            assert!(pauses >= 3, "expected multi-row fixture to suspend and resume across superblock rows, got {pauses}");
            pending_step.finish(be)?.publish_products()?;

            let unit_count = progress_cont.cell().current();
            assert_eq!(progress_step.cell().current(), unit_count);
            assert!(unit_count >= 5);
            for i in 0..unit_count {
                assert_rows_match(&progress_cont.take_row(i).ok_or("continuous row")?, &progress_step.take_row(i).ok_or("resumed row")?);
            }
            assert_published_records_match(&progress_cont, &progress_step);
            assert_eq!((buffers_cont.live_units(), buffers_step.live_units()), (0, 0));
            Ok(())
        }

        fn multi_tile_jobs_suspend_and_resume_with_identical_rows() -> Res {
            const MULTITILE_FIXTURE: &[u8] = vec_ivf!("syn-gdf-xtile-lr-512x256-q190");
            let options = DecodeOptions::default();
            let (sequence, core) = test_support::fixture_sequence_and_key_core(MULTITILE_FIXTURE);
            let candidate = key_candidate(MULTITILE_FIXTURE, &options)?;
            let (sequence, core) = (Arc::new(sequence), Arc::new(core));
            let geometry = FrameDecodeGeometry::new(&core, &sequence, BitDepth::Eight, true)?;
            let unit = UnitBytes::new(Arc::new(MULTITILE_FIXTURE.to_vec()), 0);
            let be = crate::test_support::test_backend();
            let start_jobs = |buffers: &Arc<DecodeBuffers>, unit: UnitBytes, mut progress: ParseProgress| {
                assert!(progress.reset(buffers));
                let parse_progress = Arc::new(progress);
                let mut ws = ScheduledTileWorkspace::<u8>::default();
                let start = InterFrameStart {
                    records: FrameFilterRecords::default(), candidate: candidate.clone(), core: Arc::clone(&core),
                    sequence: Arc::clone(&sequence), options: &options, reference: Arc::new(InterReferenceState::<u8>::empty()?),
                    bit_depth: BitDepth::Eight, geometry, motion: MotionFieldHandle::pending_with_layout(geometry.motion_layout()),
                    parse_progress: Arc::clone(&parse_progress), quantizer: FrameQuantizerSnapshot::capture(),
                    products: FrameProductWriters::fresh().expect("fresh product writers"),
                };
                let (_early, pending) = start.run(be, unit, &mut ws)?;
                assert!(pending.tiles() > 1);
                Ok::<_, crate::DecodeError>((parse_progress, pending.into_tile_jobs()?))
            };
            let mut damaged = MULTITILE_FIXTURE.to_vec();
            let end = usize::try_from(candidate.offset().get())? + usize::try_from(candidate.size())?;
            damaged[end - 1] ^= u8::MAX;
            let (progress, jobs) = start_jobs(&DecodeBuffers::new(), UnitBytes::new(Arc::new(damaged), 0), ParseProgress::default())?;
            let (last, before) = (jobs.len() - 1, progress.cell().current());
            assert!(matches!(jobs.parse_tile(be, last, || true), Err(crate::DecodeError::MalformedSource { issue }) if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError));
            assert_eq!(progress.cell().current(), before);
            assert!(matches!(jobs.parse_tile(be, 0, || true)?, TileParseOutcome::TileDone));

            let buffers_cont = DecodeBuffers::new();
            let (progress_cont, jobs_cont) = start_jobs(&buffers_cont, unit.clone(), ParseProgress::default())?;
            assert_eq!(jobs_cont.initial_chunk_units(0), Some(4));
            let mut sb128_seq = (*sequence).clone();
            sb128_seq.partition.use_128x128_superblock = true;
            let sb128_geom = FrameDecodeGeometry::new(&core, &sb128_seq, BitDepth::Eight, true)?;
            assert_eq!(sb128_geom.sb_h4(), 32);
            assert_eq!(crate::prediction::inter::frame_walk::tile_chunk_units(0..64, sb128_geom.mi_dimensions().1, sb128_geom.sb_h4()).get(), 2);
            assert_eq!(crate::prediction::inter::frame_walk::tile_chunk_units(32..64, 48, 32).get(), 1);
            assert_eq!(progress_cont.jobs.lock().len(), jobs_cont.len());
            let slots = progress_cont.jobs.lock().as_ptr();
            let mut deferred_cont = None;
            for tile in 0..jobs_cont.len() {
                if let TileParseOutcome::FrameDone(done) = jobs_cont.parse_tile(be, tile, || true)? { deferred_cont = Some(done); }
            }
            deferred_cont.ok_or("missing cont frame")?.publish_products()?;
            { let g = progress_cont.jobs.lock(); assert!(g.is_empty() && g.as_ptr() == slots); }

            let buffers_step = DecodeBuffers::new();
            let (progress_step, jobs_step) = start_jobs(&buffers_step, unit.clone(), ParseProgress::default())?;
            let (mut paused, mut deferred_step) = (0usize, None);
            for tile in (0..jobs_step.len()).rev() {
                loop {
                    match jobs_step.parse_tile(be, tile, || false)? {
                        TileParseOutcome::Paused => paused += 1,
                        TileParseOutcome::TileDone => break,
                        TileParseOutcome::FrameDone(done) => { deferred_step = Some(done); break; }
                    }
                }
            }
            assert!(paused > 0, "expected multi-tile fixture to suspend when the callback stops parsing");
            deferred_step.ok_or("missing stepped frame")?.publish_products()?;
            let unit_count = progress_cont.cell().current();
            assert_eq!(progress_step.cell().current(), unit_count);
            for i in 0..unit_count {
                assert_rows_match(&progress_cont.take_row(i).ok_or("cont row")?, &progress_step.take_row(i).ok_or("step row")?);
            }
            assert_published_records_match(&progress_cont, &progress_step);
            assert_eq!((buffers_cont.live_units(), buffers_step.live_units()), (0, 0));
            drop(jobs_cont);
            let progress = Arc::into_inner(progress_cont).ok_or("tile progress still held")?;
            let (failed, merge) = start_jobs(&buffers_cont, unit.clone(), ParseProgress::default())?;
            for tile in 0..last { assert!(matches!(merge.parse_tile(be, tile, || true)?, TileParseOutcome::TileDone)); }
            assert!(failed.jobs.lock()[0].take().is_some());
            assert!(merge.parse_tile(be, last, || true).is_err());
            assert!(failed.jobs.lock().is_empty());

            let (reused, jobs) = start_jobs(&buffers_cont, unit, progress)?;
            { let g = reused.jobs.lock(); assert_eq!((g.len(), g.as_ptr()), (jobs.len(), slots)); }
            let bytes = size_of_val(&reused.jobs.lock()[0]);
            reused.jobs.lock().reserve_exact((2 << 20) / bytes + 1);
            let large = reused.jobs.lock().as_ptr();
            jobs.fail();
            { let g = reused.jobs.lock(); assert!(g.is_empty() && g.as_ptr() == large); }
            Ok(())
        }
    }
}
