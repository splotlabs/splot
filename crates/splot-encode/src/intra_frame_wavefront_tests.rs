// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Wavefront superblock search. The writer of a wavefront tile checks in
//! tests that its reconstruction of every superblock is the row facade's.

use super::*;
use crate::preset::PresetParams;

/// `preset` with `max_block_log2` and the wavefront search `on`.
fn with_wavefront(preset: u8, max_block_log2: u8, on: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        max_block_log2,
        wavefront: on,
        ..*crate::test_support::tool_row(preset)
    }))
}

/// A key frame and two inter frames of a zoom, coded as `case` on `threads`
/// threads: the units and the encoder recon.
fn wavefront_stream(
    threads: usize,
    preset: &'static PresetParams,
    case: WavefrontCase,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    source_stream(threads, preset, case, super::tip::zooming_frame)
}

/// [`wavefront_stream`] of the frames of `source`.
fn source_stream(
    threads: usize,
    preset: &'static PresetParams,
    case: WavefrontCase,
    source: fn(&Config, u32) -> SourceFrame,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let (
        (preset_index, _max_block_log2),
        (width, height, qp),
        (bit_depth, chroma),
        (cols_log2, rows_log2),
        delta_q,
    ) = case;
    let mut config = config(width, height, bit_depth, preset_index, qp);
    config.chroma = chroma;
    config.tiles = TileLayout::Uniform {
        cols_log2,
        rows_log2,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for index in 0..3 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let offsets = if delta_q {
            let mut offset_config = config.clone();
            if preset.max_block_log2 >= 7 {
                offset_config.preset = Preset::new(6).unwrap();
                offset_config.preset_overrides = crate::test_support::tool_overrides(6);
            }
            super::delta_q::offsets(&offset_config, index as usize)
        } else {
            Vec::new()
        };
        let mut coded = coder
            .code_frame(&coder.state, &source(&config, index), &plan, qp, &offsets)
            .unwrap();
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon)
}

/// `((preset, max_block_log2), (width, height, qp), (bit depth, chroma), tiles,
/// superblock offsets)`.
type WavefrontCase = (
    (u8, u8),
    (u32, u32, u16),
    (BitDepth, PixelFormat),
    (u8, u8),
    bool,
);

const TEN_420: (BitDepth, PixelFormat) = (BitDepth::Ten, PixelFormat::Yuv420);

/// 64x64 superblocks in 3x3, in two tile columns, in two tile rows (the second
/// starts below the frame top), with offsets that clip at `MaxQ`, in 4:2:2
/// and 4:4:4, in a single-column 4-row tile (reusing one row facade with
/// initial CDFs), and in a 4x4 multi-row grid with offsets across two tile
/// columns; 128x128 superblocks in 3x2 with offsets and in two tile columns.
const WAVEFRONT_CASES: [WavefrontCase; 10] = [
    ((9, 6), (136, 136, 120), TEN_420, (0, 0), false),
    ((9, 6), (264, 136, 160), TEN_420, (1, 0), false),
    ((10, 6), (136, 200, 150), TEN_420, (0, 1), false),
    (
        (10, 6),
        (136, 136, 240),
        (BitDepth::Eight, PixelFormat::Yuv420),
        (0, 0),
        true,
    ),
    (
        (10, 6),
        (136, 136, 130),
        (BitDepth::Ten, PixelFormat::Yuv422),
        (0, 0),
        false,
    ),
    (
        (10, 6),
        (136, 136, 130),
        (BitDepth::Eight, PixelFormat::Yuv444),
        (0, 0),
        true,
    ),
    ((9, 7), (264, 136, 140), TEN_420, (0, 0), true),
    ((9, 7), (392, 136, 140), TEN_420, (1, 0), false),
    (
        (10, 6),
        (64, 256, 140),
        (BitDepth::Eight, PixelFormat::Yuv420),
        (0, 0),
        true,
    ),
    (
        (10, 6),
        (264, 256, 150),
        (BitDepth::Eight, PixelFormat::Yuv420),
        (1, 0),
        true,
    ),
];

