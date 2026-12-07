// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::optflow::LumaReference;
use super::super::tests::{frame_for, workspace_for};
use super::*;
use crate::pipeline::frame_progress::PublishedFrame;
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use splot_recon::{BitDepth, DecodedFrame, PixelFormat};

const WIDTH: usize = 64;
const HEIGHT: usize = 48;

#[test]
fn tip_sad_matches_scalar_random_extreme_and_masked_inputs() {
    fn sample_index(x: i32, y: i32) -> usize {
        (y * 16 + x) as usize
    }

    fn scalar_sad(a: &[u16; 256], b: &[u16; 256], dx: i32, dy: i32) -> u32 {
        let mut sad = 0;
        for y in (2..14).step_by(2) {
            for x in 2..14 {
                sad += u32::from(
                    a[sample_index(x + dx, y + dy)].abs_diff(b[sample_index(x - dx, y - dy)]),
                );
            }
        }
        sad
    }

    crate::test_support::with_auto_backend!(backend => {
        let mut seed = 0xd1b5_4a32u32;
        for max in [255u16, 1023] {
            let mut sample = || {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as u16 & max
            };
            let check = |a: &[u16; 256], b: &[u16; 256], dx, dy| {
                let actual = splot_core::with_simd!(backend, simd => tip_refinemv_sad(simd, a, b, dx, dy));
                assert_eq!(actual, scalar_sad(a, b, dx, dy), "max={max}, dx={dx}, dy={dy}");
            };
            for dy in -2..=2 {
                for dx in -2..=2 {
                    check(&[0; 256], &[max; 256], dx, dy);
                    check(&[max; 256], &[0; 256], dx, dy);

                    let mut a = [0; 256];
                    let mut b = [max; 256];
                    for y in (2..14).step_by(2) {
                        for x in 2..14 {
                            let value = sample();
                            a[sample_index(x + dx, y + dy)] = value;
                            b[sample_index(x - dx, y - dy)] = value;
                        }
                    }
                    check(&a, &b, dx, dy);
                    for _ in 0..16 {
                        let a = core::array::from_fn(|_| sample());
                        let b = core::array::from_fn(|_| sample());
                        check(&a, &b, dx, dy);
                    }
                }
            }
        }
    });
}

fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

/// A reference whose luma is a textured base plus `edits` of `(x, y, delta)`.
fn reference<T: ReconSample>(
    bit_depth: BitDepth,
    edits: &[(usize, usize, u16)],
) -> DecodedFrame<T> {
    let max = usize::from(bit_depth.max_sample());
    let mut luma: Vec<u16> = (0..WIDTH * HEIGHT)
        .map(|i| ((i * 37 + i / WIDTH * 11) % (max / 2)) as u16)
        .collect();
    for &(x, y, delta) in edits {
        luma[y * WIDTH + x] += delta;
    }
    frame(bit_depth, luma)
}

/// A smooth luma ramp moved `dx` samples left, so optical flow sees motion.
fn ramp<T: ReconSample>(bit_depth: BitDepth, dx: usize) -> DecodedFrame<T> {
    let luma = (0..WIDTH * HEIGHT).map(|i| (2 * (i % WIDTH + dx) + i / WIDTH) as u16);
    frame(bit_depth, luma.collect())
}

fn frame<T: ReconSample>(bit_depth: BitDepth, luma: Vec<u16>) -> DecodedFrame<T> {
    let sample = |value: u16| T::try_from_u16(value).expect("sample");
    let chroma = vec![sample(64); (WIDTH / 2) * (HEIGHT / 2)];
    frame_for(
        bit_depth,
        PixelFormat::Yuv420,
        WIDTH,
        HEIGHT,
        luma.into_iter().map(sample).collect(),
        chroma.clone(),
        chroma,
    )
}

#[derive(Clone, Copy)]
struct Case {
    x: usize,
    mv: MotionVector,
    search: bool,
    refine: bool,
    threshold: Option<u32>,
    fast: bool,
}

