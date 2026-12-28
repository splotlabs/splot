// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The tile count of [`TileLayout::Auto`] and explicit tile sizes
//! (`uniform_tile_spacing_flag = 0`, § 5.18.7.3) under [`TileLayout::Explicit`].

use super::*;
use splot_core::headers::frame::{FrameHeaderCore, FrameType as CoreFrameType};
use splot_core::types::ObuType;

/// `(preset row, (width, height), (bit depth, chroma), (widths, heights),
/// tile groups, tile column starts in luma samples)`.
type ExplicitCase = (
    &'static PresetParams,
    (u32, u32),
    (BitDepth, PixelFormat),
    (&'static [u32], &'static [u32]),
    u32,
    &'static [u32],
);

/// The planned stream of `case` on `threads` threads: its units, the encoder
/// recon and the frame headers.
fn explicit_stream(
    case: &ExplicitCase,
    threads: usize,
) -> (Vec<u8>, Vec<u8>, Vec<FrameHeaderCore>) {
    let (preset, (width, height), (bit_depth, chroma), (widths, heights), groups, _) = *case;
    let mut config = config(width, height, bit_depth, 6, 200);
    config.chroma = chroma;
    config.tiles = TileLayout::Explicit {
        widths: widths.to_vec(),
        heights: heights.to_vec(),
    };
    config.tile_groups = core::num::NonZeroU32::new(groups).unwrap();
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (units, expected, cores, _) =
        super::carry::planned_stream_of(&config, coder, panning_frame, 200);
    (units, expected, cores)
}

/// `row` of `preset` with the changes of `edit`.
fn row(preset: u8, edit: fn(&mut PresetParams)) -> &'static PresetParams {
    let mut params = *crate::test_support::tool_row(preset);
    edit(&mut params);
    Box::leak(Box::new(params))
}

/// Streams of unequal tiles decode to the encoder recon and code the same
/// bytes on 1, 2 and 8 threads; every frame with a tile layout codes
/// `uniform_tile_spacing_flag = 0` with the same tile edges in luma samples:
/// a 1-superblock column beside a 3-superblock one with the wavefront search,
/// intra-only frames and 3 tile groups (64x64, 4:2:0 8-bit); a 2-superblock
/// column beside the rest with TIP output frames (128x128, 4:2:0 10-bit);
/// three columns and two rows in a 256x256 sequence, whose key frames code
/// 128x128 superblocks (4:4:4 8-bit).
#[test]
fn explicit_tiles_decode_to_the_encoder_recon_on_any_thread_count() {
    let cases: [ExplicitCase; 3] = [
        (
            row(7, |p| {
                p.wavefront = true;
                p.intra_only = 1;
            }),
            (200, 136),
            (BitDepth::Eight, PixelFormat::Yuv420),
            (&[1], &[2]),
            3,
            &[0, 64],
        ),
        (
            row(6, |p| {
                p.tip = 1;
                p.tip_output = 200;
                p.tip_refinemv = false;
            }),
            (280, 72),
            (BitDepth::Ten, PixelFormat::Yuv420),
            (&[2], &[]),
            1,
            &[0, 256],
        ),
        (
            row(9, |p| {
                p.max_block_log2 = 8;
                p.sb256_min_height = 64;
            }),
            (520, 300),
            (BitDepth::Eight, PixelFormat::Yuv444),
            (&[1, 1], &[1]),
            1,
            &[0, 256, 512],
        ),
    ];
    for (index, case) in cases.iter().enumerate() {
        let (units, expected, cores) = explicit_stream(case, 1);
        let mut kinds = Vec::new();
        for core in &cores {
            let Some(info) = core.tile_info.as_ref() else {
                continue;
            };
            assert!(!info.tile_params.unwrap().uniform_spacing, "case {index}");
            let starts = &info.mi_col_starts[..info.tile_cols as usize];
            let starts: Vec<u32> = starts.iter().map(|&mi| mi * 4).collect();
            assert_eq!(starts, case.5, "case {index}");
            kinds.push((core.frame_type, core.obu_type));
        }
        assert!(
            kinds
                .iter()
                .any(|&(kind, _)| kind == Some(CoreFrameType::Key))
        );
        assert!(
            kinds
                .iter()
                .any(|&(kind, _)| kind == Some(CoreFrameType::Inter))
        );
        match index {
            0 => {
                assert!(
                    kinds
                        .iter()
                        .any(|&(kind, _)| kind == Some(CoreFrameType::IntraOnly))
                );
                let groups = super::tile_group::groups_per_frame(&units);
                assert!(
                    !groups.is_empty() && groups.iter().all(|&n| n == 3),
                    "{groups:?}"
                );
            }
            1 => assert!(
                cores
                    .iter()
                    .any(|core| core.obu_type == ObuType::RegularTip)
            ),
            _ => {}
        }
        assert_same_samples(&decode(&units), &expected, &format!("case {index}"));
        for threads in [2, 8] {
            let other = explicit_stream(case, threads).0;
            assert!(other == units, "case {index}: {threads} threads");
        }
    }
}

