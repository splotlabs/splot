// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The Wiener-NS normal equations read the § 7.20.2 source samples of the
//! decoder's restoration.

use std::ops::Range;

use crate::headers::{
    EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, OutputIndex, PixelFormat,
    PlaneId, PlaneRect, PlaneSize, ReconSample, WIENER_NS_CONFIG_UV, WIENER_NS_CONFIG_Y_PAIRS,
};

use std::collections::BTreeMap;

use super::*;
use crate::encoder_syntax::{
    FilterRecorder, RestorationSources, apply_loop_filters, apply_loop_restoration, tile_count,
};
use crate::frame::{SourceFrame, by_depth, sample_type};
use crate::padded_source::Source;

/// One plane of a test frame, row after row.
struct Plane {
    samples: Vec<u16>,
    width: usize,
}

impl Plane {
    fn at(&self, x: isize, y: isize) -> i32 {
        i32::from(self.samples[y as usize * self.width + x as usize])
    }
}

/// The luma rectangle a § 7.20.2 source sample may come from, and the stripe
/// of the output row, in luma samples (inclusive), from § 7.20.1.
#[derive(Clone, Copy)]
struct Extent {
    x: (isize, isize),
    y: (isize, isize),
    stripe: (isize, isize),
}

/// The `Extent` of the output row `row` of plane `sub_y` in the tile of luma
/// columns `cols` and rows `rows` of a `width x height` frame (§ 7.20.1):
/// the stripes of a tile start 8 rows above each 64-row band of the tile,
/// and without `across` the extent is the frame's `MiCols * MI_SIZE` by
/// `MiRows * MI_SIZE` samples.
fn extent(
    (row, sub_y): (usize, u8),
    (cols, rows): (Range<usize>, Range<usize>),
    across: bool,
    (width, height): (usize, usize),
) -> Extent {
    let mi_row = (row << sub_y) / 4;
    let stripe_num = ((mi_row * 4 - rows.start) + 8) / 64;
    let start = (rows.start + stripe_num * 64) as isize - 8;
    let (x, y) = if across {
        ((cols.start, cols.end - 1), (rows.start, rows.end - 1))
    } else {
        ((0, aligned(width) - 1), (0, aligned(height) - 1))
    };
    let (x, y) = ((x.0 as isize, x.1 as isize), (y.0 as isize, y.1 as isize));
    Extent {
        x,
        y,
        stripe: (start.max(y.0), (start + 63).min(y.1)),
    }
}

/// § 7.20.2 `get_source_sample` of plane `(sub_x, sub_y)` from `curr` and
/// `cdef` in `extent`.
fn source_sample(
    (curr, cdef): (&Plane, &Plane),
    (sub_x, sub_y): (u8, u8),
    extent: Extent,
    (x, y): (isize, isize),
) -> i32 {
    let x = x.clamp(extent.x.0 >> sub_x, extent.x.1 >> sub_x);
    let y = y.clamp(extent.y.0 >> sub_y, extent.y.1 >> sub_y);
    let (start, end) = (extent.stripe.0 >> sub_y, extent.stripe.1 >> sub_y);
    if y < start {
        curr.at(x, (start - 2).max(y))
    } else if y > end {
        curr.at(x, (end + 2).min(y))
    } else {
        cdef.at(x, y)
    }
}

/// § 7.20.3 `get_luma_sample` at chroma `(x, y)` from the luma planes of a
/// frame `height` rows high.
fn luma_sample(
    luma: (&Plane, &Plane),
    (sub_x, sub_y): (u8, u8),
    (extent, height, cfl): (Extent, usize, u8),
    (x, y): (isize, isize),
) -> i32 {
    let last_y = aligned(height) as isize - 1 - isize::from(sub_y);
    let x = (x << sub_x).clamp(extent.x.0, extent.x.1 - isize::from(sub_x));
    let y = (y << sub_y).clamp(0, last_y);
    let filter = if cfl == 3 { 0 } else { cfl };
    let at = |dx, dy| source_sample(luma, (0, 0), extent, (x + dx, y + dy));
    match (sub_x, sub_y, filter) {
        (1, 1, 0) => (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) >> 2,
        (1, 1, 1) => (2 * at(0, 0) + 2 * at(0, 1)) >> 2,
        _ => at(0, 0),
    }
}