fn check<T: ReconSample>(references: &[DecodedFrame<T>; 2], case: Case) {
    check_at(
        references.each_ref().map(ReferenceSamples::settled),
        16,
        case,
    );
}

/// Compares the fast cell of the unit at (`case.x`, `y`) with the full path,
/// and checks whether the fast path decided it.
fn check_at<T: ReconSample>(references: [ReferenceSamples<'_, T>; 2], y: usize, case: Case) {
    let bit_depth = references[0].info().bit_depth();
    let mut workspace = workspace_for::<T>(bit_depth, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let sink = CurrentFrameSurface::Frame(&mut workspace);
    let offset = ByteOffset::new(0);
    let rect = McBlockRect::from_luma_rect(case.x, y, 8, 8);
    let mvs = [case.mv; 2];
    let block = unit_block(references, rect, mvs, case);
    let (fast, full) = crate::test_support::with_auto_backend!(backend => {
        let fast = TipFullpelViews::new(&sink, &block, (rect, mvs), offset)
            .expect("views")
            .motion_cell(backend, &sink, &block, (rect, mvs))
            .expect("fast cell");
        let mut luma = LumaReference::pair(sink.info(), &block, offset);
        let full = if block.search_refinemv && search_range_allowed(mvs) {
            tip_refinemv_optflow_motion_cell(
                backend,
                &block,
                (block.rect, [block.mv0, block.mv1]),
                &mut TipSearchScratch::default(),
                &mut luma,
                &mut Default::default(),
            )
            .expect("refined cell")
            .expect("searched unit")
        } else {
            super::super::optflow::tip_unit_motion_cell(
                backend,
                &sink,
                &block,
                (block.rect, [block.mv0, block.mv1]),
                &mut luma,
            )
            .expect("unit cell")
        };
        (fast, full)
    });
    assert_eq!(
        fast.is_some(),
        case.fast,
        "{bit_depth:?} x {} {:?}",
        case.x,
        case.mv
    );
    if let Some(fast) = fast {
        assert_eq!(fast, full, "{bit_depth:?} x {} {:?}", case.x, case.mv);
    }
}

fn unit_block<T: ReconSample>(
    references: [ReferenceSamples<'_, T>; 2],
    rect: McBlockRect,
    mvs: [MotionVector; 2],
    case: Case,
) -> CompoundMcBlock<'_, T> {
    InterBlockParams::compound_average(
        references[0],
        references[1],
        rect,
        mvs[0],
        mvs[1],
        InterpolationFilter::EightTap,
        CompoundBlend::default(),
    )
    .with_optflow_distances(Some([1, -1]))
    .with_optflow_sad_threshold(case.threshold)
    .with_refinemv(case.refine)
    .with_refinemv_search(case.search)
    .into_compound()
    .expect("compound block")
}

/// Covers both paths at plane and refine-window edges, a subpel candidate,
/// no SAD threshold, an optical-flow SAD on each side of the threshold (one
/// sample of row `Y + 1`, outside the centre rows) and a centre SAD on each
/// side of 288 (row `Y - 2`, outside the 8x8 rows; 328 keeps the candidates).
fn fast_cells_match_the_full_path<T: ReconSample>(bit_depth: BitDepth) {
    let shift = u16::from(bit_depth.bits() - 8);
    let base = |search, refine, threshold, fast| Case {
        x: 16,
        mv: mv(0, 0),
        search,
        refine,
        threshold,
        fast,
    };
    let still = [
        reference::<T>(bit_depth, &[]),
        reference::<T>(bit_depth, &[]),
    ];
    for case in [
        base(true, true, Some(6), true),
        base(false, true, Some(6), true),
        base(false, false, Some(6), true),
        base(true, true, None, true),
        base(false, true, None, true),
        base(false, false, None, true),
        Case {
            mv: mv(0, 4),
            ..base(true, true, Some(6), false)
        },
        Case {
            mv: mv(0, 4),
            ..base(false, false, Some(6), false)
        },
        Case {
            mv: mv(-8, -14 * 8),
            ..base(true, true, Some(6), true)
        },
        Case {
            mv: mv(-8, -15 * 8),
            ..base(true, true, Some(6), false)
        },
        Case {
            mv: mv(8, -16 * 8),
            ..base(false, true, Some(6), true)
        },
        Case {
            mv: mv(8, -17 * 8),
            ..base(false, true, Some(6), false)
        },
        Case {
            mv: mv(-2 * 8, 0),
            ..base(false, false, Some(6), true)
        },
        Case {
            mv: mv(23 * 8, 38 * 8),
            ..base(true, true, Some(6), true)
        },
        Case {
            mv: mv(23 * 8, 39 * 8),
            ..base(true, true, Some(6), false)
        },
        Case {
            mv: mv(24 * 8, 38 * 8),
            ..base(true, true, Some(6), true)
        },
        Case {
            mv: mv(-17 * 8, 0),
            ..base(true, true, Some(6), true)
        },
        Case {
            mv: mv(-40 * 8, 8),
            ..base(true, true, None, true)
        },
        Case {
            mv: mv(0, 40 * 8),
            ..base(false, true, Some(6), true)
        },
        Case {
            mv: mv(0, 41 * 8),
            ..base(false, false, Some(6), false)
        },
        Case {
            mv: mv(28 * 8, 0),
            ..base(false, true, Some(6), true)
        },
        Case {
            mv: mv(-19 * 8, 0),
            ..base(false, false, None, true)
        },
    ] {
        check(&still, case);
    }
    for delta in [5u16, 6] {
        let refs = [
            reference::<T>(bit_depth, &[]),
            reference::<T>(bit_depth, &[(19, 17, delta << shift)]),
        ];
        check(&refs, base(true, true, Some(6), true));
        check(&refs, base(false, true, Some(6), true));
    }
    let refs = [ramp::<T>(bit_depth, 0), ramp::<T>(bit_depth, 1)];
    for threshold in [Some(6), None] {
        check(&refs, base(true, true, threshold, true));
    }
    for (refine, threshold) in [(true, Some(6)), (false, Some(6)), (false, None)] {
        for row in [0, -19 * 8, 28 * 8] {
            check(
                &refs,
                Case {
                    mv: mv(row, 0),
                    ..base(false, refine, threshold, true)
                },
            );
        }
    }
    for (total, fast) in [(328u16, true), (329, false)] {
        let edits = [
            (14, 14, 128 << shift),
            (16, 14, 128 << shift),
            (18, 14, (total - 256) << shift),
        ];
        let refs = [
            reference::<T>(bit_depth, &[]),
            reference::<T>(bit_depth, &edits),
        ];
        check(&refs, base(true, true, Some(6), fast));
    }
}

#[test]
fn tip_fullpel_cells_match_the_full_path() {
    fast_cells_match_the_full_path::<u8>(BitDepth::Eight);
    fast_cells_match_the_full_path::<u16>(BitDepth::Ten);
}

/// The slot of the texture of [`reference`] with only its first `rows` rows
/// published, as a frame-parallel reference still filtering below them, and
/// its writer.
fn partly_published(rows: usize) -> (RefFrameSlot<u8>, FrameSlotWriter<u8>) {
    let texture = reference::<u8>(BitDepth::Eight, &[]);
    let (slot, writer) = RefFrameSlot::pending(texture.info()).expect("pending slot");
    let progress = writer.progress_handle();
    progress
        .begin(&[(0, rows), (rows, HEIGHT)])
        .expect("stripes");
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let mut target = lease.take_target().expect("stripe target");
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let source = texture.plane(plane).expect("plane");
        let (src_samples, src_stride) = (source.samples(), source.stride_samples());
        let mut destination = target.take(plane).expect("plane target");
        let (width, dst_stride) = (destination.width(), destination.stride());
        let samples = destination.u8_samples_mut().expect("8-bit stripe");
        for (row, dst) in samples.chunks_exact_mut(dst_stride).enumerate() {
            dst[..width].copy_from_slice(&src_samples[row * src_stride..row * src_stride + width]);
        }
    }
    assert!(lease.submit());
    (slot, writer)
}

/// Units inside a 24-row published prefix match the full path; a unit
/// whose rows pass it falls back, through views built for an earlier unit.
#[test]
fn tip_fullpel_cells_read_only_the_published_prefix() {
    let (slot, _writer) = partly_published(24);
    let published = PublishedFrame::of_slot(&slot).expect("published frame");
    let references = [ReferenceSamples::publishing(&published); 2];
    let case = |mv, search, fast| Case {
        x: 16,
        mv,
        search,
        refine: true,
        threshold: Some(6),
        fast,
    };
    check_at(references, 8, case(mv(0, 0), true, true));
    check_at(references, 8, case(mv(0, 0), false, true));
    let mut workspace = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let sink = CurrentFrameSurface::Frame(&mut workspace);
    let first = McBlockRect::from_luma_rect(16, 8, 8, 8);
    let past = McBlockRect::from_luma_rect(16, 16, 8, 8);
    let still = [mv(0, 0); 2];
    let block = unit_block(references, first, still, case(mv(0, 0), false, true));
    let views =
        TipFullpelViews::new(&sink, &block, (first, still), ByteOffset::new(0)).expect("views");
    for mvs in [[mv(8, 0); 2], [mv(0, 0), mv(8, 0)]] {
        let fast = crate::test_support::with_auto_backend!(backend => {
            views.motion_cell(backend, &sink, &block, (past, mvs))
        });
        assert_eq!(fast.expect("fast cell"), None, "{mvs:?}");
    }
}

/// A luma reference reuses its view only for rows the view has published: a
/// later unit past them fails as a unit with its own view does.
#[test]
fn luma_reference_refetches_views_past_the_published_prefix() {
    let (slot, _writer) = partly_published(24);
    let published = PublishedFrame::of_slot(&slot).expect("published frame");
    let reference = ReferenceSamples::publishing(&published);
    let workspace = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let info = workspace.info();
    let offset = ByteOffset::new(0);
    let predict = |luma: &mut LumaReference<'_, u8>, y: usize| {
        let rect = McBlockRect::from_luma_rect(16, y, 8, 8);
        let mut output = [0u16; 64];
        crate::test_support::with_auto_backend!(backend => {
            super::super::optflow::initial_luma_prediction::<_, 0>(
                backend,
                luma,
                rect,
                mv(3, 5),
                InterpolationFilter::Bilinear,
                None,
                None,
                &mut output,
            )
        })
        .map(|()| output)
    };
    let mut cached = LumaReference::new(info, reference, offset);
    let inside = predict(&mut cached, 8).expect("inside the prefix");
    let fresh = predict(&mut LumaReference::new(info, reference, offset), 8);
    assert_eq!(fresh.expect("fresh view"), inside);
    assert!(predict(&mut cached, 24).is_err(), "rows past the prefix");
    assert!(predict(&mut LumaReference::new(info, reference, offset), 24).is_err());
}

