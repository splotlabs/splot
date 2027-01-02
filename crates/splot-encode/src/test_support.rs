// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decoder oracles and helpers shared by the encoder tests.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use crate::encoder::CodedFrame;
use crate::encoder_syntax::{IntraMode, ReconFrame, SharedRecon, TileRecon, frame_workspace};
use crate::frame::{by_depth, sample_type, visible_planes};
use crate::gop::{GopFrame, GopPlanner, GopStep};
use crate::intra_frame::IntraFrameCoder;
use crate::preset::{PRESETS, PresetParams};
use crate::{
    Config, Encoder, FrameHash, Packet, PixelFormat, Preset, RateControlMode, SourceFrame,
    SourcePlanes,
};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{
    FrameHeaderCore, FrameHeaderParseInput, FrameSize, RefSlotFacts, ReferenceHeaderState,
    parse_frame_header_core,
};
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::obu::ObuHeader;
use splot_core::types::{ExtendedLayerId, ObuType};
use splot_decode::{
    DecodeContext, DecodeOptions, DecodeRuntimeConfig, FrameHashCheck, OperatingPointSelection,
};
use splot_parallel::ThreadCount;
use splot_recon::{
    BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, Plane, PlaneRect,
    PlaneSize, ReconSample,
};

/// 64x64 samples of stripes along the angle of `mode` with `angle_delta`.
pub(crate) fn stripes(mode: IntraMode, angle_delta: i8) -> Vec<u16> {
    const PERIOD: f64 = 12.0;
    let plain = match mode {
        IntraMode::D45 => 45,
        IntraMode::D67 => 67,
        IntraMode::D113 => 113,
        IntraMode::D135 => 135,
        IntraMode::D157 => 157,
        IntraMode::Horizontal => 180,
        IntraMode::D203 => 203,
        _ => 90,
    };
    let (sin, cos) = f64::from(plain + 3 * i32::from(angle_delta))
        .to_radians()
        .sin_cos();
    let sample = |at: u32| {
        let across = (f64::from(at % 64) * sin + f64::from(at / 64) * cos).rem_euclid(PERIOD);
        (across.min(PERIOD - across) * 32.0) as u16
    };
    (0..64 * 64).map(sample).collect()
}

/// Values of presets 6 to 10 that keep the tools and searches those rows give
/// up for speed, so that a test of one tool can start from a fast row.
const TOOL_ROWS: [(&str, [&str; 5]); 93] = [
    (
        "min_block_log2",
        ["2,3,3,3", "3", "3", "3,3,4,4", "3,4,4,4"],
    ),
    ("max_block_log2", ["7", "6", "6", "6", "6"]),
    ("sdp_chroma_search", ["0"; 5]),
    (
        "pd_window",
        ["3,2,1,2", "2,2,1,2", "2,2,1,2", "2,2,1,2", "1"],
    ),
    ("hme_depth_floor", ["0"; 5]),
    ("fast_partition", ["0"; 5]),
    ("intra_gate", ["255"; 5]),
    ("chroma_fast", ["false"; 5]),
    ("leaf_refine", ["false"; 5]),
    ("estimate_residual", ["false"; 5]),
    (
        "intra_modes",
        ["6,3,3,2", "5,3,3,2", "4,3,3,2", "3,3,3,2", "2,1,1,1"],
    ),
    ("mrl_trials", ["2", "0", "0", "0", "0"]),
    ("mrl_modes", ["2"; 5]),
    ("cfl_zero_alpha", ["false"; 5]),
    ("cfl_rdo", ["false"; 5]),
    ("mhccp", ["false"; 5]),
    ("dip", ["false"; 5]),
    ("intra_rate_rank", ["false"; 5]),
    ("tcq", ["true,true,false,false"; 5]),
    ("lambda_pct", ["100"; 5]),
    ("chroma_lambda_pct", ["100"; 5]),
    ("tx_type_depth", ["3", "1", "1", "0", "0"]),
    ("tx_type_model_keep", ["2", "0", "0", "0", "0"]),
    ("tx_eob_skip", ["0"; 5]),
    (
        "tx_partition_search",
        ["true", "true", "false", "false", "false"],
    ),
    ("inter_tx_split", ["24", "0", "0", "0", "0"]),
    ("hme_range", ["8"; 5]),
    ("me_range", ["8", "8", "6", "4", "4"]),
    ("hme_ref_prune", ["0"; 5]),
    ("newmv_ref_margin", ["255", "255", "0", "0", "0"]),
    ("subpel_depth", ["2", "1", "1", "1", "1"]),
    ("fast_me", ["0"; 5]),
    ("compound_candidates", ["3", "2", "1", "1", "1"]),
    ("drl_bits", ["3", "1", "1", "1", "1"]),
    ("tip", ["1"; 5]),
    ("tip_output", ["100"; 5]),
    ("opfl", ["true"; 5]),
    ("tip_refinemv", ["true"; 5]),
    ("compound_types", ["1", "1", "1", "0", "0"]),
    ("bawp", ["true", "false", "false", "false", "false"]),
    ("fast_filter_search", ["0"; 5]),
    ("ccso_candidates", ["4", "2", "2", "1", "1"]),
    ("ccso_bo_band_log2", ["3"; 5]),
    ("ccso_bo_all_scales", ["false"; 5]),
    ("ccso_reuse", ["0"; 5]),
    ("wiener_ns", ["2", "1", "1", "1", "1"]),
    ("wiener_ns_chroma", ["2", "1", "1", "1", "1"]),
    ("wiener_ns_classes", ["16", "4", "4", "4", "4"]),
    ("gdf_candidates", ["16", "16", "16", "16", "4"]),
    ("cdef_strengths", ["8"; 5]),
    ("reference_layers", ["255"; 5]),
    ("tpl_pyramid", ["0"; 5]),
    ("tf_frames", ["4,0,0,0"; 5]),
    (
        "mds0_budgets",
        [
            "4,2,2/2,1,1/2,1,1/2,1,1",
            "4,2,2/2,1,1/2,1,1/2,1,1",
            "4,2,2/2,1,1/2,1,1/2,1,1",
            "4,2,2/2,1,1/2,1,1/2,1,1",
            "1,1,1",
        ],
    ),
    ("light_leaf", ["255", "255", "255", "255", "2"]),
    ("skip_early_breakout", ["0"; 5]),
    ("fast_md", ["0"; 5]),
    (
        "breakout_area",
        [
            "255,255,10,10",
            "255,255,10,10",
            "255,255,10,10",
            "255",
            "255",
        ],
    ),
    (
        "leaf_reuse",
        ["1,1,1,2", "1,1,1,2", "1,1,1,2", "1,1,1,2", "2"],
    ),
    (
        "tcq_search_trellis",
        ["true", "true", "true", "true", "false"],
    ),
    ("cctx", ["true", "true", "true", "false", "false"]),
    ("cctx_candidates", ["1"; 5]),
    ("intra_ist_trials", ["0"; 5]),
    ("intra_ist_mode_trials", ["0"; 5]),
    ("inter_ist_trials", ["0"; 5]),
    ("inter_ddt", ["false"; 5]),
    (
        "motion_range",
        ["48,48,48,24", "32,32,32,24", "24", "16", "8"],
    ),
    ("eighth_pel_max_qindex", ["0"; 5]),
    ("drl_reorder_always", ["false"; 5]),
    ("mv_traj", ["false"; 5]),
    ("mvd_tools", ["0,0,0"; 5]),
    ("compound_amvd", ["false"; 5]),
    ("tip_amvd", ["false"; 5]),
    ("implicit_mask", ["false"; 5]),
    ("jmvd_scales", ["1"; 5]),
    ("same_ref_modes", ["false"; 5]),
    ("interintra", ["false"; 5]),
    ("interintra_search", ["0"; 5]),
    ("warp_interintra", ["0"; 5]),
    ("compound_local_warp", ["false"; 5]),
    ("interp_filter_search", ["0"; 5]),
    ("opfl_refine_choose", ["false"; 5]),
    ("optflow_typed_rank", ["false"; 5]),
    ("refinemv", ["false"; 5]),
    ("global_motion", ["0"; 5]),
    ("warp", ["0"; 5]),
    ("loop_filter_search", ["1", "1", "0", "0", "0"]),
    ("cdef_pairs", ["0"; 5]),
    ("cdef_refine", ["false"; 5]),
    ("deblock_rd", ["false"; 5]),
    (
        "key_qindex_boost",
        ["4,0,0,0", "4,0,0,0", "4,0,0,0", "0", "0"],
    ),
    (
        "cdf_avg_across_tiles",
        ["false", "false", "true", "true", "true"],
    ),
    ("primary_ref_choose", ["false"; 5]),
];

