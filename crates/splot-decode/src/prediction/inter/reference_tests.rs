// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Banded reference-read tests.
//!
//! The band never changes a sample: a read admitted by the watermark returns
//! exactly the bytes the settled frame reports, because the filtered workspace
//! and the frozen planes are the same storage. These tests pin both halves of
//! that claim: whole decodes forced through the banded path stay byte-identical,
//! and a read past the watermark is refused instead of substituting a clamped
//! row.

use parking_lot::MutexGuard;

use splot_core::span::ByteOffset;
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo,
    InterpolationFilter, OutputIndex, PixelFormat, PlaneId, PlaneRect, PlaneSize,
};

use super::{
    ALL_ROWS, HeldFrameSamples, PlaneScaling, PublishedRows, ReferenceSamples, SampleSource,
    set_forced_banded_reads,
};
use crate::pipeline::frame_progress::PublishedFrame;
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::prediction::inter::MotionVector;
use crate::prediction::inter::mc::{
    InterBlockParams, McBlockRect, motion_compensate_inter_block_into,
};
use crate::{DecodeContext, DecodeError, DecodeOptions, DecodeRuntimeConfig};
use parking_lot::Mutex;
use splot_parallel::{FrameDelay, ThreadCount};

const WIDTH: usize = 64;
const HEIGHT: usize = 128;
const OFFSET: ByteOffset = ByteOffset::new(0);

#[test]
fn reference_reads_mi_storage_outside_the_output_crop() {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        PlaneSize::new(270, 270).unwrap(),
        PlaneRect::new(2, 2, 266, 266).unwrap(),
    )
    .unwrap()
    .with_storage_luma_size(PlaneSize::new(272, 272).unwrap())
    .unwrap();
    let mut workspace = CurrentFrameWorkspace::new(info, 0u8).unwrap();
    workspace
        .set_reconstructed_sample(PlaneId::Y, 0, 0, 31)
        .unwrap();
    workspace
        .set_reconstructed_sample(PlaneId::Y, 271, 271, 201)
        .unwrap();
    let frame = workspace.freeze().unwrap();
    let reference = ReferenceSamples::settled(&frame);
    let view = reference.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).unwrap();
    assert_eq!((view.width(), view.height()), (272, 272));
    assert_eq!(view.sample(0, 0), 31);
    assert_eq!(view.sample(271, 271), 201);
    assert_eq!(
        reference.info().coded_luma_size(),
        PlaneSize::new(270, 270).unwrap()
    );
}

#[test]
fn reference_waits_for_mi_padding_rows_to_be_published() {
    let info = info(270, 270)
        .with_storage_luma_size(PlaneSize::new(272, 272).unwrap())
        .unwrap();
    let (slot, writer) = RefFrameSlot::<u8>::pending(info).unwrap();
    let progress = writer.progress_handle();
    progress
        .begin(&[(0, 270), (270, 272)])
        .expect("stripe geometry");
    for (stripe, value) in [(0, 11), (1, 77)] {
        let mut lease = progress.direct_stripe(stripe).unwrap();
        lease
            .take_target()
            .unwrap()
            .take(PlaneId::Y)
            .unwrap()
            .u8_samples_mut()
            .unwrap()
            .fill(value);
        assert!(lease.submit());
        let published = PublishedFrame::of_slot(&slot).unwrap();
        let reference = ReferenceSamples::publishing(&published);
        let view = reference.plane_view(PlaneId::Y, 269, OFFSET).unwrap();
        assert_eq!((view.width(), view.height()), (272, 272));
        assert_eq!(view.sample(269, 271), 11);
        if stripe == 0 {
            assert!(
                reference
                    .banded_plane_view(PlaneId::Y, 270, OFFSET)
                    .is_err()
            );
        } else {
            let view = reference.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).unwrap();
            assert_eq!(view.sample(271, 271), 77);
        }
    }
    assert_eq!(progress.published_luma_rows(), 272);
}

fn collect_raw(context: &DecodeContext, bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut raw = Vec::new();
    context.decode_raw_bytes(bytes, DecodeOptions::default(), &mut raw)?;
    Ok(raw)
}

/// Serializes the process-wide forced-band flag between harness runs.
static FORCED_BAND: Mutex<()> = Mutex::new(());

fn info(width: usize, height: usize) -> DecodedFrameInfo {
    DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        PlaneSize::new(width, height).expect("frame size"),
        PlaneRect::new(0, 0, width, height).expect("visible rect"),
    )
    .expect("frame info")
}

