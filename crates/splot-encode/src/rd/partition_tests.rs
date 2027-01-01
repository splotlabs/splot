// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The partition search against a synthetic square-frame coder.

use core::result::Result;

use super::*;
use crate::encoder_syntax::Samples;
use crate::preset::{PRESETS, PresetParams};
use crate::rd::partition::{Candidates, PartitionSearch, ShapeHooks, search_partition};
use crate::tile_writer::LeafChoice;
use splot_recon::BitDepth;

/// A block: left, top, log2 width, log2 height.
type Rect = (u32, u32, u32, u32);

/// Quad, binary, `HORZ_3`, `HORZ_4A` and `NONE` partitions down to 4x4 over a
/// `size x size` frame; the live state is the list of coded leaves.
struct Synthetic<F> {
    size: u32,
    leaf_cost: F,
    coded: Vec<Rect>,
    leaf_evaluations: usize,
    saves: usize,
    evaluated: std::collections::HashMap<Rect, usize>,
    /// The leaves that code no coefficient.
    uncoded: Vec<Rect>,
    /// An SDP node and its luma and chroma roots.
    sdp: Option<(Rect, Rect, Rect)>,
    /// Nodes whose only codable partition is forced to `Horz`.
    horz_only: Vec<Rect>,
    /// Omits `Partition::Split` (models AV2 nodes at or below 64x64).
    binary_only: bool,
    /// Optional preferred NSQ split returned to `filter_fast_candidates`.
    nsq: Option<Partition>,
    /// Log2 sizes that cannot code the choice of another block.
    refused: Vec<(u32, u32)>,
    /// The only partition that a guide admits.
    admitted: Option<Partition>,
    /// How many times the best cost another shape may reach.
    slack: u128,
    /// Optional source samples for projection and chroma guidance tests.
    samples: Option<Samples>,
    /// Percentage scaling `CHROMA_PART` rates when `sdp` is active.
    chroma_rate: u16,
    /// Enables `region_rescue_candidate` when `extended_sdp == 1`.
    rescue_all: bool,
    /// Offers an intra-region rate when testing `extended_sdp`.
    allow_region: bool,
}

impl<F: Fn(Rect) -> RdCost> Synthetic<F> {
    fn new(size: u32, leaf_cost: F) -> Self {
        Self {
            size,
            leaf_cost,
            coded: Vec::new(),
            leaf_evaluations: 0,
            saves: 0,
            evaluated: std::collections::HashMap::new(),
            uncoded: Vec::new(),
            sdp: None,
            horz_only: Vec::new(),
            binary_only: false,
            nsq: None,
            refused: Vec::new(),
            admitted: None,
            slack: 1,
            samples: None,
            chroma_rate: 100,
            rescue_all: false,
            allow_region: false,
        }
    }

    /// The partitions that the block codes, in the order of their list.
    fn shapes(&self, (x, y, w, h): Rect) -> Vec<Partition> {
        if self.horz_only.contains(&(x, y, w, h)) {
            return vec![Partition::Horz];
        }
        if x + (1 << w) > self.size || y + (1 << h) > self.size {
            return vec![Partition::Split];
        }
        let mut out = vec![Partition::None];
        if !self.binary_only && w > 2 && h > 2 && w == h {
            out.push(Partition::Split);
        }
        if h > 2 {
            out.push(Partition::Horz);
        }
        if w > 2 {
            out.push(Partition::Vert);
        }
        if h > 3 && w > 2 {
            out.push(Partition::Horz3);
        }
        if h > 4 {
            out.push(Partition::Horz4A);
        }
        out
    }
}

impl<F: Fn(Rect) -> RdCost> ShapeHooks for Synthetic<F> {}

impl<F: Fn(Rect) -> RdCost> PartitionSearch for Synthetic<F> {
    type Node = Rect;
    type Saved = Vec<Rect>;
    type Error = crate::tile_writer::TileWriterError;

    fn in_frame(&self, (x, y, ..): Rect) -> bool {
        x < self.size && y < self.size
    }

    fn sdp_roots(&self, node: Rect) -> Option<(Rect, Rect)> {
        self.sdp
            .filter(|&(sdp, ..)| sdp == node)
            .map(|(_, luma, chroma)| (luma, chroma))
    }

    fn follow_luma(&mut self, _: Option<(Rect, &PartitionTree)>) -> Result<(), Self::Error> {
        Ok(())
    }

    fn partitions(&self, node: Rect) -> Result<Candidates<Rect>, Self::Error> {
        let with_children = |partition| Ok((partition, self.children(node, partition)?));
        self.shapes(node).into_iter().map(with_children).collect()
    }
    fn children(&self, (x, y, w, h): Rect, partition: Partition) -> Result<Vec<Rect>, Self::Error> {
        let (hw, hh) = (1 << (w - 1), 1 << (h - 1));
        Ok(match partition {
            Partition::Split => vec![
                (x, y, w - 1, h - 1),
                (x + hw, y, w - 1, h - 1),
                (x, y + hh, w - 1, h - 1),
                (x + hw, y + hh, w - 1, h - 1),
            ],
            Partition::Horz => vec![(x, y, w, h - 1), (x, y + hh, w, h - 1)],
            Partition::Vert => vec![(x, y, w - 1, h), (x + hw, y, w - 1, h)],
            Partition::Horz3 => vec![
                (x, y, w, h - 2),
                (x, y + hh / 2, w - 1, h - 1),
                (x + hw, y + hh / 2, w - 1, h - 1),
                (x, y + 3 * hh / 2, w, h - 2),
            ],
            Partition::Horz4A => vec![
                (x, y, w, h - 3),
                (x, y + hh / 4, w, h - 2),
                (x, y + 3 * hh / 4, w, h - 1),
                (x, y + 7 * hh / 4, w, h - 3),
            ],
            _ => Vec::new(),
        })
    }

    fn block_log2(&self, (_, _, w, h): Rect) -> Result<(u32, u32), Self::Error> {
        Ok((w, h))
    }

    fn admits(&self, _: Rect, partition: Partition) -> bool {
        self.admitted.is_none_or(|admitted| admitted == partition)
    }

    fn is_chroma_node(&self, (x, y, w, h): Rect) -> bool {
        self.sdp.is_some_and(|(_, _, (cx, cy, cw, ch))| {
            x >= cx && y >= cy && x + (1 << w) <= cx + (1 << cw) && y + (1 << h) <= cy + (1 << ch)
        })
    }

    fn chroma_rate_pct(&self) -> u16 {
        self.chroma_rate
    }

    fn samples(&self) -> Option<&Samples> {
        self.samples.as_ref()
    }

    fn region_rescue_candidate(
        &self,
        _: Rect,
        _: Partition,
        _: Option<(&PartitionTree, RdCost)>,
        _: Lambda,
    ) -> bool {
        self.rescue_all
    }

    fn slack(&self, best: u128) -> u128 {
        best * self.slack
    }

    fn preferred_nsq(&self, _: Rect) -> Result<Option<Partition>, Self::Error> {
        Ok(self.nsq)
    }

    fn origin(&self, (x, y, ..): Rect) -> (usize, usize) {
        (x as usize, y as usize)
    }

    fn evaluate_leaf(&mut self, node: Rect) -> Result<(RdCost, LeafChoice), Self::Error> {
        self.coded.push(node);
        self.leaf_evaluations += 1;
        let searches = self.evaluated.entry(node).or_default();
        *searches += 1;
        assert!(*searches <= 2, "{node:?} searched again in one mode");
        Ok(((self.leaf_cost)(node), LeafChoice::DC))
    }

    fn code_leaf(&mut self, node: Rect, _: LeafChoice) -> Result<RdCost, Self::Error> {
        self.coded.push(node);
        Ok((self.leaf_cost)(node))
    }

    fn try_code_leaf(
        &mut self,
        node: Rect,
        choice: LeafChoice,
    ) -> Result<Option<RdCost>, Self::Error> {
        if self.refused.contains(&(node.2, node.3)) {
            return Ok(None);
        }
        self.code_leaf(node, choice).map(Some)
    }

    fn leaf_coded(&self) -> bool {
        self.coded
            .last()
            .is_none_or(|leaf| !self.uncoded.contains(leaf))
    }

    fn partition_rate(&mut self, _: Rect, partition: Partition) -> Result<Bits, Self::Error> {
        Ok(Bits::whole(if partition == Partition::None {
            1
        } else {
            2
        }))
    }

    fn region_rate(
        &mut self,
        _: Rect,
        _: Partition,
        intra: bool,
    ) -> Result<Option<Bits>, Self::Error> {
        Ok((self.allow_region && intra).then_some(Bits::whole(1)))
    }

    fn region_children(
        &self,
        node: Rect,
        partition: Partition,
    ) -> Result<(Vec<Rect>, Rect), Self::Error> {
        Ok((self.children(node, partition)?, node))
    }

    fn save(&mut self, _: Rect, _: Option<&Vec<Rect>>) -> Result<Vec<Rect>, Self::Error> {
        self.saves += 1;
        Ok(self.coded.clone())
    }

    fn restore(&mut self, saved: &Vec<Rect>) -> Result<(), Self::Error> {
        self.coded.clone_from(saved);
        Ok(())
    }
}

fn unit_lambda() -> Lambda {
    Lambda {
        scale_q16: 1 << 16,
        step_sq_q12: 1 << 12,
    }
}

fn full_search() -> PresetParams {
    PresetParams {
        min_block_log2: crate::preset::Levels::all(2),
        max_block_log2: 7,
        partition_early_exit: crate::preset::Levels::all(false),
        none_breakout: crate::preset::Levels::all(0),
        ext_three_way_margin: u8::MAX,
        ext_four_way_margin: u8::MAX,
        ext_partitions: 2,
        fsc: false,
        idtx_intra: false,
        intrabc: false,
        ..PRESETS[0]
    }
}

