// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Warp search of single-reference inter leaves and the frame-level warp
//! gate.
//!
//! Every candidate model is the decoder's own (§ 7.12 warp stack, § 7.13.3
//! derivations) through the facade; no model is fitted here. The search
//! scores the `WARPMV` candidates, the local, extended and zero-delta models
//! at the leaf's translational vector. When one of them is clearly cheaper than
//! the translation, it moves each `DELTAWARP` parameter by one step, and the
//! vector of the best `WARP_NEWMV` model by up to two steps, where that lowers
//! the luma SATD plus exact rate. The best models that beat the translational
//! cost enter the leaf's RD trials.
//!
//! The gate of `warp = 3` keeps, per temporal layer, a decaying count of warp
//! leaves and inter leaves of the frames that coded warp, and turns warp off
//! for a layer whose frames rarely pick it; such a layer probes again every
//! [`WARP_PROBE_FRAMES`] frames.

use crate::encoder_syntax::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, MotionVector, WARP_CANDIDATES,
    WARP_DELTA_HIGH_MAX, WARP_DELTA_LOW_MAX, WarpModel, WarpModes,
};

use crate::motion_search::MotionSearch;
use crate::rd::{Bits, coeff_rate::RateSink};
use crate::tile_writer::{InterPrediction, Result, snap_mv};

/// The warp leaves per thousand inter leaves below which a layer stops coding
/// warp.
const WARP_MIN_PERMILLE: usize = 10;
/// The inter leaves a layer needs before the gate trusts its ratio.
const WARP_MIN_INTER: usize = 64;
/// A gated-off layer codes warp again after this many frames.
pub(crate) const WARP_PROBE_FRAMES: u8 = 4;
/// [`MotionSearch::warp_bits`] of `warp = 2` in a frame that neither turns nor
/// zooms: a block that a translation predicts well gains less than the search
/// costs.
pub(crate) const STEADY_BITS: u64 = 2;
/// The most that the cheapest unrefined model may cost, in percent of the
/// translation, for a refinement: one that starts above it seldom wins.
const REFINE_MAX_PERCENT: u64 = 96;
/// Temporal layers the gate tracks; deeper layers share the last entry.
pub(crate) const WARP_LAYERS: usize = 4;

/// The warp predictions of `leaf` from list reference `ref_frame` whose luma
/// SATD plus rate beats `beat`, the least cost of the leaf's other predictions,
/// each with its cost and SATD, cheapest first. They start at `found`, the leaf's
/// translational vector, and are at most one, or two from level 3; level 4 adds
/// multi-step and high-precision `DELTAWARP` (§ 5.20.7.7).
pub(crate) fn search(
    syntax: &mut IntraTileSyntax,
    motion: &MotionSearch,
    leaf: &LeafBlock,
    (ref_frame, found, beat): (usize, MotionVector, u64),
    level: u8,
) -> Result<Vec<(u64, u64, InterPrediction)>> {
    let (width, height) = leaf.dimensions()?;
    let area = (width * height) as u64;
    if beat < motion.bits_cost(Bits((area * motion.warp_bits) << Bits::FRAC_BITS)) {
        return Ok(Vec::new());
    }
    let keep = if level >= 3 { 2 } else { 1 };
    let Some(options) = syntax.warp_options(leaf, ref_frame)? else {
        return Ok(Vec::new());
    };
    let mut scorer = Scorer {
        syntax,
        motion,
        leaf,
        dims: (width, height),
        found,
        scored: Vec::new(),
        bases: [None; WARP_CANDIDATES + 1],
        predictions: Vec::new(),
    };
    let base = WarpModes {
        ref_frame,
        model: WarpModel::Candidate,
        warp_idx: 0,
        drl: 0,
        mv: None,
        precision: None,
        interintra: None,
    };
    for warp_idx in 0..WARP_CANDIDATES {
        scorer.score(WarpModes { warp_idx, ..base }, beat)?;
    }
    for warp_idx in 0..2 {
        let modes = WarpModes {
            warp_idx,
            mv: Some(found),
            ..base
        };
        scorer.score(modes, beat)?;
    }
    if options.newmv {
        let zero = WarpModel::Delta {
            high_precision: false,
            values: [0; 4],
        };
        let newmv = [
            Some((zero, 0)),
            options.six_param.then_some((zero, 1)),
            options.local.then_some((WarpModel::Local, 0)),
            options.extend.then_some((WarpModel::Extend, 0)),
        ];
        for (model, warp_idx) in newmv.into_iter().flatten() {
            let modes = WarpModes {
                model,
                warp_idx,
                mv: Some(found),
                ..base
            };
            scorer.score(modes, beat)?;
        }
        let bar = beat.saturating_mul(REFINE_MAX_PERCENT) / 100;
        if scorer.scored.iter().any(|&(cost, ..)| cost <= bar) {
            scorer.refine_delta(options.six_param, level >= 4)?;
            scorer.refine_vector()?;
        }
        scorer.refine_precision()?;
    }
    let mut scored = scorer.scored;
    crate::sort_small_by_key(&mut scored, |&(cost, ..)| cost);
    let mut out: Vec<(u64, u64, InterPrediction)> = Vec::new();
    for (cost, satd, modes) in scored.into_iter().filter(|&(cost, ..)| cost < beat) {
        let prediction = InterPrediction::Warp(modes);
        if out.len() < keep && out.iter().all(|&(.., seen)| seen != prediction) {
            out.push((cost, satd, prediction));
        }
    }
    Ok(out)
}