/// The refine-MV search predicts only the centre of its padded predictions
/// first; those samples must equal the centre of the whole prediction, at
/// frame and refine-window edges and at every filter phase.
fn centre_predictions_match_the_whole_prediction<T: ReconSample>(bit_depth: BitDepth) {
    let references = [reference::<T>(bit_depth, &[]), ramp::<T>(bit_depth, 3)];
    let mut workspace = workspace_for::<T>(bit_depth, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let sink = CurrentFrameSurface::Frame(&mut workspace);
    let offset = ByteOffset::new(0);
    for reference in &references {
        let reference = ReferenceSamples::settled(reference);
        for (x, y, mv) in [
            (16, 8, mv(3, 5)),
            (0, 0, mv(-9, -13)),
            (40, 24, mv(7, -1)),
            (8, 16, mv(-44, 60)),
            (24, 16, mv(0, 0)),
        ] {
            let rect = McBlockRect::from_luma_rect(x, y, 24, 24);
            let area = Some((mv, 16, 16));
            let filter = InterpolationFilter::Bilinear;
            let (mut whole, mut centre) = ([0u16; 576], [u16::MAX; 576]);
            let mut luma = LumaReference::new(sink.info(), reference, offset);
            crate::test_support::with_auto_backend!(backend => {
                super::super::optflow::initial_luma_prediction::<_, 0>(
                    backend, &mut luma, rect, mv, filter, area, None, &mut whole,
                )
            })
            .expect("whole prediction");
            crate::test_support::with_auto_backend!(backend => {
                super::super::optflow::initial_luma_prediction::<_, 2>(
                    backend,
                    &mut luma,
                    rect,
                    mv,
                    filter,
                    area,
                    None,
                    &mut centre,
                )
            })
            .expect("centre prediction");
            for (index, (&whole, &centre)) in whole.iter().zip(&centre).enumerate() {
                let inside = [index / 24, index % 24].iter().all(|v| (2..22).contains(v));
                let want = if inside { whole } else { u16::MAX };
                assert_eq!(centre, want, "{bit_depth:?} {x} {y} {mv:?} {index}");
            }
        }
    }
}

#[test]
fn refinemv_centre_predictions_match_the_whole_prediction() {
    centre_predictions_match_the_whole_prediction::<u8>(BitDepth::Eight);
    centre_predictions_match_the_whole_prediction::<u16>(BitDepth::Ten);
}

/// The search-window kernel matches the general bilinear prediction for
/// every phase pair, both sample widths and windows at the plane edges,
/// and declines a window whose bounds or published rows differ.
#[test]
fn search_window_matches_the_general_bilinear_prediction() {
    fn check<T: ReconSample>(samples: &[T], bit_depth: BitDepth, size: usize) {
        let (width, height) = (40, 36);
        let view = PlaneSlice::from_contiguous(samples, width, height).expect("view");
        let inner = size as i32 - 1;
        let params = |x0: i32, y0: i32, h: i32, v: i32| SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            w: size,
            h: size,
            start_x: (x0 << 10) + (h << 6),
            start_y: (y0 << 10) + (v << 6),
            step_x: 1 << 10,
            step_y: 1 << 10,
            first_x: x0 + 1,
            first_y: y0 + 1,
            last_x: x0 + inner,
            last_y: y0 + inner,
            bit_depth,
        };
        let edge = (width as i32 - 1 - inner, height as i32 - 1 - inner);
        crate::test_support::with_auto_backend!(backend => {
            for (x0, y0) in [(-1, -1), (5, 3), edge] {
                for (h, v) in (0..16).flat_map(|h| (0..16).map(move |v| (h, v))) {
                    let params = params(x0, y0, h, v);
                    let mut want = vec![0u16; size * size];
                    splot_recon::subpel_predict_block_strided_into_with(
                        backend, &view, &params, &mut want, size,
                    )
                    .expect("general prediction");
                    let mut got = vec![0x5a5au16; size * size];
                    assert!(bilinear_search_window(backend, &view, &params, &mut got));
                    assert_eq!(got, want, "{size}: {x0},{y0} phases {h},{v}");
                }
            }
            let mut output = vec![0u16; size * size];
            let mut wide = params(5, 3, 3, 5);
            wide.last_x += 1;
            assert!(!bilinear_search_window(backend, &view, &wide, &mut output));
            let outside = params(edge.0 + 1, edge.1, 3, 5);
            assert!(!bilinear_search_window(
                backend,
                &view,
                &outside,
                &mut output
            ));
            assert!(!bilinear_search_window(
                backend,
                &view,
                &params(-2, 3, 3, 5),
                &mut output
            ));
        });
    }
    let wide: Vec<u16> = (0..40 * 36)
        .map(|index| ((index * 7919 + index / 40 * 104_729) % 1024) as u16)
        .collect();
    let narrow: Vec<u8> = wide.iter().map(|&sample| (sample >> 2) as u8).collect();
    for size in [16, 24] {
        check(&wide, BitDepth::Ten, size);
        check(&narrow, BitDepth::Eight, size);
    }
}

