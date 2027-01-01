// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Extended SDP (§ 5.20.3.1 `region_type`): `INTRA_REGION` nodes of inter
//! frames in coded streams.

use super::*;
use crate::encoder_syntax::{EncoderSyntaxError, IntraTileSyntax};
use crate::preset::PresetContext;

/// The qindex of every frame, where each format chooses regions.
const QP: u16 = 120;

/// The chroma formats with chroma planes, which extended SDP needs.
const FORMATS: [PixelFormat; 3] = [
    PixelFormat::Yuv420,
    PixelFormat::Yuv422,
    PixelFormat::Yuv444,
];

/// Frame `index` of a pan whose inter frames show a new object: either white
/// noise or an occluded two-band block unpredicted by the panning reference.
fn object_frame_kind(config: &Config, index: u32, banded: bool) -> SourceFrame {
    let frame = panning_frame(config, index);
    if index == 0 {
        return frame;
    }
    let mut planes = frame.samples();
    let max = config.bit_depth.max_sample();
    let (y0, y1) = if banded { (32, 64) } else { (24, 56) };
    for (plane, samples) in planes.iter_mut().enumerate() {
        let (sx, sy) = match plane {
            0 => (0, 0),
            _ => (config.chroma.subsampling_x(), config.chroma.subsampling_y()),
        };
        let width = (config.width as usize + (1 << sx) - 1) >> sx;
        for y in (y0 >> sy)..(y1 >> sy) {
            for x in (32 >> sx)..(64 >> sx) {
                samples[y * width + x] = if banded {
                    if plane == 0 {
                        if y < 48 { 20 } else { max - 20 }
                    } else {
                        128
                    }
                } else {
                    let hash = (x * 0x9E37 + y * 0x85EB + index as usize * 0x2C1B) as u32;
                    ((hash.wrapping_mul(0x2545_F491) >> 20) as u16) % (max + 1)
                };
            }
        }
    }
    SourceFrame::new(config, frame.pts(), planes).unwrap()
}

fn object_frame(config: &Config, index: u32) -> SourceFrame {
    object_frame_kind(config, index, false)
}

/// A key frame and two inter frames of [`object_frame`] at `extended_sdp`
/// `level` in `chroma` on `threads` threads: the units, the encoder recon,
/// and the `INTRA_REGION` nodes the final pass coded.
fn region_stream_with(
    level: u8,
    chroma: PixelFormat,
    threads: usize,
    fast_md: u8,
    static_frame: bool,
) -> (Vec<u8>, Vec<u8>, usize) {
    let mut config = config(96, 80, BitDepth::Eight, 6, QP);
    config.chroma = chroma;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let base = crate::test_support::tool_row(config.preset.get());
    let preset = PresetParams {
        sdp: true,
        extended_sdp: level,
        fast_md: Levels::all(fast_md),
        fast_partition: Levels::all(if fast_md >= 2 {
            4
        } else {
            base.fast_partition.at(PresetContext::default())
        }),
        ..*base
    };
    let mut coder = IntraFrameCoder::with_preset(&config, &preset).unwrap();
    assert_eq!(coder.sequence.partition.enable_extended_sdp, level > 0);
    crate::tile_writer::CODED_REGIONS.set(0);
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for index in 0..3 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let source = if static_frame {
            object_frame(&config, 0)
        } else {
            object_frame_kind(&config, index, fast_md >= 2)
        };
        let coded = coder.encode_frame(&source, &plan, QP).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (
        units.concat(),
        recon,
        crate::tile_writer::CODED_REGIONS.get(),
    )
}

fn region_stream(level: u8, chroma: PixelFormat, threads: usize) -> (Vec<u8>, Vec<u8>, usize) {
    region_stream_with(level, chroma, threads, 0, false)
}

/// At `extended_sdp` 2 the inter frames code `INTRA_REGION` nodes over the
/// new object in 4:2:0, 4:2:2 and 4:4:4, and at 1 in some format (4:2:0
/// forces inter on the small shared leaves, so no shared subtree there is
/// intra only); the streams decode to the encoder recon and code the same
/// bytes on any thread count. At 0 the search finds no region.
#[test]
fn extended_sdp_regions_decode_on_any_thread_count() {
    let cases = [0, 1, 2]
        .into_iter()
        .flat_map(|level| FORMATS.map(|chroma| (level, chroma)));
    let found = each_case(cases, |(level, chroma)| {
        let case = format!("level {level} {chroma:?}");
        let (one, expected, found) = region_stream(level, chroma, 1);
        assert!(
            level == 1 || (found > 0) == (level == 2),
            "{case}: {found} regions"
        );
        assert_same_samples(&decode(&one), &expected, &case);
        if level == 2 && chroma == PixelFormat::Yuv420 {
            assert!(region_stream(level, chroma, 2).0 == one, "{case} 2");
        }
        (level, found)
    });
    let level_1: usize = found
        .iter()
        .filter(|(level, _)| *level == 1)
        .map(|(_, n)| n)
        .sum();
    assert!(level_1 > 0, "level 1 found no region");
}