/// The automatic layout depends on the preset row, the content class, lossless
/// coding and the frame size alone, in the frames and in `seq_tile_info`; one
/// uniform tile stays one tile.
#[test]
fn the_auto_layout_codes_up_to_four_tiles_by_frame_size() {
    let auto = TileLayout::Auto;
    let one = TileLayout::Uniform {
        cols_log2: 0,
        rows_log2: 0,
    };
    for (size, preset, qp, screen, layout, expected) in [
        ((640, 404), 8, 80, false, &auto, (0, 0)),
        ((640, 406), 8, 80, false, &auto, (1, 0)),
        ((480, 854), 9, 80, false, &auto, (0, 1)),
        ((958, 540), 10, 80, false, &auto, (1, 0)),
        ((960, 540), 10, 80, false, &auto, (1, 1)),
        ((3840, 2160), 8, 80, false, &auto, (1, 1)),
        ((1280, 720), 7, 80, false, &auto, (0, 0)),
        ((1280, 720), 8, 0, false, &auto, (0, 0)),
        ((1280, 720), 8, 80, true, &auto, (0, 0)),
        ((1280, 720), 8, 80, false, &one, (0, 0)),
    ] {
        for (seq_tile_info, threads) in [(0, 1), (1, 8)] {
            let mut config = config(size.0, size.1, BitDepth::Eight, preset, qp);
            config.tiles = layout.clone();
            config.threads = splot_parallel::ThreadCount::from(threads);
            config.preset_overrides = vec![("seq_tile_info".into(), seq_tile_info.to_string())];
            let rows = config.validated_presets(|_, _| {}).unwrap();
            let coder = IntraFrameCoder::with_preset(&config, &rows[usize::from(screen)]).unwrap();
            let in_sequence = coder.params.tools.seq_tiles;
            let case = (size, preset, qp, screen, layout, seq_tile_info);
            assert_eq!(
                (coder.tiles.cols_log2, coder.tiles.rows_log2),
                expected,
                "{case:?}"
            );
            assert_eq!(
                in_sequence.map(|tiles| (tiles.cols_log2, tiles.rows_log2)),
                (seq_tile_info > 0).then_some(expected),
                "{case:?}"
            );
        }
    }
}

/// The first frame selects the automatic layout: natural content codes its two
/// tiles in two tile groups and drawn text codes one tile. Both streams decode
/// to the encoder recon and code the same bytes on 1, 2 and 8 threads.
#[test]
fn the_auto_layout_follows_the_first_frame_and_fills_tile_groups() {
    let stream = |frame: fn(&Config, u32) -> SourceFrame, threads: usize| {
        let mut config = config(640, 416, BitDepth::Eight, 8, 150);
        config.tile_groups = core::num::NonZeroU32::new(4).unwrap();
        config.threads = splot_parallel::ThreadCount::from(threads);
        let frames = (0..3).map(|index| frame(&config, index));
        let (units, recon) = crate::test_support::encode_base_layer(&config, frames);
        (units.concat(), recon.concat())
    };
    let text = super::intra_tools::screen_frame;
    for (frame, tiles) in [(panning_frame as fn(&Config, u32) -> _, 2), (text, 1)] {
        let (units, recon) = stream(frame, 1);
        let groups = super::tile_group::groups_per_frame(&units);
        assert!(
            groups.len() >= 3 && groups.iter().all(|&n| n == tiles),
            "{tiles} tiles: {groups:?}"
        );
        assert_same_samples(&decode(&units), &recon, &format!("{tiles} tiles"));
        for threads in [2, 8] {
            assert!(
                stream(frame, threads).0 == units,
                "{tiles} tiles: {threads}"
            );
        }
    }
}

/// The encoder refuses explicit sizes that end beyond the frame edge or give
/// more than 64 columns, and sizes that end on the edge code no extra column.
#[test]
fn explicit_tiles_outside_the_frame_are_refused() {
    let preset = crate::test_support::tool_row(7);
    let coder = |widths: Vec<u32>| {
        let mut config = config(200, 136, BitDepth::Eight, 7, 200);
        config.tiles = TileLayout::Explicit {
            widths,
            heights: Vec::new(),
        };
        IntraFrameCoder::with_preset(&config, preset).map(|coder| coder.tiles)
    };
    for (widths, reason) in [
        (vec![4, 1], "tiles beyond the frame edge"),
        (vec![5], "tiles beyond the frame edge"),
    ] {
        let refused = coder(widths);
        assert!(matches!(refused, Err(Error::InvalidTiles { reason: r, .. }) if r == reason));
    }
    let edge = coder(vec![1, 3]).unwrap().explicit.unwrap();
    assert_eq!((&edge[0][..], &edge[1][..]), (&[0, 1][..], &[0][..]));
    let mut config = config(64 * 66, 64, BitDepth::Eight, 7, 200);
    config.tiles = TileLayout::Explicit {
        widths: vec![1; 65],
        heights: Vec::new(),
    };
    let refused = IntraFrameCoder::with_preset(&config, preset).map(|_| ());
    assert!(matches!(
        refused,
        Err(Error::InvalidTiles {
            reason: "more than 64 tile columns or rows",
            ..
        })
    ));
}

