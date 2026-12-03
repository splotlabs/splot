// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded stream planning for raw Annex B and IVF inputs, and the
//! forward-only temporal-unit source the decode loop reads them through.
//!
//! Feature tracking: `DECODE-BYTE-STREAM-PLANNER`, `DECODE-STREAMING-API`.

use std::io::{Read, Take};
use std::sync::Arc;

use splot_core::annexb::{AnnexBObuCursor, ObuEnvelope};
use splot_core::ivf::{
    IvfError, IvfFrameCursor, IvfFrameRead, IvfHeader, is_ivf, parse_ivf_header,
};
use splot_core::span::ByteOffset;
use splot_core::stream::BitstreamFormat;
use splot_core::stream_reader::{ReaderError, TemporalUnitReader};

use crate::bitstream::stream_plan::{
    DecodeIvfFrameContext, DecodeStreamPlan, PlanBuilder, check_ivf_codec, issue_from_ivf_error,
    ivf_frame_context, payload_error,
};
use crate::error::{DecodeError, Result};
use crate::{DecodeLimitName, DecodeLimits, DecodeOptions};

/// Input bytes addressed by absolute stream offset: the whole input, or one
/// temporal unit that starts at `base`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SourceBytes<'a> {
    bytes: &'a [u8],
    base: u64,
}

impl<'a> SourceBytes<'a> {
    pub(crate) const fn new(bytes: &'a [u8], base: u64) -> Self {
        Self { bytes, base }
    }

    pub(crate) const fn bytes(self) -> &'a [u8] {
        self.bytes
    }

    pub(crate) const fn base(self) -> u64 {
        self.base
    }

    /// The bytes at absolute offsets `start..end`, if this window holds them.
    pub(crate) fn get(self, start: u64, end: u64) -> Option<&'a [u8]> {
        let start = usize::try_from(start.checked_sub(self.base)?).ok()?;
        let end = usize::try_from(end.checked_sub(self.base)?).ok()?;
        self.bytes.get(start..end)
    }

    pub(crate) fn end(self) -> u64 {
        self.base.saturating_add(self.bytes.len() as u64)
    }
}

impl<'a> From<&'a [u8]> for SourceBytes<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::new(bytes, 0)
    }
}

/// One temporal unit's bytes, owned and shared with the tasks that parse it.
#[derive(Clone, Debug)]
pub(crate) struct UnitBytes {
    bytes: Arc<Vec<u8>>,
    base: u64,
}

impl UnitBytes {
    pub(crate) const fn new(bytes: Arc<Vec<u8>>, base: u64) -> Self {
        Self { bytes, base }
    }

    pub(crate) fn view(&self) -> SourceBytes<'_> {
        SourceBytes::new(&self.bytes, self.base)
    }
}

pub(crate) fn plan_byte_stream(bytes: &[u8], options: &DecodeOptions) -> Result<DecodeStreamPlan> {
    let input_len = bytes.len() as u64;
    if is_ivf(bytes) {
        let mut builder = PlanBuilder::new(BitstreamFormat::Ivf, input_len, options)?;
        let malformed = |error: IvfError| DecodeError::MalformedSource {
            issue: issue_from_ivf_error(&error),
        };
        let header = parse_ivf_header(bytes).map_err(malformed)?;
        let mut cursor = IvfFrameCursor::new(bytes, header);
        let mut warning = None;
        let mut roles = Vec::new();
        loop {
            let frame = match cursor.next_frame_record() {
                Ok(IvfFrameRead::Frame(frame)) => frame,
                Ok(IvfFrameRead::Warning(found)) => {
                    warning = Some(found);
                    break;
                }
                Ok(IvfFrameRead::End) => break,
                Err(error) => {
                    if let IvfError::TruncatedFramePayload { frame_index, .. } = error {
                        options
                            .limits()
                            .ensure(DecodeLimitName::MaxIvfFrameRecords, frame_index as u64 + 1)?;
                    }
                    return Err(malformed(error));
                }
            };
            options
                .limits()
                .ensure(DecodeLimitName::MaxIvfFrameRecords, frame.index as u64 + 1)?;
            if let Some(error) =
                builder.read_obus(frame.payload, Some(ivf_frame_context(frame)), &mut roles)?
            {
                check_ivf_codec(header)?;
                return Err(payload_error(Some(frame.index), &error));
            }
        }
        check_ivf_codec(header)?;
        builder.finish(warning.as_slice())
    } else {
        let mut builder = PlanBuilder::new(BitstreamFormat::AnnexB, input_len, options)?;
        if let Some(error) = builder.read_obus(bytes, None, &mut Vec::new())? {
            return Err(payload_error(None, &error));
        }
        builder.finish(&[])
    }
}

/// One byte past the input limit: reading it proves the input is too long.
fn input_cap(limits: DecodeLimits) -> u64 {
    limits
        .max_input_bytes()
        .max_value()
        .map_or(u64::MAX, |max| max.saturating_add(1))
}

/// Empties `obus` and keeps its storage for envelopes of another lifetime.
pub(crate) fn recycle<'b>(mut obus: Vec<ObuEnvelope<'_>>) -> Vec<ObuEnvelope<'b>> {
    obus.clear();
    obus.into_iter().map_while(|_| None).collect()
}