/// [`TOOL_ROWS`] overrides for preset 5 so Pass-1 p5 golden tests stay decoupled
/// from production `PRESETS[5]` ladder tuning.
const P5_TOOL_OVERRIDES: [(&str, &str); 59] = [
    ("sdp_chroma_search", "0"),
    ("min_block_log2", "2"),
    ("fast_partition", "0"),
    ("intra_gate", "255"),
    ("chroma_fast", "false"),
    ("leaf_refine", "false"),
    ("chroma_lambda_pct", "100"),
    ("lambda_pct", "100"),
    ("fast_me", "0"),
    ("compound_types", "1"),
    ("ccso_candidates", "4"),
    ("ccso_bo_band_log2", "3"),
    ("ccso_bo_all_scales", "false"),
    ("ccso_reuse", "0"),
    ("cdef_pairs", "0"),
    ("cdef_refine", "false"),
    ("deblock_rd", "false"),
    ("tpl_pyramid", "0"),
    ("xpsnr_aq", "0"),
    ("light_leaf", "255"),
    ("fast_md", "0"),
    ("full_trials", "0"),
    ("tx_type_depth", "2"),
    ("tx_type_model_keep", "0"),
    ("cctx_candidates", "1"),
    ("intra_ist_trials", "0"),
    ("intra_ist_mode_trials", "0"),
    ("inter_ist_trials", "0"),
    ("inter_ddt", "false"),
    ("subpel_depth", "2"),
    ("eighth_pel_max_qindex", "0"),
    ("drl_reorder_always", "false"),
    ("mv_traj", "false"),
    ("mvd_tools", "0,0,0"),
    ("compound_amvd", "false"),
    ("tip_amvd", "false"),
    ("implicit_mask", "false"),
    ("jmvd_scales", "1"),
    ("same_ref_modes", "false"),
    ("interintra", "false"),
    ("interintra_search", "0"),
    ("warp_interintra", "0"),
    ("compound_local_warp", "false"),
    ("interp_filter_search", "0"),
    ("opfl_refine_choose", "false"),
    ("optflow_typed_rank", "false"),
    ("tip_output_search", "0"),
    ("refinemv", "false"),
    ("global_motion", "0"),
    ("warp", "0"),
    ("wavefront", "false"),
    ("cdf_avg_across_tiles", "false"),
    ("mrl_modes", "2"),
    ("cfl_zero_alpha", "false"),
    ("cfl_rdo", "false"),
    ("mhccp", "false"),
    ("dip", "false"),
    ("intra_rate_rank", "false"),
    ("primary_ref_choose", "false"),
];

/// The [`TOOL_ROWS`] overrides of `preset`.
pub(crate) fn tool_overrides(preset: u8) -> Vec<(String, String)> {
    if preset == 5 {
        return P5_TOOL_OVERRIDES
            .map(|(field, value)| (field.to_owned(), value.to_owned()))
            .to_vec();
    }
    let Some(column) = usize::from(preset).checked_sub(6) else {
        return Vec::new();
    };
    TOOL_ROWS
        .map(|(field, values)| (field.to_owned(), values[column].to_owned()))
        .to_vec()
}

