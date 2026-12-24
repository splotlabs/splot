// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Wavefront superblock search inside one tile.
//!
//! Every active superblock row searches on a row facade of its own, recycled
//! across rows once a row completes so tile workspace and coder scratch
//! allocations are reused rather than rebuilt per row. A superblock starts
//! once its left and top-right neighbours are committed: the row facade first
//! imports the bottom edge of the row above up to the top-right superblock,
//! and prices from its own CDFs (where the left neighbour left them) averaged
//! three to one with the top-right neighbour's. In a frame with the global area
//! of IntraBC, a superblock also waits for all superblocks that the legal block
//! vectors can read (§ 6.19.7.12), and the row facade imports their
//! reconstruction. Committing codes the decision
//! into the row facade with adapting rates and keeps its transform decisions.
//! One raster-order drainer replays committed superblocks onto the tile writer
//! without spawning per-superblock write tasks or blocking search workers on
//! the writer lock, keeping its reconstruction identical to the row facades'.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use splot_parallel::WorkerPool;

use crate::encoder_syntax::{Saved, SuperblockEdge};
use crate::error::{Error, Result};
use crate::intra_frame::coding;
use crate::loop_filter::{CodedTile, DecidedSuperblock, FrameDecisions};
use crate::tile_writer::{KeyFrameTileWriter, ResidualCoder};

/// The facade, coder and import position of one superblock row. The facade
/// holds the reconstruction of all rows before `complete`.
struct Row<C> {
    writer: KeyFrameTileWriter,
    coder: C,
    imported: usize,
    complete: usize,
}

#[cfg(test)]
static ROW_REUSES: AtomicUsize = AtomicUsize::new(0);

/// Number of recycled wavefront row facades observed in tests.
#[cfg(test)]
pub(crate) fn row_reuses() -> usize {
    ROW_REUSES.load(Ordering::Relaxed)
}