/// A `width x height` frame at `bit_depth` and `format` whose storage holds
/// `planes` (luma first) over its `MiCols * MI_SIZE` by `MiRows * MI_SIZE`
/// luma samples.
fn frame<T: ReconSample>(
    (width, height): (usize, usize),
    (bit_depth, format): (BitDepth, PixelFormat),
    planes: &[Plane],
) -> DecodedFrame<T> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        format,
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap()
    .with_storage_luma_size(PlaneSize::new(aligned(width), aligned(height)).unwrap())
    .unwrap();
    let mut workspace = CurrentFrameWorkspace::new(info, T::default()).unwrap();
    for (plane, id) in planes.iter().zip([PlaneId::Y, PlaneId::U, PlaneId::V]) {
        let rows = plane.samples.len() / plane.width;
        let rect = PlaneRect::new(0, 0, plane.width, rows).unwrap();
        let typed = |&sample: &u16| T::try_from_u16(sample).unwrap();
        let samples: Vec<_> = plane.samples.iter().map(typed).collect();
        workspace
            .write_rect_with(crate::test_simd_backend(), id, rect, &samples, plane.width)
            .unwrap();
    }
    workspace.freeze(crate::test_simd_backend()).unwrap()
}

/// `MiCols * MI_SIZE` (or `MiRows * MI_SIZE`) of a frame `size` samples wide
/// (or high).
fn aligned(size: usize) -> usize {
    2 * size.div_ceil(8) * 4
}

/// A `width x height` plane of a deterministic texture `seed`.
fn texture((width, height): (usize, usize), seed: usize, max: u16) -> Plane {
    let samples = (0..width * height)
        .map(|k| {
            let (x, y) = (k % width, k / width);
            ((x * 7919 + y * 104_729 + seed * 31 + (x * y) % 97) % (usize::from(max) + 1)) as u16
        })
        .collect();
    Plane { samples, width }
}

/// One stream layout of the check.
struct Case {
    format: PixelFormat,
    bit_depth: BitDepth,
    tiles: (u8, u8),
    across: bool,
    cfl: u8,
}

/// The normal equations of every unit, and of every PC-Wiener class, that
/// the production entry points accumulate are the ones accumulated from the
/// § 7.20.2 and § 7.20.3 samples of the decoder's restoration: rows past a
/// stripe read the deblocked frame, which here differs from the CDEF output
/// everywhere, and the stripes start again at each tile row. 4:2:0, 4:2:2
/// and 4:4:4 at 8 and 10 bits, one and two tile rows, the filters across
/// tile edges on and off, every `cfl_ds_filter_index`, and a frame whose
/// size is not a multiple of 8, whose taps read the decoded samples up to
/// `MiCols * MI_SIZE - 1` and `MiRows * MI_SIZE - 1` (§ 7.20.1).
#[test]
fn equations_read_the_restoration_source_samples() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, (0, 0), false, 0),
        (PixelFormat::Yuv420, BitDepth::Ten, (0, 1), false, 1),
        (PixelFormat::Yuv420, BitDepth::Eight, (1, 1), true, 2),
        (PixelFormat::Yuv420, BitDepth::Ten, (0, 1), true, 3),
        (PixelFormat::Yuv422, BitDepth::Ten, (1, 1), false, 0),
        (PixelFormat::Yuv444, BitDepth::Ten, (0, 1), true, 0),
    ];
    for (format, bit_depth, tiles, across, cfl) in cases {
        let case = Case {
            format,
            bit_depth,
            tiles,
            across,
            cfl,
        };
        check_equations(&case, (136, 264));
    }
    for across in [false, true] {
        let case = Case {
            format: PixelFormat::Yuv420,
            bit_depth: BitDepth::Ten,
            tiles: (1, 1),
            across,
            cfl: 0,
        };
        check_equations(&case, (474, 270));
    }
}