/// The coded leaves of `tree` at `node`, in coding order.
fn leaves<F: Fn(Rect) -> RdCost>(
    coder: &Synthetic<F>,
    node: Rect,
    tree: &PartitionTree,
    out: &mut Vec<Rect>,
) {
    if !coder.in_frame(node) {
        return;
    }
    match tree {
        PartitionTree::Leaf(_) => out.push(node),
        PartitionTree::Split { kind, children } => {
            for (child, tree) in coder
                .children(node, *kind)
                .unwrap()
                .into_iter()
                .zip(children)
            {
                leaves(coder, child, tree, out);
            }
        }
        PartitionTree::Sdp { .. } | PartitionTree::Region { .. } => {
            unreachable!("the synthetic coder has no SDP node")
        }
    }
}

/// The optimum `J` by plain recursion, without the search's state handling;
/// the children of an extended shape take no extended shape.
fn optimum<F: Fn(Rect) -> RdCost>(coder: &Synthetic<F>, node: Rect, lambda: Lambda) -> u128 {
    optimum_in(coder, node, lambda, true)
}

fn optimum_in<F: Fn(Rect) -> RdCost>(
    coder: &Synthetic<F>,
    node: Rect,
    lambda: Lambda,
    extended: bool,
) -> u128 {
    if !coder.in_frame(node) {
        return 0;
    }
    let is_extended = |p: Partition| matches!(p, Partition::Horz3 | Partition::Horz4A);
    let rate = |partition| {
        RdCost {
            distortion: 0,
            rate: Bits::whole(if partition == Partition::None { 1 } else { 2 }),
        }
        .cost(lambda)
    };
    coder
        .shapes(node)
        .into_iter()
        .filter(|&partition| extended || !is_extended(partition))
        .map(|partition| {
            rate(partition)
                + if partition == Partition::None {
                    (coder.leaf_cost)(node).cost(lambda)
                } else {
                    coder
                        .children(node, partition)
                        .unwrap()
                        .into_iter()
                        .map(|child| {
                            optimum_in(coder, child, lambda, extended && !is_extended(partition))
                        })
                        .sum()
                }
        })
        .min()
        .unwrap()
}

#[test]
fn finds_a_known_optimum_tree_and_leaves_its_state() {
    let target: [Rect; 9] = [
        (0, 0, 4, 4),
        (16, 0, 4, 3),
        (16, 8, 4, 3),
        (0, 16, 3, 4),
        (8, 16, 3, 4),
        (16, 16, 3, 3),
        (24, 16, 3, 3),
        (16, 24, 3, 3),
        (24, 24, 3, 3),
    ];
    let inside = move |(x, y, w, h): Rect| {
        target.iter().any(|&(tx, ty, tw, th)| {
            x >= tx && y >= ty && x + (1 << w) <= tx + (1 << tw) && y + (1 << h) <= ty + (1 << th)
        })
    };
    let mut coder = Synthetic::new(32, |node| RdCost {
        distortion: if inside(node) { 0 } else { 1 << 20 },
        rate: Bits::whole(10),
    });
    let root = (0, 0, 5, 5);
    let (tree, cost) = search_partition(&mut coder, root, &full_search(), unit_lambda()).unwrap();
    let mut found = Vec::new();
    leaves(&coder, root, &tree, &mut found);
    let mut expected = target.to_vec();
    let mut sorted = found.clone();
    sorted.sort_unstable();
    expected.sort_unstable();
    assert_eq!(sorted, expected);
    assert_eq!(coder.coded, found, "the live state is the chosen tree");
    assert_eq!(cost.distortion, 0);
    assert_eq!(
        cost.cost(unit_lambda()),
        optimum(&coder, root, unit_lambda())
    );
}

#[test]
fn frame_edge_children_are_not_coded() {
    let mut coder = Synthetic::new(24, |(.., w, h)| RdCost {
        distortion: u64::from(w + h),
        rate: Bits::whole(1),
    });
    let root = (0, 0, 5, 5);
    let (tree, _) = search_partition(&mut coder, root, &full_search(), unit_lambda()).unwrap();
    let mut found = Vec::new();
    leaves(&coder, root, &tree, &mut found);
    assert_eq!(coder.coded, found);
    assert!(
        found
            .iter()
            .all(|&(x, y, w, h)| x + (1 << w) <= 24 && y + (1 << h) <= 24)
    );
    let area: u32 = found.iter().map(|&(.., w, h)| 1 << (w + h)).sum();
    assert_eq!(area, 24 * 24);
}

#[test]
fn block_limits_bound_the_searched_sizes() {
    let flat = |_: Rect| RdCost {
        distortion: 0,
        rate: Bits::whole(1),
    };
    let preset = PresetParams {
        max_block_log2: 3,
        ..full_search()
    };
    let mut coder = Synthetic::new(32, flat);
    let (tree, _) = search_partition(&mut coder, (0, 0, 5, 5), &preset, unit_lambda()).unwrap();
    let mut found = Vec::new();
    leaves(&coder, (0, 0, 5, 5), &tree, &mut found);
    assert!(found.iter().all(|&(.., w, h)| w.max(h) <= 3));

    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let preset = PresetParams {
        min_block_log2: crate::preset::Levels::all(4),
        ..full_search()
    };
    let mut coder = Synthetic::new(32, busy);
    let (tree, _) = search_partition(&mut coder, (0, 0, 5, 5), &preset, unit_lambda()).unwrap();
    let mut found = Vec::new();
    leaves(&coder, (0, 0, 5, 5), &tree, &mut found);
    assert!(found.iter().all(|&(.., w, h)| w.min(h) >= 4));
    assert!(found.len() > 1);
}

#[test]
fn early_exit_skips_rectangles_when_unsplit_is_close() {
    let near_flat = |(x, y, w, h): Rect| RdCost {
        distortion: u64::from((x * 7 + y * 3) % 5) << (w + h),
        rate: Bits::whole(4),
    };
    let mut exhaustive = Synthetic::new(32, near_flat);
    let root = (0, 0, 5, 5);
    let (_, full) = search_partition(&mut exhaustive, root, &full_search(), unit_lambda()).unwrap();
    let preset = PresetParams {
        partition_early_exit: crate::preset::Levels::all(true),
        ..full_search()
    };
    let mut fast = Synthetic::new(32, near_flat);
    let (tree, cost) = search_partition(&mut fast, root, &preset, unit_lambda()).unwrap();
    assert!(fast.leaf_evaluations < exhaustive.leaf_evaluations);
    assert!(cost.cost(unit_lambda()) >= full.cost(unit_lambda()));
    let mut found = Vec::new();
    leaves(&fast, root, &tree, &mut found);
    assert_eq!(fast.coded, found);
}

/// Leaf distortions by log2 size; any other size costs `1 << 20`. Rates
/// are the partition rates alone, so `J` is distortion plus bits.
fn sized(costs: &'static [((u32, u32), u64)]) -> impl Fn(Rect) -> RdCost {
    move |(.., w, h)| RdCost {
        distortion: costs
            .iter()
            .find(|&&(size, _)| size == (w, h))
            .map_or(1 << 20, |&(_, d)| d),
        rate: Bits(0),
    }
}

/// A wide block decides the early exit on `VERT`, which halves its longer
/// side: here `HORZ` loses to `NONE` and `VERT` wins.
#[test]
fn early_exit_of_a_wide_block_tries_vert_first() {
    let cost = sized(&[((5, 4), 1000), ((5, 3), 600), ((4, 4), 200)]);
    let preset = PresetParams {
        partition_early_exit: crate::preset::Levels::all(true),
        ..full_search()
    };
    let mut coder = Synthetic::new(32, cost);
    let (tree, _) = search_partition(&mut coder, (0, 0, 5, 4), &preset, unit_lambda()).unwrap();
    assert!(
        matches!(
            tree,
            PartitionTree::Split {
                kind: Partition::Vert,
                ..
            }
        ),
        "{tree:?}"
    );
}

proptest! {
    #[test]
    fn exhaustive_search_is_optimal(seed in any::<u64>(), size in prop::sample::select(vec![16u32, 24, 32])) {
        let cost = move |(x, y, w, h): Rect| {
            let hash = (u64::from(x) << 40 | u64::from(y) << 20 | u64::from(w) << 8 | u64::from(h))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ seed;
            RdCost {
                distortion: (hash >> 40) % (64 << (w + h)),
                rate: Bits(hash % (64 << 8)),
            }
        };
        let mut coder = Synthetic::new(size, cost);
        let root = (0, 0, 5, 5);
        let (tree, found) = search_partition(&mut coder, root, &full_search(), unit_lambda()).unwrap();
        prop_assert_eq!(found.cost(unit_lambda()), optimum(&coder, root, unit_lambda()));
        let mut coded = Vec::new();
        leaves(&coder, root, &tree, &mut coded);
        prop_assert_eq!(&coder.coded, &coded);
        let leaf_sum = coded.iter().map(|&leaf| cost(leaf)).fold(RdCost::default(), |a, b| a + b);
        prop_assert_eq!(leaf_sum.distortion, found.distortion);
    }
}