/// The unclamped 8x8 kernel matches the general bilinear prediction for every
/// phase pair inside the plane and declines blocks whose taps would clamp.
#[test]
fn unclamped_8x8_matches_the_general_bilinear_prediction() {
    let (width, height) = (40usize, 36usize);
    let samples: Vec<u16> = (0..width * height)
        .map(|index| ((index * 7919 + index / width * 104_729) % 1024) as u16)
        .collect();
    let view = PlaneSlice::from_contiguous(&samples, width, height).expect("view");
    let params = |x0: i32, y0: i32, h: i32, v: i32| SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        w: 8,
        h: 8,
        start_x: (x0 << 10) + (h << 6),
        start_y: (y0 << 10) + (v << 6),
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x: x0 - 3,
        first_y: y0 - 3,
        last_x: x0 + 11,
        last_y: y0 + 11,
        bit_depth: BitDepth::Ten,
    };
    crate::test_support::with_auto_backend!(backend => {
        for (x0, y0) in [(0, 0), (9, 4), (31, 27)] {
            for (h, v) in (0..16).flat_map(|h| (0..16).map(move |v| (h, v))) {
                let params = params(x0, y0, h, v);
                let mut want = [0u16; 64];
                splot_recon::subpel_predict_block_strided_into_with(
                    backend, &view, &params, &mut want, 8,
                )
                .expect("general prediction");
                let mut got = [0x5a5au16; 64];
                assert!(bilinear_search_window(backend, &view, &params, &mut got));
                assert_eq!(got, want, "{x0},{y0} phases {h},{v}");
            }
        }
        let mut output = [0u16; 64];
        let mut tight = params(9, 4, 3, 5);
        tight.last_x = 9 + 7;
        assert!(!bilinear_search_window(backend, &view, &tight, &mut output));
        assert!(!bilinear_search_window(
            backend,
            &view,
            &params(32, 4, 3, 5),
            &mut output
        ));
        assert!(!bilinear_search_window(
            backend,
            &view,
            &params(-1, 4, 3, 5),
            &mut output
        ));
    });
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_bilinear() {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    fn run<T: ReconSample>(bit_depth: BitDepth) {
        let samples: Vec<_> = (0..40 * 36)
            .map(|i| T::try_from_u16(((i * 7919) as u16) & bit_depth.max_sample()).unwrap())
            .collect();
        let view = PlaneSlice::from_contiguous(&samples, 40, 36).unwrap();
        for size in [8, 16, 24] {
            let params = SubpelPredictParams {
                interp: InterpolationFilter::Bilinear,
                w: size,
                h: size,
                start_x: (4 << 10) + (7 << 6),
                start_y: (4 << 10) + (3 << 6),
                step_x: 1 << 10,
                step_y: 1 << 10,
                first_x: if size == 8 { 0 } else { 5 },
                first_y: if size == 8 { 0 } else { 5 },
                last_x: 4 + size as i32 - i32::from(size != 8),
                last_y: 4 + size as i32 - i32::from(size != 8),
                bit_depth,
            };
            let mut out = vec![0; size * size];
            let backend = crate::kernel_backend::selected_backend().backend();

            let mut predict = || {
                bilinear_search_window(
                    backend,
                    black_box(&view),
                    black_box(&params),
                    black_box(&mut out),
                )
            };
            assert!(predict());
            measure(
                &format!("refinemv/bilinear/{bit_depth:?}/{size}x{size}"),
                || {
                    black_box(predict());
                },
            );
        }
    }
    run::<u8>(BitDepth::Eight);
    run::<u16>(BitDepth::Ten);
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_search() {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    const N: usize = TIP_PREDICTION_SIZE * TIP_PREDICTION_SIZE;
    for depth in [splot_recon::BitDepth::Eight, splot_recon::BitDepth::Ten] {
        let samples = |bias: usize| -> [u16; N] {
            core::array::from_fn(|i| ((i * 73 + bias) & usize::from(depth.max_sample())) as u16)
        };
        let (left, right) = (samples(0), samples(137));
        let backend = crate::kernel_backend::selected_backend().backend();
        splot_core::with_simd!(backend, simd => {
            measure(&format!("tip/neighbour-search/{depth:?}"), || {
                black_box(search_tip_refinemv_offset(
                    simd,
                    black_box(&left),
                    black_box(&right),
                    u32::MAX,
                    depth,
                ));
            });
            measure(&format!("tip/sad/{depth:?}"), || {
                black_box(tip_refinemv_sad(
                    simd,
                    black_box(&left),
                    black_box(&right),
                    0,
                    0,
                ));
            });
        });
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_sad_rows() {
    use crate::kernel_timing::measure;
    use std::hint::black_box;

    fn rows<const W: usize>(backend: splot_core::simd::SimdBackend, max: u16) {
        let left: Vec<_> = (0..W * 8).map(|i| (i * 191) as u16 & max).collect();
        let right: Vec<_> = left.iter().rev().copied().collect();
        measure(&format!("refinemv/sad/{max}/{W}x8"), || {
            black_box(sad_rows::<W>(
                backend,
                black_box(&left)
                    .chunks_exact(W)
                    .zip(black_box(&right).chunks_exact(W)),
                max,
            ));
        });
    }
    let backend = crate::kernel_backend::selected_backend().backend();

    for max in [255, 1023] {
        rows::<8>(backend, max);
        rows::<12>(backend, max);
    }
    let pack = |bytes: &[u8; 12]| {
        [
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u64::from(u32::from_le_bytes(bytes[8..12].try_into().unwrap())),
        ]
    };
    let rows: [([u64; 2], [u64; 2]); 6] = core::array::from_fn(|r| {
        let left: [u8; 12] = core::array::from_fn(|i| ((r * 13 + i) * 191) as u8);
        let right: [u8; 12] = core::array::from_fn(|i| ((r * 17 + i) * 79) as u8);
        (pack(&left), pack(&right))
    });
    measure("refinemv/byte-sad/12x6", || {
        black_box(splot_core::with_simd!(backend, simd => byte_sad_12x6(simd, black_box(&rows))));
    });
}

#[test]
fn byte_sad_12x6_matches_scalar_oracle_across_patterns() {
    type Grid = [[u8; 12]; 6];
    let pack = |bytes: &[u8; 12]| {
        [
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u64::from(u32::from_le_bytes(bytes[8..12].try_into().unwrap())),
        ]
    };
    let oracle = |left: &Grid, right: &Grid| -> u32 {
        left.iter()
            .zip(right)
            .flat_map(|(a, b)| a.iter().zip(b))
            .map(|(&a, &b)| u32::from(a.abs_diff(b)))
            .sum()
    };
    let mut seed = 0x5EED_CAFE_1234_5678u64;
    let mut next_u8 = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 56) as u8
    };
    let cases: [(Grid, Grid); 5] = [
        ([[0u8; 12]; 6], [[0u8; 12]; 6]),
        ([[u8::MAX; 12]; 6], [[0u8; 12]; 6]),
        ([[u8::MAX; 12]; 6], [[u8::MAX; 12]; 6]),
        (
            core::array::from_fn(|r| {
                core::array::from_fn(|c| if (r + c) & 1 == 0 { 0 } else { u8::MAX })
            }),
            core::array::from_fn(|r| {
                core::array::from_fn(|c| if (r + c) & 1 == 0 { u8::MAX } else { 0 })
            }),
        ),
        (
            core::array::from_fn(|_| core::array::from_fn(|_| next_u8())),
            core::array::from_fn(|_| core::array::from_fn(|_| next_u8())),
        ),
    ];
    crate::test_support::with_auto_backend!(backend => {
        for (left, right) in &cases {
            let packed = core::array::from_fn(|r| (pack(&left[r]), pack(&right[r])));
            let actual = splot_core::with_simd!(backend, simd => byte_sad_12x6(simd, &packed));
            assert_eq!(actual, oracle(left, right));
        }
    });
}