#[test]
fn two_pass_tiles_keep_the_final_superblock_edges() {
    let [one, many] = [1_usize, 4].map(|threads| {
        let mut config = Config::new(200, 136);
        config.preset = Preset::new(7).unwrap();
        config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
        config.threads = splot_parallel::ThreadCount::from(threads);
        config.tiles = TileLayout::Explicit {
            widths: vec![1, 3],
            heights: vec![2, 1],
        };
        let mut pass = crate::FirstPass::new(&config).unwrap();
        for index in 0..2 {
            pass.send_frame(panning_frame(&config, index)).unwrap();
        }
        config.first_pass = pass.finish().unwrap();
        assert_eq!(config.first_pass.len(), 2);

        let frames = (0..2).map(|index| panning_frame(&config, index));
        let (units, recon) = crate::test_support::encode_base_layer(&config, frames);
        assert_eq!(units.len(), 2);
        let stream = units.concat();
        let headers = crate::test_support::coded_frame_headers(&stream);
        assert_eq!(headers.len(), 2);
        for (_, core) in headers {
            let tiles = core.tile_info.unwrap();
            let params = tiles.tile_params.unwrap();
            assert!(!params.uniform_spacing);
            assert_eq!((params.sb_cols, params.sb_rows), (4, 3));
            assert_eq!(tiles.mi_col_starts.as_ref(), &[0, 16, 50]);
            assert_eq!(tiles.mi_row_starts.as_ref(), &[0, 32, 34]);
        }
        assert_same_samples(&decode(&stream), &recon.concat(), "two-pass tiles");
        (config.first_pass, stream)
    });
    assert_eq!(one, many);
}

#[test]
fn first_pass_tiles_use_each_resized_grid() {
    let mut config = Config::new(329, 211);
    config.bit_depth = BitDepth::Ten;
    config.preset = Preset::new(7).unwrap();
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    config.resize_denominator = Some(12);
    config.tile_groups = core::num::NonZeroU32::new(4).unwrap();
    let explicit = |widths, heights| TileLayout::Explicit { widths, heights };
    for (layout, fits) in [
        (TileLayout::Auto, true),
        (explicit(vec![1], vec![1]), true),
        (explicit(vec![1, 3], vec![1]), false),
        (explicit(vec![1], vec![2, 1]), false),
    ] {
        config.tiles = layout;
        let first = config.first_pass_config().unwrap();
        let resolved = first.resolve().unwrap();
        assert_eq!((resolved.coded_width, resolved.coded_height), (165, 106));
        if fits {
            assert_eq!(first.tiles, config.tiles);
            assert_eq!(first.tile_groups, config.tile_groups);
        } else {
            assert_eq!(first.tiles, TileLayout::Auto);
            assert_eq!(first.tile_groups.get(), 1);
        }
    }
}

#[test]
fn first_pass_tiles_respect_the_level_when_superblocks_shrink() {
    let mut config = Config::new(2304, 768);
    config.preset = Preset::new(10).unwrap();
    config.preset_overrides = vec![
        ("max_block_log2".into(), "8".into()),
        ("sb256_min_height".into(), "512".into()),
    ];
    config.threads = splot_parallel::ThreadCount::from(1_usize);
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    config.resize_denominator = Some(12);
    config.level = Some(crate::LevelIdx::from_bits(3));
    let mut probe = config.clone();
    probe.resize_denominator = Some(16);
    let explicit = |widths, heights| TileLayout::Explicit { widths, heights };
    for layout in [
        explicit(vec![1; 6], vec![]),
        explicit(vec![1; 5], vec![1, 1]),
        TileLayout::Uniform {
            cols_log2: 4,
            rows_log2: 0,
        },
    ] {
        probe.tiles = layout.clone();
        assert!(matches!(
            probe.first_pass_config(),
            Err(Error::LevelExceeded { .. })
        ));
        config.tiles = layout;
        let first = config.first_pass_config().unwrap();
        assert_eq!(first.tiles, TileLayout::Auto);
        first.resolve().unwrap();
    }

    config.tiles = explicit(vec![7], vec![]);
    probe.tiles = config.tiles.clone();
    probe.resolve().unwrap();
    assert!(matches!(
        crate::FirstPass::new(&config),
        Err(Error::InvalidTiles { .. })
    ));
    assert!(matches!(
        Encoder::new(config),
        Err(Error::InvalidTiles { .. })
    ));
}

/// AVM decodes a stream of explicit tiles like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_explicit_tiles_like_splot() {
    let avmdec = required_avm_decoder();
    let mut config = config(200, 136, BitDepth::Eight, 7, 150);
    config.tiles = TileLayout::Explicit {
        widths: vec![1],
        heights: vec![2],
    };
    let (units, expected) = encode_stream(&config, 9);
    let avm = avm_decode(
        &avmdec,
        &units,
        (200, 136),
        BitDepth::Eight,
        "explicit_tiles",
    );
    assert!(avm == expected, "AVM output differs");
}