/// Fills one workspace with a row-dependent ramp so a wrong row is visible.
fn fill_ramp(workspace: &mut CurrentFrameWorkspace<u8>, height: usize) {
    for row in 0..height {
        workspace
            .fill_rect(
                PlaneId::Y,
                PlaneRect::new(0, row, WIDTH, 1).expect("row rect"),
                (row % 251) as u8,
            )
            .expect("row fill");
    }
}

fn settled_frame() -> DecodedFrame<u8> {
    let mut workspace = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");
    fill_ramp(&mut workspace, HEIGHT);
    workspace.freeze().expect("frozen frame")
}

/// Opens a slot whose first stripe covers `published` rows of the ramp, and
/// its writer.
fn published_progress(published: usize) -> (RefFrameSlot<u8>, FrameSlotWriter<u8>) {
    let (slot, writer) = RefFrameSlot::pending(info(WIDTH, HEIGHT)).expect("pending slot");
    let progress = writer.progress_handle();
    progress
        .begin(&[(0, published), (published, HEIGHT)])
        .expect("stripe geometry");
    let mut lease = progress.direct_stripe(0).expect("stripe lease");
    let mut target = lease.take_target().expect("stripe target");
    let mut y = target.take(PlaneId::Y).expect("luma target");
    let stride = y.stride();
    let origin_y = y.origin_y();
    for (row, samples) in y
        .u8_samples_mut()
        .expect("u8 luma")
        .chunks_exact_mut(stride)
        .enumerate()
    {
        samples.fill(((origin_y + row) % 251) as u8);
    }
    drop(y);
    assert!(lease.submit());
    (slot, writer)
}

fn block(
    reference: ReferenceSamples<'_, u8>,
    luma_y: usize,
    luma_h: usize,
) -> InterBlockParams<'_, u8> {
    InterBlockParams::single(
        reference,
        McBlockRect::from_luma_rect(0, luma_y, WIDTH, luma_h),
        MotionVector::ZERO,
        InterpolationFilter::EightTap,
    )
    .with_chroma(false)
}

#[test]
fn a_banded_read_inside_the_watermark_returns_the_settled_samples() {
    let settled = settled_frame();
    let (slot, _writer) = published_progress(64);
    let held = HeldFrameSamples::Filtering(PublishedFrame::of_slot(&slot).expect("a prefix"));
    let scalings = own_scalings(&held);
    let banded = held.samples(&scalings);

    let settled_view = ReferenceSamples::settled(&settled)
        .plane_view(PlaneId::Y, 63, OFFSET)
        .expect("settled view");
    let banded_view = banded
        .plane_view(PlaneId::Y, 63, OFFSET)
        .expect("a read inside the watermark is admitted");

    assert_eq!(
        (banded_view.width(), banded_view.height()),
        (settled_view.width(), settled_view.height()),
        "a partial frame keeps the whole frame's geometry"
    );
    for row in 0..64 {
        for col in 0..settled_view.width() {
            assert_eq!(
                banded_view.sample(row, col),
                settled_view.sample(row, col),
                "sample ({row}, {col}) diverged"
            );
        }
    }
}

#[test]
fn a_banded_read_past_the_watermark_is_refused() {
    let (slot, _writer) = published_progress(64);
    let held = HeldFrameSamples::Filtering(PublishedFrame::of_slot(&slot).expect("a prefix"));
    let scalings = own_scalings(&held);
    let banded = held.samples(&scalings);

    let error = banded
        .plane_view(PlaneId::Y, 64, OFFSET)
        .expect_err("the first unpublished row is refused");
    assert!(
        format!("{error}").contains("published"),
        "unexpected diagnostic: {error}"
    );
    assert!(
        banded.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).is_err(),
        "a whole-plane reader is refused while rows are missing"
    );
}

#[test]
fn a_refused_banded_read_propagates_out_of_motion_compensation() {
    let (slot, _writer) = published_progress(64);
    let held = HeldFrameSamples::Filtering(PublishedFrame::of_slot(&slot).expect("a prefix"));
    let scalings = own_scalings(&held);
    let banded = held.samples(&scalings);
    let mut output = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");

    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(&mut output),
            block(banded, 96, 16),
            OFFSET,
        )
    })
    .expect_err("a block below the watermark cannot be predicted");

    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(&mut output),
            block(banded, 0, 16),
            OFFSET,
        )
    })
    .expect("a block inside the watermark is predicted");
}

