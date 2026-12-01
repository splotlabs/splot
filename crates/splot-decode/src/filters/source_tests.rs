// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Selection and retention policies for the filter-source buffer caches.

use super::StripeInitialization::CopyAll;
use super::{
    DeblockedFringes, DeblockedWindow, FramePlane, StripePlane, take_stripe_sample_buffer,
    window_bounds,
};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId,
    PlaneRect, PlaneSize,
};
use std::sync::Arc;

fn workspace(width: usize, height: usize) -> CurrentFrameWorkspace<u16> {
    workspace_with_format(width, height, PixelFormat::Yuv420)
}

fn workspace_with_format(
    width: usize,
    height: usize,
    format: PixelFormat,
) -> CurrentFrameWorkspace<u16> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        format,
        PlaneSize::new(width, height).expect("frame size"),
        PlaneRect::new(0, 0, width, height).expect("visible rect"),
    )
    .expect("frame info");
    let mut workspace = CurrentFrameWorkspace::new(info, 0).expect("workspace");
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let Ok(view) = workspace.plane(plane) else {
            continue;
        };
        let size = view.storage_size();
        for y in 0..size.height() {
            for x in 0..size.width() {
                workspace
                    .set_reconstructed_sample(plane, x, y, ((y * 17 + x * 3) & 255) as u16)
                    .expect("sample");
            }
        }
    }
    workspace
}

#[test]
fn stripe_window_includes_reconstructed_padding_beyond_coded_height() {
    let info = workspace(18, 14)
        .info()
        .with_storage_luma_size(PlaneSize::new(24, 16).expect("storage size"))
        .expect("padded frame info");
    let (_progress, mut rows) = crate::test_support::frontier_rows(
        CurrentFrameWorkspace::new(info, 117u16).expect("workspace"),
    );
    let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    assert!(rows.publish_final_rows(14));
    assert!(window.fill(&mut rows, &mut carry, (8, 16), 0).is_err());
    assert!(!rows.publish_final_rows(13));
    assert!(rows.publish_final_rows(16));
    window
        .fill(&mut rows, &mut carry, (8, 16), 0)
        .expect("padded stripe window");
    let planes = window.planes().expect("window planes");
    assert_eq!(planes.y.row(15), Some([117; 24].as_slice()));
    assert_eq!(planes.u.expect("chroma").row(7), Some([117; 12].as_slice()));
}

#[test]
fn stripe_windows_cover_first_middle_and_terminal_margins_for_all_formats() {
    let pattern = |y: usize| {
        (0..16)
            .map(|x| ((y * 17 + x * 3) & 255) as u16)
            .collect::<Vec<_>>()
    };
    for format in [
        PixelFormat::Monochrome,
        PixelFormat::Yuv420,
        PixelFormat::Yuv444,
    ] {
        let (_progress, mut rows) =
            crate::test_support::frontier_rows(workspace_with_format(16, 129, format));
        assert!(rows.publish_final_rows(129));
        let mut carry = DeblockedWindow::default();
        for (start, end) in [(0, 56), (56, 120), (120, 129)] {
            let mut window = DeblockedWindow::default();
            window
                .fill(&mut rows, &mut carry, (start, end), 10)
                .expect("final stripe window");
            let planes = window.planes().expect("window planes");
            let expected_y = window_bounds((start, end), 0, 10, 129).expect("luma bounds");
            assert_eq!((planes.y.origin_y(), planes.y.end_y()), expected_y);
            for y in expected_y.0..expected_y.1 {
                assert_eq!(planes.y.row(y), Some(pattern(y).as_slice()));
            }
            if format.is_monochrome() {
                assert!(planes.u.is_none() && planes.v.is_none());
                continue;
            }
            let shift = usize::from(format.subsampling_y());
            let chroma_height = 129usize.div_ceil(1 << shift);
            let expected =
                window_bounds((start, end), shift, 10, chroma_height).expect("chroma bounds");
            for plane in [planes.u.expect("u plane"), planes.v.expect("v plane")] {
                assert_eq!((plane.origin_y(), plane.end_y()), expected);
                let width = plane.width();
                assert_eq!(plane.row(expected.0), Some(&pattern(expected.0)[..width]));
            }
        }
    }
}