/// The row of `preset` with its [`tool_overrides`].
pub(crate) fn tool_row(preset: u8) -> &'static PresetParams {
    static ROWS: LazyLock<[PresetParams; 11]> = LazyLock::new(|| {
        core::array::from_fn(|preset| {
            let mut row = PRESETS[preset];
            for (field, value) in tool_overrides(preset as u8) {
                row.set(&field, &value).unwrap();
            }
            row
        })
    });
    &ROWS[usize::from(preset)]
}

pub(crate) fn encode_units(
    config: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> Vec<Vec<u8>> {
    let mut enc = Encoder::new(config.clone()).unwrap();
    let mut packets = Vec::new();
    for frame in frames {
        enc.send_frame(frame).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            packets.push(pkt.data);
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        packets.push(pkt.data);
    }
    packets
}

/// `planes` widened to `u16`, for tests that read both bit depths.
pub(crate) fn words<T: ReconSample>(planes: [impl AsRef<[T]>; 3]) -> [Vec<u16>; 3] {
    planes.map(|plane| {
        plane
            .as_ref()
            .iter()
            .map(|sample| sample.to_u16())
            .collect()
    })
}

impl SourceFrame {
    /// The [`words`] of the planes.
    pub(crate) fn samples(&self) -> [Vec<u16>; 3] {
        match self.planes() {
            SourcePlanes::Eight(planes) => words(planes.map(|(samples, _)| samples)),
            SourcePlanes::Ten(planes) => words(planes.map(|(samples, _)| samples)),
        }
    }
}

impl TileRecon {
    /// The frame of a tile that is the whole frame.
    pub(crate) fn freeze(self) -> ReconFrame {
        let backend = crate::simd_backend().unwrap();
        by_depth!(map self, tile => tile.freeze(backend).unwrap())
    }
}

impl ReconFrame {
    /// A tile with the samples of the whole frame.
    pub(crate) fn tile(&self) -> TileRecon {
        by_depth!(map self, frame => frame_workspace(Some(crate::test_simd_backend()), frame, &std::sync::Arc::default()).unwrap().1)
    }

    /// The [`words`] of the visible planes.
    pub(crate) fn samples(&self) -> [Vec<u16>; 3] {
        by_depth!(self, frame => words(visible_planes(frame)))
    }

    /// The frame of `width` columns with the packed visible planes `planes`.
    pub(crate) fn of_words(
        bit_depth: BitDepth,
        chroma: PixelFormat,
        width: usize,
        planes: [Vec<u16>; 3],
    ) -> Self {
        fn frame<T: ReconSample>(
            (bit_depth, chroma, width): (BitDepth, PixelFormat, usize),
            planes: [Vec<u16>; 3],
        ) -> DecodedFrame<T> {
            let typed = |sample| T::try_from_u16(sample).unwrap();
            let planes = planes.map(|plane| plane.into_iter().map(typed).collect());
            decoded_frame(bit_depth, chroma, width, planes)
        }
        by_depth!(map sample_type(bit_depth), () => frame((bit_depth, chroma, width), planes))
    }
}

impl SharedRecon {
    /// The [`words`] of the visible planes.
    pub(crate) fn samples(&self) -> [Vec<u16>; 3] {
        by_depth!(self, frame => words(visible_planes(frame)))
    }

    /// Whether both handles hold the same samples in the same type.
    pub(crate) fn same_frame(&self, other: &Self) -> bool {
        let pair = self.as_ref().zip(other.as_ref());
        by_depth!(pair.unwrap(), (a, b) => a.get() == b.get())
    }
}

/// Planes as the decoder's raw output: `u8` samples at 8 bits, little-endian
/// `u16` samples otherwise.
pub(crate) fn raw_bytes<'a>(
    rows: impl IntoIterator<Item = &'a [u16]>,
    bit_depth: BitDepth,
) -> Vec<u8> {
    let mut out = Vec::new();
    for row in rows {
        for &sample in row {
            match bit_depth {
                BitDepth::Eight => out.push(sample as u8),
                BitDepth::Ten => out.extend_from_slice(&sample.to_le_bytes()),
            }
        }
    }
    out
}

type LayeredRecons = BTreeMap<(u64, u8), Vec<u8>>;
type LayerAttempts = Vec<(u64, u8, u16)>;

/// Reads each coding of a frame that the encoder is about to commit, or to code again, with a
/// coder in the state before the frames that code with it.
pub(crate) type Tap =
    Box<dyn FnMut(&IntraFrameCoder, &SourceFrame, &GopFrame, u16, &CodedFrame) + Send>;

impl CodedFrame {
    pub(crate) fn header(&self) -> &FrameHeaderCore {
        let coded = self.reference.as_ref().map(|reference| &reference.0);
        let settled = self.settled.as_ref().map(|settled| settled.header());
        let header = coded.or(settled).or(self.tip_output.as_deref());
        header.expect("a coded frame has a header")
    }
}

/// Stands for the coding of frames in tests of the plan.
#[derive(Clone, Copy)]
pub(crate) struct FakeFrames {
    /// The index of the frame that fails.
    pub(crate) fail_at: Option<u64>,
}

