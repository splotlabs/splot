// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Reader-level digests of the neighbour state the tile parse leaves behind.
//! `SPLOT_PRINT_NEIGHBOUR_DIGESTS=1 cargo test -p splot-decode neighbour_state -- --nocapture`
//! prints the current digests instead of checking them.

use core::cell::RefCell;
use core::fmt::{Debug, Write};
use core::ops::Range;

use super::neighbour_grid::{NeighbourFlags, NeighbourMvGrid};
use crate::bitstream::tile_payload::{
    BlockSize, DecodeBlockFrontier, IntraNeighbours, LeafNeighbours, PartitionNeighbours, UvEdges,
};

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const READERS: [&str; 8] = [
    "mv_edges",
    "partition",
    "chroma_misize",
    "intra_nbrs",
    "uv_edges",
    "palette",
    "collocated",
    "mv_plane",
];
const COUNTS: [&str; 10] = [
    "leaves",
    "chroma_part",
    "inter_frame_chroma_part",
    "palette_leaves",
    "intra",
    "inter",
    "compound",
    "tip",
    "warp",
    "intrabc",
];

const EXPECTED: &[&str] = &[
    "syn-orderhint-wrap-64x64: decoded=true mv_edges=4fc1a1347ed3fee5 partition=01fb07d4f0702f7b chroma_misize=debb2717ada5e222 intra_nbrs=d8e89f1d164920ba uv_edges=22724ddc19bb535c palette=e4dc592b5c8cde52 collocated=b08199c0b017842a mv_plane=9388460a9a640afa leaves=3754 chroma_part=154 inter_frame_chroma_part=101 palette_leaves=70 intra=439 inter=2225 compound=854 tip=54 warp=14 intrabc=14",
    "syn-sdp-intra-128x128: decoded=true mv_edges=c4477937d810fe5d partition=cc55b4f61f448e00 chroma_misize=13efa6b3cfc623af intra_nbrs=0bf1a278833a0dab uv_edges=7888ddb297eb9e1c palette=55fd8e5ef9650153 collocated=feb1dd1100eea3af mv_plane=c23adecd9ca9f487 leaves=402 chroma_part=128 inter_frame_chroma_part=0 palette_leaves=0 intra=274 inter=0 compound=0 tip=0 warp=0 intrabc=0",
    "syn-bru-multitile-256x128-q220: decoded=true mv_edges=786bfb42472f5855 partition=2f65cb6331b5bc30 chroma_misize=7154688fb528c57c intra_nbrs=423f311042aefeaa uv_edges=06e7670cf990f64c palette=9ff9c6bfb206a76c collocated=f080247b55fb7b3a mv_plane=601bc4205278c735 leaves=860 chroma_part=105 inter_frame_chroma_part=1 palette_leaves=0 intra=219 inter=106 compound=0 tip=15 warp=0 intrabc=415",
    "syn-4frame-refmvbank-compound-256x128: decoded=true mv_edges=054c3c0ed603b519 partition=5d0d4d8efc123e21 chroma_misize=9592e5fbc78ad2a1 intra_nbrs=35d1c0b5a67a4d3c uv_edges=da315279b64bbba7 palette=66b7d79eb8041043 collocated=4f27cf23ca07a984 mv_plane=612e6be10ffc044e leaves=1757 chroma_part=347 inter_frame_chroma_part=0 palette_leaves=0 intra=18 inter=584 compound=138 tip=0 warp=81 intrabc=589",
    "syn-2frame-multirow-inter-64x256-10bit-q100: decoded=true mv_edges=7382f0f173097a55 partition=d2e799f00ceb9a97 chroma_misize=b9d18888a0ef38e1 intra_nbrs=2fa4b1d5896d7971 uv_edges=34823c62259b60c6 palette=ccdb6302d6ee51e9 collocated=73f3e09a5128bbeb mv_plane=96851feb9e6d8616 leaves=373 chroma_part=193 inter_frame_chroma_part=15 palette_leaves=73 intra=99 inter=74 compound=0 tip=0 warp=1 intrabc=6",
    "syn-fsc-intra-128x128: decoded=true mv_edges=09372fcb4dfd87c5 partition=452a71287b2af442 chroma_misize=12d22324e426f607 intra_nbrs=d19978dbb210a9d0 uv_edges=a3edd55c123043d4 palette=b991db2eef4802d4 collocated=cbf29ce484222325 mv_plane=69acd85ac8eb13e1 leaves=164 chroma_part=0 inter_frame_chroma_part=0 palette_leaves=58 intra=116 inter=0 compound=0 tip=0 warp=0 intrabc=48",
    "syn-4frame-sb256-offframe-chunk-inter-264x136-q100: decoded=true mv_edges=cfe940c113bab52a partition=61dec0e1bf9c93e7 chroma_misize=b45f044536b275a5 intra_nbrs=17960c48dd68f83f uv_edges=14d4fd32d6b3748d palette=46a5bedbee8679d4 collocated=fd0e2795b7dbfd4d mv_plane=bd79bd32ba188855 leaves=68 chroma_part=25 inter_frame_chroma_part=0 palette_leaves=8 intra=28 inter=8 compound=0 tip=2 warp=3 intrabc=2",
];

