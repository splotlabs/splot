// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::{VecDeque, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::io::{BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::gop::{GopFrame, GopPlanner, GopStep};
use crate::rate_control::FrameType;
use crate::trace::{
    DecisionEvent, DecisionTrace, DecisionTraceRequest, DecisionTraceStatus, FrameOutcome,
};
use crate::{Config, Encoder, Error, FrameStats, Result, SourceFrame};

pub(crate) mod evidence;

const BAD: Error = Error::Unsupported {
    what: "incomplete two-pass observation",
};
const LIMIT: usize = 32768;
const KEY_REQUEST: u16 = 1;
const CUT: u16 = 2;
const FLASH: u16 = 4;
const SCREEN: u16 = 8;
const HIDDEN: u16 = 16;
const REFRESH: u16 = 32;
const INTRA: u16 = 64;
const SCENE: u16 = 128;
const TIP: u16 = 256;
const CLOSED: u16 = 512;
const ROLE: u16 = HIDDEN | REFRESH | INTRA;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Kind {
    #[default]
    Missing,
    Planned,
    Display,
    Key,
    Inter,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Picture {
    pts: u64,
    pub(crate) bits: u64,
    display_bits: u64,
    refs: u64,
    primary: u64,
    group: u64,
    order: u64,
    q: u16,
    flags: u16,
    tlayer: u8,
    layer: u8,
    kind: Kind,
}

const _: () = assert!(size_of::<Picture>() <= 64);

#[derive(Default)]
struct Decision {
    grant: u64,
    predicted: u64,
    raw: u16,
    clamped: u16,
    attempts: u32,
    rejected_bits: u64,
    complexity: u64,
    minimum: u64,
    offset: i16,
    packet: Option<u64>,
    room: Option<u64>,
    window: usize,
}

pub(crate) struct Observations {
    pub(crate) report: Option<u8>,
    generation: u64,
    source: Config,
    probe: Config,
    dpb: [u64; 16],
    rows: Vec<Picture>,
    decisions: Vec<Decision>,
    growths: usize,
    rejected: Vec<[u64; 5]>,
    payload: u128,
}

fn flag(enabled: bool, bit: u16) -> u16 {
    if enabled { bit } else { 0 }
}

impl Observations {
    pub(crate) fn for_source(config: &Config, probe: &Config) -> Box<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let count = config.frame_count_hint.unwrap_or(0).min(LIMIT as u64) as usize;
        Box::new(Self {
            report: std::env::var_os("SPLOT_RND_EVIDENCE").map(|_| 1),
            generation: NEXT.fetch_add(1, Ordering::Relaxed),
            source: config.clone(),
            probe: probe.clone(),
            dpb: [u64::MAX; 16],
            rows: Vec::with_capacity(count),
            decisions: Vec::with_capacity(count),
            growths: usize::from(count > 0),
            rejected: Vec::new(),
            payload: 0,
        })
    }

    pub(crate) fn final_pass(&self, source: &Config) -> Result<Box<Self>> {
        if self.source != *source || self.probe != Encoder::analysis_config(source)? {
            return Err(BAD);
        }
        let mut next = Self::for_source(source, &self.probe);
        next.generation = self.generation;
        next.report = self.report.map(|_| 2);
        Ok(next)
    }

    pub(crate) fn begin(
        &mut self,
        planner: &GopPlanner,
        pending: &VecDeque<Arc<SourceFrame>>,
        len: usize,
        screen: bool,
        window: usize,
    ) -> Result<()> {
        let start = planner.next_display();
        if start != self.rows.len() as u64 || len > pending.len() || len > LIMIT - self.rows.len() {
            return Err(BAD);
        }
        let before = self.rows.capacity();
        self.rows.try_reserve(len).map_err(|_| BAD)?;
        self.growths += usize::from(before != self.rows.capacity());
        let next_cut = planner.cut_from(start);
        for (index, src) in (start..).zip(pending.iter().take(len)) {
            self.rows.push(Picture {
                pts: src.pts(),
                group: start,
                primary: u64::MAX,
                flags: flag(src.wants_key_frame(), KEY_REQUEST)
                    | flag(screen, SCREEN)
                    | flag(next_cut == Some(index), CUT)
                    | flag(planner.is_in_flash(index), FLASH),
                ..Picture::default()
            });
            self.decisions.push(Decision {
                window,
                ..Decision::default()
            });
        }
        Ok(())
    }

    pub(crate) fn plan(&mut self, steps: &[GopStep]) -> Result<()> {
        for step in steps {
            let at = usize::try_from(step.display_index()).map_err(|_| BAD)?;
            let row = self.rows.get_mut(at).ok_or(BAD)?;
            match *step {
                GopStep::Code(frame) => {
                    if row.kind != Kind::Missing || frame.mlayer.get() != 0 {
                        return Err(BAD);
                    }
                    row.kind = Kind::Planned;
                    row.layer = frame.layer;
                    row.tlayer = frame.tlayer.get();
                    row.order = frame.frame_index;
                    row.flags |= flag(!frame.show_frame, HIDDEN)
                        | flag(frame.refresh_frame_flags != 0, REFRESH)
                        | flag(frame.is_intra(), INTRA)
                        | flag(frame.starts_scene(), SCENE);
                    let mut refs = [u64::MAX; 16];
                    for (n, item) in self.dpb.iter_mut().enumerate() {
                        if Some(n as u32) == frame.primary_slot {
                            row.primary = *item;
                        }
                        if frame.ref_slots & (1 << n) != 0 && !frame.is_intra() {
                            if *item == u64::MAX {
                                return Err(BAD);
                            }
                            refs[n] = *item;
                        }
                        if frame.refresh_frame_flags & (1 << n) != 0 {
                            *item = frame.display_index;
                        }
                    }
                    refs.sort_unstable();
                    let mut identity = DefaultHasher::new();
                    refs.hash(&mut identity);
                    row.refs = identity.finish();
                }
                GopStep::ShowExisting {
                    slot,
                    order_hint: Some(_),
                    ..
                } => {
                    if row.kind != Kind::Missing {
                        return Err(BAD);
                    }
                    row.kind = Kind::Display;
                    row.primary = *self.dpb.get(slot as usize).ok_or(BAD)?;
                }
                GopStep::ShowExisting {
                    order_hint: None, ..
                } => {
                    if row.kind != Kind::Planned || row.flags & HIDDEN == 0 {
                        return Err(BAD);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn signals(&self, first: u64, look: &crate::lookahead::Lookahead) {
        if let Some(pass) = self.report {
            for (index, r) in (first..).zip(&self.rows[first as usize..]) {
                evidence::report(pass, index, r.primary, look);
            }
        }
    }

    pub(crate) fn grant(
        &mut self,
        index: u64,
        estimate: (u64, u64),
        raw: u16,
        clamped: u16,
    ) -> Result<()> {
        let d = self.decisions.get_mut(index as usize).ok_or(BAD)?;
        (d.grant, d.predicted) = estimate;
        d.raw = raw;
        d.clamped = clamped;
        Ok(())
    }

    pub(crate) fn commit(
        &mut self,
        plan: &GopFrame,
        stats: &FrameStats,
        kind: FrameType,
        tip: bool,
    ) -> Result<()> {
        let row = self.rows.get_mut(plan.display_index as usize).ok_or(BAD)?;
        if row.kind != Kind::Planned
            || row.order != stats.frame_index
            || stats.pts != row.pts
            || plan.display_index != stats.display_index
        {
            return Err(BAD);
        }
        row.kind = if kind == FrameType::Key {
            Kind::Key
        } else {
            Kind::Inter
        };
        row.bits = stats.bits;
        row.flags |= flag(tip, TIP);
        row.q = stats.qp;
        Ok(())
    }

    pub(crate) fn display(&mut self, index: u64, bits: u64) -> Result<()> {
        let row = self.rows.get_mut(index as usize).ok_or(BAD)?;
        if row.display_bits != 0
            || bits == 0
            || (row.kind != Kind::Display && row.flags & HIDDEN == 0)
        {
            return Err(BAD);
        }
        row.display_bits = bits;
        Ok(())
    }

    pub(crate) fn packet(&mut self, bytes: usize, display: u64, closed: bool) -> Result<()> {
        let row = self
            .rows
            .get_mut(usize::try_from(display).map_err(|_| BAD)?)
            .ok_or(BAD)?;
        if closed && row.kind != Kind::Key {
            return Err(BAD);
        }
        row.flags |= flag(closed, CLOSED);
        self.payload += bytes as u128 * 8;
        Ok(())
    }

    pub(crate) fn complete(&mut self, trace: DecisionTrace) -> Result<()> {
        if trace.status != DecisionTraceStatus::Complete || trace.dropped_events != 0 {
            return Err(BAD);
        }
        for event in trace.events {
            let DecisionEvent::Frame(a) = event else {
                return Err(BAD);
            };
            let at = usize::try_from(a.plan.display_index).map_err(|_| BAD)?;
            let row = self.rows.get(at).ok_or(BAD)?;
            let d = self.decisions.get_mut(at).ok_or(BAD)?;
            if d.packet.is_some()
                || a.attempt != d.attempts
                || row.pts != a.pts
                || row.order != a.plan.frame_index
            {
                return Err(BAD);
            }
            d.attempts += 1;
            match a.outcome {
                FrameOutcome::Recoded => {
                    self.rejected.push([
                        a.plan.display_index,
                        u64::from(a.attempt),
                        u64::from(a.qindex),
                        a.bits,
                        a.buffer_room_bits.ok_or(BAD)?,
                    ]);
                    d.rejected_bits = d.rejected_bits.checked_add(a.bits).ok_or(BAD)?;
                }
                FrameOutcome::Committed(c) => {
                    if u32::from(row.q) != a.qindex
                        || row.bits != a.bits
                        || (row.flags & TIP != 0) != c.tip_output
                        || (row.kind == Kind::Key) != (c.frame_type == FrameType::Key)
                    {
                        return Err(BAD);
                    }
                    d.packet = Some(c.packet);
                    d.complexity = a.plan.complexity;
                    d.minimum = a.plan.min_complexity;
                    d.offset = a.plan.qindex_offset;
                    d.room = a.buffer_room_bits;
                }
            }
        }
        let mut billed = 0u128;
        for (r, d) in self.rows.iter().zip(&self.decisions) {
            match r.kind {
                Kind::Display if r.display_bits > 0 && d.packet.is_none() => {}
                Kind::Inter | Kind::Key if d.packet.is_some() => {}
                _ => return Err(BAD),
            }
            billed += u128::from(r.bits) + u128::from(r.display_bits);
        }
        if billed != self.payload {
            return Err(BAD);
        }
        Ok(())
    }

    pub(crate) fn check_bits(&self, bits: &[u64]) -> Result<()> {
        if self.rows.iter().map(|r| r.bits).eq(bits.iter().copied()) {
            Ok(())
        } else {
            Err(BAD)
        }
    }

    fn validate_join(&self, other: &Self) -> Result<()> {
        if self.generation != other.generation
            || self.source != other.source
            || self.probe != other.probe
            || self.rows.len() != other.rows.len()
            || self
                .rows
                .iter()
                .zip(&other.rows)
                .any(|(a, b)| (a.flags ^ b.flags) & KEY_REQUEST != 0)
        {
            return Err(BAD);
        }
        Ok(())
    }

    pub(crate) fn export(
        &self,
        other: &Self,
        path: &std::path::Path,
    ) -> std::result::Result<(), String> {
        self.validate_join(other).map_err(|e| e.to_string())?;
        let mut out = BufWriter::new(std::fs::File::create_new(path).map_err(|e| e.to_string())?);
        writeln!(out,"pass,display,pts,order,group,kind,layer,tlayer,flags,refs,primary,window,bits,display_bits,q,grant,predicted,raw_q,clamped,attempts,rejected_bits,packet,room,complexity,min_complexity,q_offset,role_diff,ref_diff,anchor_diff,residual,tip_diff")
            .map_err(|e|e.to_string())?;
        for (pass, table) in [(1, self), (2, other)] {
            eprintln!(
                "analysis-record pass={pass} count={} size={} capacity={} growths={} billed={}",
                table.rows.len(),
                size_of::<Picture>(),
                table.rows.capacity(),
                table.growths,
                table.payload
            );
            for [index, attempt, q, bits, room] in &table.rejected {
                eprintln!(
                    "rejected pass={pass} display={index} attempt={attempt} q={q} bits={bits} room={room}"
                );
            }
            for (i, (r, d)) in table.rows.iter().zip(&table.decisions).enumerate() {
                let v = self.rows[i];
                let role = r.kind != v.kind
                    || r.layer != v.layer
                    || r.tlayer != v.tlayer
                    || (r.flags ^ v.flags) & ROLE != 0;
                let opt = |x: Option<u64>| x.map_or_else(String::new, |value| value.to_string());
                writeln!(out,"{pass},{i},{},{},{},{:?},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                    r.pts,r.order,r.group,r.kind,r.layer,r.tlayer,r.flags,r.refs,r.primary,d.window,r.bits,r.display_bits,r.q,
                    d.grant,d.predicted,d.raw,d.clamped,d.attempts,d.rejected_bits,opt(d.packet),opt(d.room),
                    d.complexity,d.minimum,d.offset,u8::from(role),u8::from(r.refs!=v.refs),u8::from(r.primary!=v.primary),
                    i128::from(r.bits)-i128::from(d.predicted),u8::from((r.flags ^ v.flags) & TIP != 0)).map_err(|e|e.to_string())?;
            }
        }
        out.flush().map_err(|e| e.to_string())
    }
}

impl Encoder {
    pub(crate) fn observe(&mut self, table: Box<Observations>) {
        self.observations = Some(table);
        self.start_decision_trace(DecisionTraceRequest::new(
            0..LIMIT as u64,
            4 * LIMIT,
            64 << 20,
        ));
    }

    pub(crate) fn observed(&mut self) -> Result<Option<Box<Observations>>> {
        let Some(mut rows) = self.observations.take() else {
            return Ok(None);
        };
        rows.complete(self.take_decision_trace().ok_or(BAD)?)?;
        Ok(Some(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::moving_frames;
    use crate::{BitDepth, FirstPass, Preset, RateControlMode, SourcePlanes, ThreadCount};

    fn config() -> Config {
        let mut c = Config::new(96, 64);
        c.preset = Preset::new(8).unwrap();
        c.frame_rate = (30000, 1001);
        c.rate_control = RateControlMode::Vbr { bitrate_kbps: 68 };
        c.threads = ThreadCount::from(1usize);
        c.frame_count_hint = Some(17);
        c
    }

    fn emit(
        c: &Config,
        observe: Option<Box<Observations>>,
        frames: &[SourceFrame],
    ) -> (Vec<u8>, Option<Box<Observations>>) {
        let mut encoder = Encoder::new(c.clone()).unwrap();
        if let Some(obs) = observe {
            encoder.observe(obs);
        }
        let mut stream = Vec::new();
        for frame in frames {
            encoder.send_frame(frame.clone()).unwrap();
            while let Some(p) = encoder.receive_packet().unwrap() {
                stream.extend(p.data);
            }
        }
        encoder.flush().unwrap();
        while let Some(p) = encoder.receive_packet().unwrap() {
            stream.extend(p.data);
        }
        (stream, encoder.observed().unwrap())
    }

    #[test]
    fn exact_reduction_and_delivery_on_both_passes() {
        let mut baseline = None;
        for threads in [1usize, 4] {
            let mut cfg = config();
            cfg.threads = ThreadCount::from(threads);
            cfg.resize_denominator = Some(12);
            cfg.preset_overrides
                .push(("sef_repeat".into(), "true".into()));
            let frames = moving_frames(&cfg, 17);
            let frames: Vec<_> = (0..17)
                .map(|i| {
                    let j = if (10..=12).contains(&i) { 9 } else { i };
                    let SourcePlanes::Eight(planes) = frames[j].planes() else {
                        unreachable!()
                    };
                    let frame = SourceFrame::from_u8(&cfg, 7 - (i / 4) as u64, planes).unwrap();
                    if i == 6 {
                        frame.with_key_frame()
                    } else {
                        frame
                    }
                })
                .collect();
            let probe = cfg.first_pass_config().unwrap();
            let mut pass = FirstPass::new(&cfg).unwrap();
            pass.encoder.observe(Observations::for_source(&cfg, &probe));
            let mut control = FirstPass::new(&cfg).unwrap();
            for frame in &frames {
                pass.send_frame(frame.clone()).unwrap();
                control.send_frame(frame.clone()).unwrap();
            }
            let (weights, first) = pass.finish_observed().unwrap();
            let first = first.unwrap();
            assert_eq!(weights, control.finish().unwrap());
            assert_eq!(first.rows.len(), 17);
            assert!(first.rows.iter().any(|r| r.kind == Kind::Display));
            assert!(first.rows.iter().any(|r| r.flags & HIDDEN != 0));
            assert_eq!(first.rows[6].kind, Kind::Key);
            assert!(first.rows[6].flags & KEY_REQUEST != 0);
            let observed = first.final_pass(&cfg).unwrap();
            cfg.first_pass = weights;
            let (stream, next) = emit(&cfg, Some(observed), &frames);
            let mut next = next.unwrap();
            first.validate_join(&next).unwrap();
            assert_eq!(next.payload, stream.len() as u128 * 8);
            assert!(stream == emit(&cfg, None, &frames).0);
            assert!(*baseline.get_or_insert_with(|| stream.clone()) == stream);
            next.rows[6].flags ^= KEY_REQUEST;
            assert!(first.validate_join(&next).is_err());
            next.rows[6].flags ^= KEY_REQUEST;
            next.rows.pop();
            assert!(first.validate_join(&next).is_err());
        }
    }

    #[test]
    fn incompatible_configuration_and_generation() {
        let cfg = config();
        let probe = cfg.first_pass_config().unwrap();
        let first = Observations::for_source(&cfg, &probe);
        let other = Observations::for_source(&cfg, &probe);
        assert!(first.validate_join(&other).is_err());
        let changes: [fn(&mut Config); 7] = [
            |c| c.bit_depth = BitDepth::Ten,
            |c| c.preset = Preset::new(10).unwrap(),
            |c| c.width += 1,
            |c| c.frame_rate.0 = 60000,
            |c| c.resize_denominator = Some(12),
            |c| c.denoise_noise_level = 2,
            |c| c.frame_count_hint = Some(15),
        ];
        for change in changes {
            let mut other = cfg.clone();
            change(&mut other);
            assert!(first.final_pass(&other).is_err());
        }
    }

    #[test]
    fn incomplete_or_ambiguous_decisions_are_errors() {
        let cfg = config();
        let mut e = Encoder::new(cfg.clone()).unwrap();
        e.observe(Observations::for_source(
            &cfg,
            &cfg.first_pass_config().unwrap(),
        ));
        for frame in moving_frames(&cfg, 5) {
            e.send_frame(frame).unwrap();
        }
        e.flush().unwrap();
        while e.receive_packet().unwrap().is_some() {}
        let trace = e.take_decision_trace().unwrap();
        for bad in [0, 1, 2, 3] {
            let mut damaged = trace.clone();
            let original = e.observations.as_deref().unwrap();
            let mut table = original.final_pass(&cfg).unwrap();
            table.rows = original.rows.clone();
            table
                .decisions
                .resize_with(table.rows.len(), Decision::default);
            table.payload = original.payload;
            match bad {
                0 => {
                    damaged.events.pop();
                }
                1 => damaged.events.push(damaged.events[0]),
                2 => table.rows[1].flags ^= TIP,
                _ => {
                    damaged.status = DecisionTraceStatus::Partial(crate::DecisionTraceStop::Budget)
                }
            }
            assert!(table.complete(damaged).is_err());
        }
    }

    #[test]
    fn recode_attempts_never_contribute_to_payload() {
        let mut c = config();
        c.rate_control = RateControlMode::Cbr {
            bitrate_kbps: 16,
            buffer_ms: 250,
            initial_ms: 125,
        };
        let probe = c.first_pass_config().unwrap();
        let (stream, table) = emit(
            &c,
            Some(Observations::for_source(&c, &probe)),
            &moving_frames(&c, 8),
        );
        let table = table.unwrap();
        assert!(!table.rejected.is_empty());
        assert_eq!(table.payload, stream.len() as u128 * 8);
        assert_eq!(
            table
                .decisions
                .iter()
                .map(|d| d.attempts as usize)
                .sum::<usize>(),
            8 + table.rejected.len()
        );
    }
}