/// The facade codes `region_type` only where § 5.20.3.1 reads one: not at
/// the superblock root, not after `NONE` or `SPLIT` (`PARTITION_SPLIT` is 9,
/// above `PARTITION_HORZ_4A`), not inside a region. An
/// `INTRA_REGION` node has `LUMA_PART` children and one `CHROMA_PART` block
/// of its own size.
#[test]
fn the_facade_codes_region_type_where_the_decoder_reads_it() {
    let config = config(96, 80, BitDepth::Eight, 6, QP);
    let preset = PresetParams {
        sdp: true,
        extended_sdp: 2,
        ..*crate::test_support::tool_row(config.preset.get())
    };
    let mut coder = IntraFrameCoder::with_preset(&config, &preset).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    coder
        .encode_frame(&object_frame(&config, 0), &key, QP)
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let tools =
        crate::gop::frame_tools((&coder.preset, PresetContext::default()), &coder.tiles, 90);
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            90,
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let mut syntax =
        IntraTileSyntax::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let mut sink = crate::rd::coeff_rate::RateSink::adapting();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    assert!(!syntax.codes_region_type(root, Partition::Split).unwrap());
    assert!(matches!(
        syntax.write_region_type(root, Partition::Split, true, &mut sink),
        Err(EncoderSyntaxError::Unsupported(_))
    ));
    syntax
        .write_partition(root, Partition::Split, &mut sink)
        .unwrap();
    let node = syntax.children(root, Partition::Split).unwrap()[0];
    assert!(!syntax.codes_region_type(node, Partition::None).unwrap());
    assert!(!syntax.codes_region_type(node, Partition::Split).unwrap());
    assert!(syntax.codes_region_type(node, Partition::Horz).unwrap());
    syntax
        .write_partition(node, Partition::Horz, &mut sink)
        .unwrap();
    syntax
        .write_region_type(node, Partition::Horz, true, &mut sink)
        .unwrap();
    assert!(sink.bits > crate::rd::Bits(0));
    let (luma, chroma) = syntax.region_children(node, Partition::Horz).unwrap();
    assert_eq!(luma.len(), 2);
    assert!(chroma.is_chroma_part() && luma.iter().all(|child| !child.is_chroma_part()));
    assert_eq!(chroma.dimensions().unwrap(), node.dimensions().unwrap());
    assert!(!syntax.codes_region_type(luma[0], Partition::Split).unwrap());
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_extended_sdp_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for (level, chroma) in [1, 2]
        .into_iter()
        .flat_map(|level| FORMATS.map(|chroma| (level, chroma)))
    {
        let (units, expected, _) = region_stream(level, chroma, 1);
        let avm = avm_decode(&avmdec, &[units], (96, 80), BitDepth::Eight, "ext-sdp");
        assert!(
            avm == expected,
            "level {level} {chroma:?}: AVM output differs"
        );
    }
    let (fast_units, fast_expected, regions) =
        region_stream_with(2, PixelFormat::Yuv420, 1, 2, false);
    assert!(regions > 0, "fast_md=2 did not emit any INTRA_REGION");
    let avm = avm_decode(
        &avmdec,
        &[fast_units],
        (96, 80),
        BitDepth::Eight,
        "fast-ext-sdp",
    );
    assert!(avm == fast_expected, "fast_md=2: AVM output differs");
}