/// With zero margins, the extended shapes are skipped when the matching
/// 2-way axis shape exceeds `best_j`; the optimum needs `HORZ_3` here, so
/// only the open margin finds it.
#[test]
fn extended_margins_gate_the_three_and_four_way_trials() {
    let bands = |(_, y, w, h): Rect| {
        let distortion = if w == 4 && h == 5 {
            1 << 12
        } else if (y == 0 && h == 3 && w == 5)
            || (y == 8 && h == 4 && w == 4)
            || (y == 24 && h == 3 && w == 5)
        {
            0
        } else {
            1 << 20
        };
        RdCost {
            distortion,
            rate: Bits::whole(10),
        }
    };
    let root = (0, 0, 5, 5);
    let mut open = Synthetic::new(32, bands);
    let (tree, cost) = search_partition(&mut open, root, &full_search(), unit_lambda()).unwrap();
    assert!(
        matches!(
            tree,
            PartitionTree::Split {
                kind: Partition::Horz3,
                ..
            }
        ),
        "{tree:?}"
    );
    assert_eq!(
        cost.cost(unit_lambda()),
        optimum(&open, root, unit_lambda())
    );
    let closed = PresetParams {
        ext_three_way_margin: 0,
        ext_four_way_margin: 0,
        ..full_search()
    };
    let mut gated = Synthetic::new(32, bands);
    let (tree, _) = search_partition(&mut gated, root, &closed, unit_lambda()).unwrap();
    assert!(
        !matches!(
            tree,
            PartitionTree::Split {
                kind: Partition::Horz3,
                ..
            }
        ),
        "{tree:?}"
    );
    assert!(gated.leaf_evaluations < open.leaf_evaluations);
}

/// Early exit skips remaining binary shapes (`Horz`, `Vert`); with
/// `ext_three_way_margin = 0` `HORZ_3` is also skipped because `Horz` was
/// pruned, whereas `u8::MAX` still tries `HORZ_3`.
#[test]
fn early_exit_leaves_extended_shapes_to_the_margins() {
    let flat = |_: Rect| RdCost {
        distortion: 0,
        rate: Bits::whole(1),
    };
    let root = (0, 0, 5, 5);
    let closed = PresetParams {
        partition_early_exit: crate::preset::Levels::all(true),
        ext_three_way_margin: 0,
        ..full_search()
    };
    let mut skipped = Synthetic::new(32, flat);
    let (tree, _) = search_partition(&mut skipped, root, &closed, unit_lambda()).unwrap();
    assert!(matches!(tree, PartitionTree::Leaf(_)));
    assert!(!skipped.evaluated.contains_key(&(0, 8, 4, 4)));

    let open = PresetParams {
        partition_early_exit: crate::preset::Levels::all(true),
        ext_three_way_margin: u8::MAX,
        ..full_search()
    };
    let mut coder = Synthetic::new(32, flat);
    let (tree, _) = search_partition(&mut coder, root, &open, unit_lambda()).unwrap();
    assert!(matches!(tree, PartitionTree::Leaf(_)));
    assert!(
        coder.evaluated.contains_key(&(0, 8, 4, 4)),
        "HORZ_3 was not tried"
    );
    assert!(
        !coder.evaluated.contains_key(&(0, 0, 5, 4)),
        "HORZ was tried"
    );
}

/// The first-pass levels limit a guided search to blocks near them: with
/// window 0 and the level of a 16x16 block over the frame, the search codes
/// blocks of that level, and the blocks next to it that only an extended
/// shape reaches as leaves; a wider window evaluates more, the full search
/// most.
#[test]
fn levels_limit_the_searched_blocks() {
    use crate::rd::partition::{Levels, search_guided};
    let cost = |(x, y, w, h): Rect| RdCost {
        distortion: u64::from(((x * 7 + y * 13) % 29 + 3) << (w + h)),
        rate: Bits::whole(w + h),
    };
    let levels = |window| Levels {
        origin: (0, 0),
        stride: 4,
        cells: vec![8; 16],
        floors: Vec::new(),
        cuts: None,
        window,
    };
    let root = (0, 0, 5, 5);
    let evaluate = |window: Option<u8>| {
        let mut coder = Synthetic::new(32, cost);
        let levels = window.map(levels);
        search_guided(
            &mut coder,
            root,
            &full_search(),
            unit_lambda(),
            levels.as_ref(),
        )
        .unwrap();
        let mut sizes: Vec<u32> = coder.evaluated.keys().map(|&(_, _, w, h)| w + h).collect();
        sizes.sort_unstable();
        sizes.dedup();
        (coder.leaf_evaluations, sizes)
    };
    let (exact, exact_sizes) = evaluate(Some(0));
    let (near, near_sizes) = evaluate(Some(1));
    let (full, full_sizes) = evaluate(None);
    assert!(exact_sizes.contains(&8) && exact_sizes.iter().all(|size| (6..=9).contains(size)));
    assert!(near_sizes.iter().all(|size| (5..=10).contains(size)));
    assert_eq!(full_sizes.first(), Some(&4));
    assert!(exact < near && near < full, "{exact} {near} {full}");
}

/// One open-loop field over a 64x64 superblock whose block of side
/// `8 << size` at `(col, row)` has SAD `sad(size, col, row)`.
fn field(sad: impl Fn(usize, usize, usize) -> u32) -> std::sync::Arc<crate::hme::FrameMotion> {
    std::sync::Arc::new(crate::hme::FrameMotion::from_fn(
        (1, 1),
        |size, col, row| crate::kernels::motion::Motion {
            sad: sad(size, col, row),
            mv: [0, 0],
        },
    ))
}

/// The first pass splits the one quadrant whose 16x16 blocks predict far
/// better than it, keeps the others whole, and gives up without motion.
#[test]
fn first_pass_levels_split_where_the_quadrants_cost_less() {
    use crate::rd::partition::first_pass_levels;
    let preset = PresetParams {
        pd_window: crate::preset::Levels::all(2),
        pd0_leaf_bits: 8,
        ..PRESETS[6]
    };
    let in_first = |size: usize, col: usize, row: usize| {
        let side = 8usize << size;
        col * side < 32 && row * side < 32
    };
    let fields = [Some(field(|size, col, row| {
        match (size, in_first(size, col, row)) {
            (3, _) => 1_000_000,
            (2, true) => 100_000,
            (2, false) => 1000,
            (1, true) => 10,
            (1, false) => 400,
            _ => 200,
        }
    }))];
    let levels = first_pass_levels(
        &fields,
        (0, 0, 64),
        (unit_lambda(), 0),
        (&preset, crate::preset::PresetContext::default()),
    )
    .unwrap();
    assert_eq!(
        (levels.origin, levels.stride, levels.window),
        ((0, 0), 8, 2)
    );
    for (index, &level) in levels.cells.iter().enumerate() {
        let (col, row) = (index % 8, index / 8);
        let expected = if col < 4 && row < 4 { 8 } else { 10 };
        assert_eq!(level, expected, "cell ({col}, {row})");
    }
    let missing = [Some(field(
        |size, _, _| if size == 0 { u32::MAX } else { 50 },
    ))];
    assert!(
        first_pass_levels(
            &missing,
            (0, 0, 64),
            (unit_lambda(), 0),
            (&preset, crate::preset::PresetContext::default())
        )
        .is_none()
    );
    assert!(
        first_pass_levels(
            &[None],
            (0, 0, 64),
            (unit_lambda(), 0),
            (&preset, crate::preset::PresetContext::default())
        )
        .is_none()
    );
}

/// A block whose only partition falls outside the window still codes it:
/// the frame-edge root of a 24x24 frame can only split, which window 0 over
/// the level of a 32x32 block rejects.
#[test]
fn a_forced_partition_outside_the_window_still_codes() {
    use crate::rd::partition::{Levels, search_guided};
    let cost = |(_, _, w, h): Rect| RdCost {
        distortion: u64::from(3u32 << (w + h)),
        rate: Bits::whole(1),
    };
    let levels = Levels {
        origin: (0, 0),
        stride: 4,
        cells: vec![10; 16],
        floors: Vec::new(),
        cuts: None,
        window: 0,
    };
    let mut coder = Synthetic::new(24, cost);
    let (tree, _) = search_guided(
        &mut coder,
        (0, 0, 5, 5),
        &full_search(),
        unit_lambda(),
        Some(&levels),
    )
    .unwrap();
    assert!(
        matches!(
            tree,
            PartitionTree::Split {
                kind: Partition::Split,
                ..
            }
        ),
        "{tree:?}"
    );
}

/// With a cheap unsplit root, `SPLIT` stops at its first quadrant once the
/// quadrants cost more than `NONE`: the last quadrant is never coded.
#[test]
fn split_stops_at_the_budget_of_the_best_shape() {
    let cost = |(x, y, w, h): Rect| RdCost {
        distortion: if (x, y, w, h) == (0, 0, 4, 4) {
            1 << 10
        } else {
            1 << 20
        },
        rate: Bits::whole(1),
    };
    let mut coder = Synthetic::new(16, cost);
    let root = (0, 0, 4, 4);
    let (tree, found) = search_partition(&mut coder, root, &full_search(), unit_lambda()).unwrap();
    assert!(matches!(tree, PartitionTree::Leaf(_)), "{tree:?}");
    assert_eq!(
        found.cost(unit_lambda()),
        optimum(&coder, root, unit_lambda())
    );
    assert!(coder.evaluated.contains_key(&(0, 0, 3, 3)));
    assert!(
        !coder.evaluated.contains_key(&(8, 8, 3, 3)),
        "the last quadrant was coded"
    );
}

/// A coder with slack completes a shape that costs more than the best one, and
/// the best one still wins.
#[test]
fn slack_completes_dearer_shapes() {
    let cost = |(.., w, h): Rect| RdCost {
        distortion: if (w, h) == (4, 4) { 1 << 10 } else { 1 << 9 },
        rate: Bits::whole(1),
    };
    for (slack, completes) in [(1, false), (3, true)] {
        let mut coder = Synthetic::new(16, cost);
        coder.slack = slack;
        let root = (0, 0, 4, 4);
        let (tree, _) = search_partition(&mut coder, root, &full_search(), unit_lambda()).unwrap();
        assert!(matches!(tree, PartitionTree::Leaf(_)), "{tree:?}");
        assert_eq!(coder.evaluated.contains_key(&(8, 8, 3, 3)), completes);
    }
}