#[test]
fn a_forced_frozen_band_keeps_readable_rows_and_checks_the_logical_limit() {
    let frame = settled_frame();
    let info = frame.info();
    let scalings = PlaneScaling::of_reference_planes(info, info.coded_luma_size());
    let reference = ReferenceSamples {
        source: SampleSource::ForcedBand(&frame, PublishedRows::new(64, 0)),
        scalings: &scalings,
    };

    assert!(reference.settled_plane_view(PlaneId::Y).is_none());
    let view = reference.plane_view(PlaneId::Y, 63, OFFSET).unwrap();
    assert_eq!(view.readable_rows(), HEIGHT);
    assert_eq!(view.sample(HEIGHT - 1, 0), (HEIGHT - 1) as i32);

    for (plane, reason) in [
        (PlaneId::Y, "inter_reference_rows_unpublished"),
        (PlaneId::U, "inter_reference_missing_plane"),
    ] {
        let Err(DecodeError::UnsupportedFeature { unsupported }) =
            reference.plane_view(plane, 64, OFFSET)
        else {
            panic!("expected {reason}");
        };
        assert_eq!(unsupported.reason(), reason);
    }
}

#[test]
fn a_settled_frame_reads_the_same_bytes_through_the_banded_path() {
    let settled = settled_frame();
    let mut plain = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");
    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(&mut plain),
            block(ReferenceSamples::settled(&settled), 0, HEIGHT),
            OFFSET,
        )
    })
    .expect("settled prediction");

    let mut forced = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");
    let _guard = forced_band_scope();
    crate::test_support::with_auto_backend!(backend => {
        motion_compensate_inter_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(&mut forced),
            block(ReferenceSamples::settled(&settled), 0, HEIGHT),
            OFFSET,
        )
    })
    .expect("forced banded prediction");

    assert_eq!(
        plain.samples(PlaneId::Y).expect("settled samples"),
        forced.samples(PlaneId::Y).expect("banded samples")
    );
}

/// Turns forced banded reads on for the caller's scope.
fn forced_band_scope() -> ForcedBand {
    let guard = FORCED_BAND.lock();
    set_forced_banded_reads(true);
    ForcedBand { _guard: guard }
}

struct ForcedBand {
    _guard: MutexGuard<'static, ()>,
}

impl Drop for ForcedBand {
    fn drop(&mut self) {
        set_forced_banded_reads(false);
    }
}

const MULTIREF: &[u8] =
    include_bytes!("../../../../../tests/conformance/vectors/valid/syn-3frame-multiref-64x64.ivf");
const OPFL: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);
const TIP: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"
);
const SUBPEL: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-2frame-subpel-inter-64x64.ivf"
);
const WARP: &[u8] =
    include_bytes!("../../../../../tests/conformance/vectors/valid/syn-warp-inter-128x128.ivf");
const COMPOUND: &[u8] = include_bytes!(
    "../../../../../tests/conformance/vectors/valid/syn-3frame-compound-average-64x64.ivf"
);
const BRIDGE: &[u8] =
    include_bytes!("../../../../../tests/conformance/vectors/valid/syn-bridge-celu-64x64.ivf");

const FIXTURES: &[(&str, &[u8])] = &[
    ("syn-3frame-multiref-64x64", MULTIREF),
    ("syn-8frame-opfl-refine-all-64x64-q120", OPFL),
    ("syn-frame-tip-families-64x64", TIP),
    ("syn-2frame-subpel-inter-64x64", SUBPEL),
    ("syn-warp-inter-128x128", WARP),
    ("syn-3frame-compound-average-64x64", COMPOUND),
    ("syn-bridge-celu-64x64", BRIDGE),
];

#[test]
fn forced_banded_reads_decode_every_inter_fixture_byte_identically() {
    let context = DecodeContext::new(
        DecodeRuntimeConfig::new(ThreadCount::from(4usize))
            .with_frame_delay(FrameDelay::from(4usize)),
    )
    .expect("decode context");

    let expected: Vec<Vec<u8>> = FIXTURES
        .iter()
        .map(|(name, fixture)| {
            let output = collect_raw(&context, fixture)
                .unwrap_or_else(|error| panic!("settled decode of {name} failed: {error}"));
            assert!(!output.is_empty(), "{name} decoded to no bytes");
            output
        })
        .collect();

    let _guard = forced_band_scope();
    for ((name, fixture), expected) in FIXTURES.iter().zip(&expected) {
        let actual = collect_raw(&context, fixture)
            .unwrap_or_else(|error| panic!("banded decode of {name} failed: {error}"));
        assert_eq!(&actual, expected, "{name} diverged under banded reads");
    }
}

fn own_scalings(held: &HeldFrameSamples<'_, u8>) -> [PlaneScaling; 2] {
    let info = held.info();
    PlaneScaling::of_reference_planes(info, info.coded_luma_size())
}