/// Codes the tile of `writer` by a wavefront search. `row_writer()` builds a
/// fresh writer of the same tile when no completed row is available to reuse,
/// `coder()` builds a fresh residual coder, and `search` plans and searches
/// the next superblock of a writer.
pub(crate) fn code_tile<C: ResidualCoder + Send>(
    pool: Option<&WorkerPool>,
    writer: KeyFrameTileWriter,
    row_writer: impl Fn() -> Result<KeyFrameTileWriter> + Sync,
    coder: impl Fn() -> C + Sync,
    search: impl Fn(&mut KeyFrameTileWriter, &mut C) -> Result<DecidedSuperblock> + Sync,
) -> Result<CodedTile> {
    let (rows, cols) = writer.superblock_grid();
    let count = rows * cols;
    let initial_cdfs = (cols == 1).then(|| writer.syntax().save_cdfs());
    let row_state: Vec<Mutex<Option<Row<C>>>> = slots(rows);
    let free_rows: Mutex<Vec<Row<C>>> = Mutex::new(Vec::new());
    let edges: Vec<Mutex<Option<SuperblockEdge>>> = slots(count);
    let reach = writer.syntax().copy_reach(rows);
    let copied: Vec<OnceLock<Arc<Saved>>> = (0..count).map(|_| OnceLock::new()).collect();
    #[cfg(test)]
    let checks: Vec<Mutex<Option<SuperblockEdge>>> = slots(count);

    let superblock = |index: usize| -> Result<FrameDecisions> {
        let (r, c) = (index / cols, index % cols);
        let mut row = if c > 0 {
            lock(&row_state[r])?.take().ok_or(Error::Unsupported {
                what: "a wavefront row without its state",
            })?
        } else if let Some(mut recycled) = lock(&free_rows)?.pop() {
            #[cfg(test)]
            ROW_REUSES.fetch_add(1, Ordering::Relaxed);
            recycled
                .writer
                .reset_for_row(r, initial_cdfs.as_ref())
                .map_err(coding("row reset"))?;
            recycled.imported = 0;
            recycled
        } else {
            let mut writer = row_writer()?;
            writer.start_at_row(r);
            Row {
                writer,
                coder: coder(),
                imported: 0,
                complete: 0,
            }
        };
        let root = row
            .writer
            .next_superblock_root()
            .ok_or(Error::Unsupported {
                what: "a wavefront past its tile",
            })?;
        let syntax = row.writer.syntax_mut();
        syntax.begin_superblock(root);
        if r > 0 {
            while row.imported <= (c + 1).min(cols - 1) {
                let edge = lock(&edges[index - cols - c + row.imported])?
                    .take()
                    .ok_or(Error::Unsupported {
                        what: "a superblock edge imported twice",
                    })?;
                syntax.import_edge(&edge).map_err(coding("edge import"))?;
                if row.imported == c + 1 {
                    syntax.take_edge_cdfs(&edge, c > 0);
                }
                row.imported += 1;
            }
        }
        for (above, ahead) in (row.complete..r.saturating_sub(1)).rev().zip(&reach) {
            let last = (c + ahead + 1).min(cols);
            let first = if c > 0 { (c + ahead).min(cols) } else { 0 };
            for samples in &copied[above * cols + first..above * cols + last] {
                let samples = samples.get().ok_or(Error::Unsupported {
                    what: "a copy source before its reconstruction",
                })?;
                syntax
                    .import_samples(samples)
                    .map_err(coding("copy source"))?;
            }
        }
        let decided = search(&mut row.writer, &mut row.coder)?;
        let mut decisions = FrameDecisions::default();
        decisions
            .commit_superblock(&mut row.writer, decided, &mut row.coder)
            .map_err(coding("superblock commit"))?;
        if r + 1 < rows {
            let edge = row.writer.syntax_mut().superblock_edge(root);
            let edge = edge.map_err(coding("superblock edge"))?;
            if !reach.is_empty() {
                let _ = copied[index].set(edge.samples());
            }
            *lock(&edges[index])? = Some(edge);
        }
        #[cfg(test)]
        {
            let edge = row.writer.syntax_mut().superblock_edge(root);
            *lock(&checks[index])? = Some(edge.map_err(coding("superblock edge"))?);
        }
        if c + 1 < cols {
            *lock(&row_state[r])? = Some(row);
        } else {
            row.complete = r + 1;
            lock(&free_rows)?.push(row);
        }
        Ok(decisions)
    };

    let write_decision = |writer: &mut KeyFrameTileWriter,
                          kept: &mut FrameDecisions,
                          index: usize,
                          decisions: FrameDecisions|
     -> Result<()> {
        let _ = index;
        #[cfg(test)]
        let root = writer.next_superblock_root();
        kept.write_committed(writer, decisions)
            .map_err(coding("superblock"))?;
        #[cfg(test)]
        {
            let missing = Error::Unsupported {
                what: "a wavefront superblock without its check",
            };
            let worker = lock(&checks[index])?.take().ok_or(missing)?;
            let edge = writer
                .syntax_mut()
                .superblock_edge(root.ok_or(Error::Unsupported {
                    what: "a write past its tile",
                })?);
            if !edge
                .map_err(coding("superblock edge"))?
                .same_reconstruction(&worker)
            {
                return Err(Error::Unsupported {
                    what: "a wavefront reconstruction that differs from the writer's",
                });
            }
        }
        Ok(())
    };

    if pool.is_none() {
        let mut writer = writer;
        let mut kept = FrameDecisions::default();
        for index in 0..count {
            let decisions = superblock(index)?;
            write_decision(&mut writer, &mut kept, index, decisions)?;
        }
        return CodedTile::finish(writer, kept).map_err(coding("tile finish"));
    }

    let committed: Vec<Mutex<Option<FrameDecisions>>> = slots(count);
    let ready: Vec<AtomicBool> = (0..count).map(|_| AtomicBool::new(false)).collect();
    let next_write = AtomicUsize::new(0);
    let master = Mutex::new((writer, FrameDecisions::default()));

    let drain_ready = || -> Result<()> {
        drain_raster(&ready, &next_write, &master, |(writer, kept), index| {
            let decisions = lock(&committed[index])?.take().ok_or(Error::Unsupported {
                what: "a superblock written twice",
            })?;
            write_decision(writer, kept, index, decisions)
        })
    };

    let preds = predecessors(rows, cols, &reach);
    run_graph(
        pool,
        &preds,
        |index| {
            let decisions = superblock(index)?;
            *lock(&committed[index])? = Some(decisions);
            ready[index].store(true, Ordering::Release);
            Ok(())
        },
        drain_ready,
    )?;

    let (mut writer, mut kept) = master.into_inner().map_err(|_| poisoned())?;
    for index in next_write.load(Ordering::Acquire)..count {
        let decisions = lock(&committed[index])?.take().ok_or(Error::Unsupported {
            what: "a superblock written twice",
        })?;
        write_decision(&mut writer, &mut kept, index, decisions)?;
    }
    CodedTile::finish(writer, kept).map_err(coding("tile finish"))
}