/// The vector and the model of a warp candidate, `None` for a translation.
type ResolvedWarp = (MotionVector, Option<[i32; 6]>);

/// The warp candidates of one leaf with their costs and SATDs.
struct Scorer<'a, 'b> {
    syntax: &'a mut IntraTileSyntax,
    motion: &'b MotionSearch,
    leaf: &'b LeafBlock,
    dims: (usize, usize),
    found: MotionVector,
    scored: Vec<(u64, u64, WarpModes)>,
    /// The difference base of each `WARPMV` candidate, then the one every
    /// `WARP_NEWMV` model shares.
    bases: [Option<MotionVector>; WARP_CANDIDATES + 1],
    /// The luma SATD of each predicted [`ResolvedWarp`].
    predictions: Vec<(ResolvedWarp, u64)>,
}

impl Scorer<'_, '_> {
    /// Scores `modes`, its vector snapped to its lattice, by luma SATD plus
    /// the rate of its mode, difference and warp syntax, or `u64::MAX` when the
    /// SATD alone reaches `bar`; `None` where the leaf cannot code it.
    fn score(&mut self, mut modes: WarpModes, bar: u64) -> Result<Option<u64>> {
        match self.try_score(&mut modes, bar) {
            Ok((cost, satd)) => {
                self.scored.push((cost, satd, modes));
                Ok(Some(cost))
            }
            Err(EncoderSyntaxError::Unsupported(_)) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn try_score(
        &mut self,
        modes: &mut WarpModes,
        bar: u64,
    ) -> core::result::Result<(u64, u64), EncoderSyntaxError> {
        let base = match modes.mv {
            Some(target) => {
                let candidate = modes.model == WarpModel::Candidate;
                let key = if candidate {
                    modes.warp_idx
                } else {
                    WARP_CANDIDATES
                };
                let base = match self.bases[key].filter(|_| modes.precision.is_none()) {
                    Some(base) => base,
                    None => self.syntax.warp_base(self.leaf, *modes)?,
                };
                if modes.precision.is_none() {
                    self.bases[key] = Some(base);
                }
                modes.mv = Some(snap_mv(target, base, self.syntax.warp_step(modes)));
                base
            }
            None => MotionVector::default(),
        };
        let (motion, warp) = self.syntax.warp_trial(self.leaf, (*modes, base))?;
        let model = warp.model();
        let seen = self.predictions.iter().find(|(seen, _)| *seen == model);
        let satd = if let Some(&(_, satd)) = seen {
            satd
        } else {
            let satd = self.syntax.warp_satd(self.leaf, &warp)?;
            self.predictions.push((model, satd));
            satd
        };
        if satd >= bar {
            return Ok((u64::MAX, satd));
        }
        let mut sink = RateSink::adapting();
        self.syntax.price_warp(self.leaf, motion, &mut sink)?;
        let rate = self.motion.satd_bits_cost(self.dims, sink.bits);
        Ok((satd + rate, satd))
    }

    /// Moves the vector of the cheapest `WARP_NEWMV` candidate by one
    /// difference step to the neighbour that lowers its cost, twice.
    fn refine_vector(&mut self) -> Result<()> {
        let Some(&(mut best, _, mut modes)) = self
            .scored
            .iter()
            .filter(|&&(cost, _, modes)| cost < u64::MAX && modes.model != WarpModel::Candidate)
            .min_by_key(|&&(cost, ..)| cost)
        else {
            return Ok(());
        };
        let step = self.syntax.warp_step(&modes);
        for _ in 0..2 {
            let Some(center) = modes.mv else {
                return Ok(());
            };
            let mut improved = None;
            for (dr, dc) in [
                (-1, 0),
                (1, 0),
                (0, -1),
                (0, 1),
                (-1, -1),
                (-1, 1),
                (1, -1),
                (1, 1),
            ] {
                let candidate = WarpModes {
                    mv: Some(MotionVector {
                        row: center.row + dr * step,
                        col: center.col + dc * step,
                    }),
                    ..modes
                };
                if self.scored.iter().any(|&(.., seen)| seen == candidate) {
                    continue;
                }
                if let Some(cost) = self.score(candidate, best)?
                    && cost < best
                {
                    (best, improved) = (cost, Some(candidate));
                }
            }
            match improved {
                Some(candidate) => modes = candidate,
                None => return Ok(()),
            }
        }
        Ok(())
    }

    /// Moves each coded parameter of the cheapest `DELTAWARP` candidate by
    /// one low-precision step where that lowers its cost: two parameters,
    /// four with `six_param` on `RefWarpIdx` 1. With `high_precision`,
    /// descends multi-step across `WARP_DELTA_LOW_MAX` and then refines on
    /// the half-step `warp_delta_precision = 1` lattice (§ 5.20.7.7).
    fn refine_delta(&mut self, six_param: bool, high_precision: bool) -> Result<()> {
        let Some(&(mut best, _, mut modes)) = self
            .scored
            .iter()
            .filter(|&&(cost, _, modes)| {
                cost < u64::MAX && matches!(modes.model, WarpModel::Delta { .. })
            })
            .min_by_key(|&&(cost, ..)| cost)
        else {
            return Ok(());
        };
        let count = if six_param && modes.warp_idx == 1 {
            4
        } else {
            2
        };
        modes.mv = Some(self.found);
        if !high_precision {
            self.refine_delta_axes(&mut best, &mut modes, count, false, 1)?;
            return Ok(());
        }
        for step in [2, 1] {
            while self.refine_delta_axes(&mut best, &mut modes, count, false, step)? {}
        }
        let WarpModel::Delta { values, .. } = modes.model else {
            return Ok(());
        };
        let mut hp_modes = WarpModes {
            model: WarpModel::Delta {
                high_precision: true,
                values: values.map(|v| v * 2),
            },
            ..modes
        };
        for _ in 0..2 {
            if !self.refine_delta_axes(&mut best, &mut hp_modes, count, true, 1)? {
                break;
            }
        }
        Ok(())
    }

    /// Tests `±step` on each coded axis `0..count` at `high_precision`,
    /// returning whether any axis lowered `*best`.
    fn refine_delta_axes(
        &mut self,
        best: &mut u64,
        modes: &mut WarpModes,
        count: usize,
        high_precision: bool,
        step: i32,
    ) -> Result<bool> {
        let limit = if high_precision {
            WARP_DELTA_HIGH_MAX
        } else {
            WARP_DELTA_LOW_MAX
        };
        let mut moved_any = false;
        for axis in 0..count {
            let WarpModel::Delta { values, .. } = modes.model else {
                return Ok(moved_any);
            };
            let mut improved = None;
            for dir in [-1, 1] {
                let mut moved = values;
                moved[axis] += dir * step;
                if moved[axis].abs() > limit {
                    continue;
                }
                let candidate = WarpModes {
                    model: WarpModel::Delta {
                        high_precision,
                        values: moved,
                    },
                    ..*modes
                };
                if self.scored.iter().any(|&(.., seen)| seen == candidate) {
                    continue;
                }
                if let Some(cost) = self.score(candidate, *best)?
                    && cost < *best
                {
                    (*best, improved) = (cost, Some(candidate));
                }
            }
            if let Some(candidate) = improved {
                *modes = candidate;
                moved_any = true;
            }
        }
        Ok(moved_any)
    }

    /// Evaluates coarser `FLEX_MVRES` block precisions for the winning
    /// `WARP_NEWMV` model when `enable_flex_mvres` is active.
    fn refine_precision(&mut self) -> Result<()> {
        if !self.syntax.per_block_mv_precision() {
            return Ok(());
        }
        let Some(&(mut best, _, best_modes)) = self
            .scored
            .iter()
            .filter(|&&(cost, _, modes)| {
                cost < u64::MAX && modes.model != WarpModel::Candidate && modes.mv.is_some()
            })
            .min_by_key(|&&(cost, ..)| cost)
        else {
            return Ok(());
        };
        let precisions = self
            .syntax
            .warp_newmv_precisions(self.leaf, best_modes.ref_frame)?;
        let mv_target = best_modes.mv.unwrap_or(self.found);
        let mvd_l1 = self.bases[WARP_CANDIDATES].map_or(0, |b| {
            (mv_target.row - b.row).abs() + (mv_target.col - b.col).abs()
        });
        let qindex = self.syntax.qindex();
        for prec in precisions {
            if !crate::mvd_interp_search::retain_precision(prec, mvd_l1, qindex) {
                continue;
            }
            let cand = WarpModes {
                precision: Some(prec),
                mv: Some(mv_target),
                ..best_modes
            };
            if let Some(cost) = self.score(cand, best)?
                && cost < best
            {
                best = cost;
            }
        }
        Ok(())
    }
}

/// How one frame used warp: its temporal layer, whether it coded warp, and
/// its warp leaves and inter leaves.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct WarpUse {
    pub(crate) layer: u8,
    pub(crate) enabled: bool,
    pub(crate) leaves: (usize, usize),
}

/// The frame-level warp gate: per layer, the decayed warp and inter leaf
/// counts of the frames that coded warp and the frames since one did.
#[derive(Clone, Debug, Default)]
pub(crate) struct WarpGate {
    layers: [(usize, usize, u8); WARP_LAYERS],
}

impl WarpGate {
    /// The index of the counts of `layer`.
    pub(crate) fn index(layer: u8) -> usize {
        usize::from(layer).min(WARP_LAYERS - 1)
    }