/// Buffers a decode keeps for the next decode on its context to read input with.
#[derive(Default)]
pub(crate) struct InputScratch {
    pub(crate) records: Vec<Arc<Vec<u8>>>,
    pub(crate) obus: Vec<ObuEnvelope<'static>>,
}

impl InputScratch {
    /// Trims excess oversized input buffers once all in-flight units have drained.
    pub(crate) fn trim_idle(&mut self) {
        trim_excess_oversized_buffers(&mut self.records, 0);
    }
}

const MIN_OVERSIZED_BASE_BYTES: usize = 16 * 1024;
const OVERSIZED_CAPACITY_FACTOR: usize = 4;

fn oversize_threshold(len: usize) -> usize {
    len.max(MIN_OVERSIZED_BASE_BYTES)
        .saturating_mul(OVERSIZED_CAPACITY_FACTOR)
}

/// Copies `bytes` into a buffer of `buffers` that no task still reads.
pub(crate) fn fill_buffer(buffers: &mut Vec<Arc<Vec<u8>>>, bytes: &[u8]) -> Arc<Vec<u8>> {
    let index = free_buffer(buffers, bytes.len());
    if let Some(stored) = Arc::get_mut(&mut buffers[index]) {
        stored.clear();
        stored.extend_from_slice(bytes);
    }
    let filled = Arc::clone(&buffers[index]);
    trim_excess_oversized_buffers(buffers, bytes.len());
    filled
}

/// Picks the tightest warm free buffer that fits `len` without tying up an
/// oversized keyframe buffer when a smaller free buffer is available.
fn free_buffer(buffers: &mut Vec<Arc<Vec<u8>>>, len: usize) -> usize {
    let limit = oversize_threshold(len);
    let mut best_fit: Option<(usize, usize)> = None;
    let mut largest_smaller: Option<(usize, usize)> = None;
    let mut smallest_oversized: Option<(usize, usize)> = None;
    for (index, buffer) in buffers.iter_mut().enumerate() {
        let Some(stored) = Arc::get_mut(buffer) else {
            continue;
        };
        let capacity = stored.capacity();
        if capacity > 0 && capacity >= len && capacity <= limit {
            if best_fit.is_none_or(|(_, best)| capacity < best) {
                best_fit = Some((index, capacity));
            }
        } else if capacity == 0 || capacity < len {
            if largest_smaller.is_none_or(|(_, largest)| capacity > largest) {
                largest_smaller = Some((index, capacity));
            }
        } else if smallest_oversized.is_none_or(|(_, smallest)| capacity < smallest) {
            smallest_oversized = Some((index, capacity));
        }
    }
    if let Some((index, _)) = best_fit.or(largest_smaller).or(smallest_oversized) {
        return index;
    }
    buffers.push(Arc::default());
    buffers.len() - 1
}

/// Drops excess free oversized buffers so occasional keyframes do not leave
/// multiple spare slots inflated; at most one oversized buffer (counting any
/// live oversized buffer) is kept warm for reuse.
fn trim_excess_oversized_buffers(buffers: &mut [Arc<Vec<u8>>], active_len: usize) {
    let limit = oversize_threshold(active_len);
    let mut kept_free: Option<(usize, usize)> = None;
    let mut has_live_oversized = false;
    for index in 0..buffers.len() {
        let capacity = buffers[index].capacity();
        if capacity <= limit {
            continue;
        }
        let Some(stored) = Arc::get_mut(&mut buffers[index]) else {
            has_live_oversized = true;
            continue;
        };
        if !has_live_oversized && kept_free.is_none_or(|(_, prev_cap)| capacity > prev_cap) {
            if let Some((prev, _)) = kept_free.replace((index, capacity))
                && let Some(prev_stored) = Arc::get_mut(&mut buffers[prev])
            {
                *prev_stored = Vec::new();
            }
        } else {
            *stored = Vec::new();
        }
    }
    if has_live_oversized
        && let Some((prev, _)) = kept_free
        && let Some(prev_stored) = Arc::get_mut(&mut buffers[prev])
    {
        *prev_stored = Vec::new();
    }
}

/// One non-empty temporal unit: an IVF frame record, or the Annex B OBUs from
/// one temporal delimiter up to the next.
#[derive(Debug)]
pub(crate) struct SourceUnit {
    pub(crate) bytes: UnitBytes,
    pub(crate) ivf_frame: Option<DecodeIvfFrameContext>,
    pub(crate) props: crate::DataProps,
}

/// Where the decode loop reads its temporal units from.
pub(crate) trait UnitSource: Send {
    /// The next non-empty temporal unit, backed by a buffer from `buffers`;
    /// `None` at end of input.
    fn next_unit(&mut self, buffers: &mut Vec<Arc<Vec<u8>>>) -> Result<Option<SourceUnit>>;

    /// The IVF file header, once the first unit is read.
    fn ivf_header(&self) -> Option<IvfHeader>;

