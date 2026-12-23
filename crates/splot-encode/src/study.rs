// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::cell::RefCell;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::encoder_syntax::InterPrediction;
use crate::gop::GopFrame;
use crate::tile_writer::InterMode;
use crate::tile_writer::LeafChoice;
use crate::trace::{PartitionOutcome, PartitionPruning};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Legacy,
    Observe,
    Candidate,
    Screen,
    Motion,
    Budget,
}

impl Scope {
    fn includes(self, metric: Metric) -> bool {
        match self {
            Scope::Observe => true,
            Scope::Legacy => false,
            _ if matches!(
                metric,
                Metric::Blocks
                    | Metric::Reused
                    | Metric::ReuseUnsupported
                    | Metric::BoundReuse
                    | Metric::Merged
            ) =>
            {
                true
            }
            Scope::Candidate => matches!(
                metric,
                Metric::Preselection
                    | Metric::InterShortlist
                    | Metric::InterPriceSkipped
                    | Metric::Multiple
                    | Metric::CapacityBlocks
                    | Metric::ZeroSatd
                    | Metric::Margin
                    | Metric::CostCap
                    | Metric::SnapFailed
                    | Metric::Duplicate
                    | Metric::Capacity
                    | Metric::SatdLimit
                    | Metric::Unsupported
                    | Metric::CodingFailure
                    | Metric::ResidualExit
                    | Metric::SplitTrial
                    | Metric::Mds0Pruned
                    | Metric::Mds1Pruned
                    | Metric::EstimatePruned
                    | Metric::EstimateTrial
                    | Metric::DeadzoneTrial
                    | Metric::FullTrial
                    | Metric::SkipTrial
                    | Metric::SkipExit
                    | Metric::RankInput
                    | Metric::RankUnsupported
                    | Metric::RankPruned
                    | Metric::RankEqual
                    | Metric::RecodeTrial
                    | Metric::Refined
                    | Metric::Changed
            ),
            Scope::Screen => matches!(
                metric,
                Metric::PaletteAllowed
                    | Metric::ScreenEligible
                    | Metric::PaletteSearch
                    | Metric::IbcSearch
            ),
            Scope::Motion => matches!(
                metric,
                Metric::MotionEligible
                    | Metric::RefMask
                    | Metric::SadGate
                    | Metric::MotionSearch
                    | Metric::MotionCached
                    | Metric::WarpBlocked
                    | Metric::WarpSearch
                    | Metric::WarpScored
                    | Metric::WarpUnsupported
                    | Metric::WarpPredictions
                    | Metric::WarpReturned
            ),
            Scope::Budget => matches!(
                metric,
                Metric::PartitionTrial
                    | Metric::MergeScored
                    | Metric::MergeUnsupported
                    | Metric::MergeFallback
                    | Metric::OverBound
                    | Metric::Replayed
                    | Metric::ExtendedMargin
                    | Metric::EarlyExit
                    | Metric::NoneBreakout
            ),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Metric {
    Preselection,
    Blocks,
    Reused,
    ReuseUnsupported,
    BoundReuse,
    Merged,
    MergeScored,
    MergeUnsupported,
    MergeFallback,
    InterShortlist,
    InterPriceSkipped,
    Multiple,
    CapacityBlocks,
    ZeroSatd,
    Margin,
    CostCap,
    SnapFailed,
    Duplicate,
    Capacity,
    SatdLimit,
    Unsupported,
    CodingFailure,
    ResidualExit,
    SplitTrial,
    Mds0Pruned,
    Mds1Pruned,
    EstimatePruned,
    EstimateTrial,
    DeadzoneTrial,
    FullTrial,
    SkipTrial,
    SkipExit,
    RankInput,
    RankUnsupported,
    RankPruned,
    RankEqual,
    RecodeTrial,
    Refined,
    Changed,
    PaletteAllowed,
    ScreenEligible,
    PaletteSearch,
    IbcSearch,
    MotionEligible,
    RefMask,
    SadGate,
    MotionSearch,
    MotionCached,
    WarpBlocked,
    WarpSearch,
    WarpScored,
    WarpUnsupported,
    WarpPredictions,
    WarpReturned,
    PartitionTrial,
    OverBound,
    Replayed,
    ExtendedMargin,
    EarlyExit,
    NoneBreakout,
    Count,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Stage {
    Generated,
    Shortlisted,
    Tried,
    Scored,
    Selected,
    Written,
}

const STAGES: [Stage; 6] = [
    Stage::Generated,
    Stage::Shortlisted,
    Stage::Tried,
    Stage::Scored,
    Stage::Selected,
    Stage::Written,
];

#[derive(Debug)]
struct Counts {
    events: [Option<(Metric, u64)>; Metric::Count as usize],
    choices: [[u64; 9]; STAGES.len()],
}

impl Default for Counts {
    fn default() -> Self {
        Self {
            events: [None; Metric::Count as usize],
            choices: [[0; 9]; STAGES.len()],
        }
    }
}

impl Counts {
    fn add(&mut self, metric: Metric, count: u64) {
        self.events[metric as usize].get_or_insert((metric, 0)).1 += count;
    }

    fn get(&self, metric: Metric) -> u64 {
        self.events[metric as usize].map_or(0, |(_, n)| n)
    }

    fn finish_staged(&mut self) -> io::Result<()> {
        let n = |stage: Stage| self.choices[stage as usize].iter().sum::<u64>();
        let removed = [
            Metric::Margin,
            Metric::CostCap,
            Metric::SnapFailed,
            Metric::Duplicate,
            Metric::Capacity,
            Metric::SatdLimit,
        ]
        .map(|key| self.get(key))
        .iter()
        .sum::<u64>();
        if n(Stage::Generated)
            < n(Stage::Shortlisted) + removed + self.get(Metric::InterPriceSkipped)
            || n(Stage::Shortlisted) + self.get(Metric::SplitTrial)
                != n(Stage::Tried) + self.get(Metric::ResidualExit)
            || n(Stage::Tried)
                != n(Stage::Scored)
                    + self.get(Metric::Unsupported)
                    + self.get(Metric::CodingFailure)
            || n(Stage::Selected) != self.get(Metric::Blocks)
        {
            return Err(io::Error::other("The staged search counts do not agree."));
        }
        let preselection = n(Stage::Generated) - n(Stage::Shortlisted) - removed;
        self.events[Metric::Preselection as usize] = Some((Metric::Preselection, preselection));
        Ok(())
    }

    fn merge(&mut self, other: &Self) {
        for &(metric, n) in other.events.iter().flatten() {
            self.add(metric, n);
        }
        let dst = self.choices.iter_mut().flatten();
        for (total, n) in dst.zip(other.choices.iter().flatten()) {
            *total += n;
        }
    }

    fn emit_search(&self, out: &mut impl Write) -> io::Result<()> {
        let mut separator = "";
        for (stage, counts) in STAGES[..Stage::Written as usize].iter().zip(&self.choices) {
            write!(out, r#"{separator}"{stage:?}":{counts:?}"#)?;
            separator = ",";
        }
        for (metric, n) in self.events.iter().flatten() {
            write!(out, r#","{metric:?}":{n}"#)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Report {
    setup: Setup,
    partition: Counts,
    refinement: Option<Box<Counts>>,
}

impl Report {
    fn emit(&self, out: &mut impl Write, replaced: bool) -> io::Result<()> {
        self.setup.emit(out)?;
        out.write_all(b",")?;
        self.partition.emit_search(out)?;
        if let Some(extra) = &self.refinement {
            out.write_all(br#","refinement":{"#)?;
            extra.emit_search(out)?;
            out.write_all(b"}")?;
        }
        let written = self.partition.choices[Stage::Written as usize];
        let (committed, replaced) = if replaced {
            ([0; 9], written)
        } else {
            (written, [0; 9])
        };
        write!(
            out,
            r#","Written":{written:?},"Committed":{committed:?},"Replaced":{replaced:?}"#
        )
    }
}

#[derive(Default)]
pub(crate) struct Worker {
    target: Option<Arc<FrameWork>>,
    local: RefCell<Counts>,
    refinement: Option<Box<Counts>>,
}

impl Worker {
    pub(crate) fn new(target: Option<Arc<FrameWork>>) -> Self {
        Self {
            target,
            local: RefCell::default(),
            refinement: None,
        }
    }

    pub(crate) fn swap_refinement(&mut self) {
        if self.active() {
            std::mem::swap(
                self.local.get_mut(),
                self.refinement.get_or_insert_default(),
            );
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.target.is_some()
    }

    pub(crate) fn add(&self, metric: Metric, n: usize) {
        let Some(frame) = &self.target else { return };
        if frame.scope.includes(metric) {
            self.local.borrow_mut().add(metric, n as u64);
        }
    }

    pub(crate) fn choice(&self, stage: Stage, choice: LeafChoice) {
        let Some(frame) = &self.target else { return };
        let index = match choice.inter {
            None if choice.intrabc.is_some() => 2,
            None => usize::from(choice.modes.palette.is_some()),
            Some(InterPrediction::Single(single)) => match single.mode {
                InterMode::Near => 3,
                InterMode::New => 4,
                InterMode::Global => 5,
            },
            Some(InterPrediction::Compound(_)) => 6,
            Some(InterPrediction::SkipMode { .. }) => 7,
            Some(InterPrediction::Warp(_)) => 8,
        };
        if matches!(stage, Stage::Written)
            || match frame.scope {
                Scope::Screen => matches!(index, 1 | 2),
                Scope::Motion => index >= 3,
                _ => true,
            }
        {
            self.local.borrow_mut().choices[stage as usize][index] += 1;
        }
    }

    pub(crate) fn trial(
        &self,
        kind: Metric,
        choice: LeafChoice,
        result: &crate::tile_writer::Result<crate::rd::RdCost>,
    ) {
        use crate::encoder_syntax::EncoderSyntaxError;
        use crate::tile_writer::TileWriterError;

        self.add(kind, 1);
        self.choice(Stage::Tried, choice);
        match result {
            Ok(_) => self.choice(Stage::Scored, choice),
            Err(
                TileWriterError::Unsupported(_)
                | TileWriterError::Syntax(EncoderSyntaxError::Unsupported(_)),
            ) => {
                self.add(Metric::Unsupported, 1);
            }
            Err(_) => self.add(Metric::CodingFailure, 1),
        }
    }

    pub(crate) fn block(
        &self,
        syntax: &crate::encoder_syntax::IntraTileSyntax,
        leaf: &crate::encoder_syntax::LeafBlock,
        palette: bool,
        motion: bool,
    ) {
        self.add(Metric::Blocks, 1);
        if self.active() && syntax.intra_allowed(leaf) && syntax.palette_allowed(leaf) {
            self.add(Metric::PaletteAllowed, 1);
            if palette {
                self.add(Metric::ScreenEligible, 1);
            }
        }
        if motion {
            self.add(Metric::MotionEligible, 1);
        }
    }

    pub(crate) fn partition(&self, result: PartitionOutcome) {
        self.add(
            match result {
                PartitionOutcome::Selected | PartitionOutcome::Rejected => Metric::PartitionTrial,
                PartitionOutcome::OverBound => Metric::OverBound,
                PartitionOutcome::Replayed => Metric::Replayed,
                PartitionOutcome::Pruned(PartitionPruning::ExtendedMargin) => {
                    Metric::ExtendedMargin
                }
                PartitionOutcome::Pruned(PartitionPruning::EarlyExit) => Metric::EarlyExit,
                PartitionOutcome::Pruned(PartitionPruning::NoneBreakout) => Metric::NoneBreakout,
            },
            1,
        );
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(frame) = &self.target
            && let Ok(mut report) = frame.report.lock()
        {
            report.partition.merge(self.local.get_mut());
            if let Some(extra) = &self.refinement {
                report.refinement.get_or_insert_default().merge(extra);
            }
        }
    }
}

pub(crate) struct FrameWork {
    scope: Scope,
    report: Mutex<Report>,
}

impl FrameWork {
    pub(crate) fn clock(spec: Option<&crate::trace::FrameSpec>) -> Option<Instant> {
        spec?.scope.map(|_| Instant::now())
    }

    pub(crate) fn start(
        trace: Option<&crate::trace::FrameSpec>,
        setup: impl FnOnce() -> Setup,
    ) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            scope: trace?.scope?,
            report: Mutex::new(Report {
                setup: setup(),
                partition: Counts::default(),
                refinement: None,
            }),
        }))
    }

    pub(crate) fn finish(
        work: Option<Arc<Self>>,
        mut coded: crate::encoder::CodedFrame,
    ) -> Result<crate::encoder::CodedFrame> {
        if let Some(work) = work {
            let frame = Arc::into_inner(work).ok_or(Error::Unsupported {
                what: "a search report with active workers",
            })?;
            let report = frame.report.into_inner().map_err(|_| Error::Unsupported {
                what: "incomplete search counters after a worker failure",
            })?;
            coded.trace.get_or_insert_default().work = Some(Box::new(report));
        }
        Ok(coded)
    }
}

#[derive(Debug)]
pub(crate) struct Setup {
    role: crate::preset::FrameKind,
    /// Planned reference slot. A frame can keep this slot and start with default CDFs.
    primary_slot: Option<u32>,
    refs: Vec<u32>,
    screen: bool,
    integer_mv: bool,
    ibc: bool,
    warp: bool,
    palette: bool,
    bv_index: bool,
    motion_setup_ns: u128,
    hash_index: bool,
    pyramid: usize,
    fast_md: u8,
    fast_partition: u8,
    single_pass: bool,
    leaf_refine: bool,
    wavefront_tiles: usize,
}

impl Setup {
    pub(crate) fn new(
        core: &splot_core::headers::frame::FrameHeaderCore,
        primary_slot: Option<u32>,
        inputs: &crate::fast_md::FastMdInputs<'_>,
        (bv_index, motion_setup_ns): (bool, u128),
        single_pass: bool,
        wavefront_tiles: usize,
    ) -> Self {
        let inter = core.inter.as_ref();
        Self {
            role: inputs.context.frame,
            primary_slot,
            refs: inter.map_or_else(Vec::new, |i| i.ref_frame_idx.to_vec()),
            screen: inter
                .and_then(|i| i.allow_screen_content_tools)
                .or(core.allow_screen_content_tools)
                == Some(true),
            integer_mv: inter
                .and_then(|i| i.force_integer_mv)
                .or(core.force_integer_mv)
                == Some(true),
            ibc: inter.and_then(|i| i.allow_intrabc).or(core.allow_intrabc) == Some(true),
            warp: core
                .inter_tail
                .as_ref()
                .is_some_and(|tail| tail.allow_warpmv_mode),
            palette: inputs.preset.palette,
            bv_index,
            motion_setup_ns,
            hash_index: inputs
                .motion
                .is_some_and(crate::motion_search::MotionSearch::has_hash_index),
            pyramid: inputs
                .motion
                .map_or(0, crate::motion_search::MotionSearch::max_pyramid_level),
            fast_md: inputs.level,
            fast_partition: inputs.preset.fast_partition.at(inputs.context),
            single_pass,
            leaf_refine: !single_pass && inputs.preset.leaf_refine.at(inputs.context),
            wavefront_tiles,
        }
    }

    fn emit(&self, out: &mut impl Write) -> io::Result<()> {
        write!(
            out,
            r#","role":"{:?}","primary_slot":{},"refs":{:?},"screen":{},"integer_mv":{},"ibc":{},"warp":{},"palette":{},"bv_index":{},"motion_setup_ns":{},"hash_index":{},"pyramid":{},"fast_md":{},"fast_partition":{},"single_pass":{},"leaf_refine":{},"wavefront_tiles":{}"#,
            self.role,
            self.primary_slot.map_or(-1, i64::from),
            self.refs,
            self.screen,
            self.integer_mv,
            self.ibc,
            self.warp,
            self.palette,
            self.bv_index,
            self.motion_setup_ns,
            self.hash_index,
            self.pyramid,
            self.fast_md,
            self.fast_partition,
            self.single_pass,
            self.leaf_refine,
            self.wavefront_tiles
        )
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub(crate) struct Wave {
    pub(crate) index: u64,
    pub(crate) jobs: usize,
    pub(crate) overlap: bool,
    pub(crate) horizon: usize,
    pub(crate) window: usize,
    pub(crate) tpl: u8,
    pub(crate) filtered: bool,
}

struct Attempt {
    generation: u64,
    plan: GopFrame,
    wave: Wave,
    retry: usize,
    qp: u16,
    recoded: bool,
    tip: bool,
    work: Option<Box<Report>>,
}

struct Source {
    generation: u64,
    sent: u128,
    received: Option<u128>,
    show: Option<u32>,
}

pub(crate) struct Study {
    scope: Scope,
    limit: usize,
    failure: Option<&'static str>,
    pub(crate) wave: Wave,
    pub(crate) generation: u64,
    start: Instant,
    sources: Vec<Source>,
    attempts: Vec<Attempt>,
    received: usize,
    peak: usize,
    retry: usize,
}

const LIMIT: usize = 4096;

impl Study {
    pub(crate) fn from_env() -> core::result::Result<Option<Self>, String> {
        let scope = match std::env::var("SPLOT_SEARCH_REPORT").as_deref() {
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Ok("legacy") => Scope::Legacy,
            Ok("observe") => Scope::Observe,
            Ok("candidate") => Scope::Candidate,
            Ok("screen") => Scope::Screen,
            Ok("motion") => Scope::Motion,
            Ok("budget") => Scope::Budget,
            _ => return Err(
                "Set SPLOT_SEARCH_REPORT to legacy, observe, candidate, screen, motion or budget."
                    .to_owned(),
            ),
        };
        Ok(Some(Self::new(scope)))
    }

    pub(crate) fn new(scope: Scope) -> Self {
        Self {
            scope,
            limit: LIMIT,
            failure: None,
            start: Instant::now(),
            wave: Wave::default(),
            generation: 0,
            sources: Vec::new(),
            attempts: Vec::new(),
            received: 0,
            peak: 0,
            retry: 0,
        }
    }

    pub(crate) fn counters(&self) -> Option<Scope> {
        (self.failure.is_none() && self.scope != Scope::Legacy).then_some(self.scope)
    }

    pub(crate) fn submit(&mut self, display: u64) {
        if self.failure.is_some() {
            return;
        }
        if self.sources.len() == self.limit {
            self.failure = Some("The search report exceeded its input limit.");
            return;
        }
        if display != self.sources.len() as u64 {
            self.failure = Some("The search report received an unexpected display index.");
            return;
        }
        self.sources.push(Source {
            generation: self.generation,
            sent: self.start.elapsed().as_nanos(),
            received: None,
            show: None,
        });
        self.peak = self.peak.max(self.sources.len() - self.received);
    }

    fn source(&mut self, display: u64) -> Option<&mut Source> {
        if self.failure.is_some() {
            return None;
        }
        let source = usize::try_from(display)
            .ok()
            .and_then(|i| self.sources.get_mut(i));
        if source.is_none() {
            self.failure = Some("The search report has no matching source frame.");
        }
        source
    }

    pub(crate) fn show_existing(&mut self, display: u64, slot: u32) {
        if let Some(source) = self.source(display) {
            source.show = Some(slot);
        }
    }

    pub(crate) fn packets(&mut self, packets: &[crate::Packet]) {
        if packets.is_empty() || self.failure.is_some() {
            return;
        }
        let ns = self.start.elapsed().as_nanos();
        for packet in packets {
            let Some(source) = self.source(packet.display_index) else {
                return;
            };
            if source.received.is_some() {
                self.failure = Some("The search report received two packets for one source frame.");
                return;
            }
            source.received = Some(ns);
            self.received += 1;
        }
    }

    pub(crate) fn attempt(
        &mut self,
        plan: GopFrame,
        qp: u16,
        coded: &mut crate::encoder::CodedFrame,
        recoded: bool,
    ) {
        if self.failure.is_some() {
            return;
        }
        if self.attempts.len() == self.limit {
            self.failure = Some("The search report exceeded its coding attempt limit.");
            return;
        }
        let work = coded.trace.as_mut().and_then(|trace| trace.work.take());
        if self.scope != Scope::Legacy && work.is_none() && coded.bru_inactive.is_none() {
            self.failure = Some("The search report has no counters for a coding attempt.");
            return;
        }
        self.attempts.push(Attempt {
            generation: self.generation,
            plan,
            wave: self.wave,
            retry: self.retry,
            qp,
            recoded,
            tip: coded.tip_output.is_some(),
            work,
        });
        self.retry = if recoded { self.retry + 1 } else { 0 };
    }

    pub(crate) fn write(&mut self, out: &mut impl Write) -> io::Result<()> {
        let elapsed = self.start.elapsed().as_nanos();
        if let Some(reason) = self.failure {
            return Err(io::Error::other(reason));
        }
        if self.received != self.sources.len() || self.retry != 0 {
            return Err(io::Error::other(
                "Drain the encoder before you write the search report.",
            ));
        }
        if matches!(self.scope, Scope::Candidate | Scope::Observe) {
            for report in self
                .attempts
                .iter_mut()
                .filter_map(|a| a.work.as_deref_mut())
            {
                if report.setup.fast_md == 1 {
                    report.partition.finish_staged()?;
                }
            }
        }
        write!(
            out,
            r#"{{"event":"run","mode":"{:?}","simd":"{}","wall_ns":{},"peak_queue":{},"frames":{}"#,
            self.scope,
            crate::simd_backend().map_or("none", splot_core::simd::SimdBackend::name),
            elapsed,
            self.peak,
            self.sources.len()
        )?;
        let total = |key| {
            self.attempts
                .iter()
                .filter_map(|a| a.work.as_ref())
                .map(|w| w.partition.get(key))
                .sum::<u64>()
        };
        let blocks = total(Metric::Blocks)
            + total(Metric::Reused)
            + total(Metric::BoundReuse)
            + total(Metric::Merged);
        if blocks > 0 {
            for (name, key) in [
                ("inter", Metric::InterShortlist),
                ("multiple", Metric::Multiple),
                ("screen", Metric::ScreenEligible),
                ("motion", Metric::MotionEligible),
                ("fresh", Metric::Blocks),
            ] {
                if self.scope.includes(key) {
                    write!(
                        out,
                        r#","{name}_fraction":{}"#,
                        total(key) as f64 / blocks as f64
                    )?;
                }
            }
        }
        writeln!(out, "}}")?;
        for (index, src) in self.sources.iter().enumerate() {
            let packet = src
                .received
                .ok_or_else(|| io::Error::other("The search report has no packet for a source."))?;
            writeln!(
                out,
                r#"{{"event":"source","generation":{},"display":{},"submit_ns":{},"packet_ns":{},"show_slot":{}}}"#,
                src.generation,
                index,
                src.sent,
                packet,
                src.show.map_or(-1, i64::from)
            )?;
        }
        for a in &self.attempts {
            let p = a.plan;
            let w = a.wave;
            write!(
                out,
                r#"{{"event":"attempt","generation":{},"display":{},"coding":{},"retry":{},"qindex":{},"recoded":{},"tip":{},"type":"{:?}","layer":{},"shown":{},"implicit":{},"slots":{},"refresh":{}"#,
                a.generation,
                p.display_index,
                p.frame_index,
                a.retry,
                a.qp,
                a.recoded,
                a.tip,
                p.frame_type,
                p.layer,
                p.show_frame,
                p.implicit_output,
                p.ref_slots,
                p.refresh_frame_flags
            )?;
            write!(
                out,
                r#","wave":{},"jobs":{},"overlap":{},"horizon":{},"window":{},"tpl":{},"filtered":{}"#,
                w.index,
                if a.retry == 0 { w.jobs } else { 1 },
                w.overlap,
                w.horizon,
                w.window,
                w.tpl,
                w.filtered
            )?;
            if let Some(work) = &a.work {
                work.emit(out, a.recoded || a.tip)?;
            }
            writeln!(out, "}}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "study_tests.rs"]
mod tests;