impl FakeFrames {
    /// The frame index and qp as the frame's OBUs (after `0xd0` when the frame opens a unit)
    /// and a recon that is the source plus one.
    pub(crate) fn code(
        self,
        source: &SourceFrame,
        plan: &GopFrame,
        qp: u16,
    ) -> crate::error::Result<CodedFrame> {
        if self.fail_at == Some(plan.frame_index) {
            return Err(crate::Error::Unsupported { what: "test" });
        }
        let planes = source
            .samples()
            .map(|plane| plane.into_iter().map(|s| s + 1).collect());
        let recon = crate::encoder_syntax::ReconFrame::of_words(
            source.bit_depth(),
            crate::PixelFormat::Yuv420,
            source.plane_sizes()[0].width(),
            planes,
        );
        let mut temporal_unit = Vec::from_iter(plan.opens_temporal_unit.then_some(0xd0));
        temporal_unit.extend([plan.frame_index as u8, qp as u8]);
        Ok(CodedFrame {
            temporal_unit,
            recon: crate::encoder_syntax::SharedRecon::new(recon),
            frame_type: plan.frame_type,
            display_index: plan.display_index,
            reference: None,
            settled: None,
            tip_output: None,
            bru_inactive: None,
            bru_source: None,
            warp: None,
            intra_cells: None,
            trace: None,
            global_leaves: 0,
        })
    }

    pub(crate) fn show(
        slot: u32,
        order_hint: Option<u32>,
        flags: crate::gop::ShowExistingFlags,
    ) -> Vec<u8> {
        let mut unit = Vec::from_iter(flags.opens_temporal_unit.then_some(0xd0));
        unit.extend([0x5e, slot as u8]);
        unit.extend(order_hint.map(|hint| hint as u8));
        unit
    }
}

/// The encoder recon bytes keyed by `(display_index, mlayer_id)` and every
/// `(display_index, mlayer_id, qp)` coding attempt.
pub(crate) fn encode_layers_with_attempts(
    cfg: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> (Vec<Packet>, LayeredRecons, LayerAttempts) {
    let recons: Arc<Mutex<LayeredRecons>> = Arc::default();
    let attempts: Arc<Mutex<LayerAttempts>> = Arc::default();
    let (bit_depth, seen) = (cfg.bit_depth, (Arc::clone(&recons), Arc::clone(&attempts)));
    let encoder = Encoder::new(cfg.clone()).unwrap();
    let mut encoder = encoder.with_tap(Box::new(move |_, _, plan, qp, frame| {
        let (display_index, mlayer) = (plan.display_index, plan.mlayer.get());
        let recon = recon_bytes(frame, bit_depth);
        seen.0
            .lock()
            .unwrap()
            .insert((display_index, mlayer), recon);
        seen.1.lock().unwrap().push((display_index, mlayer, qp));
    }));
    let mut packets = Vec::new();
    for frame in frames {
        encoder.send_frame(frame).unwrap();
        while let Some(packet) = encoder.receive_packet().unwrap() {
            packets.push(packet);
        }
    }
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        packets.push(packet);
    }
    let layers = std::mem::take(&mut *recons.lock().unwrap());
    let attempts = std::mem::take(&mut *attempts.lock().unwrap());
    (packets, layers, attempts)
}

pub(crate) fn encode_layers(
    cfg: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> (Vec<Packet>, LayeredRecons) {
    let (packets, layers, _) = encode_layers_with_attempts(cfg, frames);
    (packets, layers)
}

pub(crate) fn encode_base_layer(
    cfg: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let (packets, layers) = encode_layers(cfg, frames);
    let units = packets.into_iter().map(|packet| packet.data).collect();
    let base = layers
        .into_iter()
        .filter_map(|((_, layer), bytes)| (layer == 0).then_some(bytes))
        .collect();
    (units, base)
}

/// Deterministic wave pattern source frame for encoder integration tests.
pub(crate) fn wave_pattern_source(cfg: &Config, index: u32, seed: u32) -> SourceFrame {
    let max = cfg.bit_depth.max_sample() as f64;
    let sizes = cfg.plane_sizes().unwrap();
    let shift = f64::from(index) * 3.0 + f64::from(seed) * 7.0;
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width() as f64, size.height() as f64);
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (x as f64, y as f64)))
            .map(|(x, y)| {
                let u = (x + shift) / w;
                let v = (y + shift * 0.5 + f64::from(seed)) / h;
                let wave = 0.5
                    + 0.25 * (u * core::f64::consts::TAU + plane as f64).sin()
                    + 0.15 * (v * (1.5 * core::f64::consts::TAU) + f64::from(index) * 0.2).cos();
                (wave.clamp(0.05, 0.95) * max).round() as u16
            })
            .collect()
    });
    SourceFrame::new(cfg, u64::from(index), planes).unwrap()
}

/// Rich moving test pattern so inter prediction, motion search, and all loop filters engage.
pub(crate) fn moving_frames(config: &Config, count: usize) -> Vec<SourceFrame> {
    let sizes = config.plane_sizes().unwrap();
    let max_val = u32::from(config.bit_depth.max_sample());
    let shift = config.bit_depth.bits() - 8;
    (0..count)
        .map(|f| {
            let mut planes: [Vec<u16>; 3] = Default::default();
            for (p, (out, &size)) in planes.iter_mut().zip(&sizes).enumerate() {
                let (w, h) = (size.width(), size.height());
                out.reserve(w * h);
                for y in 0..h {
                    for x in 0..w {
                        let sx = x.wrapping_add(f * 3) as u32;
                        let sy = y.wrapping_add(f * 2) as u32;
                        let wave =
                            ((sx * 7 + sy * 11 + (sx ^ sy) * 3 + (p as u32) * 37) % 220) + 16;
                        out.push(((wave << shift).min(max_val)) as u16);
                    }
                }
            }
            SourceFrame::new(config, f as u64, planes).unwrap()
        })
        .collect()
}

