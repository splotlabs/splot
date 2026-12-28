// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-parallel` — owned worker-pool and row-scheduler concurrency primitives.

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
pub use pool::{Background, Tasks, WorkerPool};
pub use rows::{Claim, FrameWork, RowScheduler, RowWake, WorkerLoop};
pub use scoped::AbortOnUnwind;
pub use stage::{ParallelStage, Stage, StripeStage};
pub use thread_count::ThreadCount;
pub use wake::{run_on_thread, spawn_thread};
pub use watermark::WatermarkCell;