/// A node tries only the shapes that its coder admits, and every shape when it
/// codes none of them.
#[test]
fn a_guide_limits_the_shapes_of_a_node() {
    let cost = |(.., w, h): Rect| RdCost {
        distortion: 1 << (w + h),
        rate: Bits::whole(1),
    };
    for (admitted, limited) in [(Partition::None, true), (Partition::Vert4B, false)] {
        let mut coder = Synthetic::new(16, cost);
        coder.admitted = Some(admitted);
        search_partition(&mut coder, (0, 0, 4, 4), &full_search(), unit_lambda()).unwrap();
        assert_eq!(coder.evaluated.len() == 1, limited, "{admitted:?}");
    }
}

/// A visit that finds no tree under its budget keeps the budget as a bound:
/// a later visit under a lower budget codes nothing, and a visit without a
/// budget searches again, codes the `NONE` choice found before, and finds
/// the optimum.
#[test]
fn a_bound_skips_lower_budgets_and_searches_larger_ones() {
    use crate::rd::partition::search_visits;
    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let coder = Synthetic::new(16, busy);
    let root = (0, 0, 4, 4);
    let best = optimum(&coder, root, unit_lambda());
    let preset = full_search();
    let budgets = [Some(best - 1), Some(best / 2), None];
    let mut visits = Vec::new();
    for count in 1..=budgets.len() {
        let mut coder = Synthetic::new(16, busy);
        let found =
            search_visits(&mut coder, root, &preset, unit_lambda(), &budgets[..count]).unwrap();
        visits.push((
            found,
            coder.leaf_evaluations,
            coder.coded.len(),
            coder.evaluated,
        ));
    }
    assert_eq!(visits[0].0, [None]);
    assert_eq!(visits[1].0, [None, None]);
    assert_eq!(
        (visits[1].1, visits[1].2),
        (visits[0].1, visits[0].2),
        "the lower budget coded again"
    );
    let found = visits[2].0[2].map(|cost| cost.cost(unit_lambda()));
    assert_eq!(found, Some(best));
    assert_eq!(visits[2].3.get(&root), Some(&1), "NONE was searched again");
}

/// The `J` of the search with the early exit by plain recursion, without
/// budgets: `NONE`, `SPLIT`, the binary shape that halves the longer side,
/// then the rest, and once `NONE` costs no more than the best other shape,
/// only the extended shapes.
fn early_exit_optimum<F: Fn(Rect) -> RdCost>(
    coder: &Synthetic<F>,
    node: Rect,
    lambda: Lambda,
    extended: bool,
) -> u128 {
    if !coder.in_frame(node) {
        return 0;
    }
    let is_extended = |p: Partition| matches!(p, Partition::Horz3 | Partition::Horz4A);
    let mut partitions = coder.shapes(node);
    partitions.retain(|&p| extended || !is_extended(p));
    let long = if node.2 > node.3 {
        Partition::Vert
    } else {
        Partition::Horz
    };
    partitions.sort_by_key(|&p| match p {
        Partition::None => 0,
        Partition::Split => 1,
        _ if p == long => 2,
        _ => 3,
    });
    let (mut best, mut unsplit, mut split, mut exited) = (u128::MAX, None, u128::MAX, false);
    for partition in partitions {
        if exited && !is_extended(partition) {
            continue;
        }
        let rate = RdCost {
            distortion: 0,
            rate: Bits::whole(if partition == Partition::None { 1 } else { 2 }),
        };
        let j = rate.cost(lambda)
            + if partition == Partition::None {
                (coder.leaf_cost)(node).cost(lambda)
            } else {
                let nested = extended && !is_extended(partition);
                let children = coder.children(node, partition).unwrap();
                children
                    .into_iter()
                    .map(|child| early_exit_optimum(coder, child, lambda, nested))
                    .sum()
            };
        best = best.min(j);
        if partition == Partition::None {
            unsplit = Some(j);
            continue;
        }
        split = split.min(j);
        exited |= unsplit.is_some_and(|none| none <= split);
    }
    best
}

proptest! {
    /// Budgets do not change what the early exit finds: the shape that
    /// decides the exit searches under the best cost alone.
    #[test]
    fn budgets_keep_the_early_exit_result(seed in any::<u64>()) {
        let cost = move |(x, y, w, h): Rect| {
            let hash = (u64::from(x) << 40 | u64::from(y) << 20 | u64::from(w) << 8 | u64::from(h))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ seed;
            RdCost {
                distortion: (hash >> 40) % (64 << (w + h)),
                rate: Bits(hash % (64 << 8)),
            }
        };
        let preset = PresetParams {
            partition_early_exit: crate::preset::Levels::all(true),
            ..full_search()
        };
        let mut coder = Synthetic::new(32, cost);
        let root = (0, 0, 5, 5);
        let (_, found) = search_partition(&mut coder, root, &preset, unit_lambda()).unwrap();
        prop_assert_eq!(
            found.cost(unit_lambda()),
            early_exit_optimum(&coder, root, unit_lambda(), true)
        );
    }
}

fn breakout(level: u8) -> PresetParams {
    PresetParams {
        none_breakout: crate::preset::Levels::all(level),
        ..full_search()
    }
}

/// A root whose `NONE` leaf codes no coefficient ends there with the
/// breakout on, though splitting costs less; with it off the search splits.
#[test]
fn breakout_ends_a_node_whose_none_leaf_codes_no_coefficient() {
    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let root = (0, 0, 5, 5);
    for (level, leaf) in [(0, false), (1, true)] {
        let mut coder = Synthetic::new(32, busy);
        coder.uncoded.push(root);
        let (tree, _) =
            search_partition(&mut coder, root, &breakout(level), unit_lambda()).unwrap();
        assert_eq!(
            matches!(tree, PartitionTree::Leaf(_)),
            leaf,
            "level {level}: {tree:?}"
        );
        assert_eq!(coder.evaluated.contains_key(&(0, 0, 4, 4)), !leaf);
    }
}

/// `breakout_area` lets only blocks up to its log2 area end on an uncoded
/// `NONE` leaf: a 32x32 root with no coefficient searches on under 9 and
/// ends under 10.
#[test]
fn breakout_area_bounds_the_uncoded_breakout() {
    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let root = (0, 0, 5, 5);
    for (area, leaf) in [(9, false), (10, true)] {
        let mut coder = Synthetic::new(32, busy);
        coder.uncoded.push(root);
        let preset = PresetParams {
            breakout_area: crate::preset::Levels::all(area),
            ..breakout(1)
        };
        let (tree, _) = search_partition(&mut coder, root, &preset, unit_lambda()).unwrap();
        assert_eq!(
            matches!(tree, PartitionTree::Leaf(_)),
            leaf,
            "area {area}: {tree:?}"
        );
    }
}

/// A coded `NONE` leaf ends the node only under the level's thresholds: the
/// root's distortion of half a unit lambda per sample passes level 16 and
/// fails level 4, which leave the cheaper split to the search.
#[test]
fn breakout_ends_a_none_leaf_under_the_thresholds() {
    let cost = |node: Rect| RdCost {
        distortion: if node == (0, 0, 5, 5) { 512 } else { 0 },
        rate: Bits::whole(1),
    };
    let root = (0, 0, 5, 5);
    for (level, leaf) in [(0, false), (4, false), (16, true)] {
        let mut coder = Synthetic::new(32, cost);
        let (tree, _) =
            search_partition(&mut coder, root, &breakout(level), unit_lambda()).unwrap();
        assert_eq!(
            matches!(tree, PartitionTree::Leaf(_)),
            leaf,
            "level {level}: {tree:?}"
        );
        assert_eq!(coder.evaluated.contains_key(&(0, 0, 4, 4)), !leaf);
    }
}

/// An SDP node searches its luma root under its budget and its chroma root
/// under what the luma tree leaves: a budget the luma tree uses up codes no
/// chroma, and the chroma tree fails a budget its optimum reaches.
#[test]
fn sdp_chroma_searches_under_the_budget_the_luma_tree_leaves() {
    use crate::rd::partition::search_visits;
    let busy = |(x, _, w, h): Rect| RdCost {
        distortion: (1 << (2 * (w + h))) + u64::from(x),
        rate: Bits::whole(1),
    };
    let (node, luma, chroma) = ((128, 0, 5, 5), (0, 0, 5, 5), (64, 0, 5, 5));
    let sdp_coder = || {
        let mut coder = Synthetic::new(256, busy);
        coder.sdp = Some((node, luma, chroma));
        coder
    };
    let plain = sdp_coder();
    let (l, c) = (
        optimum(&plain, luma, unit_lambda()),
        optimum(&plain, chroma, unit_lambda()),
    );
    let visit = |budget| {
        let mut coder = sdp_coder();
        let found = search_visits(&mut coder, node, &full_search(), unit_lambda(), &[budget]);
        let chroma_coded = coder.evaluated.keys().any(|&(x, ..)| x >= 64);
        (
            found.unwrap()[0].map(|cost| cost.cost(unit_lambda())),
            chroma_coded,
        )
    };
    assert_eq!(visit(Some(l)), (None, false));
    assert_eq!(visit(Some(l + c)), (None, true));
    assert_eq!(visit(Some(l + c + 1)), (Some(l + c), true));
}