/// A § 7.20.4 class for each luma sample, which spreads the samples over
/// several classes.
fn class(x: usize, y: usize) -> u8 {
    ((x / 4 + 3 * (y / 4)) % 7) as u8
}

/// Adds the samples `features[k][i]`, `target[i]` one at a time to `stats`.
fn accumulate(features: &[Vec<i32>], target: &[i32], stats: &mut WienerStats) {
    let rows: Vec<&[i32]> = features.iter().map(Vec::as_slice).collect();
    crate::kernels::wiener::accumulate_scalar(&rows, target, stats);
}

fn check_equations(case: &Case, (width, height): (usize, usize)) {
    let (sub_x, sub_y) = (case.format.subsampling_x(), case.format.subsampling_y());
    let chroma_size = (width.div_ceil(1 << sub_x), height.div_ceil(1 << sub_y));
    let stored = (aligned(width), aligned(height));
    let stored_chroma = (stored.0.div_ceil(1 << sub_x), stored.1.div_ceil(1 << sub_y));
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: width as u32,
        height: height as u32,
        bit_depth: match case.bit_depth {
            BitDepth::Eight => BitDepthIdc::Eight,
            BitDepth::Ten => BitDepthIdc::Ten,
        },
        chroma: match case.format {
            PixelFormat::Yuv420 => ChromaFormatIdc::Yuv420,
            PixelFormat::Yuv422 => ChromaFormatIdc::Yuv422,
            _ => ChromaFormatIdc::Yuv444,
        },
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            loop_restoration: true,
            cdef: true,
            cfl: true,
            cfl_ds_filter: case.cfl,
            disable_loopfilters_across_tiles: case.across,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let chroma_bank = choice(
        None,
        &one_class_bank(0, false, &[0; CHROMA_COEFFS]).unwrap(),
    );
    let filters = FrameFilterParams {
        lr_luma_unit_size: Some(64),
        lr_luma_wiener_ns: Some(luma_probe().unwrap()),
        lr_chroma_unit_size: Some(64 >> sub_y),
        lr_chroma_wiener_ns: [Some(chroma_bank); 2],
        ..FrameFilterParams::default()
    };
    let core = build_key_frame_header(
        &seq.clone(),
        120,
        0,
        &filters,
        KeyFrameTxParams::default(),
        &FrameTiles {
            cols_log2: case.tiles.0,
            rows_log2: case.tiles.1,
            size_bytes: 4,
            ..FrameTiles::default()
        },
    )
    .unwrap();
    let info = core.tile_info.as_ref().unwrap();
    assert_eq!(info.mi_row_starts.len(), usize::from(case.tiles.1) + 2);
    let max = case.bit_depth.max_sample();
    let planes = |seed: usize, (luma, chroma)| -> Vec<Plane> {
        let mut planes = vec![texture(luma, seed, max)];
        for k in 1..3 {
            planes.push(texture(chroma, seed + k, max));
        }
        planes
    };
    let (curr, cdef) = (
        planes(1, (stored, stored_chroma)),
        planes(7, (stored, stored_chroma)),
    );
    let original: [Plane; 3] = planes(13, ((width, height), chroma_size))
        .try_into()
        .unwrap_or_else(|_| unreachable!());
    let mut config = crate::Config::new(width as u32, height as u32);
    config.bit_depth = case.bit_depth;
    config.chroma = case.format;
    let original = original.map(|plane| plane.samples);
    let source = SourceFrame::new(&config, 0, original.clone()).unwrap();
    let padded = Source::new(&source, case.format, stored.0, stored.1);
    let [curr_frame, cdef_frame] = [&curr, &cdef].map(|planes| {
        by_depth!(map sample_type(case.bit_depth), () => {
            frame((width, height), (case.bit_depth, case.format), planes)
        })
    });
    let units = Units::new(&seq, &core, by_depth!(&curr_frame, frame => frame.info())).unwrap();
    let recorder = FilterRecorder::new(&seq, &core).unwrap();
    let tiles = (0..tile_count(&core)).map(|_| curr_frame.tile()).collect();
    let mut frames = FilterFrames::new(&seq, &recorder, &padded, None, (&core, tiles)).unwrap();
    frames.keep(Stage::Filtered, cdef_frame).unwrap();
    let input = (&frames, None);
    let mut by_unit: BTreeMap<(usize, usize, usize, usize), WienerStats> = BTreeMap::new();
    let mut classes = vec![WienerStats::new(LUMA_COEFFS); PC_WIENER_LUT_CLASSES];
    let tile_cols = info.mi_col_starts.len() - 1;
    let tile_of =
        |starts: &[u32], mi: usize| starts.windows(2).position(|w| mi < w[1] as usize).unwrap();
    for plane in 0..3 {
        let (sub, size, unit_size) = if plane == 0 {
            ((0, 0), (width, height), 64)
        } else {
            ((sub_x, sub_y), chroma_size, 64 >> sub_y)
        };
        let source_plane = (&curr[plane], &cdef[plane]);
        let luma = (&curr[0], &cdef[0]);
        let coeffs = if plane == 0 {
            LUMA_COEFFS
        } else {
            CHROMA_COEFFS
        };
        for y in 0..size.1 {
            let mi_row = (y << sub.1) / 4;
            let tile_row = tile_of(&info.mi_row_starts, mi_row);
            let rows =
                info.mi_row_starts[tile_row] as usize..info.mi_row_starts[tile_row + 1] as usize;
            for x in 0..size.0 {
                let mi_col = (x << sub.0) / 4;
                let tile_col = tile_of(&info.mi_col_starts, mi_col);
                let cols = info.mi_col_starts[tile_col] as usize
                    ..info.mi_col_starts[tile_col + 1] as usize;
                let axis = |range: &Range<usize>, mi: usize, s: u8, bias: usize| {
                    let samples = (range.len() * 4) >> s;
                    let units = ((samples + unit_size / 2) / unit_size).max(1);
                    ((range.start * 4) >> s) / unit_size
                        + (((mi - range.start) * 4 + bias) >> s)
                            .div_euclid(unit_size)
                            .min(units - 1)
                };
                let key = (
                    plane,
                    tile_row * tile_cols + tile_col,
                    axis(&rows, mi_row, sub.1, 8),
                    axis(&cols, mi_col, sub.0, 0),
                );
                let tile = (cols.start * 4..cols.end * 4, rows.start * 4..rows.end * 4);
                let extent = extent((y, sub.1), tile, case.across, (width, height));
                let s = |(dy, dx): (isize, isize)| {
                    source_sample(
                        source_plane,
                        sub,
                        extent,
                        (x as isize + dx, y as isize + dy),
                    )
                };
                let l = |(dy, dx): (isize, isize)| {
                    luma_sample(
                        luma,
                        (sub_x, sub_y),
                        (extent, height, case.cfl),
                        (x as isize + dx, y as isize + dy),
                    )
                };
                let m = s((0, 0));
                let target = [i32::from(original[plane][y * size.0 + x]) - m];
                let pair = |tap: (isize, isize)| s(tap) + s((-tap.0, -tap.1)) - 2 * m;
                let mut features = vec![Vec::new(); coeffs];
                if plane == 0 {
                    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_Y_PAIRS.iter().enumerate() {
                        features[k].push(pair((dy, dx)));
                    }
                    accumulate(&features, &target, &mut classes[usize::from(class(x, y))]);
                } else {
                    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                        if k % 2 == 0 {
                            features[k / 2].push(pair((dy, dx)));
                        }
                        features[CHROMA_SHORT + k].push(l((dy, dx)) - l((0, 0)));
                    }
                }
                let stats = by_unit
                    .entry(key)
                    .or_insert_with(|| WienerStats::new(coeffs));
                accumulate(&features, &target, stats);
            }
        }
    }
    let mut expected: [Vec<WienerStats>; 3] = Default::default();
    for &(_, unit) in &units.coded {
        let key = (unit.plane, unit.tile, unit.row, unit.col);
        expected[unit.plane].push(
            by_unit
                .remove(&key)
                .unwrap_or_else(|| panic!("unit {key:?} has no visible sample")),
        );
    }
    assert!(
        by_unit.is_empty(),
        "samples outside every unit: {:?}",
        by_unit.keys()
    );
    let context = format!(
        "{width}x{height} {:?} {:?} tiles {:?} across {} cfl {}",
        case.format, case.bit_depth, case.tiles, case.across, case.cfl
    );
    assert!(
        luma_stats(input, &units).unwrap() == expected[0],
        "{context}: luma"
    );
    let [u, v] = chroma_stats(input, &units, [true, true]).unwrap();
    assert!(u == expected[1], "{context}: U");
    assert!(v == expected[2], "{context}: V");
    let (singles, totals) =
        luma_class_stats(input, &units, &|x, y| Some(class(x, y)), None).unwrap();
    assert!(
        singles == expected[0],
        "{context}: luma units of the class pass"
    );
    assert!(totals == classes, "{context}: classes");
    assert!(
        classes.iter().filter(|class| class.samples > 0).count() > 1,
        "{context}"
    );
}

