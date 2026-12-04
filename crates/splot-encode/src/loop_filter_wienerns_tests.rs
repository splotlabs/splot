// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The Wiener-NS normal equations read the § 7.20.2 source samples of the
//! decoder's restoration.

use splot_core::headers::frame::{CdefStrengthSet, CdefStrengthSets};
use splot_core::headers::frame::{
    CoreSeqView, EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
    build_encoder_sequence_header, build_key_frame_header,
};
use splot_core::headers::sequence::{BitDepthIdc, CdefOnSkipTxfm, ChromaFormatIdc, SuperblockSize};
use splot_decode::encoder_syntax::cdef_unit_grid;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneRect,
    PlaneSize,
};

use super::*;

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
/// of the output row, in luma samples (inclusive), clipped to the coded frame
/// as the decoder clips them.
#[derive(Clone, Copy)]
struct Extent {
    x: (isize, isize),
    y: (isize, isize),
    stripe: (isize, isize),
}

/// The `Extent` of the output row `row` of plane `sub_y` in the tile of luma
/// columns `cols` and rows `rows`, from § 7.20.1: the stripes of a tile start
/// 8 rows above each 64-row band of the tile.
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
        ((0, width - 1), (0, height - 1))
    };
    let x = (x.0 as isize, x.1.min(width - 1) as isize);
    let y = (y.0 as isize, y.1.min(height - 1) as isize);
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

/// § 7.20.3 `get_luma_sample` at chroma `(x, y)` from the luma planes, with
/// `MiRows` of the coded height.
fn luma_sample(
    luma: (&Plane, &Plane),
    (sub_x, sub_y): (u8, u8),
    (extent, height, cfl): (Extent, usize, u8),
    (x, y): (isize, isize),
) -> i32 {
    let last_y = (height.div_ceil(4) * 4) as isize - 1 - isize::from(sub_y);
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

/// A frame of `planes` (luma first) at `bit_depth` and `format`.
fn frame(
    (width, height): (usize, usize),
    (bit_depth, format): (BitDepth, PixelFormat),
    planes: &[Plane],
) -> DecodedFrame<u16> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        format,
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    let mut workspace = CurrentFrameWorkspace::new(info, 0).unwrap();
    for (plane, id) in planes.iter().zip([PlaneId::Y, PlaneId::U, PlaneId::V]) {
        let rows = plane.samples.len() / plane.width;
        let rect = PlaneRect::new(0, 0, plane.width, rows).unwrap();
        workspace
            .write_rect_with(
                crate::test_simd_backend(),
                id,
                rect,
                &plane.samples,
                plane.width,
            )
            .unwrap();
    }
    workspace.freeze().unwrap()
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

/// Every feature and target the luma and chroma normal equations take for
/// each unit is the one the § 7.20.2 and § 7.20.3 samples of the decoder's
/// restoration give: rows past a stripe read the deblocked frame, which here
/// differs from the CDEF output everywhere, and the stripes start again at
/// each tile row. 4:2:0, 4:2:2 and 4:4:4 at 8 and 10 bits, with one and two
/// tile rows, and with the filters across tile edges on and off.
#[test]
fn equations_read_the_restoration_source_samples() {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight, (0, 0), false, 0),
        (PixelFormat::Yuv420, BitDepth::Ten, (0, 1), false, 1),
        (PixelFormat::Yuv420, BitDepth::Eight, (1, 1), true, 2),
        (PixelFormat::Yuv422, BitDepth::Ten, (1, 1), false, 0),
        (PixelFormat::Yuv444, BitDepth::Ten, (0, 1), true, 0),
    ];
    for (format, bit_depth, tiles, across, cfl) in cases {
        check_equations(&Case {
            format,
            bit_depth,
            tiles,
            across,
            cfl,
        });
    }
}

/// The sequence and key frame headers of `case` for a `width x height`
/// frame with the filters of `filters`.
fn headers(
    case: &Case,
    (width, height): (usize, usize),
    filters: &FrameFilterParams,
) -> (SequenceHeader, FrameHeaderCore) {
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
            cdef_on_skip_txfm: CdefOnSkipTxfm::AlwaysOn,
            cfl: true,
            cfl_ds_filter: case.cfl,
            disable_loopfilters_across_tiles: case.across,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let core = build_key_frame_header(
        &CoreSeqView::from_sequence(&seq).unwrap(),
        120,
        0,
        filters,
        KeyFrameTxParams::default(),
        FrameTiles {
            cols_log2: case.tiles.0,
            rows_log2: case.tiles.1,
            size_bytes: 4,
            ..FrameTiles::default()
        },
    )
    .unwrap();
    (seq, core)
}

/// Luma and chroma Wiener-NS banks of `coeffs`, on units of 64 luma rows.
fn restoration(
    case: &Case,
    coeffs: (&[i16; LUMA_COEFFS], &[i16; CHROMA_COEFFS]),
) -> FrameFilterParams {
    let chroma_bank = choice(None, &one_class_bank(0, false, coeffs.1).unwrap());
    FrameFilterParams {
        lr_luma_unit_size: Some(64),
        lr_luma_wiener_ns: Some(choice(None, &one_class_bank(0, false, coeffs.0).unwrap())),
        lr_chroma_unit_size: Some(64 >> case.format.subsampling_y()),
        lr_chroma_wiener_ns: [Some(chroma_bank); 2],
        ..FrameFilterParams::default()
    }
}