/// Verifies M3 `fast_md = 2` `INTRA_REGION` emission + `1T == 2T` determinism,
/// static-frame `extended_sdp = 2` skip, `extended_sdp = 1` 4:2:0 sub-`8x8`
/// rescue, `ShapeCosts` `LUMA_PART` disambiguation, and `128x128` breakout
/// spread guard.
#[test]
fn fast_md_regions_and_m3_guards_decode_cleanly() {
    let (one, expected, fast_regions) = region_stream_with(2, PixelFormat::Yuv420, 1, 2, false);
    assert!(fast_regions > 0, "fast_md=2 should emit INTRA_REGION");
    assert_same_samples(&decode(&one), &expected, "fast_md=2 4:2:0");
    let (two, _, _) = region_stream_with(2, PixelFormat::Yuv420, 2, 2, false);
    assert!(one == two, "fast_md=2 1T != 2T");

    let (skip_units, skip_recon, skip_regions) =
        region_stream_with(2, PixelFormat::Yuv420, 1, 0, true);
    assert_eq!(
        skip_regions, 0,
        "static identical frames must skip INTRA_REGION"
    );
    assert_same_samples(&decode(&skip_units), &skip_recon, "static skip");

    let (rescue_units, rescue_recon, rescue_420) = region_stream(1, PixelFormat::Yuv420, 1);
    assert_same_samples(&decode(&rescue_units), &rescue_recon, "level 1 4:2:0");
    assert!(rescue_420 > 0, "extended_sdp=1 should rescue 4:2:0 sub-8x8");

    let cfg = config(96, 80, BitDepth::Eight, 6, QP);
    let plan = crate::gop::plan(1, cfg.keyint);
    let preset = PresetParams {
        sdp: true,
        extended_sdp: 2,
        ..*crate::test_support::tool_row(6)
    };
    let mut coder = IntraFrameCoder::with_preset(&cfg, &preset).unwrap();
    coder
        .encode_frame(&object_frame(&cfg, 0), &crate::gop::plan(0, cfg.keyint), QP)
        .unwrap();
    let tools = crate::gop::frame_tools(
        (&coder.preset, PresetContext::default()),
        &coder.tiles,
        u32::from(QP),
    );
    let core = plan
        .header(
            &coder.sequence,
            &coder.state.references,
            u32::from(QP),
            &FrameFilterParams::default(),
            tools,
        )
        .unwrap();
    let mut syntax =
        IntraTileSyntax::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let mut sink = crate::rd::coeff_rate::RateSink::adapting();
    let root = syntax.superblock_root(0, 0);
    syntax.begin_superblock(root);
    syntax
        .write_partition(root, Partition::Split, &mut sink)
        .unwrap();
    let node = syntax.children(root, Partition::Split).unwrap()[0];
    syntax
        .write_partition(node, Partition::Horz, &mut sink)
        .unwrap();
    syntax
        .write_region_type(node, Partition::Horz, true, &mut sink)
        .unwrap();
    let (luma, _) = syntax.region_children(node, Partition::Horz).unwrap();
    let mut costs = crate::fast_md::ShapeCosts::new(10);
    costs.record(luma[0], Partition::Vert, 100);
    assert!(!costs.admits(luma[0], Partition::Horz));
    let shared_child = syntax.children(node, Partition::Horz).unwrap()[0];
    assert!(costs.admits(shared_child, Partition::Horz));

    let motion_with = |spread: bool| {
        std::sync::Arc::new(crate::hme::FrameMotion::from_fn(
            (2, 2),
            |size, col, row| {
                let side = 8usize << size;
                crate::kernels::motion::Motion {
                    sad: 0,
                    mv: if spread && col * side < 64 && row * side < 64 {
                        [20, 0]
                    } else {
                        [0, 0]
                    },
                }
            },
        ))
    };
    let mut sb_cfg = config(128, 128, BitDepth::Eight, 6, QP);
    sb_cfg.preset = crate::preset::Preset::new(0).unwrap();
    let sb_coder = IntraFrameCoder::with_preset(
        &sb_cfg,
        &PresetParams {
            max_block_log2: 7,
            ..*crate::test_support::tool_row(0)
        },
    )
    .unwrap();
    let sb_tools = crate::gop::frame_tools(
        (&sb_coder.preset, PresetContext::default()),
        &sb_coder.tiles,
        u32::from(QP),
    );
    let sb_core = crate::gop::plan(0, sb_cfg.keyint)
        .header(
            &sb_coder.sequence,
            &sb_coder.state.references,
            u32::from(QP),
            &FrameFilterParams::default(),
            sb_tools,
        )
        .unwrap();
    let mut sb_syntax =
        IntraTileSyntax::new(&sb_coder.sequence, &sb_core, &sb_coder.state.references, 0).unwrap();
    let sb_root = sb_syntax.superblock_root(0, 0);
    sb_syntax.begin_superblock(sb_root);
    assert!(crate::fast_md::allows_none_breakout(
        &[Some(motion_with(false))],
        sb_root
    ));
    assert!(!crate::fast_md::allows_none_breakout(
        &[Some(motion_with(true))],
        sb_root
    ));
}