/// Restoring a post-CDEF frame with [`apply_loop_restoration`] while passing
/// the pre-CDEF deblocked frame for § 7.20.2 stripe borders matches running
/// the full [`apply_loop_filters`] chain across luma PC-Wiener, luma Wiener-NS,
/// and chroma Wiener-NS on a multi-stripe frame, and differs from using the
/// post-CDEF frame as its own stripe border.
#[test]
fn candidates_restore_like_the_full_chain() {
    use crate::encoder_syntax::{
        EncoderReferences, IntraTileSyntax, Ist, TransformBlock, TxType, cdef_unit_grid,
    };
    use splot_core::headers::frame::{
        CdefStrengthSet, CdefStrengthSets, WienerNsCoeffs, WienerNsFrameFilterClass,
    };

    let (width, height) = (128usize, 128usize);
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: width as u32,
        height: height as u32,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            cdef: true,
            loop_restoration: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let view = seq.clone();
    let luma_bank = {
        let mut coeffs = [0i16; 16];
        coeffs[0] = 6;
        coeffs[1] = -4;
        WienerNsFrameFilterBank {
            classes: splot_core::tile::InlineVec::from_iter_checked([WienerNsFrameFilterClass {
                match_index: 0,
                merged: false,
                subset: Some(0),
                wiener_ns_uv_sym: false,
                coeffs: WienerNsCoeffs::from_iter_checked(coeffs).unwrap(),
            }])
            .unwrap(),
        }
    };
    let chroma_bank = {
        let mut coeffs = [0i16; CHROMA_COEFFS];
        coeffs[0] = 6;
        coeffs[1] = -4;
        coeffs[6] = 4;
        one_class_bank(2, false, &coeffs).unwrap()
    };
    let mut cdef_only = FrameFilterParams {
        cdef_damping: 6,
        cdef_strengths: CdefStrengthSets::from_slice(&[CdefStrengthSet {
            y_pri_strength: 12,
            y_sec_strength: 4,
            uv_pri_strength: 12,
            uv_sec_strength: 4,
        }])
        .unwrap(),
        ..FrameFilterParams::default()
    };
    let pattern = |w: usize, h: usize, bias: usize| Plane {
        samples: (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    let base = 100 + ((x / 8 + y / 8 + bias) % 5) * 16;
                    let ripple = ((x + y * 3 + bias) % 5) * 4;
                    (base + ripple) as u16
                })
            })
            .collect(),
        width: w,
    };
    let recon = frame::<u8>(
        (width, height),
        (BitDepth::Eight, PixelFormat::Yuv420),
        &[
            pattern(width, height, 0),
            pattern(width / 2, height / 2, 41),
            pattern(width / 2, height / 2, 97),
        ],
    );
    let cdef_core = build_key_frame_header(
        &view,
        120,
        0,
        &cdef_only,
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let mut recorder = FilterRecorder::new(&seq, &cdef_core).unwrap();
    let refs = EncoderReferences::new(&seq).unwrap();
    let syntax = IntraTileSyntax::new(&seq, &cdef_core, &refs, 0).unwrap();
    let leaf = syntax.leaf(syntax.superblock_root(0, 0)).unwrap();
    let transforms: Vec<TransformBlock> = (0..height)
        .step_by(4)
        .flat_map(|y| {
            (0..width).step_by(4).map(move |x| TransformBlock {
                tx_type: TxType::DctDct,
                plane: 0,
                x,
                y,
                tx_size: 0,
                fills_block: true,
                ist: Ist::OFF,
                cctx: 0,
            })
        })
        .collect();
    let eobs = vec![1; transforms.len()];
    recorder
        .record_leaf(&syntax, &leaf, &transforms, &eobs)
        .unwrap();
    let (cdef_rows, cdef_cols) = cdef_unit_grid((height / 4, width / 4));
    let cdef_indices = vec![Some(0); cdef_rows * cdef_cols];
    let cdef_out = apply_loop_filters(
        &seq,
        &cdef_core,
        &recorder,
        &recon,
        (&cdef_indices, &[], None),
        &[],
        None,
    )
    .unwrap();
    assert_ne!(
        recon.plane(PlaneId::Y).unwrap().samples(),
        cdef_out.plane(PlaneId::Y).unwrap().samples(),
        "CDEF must alter luma samples"
    );
    assert_ne!(
        recon.plane(PlaneId::U).unwrap().samples(),
        cdef_out.plane(PlaneId::U).unwrap().samples(),
        "CDEF must alter chroma samples"
    );

    cdef_only.lr_luma_unit_size = Some(64);
    cdef_only.lr_chroma_unit_size = Some(64);
    cdef_only.lr_luma_wiener_ns = Some(FrameWienerNs {
        switchable: true,
        rst_ref_pic_idx: None,
        bank: luma_bank,
    });
    cdef_only.lr_chroma_wiener_ns = [
        Some(choice(None, &chroma_bank)),
        Some(choice(None, &chroma_bank)),
    ];
    let full_core = build_key_frame_header(
        &view,
        120,
        0,
        &cdef_only,
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    let units = Units::new(&seq, &full_core, cdef_out.info()).unwrap();
    let mixed: Vec<(LrUnit, LrUnitType)> = units
        .coded
        .iter()
        .filter(|(_, u)| u.plane == 0)
        .enumerate()
        .map(|(i, &(_, u))| {
            let kind = if i % 2 == 0 {
                LrUnitType::PcWiener
            } else {
                LrUnitType::WienerNs
            };
            (u, kind)
        })
        .collect();
    for (label, lr_on) in [
        ("pc_wiener", units.all(0, LrUnitType::PcWiener)),
        ("luma_wiener_ns", units.all(0, LrUnitType::WienerNs)),
        ("switchable_mixed", mixed),
        ("chroma_u_wiener_ns", units.all(1, LrUnitType::WienerNs)),
        ("chroma_v_wiener_ns", units.all(2, LrUnitType::WienerNs)),
    ] {
        let full = apply_loop_filters(
            &seq,
            &full_core,
            &recorder,
            &recon,
            (&cdef_indices, &[], None),
            &lr_on,
            None,
        )
        .unwrap();
        let candidate = apply_loop_restoration(
            &seq,
            &full_core,
            &recorder,
            RestorationSources {
                deblocked: &recon,
                filtered: &cdef_out,
            },
            &lr_on,
            None,
        )
        .unwrap();
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(
                candidate.plane(plane).unwrap().samples(),
                full.plane(plane).unwrap().samples(),
                "{label} {plane:?}"
            );
        }
        let approx = apply_loop_restoration(
            &seq,
            &full_core,
            &recorder,
            RestorationSources {
                deblocked: &cdef_out,
                filtered: &cdef_out,
            },
            &lr_on,
            None,
        )
        .unwrap();
        let target_plane = match label {
            "chroma_u_wiener_ns" => PlaneId::U,
            "chroma_v_wiener_ns" => PlaneId::V,
            _ => PlaneId::Y,
        };
        assert_ne!(
            approx.plane(target_plane).unwrap().samples(),
            full.plane(target_plane).unwrap().samples(),
            "{label}: stripe borders should depend on the pre-CDEF frame"
        );
    }
}