fn capture_and_materialize(
    progress: &Arc<crate::pipeline::frame_progress::FrameProgress<u16>>,
    rows: &mut crate::pipeline::frame_progress::FrontierRows<u16>,
    carry: &mut DeblockedWindow<u16>,
    window: &mut DeblockedWindow<u16>,
    (stripe, luma, margin): (usize, (usize, usize), usize),
    (read, skip, edges): ([bool; 3], [bool; 3], [bool; 3]),
) -> crate::Result<DeblockedFringes<u16>> {
    let sub_y = usize::from(rows.info().pixel_format().subsampling_y());
    let mut fringes = DeblockedFringes::default();
    fringes.capture_fringes(rows, carry, luma, margin, read, skip)?;
    let mut lease = progress.direct_stripe(stripe).expect("stripe lease");
    let target = lease.take_target().expect("stripe target");
    window.materialize_from_fringes(&fringes, &target, luma, margin, read, skip, edges, sub_y)?;
    Ok(fringes)
}

#[test]
fn unread_window_planes_hold_no_rows_and_a_later_read_fails_closed() {
    let pattern = |y: usize| {
        (0..16)
            .map(|x| ((y * 17 + x * 3) & 255) as u16)
            .collect::<Vec<_>>()
    };
    let stripes = [(0, 56), (56, 120), (120, 129)];
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 129));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(129));
    let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    for (stripe, &(start, end)) in stripes.iter().enumerate() {
        let fringes = capture_and_materialize(
            &progress,
            &mut rows,
            &mut carry,
            &mut window,
            (stripe, (start, end), 2),
            ([true, false, false], [false; 3], [false; 3]),
        )
        .expect("luma-only stripe window");
        assert_eq!(fringes.plane_row_counts(PlaneId::U), Some((0, 0)));
        assert_eq!(fringes.plane_row_counts(PlaneId::V), Some((0, 0)));
        let planes = window.planes().expect("window planes");
        let (first, last) = window_bounds((start, end), 0, 2, 129).expect("luma bounds");
        for y in first..last {
            assert_eq!(planes.y.row(y), Some(pattern(y).as_slice()));
        }
        for plane in [planes.u.expect("u plane"), planes.v.expect("v plane")] {
            assert!(plane.samples().is_empty());
            assert!((0..65).all(|y| plane.row(y).is_none()));
        }
    }
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 129));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(129));
    let (mut fringes, mut carry) = (DeblockedFringes::default(), DeblockedWindow::default());
    fringes
        .capture_fringes(
            &mut rows,
            &mut carry,
            stripes[0],
            2,
            [true, false, false],
            [false; 3],
        )
        .expect("luma-only stripe fringe");
    assert!(
        fringes
            .capture_fringes(&mut rows, &mut carry, stripes[1], 2, [true; 3], [false; 3])
            .is_err()
    );
}

#[test]
fn skipped_window_planes_hold_no_fringe_rows_but_carry_for_next_stripe() {
    let pattern = |y: usize| {
        (0..16)
            .map(|x| ((y * 17 + x * 3) & 255) as u16)
            .collect::<Vec<_>>()
    };
    let stripes = [(0, 56), (56, 120), (120, 129)];
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 129));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(129));
    let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    for (stripe, ((start, end), skip)) in stripes.into_iter().zip([true, false, true]).enumerate() {
        let fringes = capture_and_materialize(
            &progress,
            &mut rows,
            &mut carry,
            &mut window,
            (stripe, (start, end), 2),
            ([true; 3], [false, skip, skip], [false; 3]),
        )
        .expect("stripe window");
        let planes = window.planes().expect("window planes");
        let (first, last) = window_bounds((start, end), 0, 2, 129).expect("luma bounds");
        assert!((first..last).all(|y| planes.y.row(y) == Some(pattern(y).as_slice())));
        let (first, last) = window_bounds((start, end), 1, 2, 65).expect("chroma bounds");
        for (id, plane) in [
            (PlaneId::U, planes.u.expect("u plane")),
            (PlaneId::V, planes.v.expect("v plane")),
        ] {
            if skip {
                assert_eq!(fringes.plane_row_counts(id), Some((0, 0)));
                assert!(plane.samples().is_empty());
            } else {
                assert_eq!(fringes.plane_row_counts(id), Some((2, 2)));
                assert_eq!((plane.origin_y(), plane.end_y()), (first, last));
                assert!((first..last).all(|y| plane.row(y) == Some(&pattern(y)[..8])));
            }
        }
    }
}