/// Drains consecutive ready indices in strict raster order without blocking
/// callers when another worker already holds `state`.
fn drain_raster<S>(
    ready: &[AtomicBool],
    next_write: &AtomicUsize,
    state: &Mutex<S>,
    mut write_one: impl FnMut(&mut S, usize) -> Result<()>,
) -> Result<()> {
    let count = ready.len();
    loop {
        let next = next_write.load(Ordering::Acquire);
        if next >= count || !ready[next].load(Ordering::Acquire) {
            return Ok(());
        }
        let Ok(mut guard) = state.try_lock() else {
            return Ok(());
        };
        loop {
            let index = next_write.load(Ordering::Acquire);
            if index >= count || !ready[index].load(Ordering::Acquire) {
                break;
            }
            if let Err(error) = write_one(&mut guard, index) {
                next_write.store(count, Ordering::Release);
                return Err(error);
            }
            next_write.store(index + 1, Ordering::Release);
        }
        drop(guard);
    }
}

/// The predecessors of each node of a `rows x cols` superblock wavefront:
/// node `i` searches superblock `i` in raster order after its left and
/// top-right (or, in the last column, top) neighbours, and after the last
/// superblock it can copy from in each row further up: `reach` columns to its
/// right, from two rows up. Every predecessor has a smaller index, so index
/// order runs one superblock row at a time.
fn predecessors(rows: usize, cols: usize, reach: &[usize]) -> Vec<Vec<usize>> {
    let node = |i: usize| {
        let (r, c) = (i / cols, i % cols);
        let mut preds: Vec<usize> = (c > 0).then(|| i - 1).into_iter().collect();
        for (above, ahead) in (0..r).rev().zip(std::iter::once(&1).chain(reach)) {
            let col = (c + ahead).min(cols - 1);
            preds.push(above * cols + col);
            if col == cols - 1 {
                break;
            }
        }
        preds
    };
    (0..rows * cols).map(node).collect()
}

/// Runs `node` on every node of the graph whose predecessors are `preds`,
/// each once all its predecessors have run: on `pool` as they become ready,
/// else in index order, which must have every predecessor first. After
/// spawning any ready successors of a completed node, runs `after_spawn`
/// (used for non-blocking raster draining). Stops at the first error.
fn run_graph(
    pool: Option<&WorkerPool>,
    preds: &[Vec<usize>],
    node: impl Fn(usize) -> Result<()> + Sync,
    after_spawn: impl Fn() -> Result<()> + Sync,
) -> Result<()> {
    let Some(pool) = pool else {
        for (index, preds) in preds.iter().enumerate() {
            if preds.iter().any(|&pred| pred >= index) {
                return Err(Error::Unsupported {
                    what: "a wavefront graph out of index order",
                });
            }
            node(index)?;
            after_spawn()?;
        }
        return Ok(());
    };
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); preds.len()];
    let mut in_degrees = Vec::with_capacity(preds.len());
    for (index, preds) in preds.iter().enumerate() {
        in_degrees.push(preds.len());
        for &pred in preds {
            let slot = succs.get_mut(pred).ok_or(Error::Unsupported {
                what: "a wavefront predecessor out of bounds",
            })?;
            slot.push(index);
        }
    }
    pool.run_dag(
        &in_degrees,
        |index| succs[index].iter().copied(),
        node,
        after_spawn,
        || Error::Unsupported {
            what: "a cyclic wavefront graph",
        },
    )
}