#[test]
fn weight_distortion_scales_chroma_sse_without_overflow() {
    let luma = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    let chroma = luma.for_chroma(50, 1, 1);
    assert_eq!(super::weight_distortion(-1000, luma, luma), -1000);
    let weighted = super::weight_distortion(-1000, chroma, luma);
    assert!(weighted < -1000, "{weighted}");
    assert_eq!(super::weight_distortion(i64::MIN, chroma, luma), i64::MIN);
    assert_eq!(super::weight_distortion(i64::MAX, chroma, luma), i64::MAX);
}

/// [`Choice::off`] clears all LR unit sizes and filter banks, and legal
/// tile bounds (`check_ru_size`) allow `512` on `4:4:4` and `256` on `4:2:0`.
#[test]
fn choice_off_clears_lr_params_and_check_ru_size_allows_444_512() {
    let seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 512,
        height: 512,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv444,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            loop_restoration: true,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let off = Choice::off(&FrameFilterParams {
        lr_luma_unit_size: Some(64),
        lr_luma_wiener_ns: Some(luma_probe().unwrap()),
        lr_chroma_unit_size: Some(64),
        ..FrameFilterParams::default()
    });
    assert!(off.lr_on.is_empty() && off.params.lr_luma_unit_size.is_none());
    assert!(off.params.lr_chroma_unit_size.is_none() && off.params.lr_luma_wiener_ns.is_none());
    let zero = one_class_bank(0, false, &[0; CHROMA_COEFFS]).unwrap();
    let core = build_key_frame_header(
        &seq,
        120,
        0,
        &FrameFilterParams {
            lr_luma_unit_size: Some(512),
            lr_luma_wiener_ns: Some(luma_probe().unwrap()),
            lr_chroma_unit_size: Some(512),
            lr_chroma_wiener_ns: [Some(choice(None, &zero)); 2],
            ..FrameFilterParams::default()
        },
        KeyFrameTxParams::default(),
        &FrameTiles::default(),
    )
    .unwrap();
    assert!(units_fit_tiles(&core, 512));
    assert_eq!(
        core.lr_params.unwrap().loop_restoration_size,
        [512, 512, 512]
    );
}