    /// Whether a frame of `layer` codes warp.
    pub(crate) fn allows(&self, layer: u8) -> bool {
        let (warp, inter, skipped) = self.layers[Self::index(layer)];
        inter < WARP_MIN_INTER
            || warp * 1000 >= inter * WARP_MIN_PERMILLE
            || skipped >= WARP_PROBE_FRAMES
    }

    /// Adds the frame `used`.
    pub(crate) fn record(&mut self, used: WarpUse) {
        let (warp, inter, skipped) = &mut self.layers[Self::index(used.layer)];
        if used.enabled {
            *warp = *warp / 2 + used.leaves.0;
            *inter = *inter / 2 + used.leaves.1;
            *skipped = 0;
        } else {
            *skipped = skipped.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RateControlMode};
    use crate::frame::SourceFrame;
    use crate::test_support::{
        assert_same_samples, avm_decode, decode, encode_units, required_avm_decoder,
    };
    use splot_recon::{BitDepth, PixelFormat};

    /// A layer keeps warp while it wins, stops when it does not, and probes
    /// again after [`WARP_PROBE_FRAMES`] frames without warp.
    #[test]
    fn the_gate_follows_the_warp_win_ratio() {
        let mut gate = WarpGate::default();
        assert!(gate.allows(1));
        let frame = |enabled, leaves| WarpUse {
            layer: 1,
            enabled,
            leaves,
        };
        gate.record(frame(true, (20, 200)));
        assert!(gate.allows(1) && gate.allows(0));
        gate.record(frame(true, (0, 400)));
        gate.record(frame(true, (0, 400)));
        assert!(!gate.allows(1));
        assert!(gate.allows(2), "layers keep their own counts");
        for _ in 1..WARP_PROBE_FRAMES {
            gate.record(frame(false, (0, 0)));
            assert!(!gate.allows(1));
        }
        gate.record(frame(false, (0, 0)));
        assert!(gate.allows(1), "probe");
        gate.record(frame(true, (0, 400)));
        assert!(!gate.allows(1));
    }

    /// A smooth texture zooming by `3/64` and turning by `1/64` radian per
    /// frame (`±1` and `±3` units of `1 << WARP_DELTA_STEP_BITS = 1024/65536`),
    /// evaluated in 1/64-pel fixed point so half-step `DELTAWARP` (§ 5.20.7.7)
    /// matches subpixel-accurately.
    fn gentle_zoom_frame(config: &Config, index: u32) -> SourceFrame {
        let max = i64::from(config.bit_depth.max_sample());
        let sizes = config.plane_sizes().unwrap();
        let (scale, turn) = (64 - 3 * i64::from(index), i64::from(index));
        let planes = core::array::from_fn(|plane| {
            let size = sizes[plane];
            let (sx, sy) = match plane {
                0 => (0, 0),
                _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
            };
            let (cx, cy) = (size.width() as i64 / 2, size.height() as i64 / 2);
            (0..size.height() as i64)
                .flat_map(|y| (0..size.width() as i64).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let (dx, dy) = ((x - cx) << sx, (y - cy) << sy);
                    let u = dx * scale - dy * turn + 4096 * 64;
                    let v = dy * scale + dx * turn + 4096 * 64;
                    let wave = |t: i64, period: i64| (t.rem_euclid(period) - period / 2).abs();
                    let value = (wave(u, 12 * 64) * 3
                        + wave(v, 14 * 64) * 4
                        + wave(u + v, 18 * 64) * 2
                        + plane as i64 * 64)
                        * max
                        / (64 * 72);
                    value.clamp(0, max) as u16
                })
                .collect()
        });
        SourceFrame::new(config, u64::from(index), planes).unwrap()
    }

