// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-parallel` — owned concurrency primitives for splot codec runtime code.
//!
//! `splot-parallel` provides two zero-external-pool schedulers backed by one shared multi-worker
//! wakeup engine:
//! - [`WorkerPool`]: owned fork-join (`map`, `map_range`, `try_map`, `try_map_range`, `sum_u64`,
//!   `install`) and wavefront DAG (`run_dag`) pool with nested work-helping and inline fast paths
//!   for callers already on a worker-sized stack.
//! - [`RowScheduler`]: oldest-frame-first superblock-row scheduler with batch wakeup, lock-free
//!   [`Stage`], [`ParallelStage`], and [`StripeStage`] cursors, and [`WatermarkCell`] /
//!   [`CompletionCell`] readiness primitives.
//!
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a separate written license
//! from Bartosz Tomczyk.

pub mod completion;
pub mod error;
pub mod frame_delay;
pub mod pool;
pub mod rows;
mod scoped;
pub mod stage;
pub mod thread_count;
mod wake;
pub mod watermark;

pub use completion::CompletionCell;
pub use error::{FrameDelayParseError, ParallelError, ThreadCountParseError};
pub use frame_delay::FrameDelay;
pub use pool::WorkerPool;
pub use rows::{Claim, FrameWork, RowScheduler, RowWake, WorkerLoop};
pub use stage::{ParallelStage, Stage, StripeStage};
pub use thread_count::ThreadCount;
pub use wake::{run_on_thread, spawn_thread};
pub use watermark::WatermarkCell;