/// `count` frames of square cells of a ramp, of text in two colours or of
/// noise, in which the content stands still or pans. `seed` picks the side of
/// the cells, 8 to 64 luma samples, and their content; three of eight seeds
/// give every cell the same kind of content.
pub(crate) fn mixed_frames(config: &Config, count: usize, seed: u64) -> Vec<SourceFrame> {
    let hash = |of: [usize; 3]| {
        BuildHasherDefault::<DefaultHasher>::default().hash_one((seed, of)) as usize
    };
    let side = 8 << (seed / 8 % 4);
    let sizes = config.plane_sizes().unwrap();
    let max = usize::from(config.bit_depth.max_sample());
    let plane_of = |plane: usize, index: usize| {
        let Some(size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (width, height) = (size.width(), size.height());
        let step_x = sizes[0].width().div_ceil(width);
        let step_y = sizes[0].height().div_ceil(height);
        let sample = |at: usize| {
            let (x, y) = (at % width * step_x, at / width * step_y);
            let cell = hash([x / side, y / side, 0]);
            let pan = index * (cell / 3 % 4);
            let (x, y) = (x + pan, y + pan / 2);
            let level = match (seed % 8, cell % 3) {
                (0, _) | (3.., 0) => (x * 3 + y * 5 + plane * 60) % 256,
                (1, _) | (3.., 1) => {
                    let glyph = hash([hash([x / 8, y / 8, 1]) % 3, 0, 2]);
                    let ink = glyph >> (y % 8 * 8 + x % 8) & 1;
                    hash([plane, ink, 3]) % 256
                }
                _ => 96 + hash([x, y, plane + 4]) % 64,
            };
            (level * max / 255) as u16
        };
        (0..width * height).map(sample).collect()
    };
    (0..count)
        .map(|index| {
            let planes = core::array::from_fn(|plane| plane_of(plane, index));
            SourceFrame::new(config, index as u64, planes).unwrap()
        })
        .collect()
}

pub(crate) struct EncodedRun {
    pub(crate) units: Vec<Vec<u8>>,
    pub(crate) recons: Vec<Vec<u8>>,
    pub(crate) dims: Vec<(u32, u32)>,
}

/// Encodes `frames` with `IntraFrameCoder` directly in IPPP coding order so we capture
/// exact per-frame encoder reconstructions alongside the Annex B units.
pub(crate) fn encode_ippp_with_recon(
    config: &Config,
    frames: &[SourceFrame],
    qp: u16,
) -> EncodedRun {
    let mut coder = IntraFrameCoder::new(config).unwrap();
    let mut planner = GopPlanner::new(config.keyint, 1);
    let mut units = Vec::new();
    let mut recons = Vec::new();
    let mut dims = Vec::new();
    for (idx, frame) in frames.iter().enumerate() {
        let steps = planner.plan(1).unwrap();
        let &[GopStep::Code(mut plan)] = steps.as_slice() else {
            panic!("expected single IPPP code step");
        };
        let (width, height) = config
            .scheduled_dimensions(idx as u64)
            .unwrap_or((config.width, config.height));
        let resized;
        let coded_source = if (width, height) != (config.width, config.height) {
            let size = (width, height);
            resized = frame
                .resized_to(crate::simd_backend(), size, config)
                .unwrap();
            &resized
        } else {
            frame
        };
        let bridges = if config.bridge_frames {
            coder
                .emit_bridges(&mut plan, FrameSize::new(width, height), 0)
                .unwrap()
        } else {
            Vec::new()
        };
        let mut coded = coder.code_planned(coded_source, &plan, qp).unwrap();
        coder.commit(&mut coded).unwrap();
        recons.push(recon_bytes(&coded, config.bit_depth));
        units.push(if bridges.is_empty() {
            coded.temporal_unit
        } else {
            let mut unit = bridges;
            unit.extend(coded.temporal_unit);
            unit
        });
        dims.push((width, height));
    }
    EncodedRun {
        units,
        recons,
        dims,
    }
}

/// Builds a config with all in-loop filters (deblock, CDEF, CCSO, GDF, LR) enabled.
pub(crate) fn all_filters_config(
    width: u32,
    height: u32,
    bit_depth: BitDepth,
    chroma: PixelFormat,
    schedule: Vec<u8>,
) -> Config {
    let mut config = Config::new(width, height);
    config.bit_depth = bit_depth;
    config.chroma = chroma;
    config.preset = Preset::new(9).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp: 100 };
    config.resize_schedule = schedule;
    config.preset_overrides = tool_overrides(9);
    config.preset_overrides.extend([
        ("mini_gop_size".to_owned(), "1".to_owned()),
        ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
        ("loop_filter_search".to_owned(), "1".to_owned()),
        ("cdef_strengths".to_owned(), "2".to_owned()),
        ("ccso_candidates".to_owned(), "1".to_owned()),
        ("gdf_candidates".to_owned(), "1".to_owned()),
        ("lr_unit_sizes".to_owned(), "1".to_owned()),
        ("wiener_ns".to_owned(), "1".to_owned()),
        ("wiener_ns_chroma".to_owned(), "1".to_owned()),
        ("mv_prediction".to_owned(), "true".to_owned()),
        ("compound_candidates".to_owned(), "2".to_owned()),
        ("warp".to_owned(), "2".to_owned()),
    ]);
    config
}

pub(crate) fn check_resize_threads(base: &Config) -> Vec<u8> {
    let frames = moving_frames(base, 6);
    let encode = |threads: usize| {
        let mut cfg = base.clone();
        cfg.threads = ThreadCount::from(threads);
        encode_units(&cfg, frames.clone()).concat()
    };
    let stream = encode(1);
    for threads in [2, 8] {
        assert_eq!(
            stream,
            encode(threads),
            "1 vs {threads} threads must be byte-identical"
        );
    }
    stream
}

/// The stream of `frames`, after a check that 3 threads write the same bytes as
/// one and that every decoded picture has the hash of the encoder recon.
pub(crate) fn checked_stream(config: &Config, frames: &[SourceFrame]) -> Vec<u8> {
    let encode = |threads: usize| {
        let mut config = config.clone();
        config.threads = ThreadCount::from(threads);
        config.frame_metadata.decoded_frame_hash = Some(FrameHash::PerPlane);
        encode_units(&config, frames.iter().cloned()).concat()
    };
    let stream = encode(1);
    assert!(encode(3) == stream, "3 threads write other bytes than 1");
    let verified = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&verified);
    let decoder = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1)))
        .unwrap()
        .with_output_observer(move |picture| {
            assert_eq!(picture.frame_hash, Some(FrameHashCheck::Verified));
            seen.fetch_add(1, Ordering::Relaxed);
        });
    let options = DecodeOptions::default().with_verify_frame_hashes(true);
    decoder
        .decode_discard_reader(stream.as_slice(), options)
        .unwrap();
    assert_eq!(verified.load(Ordering::Relaxed), frames.len(), "pictures");
    stream
}

