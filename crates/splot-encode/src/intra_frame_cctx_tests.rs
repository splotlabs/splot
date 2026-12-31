// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter and IntraBC cross-chroma transform (CCTX) integration, DDT,
//! `EobPolicy`, `FastZeroCache`, and AVM parity tests.

use super::large_inter::{in_first_inter_frame, single};
use super::mvpred::top_left;
use super::*;
use crate::encoder_syntax::{IntraModes, IntrabcModes};
use crate::preset::PresetParams;
use crate::rd::coeff_rate::{EobPolicy, RateSink, RowCaches};
use crate::tile_writer::Walk;
use splot_decode::codec_shared::tile_payload::general_intra_residual::cctx::cctx_pair_residuals_with;
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    CoeffBlock, LumaCoeffBlock, TransformTool,
};

fn cctx_inter_preset(base: u8, inter_ddt: bool) -> &'static PresetParams {
    let mut preset = *crate::test_support::tool_row(base);
    preset.cctx = true;
    preset.cctx_candidates = 6;
    preset.inter_ddt = inter_ddt;
    preset.sdp = false;
    preset.max_block_log2 = 6;
    preset.validate().unwrap();
    Box::leak(Box::new(preset))
}

#[test]
fn cctx_type_costs_and_quant_eob_policy_match_syntax_rules() {
    let mut cfg = config(64, 64, BitDepth::Eight, 6, 90);
    cfg.chroma = PixelFormat::Yuv444;
    let params = cctx_inter_preset(6, false);
    let coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
    let plan = crate::gop::plan(0, cfg.keyint);
    let tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        90,
    );
    let filters = FrameFilterParams::default();
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            90,
            &filters,
            tools,
        )
        .unwrap();
    let mut syntax =
        IntraTileSyntax::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    let c32 = top_left(&syntax, root, 32);
    let c16 = top_left(&syntax, root, 16);
    let leaf16 = syntax.leaf(c16).unwrap();
    let blocks = syntax.plan_leaf(&leaf16, IntraModes::DC).unwrap();
    let u16 = blocks.iter().find(|tx| tx.plane == 1).copied().unwrap();

    let costs = syntax.cctx_type_costs().unwrap();
    for (sym, &got) in costs.iter().enumerate() {
        let mut sink = RateSink::frozen();
        syntax
            .code_cctx_type(
                &TransformBlock {
                    cctx: sym as u8,
                    ..u16
                },
                2,
                |cdf, v| crate::tile_writer::coeffs::write_symbol(&mut sink, cdf, v),
            )
            .unwrap();
        assert_eq!(got, sink.bits.0 as u32);
    }

    let mut cache = RowCaches::default();
    for cctx in [0u8, 3] {
        assert_eq!(
            syntax
                .quant_eob_policy(&TransformBlock { cctx, ..u16 }, &mut cache)
                .unwrap(),
            EobPolicy::UNCONSTRAINED
        );
    }

    let leaf32 = syntax.leaf(c32).unwrap();
    let blocks32 = syntax.plan_leaf(&leaf32, IntraModes::DC).unwrap();
    let u32 = blocks32.iter().find(|tx| tx.plane == 1).copied().unwrap();
    assert_eq!(
        syntax
            .quant_eob_policy(&TransformBlock { cctx: 3, ..u32 }, &mut cache)
            .unwrap(),
        EobPolicy::UNCONSTRAINED
    );

    drop(coder);
    in_first_inter_frame(
        &cfg,
        cctx_inter_preset(6, false),
        |inter_syntax, inter_root, _| {
            let leaf = inter_syntax.leaf(top_left(inter_syntax, inter_root, 16))?;
            let iblocks = inter_syntax
                .plan_inter_leaf(&leaf, single(InterMode::Global, MotionVector::default()))?;
            let iu = iblocks.iter().find(|tx| tx.plane == 1).copied().unwrap();
            let mut inter_cache = RowCaches::default();
            assert_eq!(
                inter_syntax
                    .quant_eob_policy(&TransformBlock { cctx: 2, ..iu }, &mut inter_cache)?,
                EobPolicy::UNCONSTRAINED
            );
            Ok(())
        },
    );
}

