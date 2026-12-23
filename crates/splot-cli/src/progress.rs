// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The status line of a running encode or decode, on standard error.

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Write as _};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::ValueEnum;

/// Time between status lines on a terminal, where each replaces the one before.
const REDRAW_PERIOD: Duration = Duration::from_millis(200);
/// Time between status lines in a file or a pipe, which keeps them all.
const LOG_PERIOD: Duration = Duration::from_secs(10);

/// When a command shows its status line. The values have no help of their own, which would give `--help` its long layout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(crate) enum ProgressMode {
    #[default]
    Auto,
    On,
    Off,
}

/// The numbers of one pass over the input.
pub(crate) struct Status {
    label: &'static str,
    started: Instant,
    /// Frames that left the codec.
    pub(crate) frames: u64,
    /// The encoder's own count, which also moves within a frame, and its coded frames per input frame.
    pub(crate) coded: Option<(splot_encode::Progress, f64)>,
    /// Frames that the pass will handle, when known.
    pub(crate) total: Option<u64>,
    /// The part of the input that is done, when known.
    pub(crate) input_done: Option<f64>,
    /// Frames per second of the video, when known.
    pub(crate) rate: Option<f64>,
    /// Size of the coded `frames`.
    pub(crate) bytes: u64,
    /// Mean quantizer index and luma PSNR of the coded frames.
    pub(crate) quality: Option<(f64, f64)>,
}

impl Status {
    pub(crate) fn new(label: &'static str) -> Self {
        Self {
            label,
            started: Instant::now(),
            frames: 0,
            coded: None,
            total: None,
            input_done: None,
            rate: None,
            bytes: 0,
            quality: None,
        }
    }

    fn position(&self) -> f64 {
        self.coded
            .as_ref()
            .map_or(self.frames as f64, |(coded, per_frame)| {
                coded.frames() / per_frame
            })
    }

    /// The status after `elapsed` seconds. A completed pass has no percentage and no remaining time.
    fn line(&self, elapsed: f64, completed: bool) -> String {
        let position = self.position();
        let of_total = self.total.map(|total| position / total as f64);
        let done = [of_total, self.input_done]
            .into_iter()
            .flatten()
            .reduce(f64::max)
            .filter(|_| !completed)
            .map(|done| done.min(1.0));
        let mut line = format!("{}  {}", self.label, clock(elapsed));
        let mut add = |part: std::fmt::Arguments<'_>| {
            let _ = write!(line, "  {part}");
        };
        if let Some(done) = done {
            add(format_args!("{:.1}%", done * 100.0));
        }
        match self.total {
            Some(total) => add(format_args!("frame {}/{total}", position as u64)),
            None => add(format_args!("frame {}", position as u64)),
        }
        if position > 0.0 && elapsed > 0.0 {
            let fps = position / elapsed;
            add(format_args!("{} fps", digits(fps)));
            if let Some(rate) = self.rate {
                add(format_args!("{}x", digits(fps / rate)));
            }
        }
        if let Some(done) = done.filter(|&done| done > 0.0) {
            add(format_args!("eta {}", clock(elapsed * (1.0 - done) / done)));
        }
        if self.bytes > 0 {
            if let Some(rate) = self.rate.filter(|_| self.frames > 0) {
                let bits_per_second = self.bytes as f64 * 8.0 * rate / self.frames as f64;
                add(format_args!("{}b/s", scaled(bits_per_second)));
            }
            add(format_args!("{}B", scaled(self.bytes as f64)));
        }
        if let Some((quantizer, psnr_y)) = self.quality {
            add(format_args!("q {quantizer:.0}  PSNR-Y {psnr_y:.2} dB"));
        }
        line
    }
}

/// `value` with about three significant digits.
fn digits(value: f64) -> String {
    let decimals = if value < 10.0 {
        2
    } else {
        usize::from(value < 100.0)
    };
    format!("{value:.decimals$}")
}

/// `value` with the SI prefix that keeps it below 1000.
fn scaled(mut value: f64) -> String {
    let mut prefixes = ["", "k", "M", "G"].into_iter().peekable();
    while value >= 1000.0 && prefixes.len() > 1 {
        value /= 1000.0;
        prefixes.next();
    }
    let prefix = prefixes.next().unwrap_or_default();
    format!("{} {prefix}", digits(value))
}