/// `hme_depth_floor = 0` keeps `floors` empty and yields the exact same
/// `Levels` and guided search as plain first-pass partition levels.
#[test]
fn hme_depth_floor_zero_matches_plain_first_pass_levels() {
    use crate::rd::partition::{first_pass_levels, search_guided};
    let preset = PresetParams {
        pd_window: crate::preset::Levels::all(3),
        pd0_leaf_bits: 8,
        hme_depth_floor: crate::preset::Levels::all(0),
        ..PRESETS[6]
    };
    let fields = [Some(field(|_, _, _| 0))];
    let levels = first_pass_levels(
        &fields,
        (0, 0, 64),
        (unit_lambda(), 0),
        (&preset, crate::preset::PresetContext::default()),
    )
    .unwrap();
    assert!(levels.floors.is_empty());
    assert_eq!(levels.cells, vec![12; 64]);

    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let mut coder = Synthetic::new(64, busy);
    search_guided(
        &mut coder,
        (0, 0, 6, 6),
        &full_search(),
        unit_lambda(),
        Some(&levels),
    )
    .unwrap();
    assert!(
        coder.evaluated.contains_key(&(0, 0, 5, 5)),
        "window 3 with floor off should still explore 32x32 children"
    );
}

/// Uniform low-SAD squares raise `floors` and clamp `cells`, blocking deeper
/// splits inside `search_guided` even when `pd_window` would allow them, while
/// leaving an unfloored moving quadrant free to split; 10-bit `depth = 2`
/// scales the SAD threshold identically.
#[test]
fn hme_depth_floor_clamps_uniform_low_sad_and_blocks_deeper_splits() {
    use crate::rd::partition::{first_pass_levels, search_guided};
    let preset = PresetParams {
        pd_window: crate::preset::Levels::all(3),
        pd0_leaf_bits: 8,
        hme_depth_floor: crate::preset::Levels::all(4),
        ..PRESETS[6]
    };
    let in_hot = |size: usize, col: usize, row: usize| {
        let side = 8usize << size;
        col * side < 32 && row * side < 32
    };
    let fields = [Some(field(|size, col, row| {
        let side = 8u32 << size;
        if size == 3 || in_hot(size, col, row) {
            side * side * 4
        } else {
            side * side / 8
        }
    }))];
    let ctx = crate::preset::PresetContext::default();
    let levels =
        first_pass_levels(&fields, (0, 0, 64), (unit_lambda(), 0), (&preset, ctx)).unwrap();
    for (idx, (&cell, &floor)) in levels.cells.iter().zip(&levels.floors).enumerate() {
        let (col, row) = (idx % 8, idx / 8);
        if col < 4 && row < 4 {
            assert_eq!(floor, 0, "hot quadrant cell ({col}, {row})");
        } else {
            assert_eq!(
                (cell, floor),
                (10, 10),
                "static quadrant cell ({col}, {row})"
            );
        }
    }

    let lambda_10 = Lambda {
        scale_q16: unit_lambda().scale_q16,
        ..Lambda::from_qindex(100, BitDepth::Ten).unwrap()
    };
    let lambda_10_levels =
        first_pass_levels(&fields, (0, 0, 64), (lambda_10, 2), (&preset, ctx)).unwrap();
    assert_eq!(lambda_10_levels.floors.len(), 64);

    let busy = |(.., w, h): Rect| RdCost {
        distortion: 1 << (2 * (w + h)),
        rate: Bits::whole(1),
    };
    let mut coder = Synthetic::new(64, busy);
    let (tree, _) = search_guided(
        &mut coder,
        (0, 0, 6, 6),
        &full_search(),
        unit_lambda(),
        Some(&levels),
    )
    .unwrap();
    let mut found = Vec::new();
    leaves(&coder, (0, 0, 6, 6), &tree, &mut found);
    assert!(
        found
            .iter()
            .any(|&(x, y, w, h)| x < 32 && y < 32 && w < 5 && h < 5),
        "hot quadrant should still split below 32x32: {found:?}"
    );
    assert!(
        coder
            .evaluated
            .keys()
            .filter(|&&(x, y, ..)| x >= 32 || y >= 32)
            .all(|&(.., w, h)| w + h >= 10),
        "floored static quadrants should never open children below 32x32"
    );
}

/// A single hot quadrant inside an otherwise flat square rejects the depth
/// floor on every enclosing square, and a high-SAD uniform square also stays
/// unfloored.
#[test]
fn hme_depth_floor_rejects_hot_quadrant_and_high_sad() {
    use crate::rd::partition::first_pass_levels;
    let preset = PresetParams {
        pd_window: crate::preset::Levels::all(3),
        pd0_leaf_bits: 8,
        hme_depth_floor: crate::preset::Levels::all(4),
        ..PRESETS[6]
    };
    let ctx = crate::preset::PresetContext::default();

    let one_hot_8x8 = [Some(field(
        |_, col, row| {
            if col == 0 && row == 0 { 40 } else { 0 }
        },
    ))];
    let levels =
        first_pass_levels(&one_hot_8x8, (0, 0, 64), (unit_lambda(), 0), (&preset, ctx)).unwrap();
    assert_eq!(levels.floors[0], 0, "hot 8x8 cell must stay unfloored");
    assert_eq!(
        levels.floors[1], 0,
        "enclosing 16x16 with hot 8x8 must stay unfloored"
    );
    assert_eq!(
        levels.floors[2], 8,
        "sibling static 16x16 in the same 32x32 floors at 16x16"
    );
    assert_eq!(
        levels.floors[4], 10,
        "sibling static 32x32 quadrant floors at 32x32"
    );

    let high_sad = [Some(field(|size, _, _| {
        let side = 8u32 << size;
        side * side * 2
    }))];
    let high =
        first_pass_levels(&high_sad, (0, 0, 64), (unit_lambda(), 0), (&preset, ctx)).unwrap();
    assert!(
        high.floors.iter().all(|&f| f == 0),
        "high-SAD uniform block must not raise the depth floor: {:?}",
        high.floors
    );
}

/// A floored square overlapping a frame edge still allows the forced split at
/// the edge root and codes valid leaves inside the frame.
#[test]
fn hme_depth_floor_handles_frame_edge_forced_split() {
    use crate::rd::partition::{Levels, search_guided};
    let cost = |(_, _, w, h): Rect| RdCost {
        distortion: u64::from(3u32 << (w + h)),
        rate: Bits::whole(1),
    };
    let levels = Levels {
        origin: (0, 0),
        stride: 4,
        cells: vec![10; 16],
        floors: vec![10; 16],
        cuts: None,
        window: 3,
    };
    let mut coder = Synthetic::new(24, cost);
    let (tree, _) = search_guided(
        &mut coder,
        (0, 0, 5, 5),
        &full_search(),
        unit_lambda(),
        Some(&levels),
    )
    .unwrap();
    let mut found = Vec::new();
    leaves(&coder, (0, 0, 5, 5), &tree, &mut found);
    assert_eq!(coder.coded, found);
    assert!(
        found
            .iter()
            .all(|&(x, y, w, h)| x + (1 << w) <= 24 && y + (1 << h) <= 24)
    );
    let area: u32 = found.iter().map(|&(.., w, h)| 1 << (w + h)).sum();
    assert_eq!(area, 24 * 24);
}

/// The samples of a tile with the 64x64 luma source `plane`.
fn luma(plane: &[u16], depth: BitDepth) -> Samples {
    Samples::with_luma(plane, 64, depth)
}

/// Intra spatial-variance PD0 keeps flat regions unsplit, splits high-contrast
/// quadrants, honors `hme_depth_floor`, is bit-depth invariant across 8/10-bit,
/// refuses other sides, and reports a square outside the source.
#[test]
fn first_pass_intra_levels_variance_floor_and_bit_depth() {
    use crate::rd::partition::first_pass_intra_levels;
    let ctx = crate::preset::PresetContext::default();
    let preset = PresetParams {
        pd_window: crate::preset::Levels::all(2),
        pd0_leaf_bits: 8,
        hme_depth_floor: crate::preset::Levels::all(4),
        ..PRESETS[6]
    };
    let mut plane8 = vec![128u16; 64 * 64];
    let lambda8 = Lambda::from_qindex(110, BitDepth::Eight).unwrap();
    let flat = first_pass_intra_levels(
        (&luma(&plane8, BitDepth::Eight), None),
        (0, 0, 64),
        (lambda8, 0),
        (&preset, ctx),
    )
    .unwrap()
    .unwrap();
    assert_eq!(flat.cells, vec![12; 64]);
    assert_eq!(flat.floors, vec![12; 64]);

    for y in 0..32 {
        for x in 0..32 {
            let block = ((x / 8) + (y / 8)) % 2;
            plane8[y * 64 + x] = if block == 0 { 20 } else { 235 };
        }
    }
    let split8 = first_pass_intra_levels(
        (&luma(&plane8, BitDepth::Eight), None),
        (0, 0, 64),
        (lambda8, 0),
        (&preset, ctx),
    )
    .unwrap()
    .unwrap();
    for (idx, (&cell, &floor)) in split8.cells.iter().zip(&split8.floors).enumerate() {
        let (col, row) = (idx % 8, idx / 8);
        if col < 4 && row < 4 {
            assert_eq!((cell, floor), (6, 0), "textured cell ({col}, {row})");
        } else {
            assert_eq!((cell, floor), (10, 10), "flat cell ({col}, {row})");
        }
    }

    let plane10: Vec<u16> = plane8.iter().map(|&p| p << 2).collect();
    let lambda10 = Lambda::from_qindex(110, BitDepth::Ten).unwrap();
    let split10 = first_pass_intra_levels(
        (&luma(&plane10, BitDepth::Ten), None),
        (0, 0, 64),
        (lambda10, 2),
        (&preset, ctx),
    )
    .unwrap()
    .unwrap();
    assert_eq!(split10.cells, split8.cells);
    assert_eq!(split10.floors, split8.floors);

    let source = luma(&plane8, BitDepth::Eight);
    let levels =
        |rect| first_pass_intra_levels((&source, None), rect, (lambda8, 0), (&preset, ctx));
    for side in [4, 24] {
        assert!(levels((0, 0, side)).unwrap().is_none());
    }
    for outside in [(8, 0, 64), (0, 8, 64)] {
        assert!(levels(outside).is_err());
    }
}