#[test]
fn edge_windows_hold_the_first_and_last_block_rows_and_carry_the_shared_rows() {
    let pattern = |y: usize, width: usize| {
        (0..width)
            .map(|x| ((y * 17 + x * 3) & 255) as u16)
            .collect::<Vec<_>>()
    };
    let stripes = [(0, 56), (56, 120), (120, 129)];
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 129));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(129));
    let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    for (stripe, ((start, end), gaps)) in [
        ((0, 56), [(10, 46), (6, 22)]),
        ((56, 120), [(66, 110), (34, 54)]),
    ]
    .into_iter()
    .enumerate()
    {
        capture_and_materialize(
            &progress,
            &mut rows,
            &mut carry,
            &mut window,
            (stripe, (start, end), 2),
            ([true; 3], [false; 3], [true; 3]),
        )
        .expect("edge window");
        let planes = window.planes().expect("window planes");
        let views = [
            planes.y,
            planes.u.expect("u plane"),
            planes.v.expect("v plane"),
        ];
        for ((plane, top), (shift, (top_end, bottom_start))) in [PlaneId::Y, PlaneId::U, PlaneId::V]
            .into_iter()
            .zip(views)
            .zip([(0, gaps[0]), (1, gaps[1]), (1, gaps[1])])
        {
            let width = 16 >> shift;
            let lower = window.lower(plane).expect("last block row rows");
            let (first, last) =
                window_bounds((start, end), shift, 2, 129usize.div_ceil(1 << shift))
                    .expect("bounds");
            let both = top.over(&lower);
            for y in first..last {
                let held = y < top_end || y >= bottom_start;
                assert_eq!(
                    both.row(y),
                    held.then(|| pattern(y, width)).as_deref(),
                    "{plane:?} row {y}"
                );
            }
            assert_eq!(both.covering(first, top_end).end_y(), top_end);
            assert_eq!(both.covering(bottom_start, last).origin_y(), bottom_start);
            assert_eq!(both.covering(first, last).origin_y(), first);
        }
    }
    capture_and_materialize(
        &progress,
        &mut rows,
        &mut carry,
        &mut window,
        (2, (120, 129), 2),
        ([true; 3], [false; 3], [true; 3]),
    )
    .expect("short stripe window");
    assert!(window.lower(PlaneId::Y).is_none());
    let luma = window.planes().expect("window planes").y;
    assert!((118..129).all(|y| luma.row(y) == Some(pattern(y, 16).as_slice())));
}