/// `seconds` as `12.3s`, `4:05` or `1:02:03`.
fn clock(seconds: f64) -> String {
    let whole = seconds as u64;
    match (whole / 3600, whole / 60 % 60, whole % 60) {
        (0, 0, _) => format!("{seconds:.1}s"),
        (0, minutes, seconds) => format!("{minutes}:{seconds:02}"),
        (hours, minutes, seconds) => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

pub(crate) struct State {
    pub(crate) status: Status,
    /// Lines to print once, above the status line.
    pub(crate) notes: Vec<String>,
    completed: Option<bool>,
}

impl State {
    /// Starts the next pass and keeps the last line of the pass before it.
    pub(crate) fn begin(&mut self, status: Status) {
        let last = std::mem::replace(&mut self.status, status);
        if last.position() > 0.0 {
            let elapsed = last.started.elapsed().as_secs_f64();
            self.notes.push(last.line(elapsed, true));
        }
    }
}

/// The state that the codec's threads update and the painter thread reads.
pub(crate) struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.lock());
    }

    fn paint(&self, terminal: bool) {
        let period = if terminal { REDRAW_PERIOD } else { LOG_PERIOD };
        loop {
            let (mut state, _) = self
                .wake
                .wait_timeout_while(self.lock(), period, |state| state.completed.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            let mut text = if terminal { erase() } else { String::new() };
            for note in state.notes.drain(..) {
                text.push_str(&note);
                text.push('\n');
            }
            let completed = state.completed;
            let elapsed = state.status.started.elapsed().as_secs_f64();
            let line = state.status.line(elapsed, completed == Some(true));
            if terminal && completed.is_none() {
                text.push_str(&unwrapped(&line));
            } else if completed.is_none() || state.status.position() > 0.0 {
                text.push_str(&line);
                text.push('\n');
            }
            drop(state);
            let _ = io::stderr().write_all(text.as_bytes());
            if completed.is_some() {
                return;
            }
        }
    }
}

/// Empties the current terminal row. A Windows console can print escape sequences as text.
fn erase() -> String {
    if cfg!(windows) {
        format!("\r{:79}\r", "")
    } else {
        "\r\x1b[K".to_owned()
    }
}

/// `line` cut at the edge of the terminal, so that [`erase`] removes all of it.
fn unwrapped(line: &str) -> String {
    if cfg!(windows) {
        format!("{line:.79}")
    } else {
        format!("\x1b[?7l{line}\x1b[?7h")
    }
}

/// Shows the status line until it is dropped.
pub(crate) struct Meter {
    shared: Arc<Shared>,
    painter: Option<JoinHandle<()>>,
}

impl Meter {
    /// Starts the status line when `mode` asks for it. `stdout_in_use` tells that the command's data and the status line would disturb each other.
    pub(crate) fn start(
        mode: ProgressMode,
        stdout_in_use: bool,
        label: &'static str,
    ) -> Result<Option<Self>> {
        let terminal = io::stderr().is_terminal();
        let show = match mode {
            ProgressMode::Auto => terminal && !stdout_in_use,
            ProgressMode::On => true,
            ProgressMode::Off => false,
        };
        if !show {
            return Ok(None);
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: Status::new(label),
                notes: Vec::new(),
                completed: None,
            }),
            wake: Condvar::new(),
        });
        let painted = Arc::clone(&shared);
        let painter =
            splot_parallel::spawn_thread("splot-progress", move || painted.paint(terminal))?;
        Ok(Some(Self {
            shared,
            painter: Some(painter),
        }))
    }

    pub(crate) fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Leaves the last status on the screen, as completed or as far as the command came.
    pub(crate) fn finish(self, completed: bool) {
        self.shared
            .update(|state| state.completed = Some(completed));
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        self.shared.update(|state| {
            state.completed.get_or_insert(false);
        });
        self.shared.wake.notify_one();
        if let Some(painter) = self.painter.take() {
            let _ = painter.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_shows_what_is_known() {
        type Set = fn(&mut Status);
        let line = |elapsed, completed, set: Set| {
            let mut status = Status::new("decode");
            set(&mut status);
            status.line(elapsed, completed)
        };
        let cases: [(f64, bool, Set, &str); 6] = [
            (0.4, false, |_| (), "decode  0.4s  frame 0"),
            (
                2.0,
                false,
                |s| (s.frames, s.input_done) = (240, Some(0.25)),
                "decode  2.0s  25.0%  frame 240  120 fps  eta 6.0s",
            ),
            (
                100.0,
                false,
                |s| (s.frames, s.total, s.input_done) = (50, Some(100), Some(0.1)),
                "decode  1:40  50.0%  frame 50/100  0.50 fps  eta 1:40",
            ),
            (
                4.0,
                false,
                |s| (s.frames, s.total) = (12, Some(10)),
                "decode  4.0s  100.0%  frame 12/10  3.00 fps  eta 0.0s",
            ),
            (
                3723.0,
                true,
                |s| {
                    (s.frames, s.total, s.rate) = (7446, Some(7446), Some(25.0));
                    (s.bytes, s.quality) = (148_920_000, Some((117.6, 41.234)));
                },
                "decode  1:02:03  frame 7446/7446  2.00 fps  0.08x  4.00 Mb/s  149 MB  q 118  PSNR-Y 41.23 dB",
            ),
            (
                1.0,
                true,
                |s| (s.frames, s.bytes, s.quality) = (1, 999, Some((0.0, f64::INFINITY))),
                "decode  1.0s  frame 1  1.00 fps  999 B  q 0  PSNR-Y inf dB",
            ),
        ];
        for (elapsed, completed, set, expected) in cases {
            assert_eq!(line(elapsed, completed, set), expected);
        }
    }
}