thread_local! {
    static RECORDER: RefCell<Option<Recorder>> = const { RefCell::new(None) };
}

helpers! {
    #[derive(Clone, Copy)]
    struct Digest(u64);
    impl Default for Digest { fn default() -> Self { Self(0xcbf2_9ce4_8422_2325) } }
    impl Write for Digest {
        fn write_str(&mut self, text: &str) -> core::fmt::Result {
            for b in text.bytes() { self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3); }
            Ok(())
        }
    }
    impl Digest { fn add(&mut self, value: impl Debug) { write!(self, "{value:?};").unwrap(); } }

    #[derive(Default)]
    struct Recorder { digests: [Digest; READERS.len()], counts: [usize; COUNTS.len()], last_row: usize, sb_h4: usize, fresh: bool }

    fn flags(f: NeighbourFlags) -> [i32; 16] {
        [
            i32::from(f.is_present()), i32::from(f.is_inter()), i32::from(f.ref_frame0()), f.ref_frame1().map_or(-100, i32::from),
            i32::from(f.newmv_for_list0()), i32::from(f.newmv_for_list1()), i32::from(f.skip_mode()), i32::from(f.skip()),
            i32::from(f.use_amvd()), i32::from(f.masked_compound()), i32::from(f.tip_size_16x16()), i32::from(f.interp_filter()),
            i32::from(f.is_warp()), i32::from(f.is_local_warp()), i32::from(f.use_most_probable_precision()), i32::from(f.mv_precision()),
        ]
    }

    fn part_left(n: Option<PartitionNeighbours>) -> impl Debug { n.map(|n| (n.left[0] & 0x3f, n.luma_left & 0x3f)) }
    fn part_above(n: Option<PartitionNeighbours>) -> impl Debug { n.map(|n| (n.above[0] & 0x3f, n.luma_above & 0x3f)) }
    fn intra(n: IntraNeighbours) -> impl Debug { (n.joint_modes(), n.y_mode_index_ctx(), n.fsc_mode_ctx(), n.use_dip_ctx(), n.mrl_index_ctx(), n.mrl_sec_index_ctx(), n.smoothness()) }
    fn uv(e: UvEdges) -> impl Debug { (e.cfl_ctx(), e.smoothness()) }
    fn size4(s: BlockSize) -> (usize, usize) { (s.num_4x4_wide(), s.num_4x4_high()) }
    fn clip(start: usize, len: usize, bound: Range<usize>) -> Range<usize> { start.max(bound.start)..(start + len).min(bound.end) }

    impl Recorder {
        fn leaf(&mut self, frontier: &DecodeBlockFrontier, neighbours: &LeafNeighbours<'_>, grid: &NeighbourMvGrid, frame_is_intra: bool) {
            let [mv, partition, chroma_misize, intra_nbrs, uv_edges, palette, collocated, _] = &mut self.digests;
            let (edges, (r, c)) = (neighbours.edges, (frontier.r, frontier.c));
            let tile_rows = grid.origin_row..grid.origin_row + grid.mi_rows;
            let tile_cols = grid.origin_col..grid.origin_col + grid.mi_cols;
            (self.last_row, self.fresh) = (r, true);
            self.counts[0] += 1;
            if frontier.is_chroma_part() {
                self.counts[1] += 1;
                self.counts[2] += usize::from(!frame_is_intra);
                collocated.add(((r, c), neighbours.collocated.y_mode_facts_at(r, c), neighbours.collocated.uses_fsc_at(r, c)));
                let (w, h) = size4(frontier.b_size);
                for rr in clip(r, h, tile_rows.clone()) { partition.add(part_left(edges.partition_neighbours(1, rr, c, 0, 0))); }
                for cc in clip(c, w, tile_cols.clone()) { partition.add(part_above(edges.partition_neighbours(1, r, cc, 0, 0))); }
            } else {
                let (w, h) = size4(frontier.b_size);
                mv.add(grid.immediate_flags(r, c, w, h).map(flags));
                intra_nbrs.add(intra(edges.intra_neighbours(r, c, w, h)));
                for rr in clip(r, h, tile_rows.clone()) {
                    mv.add(flags(grid.immediate_flags(rr, c, 1, 1)[0]));
                    partition.add(part_left(edges.partition_neighbours(0, rr, c, 0, 0)));
                    intra_nbrs.add(intra(edges.intra_neighbours(rr, c, 1, 1)));
                }
                for cc in clip(c, w, tile_cols.clone()) {
                    mv.add(flags(grid.immediate_flags(r, cc, 1, 1)[1]));
                    partition.add(part_above(edges.partition_neighbours(0, r, cc, 0, 0)));
                    intra_nbrs.add(intra(edges.intra_neighbours(r, cc, 1, 1)));
                }
                if r & (self.sb_h4 - 1) == 0 {
                    for col in clip(c.saturating_sub(1), w + 1, tile_cols.clone()) { mv.add(grid.sb_border_flags(c, r.wrapping_sub(1), [col, col]).map(flags)); }
                }
                let (cache, len) = edges.palette_cache(r, c);
                self.counts[3] += usize::from(len != 0);
                palette.add(&cache[..len]);
            }
            if frontier.has_chroma || frontier.is_chroma_part() {
                let chroma = frontier.chroma_ref_geometry();
                let ((row, col), (w, h)) = ((chroma.row(), chroma.col()), size4(chroma.size()));
                uv_edges.add(uv(edges.uv_edges(row, col)));
                for rr in clip(row, h, tile_rows) {
                    uv_edges.add(uv(edges.uv_edges(rr, col)));
                    chroma_misize.add(part_left(edges.partition_neighbours(1, rr, col, 0, 0)));
                }
                for cc in clip(col, w, tile_cols) {
                    uv_edges.add(uv(edges.uv_edges(row, cc)));
                    chroma_misize.add(part_above(edges.partition_neighbours(1, row, cc, 0, 0)));
                }
            }
        }

        fn resolved_unit(&mut self, grid: &NeighbourMvGrid) {
            if !core::mem::take(&mut self.fresh) { return; }
            let origin = grid.origin_row;
            let top = self.last_row - (self.last_row - origin) % self.sb_h4;
            let rows = top.saturating_sub(crate::tile::SB_ROW_WINDOW_ABOVE_ROWS).max(origin)..(top + self.sb_h4).min(origin + grid.mi_rows);
            let plane = &mut self.digests[READERS.len() - 1];
            for r in rows {
                for c in grid.origin_col..grid.origin_col + grid.mi_cols {
                    let (ri, ci) = (r as i32, c as i32);
                    plane.add((grid.flags_at(ri, ci).map(flags), grid.base_c_at(ri, ci)));
                    let leaf = grid.probe(ri, ci);
                    plane.add(leaf.map(|l| {
                        let [sub_mv, sub_mv1] = grid.sub_mvs(l, (ri, ci));
                        (flags(l.flags), [l.mv, l.mv1, sub_mv, sub_mv1], grid.splat(l, 0), [0, 1].map(|list| l.is_global_mv(list)), l.cwp_weight(), [u32::from(l.base_r), u32::from(l.base_c), u32::from(l.bw4()), u32::from(l.bh4())])
                    }));
                    plane.add(leaf.map(|l| (flags(l.flags), l.base_c, l.cwp_weight(), grid.splat(l, 0), grid.sub_mvs(l, (ri, ci)), [0, 1].map(|list| l.is_global_mv(list)))));
                    if let Some(leaf) = leaf.filter(|leaf| r >= top && (usize::from(leaf.base_r), usize::from(leaf.base_c)) == (r, c)) {
                        let f = leaf.flags;
                        self.counts[if !f.is_inter() { 4 } else if f.ref_frame0() == super::INTRABC_REF_FRAME { 9 } else if f.ref_frame0() == super::TIP_REF_FRAME { 7 } else if f.ref_frame1().is_some() { 6 } else if f.is_warp() { 8 } else { 5 }] += 1;
                    }
                }
            }
        }
    }

    pub(crate) fn observe_leaf(frontier: &DecodeBlockFrontier, neighbours: &LeafNeighbours<'_>, grid: &NeighbourMvGrid, sb_h4: usize, frame_is_intra: bool) {
        RECORDER.with_borrow_mut(|rec| if let Some(rec) = rec { rec.sb_h4 = sb_h4; rec.leaf(frontier, neighbours, grid, frame_is_intra); });
    }

    pub(crate) fn is_recording() -> bool { RECORDER.with_borrow(Option::is_some) }

    pub(crate) fn observe_resolved_unit(grid: &NeighbourMvGrid) {
        RECORDER.with_borrow_mut(|rec| if let Some(rec) = rec { rec.resolved_unit(grid); });
    }

    fn digest_line(name: &str) -> String {
        let path = format!("{}/../../tests/conformance/vectors/valid/{name}.ivf", env!("CARGO_MANIFEST_DIR"));
        let bytes = std::fs::read(&path).expect(&path);
        let (recorder, decoded) = splot_parallel::run_on_thread("neighbour-state", || {
            RECORDER.set(Some(Recorder::default()));
            let options = crate::DecodeOptions::default();
            let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
            let session = crate::pipeline::DecodeSession::new(core::num::NonZeroUsize::MIN, None, backend);
            let mut source = crate::bitstream::byte_stream::ReaderUnits::new(bytes.as_slice(), options.limits());
            let decoded = crate::pipeline::emit_frames(&mut source, &options, &session, crate::pipeline::OutputProgress::Buffered, |_| Ok(()), |_, _, _| Ok(())).is_ok();
            (RECORDER.take().unwrap(), decoded)
        }).unwrap();
        let mut line = format!("{name}: decoded={decoded}");
        for (reader, digest) in READERS.iter().zip(recorder.digests) { write!(line, " {reader}={:016x}", digest.0).unwrap(); }
        for (kind, count) in COUNTS.iter().zip(recorder.counts) { write!(line, " {kind}={count}").unwrap(); }
        line
    }
}

test_fns! {
    fn neighbour_state_digests_match_the_reference() {
        let print = std::env::var_os("SPLOT_PRINT_NEIGHBOUR_DIGESTS").is_some();
        for expected in EXPECTED {
            let name = expected.split(':').next().unwrap();
            let actual = digest_line(name);
            if print { println!("    \"{actual}\","); continue; }
            let expected: Vec<_> = expected.split(' ').collect();
            let differs: Vec<_> = actual.split(' ').filter(|token| !expected.contains(token)).collect();
            assert!(differs.is_empty(), "{name}: now {}", differs.join(" "));
        }
    }
}