fn check_equations(case: &Case) {
    let (width, height) = (136usize, 270usize);
    let (sub_x, sub_y) = (case.format.subsampling_x(), case.format.subsampling_y());
    let chroma_size = (width.div_ceil(1 << sub_x), height.div_ceil(1 << sub_y));
    let filters = restoration(case, (&[0; LUMA_COEFFS], &[0; CHROMA_COEFFS]));
    let (seq, core) = headers(case, (width, height), &filters);
    let info = core.tile_info.as_ref().unwrap();
    assert_eq!(info.mi_row_starts.len(), usize::from(case.tiles.1) + 2);
    let max = case.bit_depth.max_sample();
    let planes = |seed: usize| -> Vec<Plane> {
        let mut planes = vec![texture((width, height), seed, max)];
        for k in 1..3 {
            planes.push(texture(chroma_size, seed + k, max));
        }
        planes
    };
    let (curr, cdef, original) = (planes(1), planes(7), planes(13));
    let sources = Sources {
        curr: &frame((width, height), (case.bit_depth, case.format), &curr),
        cdef: &frame((width, height), (case.bit_depth, case.format), &cdef),
        syntax: &FilterSyntax::default(),
    };
    let chroma = ChromaLuma {
        backend: crate::test_simd_backend(),
        cfl: case.cfl,
        subsampling: (sub_x, sub_y),
        mi_rows: height.div_ceil(4),
        bit_depth: case.bit_depth,
    };
    let units = Units::new(&seq, &core).unwrap();
    let mut scratch = WienerNsChromaScratch::default();
    let mut checked = [0usize; 3];
    for &(layout, unit) in &units.coded {
        let tile = (
            info.mi_col_starts[layout % (info.mi_col_starts.len() - 1)] as usize * 4
                ..info.mi_col_starts[layout % (info.mi_col_starts.len() - 1) + 1] as usize * 4,
            info.mi_row_starts[layout / (info.mi_col_starts.len() - 1)] as usize * 4
                ..info.mi_row_starts[layout / (info.mi_col_starts.len() - 1) + 1] as usize * 4,
        );
        let (sub, size) = if unit.plane == 0 {
            ((0, 0), (width, height))
        } else {
            ((sub_x, sub_y), chroma_size)
        };
        let plane = (&curr[unit.plane], &cdef[unit.plane]);
        let luma = (&curr[0], &cdef[0]);
        let id = [PlaneId::Y, PlaneId::U, PlaneId::V][unit.plane];
        let size = PlaneSize::new(size.0, size.1).unwrap();
        for block in units.layouts[layout]
            .unit_sources(unit, sources.cdef.info())
            .unwrap()
        {
            let radius = if unit.plane == 0 {
                LUMA_RADIUS
            } else {
                CHROMA_RADIUS
            };
            let region = Region::new(sources, id, &block, radius).unwrap();
            let luma_region = (unit.plane > 0).then(|| {
                chroma
                    .region(sources, &block, &region, &mut scratch)
                    .unwrap()
            });
            for (y, span) in block_rows(&block, size) {
                let extent = extent((y, sub.1), tile.clone(), case.across, (width, height));
                let s = |x: usize, (dy, dx): (isize, isize)| {
                    source_sample(plane, sub, extent, (x as isize + dx, y as isize + dy))
                };
                let row = &original[unit.plane].samples[y * size.width()..];
                let expected_target: Vec<i32> = span
                    .clone()
                    .map(|x| i32::from(row[x]) - s(x, (0, 0)))
                    .collect();
                let pair = |(dy, dx): (isize, isize)| -> Vec<i32> {
                    span.clone()
                        .map(|x| s(x, (dy, dx)) + s(x, (-dy, -dx)) - 2 * s(x, (0, 0)))
                        .collect()
                };
                let mut target = Vec::new();
                let context = format!("plane {} row {y} {span:?}", unit.plane);
                if unit.plane == 0 {
                    let mut features: [Vec<i32>; LUMA_COEFFS] = Default::default();
                    luma_row(&region, y, span.clone(), row, (&mut features, &mut target));
                    assert_eq!(target, expected_target, "{context}");
                    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_Y_PAIRS.iter().enumerate() {
                        assert_eq!(features[k], pair((dy, dx)), "{context} pair {k}");
                    }
                } else {
                    region.target(y, span.clone(), row, &mut target);
                    assert_eq!(target, expected_target, "{context}");
                    let luma_region = luma_region.as_ref().unwrap();
                    let l = |x: usize, (dy, dx): (isize, isize)| {
                        luma_sample(
                            luma,
                            (sub_x, sub_y),
                            (extent, height, case.cfl),
                            (x as isize + dx, y as isize + dy),
                        )
                    };
                    let mut out = Vec::new();
                    for (k, &(dy, dx, _)) in WIENER_NS_CONFIG_UV.iter().enumerate() {
                        if k % 2 == 0 {
                            region.pair(y, span.clone(), (dy, dx), &mut out);
                            assert_eq!(out, pair((dy, dx)), "{context} pair {k}");
                        }
                        luma_region.diff(y, span.clone(), (dy, dx), &mut out);
                        let expected: Vec<i32> = span
                            .clone()
                            .map(|x| l(x, (dy, dx)) - l(x, (0, 0)))
                            .collect();
                        assert_eq!(out, expected, "{context} luma tap {k}");
                    }
                }
                checked[unit.plane] += span.len();
            }
        }
    }
    let luma_samples = width * height;
    let chroma_samples = chroma_size.0 * chroma_size.1;
    assert_eq!(checked, [luma_samples, chroma_samples, chroma_samples]);
}

