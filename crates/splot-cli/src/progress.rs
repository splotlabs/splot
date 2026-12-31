// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The status line of a running encode or decode, on standard error.

use std::fmt::Write as _;
use std::io::{self, IsTerminal as _, Write as _};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;

/// Time between status lines on a terminal, where each replaces the one before.
const REDRAW_PERIOD: Duration = Duration::from_millis(500);
/// Time between status lines in a file or a pipe, which keeps them all.
const LOG_PERIOD: Duration = Duration::from_secs(10);

/// When a command shows its status line. The values have no help of their own, which would give `--help` its long layout.
#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum ProgressMode {
    #[default]
    Auto,
    On,
    Off,
}

impl ProgressMode {
    pub(crate) const VALUES: &'static [(&'static str, &'static str)] =
        &[("auto", ""), ("on", ""), ("off", "")];

    pub(crate) fn from_arg(value: Option<&str>) -> Self {
        match value {
            Some("on") => Self::On,
            Some("off") => Self::Off,
            _ => Self::Auto,
        }
    }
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
    /// `frames` per second of the video, when known.
    pub(crate) rate: Option<f64>,
    /// Size of the coded `frames`.
    pub(crate) bytes: u64,
    /// Mean quantizer index of the coded frames, and the luma XPSNR of the
    /// measured ones, NaN without one.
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

    /// The status after `elapsed` seconds, with each number in a fixed width so that the text after it stays in place. A completed pass has no percentage and no remaining time.
    fn line(&self, elapsed: f64, completed: bool) -> String {
        let position = self.position();
        let of_total = self.total.map(|total| position / total as f64);
        let done = [of_total, self.input_done]
            .into_iter()
            .flatten()
            .reduce(f64::max)
            .filter(|_| !completed)
            .map(|done| done.min(1.0));
        let mut line = format!("{}  {:>5}", self.label, clock(elapsed));
        let mut add = |part: std::fmt::Arguments<'_>| {
            let _ = write!(line, "  {part}");
        };
        if let Some(done) = done {
            add(format_args!("{:>5.1}%", done * 100.0));
        }
        match self.total {
            Some(total) => {
                let width = total.to_string().len();
                add(format_args!("frame {:>width$}/{total}", position as u64));
            }
            None => add(format_args!("frame {:>5}", position as u64)),
        }
        if position > 0.0 && elapsed > 0.0 {
            let fps = position / elapsed;
            add(format_args!("{} fps", digits(fps)));
            if let Some(rate) = self.rate {
                add(format_args!("{}x", digits(fps / rate)));
            }
        }
        if let Some(done) = done.filter(|&done| done > 0.0) {
            add(format_args!(
                "eta {:>5}",
                clock(elapsed * (1.0 - done) / done)
            ));
        }
        if self.bytes > 0 {
            if let Some(rate) = self.rate {
                let bits_per_second = self.bytes as f64 * 8.0 * rate / self.frames as f64;
                add(format_args!("{}b/s", scaled(bits_per_second)));
            }
            add(format_args!("{}B", scaled(self.bytes as f64)));
        }
        if let Some((quantizer, xpsnr_y)) = self.quality {
            add(format_args!("q {quantizer:>3.0}"));
            if !xpsnr_y.is_nan() {
                add(format_args!("XPSNR-Y {xpsnr_y:>5.2} dB"));
            }
        }
        line
    }
}

/// `value` with three significant digits, or more from 1000 on, in at least four columns.
fn digits(value: f64) -> String {
    let decimals = usize::from(value < 9.995) + usize::from(value < 99.95);
    format!("{value:>4.decimals$}")
}