/// The raw splot-decode output of an Annex B stream.
pub(crate) fn decode(annexb: &[u8]) -> Vec<u8> {
    decode_with_options(annexb, &DecodeOptions::default())
}

pub(crate) fn decode_with_options(annexb: &[u8], options: &DecodeOptions) -> Vec<u8> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1))).unwrap();
    let mut out = Vec::new();
    ctx.decode_raw_bytes(annexb, *options, &mut out).unwrap();
    out
}

pub(crate) const fn codes_frame(obu_type: ObuType) -> bool {
    obu_type.is_tile_group() || obu_type.is_tip_frame() || obu_type.is_sef()
}

pub(crate) fn decode_local_op(units: &[u8], op_index: u8) -> Vec<u8> {
    let selection = OperatingPointSelection::Local {
        xlayer_id: ExtendedLayerId::from_bits(0),
        ops_id: 0,
        op_index,
    };
    let options = DecodeOptions::default().with_operating_point_selection(selection);
    decode_with_options(units, &options)
}

/// Display order follows packet timestamps. The last frame OBU gives the output layer.
pub(crate) fn output_tlayers(packets: &[Packet]) -> Vec<u8> {
    let mut by_pts: Vec<(u64, u8)> = packets
        .iter()
        .map(|packet| {
            let parsed = splot_core::annexb::parse_annex_b_obus_partial(&packet.data);
            assert!(parsed.error.is_none());
            let last = parsed
                .obus
                .iter()
                .rfind(|obu| codes_frame(obu.header.obu_type))
                .unwrap();
            (packet.pts, last.header.temporal_layer_id.get())
        })
        .collect();
    by_pts.sort_unstable();
    by_pts.into_iter().map(|(_, tlayer)| tlayer).collect()
}

pub(crate) fn frames_up_to(expected: &[u8], tlayers: &[u8], n: u8) -> Vec<u8> {
    let frame_bytes = expected.len() / tlayers.len();
    expected
        .chunks(frame_bytes)
        .zip(tlayers)
        .filter(|&(_, &tlayer)| tlayer <= n)
        .flat_map(|(frame, _)| frame.iter().copied())
        .collect()
}

/// Runs `check` on every case in order; `cargo test` already runs tests across
/// worker threads, so nested pools here would oversubscribe the machine.
pub(crate) fn each_case<T, R>(
    cases: impl IntoIterator<Item = T>,
    check: impl Fn(T) -> R,
) -> Vec<R> {
    cases.into_iter().map(check).collect()
}

/// Asserts that `decoded` equals `expected` and names the first mismatch.
pub(crate) fn assert_same_samples(decoded: &[u8], expected: &[u8], case: &str) {
    assert_eq!(decoded.len(), expected.len(), "{case}: output length");
    if let Some(at) = decoded.iter().zip(expected).position(|(a, b)| a != b) {
        panic!("{case}: first sample mismatch at byte {at}");
    }
}

fn avm_decoder_file(value: std::ffi::OsString) -> PathBuf {
    let path = PathBuf::from(value);
    assert!(
        path.is_file(),
        "SPLOT_AVM_DECODER={} is not a file",
        path.display()
    );
    path
}

fn required_avm_decoder_from(value: Option<std::ffi::OsString>) -> PathBuf {
    let Some(value) = value else {
        panic!("SPLOT_AVM_DECODER is not set; set it to the avmdec binary path");
    };
    avm_decoder_file(value)
}

/// The AVM decoder named by `SPLOT_AVM_DECODER`, if set, for tests that run
/// by default. A set path that is not a file fails the test.
pub(crate) fn avm_decoder() -> Option<PathBuf> {
    let Some(value) = std::env::var_os("SPLOT_AVM_DECODER") else {
        eprintln!("skip: SPLOT_AVM_DECODER is not set");
        return None;
    };
    Some(avm_decoder_file(value))
}

/// The AVM decoder named by `SPLOT_AVM_DECODER`, for ignored AVM tests.
/// Fails the test when the variable is unset or not a file.
pub(crate) fn required_avm_decoder() -> PathBuf {
    required_avm_decoder_from(std::env::var_os("SPLOT_AVM_DECODER"))
}

/// Decodes the Annex B frames `units` of a `width x height` stream with AVM
/// and returns its raw output; the IVF file holds one temporal unit per
/// record, each starting at a temporal delimiter.
pub(crate) fn avm_decode(
    avmdec: &Path,
    units: &[Vec<u8>],
    size: (u32, u32),
    bit_depth: BitDepth,
    name: &str,
) -> Vec<u8> {
    avm_decode_with_args(avmdec, units, size, bit_depth, name, &[])
}

/// Like [`avm_decode`], passing `extra_args` to `avmdec` (for example
/// `--select-local-ops=0,0,N`).
pub(crate) fn avm_decode_with_args(
    avmdec: &Path,
    units: &[Vec<u8>],
    size: (u32, u32),
    bit_depth: BitDepth,
    name: &str,
    extra_args: &[&str],
) -> Vec<u8> {
    let ivf = avm_ivf(units, size);
    run_avm(avmdec, name, "ivf", &ivf, Some(bit_depth), extra_args)
}

pub(crate) fn avm_decode_annexb(
    avmdec: &Path,
    annexb: &[u8],
    bit_depth: BitDepth,
    name: &str,
    extra_args: &[&str],
) -> Vec<u8> {
    run_avm(avmdec, name, "obu", annexb, Some(bit_depth), extra_args)
}

