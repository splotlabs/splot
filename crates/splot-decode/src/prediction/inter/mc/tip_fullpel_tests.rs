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

fn mv(row: i32, col: i32) -> MotionVector {
    MotionVector { row, col }
}

fn frame<T: ReconSample>(bit_depth: BitDepth, luma: Vec<u16>) -> DecodedFrame<T> {
    let s = |v: u16| T::try_from_u16(v).unwrap();
    let chroma = vec![s(64); (WIDTH / 2) * (HEIGHT / 2)];
    frame_for(
        bit_depth,
        PixelFormat::Yuv420,
        WIDTH,
        HEIGHT,
        luma.into_iter().map(s).collect(),
        chroma.clone(),
        chroma,
    )
}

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

fn ramp<T: ReconSample>(bit_depth: BitDepth, dx: usize) -> DecodedFrame<T> {
    frame(
        bit_depth,
        (0..WIDTH * HEIGHT)
            .map(|i| (2 * (i % WIDTH + dx) + i / WIDTH) as u16)
            .collect(),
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
    .unwrap()
}

fn check_at<T: ReconSample>(references: [ReferenceSamples<'_, T>; 2], y: usize, case: Case) {
    let bit_depth = references[0].info().bit_depth();
    let mut ws = workspace_for::<T>(bit_depth, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let sink = CurrentFrameSurface::Frame(&mut ws);
    let (offset, rect, mvs) = (
        ByteOffset::new(0),
        McBlockRect::from_luma_rect(case.x, y, 8, 8),
        [case.mv; 2],
    );
    let block = unit_block(references, rect, mvs, case);
    let (fast, full) = crate::test_support::with_auto_backend!(backend => {
        let fast = TipFullpelViews::new(&sink, &block, (rect, mvs), offset).unwrap().motion_cell(backend, &sink, &block, (rect, mvs)).unwrap();
        let mut luma = LumaReference::pair(sink.info(), &block, offset);
        let full = if block.search_refinemv && search_range_allowed(mvs) {
            tip_refinemv_optflow_motion_cell(backend, &block, (block.rect, [block.mv0, block.mv1]), &mut TipSearchScratch::default(), &mut luma, &mut Default::default()).unwrap().unwrap()
        } else {
            super::super::optflow::tip_unit_motion_cell(backend, &sink, &block, (block.rect, [block.mv0, block.mv1]), &mut luma).unwrap()
        };
        (fast, full)
    });
    assert_eq!(fast.is_some(), case.fast);
    if let Some(fast) = fast {
        assert_eq!(fast, full);
    }
}

#[test]
fn tip_sad_and_byte_sad_12x6_match_scalar_oracle() {
    crate::test_support::with_auto_backend!(backend => {
        let mut seed = 0xd1b5_4a32u32;
        for max in [255u16, 1023] {
            let mut sample = || { seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (seed >> 16) as u16 & max };
            let check = |a: &[u16; 256], b: &[u16; 256], dx: i32, dy: i32| {
                let want: u32 = (2..14).step_by(2).flat_map(|y| (2..14).map(move |x| (x, y)))
                    .map(|(x, y)| u32::from(a[((y + dy) * 16 + x + dx) as usize].abs_diff(b[((y - dy) * 16 + x - dx) as usize])))
                    .sum();
                assert_eq!(splot_core::with_simd!(backend, simd => tip_refinemv_sad(simd, a, b, dx, dy)), want);
            };
            for dy in -2..=2 {
                for dx in -2..=2 {
                    check(&[0; 256], &[max; 256], dx, dy);
                    check(&[max; 256], &[0; 256], dx, dy);
                    let (mut a, mut b) = ([0; 256], [max; 256]);
                    for y in (2..14).step_by(2) {
                        for x in 2..14 {
                            let v = sample();
                            (a[((y + dy) * 16 + x + dx) as usize], b[((y - dy) * 16 + x - dx) as usize]) = (v, v);
                        }
                    }
                    check(&a, &b, dx, dy);
                    for _ in 0..16 { check(&core::array::from_fn(|_| sample()), &core::array::from_fn(|_| sample()), dx, dy); }
                }
            }
        }
        let pack = |b: &[u8; 12]| [u64::from_le_bytes(b[..8].try_into().unwrap()), u64::from(u32::from_le_bytes(b[8..12].try_into().unwrap()))];
        let mut s = 0x5EED_CAFE_1234_5678u64;
        let mut nu8 = || { s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407); (s >> 56) as u8 };
        #[expect(clippy::type_complexity)]
        let cases: [([[u8; 12]; 6], [[u8; 12]; 6]); 5] = [
            ([[0; 12]; 6], [[0; 12]; 6]),
            ([[255; 12]; 6], [[0; 12]; 6]),
            ([[255; 12]; 6], [[255; 12]; 6]),
            (core::array::from_fn(|r| core::array::from_fn(|c| if (r + c) & 1 == 0 { 0 } else { 255 })), core::array::from_fn(|r| core::array::from_fn(|c| if (r + c) & 1 == 0 { 255 } else { 0 }))),
            (core::array::from_fn(|_| core::array::from_fn(|_| nu8())), core::array::from_fn(|_| core::array::from_fn(|_| nu8()))),
        ];
        for (l, r) in &cases {
            let packed = core::array::from_fn(|row| (pack(&l[row]), pack(&r[row])));
            let want: u32 = l.iter().zip(r).flat_map(|(a, b)| a.iter().zip(b)).map(|(&a, &b)| u32::from(a.abs_diff(b))).sum();
            assert_eq!(splot_core::with_simd!(backend, simd => byte_sad_12x6(simd, &packed)), want);
        }
    });
}

#[test]
fn tip_fullpel_cells_and_centre_predictions_match_full_path() {
    fn check_depth<T: ReconSample>(bd: BitDepth) {
        let shift = u16::from(bd.bits() - 8);
        let base = |search, refine, threshold, fast| Case {
            x: 16,
            mv: mv(0, 0),
            search,
            refine,
            threshold,
            fast,
        };
        let still = [reference::<T>(bd, &[]), reference::<T>(bd, &[])];
        let chk = |refs: &[DecodedFrame<T>; 2], c: Case| {
            check_at(refs.each_ref().map(ReferenceSamples::settled), 16, c);
        };
        for c in [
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
                mv: mv(-16, 0),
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
            chk(&still, c);
        }
        for d in [5u16, 6] {
            let refs = [
                reference::<T>(bd, &[]),
                reference::<T>(bd, &[(19, 17, d << shift)]),
            ];
            chk(&refs, base(true, true, Some(6), true));
            chk(&refs, base(false, true, Some(6), true));
        }
        let refs = [ramp::<T>(bd, 0), ramp::<T>(bd, 1)];
        for t in [Some(6), None] {
            chk(&refs, base(true, true, t, true));
        }
        for (ref_, t) in [(true, Some(6)), (false, Some(6)), (false, None)] {
            for row in [0, -19 * 8, 28 * 8] {
                chk(
                    &refs,
                    Case {
                        mv: mv(row, 0),
                        ..base(false, ref_, t, true)
                    },
                );
            }
        }
        for (tot, fast) in [(328u16, true), (329, false)] {
            let refs = [
                reference::<T>(bd, &[]),
                reference::<T>(
                    bd,
                    &[
                        (14, 14, 128 << shift),
                        (16, 14, 128 << shift),
                        (18, 14, (tot - 256) << shift),
                    ],
                ),
            ];
            chk(&refs, base(true, true, Some(6), fast));
        }
        let mut ws = workspace_for::<T>(bd, PixelFormat::Yuv420, WIDTH, HEIGHT);
        let sink = CurrentFrameSurface::Frame(&mut ws);
        for r in &[reference::<T>(bd, &[]), ramp::<T>(bd, 3)] {
            for (x, y, v) in [
                (16, 8, mv(3, 5)),
                (0, 0, mv(-9, -13)),
                (40, 24, mv(7, -1)),
                (8, 16, mv(-44, 60)),
                (24, 16, mv(0, 0)),
            ] {
                let (rect, area, mut whole, mut centre) = (
                    McBlockRect::from_luma_rect(x, y, 24, 24),
                    Some((v, 16, 16)),
                    [0u16; 576],
                    [u16::MAX; 576],
                );
                let mut luma = LumaReference::new(
                    sink.info(),
                    ReferenceSamples::settled(r),
                    ByteOffset::new(0),
                );
                crate::test_support::with_auto_backend!(backend => {
                    super::super::optflow::initial_luma_prediction::<_, 0>(backend, &mut luma, rect, v, InterpolationFilter::Bilinear, area, None, &mut whole).unwrap();
                    super::super::optflow::initial_luma_prediction::<_, 2>(backend, &mut luma, rect, v, InterpolationFilter::Bilinear, area, None, &mut centre).unwrap();
                });
                for (i, (&w, &c)) in whole.iter().zip(&centre).enumerate() {
                    let inside = (2..22).contains(&(i / 24)) && (2..22).contains(&(i % 24));
                    assert_eq!(c, if inside { w } else { u16::MAX });
                }
            }
        }
    }
    check_depth::<u8>(BitDepth::Eight);
    check_depth::<u16>(BitDepth::Ten);
}

fn partly_published(rows: usize) -> (RefFrameSlot<u8>, FrameSlotWriter<u8>) {
    let tex = reference::<u8>(BitDepth::Eight, &[]);
    let (slot, writer) = RefFrameSlot::pending(tex.info()).unwrap();
    let progress = writer.progress_handle();
    progress.begin(&[(0, rows), (rows, HEIGHT)]).unwrap();
    let mut lease = progress.direct_stripe(0).unwrap();
    let mut target = lease.take_target().unwrap();
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let src = tex.plane(plane).unwrap();
        let mut dst = target.take(plane).unwrap();
        let (w, ds) = (dst.width(), dst.stride());
        for (r, d) in dst
            .u8_samples_mut()
            .unwrap()
            .chunks_exact_mut(ds)
            .enumerate()
        {
            d[..w].copy_from_slice(
                &src.samples()[r * src.stride_samples()..r * src.stride_samples() + w],
            );
        }
    }
    assert!(lease.submit());
    (slot, writer)
}

#[test]
fn published_prefix_guards_tip_fullpel_and_luma_reference() {
    let (slot, _writer) = partly_published(24);
    let published = PublishedFrame::of_slot(&slot).unwrap();
    let r = ReferenceSamples::publishing(&published);
    for search in [true, false] {
        check_at(
            [r; 2],
            8,
            Case {
                x: 16,
                mv: mv(0, 0),
                search,
                refine: true,
                threshold: Some(6),
                fast: true,
            },
        );
    }
    let mut ws = workspace_for::<u8>(BitDepth::Eight, PixelFormat::Yuv420, WIDTH, HEIGHT);
    let sink = CurrentFrameSurface::Frame(&mut ws);
    let (first, past, still) = (
        McBlockRect::from_luma_rect(16, 8, 8, 8),
        McBlockRect::from_luma_rect(16, 16, 8, 8),
        [mv(0, 0); 2],
    );
    let block = unit_block(
        [r; 2],
        first,
        still,
        Case {
            x: 16,
            mv: mv(0, 0),
            search: false,
            refine: true,
            threshold: Some(6),
            fast: true,
        },
    );
    let views = TipFullpelViews::new(&sink, &block, (first, still), ByteOffset::new(0)).unwrap();
    for mvs in [[mv(8, 0); 2], [mv(0, 0), mv(8, 0)]] {
        assert_eq!(crate::test_support::with_auto_backend!(b => views.motion_cell(b, &sink, &block, (past, mvs))).unwrap(), None);
    }
    let info = ws.info();
    let predict = |luma: &mut LumaReference<'_, u8>, y: usize| {
        let mut out = [0u16; 64];
        crate::test_support::with_auto_backend!(b => {
            super::super::optflow::initial_luma_prediction::<_, 0>(b, luma, McBlockRect::from_luma_rect(16, y, 8, 8), mv(3, 5), InterpolationFilter::Bilinear, None, None, &mut out)
        }).map(|()| out)
    };
    let mut cached = LumaReference::new(info, r, ByteOffset::new(0));
    let inside = predict(&mut cached, 8).unwrap();
    assert_eq!(
        predict(&mut LumaReference::new(info, r, ByteOffset::new(0)), 8).unwrap(),
        inside
    );
    assert!(predict(&mut cached, 24).is_err());
    assert!(predict(&mut LumaReference::new(info, r, ByteOffset::new(0)), 24).is_err());
}