/// Every CDEF block row `r` of every stripe reads rows `r - 2..r + bh + 2`
/// from one span of the chain CDEF gets: the stripe's frame rows over an
/// edge window, or a whole window with the margin of a multi-tile-row frame.
/// The last stripe ends at the frame bottom, and no span holds rows past it.
#[test]
fn every_cdef_block_row_reads_one_span() {
    let height = 129;
    let stripes = [(0, 56), (56, height)];
    for format in [
        PixelFormat::Monochrome,
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let workspace = workspace_with_format(16, height, format);
        for (margin, edges) in [(2, true), (10, false)] {
            let (progress, mut rows) =
                crate::test_support::frontier_rows(workspace_with_format(16, height, format));
            progress.begin(&stripes).expect("stripe geometry");
            assert!(rows.publish_final_rows(height));
            let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
            for (stripe, &(start, end)) in stripes.iter().enumerate() {
                capture_and_materialize(
                    &progress,
                    &mut rows,
                    &mut carry,
                    &mut window,
                    (stripe, (start, end), margin),
                    ([true; 3], [false; 3], [edges; 3]),
                )
                .expect("stripe window");
                let planes = window.planes().expect("window planes");
                for (plane, top) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().zip([
                    Some(planes.y),
                    planes.u,
                    planes.v,
                ]) {
                    let Some(top) = top else { continue };
                    let shift =
                        usize::from(plane != PlaneId::Y) * usize::from(format.subsampling_y());
                    let frame = workspace.plane(plane).expect("frame plane");
                    let (stride, plane_height) = (frame.stride_samples(), top.frame_height());
                    let (first, last) = (start >> shift, end.div_ceil(1 << shift));
                    let core = FramePlane::strided(
                        &frame.samples()[first * stride..last * stride],
                        (top.width(), plane_height),
                        stride,
                        first,
                        last - first,
                    )
                    .expect("stripe frame rows");
                    let lower = window.lower(plane);
                    assert_eq!(lower.is_some(), edges, "{format:?} {plane:?}");
                    let edged = lower.as_ref().map(|lower| top.over(lower));
                    let chain = edged.as_ref().map_or(top, |edged| core.over(edged));
                    let block = 8 >> shift;
                    for r in (first..last).step_by(block) {
                        let reach = (r.saturating_sub(2), (r + block + 2).min(plane_height));
                        let span = chain.covering(reach.0, reach.1);
                        assert!(
                            span.origin_y() <= reach.0
                                && reach.1 <= span.end_y()
                                && span.end_y() <= plane_height,
                            "{format:?} {plane:?} margin {margin} block row {r}"
                        );
                        for y in reach.0..reach.1 {
                            let offset = (y - span.origin_y()) * span.stride();
                            assert_eq!(
                                span.samples().get(offset..offset + span.width()),
                                frame.samples().get(y * stride..y * stride + span.width()),
                                "{format:?} {plane:?} row {y}"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn short_stripe_carry_preserves_rows_across_stripes_shorter_than_margin() {
    let pattern = |y: usize, width: usize| {
        (0..width)
            .map(|x| ((y * 17 + x * 3) & 255) as u16)
            .collect::<Vec<_>>()
    };
    let stripes = [(0, 16), (16, 20), (20, 40)];
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 40));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(40));
    let (mut window, mut carry) = (DeblockedWindow::default(), DeblockedWindow::default());
    for (stripe, &(start, end)) in stripes.iter().enumerate() {
        let mut fringes = DeblockedFringes::default();
        fringes
            .capture_fringes(
                &mut rows,
                &mut carry,
                (start, end),
                10,
                [true; 3],
                [false; 3],
            )
            .expect("short-stripe fringes");
        let mut lease = progress.direct_stripe(stripe).expect("stripe lease");
        let mut target = lease.take_target().expect("stripe target");
        window
            .materialize_from_fringes(
                &fringes,
                &target,
                (start, end),
                10,
                [true; 3],
                [false; 3],
                [false; 3],
                1,
            )
            .expect("materialize short stripe");
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            target
                .take(plane)
                .expect("plane target")
                .samples_mut()
                .fill(0xdead);
        }
        let planes = window.planes().expect("window planes");
        let (y0, y1) = window_bounds((start, end), 0, 10, 40).expect("luma bounds");
        for y in y0..y1 {
            assert_eq!(
                planes.y.row(y),
                Some(pattern(y, 16).as_slice()),
                "stripe {stripe} y={y}"
            );
        }
        let (c0, c1) = window_bounds((start, end), 1, 10, 20).expect("chroma bounds");
        for plane in [planes.u.expect("u"), planes.v.expect("v")] {
            for y in c0..c1 {
                assert_eq!(
                    plane.row(y),
                    Some(pattern(y, 8).as_slice()),
                    "stripe {stripe} c={y}"
                );
            }
        }
    }
}

#[test]
fn fringes_and_materialization_reject_malformed_stripe_bounds() {
    let stripes = [(0, 16), (16, 32)];
    let (progress, mut rows) = crate::test_support::frontier_rows(workspace(16, 32));
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(32));
    let (mut fringes, mut carry, mut window) = (
        DeblockedFringes::default(),
        DeblockedWindow::default(),
        DeblockedWindow::default(),
    );
    assert!(
        fringes
            .capture_fringes(&mut rows, &mut carry, (16, 16), 2, [true; 3], [false; 3])
            .is_err()
    );
    assert!(
        fringes
            .capture_fringes(&mut rows, &mut carry, (20, 16), 2, [true; 3], [false; 3])
            .is_err()
    );
    assert!(
        fringes
            .capture_fringes(&mut rows, &mut carry, (0, 40), 2, [true; 3], [false; 3])
            .is_err()
    );
    fringes
        .capture_fringes(&mut rows, &mut carry, (0, 16), 2, [true; 3], [false; 3])
        .expect("valid stripe 0");
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let target = lease.take_target().expect("stripe target");
    assert!(
        window
            .materialize_from_fringes(
                &fringes,
                &target,
                (16, 16),
                2,
                [true; 3],
                [false; 3],
                [false; 3],
                1
            )
            .is_err()
    );
    assert!(
        window
            .materialize_from_fringes(
                &fringes,
                &target,
                (16, 8),
                2,
                [true; 3],
                [false; 3],
                [false; 3],
                1
            )
            .is_err()
    );
    assert!(
        window
            .materialize_from_fringes(
                &fringes,
                &target,
                (0, 40),
                2,
                [true; 3],
                [false; 3],
                [false; 3],
                1
            )
            .is_err()
    );
    assert!(
        window
            .materialize_from_fringes(
                &fringes,
                &target,
                (0, 16),
                4,
                [true; 3],
                [false; 3],
                [false; 3],
                1
            )
            .is_err()
    );
}

#[test]
fn stripe_rect_mut_rejects_a_rectangle_overhanging_the_row() {
    let mut stripe = StripePlane::from_samples(4, 2, 0, vec![0u16; 8]).expect("a valid stripe");
    let rect = PlaneRect::new(3, 0, 2, 1).expect("a valid rectangle");

    assert!(stripe.rect_mut(rect).is_none());
}

#[test]
fn stripe_copy_preserves_u8_source_samples() {
    let source = [1_u8, 2, 3, 4, 5, 6, 7, 8];
    let plane = FramePlane::window(&source, 4, 2, 0, 2).expect("a valid source plane");

    let stripe =
        StripePlane::copy_from_into(plane, 0, 2, None, CopyAll).expect("a valid stripe copy");

    assert_eq!(stripe.samples(), [1, 2, 3, 4, 5, 6, 7, 8]);
}

fn monochrome_u8_progress(
    width: usize,
    height: usize,
) -> Arc<crate::pipeline::frame_progress::FrameProgress<u8>> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        PlaneSize::new(width, height).expect("frame size"),
        PlaneRect::new(0, 0, width, height).expect("visible rect"),
    )
    .expect("frame info");
    let progress = Arc::new(
        crate::pipeline::frame_progress::FrameProgress::<u8>::new(info).expect("frame progress"),
    );
    progress.begin(&[(0, height)]).expect("stripe geometry");
    progress
}

#[test]
fn u8_direct_stripe_initializes_strided_u8_rows() {
    let progress = monochrome_u8_progress(4, 2);
    let source_samples = [1_u8, 2, 3, 4, 99, 99, 5, 6, 7, 8, 99, 99];
    let source = FramePlane {
        width: 4,
        height: 2,
        stride: 6,
        storage_origin_y: 0,
        storage_rows: 2,
        samples: &source_samples,
        lower: None,
    };
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let mut target = lease.take_target().expect("stripe target");
    let mut output = StripePlane::copy_from_into(source, 0, 2, target.take(PlaneId::Y), CopyAll)
        .expect("direct stripe");

    assert!(output.is_direct());
    output.row_mut(1).expect("second row")[3] = 201;
    drop(output);
    assert!(lease.submit());
    let frame = Arc::into_inner(progress)
        .expect("sole progress owner")
        .freeze()
        .expect("frozen frame");
    assert_eq!(
        crate::test_support::packed(frame.y()),
        [1, 2, 3, 4, 5, 6, 7, 201]
    );
}

#[test]
fn failed_direct_copies_leave_the_lease_reusable() {
    let (width, height) = (4, 2_049);
    let progress = monochrome_u8_progress(width, height);
    let source_samples = vec![73_u8; width * (height / 2)];
    let malformed_source = FramePlane {
        width: 4,
        height: 2_049,
        stride: 4,
        storage_origin_y: 0,
        storage_rows: 2_049,
        samples: &source_samples,
        lower: None,
    };
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let mut target = lease.take_target().expect("stripe target");
    assert!(
        StripePlane::copy_from_into(
            malformed_source,
            0,
            height,
            target.take(PlaneId::Y),
            CopyAll
        )
        .is_err()
    );
    drop((target, lease));
    assert!(progress.direct_stripe(0).is_some(), "the lease is reusable");

    let source = StripePlane::from_samples(width, height, 0, vec![0; width * height])
        .expect("source geometry");
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let mut target = lease.take_target().expect("stripe target");
    target.shorten_for_test(PlaneId::Y);
    assert!(source.copy_into(target.take(PlaneId::Y), CopyAll).is_err());
    drop((target, lease));
    assert_eq!(progress.published_luma_rows(), 0);
    assert!(progress.direct_stripe(0).is_some(), "the lease is reusable");
}

#[test]
fn spent_buffers_return_to_their_own_depth() {
    let ten = take_stripe_sample_buffer::<u16>(4096).expect("u16 buffer");
    let eight = take_stripe_sample_buffer::<u8>(4096).expect("u8 buffer");
    let (ten_at, eight_at) = (ten.as_ptr(), eight.as_ptr());
    drop(StripePlane::from_samples(64, 64, 0, ten));
    drop(StripePlane::from_samples(64, 64, 0, eight));
    let (ten, eight) = (
        take_stripe_sample_buffer::<u16>(16).expect("u16"),
        take_stripe_sample_buffer::<u8>(16).expect("u8"),
    );
    assert_eq!((ten.as_ptr(), eight.as_ptr()), (ten_at, eight_at));
}

#[test]
fn take_stripe_sample_buffer_picks_best_fit_without_inflating_small_slots() {
    super::with_staging_slots::<u8, _>(|slots| {
        for slot in slots {
            *slot = Vec::new();
        }
    });
    let large = take_stripe_sample_buffer::<u8>(16_384).expect("large");
    let small = take_stripe_sample_buffer::<u8>(256).expect("small");
    let (large_ptr, small_ptr) = (large.as_ptr(), small.as_ptr());
    drop(StripePlane::from_samples(128, 128, 0, large));
    drop(StripePlane::from_samples(16, 16, 0, small));

    let got_small = take_stripe_sample_buffer::<u8>(256).expect("reused small");
    let got_large = take_stripe_sample_buffer::<u8>(16_384).expect("reused large");
    assert_eq!(got_small.as_ptr(), small_ptr);
    assert_eq!(got_large.as_ptr(), large_ptr);
}

#[test]
fn fill_inline_handles_held_gap_skip_and_short_stripe_carry() {
    let (width, height) = (32, 160);
    let stripes = [(0, 64), (64, 72), (72, 160)];
    let source = workspace(width, height);
    let expected: Vec<Vec<u16>> = [PlaneId::Y, PlaneId::U, PlaneId::V]
        .into_iter()
        .map(|plane| {
            let p = source.plane(plane).unwrap();
            let (pw, ph) = (p.storage_size().width(), p.storage_size().height());
            (0..ph)
                .flat_map(|y| p.rows(y, y + 1).unwrap()[..pw].iter().copied())
                .collect()
        })
        .collect();
    let (progress, mut rows) = crate::test_support::frontier_rows(source);
    progress.begin(&stripes).expect("stripe geometry");
    assert!(rows.publish_final_rows(height));

    let margin = 10;
    let mut window = DeblockedWindow::default();
    let configs = [
        (stripes[0], [false; 3], [true, true, true]),
        (stripes[1], [true, false, false], [false; 3]),
        (stripes[2], [false; 3], [false; 3]),
    ];
    for (luma, skip, edges) in configs {
        window
            .fill_inline(&mut rows, luma, margin, [true; 3], skip, edges)
            .expect("fill_inline");
        let planes = window.planes().expect("planes");
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            let index = plane.index();
            if skip[index] {
                continue;
            }
            let shift = usize::from(plane != PlaneId::Y);
            let pw = width >> shift;
            let ph = height >> shift;
            let p_start = luma.0 >> shift;
            let p_end = luma.1.div_ceil(1 << shift);
            let win_start = p_start.saturating_sub(margin);
            let win_end = (p_end + margin).min(ph);
            let view = match plane {
                PlaneId::Y => planes.y,
                PlaneId::U => planes.u.unwrap(),
                PlaneId::V => planes.v.unwrap(),
            };
            let lower = window.lower(plane);
            let check_row = |y: usize| {
                let got = if let Some(row) = view.row(y) {
                    row
                } else {
                    lower.and_then(|l| l.row(y)).expect("row in upper or lower")
                };
                assert_eq!(
                    &got[..pw],
                    &expected[index][y * pw..(y + 1) * pw],
                    "plane={plane:?} luma={luma:?} row={y}"
                );
            };
            if edges[index] {
                let block = 8 >> shift;
                for y in win_start..(p_start + block + margin).min(win_end) {
                    check_row(y);
                }
                for y in p_end.saturating_sub(block + margin).max(win_start)..win_end {
                    check_row(y);
                }
            } else {
                for y in win_start..win_end {
                    check_row(y);
                }
            }
        }
    }
}