fn slots<T>(count: usize) -> Vec<Mutex<Option<T>>> {
    (0..count).map(|_| Mutex::new(None)).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>> {
    mutex.lock().map_err(|_| poisoned())
}

const fn poisoned() -> Error {
    Error::Unsupported {
        what: "a wavefront task that panicked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_runs_each_node_after_its_predecessors_on_any_pool() {
        let plain = predecessors(3, 4, &[]);
        assert_eq!(plain[5], [4, 2]);
        assert_eq!(plain[7], [6, 3]);
        assert!(plain[0].is_empty());
        assert_eq!(plain[8], [5]);
        let preds = predecessors(3, 4, &[2]);
        assert_eq!(preds[8], [5, 2]);
        assert_eq!(preds[10], [9, 7]);
        for threads in [None, Some(1), Some(3), Some(8)] {
            let pool = threads.map(|n: usize| WorkerPool::new(n.into()).unwrap());
            let done: Vec<AtomicUsize> = (0..preds.len()).map(|_| AtomicUsize::new(0)).collect();
            let order = AtomicUsize::new(1);
            run_graph(
                pool.as_ref(),
                &preds,
                |node| {
                    for &pred in &preds[node] {
                        assert_ne!(done[pred].load(Ordering::Acquire), 0);
                    }
                    done[node].store(order.fetch_add(1, Ordering::AcqRel), Ordering::Release);
                    Ok(())
                },
                || Ok(()),
            )
            .unwrap();
            assert!(done.iter().all(|d| d.load(Ordering::Acquire) != 0));
        }
    }

    #[test]
    fn graph_stops_at_an_error() {
        let preds = [Vec::new(), Vec::new()];
        let pool = WorkerPool::new(1usize.into()).unwrap();
        let ran = AtomicUsize::new(0);
        let result = run_graph(
            Some(&pool),
            &preds,
            |_| {
                ran.fetch_add(1, Ordering::AcqRel);
                Err(poisoned())
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(ran.load(Ordering::Acquire), 1);
    }

    #[test]
    fn drainer_commits_every_node_in_strict_raster_order() {
        let (rows, cols) = (6, 8);
        let count = rows * cols;
        let preds = predecessors(rows, cols, &[]);
        for threads in [None, Some(1), Some(2), Some(8)] {
            let pool = threads.map(|n: usize| WorkerPool::new(n.into()).unwrap());
            let ready: Vec<AtomicBool> = (0..count).map(|_| AtomicBool::new(false)).collect();
            let next_write = AtomicUsize::new(0);
            let drained = Mutex::new(Vec::with_capacity(count));
            let drain = || {
                drain_raster(&ready, &next_write, &drained, |out, idx| {
                    out.push(idx);
                    Ok(())
                })
            };
            run_graph(
                pool.as_ref(),
                &preds,
                |idx| {
                    ready[idx].store(true, Ordering::Release);
                    Ok(())
                },
                drain,
            )
            .unwrap();
            drain().unwrap();
            assert_eq!(next_write.load(Ordering::Acquire), count);
            assert_eq!(
                drained.into_inner().unwrap(),
                (0..count).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn drainer_error_is_terminal_and_does_not_revisit_failed_slot() {
        let ready = [AtomicBool::new(true), AtomicBool::new(true)];
        let next_write = AtomicUsize::new(0);
        let visits = Mutex::new(Vec::new());
        let first = drain_raster(&ready, &next_write, &visits, |seen, idx| {
            seen.push(idx);
            Err(poisoned())
        });
        assert!(first.is_err());
        let second = drain_raster(&ready, &next_write, &visits, |seen, idx| {
            seen.push(idx);
            Ok(())
        });
        assert!(second.is_ok());
        assert_eq!(visits.into_inner().unwrap(), vec![0]);
    }

    #[test]
    fn drainer_propagates_after_spawn_errors() {
        let preds = predecessors(3, 4, &[]);
        let pool = WorkerPool::new(4usize.into()).unwrap();
        let result = run_graph(Some(&pool), &preds, |_| Ok(()), || Err(poisoned()));
        assert!(result.is_err());
    }

    #[test]
    fn graph_rejects_cycles_and_out_of_bounds_predecessors() {
        let cyclic = [vec![1], vec![0]];
        for threads in [None, Some(1), Some(4)] {
            let pool = threads.map(|n: usize| WorkerPool::new(n.into()).unwrap());
            assert!(run_graph(pool.as_ref(), &cyclic, |_| Ok(()), || Ok(())).is_err());
        }
        let oob = [vec![5]];
        let pool = WorkerPool::new(2usize.into()).unwrap();
        assert!(run_graph(Some(&pool), &oob, |_| Ok(()), || Ok(())).is_err());
    }
}