struct ForcedInterCctx<'a, 'b> {
    inner: &'a mut SourceResidualCoder<'b>,
    luma_type: TxType,
    u_eob_one: bool,
    v_zero: bool,
    saw_ddt: bool,
}

impl ResidualCoder for ForcedInterCctx<'_, '_> {
    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        self.inner.code(syntax, tx)
    }

    fn code_luma_into(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        _tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, Ist, u8), TileWriterError> {
        let (lw, lh) = tx_log2(tx.tx_size)?;
        let len = 1usize << (lw.min(5) + lh.min(5));
        out.clear();
        out.resize(len, 0);
        out[0] = 6;
        out[1] = 2;
        Ok((self.luma_type, Ist::OFF, 0))
    }

    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        self.saw_ddt = syntax.uses_ddt();
        let (lw, lh) = tx_log2(u.tx_size)?;
        let len = 1usize << (lw.min(5) + lh.min(5));
        let mut u_levels = vec![0i32; len];
        u_levels[0] = 8;
        if !self.u_eob_one {
            u_levels[1] = -4;
        }
        let v_levels = if self.v_zero {
            Vec::new()
        } else {
            let mut lvls = vec![0i32; len];
            lvls[0] = 3;
            lvls
        };
        Ok([
            TransformDecision {
                tx_type: u.tx_type,
                ist: Ist::OFF,
                cctx: 2,
                levels: u_levels,
            },
            TransformDecision {
                tx_type: v.tx_type,
                ist: Ist::OFF,
                cctx: 0,
                levels: v_levels,
            },
        ])
    }
}

#[test]
fn inter_cctx_ddt_v_eob_zero_and_fast_zero_skip_rd() {
    let cfg = config(136, 136, BitDepth::Ten, 6, 90);
    in_first_inter_frame(
        &cfg,
        cctx_inter_preset(6, true),
        |syntax, root, residual| {
            let leaf = syntax.leaf(top_left(syntax, root, 16))?;
            let pred = single(InterMode::Global, MotionVector::default());
            let choice = LeafChoice::inter(pred);
            let mut forced = ForcedInterCctx {
                inner: residual,
                luma_type: TxType::AdstAdst,
                u_eob_one: false,
                v_zero: true,
                saw_ddt: false,
            };
            let mut sink = RateSink::adapting();
            let blocks =
                Walk::trial(syntax, &mut sink).write_leaf(&leaf, choice, &mut forced, 0..3)?;
            assert!(forced.saw_ddt);
            let u = blocks.iter().find(|tx| tx.plane == 1).copied().unwrap();
            let v = blocks.iter().find(|tx| tx.plane == 2).copied().unwrap();
            assert_eq!(u.tx_type, TxType::AdstAdst);
            assert_eq!(v.tx_type, TxType::AdstAdst);
            assert_eq!(u.cctx, 2);

            let mut re_blocks = syntax.plan_inter_leaf(&leaf, pred)?;
            assert!(syntax.uses_ddt());
            for b in &mut re_blocks {
                if b.plane > 0 {
                    b.tx_type = TxType::AdstAdst;
                    if b.plane == 1 {
                        b.cctx = 2;
                    }
                }
            }
            let u = re_blocks.iter().find(|tx| tx.plane == 1).copied().unwrap();
            let v = re_blocks.iter().find(|tx| tx.plane == 2).copied().unwrap();
            let scan_y = crate::encoder_syntax::coefficient_scan(&re_blocks[0])?;
            let scan_u = crate::encoder_syntax::coefficient_scan(&u)?;
            let mut u_levels = vec![0i32; 64];
            u_levels[usize::from(scan_u[0])] = 8;
            u_levels[usize::from(scan_u[1])] = -4;
            let ddt_res = syntax.cctx_residuals([&u, &v], [&u_levels, &[]])?;
            let u_blk = LumaCoeffBlock {
                eob: 2,
                quant_start: 0,
                quant_len: 2,
                zero_tail: 62,
                tool: TransformTool::Cctx(u.cctx),
                ..LumaCoeffBlock::empty(u.tx_type as usize, false)
            };
            let v_blk = LumaCoeffBlock::empty(v.tx_type as usize, false);
            let non_ddt_res = cctx_pair_residuals_with(
                syntax.samples.backend(),
                [
                    CoeffBlock::new(&u_blk, &u_levels).unwrap(),
                    CoeffBlock::new(&v_blk, &[]).unwrap(),
                ],
                90,
                tx_log2(u.tx_size)?,
                u.cctx.into(),
                false,
                BitDepth::Ten,
            )
            .unwrap();
            assert_ne!(ddt_res, non_ddt_res);

            residual.fast_zero_cache.configure(true, false);
            let mut y_levels = vec![0i32; 256];
            y_levels[usize::from(scan_y[0])] = 6;
            y_levels[usize::from(scan_y[1])] = 2;
            let skip_eval = residual.inter_leaf_skip_rd(
                syntax,
                &leaf,
                choice.tx_partition,
                &re_blocks,
                &[y_levels, u_levels, Vec::new()],
                &[2, 2, 0],
            )?;
            assert!(!skip_eval);
            Ok(())
        },
    );
}