/// `value` with the SI prefix that keeps it below 1000.
fn scaled(value: f64) -> String {
    let (unit, prefix) = [(1e9, "G"), (1e6, "M"), (1e3, "k")]
        .into_iter()
        .find(|&(unit, _)| value >= unit)
        .unwrap_or((1.0, ""));
    format!("{} {prefix}", digits(value / unit))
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
    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn paint(&self, terminal: bool) {
        let period = if terminal { REDRAW_PERIOD } else { LOG_PERIOD };
        loop {
            let (mut state, _) = self
                .wake
                .wait_timeout_while(self.lock(), period, |state| state.completed.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            let completed = state.completed;
            let mut text = String::new();
            if terminal && (completed.is_some() || !state.notes.is_empty()) {
                text = erase();
            }
            for note in state.notes.drain(..) {
                text.push_str(&note);
                text.push('\n');
            }
            let elapsed = state.status.started.elapsed().as_secs_f64();
            let line = state.status.line(elapsed, completed == Some(true));
            if terminal && completed.is_none() {
                text.push_str(&redraw(&line));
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

/// Puts `line` over the one before it, which does not flicker as [`erase`] would. The edge of the terminal cuts it.
fn redraw(line: &str) -> String {
    if cfg!(windows) {
        format!("\r{line:<79.79}")
    } else {
        format!("\r\x1b[?7l{line}\x1b[K\x1b[?7h")
    }
}

/// Shows the status line until [`Meter::finish`].
pub(crate) struct Meter {
    shared: Arc<Shared>,
    painter: JoinHandle<()>,
}

impl Meter {
    /// Starts the status line when `mode` asks for it. `stdout_in_use` tells that the command's data and the status line would disturb each other.
    pub(crate) fn start(
        mode: ProgressMode,
        stdout_in_use: bool,
        label: &'static str,
    ) -> Result<Option<Self>> {
        let terminal = io::stderr().is_terminal();
        match mode {
            ProgressMode::On => {}
            ProgressMode::Auto if terminal && !stdout_in_use => {}
            ProgressMode::Auto | ProgressMode::Off => return Ok(None),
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
        Ok(Some(Self { shared, painter }))
    }

    pub(crate) fn shared(&self) -> Arc<Shared> {
        Arc::clone(&self.shared)
    }

    /// Leaves the last status on the screen, as completed or as far as the command came.
    pub(crate) fn finish(self, completed: bool) {
        self.shared.lock().completed = Some(completed);
        self.shared.wake.notify_one();
        let _ = self.painter.join();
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
        let cases: [(f64, bool, Set, &str); 7] = [
            (0.4, false, |_| (), "decode   0.4s  frame     0"),
            (
                2.0,
                false,
                |s| (s.frames, s.input_done) = (240, Some(0.25)),
                "decode   2.0s   25.0%  frame   240   120 fps  eta  6.0s",
            ),
            (
                100.0,
                false,
                |s| (s.frames, s.total, s.input_done) = (50, Some(100), Some(0.1)),
                "decode   1:40   50.0%  frame  50/100  0.50 fps  eta  1:40",
            ),
            (
                4.0,
                false,
                |s| (s.frames, s.total) = (12, Some(10)),
                "decode   4.0s  100.0%  frame 12/10  3.00 fps  eta  0.0s",
            ),
            (
                3723.0,
                true,
                |s| {
                    (s.frames, s.total, s.rate) = (7446, Some(7446), Some(25.0));
                    (s.bytes, s.quality) = (148_920_000, Some((117.6, 41.234)));
                },
                "decode  1:02:03  frame 7446/7446  2.00 fps  0.08x  4.00 Mb/s   149 MB  q 118  XPSNR-Y 41.23 dB",
            ),
            (
                1.0,
                true,
                |s| (s.frames, s.bytes, s.quality) = (1, 999, Some((0.0, f64::INFINITY))),
                "decode   1.0s  frame     1  1.00 fps   999 B  q   0  XPSNR-Y   inf dB",
            ),
            (
                1.0,
                true,
                |s| (s.frames, s.bytes, s.quality) = (1, 999, Some((7.0, f64::NAN))),
                "decode   1.0s  frame     1  1.00 fps   999 B  q   7",
            ),
        ];
        for (elapsed, completed, set, expected) in cases {
            assert_eq!(line(elapsed, completed, set), expected);
        }
        let running: Set = |s| {
            (s.frames, s.total, s.rate) = (1000, Some(5000), Some(30.0));
            (s.bytes, s.quality) = (400_000, Some((99.0, 9.5)));
        };
        let widths =
            [0.5, 4.0, 10.002, 59.94, 100.04, 599.0].map(|t| line(t, false, running).len());
        assert_eq!(widths, [widths[0]; 6]);
    }
}
