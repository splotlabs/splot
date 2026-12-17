// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded stream planning for raw Annex B and IVF inputs, and the forward-only temporal-unit source the decode loop reads them through.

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

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct SourceBytes<'a> { bytes: &'a [u8], base: u64 }
    #[derive(Clone, Debug)]
    pub(crate) struct UnitBytes { bytes: Arc<Vec<u8>>, base: u64 }
    #[derive(Default)]
    pub(crate) struct InputScratch {
        pub(crate) last_record_bytes: usize, pub(crate) records: Vec<Arc<Vec<u8>>>,
        pub(crate) obus: Vec<ObuEnvelope<'static>>, pub(crate) selected: Vec<ObuEnvelope<'static>>,
    }
    #[derive(Debug)]
    pub(crate) struct SourceUnit {
        pub(crate) bytes: UnitBytes, pub(crate) ivf_frame: Option<DecodeIvfFrameContext>, pub(crate) props: crate::DataProps,
    }
}

macro_rules! bs_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } bs_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $(<$($lt:lifetime),+>)? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($lt),+>)? ($($a)*) -> $t { $b } bs_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) $b bs_fns! { $($r)* } };
}

impl<'a> SourceBytes<'a> {
    bs_fns! {
        pub(crate) const fn new(bytes: &'a [u8], base: u64) -> Self => Self { bytes, base };
        pub(crate) const fn bytes(self) -> &'a [u8] => self.bytes;
        pub(crate) const fn base(self) -> u64 => self.base;
        pub(crate) fn get(self, start: u64, end: u64) -> Option<&'a [u8]> => {
            let s = usize::try_from(start.checked_sub(self.base)?).ok()?;
            let e = usize::try_from(end.checked_sub(self.base)?).ok()?;
            self.bytes.get(s..e)
        };
        pub(crate) fn end(self) -> u64 => self.base.saturating_add(self.bytes.len() as u64);
    }
}

impl<'a> From<&'a [u8]> for SourceBytes<'a> {
    fn from(bytes: &'a [u8]) -> Self {
        Self::new(bytes, 0)
    }
}

impl UnitBytes {
    bs_fns! {
        pub(crate) const fn new(bytes: Arc<Vec<u8>>, base: u64) -> Self => Self { bytes, base };
        pub(crate) fn view(&self) -> SourceBytes<'_> => SourceBytes::new(&self.bytes, self.base);
    }
}