#[test]
fn intrabc_eob_one_cctx_round_trips() {
    let mut cfg = config(128, 64, BitDepth::Eight, 9, 100);
    cfg.chroma = PixelFormat::Yuv420;
    let mut preset = *cctx_inter_preset(9, true);
    preset.palette = true;
    preset.integer_mv = true;
    preset.intrabc_local = true;
    preset.validate().unwrap();
    let params: &'static PresetParams = Box::leak(Box::new(preset));
    let coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
    let frame = color_screen_frame(&cfg, 0);
    let plan = crate::gop::plan(0, cfg.keyint);
    let mut tools = crate::gop::frame_tools(
        (&coder.preset, crate::preset::PresetContext::default()),
        &coder.tiles,
        100,
    );
    tools.0.allow_intrabc = true;
    let filters = FrameFilterParams::default();
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            100,
            &filters,
            tools,
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let padded = install_source(writer.syntax_mut(), &frame, cfg.chroma);
    let lambda = Lambda::from_qindex(100, cfg.bit_depth).unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        100,
        cfg.bit_depth,
        &coder.preset,
        lambda,
    );
    residual.context = coder.preset_context(&plan, 100);
    let mut forced = ForcedInterCctx {
        inner: &mut residual,
        luma_type: TxType::DctDct,
        u_eob_one: true,
        v_zero: true,
        saw_ddt: false,
    };
    writer
        .write_superblock(
            &SuperblockDecision {
                tree: PartitionTree::Leaf(LeafChoice::largest(IntraModes::DC)),
                segment: None,
                bru_mode: None,
            },
            &mut forced,
        )
        .unwrap();
    let sb1_tree = PartitionTree::Split {
        kind: Partition::Vert,
        children: vec![
            LeafChoice::intrabc(IntrabcModes {
                bv: MotionVector { row: 0, col: -512 },
                drl: 0,
                morph: false,
            }),
            LeafChoice::largest(IntraModes::DC),
        ]
        .into_iter()
        .map(PartitionTree::Leaf)
        .collect(),
    };
    writer
        .write_superblock(
            &SuperblockDecision {
                tree: sb1_tree,
                segment: None,
                bru_mode: None,
            },
            &mut forced,
        )
        .unwrap();
    assert!(!forced.saw_ddt);
    let (tile, recon) = writer.finish().unwrap();
    let unit = plan
        .temporal_unit(
            &coder.sequence,
            &coder.state.references,
            (100, &filters, tools),
            &core,
            (&[&tile], 1),
            (&[], &[], ExtendedLayerId::BASE),
        )
        .unwrap();
    let expected = raw_bytes(recon.samples().iter().map(Vec::as_slice), cfg.bit_depth);
    assert_same_samples(&decode(&unit), &expected, "intrabc_eob_one_cctx");
}

fn color_screen_frame(cfg: &Config, index: u32) -> SourceFrame {
    let max = u32::from(cfg.bit_depth.max_sample());
    let sizes = cfg.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        (0..size.height() as u32)
            .flat_map(|y| (0..size.width() as u32).map(move |x| (x, y)))
            .map(|(x, y)| {
                let (cx, cy) = ((x + 2 * index) % 12, (y + index) % 8);
                let fg = (cx * 5 + cy * cy * 3 + cx * cy) % 7 < 3;
                if plane == 0 {
                    if fg { max / 8 } else { max * 7 / 8 }
                } else if fg {
                    max / 2 + max / 4
                } else {
                    max / 2 - max / 8
                }
            })
            .map(|v| v as u16)
            .collect()
    });
    SourceFrame::new(cfg, u64::from(index), planes).unwrap()
}

