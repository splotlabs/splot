// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Banded reference-read tests.

use parking_lot::{Mutex, MutexGuard};
use splot_core::span::ByteOffset;
use splot_parallel::{FrameDelay, ThreadCount};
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

const WIDTH: usize = 64;
const HEIGHT: usize = 128;
const OFFSET: ByteOffset = ByteOffset::new(0);
static FORCED_BAND: Mutex<()> = Mutex::new(());

macro_rules! vec_ivf {
    ($n:literal) => {
        (
            $n,
            include_bytes!(concat!(
                "../../../../../tests/conformance/vectors/valid/",
                $n,
                ".ivf"
            ))
            .as_slice(),
        )
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const FIXTURES: &[(&str, &[u8])] = &[
    vec_ivf!("syn-3frame-multiref-64x64"),
    vec_ivf!("syn-8frame-opfl-refine-all-64x64-q120"),
    vec_ivf!("syn-frame-tip-families-64x64"),
    vec_ivf!("syn-2frame-subpel-inter-64x64"),
    vec_ivf!("syn-warp-inter-128x128"),
    vec_ivf!("syn-3frame-compound-average-64x64"),
    vec_ivf!("syn-bridge-celu-64x64"),
];

helpers! {
    struct ForcedBand { _guard: MutexGuard<'static, ()> }
    impl Drop for ForcedBand { fn drop(&mut self) { set_forced_banded_reads(false); } }

    fn forced_band_scope() -> ForcedBand {
        let guard = FORCED_BAND.lock();
        set_forced_banded_reads(true);
        ForcedBand { _guard: guard }
    }

    fn collect_raw(context: &DecodeContext, bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
        let mut raw = Vec::new();
        context.decode_raw_bytes(bytes, DecodeOptions::default(), &mut raw)?;
        Ok(raw)
    }

    fn info(w: usize, h: usize) -> DecodedFrameInfo {
        DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, PixelFormat::Monochrome, PlaneSize::new(w, h).expect("frame size"), PlaneRect::new(0, 0, w, h).expect("visible rect")).expect("frame info")
    }

    fn settled_frame() -> DecodedFrame<u8> {
        let mut ws = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");
        for row in 0..HEIGHT { ws.fill_rect(PlaneId::Y, PlaneRect::new(0, row, WIDTH, 1).expect("row rect"), (row % 251) as u8).expect("row fill"); }
        ws.freeze().expect("frozen frame")
    }

    fn published_progress(published: usize) -> (RefFrameSlot<u8>, FrameSlotWriter<u8>) {
        let (slot, writer) = RefFrameSlot::pending(info(WIDTH, HEIGHT)).expect("pending slot");
        let progress = writer.progress_handle();
        progress.begin(&[(0, published), (published, HEIGHT)]).expect("stripe geometry");
        let mut lease = progress.direct_stripe(0).expect("stripe lease");
        let mut target = lease.take_target().expect("stripe target");
        let mut y = target.take(PlaneId::Y).expect("luma target");
        let (stride, origin_y) = (y.stride(), y.origin_y());
        for (row, samples) in y.u8_samples_mut().expect("u8 luma").chunks_exact_mut(stride).enumerate() {
            samples.fill(((origin_y + row) % 251) as u8);
        }
        drop(y);
        assert!(lease.submit());
        (slot, writer)
    }

    fn block(reference: ReferenceSamples<'_, u8>, luma_y: usize, luma_h: usize) -> InterBlockParams<'_, u8> {
        InterBlockParams::single(reference, McBlockRect::from_luma_rect(0, luma_y, WIDTH, luma_h), MotionVector::ZERO, InterpolationFilter::EightTap).with_chroma(false)
    }

    fn own_scalings(held: &HeldFrameSamples<'_, u8>) -> [PlaneScaling; 2] {
        let info = held.info();
        PlaneScaling::of_reference_planes(info, info.coded_luma_size())
    }
}

test_fns! {
    fn reference_waits_for_mi_padding_rows_to_be_published() {
        let info = info(270, 270).with_storage_luma_size(PlaneSize::new(272, 272).unwrap()).unwrap();
        let (slot, writer) = RefFrameSlot::<u8>::pending(info).unwrap();
        let progress = writer.progress_handle();
        progress.begin(&[(0, 270), (270, 272)]).expect("stripe geometry");
        for (stripe, value) in [(0, 11), (1, 77)] {
            let mut lease = progress.direct_stripe(stripe).unwrap();
            lease.take_target().unwrap().take(PlaneId::Y).unwrap().u8_samples_mut().unwrap().fill(value);
            assert!(lease.submit());
            let published = PublishedFrame::of_slot(&slot).unwrap();
            let reference = ReferenceSamples::publishing(&published);
            let view = reference.plane_view(PlaneId::Y, 269, OFFSET).unwrap();
            assert_eq!(((view.width(), view.height()), view.sample(269, 271)), ((272, 272), 11));
            if stripe == 0 {
                assert!(reference.banded_plane_view(PlaneId::Y, 270, OFFSET).is_err());
            } else {
                assert_eq!(reference.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).unwrap().sample(271, 271), 77);
            }
        }
        assert_eq!(progress.published_luma_rows(), 272);
    }

    fn banded_reads_match_settled_and_enforce_watermarks() {
        let crop_info = DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, PixelFormat::Monochrome, PlaneSize::new(270, 270).unwrap(), PlaneRect::new(2, 2, 266, 266).unwrap()).unwrap()
            .with_storage_luma_size(PlaneSize::new(272, 272).unwrap()).unwrap();
        let mut ws = CurrentFrameWorkspace::new(crop_info, 0u8).unwrap();
        ws.set_reconstructed_sample(PlaneId::Y, 0, 0, 31).unwrap();
        ws.set_reconstructed_sample(PlaneId::Y, 271, 271, 201).unwrap();
        let cropped = ws.freeze().unwrap();
        let r_crop = ReferenceSamples::settled(&cropped);
        let v_crop = r_crop.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).unwrap();
        assert_eq!(((v_crop.width(), v_crop.height()), v_crop.sample(0, 0), v_crop.sample(271, 271), r_crop.info().coded_luma_size()), ((272, 272), 31, 201, PlaneSize::new(270, 270).unwrap()));

        let settled = settled_frame();
        let (slot, _writer) = published_progress(64);
        let held = HeldFrameSamples::Filtering(PublishedFrame::of_slot(&slot).expect("a prefix"));
        let scalings = own_scalings(&held);
        let banded = held.samples(&scalings);

        let sv = ReferenceSamples::settled(&settled).plane_view(PlaneId::Y, 63, OFFSET).expect("settled view");
        let bv = banded.plane_view(PlaneId::Y, 63, OFFSET).expect("admitted read");
        assert_eq!((bv.width(), bv.height()), (sv.width(), sv.height()));
        for row in 0..64 { for col in 0..sv.width() { assert_eq!(bv.sample(row, col), sv.sample(row, col), "({row}, {col})"); } }

        let err = banded.plane_view(PlaneId::Y, 64, OFFSET).expect_err("unpublished row refused");
        assert!(format!("{err}").contains("published"), "unexpected diagnostic: {err}");
        assert!(banded.plane_view(PlaneId::Y, ALL_ROWS, OFFSET).is_err());

        let mut output = CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("workspace");
        crate::test_support::with_auto_backend!(b => motion_compensate_inter_block_into(b, &mut CurrentFrameSurface::Frame(&mut output), block(banded, 96, 16), OFFSET)).expect_err("below watermark");
        crate::test_support::with_auto_backend!(b => motion_compensate_inter_block_into(b, &mut CurrentFrameSurface::Frame(&mut output), block(banded, 0, 16), OFFSET)).expect("inside watermark");

        let sinfo = settled.info();
        let sscalings = PlaneScaling::of_reference_planes(sinfo, sinfo.coded_luma_size());
        let forced_ref = ReferenceSamples { source: SampleSource::ForcedBand(&settled, PublishedRows::new(64, 0)), scalings: &sscalings };
        assert!(forced_ref.settled_plane_view(PlaneId::Y).is_none());
        let fview = forced_ref.plane_view(PlaneId::Y, 63, OFFSET).unwrap();
        assert_eq!((fview.readable_rows(), fview.sample(HEIGHT - 1, 0)), (HEIGHT, (HEIGHT - 1) as i32));
        for (plane, reason) in [(PlaneId::Y, "inter_reference_rows_unpublished"), (PlaneId::U, "inter_reference_missing_plane")] {
            let Err(DecodeError::UnsupportedFeature { unsupported }) = forced_ref.plane_view(plane, 64, OFFSET) else { panic!("expected {reason}"); };
            assert_eq!(unsupported.reason(), reason);
        }

        let (mut plain, mut forced) = (CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("ws"), CurrentFrameWorkspace::new(info(WIDTH, HEIGHT), 0u8).expect("ws"));
        crate::test_support::with_auto_backend!(b => motion_compensate_inter_block_into(b, &mut CurrentFrameSurface::Frame(&mut plain), block(ReferenceSamples::settled(&settled), 0, HEIGHT), OFFSET)).expect("settled");
        let _guard = forced_band_scope();
        crate::test_support::with_auto_backend!(b => motion_compensate_inter_block_into(b, &mut CurrentFrameSurface::Frame(&mut forced), block(ReferenceSamples::settled(&settled), 0, HEIGHT), OFFSET)).expect("forced");
        assert_eq!(plain.samples(PlaneId::Y).expect("settled"), forced.samples(PlaneId::Y).expect("banded"));
    }

    fn forced_banded_reads_decode_every_inter_fixture_byte_identically() {
        let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(4usize)).with_frame_delay(FrameDelay::from(4usize))).expect("decode context");
        let expected: Vec<Vec<u8>> = FIXTURES.iter().map(|(name, fixture)| {
            let out = collect_raw(&ctx, fixture).unwrap_or_else(|e| panic!("settled decode of {name} failed: {e}"));
            assert!(!out.is_empty(), "{name} decoded to no bytes");
            out
        }).collect();
        let _guard = forced_band_scope();
        for ((name, fixture), expected) in FIXTURES.iter().zip(&expected) {
            let actual = collect_raw(&ctx, fixture).unwrap_or_else(|e| panic!("banded decode of {name} failed: {e}"));
            assert_eq!(&actual, expected, "{name} diverged under banded reads");
        }
    }
}