/// Progressive `fast_partition` levels: level 1 enforces early exit over
/// `HORZ`/`VERT` when `NONE` beats `SPLIT`, level 3 prunes NSQ shapes except on
/// boundary nodes requiring them, and level 4 codes a direct open-loop quadtree
/// with zero speculative `save` calls while keeping non-multiple-of-64 frames
/// codable.
#[test]
fn fast_partition_levels_prune_progressively_and_keep_boundaries_codable() {
    use crate::rd::partition::{Levels, search_guided};
    let preset_at = |level| PresetParams {
        fast_partition: crate::preset::Levels::all(level),
        extended_sdp: 0,
        ..full_search()
    };

    let prefer_horz_if_unchecked = sized(&[((5, 5), 100), ((4, 4), 40), ((5, 4), 10)]);
    let mut off = Synthetic::new(32, &prefer_horz_if_unchecked);
    let (tree_off, _) =
        search_partition(&mut off, (0, 0, 5, 5), &preset_at(0), unit_lambda()).unwrap();
    assert!(matches!(
        tree_off,
        PartitionTree::Split {
            kind: Partition::Horz,
            ..
        }
    ));
    let mut lvl1 = Synthetic::new(32, &prefer_horz_if_unchecked);
    let (tree_lvl1, _) =
        search_partition(&mut lvl1, (0, 0, 5, 5), &preset_at(1), unit_lambda()).unwrap();
    assert!(matches!(tree_lvl1, PartitionTree::Leaf(_)));
    assert!(!lvl1.evaluated.contains_key(&(0, 0, 5, 4)));

    let prefer_horz = sized(&[((5, 5), 500), ((4, 4), 100), ((5, 4), 10)]);
    let levels_w2 = Levels {
        origin: (0, 0),
        stride: 4,
        cells: vec![10; 16],
        floors: Vec::new(),
        cuts: None,
        window: 2,
    };
    let mut lvl3 = Synthetic::new(32, &prefer_horz);
    let (tree_lvl3, _) = search_guided(
        &mut lvl3,
        (0, 0, 5, 5),
        &preset_at(3),
        unit_lambda(),
        Some(&levels_w2),
    )
    .unwrap();
    assert!(matches!(
        tree_lvl3,
        PartitionTree::Split {
            kind: Partition::Split,
            ..
        }
    ));
    assert!(!lvl3.evaluated.contains_key(&(0, 0, 5, 4)));

    let mut forced_horz = Synthetic::new(32, &prefer_horz);
    forced_horz.horz_only.push((0, 0, 5, 5));
    let (tree_forced, _) = search_guided(
        &mut forced_horz,
        (0, 0, 5, 5),
        &preset_at(3),
        unit_lambda(),
        Some(&levels_w2),
    )
    .unwrap();
    assert!(matches!(
        tree_forced,
        PartitionTree::Split {
            kind: Partition::Horz,
            ..
        }
    ));

    let mut mixed_cells = vec![10u8; 16];
    for row in 0..2 {
        for col in 0..2 {
            mixed_cells[row * 4 + col] = 8;
        }
    }
    let mixed = Levels {
        origin: (0, 0),
        stride: 4,
        cells: mixed_cells,
        floors: Vec::new(),
        cuts: None,
        window: 2,
    };
    let mut lvl4 = Synthetic::new(32, &prefer_horz);
    let (tree_lvl4, _) = search_guided(
        &mut lvl4,
        (0, 0, 5, 5),
        &preset_at(4),
        unit_lambda(),
        Some(&mixed),
    )
    .unwrap();
    assert_eq!(lvl4.saves, 0, "direct quadtree should not save snapshots");
    assert!(
        !lvl4.evaluated.contains_key(&(0, 0, 5, 5)),
        "root with lo < level should split directly without evaluating NONE"
    );
    let mut found = Vec::new();
    leaves(&lvl4, (0, 0, 5, 5), &tree_lvl4, &mut found);
    assert_eq!(found.len(), 4);
    assert_eq!(lvl4.coded, found);

    let mut av2_lvl4 = Synthetic::new(32, &prefer_horz);
    av2_lvl4.binary_only = true;
    let (tree_av2, _) = search_guided(
        &mut av2_lvl4,
        (0, 0, 5, 5),
        &preset_at(4),
        unit_lambda(),
        Some(&mixed),
    )
    .unwrap();
    assert_eq!(
        av2_lvl4.saves, 0,
        "AV2 binary-only direct quadtree should not save snapshots"
    );
    let mut av2_leaves = Vec::new();
    leaves(&av2_lvl4, (0, 0, 5, 5), &tree_av2, &mut av2_leaves);
    assert_eq!(av2_leaves.len(), 4);
    assert!(av2_leaves.iter().all(|&(.., w, h)| w == 4 && h == 4));
    assert!(!av2_lvl4.evaluated.contains_key(&(0, 0, 5, 4)));

    let min_clamped = PresetParams {
        min_block_log2: crate::preset::Levels::all(5),
        ..preset_at(4)
    };
    let mut clamped = Synthetic::new(32, &prefer_horz);
    let (tree_clamped, _) = search_guided(
        &mut clamped,
        (0, 0, 5, 5),
        &min_clamped,
        unit_lambda(),
        Some(&mixed),
    )
    .unwrap();
    assert!(matches!(tree_clamped, PartitionTree::Leaf(_)));
    assert_eq!(clamped.saves, 0);

    let edge_levels = Levels {
        origin: (0, 0),
        stride: 4,
        cells: vec![10; 16],
        floors: Vec::new(),
        cuts: None,
        window: 0,
    };
    for level in [2, 3, 4] {
        let mut edge = Synthetic::new(24, &prefer_horz);
        let (tree, _) = search_guided(
            &mut edge,
            (0, 0, 5, 5),
            &preset_at(level),
            unit_lambda(),
            Some(&edge_levels),
        )
        .unwrap();
        let mut edge_leaves = Vec::new();
        leaves(&edge, (0, 0, 5, 5), &tree, &mut edge_leaves);
        assert_eq!(edge.coded, edge_leaves);
        assert_eq!(
            edge_leaves
                .iter()
                .map(|&(.., w, h)| 1u32 << (w + h))
                .sum::<u32>(),
            24 * 24
        );
    }
}

/// `select_first_pass_levels` keeps `pd_window == 255, fast_partition == 0`
/// off (`None`), activates effective PD0 guidance (`window = 2`) for
/// `fast_partition` levels 1–4 even when `pd_window == 255`, and preserves
/// an explicit `pd_window`.
#[test]
fn select_first_pass_levels_activates_guidance_when_pd_window_is_off() {
    use crate::rd::partition::{search_guided, select_first_pass_levels};
    let ctx = crate::preset::PresetContext::default();
    let source = luma(&[128; 64 * 64], BitDepth::Eight);
    let fields = [Some(field(|_, _, _| 0))];
    let lambda = Lambda::from_qindex(110, BitDepth::Eight).unwrap();
    let preset_with = |pd_window, fast_partition| PresetParams {
        pd_window: crate::preset::Levels::all(pd_window),
        fast_partition: crate::preset::Levels::all(fast_partition),
        extended_sdp: 0,
        ..PRESETS[0]
    };

    for open_loop in [None, Some(fields.as_slice())] {
        assert!(
            select_first_pass_levels(
                open_loop,
                (&source, None),
                Some((0, 0, 64)),
                (lambda, 0),
                (&preset_with(u8::MAX, 0), ctx),
            )
            .unwrap()
            .is_none()
        );
    }

    for level in 1..=4 {
        for open_loop in [None, Some(fields.as_slice())] {
            let p = preset_with(u8::MAX, level);
            let levels = select_first_pass_levels(
                open_loop,
                (&source, None),
                Some((0, 0, 64)),
                (lambda, 0),
                (&p, ctx),
            )
            .unwrap()
            .expect("fast_partition > 0 should activate PD0 guidance");
            assert_eq!(levels.window, 2);
            assert_eq!(levels.cells, vec![12; 64]);
        }
    }

    let explicit = preset_with(1, 3);
    let levels = select_first_pass_levels(
        None,
        (&source, None),
        Some((0, 0, 64)),
        (lambda, 0),
        (&explicit, ctx),
    )
    .unwrap()
    .unwrap();
    assert_eq!(levels.window, 1);

    let prefer_small_or_horz = sized(&[((6, 6), 500), ((6, 5), 10), ((3, 3), 1)]);
    for level in [1u8, 3] {
        let p = preset_with(u8::MAX, level);
        let levels = select_first_pass_levels(
            None,
            (&source, None),
            Some((0, 0, 64)),
            (lambda, 0),
            (&p, ctx),
        )
        .unwrap()
        .unwrap();
        let mut coder = Synthetic::new(64, &prefer_small_or_horz);
        search_guided(&mut coder, (0, 0, 6, 6), &p, unit_lambda(), Some(&levels)).unwrap();
        assert!(
            !coder.evaluated.contains_key(&(0, 0, 3, 3)),
            "level {level} should prune 8x8 leaves outside window 2 from 64x64 cell"
        );
        if level == 3 {
            assert!(
                !coder.evaluated.contains_key(&(0, 0, 6, 5)),
                "level 3 should prune NSQ HORZ when pd_window is 255"
            );
        }
    }
}