fn encode_cctx_inter_and_intrabc(
    preset: u8,
    chroma: PixelFormat,
    bit_depth: BitDepth,
    screen: bool,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut cfg = config(128, 64, bit_depth, preset, 90);
    cfg.chroma = chroma;
    cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    cfg.threads = splot_parallel::ThreadCount::from(1);
    let mut p = *crate::test_support::tool_row(preset);
    p.cctx = true;
    p.cctx_candidates = 6;
    p.inter_ddt = true;
    if screen {
        p.palette = true;
        p.integer_mv = true;
        p.intrabc_local = true;
        p.intrabc_inter = true;
        p.sdp = false;
    }
    p.validate().unwrap();
    let params: &'static PresetParams = Box::leak(Box::new(p));
    let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
    let frames: Vec<SourceFrame> = (0..4)
        .map(|i| {
            if screen {
                color_screen_frame(&cfg, i)
            } else {
                synthetic_frame(&cfg, 200 + i)
            }
        })
        .collect();
    let mut units = Vec::with_capacity(frames.len());
    let mut recons = Vec::new();
    for (idx, frame) in frames.iter().enumerate() {
        let plan = crate::gop::plan(idx as u64, cfg.keyint);
        let coded = coder.encode_frame(frame, &plan, 90).unwrap();
        recons.extend_from_slice(&recon_bytes(&coded, bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recons)
}

#[test]
fn inter_and_intrabc_cctx_streams_decode_across_formats_and_ddt() {
    for (preset, chroma, bit_depth, screen) in [
        (6, PixelFormat::Yuv420, BitDepth::Eight, false),
        (8, PixelFormat::Yuv422, BitDepth::Ten, false),
        (9, PixelFormat::Yuv444, BitDepth::Eight, false),
        (9, PixelFormat::Yuv420, BitDepth::Ten, true),
    ] {
        crate::mode_decision::CCTX_RECORDED.set(0);
        let (units, recons) = encode_cctx_inter_and_intrabc(preset, chroma, bit_depth, screen);
        assert!(
            crate::mode_decision::CCTX_RECORDED.get() > 0,
            "p{preset} {chroma:?} {bit_depth:?} screen={screen}: no CCTX pairs coded"
        );
        assert_same_samples(
            &decode(&units.concat()),
            &recons,
            &format!("p{preset}_{chroma:?}_{bit_depth:?}_screen_{screen}"),
        );
    }
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_inter_and_intrabc_cctx_like_splot() {
    let avmdec = required_avm_decoder();
    for (preset, chroma, bit_depth, screen) in [
        (6, PixelFormat::Yuv420, BitDepth::Eight, false),
        (8, PixelFormat::Yuv422, BitDepth::Ten, false),
        (9, PixelFormat::Yuv444, BitDepth::Eight, false),
        (9, PixelFormat::Yuv420, BitDepth::Ten, true),
    ] {
        crate::mode_decision::CCTX_RECORDED.set(0);
        let (units, _) = encode_cctx_inter_and_intrabc(preset, chroma, bit_depth, screen);
        assert!(
            crate::mode_decision::CCTX_RECORDED.get() > 0,
            "p{preset} {chroma:?} {bit_depth:?} screen={screen}: no CCTX pairs coded"
        );
        let name = format!("inter_cctx_p{preset}_{chroma:?}_{bit_depth:?}_screen_{screen}");
        let avm = avm_decode(&avmdec, &units, (128, 64), bit_depth, &name);
        assert_same_samples(&avm, &decode(&units.concat()), &name);
    }
}

fn encode_multi_tool_cctx(
    chroma: PixelFormat,
    bit_depth: BitDepth,
    preset: u8,
    qp: u16,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut cfg = config(64, 48, bit_depth, preset, qp);
    cfg.chroma = chroma;
    cfg.keyint = core::num::NonZeroU32::new(2).unwrap();
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    let mut p = *crate::test_support::tool_row(preset);
    p.cctx = true;
    p.cctx_candidates = if preset <= 3 { 4 } else { 3 };
    p.mhccp = true;
    p.cfl_filter = true;
    p.extended_sdp = 2;
    p.quant_matrices = 2;
    p.inter_ddt = true;
    if qp == 0 {
        p.tcq = crate::preset::Levels::all(false);
        p.quant_matrices = 0;
    }
    p.validate().unwrap();
    let params: &'static PresetParams = Box::leak(Box::new(p));
    let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
    let mut units = Vec::new();
    let mut recons = Vec::new();
    for index in 0..3u32 {
        let plan = crate::gop::plan(u64::from(index), cfg.keyint);
        let coded = coder
            .encode_frame(&synthetic_frame(&cfg, 300 + index), &plan, qp)
            .unwrap();
        recons.extend_from_slice(&recon_bytes(&coded, bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recons)
}

#[test]
fn cctx_stage_search_respects_tools_formats_and_thread_determinism() {
    for (chroma, bit_depth, preset, qp) in [
        (PixelFormat::Yuv420, BitDepth::Eight, 3, 70),
        (PixelFormat::Yuv422, BitDepth::Ten, 6, 80),
        (PixelFormat::Yuv444, BitDepth::Eight, 6, 90),
        (PixelFormat::Monochrome, BitDepth::Eight, 6, 80),
        (PixelFormat::Yuv420, BitDepth::Eight, 6, 0),
    ] {
        crate::mode_decision::CCTX_RECORDED.set(0);
        let (units, recon) = encode_multi_tool_cctx(chroma, bit_depth, preset, qp, 1);
        assert_eq!(
            crate::mode_decision::CCTX_RECORDED.get() == 0,
            chroma == PixelFormat::Monochrome || qp == 0,
            "{chroma:?} qp={qp}"
        );
        let stream = units.concat();
        assert_same_samples(
            &decode(&stream),
            &recon,
            &format!("multi_{chroma:?}_{bit_depth:?}_p{preset}_qp{qp}"),
        );
        for threads in [2, 8] {
            let (par_units, par_recon) =
                encode_multi_tool_cctx(chroma, bit_depth, preset, qp, threads);
            assert_eq!(par_units.concat(), stream, "threads={threads}");
            assert_eq!(par_recon, recon, "recon threads={threads}");
        }
    }
}

#[test]
fn cctx_mode_trial_propagates_across_follow() {
    let cfg = config(64, 64, BitDepth::Eight, 6, 80);
    let sub = (cfg.chroma.subsampling_x(), cfg.chroma.subsampling_y());
    let lambda = Lambda::from_qindex(80, cfg.bit_depth).unwrap();
    let mut base = SourceResidualCoder::new(sub, 80, cfg.bit_depth, &PRESETS[6], lambda);
    let mut worker = SourceResidualCoder::new(sub, 80, cfg.bit_depth, &PRESETS[6], lambda);
    base.cctx_mode_trial = true;
    worker.follow(&base);
    assert!(worker.cctx_mode_trial);
    base.cctx_mode_trial = false;
    worker.follow(&base);
    assert!(!worker.cctx_mode_trial);
    let mut plain = Config::new(64, 64);
    plain.preset = crate::Preset::new(6).unwrap();
    plain.content_class = crate::ContentClass::Auto;
    assert_eq!(
        plain
            .resolve()
            .unwrap()
            .screen
            .unwrap()
            .params
            .cctx_candidates,
        crate::preset::SCREEN_PRESETS[6].cctx_candidates
    );
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cctx_multi_tool_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, preset, qp) in [
        (PixelFormat::Yuv422, BitDepth::Ten, 6, 80),
        (PixelFormat::Yuv444, BitDepth::Eight, 6, 90),
    ] {
        let (units, _) = encode_multi_tool_cctx(chroma, bit_depth, preset, qp, 1);
        let name = format!("avm_multi_{chroma:?}_{bit_depth:?}");
        let avm = avm_decode(&avmdec, &units, (64, 48), bit_depth, &name);
        assert_same_samples(&avm, &decode(&units.concat()), &name);
    }
}
