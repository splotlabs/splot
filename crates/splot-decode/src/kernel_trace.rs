// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Opt-in GDF row-pair histogram for a single local decode process.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Write};

use parking_lot::Mutex;
use splot_core::simd::SelectedBackend;

const MAX_ROWS: usize = 4096;

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum RowKernel {
    Fearless,
    #[cfg(target_arch = "x86_64")]
    InLane,
}

type Selection = (RowKernel, &'static str);
thread_local! {
    static SELECTED: Cell<Option<Selection>> = const { Cell::new(None) };
}

pub(crate) fn select_gdf_path(kernel: RowKernel, path: &'static str) {
    SELECTED.set(Some((kernel, path)));
}

#[cfg(test)]
pub(crate) fn take_gdf_path() -> Option<&'static str> {
    SELECTED.take().map(|(_, path)| path)
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct Row {
    pub bit_depth: u8,
    pub width: usize,
    pub source_stride: usize,
    pub output_stride: usize,
    pub plane_stride: usize,
    pub uniform: bool,
    pub ref_dst_idx: usize,
    pub qp_idx: usize,
    pub pix_scale: i32,
}

#[derive(Default)]
struct Histogram {
    rows: BTreeMap<(Row, Selection, &'static str), u64>,
    dropped_calls: u64,
}

impl Histogram {
    fn record(&mut self, row: Row, selection: Option<Selection>, backend: &'static str) {
        if let Some(selected) = selection {
            let key = (row, selected, backend);
            if let Some(count) = self.rows.get_mut(&key) {
                *count += 1;
                return;
            }
            if self.rows.len() < MAX_ROWS {
                self.rows.insert(key, 1);
                return;
            }
        }
        self.dropped_calls += 1;
    }

    fn write(&self, mut out: impl Write) -> io::Result<()> {
        write!(
            out,
            r#"{{"version":1,"dropped_calls":{},"rows":["#,
            self.dropped_calls
        )?;
        for (i, ((r, (kernel, path), backend), calls)) in self.rows.iter().enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            let implementation = match kernel {
                RowKernel::Fearless => format!("gdf.fearless.{backend}"),
                #[cfg(target_arch = "x86_64")]
                RowKernel::InLane => "gdf.inlane.avx2".to_owned(),
            };
            let classes = if r.uniform { "uniform" } else { "mixed" };
            write!(
                out,
                concat!(
                    r#"{{"operation":"gdf-sym-rows","bit_depth":{},"width":{},"height":2,"#,
                    r#""source_stride":{},"output_stride":{},"plane_stride":{},"classes":"{}","#,
                    r#""implementation":"{}","path":"{}","fallback":{},"#,
                    r#""ref_dst_idx":{},"qp_idx":{},"pix_scale":{},"calls":{}}}"#,
                ),
                r.bit_depth,
                r.width,
                r.source_stride,
                r.output_stride,
                r.plane_stride,
                classes,
                implementation,
                path,
                r.width < 16,
                r.ref_dst_idx,
                r.qp_idx,
                r.pix_scale,
                calls
            )?;
        }
        out.write_all(b"]}\n")?;
        out.flush()
    }
}

static ACTIVE: Mutex<Option<Histogram>> = Mutex::new(None);

pub(crate) fn record_gdf_row(backend: SelectedBackend, row: Row) {
    let selected = SELECTED.take();
    if let Some(histogram) = ACTIVE.lock().as_mut() {
        histogram.record(row, selected, backend.as_str());
    }
}

/// A process-wide capture. Its rows include work on every decoder worker until drop.
pub struct GdfTrace {
    active: bool,
}

impl GdfTrace {
    /// Starts an empty capture, or fails if a capture already owns the process.
    ///
    /// # Errors
    /// Returns `AlreadyExists` if another capture is active.
    pub fn start() -> io::Result<Self> {
        let mut active = ACTIVE.lock();
        if active.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a GDF trace is active",
            ));
        }
        *active = Some(Histogram::default());
        Ok(Self { active: true })
    }

    /// Writes the bounded, versioned JSON histogram after decode workers finish.
    ///
    /// # Errors
    /// Returns an error if the output cannot be written.
    pub fn finish(mut self, out: impl Write) -> io::Result<()> {
        self.active = false;
        let histogram = ACTIVE
            .lock()
            .take()
            .ok_or_else(|| io::Error::other("GDF trace is inactive"))?;
        histogram.write(out)
    }
}

impl Drop for GdfTrace {
    fn drop(&mut self) {
        if self.active {
            *ACTIVE.lock() = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_histogram_keeps_counting_known_rows() {
        let mut h = Histogram::default();
        let row = |stride| Row {
            bit_depth: 8,
            width: 16,
            source_stride: 288,
            output_stride: 16,
            plane_stride: stride,
            uniform: true,
            ref_dst_idx: 0,
            qp_idx: 0,
            pix_scale: 1,
        };
        let selection = Some((RowKernel::Fearless, "flat"));
        for stride in 0..=MAX_ROWS {
            h.record(row(stride), selection, "neon");
        }
        h.record(row(0), selection, "neon");
        h.record(row(0), None, "neon");
        assert_eq!(h.rows.len(), MAX_ROWS);
        assert_eq!(h.rows.first_key_value().unwrap().1, &2);
        assert_eq!(h.dropped_calls, 2);
    }
}