/// A restoration candidate gives the frame the decoder makes of the full
/// chain: with CDEF on, the deblocked rows past each stripe differ from the
/// CDEF output, and the candidate reads them as the decoder does, so every
/// unit's error equals the error of the real recon. 4:2:0 8-bit with two
/// tile rows and 4:4:4 10-bit with the filters kept inside the tiles.
#[test]
fn candidates_restore_like_the_full_chain() {
    for case in [
        Case {
            format: PixelFormat::Yuv420,
            bit_depth: BitDepth::Eight,
            tiles: (0, 1),
            across: false,
            cfl: 0,
        },
        Case {
            format: PixelFormat::Yuv444,
            bit_depth: BitDepth::Ten,
            tiles: (1, 1),
            across: true,
            cfl: 0,
        },
    ] {
        check_candidate(&case);
    }
}

fn check_candidate(case: &Case) {
    let (width, height) = (136usize, 200usize);
    let (sub_x, sub_y) = (case.format.subsampling_x(), case.format.subsampling_y());
    let chroma_size = (width.div_ceil(1 << sub_x), height.div_ceil(1 << sub_y));
    let mut luma = [0i16; LUMA_COEFFS];
    luma[..6].copy_from_slice(&[12, 9, 6, 4, -3, 2]);
    let mut chroma = [0i16; CHROMA_COEFFS];
    chroma[..6].copy_from_slice(&[10, 8, 3, -2, 4, 2]);
    let filters = FrameFilterParams {
        cdef_damping: 4,
        cdef_on_skip: true,
        cdef_strengths: CdefStrengthSets::from_slice(&[CdefStrengthSet {
            y_pri_strength: 12,
            y_sec_strength: 4,
            uv_pri_strength: 8,
            uv_sec_strength: 2,
        }])
        .unwrap(),
        ..restoration(case, (&luma, &chroma))
    };
    let (seq, core) = headers(case, (width, height), &filters);
    let max = case.bit_depth.max_sample();
    let mut planes = vec![texture((width, height), 3, max)];
    for k in 1..3 {
        planes.push(texture(chroma_size, 3 + k, max));
    }
    let recon = frame((width, height), (case.bit_depth, case.format), &planes);
    let recorder = FilterRecorder::new(&seq, &core).unwrap();
    let (rows, cols) = cdef_unit_grid((height.div_ceil(4), width.div_ceil(4)));
    let syntax = FilterSyntax {
        cdef_indices: vec![Some(0); rows * cols],
        ..FilterSyntax::default()
    };
    let decisions = (&syntax.cdef_indices[..], &syntax.ccso_blocks[..], None);
    let units = Units::new(&seq, &core).unwrap();
    let lr_on: Vec<_> = (0..3)
        .flat_map(|plane| units.all(plane, LrUnitType::WienerNs))
        .collect();
    let off = apply_loop_filters(&seq, &core, &recorder, &recon, decisions, &[]).unwrap();
    let full = apply_loop_filters(&seq, &core, &recorder, &recon, decisions, &lr_on).unwrap();
    let sources = Sources {
        curr: &recon,
        cdef: &off,
        syntax: &syntax,
    };
    let candidate = restore(&seq, &recorder, &core, sources, &lr_on).unwrap();
    let cdef_off = FrameFilterParams {
        cdef_strengths: CdefStrengthSets::empty(),
        ..filters
    };
    let (_, cdef_off) = headers(case, (width, height), &cdef_off);
    let approximation =
        apply_loop_filters(&seq, &cdef_off, &recorder, &off, (&[], &[], None), &lr_on).unwrap();
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let samples = |frame: &DecodedFrame<u16>| {
            let plane = frame.plane(id).unwrap();
            let size = if id == PlaneId::Y {
                (width, height)
            } else {
                chroma_size
            };
            (0..size.1)
                .flat_map(|y| {
                    let row = y * plane.stride_samples();
                    plane.samples()[row..row + size.0].to_vec()
                })
                .collect::<Vec<u16>>()
        };
        assert_ne!(
            samples(&off),
            samples(&recon),
            "{id:?}: CDEF changes the plane"
        );
        assert_ne!(
            samples(&approximation),
            samples(&full),
            "{id:?}: the deblocked rows past a stripe matter"
        );
        assert!(
            samples(&candidate) == samples(&full),
            "{id:?}: candidate differs from the recon"
        );
    }
}