fn avm_ivf(units: &[Vec<u8>], (width, height): (u32, u32)) -> Vec<u8> {
    let delimiter = crate::headers::encode_temporal_delimiter_obu().unwrap();
    let records = || units.chunk_by(|_, next| !next.starts_with(&delimiter));
    let mut ivf = Vec::new();
    splot_core::ivf::write_ivf_header(
        &mut ivf,
        &splot_core::ivf::IvfHeader::new(
            *b"AV02",
            width as u16,
            height as u16,
            30,
            1,
            records().count() as u32,
        ),
    )
    .unwrap();
    for (pts, record) in records().enumerate() {
        let data = match record {
            [unit] => unit,
            _ => &record.concat(),
        };
        splot_core::ivf::write_ivf_frame(&mut ivf, pts as u64, data).unwrap();
    }
    ivf
}

fn run_avm(
    avmdec: &Path,
    name: &str,
    extension: &str,
    bytes: &[u8],
    bit_depth: Option<BitDepth>,
    extra_args: &[&str],
) -> Vec<u8> {
    let work = std::env::temp_dir().join(format!("splot-encode-avm-{}", std::process::id()));
    std::fs::create_dir_all(&work).unwrap();
    let input = work.join(format!("{name}.{extension}"));
    let output = work.join(format!("{name}.yuv"));
    std::fs::write(&input, bytes).unwrap();
    let mut command = Command::new(avmdec);
    command.arg(&input).arg("--rawvideo");
    if let Some(depth) = bit_depth {
        command.arg(format!("--output-bit-depth={}", depth.bits()));
    }
    let out = command
        .args(extra_args)
        .arg("-o")
        .arg(&output)
        .stdout(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "avmdec failed on {name} {extra_args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(&output).unwrap()
}

/// Decodes a variable-frame-size stream with AVM (`--rawvideo --output-bit-depth=N`,
/// never passing `-S`) and splits the raw output according to each frame's coded
/// `(width, height)` in display order.
pub(crate) fn avm_decode_variable_sizes(
    avmdec: &Path,
    units: &[Vec<u8>],
    max_size: (u32, u32),
    frame_sizes: &[(u32, u32)],
    chroma: splot_recon::PixelFormat,
    bit_depth: BitDepth,
    name: &str,
) -> Vec<Vec<u8>> {
    let raw = avm_decode(avmdec, units, max_size, bit_depth, name);
    let sample_bytes = match bit_depth {
        BitDepth::Eight => 1usize,
        BitDepth::Ten => 2usize,
    };
    let mut frames = Vec::with_capacity(frame_sizes.len());
    let mut offset = 0usize;
    for &(w, h) in frame_sizes {
        let luma = splot_recon::PlaneSize::new(w as usize, h as usize).unwrap();
        let luma_samples = luma.width() * luma.height();
        let chroma_samples = chroma
            .chroma_size(luma)
            .unwrap()
            .map_or(0, |c| 2 * c.width() * c.height());
        let frame_bytes = (luma_samples + chroma_samples) * sample_bytes;
        assert!(
            offset + frame_bytes <= raw.len(),
            "{name}: avmdec output too short ({} bytes, need {} for frame {w}x{h})",
            raw.len(),
            offset + frame_bytes
        );
        frames.push(raw[offset..offset + frame_bytes].to_vec());
        offset += frame_bytes;
    }
    assert_eq!(
        offset,
        raw.len(),
        "{name}: avmdec output length mismatch (consumed {offset}, total {})",
        raw.len()
    );
    frames
}

/// Output layout of one frame decoded by [`avm_decode_segments`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameLayout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) chroma: splot_recon::PixelFormat,
    pub(crate) bit_depth: BitDepth,
}

impl FrameLayout {
    pub(crate) fn byte_len(self) -> usize {
        let bytes_per_sample = match self.bit_depth {
            BitDepth::Eight => 1,
            BitDepth::Ten => 2,
        };
        let y = (self.width as usize) * (self.height as usize);
        let chroma = if self.chroma == splot_recon::PixelFormat::Monochrome {
            0
        } else {
            let cw = (self.width as usize).div_ceil(1 << self.chroma.subsampling_x());
            let ch = (self.height as usize).div_ceil(1 << self.chroma.subsampling_y());
            2 * cw * ch
        };
        (y + chroma) * bytes_per_sample
    }
}

/// Decodes a multi-segment Annex B stream with AVM (`--rawvideo`, without `-S`
/// or `--output-bit-depth`) and splits the concatenated raw output by each
/// frame's `(width, height, chroma, bit_depth)` layout.
pub(crate) fn avm_decode_segments(
    avmdec: &Path,
    units: &[Vec<u8>],
    frames: &[FrameLayout],
    name: &str,
) -> Vec<Vec<u8>> {
    assert!(!frames.is_empty(), "{name}: empty frame layout list");
    let ivf = avm_ivf(units, (frames[0].width, frames[0].height));
    let raw = run_avm(avmdec, name, "ivf", &ivf, None, &[]);
    let expected: usize = frames.iter().map(|f| f.byte_len()).sum();
    assert_eq!(
        raw.len(),
        expected,
        "{name}: avmdec raw output length {} != expected {}",
        raw.len(),
        expected
    );
    let mut cursor = 0;
    frames
        .iter()
        .map(|layout| {
            let len = layout.byte_len();
            let slice = raw[cursor..cursor + len].to_vec();
            cursor += len;
            slice
        })
        .collect()
}

/// An empty reference buffer for the key frames of `seq`.
pub(crate) fn refs_for(
    seq: &splot_core::headers::sequence::SequenceHeader,
) -> crate::encoder_syntax::EncoderReferences {
    crate::encoder_syntax::EncoderReferences::new(seq).unwrap()
}