#[test]
fn screen_fast_partition_level_2_tries_both_halvings_of_a_square() {
    use crate::preset::SCREEN_PRESETS;
    use crate::rd::partition::{search_guided, select_first_pass_levels};
    let ctx = crate::preset::PresetContext::default();
    let source = luma(&[128; 64 * 64], BitDepth::Eight);
    let lambda = Lambda::from_qindex(110, BitDepth::Eight).unwrap();
    let p = &SCREEN_PRESETS[5];
    let levels = select_first_pass_levels(
        None,
        (&source, None),
        Some((0, 0, 64)),
        (lambda, 0),
        (p, ctx),
    )
    .unwrap()
    .unwrap();
    let prefer_horz = sized(&[
        ((6, 6), 5000),
        ((6, 5), 1000),
        ((5, 5), 100),
        ((5, 6), 1000),
        ((6, 4), 10),
        ((4, 6), 10),
    ]);
    for level in [2, 3] {
        let p = PresetParams {
            fast_partition: crate::preset::Levels::all(level),
            ..*p
        };
        let mut coder = Synthetic::new(64, &prefer_horz);
        coder.binary_only = true;
        coder.nsq = Some(Partition::Horz);
        search_guided(&mut coder, (0, 0, 6, 6), &p, unit_lambda(), Some(&levels)).unwrap();
        for (node, tried) in [
            ((0, 0, 6, 5), true),
            ((0, 0, 5, 6), level == 2),
            ((0, 0, 6, 4), true),
            ((0, 0, 4, 6), false),
        ] {
            assert_eq!(
                coder.evaluated.contains_key(&node),
                tried,
                "level {level} {node:?}"
            );
        }
    }

    let mut boundary = Synthetic::new(64, &prefer_horz);
    boundary.horz_only.push((0, 0, 6, 6));
    let (tree, _) = search_guided(&mut boundary, (0, 0, 6, 6), p, unit_lambda(), Some(&levels))
        .expect("single-candidate boundary node should remain codable");
    assert!(matches!(
        tree,
        PartitionTree::Split {
            kind: Partition::Horz,
            ..
        }
    ));
}

/// `fast_partition` level 2 merges the coded quadrants of a square into the
/// halves of `HORZ` and `VERT` without a leaf search of a half, except where a
/// half cannot code the choices of its quadrants. `VERT` codes nothing when
/// `NONE` of the square costs less than the quadrants. Level 3 merges only the cut
/// of the first pass, or rows without a cut, and nothing without a mask.
#[test]
fn quadrants_merge_into_the_cheaper_halves() {
    use crate::fast_md::FastSplitMask;
    use crate::rd::partition::{Levels, search_guided};
    type Case = (
        &'static str,
        u8,
        Option<Partition>,
        [u64; 3],
        &'static [(u32, u32)],
        &'static [Rect],
        usize,
    );
    const ROWS: &[Rect] = &[(0, 0, 5, 4), (0, 16, 5, 4)];
    const COLUMNS: &[Rect] = &[(0, 0, 4, 5), (16, 0, 4, 5)];
    const QUADRANTS: &[Rect] = &[(0, 0, 4, 4), (16, 0, 4, 4), (0, 16, 4, 4), (16, 16, 4, 4)];
    let split = Partition::Split;
    let (horz, vert) = (Some(Partition::Horz), Some(Partition::Vert));
    let cases: [Case; 10] = [
        (
            "square wins",
            2,
            None,
            [150, 250, 10],
            &[],
            &[(0, 0, 5, 5)],
            0,
        ),
        ("rows win", 2, None, [1000, 150, 180], &[], ROWS, 0),
        ("columns win", 2, horz, [1000, 180, 150], &[], COLUMNS, 0),
        (
            "quadrants win",
            2,
            None,
            [1000, 250, 250],
            &[],
            QUADRANTS,
            0,
        ),
        (
            "no choice codes",
            2,
            None,
            [1000, 150, 250],
            &[(5, 4)],
            ROWS,
            2,
        ),
        ("no mask", 3, None, [1000, 150, 180], &[], QUADRANTS, 0),
        ("no cut", 3, Some(split), [1000, 180, 150], &[], ROWS, 0),
        ("cut rows", 3, horz, [1000, 180, 150], &[], ROWS, 0),
        ("cut columns", 3, vert, [1000, 150, 180], &[], COLUMNS, 0),
        (
            "no cut codes",
            3,
            vert,
            [1000, 150, 180],
            &[(4, 5)],
            COLUMNS,
            2,
        ),
    ];
    for (name, level, cut, [square, row, column], refused, expected, searched) in cases {
        let mut mask = FastSplitMask::new(0, 0);
        match cut {
            Some(cut) if cut != split => mask.set_halves((0, 0, 32), cut, [true; 2]),
            _ => mask.set_split((0, 0, 32)),
        }
        let mut levels = Levels::of_mask(&mask, (0, 0, 32), 2, false);
        levels.cuts = levels.cuts.filter(|_| cut.is_some());
        let preset = PresetParams {
            fast_partition: crate::preset::Levels::all(level),
            min_block_log2: crate::preset::Levels::all(4),
            extended_sdp: 0,
            ..full_search()
        };
        let cost = |(.., w, h): Rect| RdCost {
            distortion: match (w, h) {
                (5, 5) => square,
                (5, 4) => row,
                (4, 5) => column,
                _ => 100,
            },
            rate: Bits(0),
        };
        let mut coder = Synthetic::new(32, cost);
        coder.binary_only = true;
        coder.refused = refused.to_vec();
        let (tree, _) = search_guided(
            &mut coder,
            (0, 0, 5, 5),
            &preset,
            unit_lambda(),
            Some(&levels),
        )
        .unwrap();
        let mut found = Vec::new();
        leaves(&coder, (0, 0, 5, 5), &tree, &mut found);
        assert_eq!(found, expected, "{name}");
        assert_eq!(coder.coded, expected, "{name}: the live state");
        let halves = coder.evaluated.keys().filter(|&&(.., w, h)| w != h);
        assert_eq!(halves.count(), searched, "{name}: searched halves");
    }
}

/// `fast_partition` level 4 codes the tree of a mask with its whole halves, and
/// searches no other block.
#[test]
fn a_direct_tree_keeps_the_whole_halves_of_a_mask() {
    use crate::fast_md::FastSplitMask;
    use crate::rd::partition::{Levels, search_guided};
    let preset = PresetParams {
        fast_partition: crate::preset::Levels::all(4),
        extended_sdp: 0,
        ..full_search()
    };
    let mut mask = FastSplitMask::new(0, 0);
    mask.set_halves((0, 0, 32), Partition::Vert, [true, false]);
    let levels = Levels::of_mask(&mask, (0, 0, 32), 0, false);
    let mut coder = Synthetic::new(32, sized(&[]));
    coder.binary_only = true;
    let root = (0, 0, 5, 5);
    let (tree, _) = search_guided(&mut coder, root, &preset, unit_lambda(), Some(&levels)).unwrap();
    let mut found = Vec::new();
    leaves(&coder, root, &tree, &mut found);
    assert_eq!(found, [(0, 0, 4, 5), (16, 0, 4, 4), (16, 16, 4, 4)]);
    assert_eq!((coder.evaluated.len(), coder.saves), (3, 0));
}

/// A mask of a 256x256 superblock gives every cell the level of its leaf.
#[test]
fn a_mask_of_256_gives_the_levels_of_large_leaves() {
    use crate::fast_md::FastSplitMask;
    use crate::rd::partition::Levels;
    let mut mask = FastSplitMask::new(0, 256);
    mask.set_halves((0, 256, 256), Partition::Vert, [true, false]);
    mask.set_split((128, 384, 128));
    let levels = Levels::of_mask(&mask, (0, 256, 256), 2, false);
    let expected = (0..32 * 32).map(|i| match (i % 32, i / 32) {
        (0..16, _) => 15,
        (_, 0..16) => 14,
        _ => 12,
    });
    assert!(levels.cells.iter().copied().eq(expected));
}

/// The levels of a mask are those of its leaves, a half between the squares, and
/// only a flat leaf is a floor.
#[test]
fn a_mask_gives_the_levels_of_its_leaves() {
    use crate::fast_md::FastSplitMask;
    use crate::rd::partition::Levels;
    let mut mask = FastSplitMask::new(64, 0);
    mask.set_split((64, 0, 64));
    mask.set_halves((64, 0, 32), Partition::Vert, [true, false]);
    mask.set_split((80, 16, 16));
    mask.set_flat((96, 32, 32));
    for floor in [false, true] {
        let levels = Levels::of_mask(&mask, (64, 0, 64), 2, floor);
        #[rustfmt::skip]
        let cells = [
            [ 9,  9,  8,  8, 10, 10, 10, 10],
            [ 9,  9,  8,  8, 10, 10, 10, 10],
            [ 9,  9,  6,  6, 10, 10, 10, 10],
            [ 9,  9,  6,  6, 10, 10, 10, 10],
            [10, 10, 10, 10, 10, 10, 10, 10],
            [10, 10, 10, 10, 10, 10, 10, 10],
            [10, 10, 10, 10, 10, 10, 10, 10],
            [10, 10, 10, 10, 10, 10, 10, 10],
        ];
        assert_eq!(levels.cells, cells.concat());
        for (origin, allowed) in [((96, 32), !floor), ((96, 0), true), ((64, 32), true)] {
            assert_eq!(levels.allows_floor(origin, (4, 4)), allowed, "{origin:?}");
        }
    }
}