    fn encode_warp_hp(bit_depth: BitDepth, chroma: PixelFormat, threads: usize) -> Vec<u8> {
        let mut cfg = Config::new(64, 64);
        cfg.bit_depth = bit_depth;
        cfg.chroma = chroma;
        cfg.preset = crate::Preset::new(6).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 100 };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides = vec![
            ("warp".to_owned(), "4".to_owned()),
            ("global_motion".to_owned(), "0".to_owned()),
            ("mini_gop_size".to_owned(), "4".to_owned()),
            ("lookahead_frames".to_owned(), "4".to_owned()),
        ];
        encode_units(&cfg, (0..5).map(|i| gentle_zoom_frame(&cfg, i)))
            .into_iter()
            .flatten()
            .collect()
    }

    /// `warp = 4` finds high-precision `DELTAWARP` models (`warp_delta_precision = 1`,
    /// § 5.20.7.7) that `warp = 3` never emits, validates cleanly, and matches
    /// across thread counts.
    #[test]
    fn high_precision_delta_warp_search_discovers_and_decodes() {
        let one = encode_warp_hp(BitDepth::Eight, PixelFormat::Yuv420, 1);
        let two = encode_warp_hp(BitDepth::Eight, PixelFormat::Yuv420, 2);
        assert_eq!(one, two, "warp=4 must be thread-deterministic");
        let decoded = decode(&one);
        assert_eq!(decoded.len(), 5 * (64 * 64 + 2 * 32 * 32));
        let ten = encode_warp_hp(BitDepth::Ten, PixelFormat::Yuv420, 1);
        assert_eq!(decode(&ten).len(), 5 * 2 * (64 * 64 + 2 * 32 * 32));

        let mut cfg = Config::new(64, 64);
        cfg.preset = crate::Preset::new(6).unwrap();
        cfg.rate_control = RateControlMode::ConstantQp { qp: 80 };
        let preset = crate::PresetParams {
            warp: 3,
            global_motion: 0,
            max_block_log2: 6,
            ..*crate::test_support::tool_row(6)
        };
        let mut coder = crate::intra_frame::IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
        let frame0 = gentle_zoom_frame(&cfg, 0);
        let key = crate::gop::plan(0, cfg.keyint);
        let mut coded = coder.code_planned(&frame0, &key, 80).unwrap();
        coder.commit(&mut coded).unwrap();
        let plan = crate::gop::plan(1, cfg.keyint);
        let core = plan
            .header(
                &coder.sequence,
                &coder.state.references,
                80,
                &crate::headers::FrameFilterParams::default(),
                crate::gop::frame_tools(
                    (&preset, crate::preset::PresetContext::default()),
                    &coder.tiles,
                    80,
                ),
            )
            .unwrap();
        let mut writer = crate::tile_writer::KeyFrameTileWriter::new(
            &coder.sequence,
            &core,
            &coder.state.references,
            0,
        )
        .unwrap();
        let source = gentle_zoom_frame(&cfg, 1);
        let padded = crate::padded_source::Source::for_tile(&source, cfg.chroma, writer.syntax());
        writer.syntax_mut().samples.set_source(&padded).unwrap();
        let lambda = crate::rd::Lambda::from_qindex(80, cfg.bit_depth).unwrap();
        let motion = MotionSearch::new(
            writer.syntax(),
            &padded,
            (&preset, crate::preset::PresetContext::default()),
            lambda,
            Vec::new(),
        )
        .unwrap()
        .unwrap();
        let mut saw_hp = false;
        let mut saw_low_only = true;
        let mut strictly_cheaper = false;
        let mut low_seen = Vec::new();
        let mut hp_seen = Vec::new();
        writer
            .search_superblock(|syntax, root| {
                let leaf = syntax.leaf(root)?;
                let mut at = |level| {
                    let found = (0, MotionVector::default(), u64::MAX);
                    search(syntax, &motion, &leaf, found, level)
                };
                let (low, hp) = (at(3)?, at(4)?);
                low_seen.extend_from_slice(&low);
                hp_seen.extend_from_slice(&hp);
                saw_low_only &= low.iter().all(|&(.., p)| {
                    !matches!(
                        p,
                        InterPrediction::Warp(WarpModes {
                            model: WarpModel::Delta {
                                high_precision: true,
                                ..
                            },
                            ..
                        })
                    )
                });
                saw_hp |= hp.iter().any(|&(.., p)| {
                    matches!(
                        p,
                        InterPrediction::Warp(WarpModes {
                            model: WarpModel::Delta {
                                high_precision: true,
                                ..
                            },
                            ..
                        })
                    )
                });
                if let (Some(&(low_cost, ..)), Some(&(hp_cost, ..))) = (low.first(), hp.first()) {
                    strictly_cheaper |= hp_cost < low_cost;
                }
                Ok(crate::tile_writer::PartitionTree::Leaf(
                    crate::tile_writer::LeafChoice::DC,
                ))
            })
            .unwrap();
        assert!(saw_low_only, "warp=3 must never emit high-precision deltas");
        assert!(
            saw_hp,
            "warp=4 should discover a high-precision DELTAWARP model; low={low_seen:?} hp={hp_seen:?}"
        );
        assert!(
            strictly_cheaper,
            "warp=4 should strictly beat warp=3 on half-step zoom/turn; low={low_seen:?} hp={hp_seen:?}"
        );
    }

    /// AVM decodes `warp = 4` high-precision `DELTAWARP` streams like splot.
    #[test]
    #[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
    fn avm_decodes_high_precision_delta_warp_like_splot() {
        let avmdec = required_avm_decoder();
        for (bit_depth, chroma) in [
            (BitDepth::Eight, PixelFormat::Yuv420),
            (BitDepth::Ten, PixelFormat::Yuv420),
        ] {
            let units = encode_warp_hp(bit_depth, chroma, 1);
            let avm = avm_decode(
                &avmdec,
                std::slice::from_ref(&units),
                (64, 64),
                bit_depth,
                &format!("warp-hp-{bit_depth:?}"),
            );
            assert_same_samples(&avm, &decode(&units), &format!("warp-hp-{bit_depth:?}"));
        }
    }
}