/// A small deterministic generator (xorshift64*).
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) const fn new(seed: u64) -> Self {
        Self((seed << 1) | 1)
    }

    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }
}

/// The visible samples of the reconstruction of `coded` as raw output bytes.
pub(crate) fn recon_bytes(coded: &CodedFrame, bit_depth: BitDepth) -> Vec<u8> {
    raw_bytes(coded.recon.samples().iter().map(Vec::as_slice), bit_depth)
}

/// The frame of `width` columns with the packed visible planes `[y, u, v]`.
pub(crate) fn decoded_frame<T: ReconSample>(
    bit_depth: BitDepth,
    chroma: PixelFormat,
    width: usize,
    [y, u, v]: [Vec<T>; 3],
) -> DecodedFrame<T> {
    let luma = PlaneSize::new(width, y.len() / width).unwrap();
    let plane = |size: PlaneSize, samples: Vec<T>| {
        let rect = PlaneRect::new(0, 0, size.width(), size.height()).unwrap();
        Plane::from_vec(size, size.width(), rect, samples).unwrap()
    };
    let size = chroma.chroma_size(luma).unwrap();
    let [u, v] = [u, v].map(|samples| size.map(|size| plane(size, samples)));
    let rect = PlaneRect::new(0, 0, luma.width(), luma.height()).unwrap();
    let info = DecodedFrameInfo::new(OutputIndex::new(0), bit_depth, chroma, luma, rect).unwrap();
    let planes = FramePlanes::new(plane(luma, y), u, v);
    DecodedFrame::try_new(crate::test_simd_backend(), info, planes).unwrap()
}

/// Parses the OBU header and [`FrameHeaderCore`] for every coded tile-group or
/// bridge frame in an Annex B stream while tracking DPB reference state.
pub(crate) fn coded_frame_headers(annexb: &[u8]) -> Vec<(ObuHeader, FrameHeaderCore)> {
    let parsed = parse_annex_b_obus_partial(annexb);
    assert!(parsed.error.is_none(), "parse error: {:?}", parsed.error);
    let mut seq = None;
    let mut refs = ReferenceHeaderState::empty(8);
    let mut out = Vec::new();
    for obu in parsed.obus {
        if obu.header.obu_type == ObuType::SequenceHeader {
            let mut r = BitReader::new(obu.payload, obu.payload_offset());
            let parsed_seq = parse_sequence_header(&mut r).unwrap();
            if seq.is_none() {
                refs = ReferenceHeaderState::empty(usize::from(parsed_seq.inter.num_ref_frames));
            }
            seq = Some(parsed_seq);
            continue;
        }
        let is_bridge = obu.header.obu_type == ObuType::BridgeFrame;
        if !obu.header.obu_type.is_tile_group() && !is_bridge {
            continue;
        }
        let active_sequence = seq.as_ref().expect("sequence header before frame");
        let mut r = BitReader::new(obu.payload, obu.payload_offset());
        if !is_bridge {
            assert!(
                r.read_flag().unwrap(),
                "single tile group carries is_first_tile_group = 1"
            );
        }
        let is_clk = obu.header.obu_type == ObuType::ClosedLoopKey;
        let core = parse_frame_header_core(
            &mut r,
            &FrameHeaderParseInput {
                obu_type: obu.header.obu_type,
                obu_mlayer_id: obu.header.embedded_layer_id,
                obu_tlayer_id: obu.header.temporal_layer_id,
                first_picture_in_tu: obu.header.embedded_layer_id.get() == 0,
                active_sequence: Some(active_sequence),
                mfh_record: None,
                reference_state: Some(&refs),
            },
        )
        .unwrap();
        if is_clk {
            refs.clk_reset(usize::from(active_sequence.inter.num_ref_frames));
        }
        let facts = RefSlotFacts::from_header(
            &core,
            active_sequence,
            obu.header.embedded_layer_id,
            obu.header.temporal_layer_id,
            Some(&refs),
        )
        .unwrap();
        refs.apply_refresh(core.refresh_frame_flags.unwrap(), is_clk, facts);
        out.push((obu.header, core));
    }
    out
}

/// Encodes `frames` with `config` under a `CommittedBlocks` decision trace and
/// counts committed blocks matching `predicate`.
pub(crate) fn count_committed_blocks(
    config: &Config,
    frames: impl IntoIterator<Item = crate::SourceFrame>,
    range: core::ops::Range<u64>,
    mut predicate: impl FnMut(&crate::trace::LeafPrediction) -> bool,
) -> usize {
    let mut encoder = crate::Encoder::new(config.clone()).unwrap();
    encoder.start_decision_trace(
        crate::trace::DecisionTraceRequest::new(range, usize::MAX, usize::MAX)
            .with_kind(crate::trace::DecisionKind::CommittedBlocks),
    );
    for frame in frames {
        encoder.send_frame(frame).unwrap();
    }
    encoder.flush().unwrap();
    while encoder.receive_packet().unwrap().is_some() {}
    encoder
        .take_decision_trace()
        .unwrap()
        .events
        .into_iter()
        .filter(|ev| {
            matches!(
                ev,
                crate::trace::DecisionEvent::Committed(node)
                    if matches!(
                        node.data,
                        crate::trace::CommittedData::Block(leaf) if predicate(&leaf.prediction)
                    )
            )
        })
        .count()
}

#[test]
#[should_panic(expected = "SPLOT_AVM_DECODER is not set")]
fn required_avm_decoder_panics_when_unset() {
    let _ = required_avm_decoder_from(None);
}

#[test]
#[should_panic(expected = "is not a file")]
fn required_avm_decoder_panics_when_not_a_file() {
    let _ = required_avm_decoder_from(Some(std::env::temp_dir().into_os_string()));
}

#[test]
fn required_avm_decoder_returns_existing_file() {
    let exe = std::env::current_exe().unwrap();
    assert_eq!(required_avm_decoder_from(Some(exe.clone().into())), exe);
}