    /// Waits while no unit is ready. Returns `true` when the caller wants the
    /// pictures of the frames still decoding before the next unit comes, and
    /// `false` once [`Self::next_unit`] can answer.
    fn await_input(&mut self) -> bool {
        false
    }
}

/// Reads IVF or Annex B input forward only, one temporal unit at a time.
pub(crate) struct ReaderUnits<R: Read> {
    units: TemporalUnitReader<Take<R>>,
    limits: DecodeLimits,
    cap: u64,
    last_unit_len: usize,
    fourcc_checked: bool,
    yielded: bool,
}

impl<R: Read> ReaderUnits<R> {
    pub(crate) fn new(reader: R, limits: DecodeLimits) -> Self {
        let cap = input_cap(limits);
        Self {
            units: TemporalUnitReader::with_max_unit_bytes(reader.take(cap), usize::MAX),
            limits,
            cap,
            last_unit_len: 0,
            fourcc_checked: false,
            yielded: false,
        }
    }

    fn ensure_input(&self) -> Result<()> {
        let read = self.cap - self.units.get_ref().limit();
        self.limits
            .ensure(DecodeLimitName::MaxInputBytes, read)
            .map(drop)
            .map_err(DecodeError::from)
    }

    fn reader_error(&self, error: ReaderError) -> DecodeError {
        let ReaderError::Ivf(error) = error else {
            return self
                .ensure_input()
                .err()
                .unwrap_or_else(|| DecodeError::reader(error));
        };
        if let IvfError::TruncatedFramePayload { frame_index, .. } = error
            && let Err(source) = self
                .limits
                .ensure(DecodeLimitName::MaxIvfFrameRecords, frame_index as u64 + 1)
        {
            return source.into();
        }
        self.ensure_input()
            .err()
            .unwrap_or_else(|| DecodeError::MalformedSource {
                issue: issue_from_ivf_error(&error),
            })
    }

    fn ensure_fourcc(&mut self) -> Result<()> {
        if let Some(header) = self.units.ivf_header()
            && !core::mem::replace(&mut self.fourcc_checked, true)
        {
            check_ivf_codec(header)?;
        }
        Ok(())
    }
}

impl<R: Read + Send> UnitSource for ReaderUnits<R> {
    fn next_unit(&mut self, buffers: &mut Vec<Arc<Vec<u8>>>) -> Result<Option<SourceUnit>> {
        loop {
            let index = free_buffer(buffers, self.last_unit_len);
            let buffer = &mut buffers[index];
            let storage = Arc::get_mut(buffer).ok_or_else(|| {
                crate::pipeline::unsupported(
                    "shared_input_buffer",
                    None,
                    "internal invariant violation: selected input buffer is still shared",
                )
            })?;
            let unit = match self.units.next_temporal_unit_into(storage) {
                Ok(unit) => unit,
                Err(error) => return Err(self.reader_error(error)),
            };
            let Some(unit) = unit else {
                self.ensure_fourcc()?;
                self.ensure_input()?;
                if !self.yielded && self.units.ivf_header().is_none() {
                    return Err(crate::pipeline::unsupported(
                        "empty_annex_b_input",
                        None,
                        "decode runtime requires at least one Annex B OBU",
                    ));
                }
                return Ok(None);
            };
            let mut props = crate::DataProps::default();
            let mut ivf_frame = None;
            let unit_len = unit.bytes.len();
            if let Some(pts) = unit.pts {
                self.limits
                    .ensure(DecodeLimitName::MaxIvfFrameRecords, unit.index as u64 + 1)?;
                if unit.bytes.is_empty() {
                    continue;
                }
                props = props.with_pts(pts.cast_signed());
                ivf_frame = Some(DecodeIvfFrameContext::new(
                    unit.index,
                    unit.offset,
                    unit_len as u32,
                    pts,
                ));
            }
            let offset = unit.offset.get();
            let unit = SourceUnit {
                bytes: UnitBytes::new(Arc::clone(buffer), offset),
                ivf_frame,
                props,
            };
            self.last_unit_len = unit_len;
            trim_excess_oversized_buffers(buffers, unit_len);
            self.ensure_fourcc()?;
            self.ensure_input()?;
            self.yielded = true;
            return Ok(Some(unit));
        }
    }

    fn ivf_header(&self) -> Option<IvfHeader> {
        self.units.ivf_header()
    }
}

/// Parses the OBUs the decode pass acts on; reserved OBUs are dropped.
pub(crate) fn runtime_obus<'a>(
    bytes: SourceBytes<'a>,
    obus: &mut Vec<ObuEnvelope<'a>>,
) -> Result<()> {
    let mut cursor = AnnexBObuCursor::new(bytes.bytes(), ByteOffset::new(bytes.base()));
    while let Some(envelope) = cursor
        .next_obu()
        .map_err(|error| DecodeError::MalformedSource {
            issue: crate::bitstream::stream_plan::issue_from_core_error(
                crate::DecodeSourceIssueKind::AnnexBParseError,
                None,
                &error,
            ),
        })?
    {
        if !envelope.header.obu_type.is_reserved() {
            obus.push(envelope);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "byte_stream_tests.rs"]
mod tests;
