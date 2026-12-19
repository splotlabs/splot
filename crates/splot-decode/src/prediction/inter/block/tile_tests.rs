// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile parse, reconstruction-state, and production-path determinism tests.

use super::*;
use crate::bitstream::tile_payload::{BlockSize, TilePartitionCall};
use crate::test_support::symbol_encoder::SymbolEncoder;
use splot_core::span::ByteOffset;
use splot_core::symbol::SymbolDecoder;

macro_rules! vec_ivf {
    ($n:literal) => {
        include_bytes!(concat!(
            "../../../../../../tests/conformance/vectors/valid/",
            $n,
            ".ivf"
        ))
        .as_slice()
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const ORDERHINT_WRAP_FIXTURE: &[u8] = vec_ivf!("syn-orderhint-wrap-64x64");
const TWO_TILE_INTER_FIXTURE: &[u8] = vec_ivf!("syn-2tile-inter-128x64-q80");

helpers! {
    fn assert_tile_payload_error(error: &crate::DecodeError, offset: ByteOffset) {
        assert!(matches!(error, crate::DecodeError::MalformedSource { issue }
            if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError && issue.spec_section() == Some("8.2.4") && issue.offset() == Some(offset)));
    }

    fn assert_invalid_tile_traversal(error: &crate::DecodeError) {
        assert!(matches!(error, crate::DecodeError::HeaderState { source: crate::DecodeHeaderStateError::InvalidInterTileTraversalState }));
    }

    fn decode_hashes(bytes: &[u8], threads: usize) -> Vec<String> {
        crate::pipeline::decode_frames_from_plan_on_threads(bytes, &crate::DecodeOptions::default(), threads).expect("decode")
            .iter().map(|o| crate::test_support::sha256::picture_digest(o.as_picture_frame())).collect()
    }
}

test_fns! {
    fn orderhint_wrap_fixture_decodes_identically_across_thread_counts() {
        let single = decode_hashes(ORDERHINT_WRAP_FIXTURE, 1);
        assert_eq!(single.len(), 121);
        for threads in [4, 8, 10] { assert_eq!(single, decode_hashes(ORDERHINT_WRAP_FIXTURE, threads), "threads={threads}"); }
    }

    fn multi_tile_and_multirow_fixtures_match_across_threads_and_corruption() {
        for (fixture, frames, thread_counts) in [
            (vec_ivf!("syn-2frame-lr-switchable-768x256-8bit"), 2, &[2usize, 4][..]),
            (vec_ivf!("syn-4frame-refmvbank-compound-256x128"), 3, &[7, 12][..]),
            (TWO_TILE_INTER_FIXTURE, 2, &[2, 3, 4, 8, 10][..]),
            (vec_ivf!("syn-2frame-multirow-inter-64x256-10bit-q100"), 2, &[2, 4][..]),
        ] {
            let single = decode_hashes(fixture, 1);
            assert_eq!(single.len(), frames);
            for &threads in thread_counts { assert_eq!(single, decode_hashes(fixture, threads)); }
        }
        let mut corrupted = TWO_TILE_INTER_FIXTURE.to_vec();
        *corrupted.last_mut().unwrap() ^= u8::MAX;
        let err_at = |t| crate::pipeline::decode_frames_from_plan_on_threads(&corrupted, &crate::DecodeOptions::default(), t).unwrap_err();
        let expected = err_at(1);
        assert_tile_payload_error(&expected, ByteOffset::new(124));
        for threads in [2, 3, 4, 8, 10] {
            let actual = err_at(threads);
            assert_eq!((format!("{actual:?}"), actual.to_string()), (format!("{expected:?}"), expected.to_string()));
        }
    }

    fn tile_symbols_parser_walk_recon_entries_and_scratch_pools() {
        let offset = ByteOffset::new(37);
        let payload = SymbolEncoder::new().finish().unwrap().into_bytes();
        finish_tile_symbols(SymbolDecoder::new(&payload).unwrap(), offset).unwrap();
        assert_tile_payload_error(&finish_tile_symbols(SymbolDecoder::new(&[]).unwrap(), offset).unwrap_err(), offset);

        let mut walk = TileParserWalk::Active(23);
        assert_eq!((*walk.active_mut().unwrap(), walk.finish().unwrap()), (23, 23));
        assert_invalid_tile_traversal(&walk.active_mut().unwrap_err());
        assert_invalid_tile_traversal(&walk.finish().unwrap_err());

        let no_blk = no_decoded_block_error();
        assert_invalid_tile_traversal(&no_blk);
        assert!(crate::DecodeDiagnosticReport::from_decode_error(&no_blk).is_none());

        let size = BlockSize::new(0).unwrap();
        let (mut sbs, mut entries) = (Vec::new(), Vec::new());
        for columns in [&[0, 1][..], &[16], &[], &[0]] {
            let first = entries.len();
            for &col in columns {
                entries.push(ReconRowEntry::new(DecodedLeafPublication::new(TilePartitionCall::root(0, col, size, true), size, 15), EntryState::Spent));
            }
            let col = columns.first().copied().unwrap_or_default();
            sbs.extend(ReconSuperblock::new([0, col & !15], first..entries.len(), false, false));
        }
        assert_eq!(sbs.iter().map(|s| (s.origin, s.entries.clone())).collect::<Vec<_>>(), [([0, 0], 0..2), ([0, 16], 2..3), ([0, 0], 3..4)]);

        let w1 = InterReconScratchPool::<u8>::new(1);
        assert_eq!(w1.with_scratch(0, core::ptr::from_mut).unwrap(), w1.with_scratch(0, core::ptr::from_mut).unwrap());
        let w12 = InterReconScratchPool::<u16>::new(12);
        let held: Vec<_> = (0..12).map(|w| w12.with_scratch(w, core::ptr::from_mut).unwrap()).collect();
        for (w, &ptr) in held.iter().enumerate() {
            assert_eq!((held.iter().filter(|&&o| o == ptr).count(), w12.with_scratch(w + 12, core::ptr::from_mut).unwrap()), (1, ptr));
        }
        assert!(InterReconScratchPool::<u16>::default().with_scratch(0, |_| ()).is_err());
        assert!(!core::mem::needs_drop::<LeafSlot>());
        assert!(size_of::<ReconRowEntry>() <= 24);
        assert!(size_of::<PendingIntrabcBlock>() <= size_of::<deferred_recon::InterReconCommand>().max(size_of::<intrabc::IntrabcReconCommand>()));
    }

    fn parse_progress_pool_reuse_ordering_geometry_and_capacities() {
        use crate::bitstream::tile_payload::TileTraversalStorage;
        use crate::support::decode_buffers::DecodeBuffers;

        let (buffers, mut progress) = (DecodeBuffers::new(), ParseProgress::default());
        assert!(progress.reset(&buffers));
        let mut addrs = Vec::new();
        for _ in 0..8 {
            let mut s = TileTraversalStorage::default();
            s.active_source_blocks.reserve(1);
            addrs.push(s.active_source_blocks.as_ptr());
            progress.recycle_traversal(s, None);
        }
        for addr in addrs.into_iter().rev() { assert_eq!(progress.take_parse_state().traversal.active_source_blocks.as_ptr(), addr); }
        assert_eq!(progress.take_parse_state().traversal.active_source_blocks.capacity(), 0);

        let b2 = DecodeBuffers::new();
        let mut rows = Vec::new();
        for i in 0..1032 {
            let mut r = b2.checkout_unit_buffers();
            r.reserve_for_test(if i < 17 { (2 << 20) / size_of::<i32>() + 1 } else { 64 });
            rows.push(r);
        }
        let ptrs: Vec<_> = rows.iter().map(|r| r.residual_coeffs.as_ptr()).collect();
        for r in rows { b2.give_unit_buffers(r); }
        assert_eq!(b2.live_units(), 0);
        for ptr in ptrs.into_iter().rev() { assert_eq!(b2.take_unit_buffers().unwrap().residual_coeffs.as_ptr(), ptr); }
        assert!(b2.take_unit_buffers().is_none());

        let (b3, mut p3) = (DecodeBuffers::new(), ParseProgress::default());
        assert!(p3.reset(&b3));
        p3.reserve(16).unwrap();
        for i in 0..16 {
            let mut r = p3.take_row_buffers();
            r.ordinal = i;
            r.reserve_for_test((2 << 20) / size_of::<i32>());
            p3.publish_row(r).unwrap();
        }
        assert_eq!(b3.live_units(), 16);
        drop(p3.take_row(0).unwrap());
        assert_eq!(b3.live_units(), 15);
        p3.fail();
        assert_eq!(b3.live_units(), 0);

        let b4 = DecodeBuffers::new();
        let mut frames = [ParseProgress::default(), ParseProgress::default()];
        for f in &mut frames { assert!(f.reset(&b4)); }
        let mut spent = ReconRow::default();
        spent.residual_coeffs.reserve_exact(1024);
        let retained = spent.residual_coeffs.as_ptr();
        frames[0].return_row_buffers(spent);
        for c in 0..128 {
            let f = &frames[c % 2];
            let u = f.take_row_buffers();
            assert_eq!(u.residual_coeffs.as_ptr(), retained);
            assert!(b4.take_unit_buffers().is_none());
            f.return_row_buffers(u);
        }

        let (b5, mut p5) = (DecodeBuffers::new(), ParseProgress::default());
        assert!(p5.reset(&b5));
        let mk_row = |ordinal, tile| ReconRow { ordinal, tile, ..Default::default() };
        p5.reserve(2).unwrap();
        p5.publish_row(mk_row(0, 0)).unwrap();
        p5.publish_row(mk_row(1, 0)).unwrap();
        let claimed = p5.take_row(0).unwrap();
        assert!(p5.reset(&b5));
        drop(claimed);
        assert!(p5.take_row(1).is_none());
        p5.reserve(5).unwrap();
        for (ord, wm) in [(0, 1), (2, 1), (1, 3), (3, 4), (4, 5)] {
            p5.publish_row(mk_row(ord, ord % 2)).unwrap();
            assert_eq!(p5.cell().current(), wm);
        }
        assert!(p5.take_row(0).is_some() && p5.publish_row(mk_row(0, 0)).is_err() && p5.publish_row(mk_row(3, 1)).is_err() && p5.publish_row(mk_row(5, 1)).is_err());
        assert_eq!(p5.take_row(2).map(|r| r.tile), Some(0));

        let (b6, mut p6) = (DecodeBuffers::new(), ParseProgress::default());
        assert!(p6.reset(&b6));
        p6.publish_geometry(|g| { g.unit_count = 2; g.tiles.push(super::tile::GeometryTile { tile_offset: ByteOffset::new(3), mi_rows: 0..2, mi_cols: 0..3 }); Ok(()) }).unwrap();
        let held = p6.geometry().unwrap();
        let (id, cap) = (Arc::as_ptr(&held), held.tiles.capacity());
        assert!(!p6.reset(&b6));
        assert_eq!(p6.geometry().unwrap().tiles[0].tile_offset, ByteOffset::new(3));
        drop(held);
        assert!(p6.reset(&b6) && p6.geometry().is_none());
        p6.publish_geometry(|g| { assert_eq!(g.tiles.capacity(), cap); g.unit_count = 4; g.tiles[0].tile_offset = ByteOffset::new(9); Ok(()) }).unwrap();
        let reused = p6.geometry().unwrap();
        assert_eq!((Arc::as_ptr(&reused), reused.tiles[0].tile_offset, reused.unit_count), (id, ByteOffset::new(9), 4));

        for (chroma, samples) in [(ChromaFormatIdc::Monochrome, 4096), (ChromaFormatIdc::Yuv420, 6144), (ChromaFormatIdc::Yuv422, 8192), (ChromaFormatIdc::Yuv444, 12288)] {
            let cap = superblock_coefficient_capacity(16, chroma).unwrap();
            assert_eq!(cap, samples);
            let mut row = ReconRow::default();
            row.reserve_unit(cap).unwrap();
            assert!(row.entries.capacity() >= cap / 16 && row.residual_blocks.capacity() >= cap / 16);
            let ptr = row.residual_coeffs.as_ptr();
            for c in 0..1200 {
                row.residual_coeffs.clear();
                row.reserve_unit(cap).unwrap();
                row.residual_coeffs.resize(if c % 2 == 0 { samples } else { 16 }, 1);
                assert_eq!(row.residual_coeffs.as_ptr(), ptr);
            }
        }
        assert!(superblock_coefficient_capacity(usize::MAX, ChromaFormatIdc::Yuv444).is_err());

        let (mut p7, b7, mut rec) = (ParseProgress::default(), DecodeBuffers::new(), TileFilterRecords::default());
        rec.deblock_blocks.reserve_exact(32);
        rec.chroma_deblock_blocks.reserve_exact(32);
        rec.tx_skip_records.reserve_exact(32);
        let rec_ptr = rec.tx_skip_records.as_ptr();
        for cycle in 0..1200 {
            assert!(p7.reset(&b7) && p7.publication.get_mut().next_batch == 0);
            rec.tx_skip_records.push(crate::filters::wienerns_lr::WienerNsLrTxSkipTransformRecord { row: cycle, col: 0, rows: 1, cols: 1, skip_flag: false, empty: false });
            p7.reserve(1).unwrap();
            let mut row = ReconRow { filter_records: core::mem::take(&mut rec), ..Default::default() };
            row.filter_records.publish_into(&mut p7.publication.lock().records);
            rec = core::mem::take(&mut row.filter_records);
            p7.publish_row(row).unwrap();
            assert!(rec.tx_skip_records.is_empty() && rec.tx_skip_records.as_ptr() == rec_ptr && rec.deblock_blocks.capacity() >= 32 && rec.chroma_deblock_blocks.capacity() >= 32);
            let _r = p7.take_row(0).unwrap();
            let pub_st = p7.publication.get_mut();
            pub_st.next_batch = 1;
            assert_eq!((pub_st.records.tx_skip_records.len(), pub_st.records.tx_skip_records[0].row), (1, cycle));
        }

        let (b8, mut p8, mut first) = (DecodeBuffers::new(), ParseProgress::default(), ReconRow::default());
        assert!(p8.reset(&b8));
        first.residual_coeffs.reserve_exact(16_384);
        first.entries.reserve_exact(1024);
        first.slots.reserve_exact(1024);
        first.residual_blocks.reserve_exact(1024);
        first.temporal.reserve_exact(512);
        first.filter_records.deblock_blocks.reserve_exact(512);
        first.filter_records.chroma_deblock_blocks.reserve_exact(512);
        first.filter_records.tx_skip_records.reserve_exact(512);
        let snap = |r: &ReconRow| (
            (r.residual_coeffs.as_ptr(), r.entries.as_ptr(), r.slots.as_ptr(), r.residual_blocks.as_ptr(), r.temporal.as_ptr(), r.filter_records.deblock_blocks.as_ptr(), r.filter_records.chroma_deblock_blocks.as_ptr(), r.filter_records.tx_skip_records.as_ptr()),
            (r.residual_coeffs.capacity(), r.entries.capacity(), r.slots.capacity(), r.residual_blocks.capacity(), r.temporal.capacity(), r.filter_records.deblock_blocks.capacity(), r.filter_records.chroma_deblock_blocks.capacity(), r.filter_records.tx_skip_records.capacity()),
        );
        let first_snap = snap(&first);
        let mut second = ReconRow::default();
        second.residual_coeffs.reserve_exact(4096);
        let second_ptr = second.residual_coeffs.as_ptr();
        p8.return_row_buffers(first);
        p8.return_row_buffers(second);
        assert_eq!(p8.take_row_buffers().residual_coeffs.as_ptr(), second_ptr);
        for _ in 0..64 {
            let popped = p8.take_row_buffers();
            assert_eq!(snap(&popped), first_snap);
            p8.return_row_buffers(popped);
        }
    }
}