#[test]
fn search_window_and_unclamped_8x8_match_general_bilinear() {
    fn check<T: ReconSample>(samples: &[T], bd: BitDepth, size: usize) {
        let (w, h, inner) = (40usize, 36usize, size as i32 - 1);
        let view = PlaneSlice::from_contiguous(samples, w, h).unwrap();
        let params = |x0: i32, y0: i32, hp: i32, vp: i32| SubpelPredictParams {
            interp: InterpolationFilter::Bilinear,
            w: size,
            h: size,
            start_x: (x0 << 10) + (hp << 6),
            start_y: (y0 << 10) + (vp << 6),
            step_x: 1024,
            step_y: 1024,
            first_x: if size == 8 { x0 - 3 } else { x0 + 1 },
            first_y: if size == 8 { y0 - 3 } else { y0 + 1 },
            last_x: if size == 8 { x0 + 11 } else { x0 + inner },
            last_y: if size == 8 { y0 + 11 } else { y0 + inner },
            bit_depth: bd,
        };
        let edge = (w as i32 - 1 - inner, h as i32 - 1 - inner);
        let origins = if size == 8 {
            [(0, 0), (9, 4), (31, 27)]
        } else {
            [(-1, -1), (5, 3), edge]
        };
        crate::test_support::with_auto_backend!(backend => {
            for (x0, y0) in origins {
                for (hp, vp) in (0..16).flat_map(|a| (0..16).map(move |b| (a, b))) {
                    let p = params(x0, y0, hp, vp);
                    let (mut want, mut got) = (vec![0u16; size * size], vec![0x5a5au16; size * size]);
                    splot_recon::subpel_predict_block_strided_into_with(backend, &view, &p, &mut want, size).unwrap();
                    assert!(bilinear_search_window(backend, &view, &p, &mut got));
                    assert_eq!(got, want);
                }
            }
            let mut out = vec![0u16; size * size];
            if size == 8 {
                let mut tight = params(9, 4, 3, 5);
                tight.last_x = 16;
                for bad in [tight, params(32, 4, 3, 5), params(-1, 4, 3, 5)] {
                    assert!(!bilinear_search_window(backend, &view, &bad, &mut out));
                }
            } else {
                let mut wide = params(5, 3, 3, 5);
                wide.last_x += 1;
                for bad in [wide, params(edge.0 + 1, edge.1, 3, 5), params(-2, 3, 3, 5)] {
                    assert!(!bilinear_search_window(backend, &view, &bad, &mut out));
                }
            }
        });
    }
    let wide: Vec<u16> = (0..40 * 36)
        .map(|i| ((i * 7919 + i / 40 * 104_729) % 1024) as u16)
        .collect();
    let narrow: Vec<u8> = wide.iter().map(|&s| (s >> 2) as u8).collect();
    check(&wide, BitDepth::Ten, 8);
    for size in [16, 24] {
        check(&wide, BitDepth::Ten, size);
        check(&narrow, BitDepth::Eight, size);
    }
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_search_window() {
    use crate::kernel_timing::{Fixture, checked_case, fingerprint};
    use std::hint::black_box;

    fn windows<T: ReconSample>(depth: BitDepth) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let samples: Vec<_> = (0..40 * 36)
            .map(|i| T::try_from_u16((i * 73 + i / 40 * 13) as u16 & depth.max_sample()).unwrap())
            .collect();
        let view = PlaneSlice::from_contiguous(&samples, 40, 36).unwrap();
        for size in [8, 16, 24] {
            for rejected in [false, true] {
                let x: i32 = if rejected { -2 } else { 5 };
                let y = 3;
                let bounds = |origin: i32| {
                    if size == 8 {
                        (origin - 3, origin + 11)
                    } else {
                        (origin + 1, origin + size as i32 - 1)
                    }
                };
                let (first_x, last_x) = bounds(x);
                let (first_y, last_y) = bounds(y);
                let params = SubpelPredictParams {
                    interp: InterpolationFilter::Bilinear,
                    w: size,
                    h: size,
                    start_x: (x << 10) + (3 << 6),
                    start_y: (y << 10) + (5 << 6),
                    step_x: 1024,
                    step_y: 1024,
                    first_x,
                    last_x,
                    first_y,
                    last_y,
                    bit_depth: depth,
                };
                let operation = if rejected {
                    "border-rejected"
                } else if size != 8 {
                    "local-clamped"
                } else if T::u8_slice(&[]).is_some() {
                    "recon-u8"
                } else {
                    "local-unclamped"
                };
                let label = format!("refinemv/window/{depth:?}/{size}x{size}/{operation}");
                let id = if rejected {
                    "refinemv.window.reject".to_owned()
                } else {
                    #[cfg(target_arch = "x86_64")]
                    let avx2 = operation == "recon-u8" && backend.avx2_token().is_some();
                    #[cfg(not(target_arch = "x86_64"))]
                    let avx2 = false;
                    format!(
                        "refinemv.window.{operation}.{}.{}",
                        T::TYPE_NAME,
                        if avx2 {
                            "avx2".to_owned()
                        } else {
                            backend.kind().to_string()
                        }
                    )
                };
                let descriptor = format!(
                    r#"{{"version":1,"operation":"refinemv.window","shape":[{size},{size}],"source":[40,36],"origin":[{x},{y}],"phase":[3,5],"bounds":[{first_x},{first_y},{last_x},{last_y}],"bit_depth":{},"sample_type":"{}","blocks_per_call":1,"parity":true}}"#,
                    depth.bits(),
                    T::TYPE_NAME
                );
                let fixture = Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(
                        samples.iter().flat_map(|x| x.to_u16().to_le_bytes()).chain(
                            [x, y, first_x, last_x, first_y, last_y]
                                .into_iter()
                                .flat_map(i32::to_le_bytes),
                        ),
                    ),
                    implementation: &id,
                    requested_policy: policy.as_str(),
                    resolved_backend: resolved.name(),
                    production_dispatch: true,
                };
                let mut out = vec![0xa55a; size * size + 2];
                checked_case(
                    &label,
                    &fixture,
                    out.as_mut_slice(),
                    |dst| {
                        bilinear_search_window(
                            backend,
                            black_box(&view),
                            black_box(&params),
                            &mut dst[1..=size * size],
                        )
                    },
                    |dst, accepted| {
                        assert_eq!(accepted, !rejected, "{label}");
                        assert_eq!((dst[0], dst[size * size + 1]), (0xa55a, 0xa55a));
                        for (i, &sample) in dst[1..=size * size].iter().enumerate() {
                            let read = |dx: i32, dy: i32| {
                                let px = (x + (i % size) as i32 + dx)
                                    .clamp(first_x.max(0), last_x.min(39))
                                    as usize;
                                let py = (y + (i / size) as i32 + dy)
                                    .clamp(first_y.max(0), last_y.min(35))
                                    as usize;
                                u32::from(samples[py * 40 + px].to_u16())
                            };
                            let expected = if accepted {
                                ((read(0, 0) * 13 * 11
                                    + read(1, 0) * 3 * 11
                                    + read(0, 1) * 13 * 5
                                    + read(1, 1) * 3 * 5
                                    + 128)
                                    >> 8) as u16
                            } else {
                                0xa55a
                            };
                            assert_eq!(sample, expected, "{label} sample {i}");
                        }
                    },
                );
            }
        }
    }
    windows::<u8>(BitDepth::Eight);
    windows::<u16>(BitDepth::Ten);
}