/// Wavefront key and inter frames, with every loop filter of the preset row,
/// decode to the encoder recon, write the same bytes on 1, 2 and 8 threads,
/// and differ from the raster-order search.
#[test]
fn wavefront_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let reuses_before = crate::wavefront::row_reuses();
    each_case(WAVEFRONT_CASES.into_iter().enumerate(), |(index, case)| {
        let on = with_wavefront(case.0.0, case.0.1, true);
        let (one, recon) = wavefront_stream(1, on, case);
        let name = format!("{case:?}");
        assert_same_samples(&decode(&one.concat()), &recon, &name);
        if matches!(index, 1 | 6 | 8 | 9) {
            for threads in [2, 8] {
                assert!(
                    wavefront_stream(threads, on, case).0 == one,
                    "{name}: {threads} threads"
                );
            }
            if index != 8 {
                let off = wavefront_stream(2, with_wavefront(case.0.0, case.0.1, false), case).0;
                assert_ne!(off, one, "{name}: the wavefront changes no byte");
            }
        }
    });
    assert!(
        crate::wavefront::row_reuses() > reuses_before,
        "wavefront did not recycle any row facade across multi-row tiles"
    );
}

/// Frame `index` of random text in four colours, which scrolls by 8 samples a
/// frame. The only copy of a text line is 128 lines up and 256 samples to the
/// right: two superblock rows up, in the global area of IntraBC, and further
/// right than a wavefront that waits for the top-right superblock only.
fn far_copies(config: &Config, index: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let (width, height) = (sizes[plane].width() as u32, sizes[plane].height() as u32);
        let sample = |at: u32| {
            let (x, y) = (at % width + 8 * index, at / width);
            let (x, y) = (x + 256 * (y / 128), y % 128);
            let mixed = (x / 2 + y / 2 * 4096).wrapping_mul(0x9E37_79B1);
            let mixed = (mixed ^ mixed >> 15).wrapping_mul(0x85EB_CA77) >> 24;
            match plane {
                0 if x % 16 < 12 && y % 16 < 10 => max * (1 + mixed % 4) / 6,
                0 => max * 7 / 8,
                _ => max / 2,
            }
        };
        (0..width * height).map(|at| sample(at) as u16).collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// `((screen preset, 6), size and qindex, format, tiles, offsets)`: key and
/// inter frames with palettes and IntraBC search their rows in the wavefront
/// too. They decode to the encoder recon, with the same bytes on 1, 2 and 8
/// threads, and the far copies of the key frame are found.
#[test]
fn screen_wavefront_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    let eight_444 = (BitDepth::Eight, PixelFormat::Yuv444);
    let cases: [WavefrontCase; 3] = [
        ((9, 6), (456, 264, 120), TEN_420, (0, 0), false),
        ((8, 6), (456, 264, 90), eight_444, (0, 0), true),
        ((9, 6), (520, 392, 120), TEN_420, (1, 0), false),
    ];
    each_case(cases, |case| {
        let screen = |wavefront: bool, palette: bool| -> &'static PresetParams {
            Box::leak(Box::new(PresetParams {
                palette,
                wavefront,
                ..crate::preset::SCREEN_PRESETS[usize::from(case.0.0)]
            }))
        };
        let run = |threads, preset| source_stream(threads, preset, case, far_copies);
        crate::tile_writer::CODED_INTRABC.set(0);
        let (one, recon) = run(1, screen(true, true));
        let copies = crate::tile_writer::CODED_INTRABC.get();
        assert!(copies > 0, "{case:?}: no IntraBC leaf");
        assert_same_samples(&decode(&one.concat()), &recon, &format!("{case:?}"));
        for threads in [2, 8] {
            let same = run(threads, screen(true, true)).0 == one;
            assert!(same, "{case:?}: {threads} threads");
        }
        for (wavefront, palette) in [(false, true), (true, false)] {
            let other = run(2, screen(wavefront, palette)).0;
            assert_ne!(other, one, "{case:?}: {wavefront} {palette}");
        }
    });
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_wavefront_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (index, case) in WAVEFRONT_CASES.into_iter().enumerate() {
        let (units, recon) = wavefront_stream(4, with_wavefront(case.0.0, case.0.1, true), case);
        let avm = avm_decode(
            &avmdec,
            &units,
            (case.1.0, case.1.1),
            case.2.0,
            &format!("wavefront{index}"),
        );
        assert!(avm == recon, "{case:?}: AVM output differs");
    }
}