impl InputScratch {
    bs_fns! {
        pub(crate) fn trim_idle(&mut self) => {
            let limit = oversize_threshold(self.last_record_bytes);
            for rec in &mut self.records { if rec.capacity() > limit { clear_if_unique(rec); } }
            for list in [&mut self.obus, &mut self.selected] { if list.capacity() > limit / size_of::<ObuEnvelope<'_>>() { *list = Vec::new(); } }
        };
    }
}

pub(crate) trait UnitSource: Send {
    fn next_unit(&mut self, buffers: &mut Vec<Arc<Vec<u8>>>) -> Result<Option<SourceUnit>>;
    fn ivf_header(&self) -> Option<IvfHeader>;
    fn await_input(&mut self) -> bool {
        false
    }
}

pub(crate) struct ReaderUnits<R: Read> {
    units: TemporalUnitReader<Take<R>>,
    limits: DecodeLimits,
    cap: u64,
    last_unit_len: usize,
    fourcc_checked: bool,
    yielded: bool,
}

impl<R: Read> ReaderUnits<R> {
    bs_fns! {
        pub(crate) fn new(reader: R, limits: DecodeLimits) -> Self => {
            let cap = limits.max_input_bytes().max_value().map_or(u64::MAX, |max| max.saturating_add(1));
            Self { units: TemporalUnitReader::with_max_unit_bytes(reader.take(cap), usize::MAX), limits, cap, last_unit_len: 0, fourcc_checked: false, yielded: false }
        };
        fn ensure_input(&self) -> Result<()> => { self.limits.ensure(DecodeLimitName::MaxInputBytes, self.cap - self.units.get_ref().limit())?; Ok(()) };
        fn reader_error(&self, error: ReaderError) -> DecodeError => {
            let ReaderError::Ivf(error) = error else { return self.ensure_input().err().unwrap_or_else(|| DecodeError::reader(error)); };
            if let IvfError::TruncatedFramePayload { frame_index, .. } = error
                && let Err(source) = self.limits.ensure(DecodeLimitName::MaxIvfFrameRecords, frame_index as u64 + 1)
            {
                return source.into();
            }
            self.ensure_input().err().unwrap_or_else(|| ivf_malformed(&error))
        };
        fn ensure_fourcc(&mut self) -> Result<()> => {
            if let Some(header) = self.units.ivf_header() && !core::mem::replace(&mut self.fourcc_checked, true) { check_ivf_codec(header)?; }
            Ok(())
        };
    }
}

impl<R: Read + Send> UnitSource for ReaderUnits<R> {
    bs_fns! {
        fn next_unit(&mut self, buffers: &mut Vec<Arc<Vec<u8>>>) -> Result<Option<SourceUnit>> => {
            loop {
                let idx = free_buffer(buffers, self.last_unit_len);
                let buffer = &mut buffers[idx];
                let storage = Arc::get_mut(buffer).ok_or_else(|| crate::pipeline::unsupported("shared_input_buffer", None, "internal invariant violation: selected input buffer is still shared"))?;
                let Some(unit) = self.units.next_temporal_unit_into(storage).map_err(|e| self.reader_error(e))? else {
                    self.ensure_fourcc()?;
                    self.ensure_input()?;
                    if !self.yielded && self.units.ivf_header().is_none() {
                        return Err(crate::pipeline::unsupported("empty_annex_b_input", None, "decode runtime requires at least one Annex B OBU"));
                    }
                    return Ok(None);
                };
                let meta = (unit.bytes.len(), unit.offset, unit.pts, unit.index);
                if let Some(out) = finish_reader_unit(buffers, idx, meta, &self.limits, &mut self.last_unit_len)? {
                    self.ensure_fourcc()?;
                    self.ensure_input()?;
                    self.yielded = true;
                    return Ok(Some(out));
                }
            }
        };
        fn ivf_header(&self) -> Option<IvfHeader> => self.units.ivf_header();
    }
}

bs_fns! {
    fn finish_reader_unit(buffers: &mut [Arc<Vec<u8>>], idx: usize, (unit_len, unit_offset, pts, index): (usize, ByteOffset, Option<u64>, usize), limits: &DecodeLimits, last_len: &mut usize) -> Result<Option<SourceUnit>> => {
        let (mut props, mut ivf_frame) = (crate::DataProps::default(), None);
        if let Some(pts) = pts {
            limits.ensure(DecodeLimitName::MaxIvfFrameRecords, index as u64 + 1)?;
            if unit_len == 0 { return Ok(None); }
            (props, ivf_frame) = (props.with_pts(pts.cast_signed()), Some(DecodeIvfFrameContext::new(index, unit_offset, unit_len as u32, pts)));
        }
        let out = SourceUnit { bytes: UnitBytes::new(Arc::clone(&buffers[idx]), unit_offset.get()), ivf_frame, props };
        *last_len = unit_len;
        trim_excess_oversized_buffers(buffers, unit_len);
        Ok(Some(out))
    };
    fn ivf_malformed(error: &IvfError) -> DecodeError => DecodeError::MalformedSource { issue: issue_from_ivf_error(error) };
    fn clear_if_unique(slot: &mut Arc<Vec<u8>>) => { if let Some(buf) = Arc::get_mut(slot) { *buf = Vec::new(); } };
    fn oversize_threshold(len: usize) -> usize => len.max(16 * 1024).saturating_mul(4);
    pub(crate) fn recycle<'b>(mut obus: Vec<ObuEnvelope<'_>>) -> Vec<ObuEnvelope<'b>> => { obus.clear(); obus.into_iter().map_while(|_| None).collect() };
    pub(crate) fn plan_byte_stream(bytes: &[u8], options: &DecodeOptions) -> Result<DecodeStreamPlan> => {
        let len = bytes.len() as u64;
        if !is_ivf(bytes) {
            let mut b = PlanBuilder::new(BitstreamFormat::AnnexB, len, options)?;
            if let Some(e) = b.read_obus(bytes, None, &mut Vec::new())? { return Err(payload_error(None, &e)); }
            return b.finish(&[]);
        }
        let mut b = PlanBuilder::new(BitstreamFormat::Ivf, len, options)?;
        let header = parse_ivf_header(bytes).map_err(|e| ivf_malformed(&e))?;
        let mut cursor = IvfFrameCursor::new(bytes, header);
        let (mut warning, mut roles) = (None, Vec::new());
        loop {
            let frame = match cursor.next_frame_record() {
                Ok(IvfFrameRead::Frame(frame)) => frame,
                Ok(IvfFrameRead::Warning(found)) => { warning = Some(found); break; }
                Ok(IvfFrameRead::End) => break,
                Err(err) => {
                    if let IvfError::TruncatedFramePayload { frame_index, .. } = err { options.limits().ensure(DecodeLimitName::MaxIvfFrameRecords, frame_index as u64 + 1)?; }
                    return Err(ivf_malformed(&err));
                }
            };
            options.limits().ensure(DecodeLimitName::MaxIvfFrameRecords, frame.index as u64 + 1)?;
            if let Some(e) = b.read_obus(frame.payload, Some(ivf_frame_context(frame)), &mut roles)? {
                check_ivf_codec(header)?;
                return Err(payload_error(Some(frame.index), &e));
            }
        }
        check_ivf_codec(header)?;
        b.finish(warning.as_slice())
    };
    pub(crate) fn fill_buffer(buffers: &mut Vec<Arc<Vec<u8>>>, bytes: &[u8]) -> Arc<Vec<u8>> => {
        let idx = free_buffer(buffers, bytes.len());
        if let Some(stored) = Arc::get_mut(&mut buffers[idx]) { stored.clear(); stored.extend_from_slice(bytes); }
        let filled = Arc::clone(&buffers[idx]);
        trim_excess_oversized_buffers(buffers, bytes.len());
        filled
    };
    fn free_buffer(buffers: &mut Vec<Arc<Vec<u8>>>, len: usize) -> usize => {
        let limit = oversize_threshold(len);
        let (mut fit, mut small, mut over) = (None, None, None);
        let pick = |slot: &mut Option<(usize, usize)>, idx: usize, cap: usize, larger: bool| {
            if slot.is_none_or(|(_, prev)| if larger { cap > prev } else { cap < prev }) { *slot = Some((idx, cap)); }
        };
        for (idx, buf) in buffers.iter_mut().enumerate() {
            let Some(stored) = Arc::get_mut(buf) else { continue; };
            let cap = stored.capacity();
            if cap > 0 && cap >= len && cap <= limit { pick(&mut fit, idx, cap, false); }
            else if cap == 0 || cap < len { pick(&mut small, idx, cap, true); }
            else { pick(&mut over, idx, cap, false); }
        }
        if let Some((idx, _)) = fit.or(small).or(over) { return idx; }
        buffers.push(Arc::default());
        buffers.len() - 1
    };
    fn trim_excess_oversized_buffers(buffers: &mut [Arc<Vec<u8>>], active_len: usize) => {
        let limit = oversize_threshold(active_len);
        let (mut kept_free, mut has_live) = (None::<(usize, usize)>, false);
        for idx in 0..buffers.len() {
            let cap = buffers[idx].capacity();
            if cap <= limit { continue; }
            let Some(stored) = Arc::get_mut(&mut buffers[idx]) else { has_live = true; continue; };
            if !has_live && kept_free.is_none_or(|(_, prev)| cap > prev) {
                if let Some((prev, _)) = kept_free.replace((idx, cap)) { clear_if_unique(&mut buffers[prev]); }
            } else { *stored = Vec::new(); }
        }
        if has_live && let Some((prev, _)) = kept_free { clear_if_unique(&mut buffers[prev]); }
    };
    pub(crate) fn unit_obus(bytes: SourceBytes<'_>) -> impl Iterator<Item = Result<ObuEnvelope<'_>>> + Clone => {
        let mut cursor = AnnexBObuCursor::new(bytes.bytes(), ByteOffset::new(bytes.base()));
        core::iter::from_fn(move || cursor.next_obu().map_err(|e| DecodeError::MalformedSource { issue: crate::bitstream::stream_plan::issue_from_core_error(crate::DecodeSourceIssueKind::AnnexBParseError, None, &e) }).transpose())
    };
    pub(crate) fn store_obu<'a>(obus: &mut Vec<ObuEnvelope<'a>>, env: ObuEnvelope<'a>) -> Result<()> => {
        obus.try_reserve(1).map_err(|_| crate::DecodeLimitError::HostAllocationTooLarge { name: DecodeLimitName::MaxObus, actual: obus.len() as u64 + 1 })?;
        obus.push(env);
        Ok(())
    };
    /// Keep the visible envelopes and report whether counting requires the original cursor.
    pub(crate) fn runtime_obus<'a>(input: impl Iterator<Item = Result<ObuEnvelope<'a>>>, obus: &mut Vec<ObuEnvelope<'a>>) -> Result<bool> => {
        let mut reserved = false;
        for env in input {
            let env = env?;
            if env.header.obu_type.is_reserved() { reserved = true; } else { store_obu(obus, env)?; }
        }
        Ok(reserved)
    };
}

#[cfg(test)]
#[path = "byte_stream_tests.rs"]
mod tests;