fn scalar_tip_sad(a: &[u16; 256], b: &[u16; 256], dx: i32, dy: i32) -> u32 {
    (2..14)
        .step_by(2)
        .flat_map(|y| (2..14).map(move |x| (x, y)))
        .map(|(x, y)| {
            u32::from(
                a[((y + dy) * 16 + x + dx) as usize].abs_diff(b[((y - dy) * 16 + x - dx) as usize]),
            )
        })
        .sum()
}

#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_tip_search_sad() {
    use crate::kernel_timing::{Fixture, checked_case, fingerprint};
    use std::hint::black_box;

    fn sad<T: ReconSample>(depth: BitDepth) {
        let (policy, resolved) = crate::kernel_backend::policy_and_backend();
        let backend = resolved.backend();
        let pattern = |i: usize| ((i * 73 + i / 16 * 117 + 29) as u16) & depth.max_sample();
        let a: [u16; 256] = core::array::from_fn(pattern);
        let b: [u16; 256] = core::array::from_fn(|i| pattern(i + 2));
        let typed = [a, b].map(|row| row.map(|x| T::try_from_u16(x).unwrap()));
        let views = TipFullpelViews {
            views: typed
                .each_ref()
                .map(|p| PlaneSlice::from_contiguous(p, 16, 16).unwrap()),
            last: [(15, 15); 2],
            shift: u32::from(depth.bits() - 8),
            max_sample: depth.max_sample(),
        };
        let spans = views.spans([2; 2], [[2, 4, 6, 8, 10, 12]; 2], 12).unwrap();
        let digest = fingerprint(a.iter().chain(&b).flat_map(|x| x.to_le_bytes()));
        for (case, count) in [
            ("center", 1),
            ("displaced", 1),
            ("neighbors", SEARCH_NEIGHBORS.len()),
        ] {
            let label = format!("tip/search/{depth:?}/{case}");
            let method = match case {
                "center" if T::u8_slice(&[]).is_some() => "packed-byte",
                "center" => "word-rows",
                "displaced" => "word-window",
                _ => "neighbor-search",
            };
            let id = format!("tip.search.{method}.{}", backend.kind());
            let displacement = match case {
                "center" => "[0,0]",
                "displaced" => "[1,0]",
                _ => "null",
            };
            let storage = if case == "center" {
                T::TYPE_NAME
            } else {
                "u16"
            };
            let descriptor = format!(
                r#"{{"version":1,"operation":"tip.search.{case}","bit_depth":{},"shape":[12,6],"source_stride":16,"candidates":{count},"center":[2,2],"displacement":{displacement},"storage":"{storage}","samples_per_call":{},"parity":true}}"#,
                depth.bits(),
                72 * count
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: digest,
                implementation: &id,
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: case == "center",
            };
            match case {
                "center" => checked_case(
                    &label,
                    &fixture,
                    &mut (),
                    |()| views.center_sad(backend, black_box(&spans)).unwrap(),
                    |(), got| assert_eq!(got, scalar_tip_sad(&a, &b, 0, 0), "{label}"),
                ),
                "displaced" => {
                    let check = |(): &(), got| {
                        assert_eq!(got, scalar_tip_sad(&a, &b, 1, 0), "{label}");
                    };
                    splot_core::with_simd!(backend, simd => checked_case(
                        &label, &fixture, &mut (),
                        |()| tip_refinemv_sad(simd, black_box(&a), black_box(&b), 1, 0),
                        check,
                    ));
                }
                _ => {
                    let shift = depth.bits() - 8;
                    let center = scalar_tip_sad(&a, &b, 0, 0) >> shift;
                    let threshold = center - (center >> 3);
                    let check = |(): &(), got| {
                        let winner = SEARCH_NEIGHBORS
                            .iter()
                            .map(|&(dy, dx)| (scalar_tip_sad(&a, &b, dx, dy) >> shift, (dx, dy)))
                            .min_by_key(|&(cost, _)| cost)
                            .unwrap();
                        let expected = if winner.0 < threshold {
                            winner.1
                        } else {
                            (0, 0)
                        };
                        assert_ne!(expected, (0, 0));
                        assert_eq!(got, expected, "{label}");
                    };
                    splot_core::with_simd!(backend, simd => checked_case(
                        &label, &fixture, &mut (),
                        |()| search_tip_refinemv_offset(simd, black_box(&a), black_box(&b), threshold, depth),
                        check,
                    ));
                }
            }
        }
    }
    sad::<u8>(BitDepth::Eight);
    sad::<u16>(BitDepth::Ten);
}