/// In frames whose sides leave a rest of a unit, with one tile and with several, the
/// sums over the units of the superblock size are those over the samples of each larger
/// unit, in luma and in chroma.
#[test]
fn larger_units_take_the_sums_of_the_units_they_cover() {
    for (width, height, tiles) in [(352, 288, 0), (424, 600, 0), (1368, 760, 0), (1000, 488, 1)] {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width,
            height,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                loop_restoration: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let zero = one_class_bank(0, false, &[0; CHROMA_COEFFS]).unwrap();
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            PlaneSize::new(width as usize, height as usize).unwrap(),
            PlaneRect::new(0, 0, width as usize, height as usize).unwrap(),
        )
        .unwrap();
        let units = |scale: u32| {
            let filters = FrameFilterParams {
                lr_luma_unit_size: Some(64 * scale),
                lr_luma_wiener_ns: Some(luma_probe().unwrap()),
                lr_chroma_unit_size: Some(32 * scale),
                lr_chroma_wiener_ns: [Some(choice(None, &zero)); 2],
                ..FrameFilterParams::default()
            };
            let tiles = FrameTiles {
                cols_log2: tiles,
                rows_log2: tiles,
                size_bytes: 4,
                ..FrameTiles::default()
            };
            let tx = KeyFrameTxParams::default();
            let core = build_key_frame_header(&seq, 120, 0, &filters, tx, &tiles).unwrap();
            let fits = units_fit_tiles(&core, 64 * scale);
            fits.then(|| Units::new(&seq, &core, info).unwrap())
        };
        let options = |units: &Units| -> Options {
            let sum = |blocks: &Vec<LrSourceBlock>| {
                let rects = blocks.iter().map(|block| block.rect);
                let samples = rects.flat_map(|r| {
                    (r.y()..r.y() + r.height())
                        .flat_map(move |y| (r.x()..r.x() + r.width()).map(move |x| (x, y)))
                });
                samples.map(|(x, y)| (x * 7 + y * 31) as i64 % 257).sum()
            };
            let deltas = units.blocks.iter().map(sum);
            deltas
                .map(|delta| vec![(None, 0), (Some(LrUnitType::WienerNs), delta)])
                .collect()
        };
        let small = units(1).unwrap();
        let small_options = options(&small);
        let mut sizes = 0;
        for scale in [2, 4, 8] {
            let Some(large) = units(scale) else {
                continue;
            };
            let input = (&small.coded[..], &small_options);
            let merged = merged_options(input, &large.coded, |_| scale as usize);
            assert!(merged == options(&large), "{width}x{height} scale {scale}");
            sizes += 1;
        }
        assert!(sizes > 0, "{width}x{height}");
    }
}