/// Centered `1:2:1` blocks where `NONE` is arbitrarily worse than `HORZ` still
/// try `HORZ_3` even when `ext_three_way_margin == 0`.
#[test]
fn centered_three_way_strip_stays_unpruned_at_zero_margin() {
    let strip = |(_, y, w, h): Rect| {
        let flat = (y == 0 && h == 3 && w == 5)
            || (y == 8 && h == 4 && w == 4)
            || (y == 24 && h == 3 && w == 5);
        RdCost {
            distortion: if flat {
                0
            } else if h == 4 && w == 5 {
                64
            } else {
                1 << 20
            },
            rate: Bits::whole(10),
        }
    };
    let closed = PresetParams {
        ext_three_way_margin: 0,
        ext_four_way_margin: 0,
        ..full_search()
    };
    let mut coder = Synthetic::new(32, strip);
    let (tree, _) = search_partition(&mut coder, (0, 0, 5, 5), &closed, unit_lambda()).unwrap();
    assert!(matches!(
        tree,
        PartitionTree::Split {
            kind: Partition::Horz3,
            ..
        }
    ));
}

/// Luma projection pre-scoring prunes mismatched 4-way shapes on `1:2:1`
/// stripes while `CHROMA_PART` bypasses projection gating, and
/// `ext_partitions == 1` preserves the 3-way cost bound cleanly.
#[test]
fn luma_projection_scores_prunes_and_chroma_bypasses() {
    let three_band: Vec<u16> = (0..64 * 64)
        .map(|i| {
            if (16..48).contains(&(i / 64)) {
                220
            } else {
                20
            }
        })
        .collect();
    let sample_plane = luma(&three_band, BitDepth::Eight);
    let prefer_ext = |(x, y, w, h): Rect| RdCost {
        distortion: match (w, h) {
            (6, 6) => 1 << 24,
            (6, 5) if y == 24 => 1,
            (6, 4) if y == 8 => 1,
            (6, 3) if y == 0 || y == 56 => 1,
            (6, 4) if y == 0 || y == 48 => 10,
            (5, 5) if y == 16 && (x == 0 || x == 32) => 10,
            (6, 5) => 100,
            (5, 6) => 500,
            _ => 1 << 20,
        },
        rate: Bits(0),
    };
    let preset = PresetParams {
        ext_three_way_margin: 16,
        ext_four_way_margin: 16,
        ext_partitions: 2,
        sdp: true,
        sdp_chroma_search: 2,
        fast_partition: crate::preset::Levels::all(0),
        ..full_search()
    };
    let mut luma_coder = Synthetic::new(64, prefer_ext);
    luma_coder.samples = Some(sample_plane);
    let (tree, _) =
        search_partition(&mut luma_coder, (0, 0, 6, 6), &preset, unit_lambda()).unwrap();
    assert!(
        matches!(
            tree,
            PartitionTree::Split {
                kind: Partition::Horz3,
                ..
            }
        ),
        "1:2:1 stripe should select Horz3: {tree:?}"
    );
    assert!(
        !luma_coder.evaluated.contains_key(&(0, 24, 6, 5)),
        "Horz4A should be pruned on a 1:2:1 stripe"
    );

    let mut chroma_coder = Synthetic::new(128, prefer_ext);
    chroma_coder.samples = Some(luma(&three_band, BitDepth::Eight));
    chroma_coder.sdp = Some(((64, 0, 6, 6), (64, 64, 6, 6), (0, 0, 6, 6)));
    let (tree, _) =
        search_partition(&mut chroma_coder, (64, 0, 6, 6), &preset, unit_lambda()).unwrap();
    let PartitionTree::Sdp { chroma, .. } = tree else {
        panic!("expected SDP tree");
    };
    assert!(
        matches!(
            *chroma,
            PartitionTree::Split {
                kind: Partition::Horz4A,
                ..
            }
        ),
        "CHROMA_PART must bypass luma projection gating: {chroma:?}"
    );
}

/// `Lambda::chroma_rate_pct` scales `CHROMA_PART` rates without re-weighting
/// chroma distortion (`1.0x` SSE).
#[test]
fn sdp_chroma_rate_pct_scales_rates_without_distortion_weight() {
    assert_eq!(Lambda::chroma_rate_pct(150, 1, 1), 150);
    assert_eq!(Lambda::chroma_rate_pct(150, 1, 0), 125);
    assert_eq!(Lambda::chroma_rate_pct(150, 0, 0), 113);

    let mut coder = Synthetic::new(64, |_| RdCost {
        distortion: 500,
        rate: Bits::whole(10),
    });
    coder.sdp = Some(((0, 0, 5, 5), (32, 0, 5, 5), (0, 32, 5, 5)));
    coder.chroma_rate = 150;
    let preset = PresetParams {
        sdp: true,
        sdp_chroma_search: 2,
        ..full_search()
    };
    let (tree, cost) = search_partition(&mut coder, (0, 0, 5, 5), &preset, unit_lambda()).unwrap();
    assert!(matches!(tree, PartitionTree::Sdp { .. }));
    assert_eq!(cost.distortion, 1000);
    assert_eq!(cost.rate, Bits::whole(27) + Bits(128));
}

/// `first_pass_intra_levels` and `first_pass_levels` lift cleanly to `128x128`
/// and `256x256` with `whole` boundary invariance and `mv_l1_spread <= 4`.
#[test]
fn first_pass_intra_and_inter_levels_lift_to_256() {
    use crate::rd::partition::{first_pass_intra_levels, first_pass_levels};
    let ctx = crate::preset::PresetContext::default();
    let lambda = Lambda::from_qindex(110, BitDepth::Eight).unwrap();
    let flat_buf = vec![128; 256 * 256];
    let flat_src = Samples::with_luma(&flat_buf, 256, BitDepth::Eight);
    let preset = PresetParams {
        max_block_log2: 8,
        pd_window: crate::preset::Levels::all(2),
        hme_depth_floor: crate::preset::Levels::all(0),
        ..PRESETS[6]
    };
    let intra =
        first_pass_intra_levels((&flat_src, None), (0, 0, 256), (lambda, 0), (&preset, ctx))
            .unwrap()
            .unwrap();
    assert!(intra.cells.iter().all(|&c| c == 16));

    let edge_buf = vec![128; 128 * 128];
    let edge_src = Samples::with_luma(&edge_buf, 128, BitDepth::Eight);
    let edge = first_pass_intra_levels((&edge_src, None), (0, 0, 256), (lambda, 0), (&preset, ctx))
        .unwrap()
        .unwrap();
    assert!(edge.cells.iter().all(|&c| c < 16));

    let field_256 = |spread: bool| {
        std::sync::Arc::new(crate::hme::FrameMotion::from_fn(
            (4, 4),
            |size, col, row| {
                let side = 8usize << size;
                let mv = if spread && col * side < 64 && row * side < 64 {
                    [20, 0]
                } else {
                    [0, 0]
                };
                crate::kernels::motion::Motion { sad: 0, mv }
            },
        ))
    };
    let inter_ok = first_pass_levels(
        &[Some(field_256(false))],
        (0, 0, 256),
        (lambda, 0),
        (&preset, ctx),
    )
    .unwrap();
    assert_eq!(inter_ok.cells.len(), 32 * 32);
    assert!(inter_ok.cells.iter().all(|&c| c == 16));

    let preset_floor = PresetParams {
        hme_depth_floor: crate::preset::Levels::all(4),
        ..preset
    };
    let inter_spread = first_pass_levels(
        &[Some(field_256(true))],
        (0, 0, 256),
        (lambda, 0),
        (&preset_floor, ctx),
    )
    .unwrap();
    assert!(inter_spread.floors.iter().all(|&f| f < 16));
}

/// `extended_sdp >= 2` skips region search when split `cost.distortion == 0`
/// and runs it when distortion is positive.
#[test]
fn extended_sdp_level_2_skips_zero_distortion() {
    let preset = PresetParams {
        extended_sdp: 2,
        ..full_search()
    };
    let mut zero = Synthetic::new(32, |_| RdCost {
        distortion: 0,
        rate: Bits::whole(10),
    });
    zero.binary_only = true;
    zero.allow_region = true;
    let (tree, _) = search_partition(&mut zero, (0, 0, 5, 5), &preset, unit_lambda()).unwrap();
    assert!(!matches!(tree, PartitionTree::Region { .. }));
    let saves_zero = zero.saves;

    let mut nonzero = Synthetic::new(32, |(_, _, w, h)| RdCost {
        distortion: if w + h == 10 { 10_000 } else { 10 },
        rate: Bits::whole(10),
    });
    nonzero.binary_only = true;
    nonzero.allow_region = true;
    let _ = search_partition(&mut nonzero, (0, 0, 5, 5), &preset, unit_lambda()).unwrap();
    assert!(nonzero.saves > saves_zero);
}

#[test]
fn luma_partition_at_covers_fourth_child_of_horz3_and_vert3() {
    use crate::rd::partition::luma_partition_at;
    let leaf = || PartitionTree::Leaf(LeafChoice::DC);
    let horz3 = PartitionTree::Split {
        kind: Partition::Horz3,
        children: vec![
            leaf(),
            leaf(),
            leaf(),
            PartitionTree::Split {
                kind: Partition::Horz,
                children: vec![leaf(), leaf()],
            },
        ],
    };
    assert_eq!(
        luma_partition_at(&horz3, (0, 0, 64, 64), (0, 48, 64, 16)),
        Some(Partition::Horz)
    );
    assert_eq!(
        luma_partition_at(&horz3, (0, 0, 64, 64), (32, 16, 32, 32)),
        Some(Partition::None)
    );
    let vert3 = PartitionTree::Split {
        kind: Partition::Vert3,
        children: vec![
            leaf(),
            leaf(),
            leaf(),
            PartitionTree::Split {
                kind: Partition::Vert,
                children: vec![leaf(), leaf()],
            },
        ],
    };
    assert_eq!(
        luma_partition_at(&vert3, (0, 0, 64, 64), (48, 0, 16, 64)),
        Some(Partition::Vert)
    );
    assert_eq!(
        luma_partition_at(&vert3, (0, 0, 64, 64), (16, 32, 32, 32)),
        Some(Partition::None)
    );
}