/// Merging 64-px luma unit stats and per-class stats into 256-px units on
/// wide (`512x128`) and tall (`128x512`) frames uses the unit-size `ratio = 4`
/// rather than a square-root unit-count approximation.
#[test]
fn merge_unit_stats_and_classes_preserve_exact_ratio_on_wide_grids() {
    for (width, height) in [(512, 128), (128, 512)] {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width,
            height,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                loop_restoration: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            PlaneSize::new(width as usize, height as usize).unwrap(),
            PlaneRect::new(0, 0, width as usize, height as usize).unwrap(),
        )
        .unwrap();
        let make_units = |unit_size: u32| {
            let filters = FrameFilterParams {
                lr_luma_unit_size: Some(unit_size),
                lr_luma_wiener_ns: Some(luma_probe().unwrap()),
                lr_chroma_unit_size: None,
                ..FrameFilterParams::default()
            };
            let core = build_key_frame_header(
                &seq,
                120,
                0,
                &filters,
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
            .unwrap();
            Units::new(&seq, &core, info).unwrap()
        };
        let (small, large) = (make_units(64), make_units(256));
        let large_luma: Vec<_> = large.coded.iter().filter(|(_, u)| u.plane == 0).collect();
        assert_eq!(large_luma.len(), 2, "{width}x{height}");
        let mut small_stats = Vec::new();
        let mut small_classes = Vec::new();
        let mut expected_singles = vec![crate::kernels::wiener::WienerStats::new(16); 2];
        let mut expected_class0 = vec![crate::kernels::wiener::WienerStats::new(16); 2];
        for &(_, u) in small.coded.iter().filter(|(_, u)| u.plane == 0) {
            let mut st = crate::kernels::wiener::WienerStats::new(16);
            let sample = i32::try_from(u.row * 17 + u.col * 3 + 5).unwrap();
            let feat = [sample];
            let features = [&feat[..]; 16];
            crate::kernels::wiener::accumulate_scalar(&features, &[sample + 1], &mut st);
            let dst_idx = usize::from(u.row >= 4 || u.col >= 4);
            expected_singles[dst_idx].add(&st);
            let raw = u8::try_from((u.row + u.col) % 2).unwrap();
            if raw == 0 {
                expected_class0[dst_idx].add(&st);
            }
            small_classes.push(vec![(raw, st.clone())]);
            small_stats.push(st);
        }
        let merged = merge_unit_stats(&small.coded, &small_stats, &large.coded, 4);
        assert_eq!(merged, expected_singles, "{width}x{height}");
        let (c_singles, totals, c_merged) =
            merge_unit_class_stats(&small.coded, &small_stats, &small_classes, &large.coded, 4);
        assert_eq!(c_singles, expected_singles, "{width}x{height}");
        for (dst_idx, unit_classes) in c_merged.iter().enumerate() {
            let found0 = unit_classes
                .iter()
                .find(|(k, _)| *k == 0)
                .map(|(_, st)| st.clone())
                .unwrap_or_else(|| crate::kernels::wiener::WienerStats::new(16));
            assert_eq!(
                found0, expected_class0[dst_idx],
                "{width}x{height} {dst_idx}"
            );
        }
        let mut total0 = crate::kernels::wiener::WienerStats::new(16);
        for st in &expected_class0 {
            total0.add(st);
        }
        assert_eq!(totals[0], total0, "{width}x{height}");
    }
}
