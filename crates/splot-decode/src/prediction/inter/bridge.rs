// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deterministic bridge-frame reconstruction (AV2 § 5.20.5.2).

use splot_core::headers::frame::FrameSize;
use splot_core::headers::sequence::SequencePartitionConfig;
use splot_core::span::ByteOffset;
use splot_recon::{
    CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo,
    InterpolationFilter, OutputIndex, PixelFormat, PlaneRect, PlaneSize, ReconSample,
};

use crate::bitstream::tile_payload::{bridge_partition_frame_facts, visit_bridge_partition_leaves};
use crate::error::{DecodeHeaderStateError, Result};

use super::MotionVector;
use super::find_mv_stack::{
    MotionFieldLayout, StoredRef, TemporalMotionBlock, TemporalMotionField, TemporalRefs,
};
use super::mc::{McBlockRect, motion_compensate_single_block_into};
use super::mv_scaling::PlaneScaling;
use super::reference::HeldFrameSamples;

const MAX_UNSCALED_TILE: usize = 256;

macro_rules! br_fn {
    ($( $(#[$a:meta])* $v:vis fn $n:ident $([$($g:tt)*])? ($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v fn $n $(<$($g)*>)? ($($p)*) -> $r $b)* };
}

br_fn! {
    /// Reconstructs an `OBU_BRIDGE_FRAME` or `bru_inactive = 1` frame from its sole reference.
    #[cold] #[inline(never)]
    pub fn reconstruct[T: ReconSample](
        backend: splot_core::simd::SimdBackend, held: &HeldFrameSamples<'_, T>, partition: SequencePartitionConfig,
        frame_is_intra: bool, frame_size: FrameSize, visible: PlaneRect, output_index: u64, offset: ByteOffset,
    ) -> Result<DecodedFrame<T>> {
        let ovf = |context| splot_recon::ReconError::ArithmeticOverflow { context };
        let w = usize::try_from(frame_size.width).map_err(|_| ovf("bridge frame width"))?;
        let h = usize::try_from(frame_size.height).map_err(|_| ovf("bridge frame height"))?;
        let luma_size = PlaneSize::new(w, h)?;
        let sw = w.checked_next_multiple_of(8).ok_or_else(|| ovf("bridge storage width"))?;
        let sh = h.checked_next_multiple_of(8).ok_or_else(|| ovf("bridge storage height"))?;
        visible.ensure_within(luma_size)?;
        let rinfo = held.info();
        let scalings = PlaneScaling::of_reference_planes(rinfo, luma_size);
        let reference = held.samples(&scalings);
        let info = DecodedFrameInfo::new(OutputIndex::new(output_index), rinfo.bit_depth(), rinfo.pixel_format(), luma_size, visible)?
            .with_storage_luma_size(PlaneSize::new(sw, sh)?)?;
        let mut ws = CurrentFrameWorkspace::new_recycled(info)?;
        let (pf, hc) = (rinfo.pixel_format(), !rinfo.pixel_format().is_monochrome());
        visit_bridge_rects(scalings[0].is_scaled(), partition, frame_is_intra, pf, sw, sh, &mut |rect| {
            motion_compensate_single_block_into(backend, &mut CurrentFrameSurface::Frame(&mut ws), &reference, rect, MotionVector::ZERO, InterpolationFilter::EightTapSharp, hc, offset)
        })?;
        Ok(ws.freeze(backend)?)
    }
    #[cold] #[inline(never)]
    fn visit_bridge_rects(is_scaled: bool, partition: SequencePartitionConfig, frame_is_intra: bool, pf: PixelFormat, sw: usize, sh: usize, on_rect: &mut dyn FnMut(McBlockRect) -> Result<()>) -> Result<()> {
        if !is_scaled {
            for y in (0..sh).step_by(MAX_UNSCALED_TILE) {
                for x in (0..sw).step_by(MAX_UNSCALED_TILE) {
                    on_rect(McBlockRect::from_luma_rect(x, y, (sw - x).min(MAX_UNSCALED_TILE), (sh - y).min(MAX_UNSCALED_TILE)))?;
                }
            }
            return Ok(());
        }
        let np = if pf.is_monochrome() { 1 } else { 3 };
        let frame = bridge_partition_frame_facts(partition, frame_is_intra, sh / 4, sw / 4, np, pf.subsampling_x() != 0, pf.subsampling_y() != 0)
            .map_err(|_| DecodeHeaderStateError::InvalidInterPartitionState)?;
        visit_bridge_partition_leaves(&frame, &mut |r, c, bs| on_rect(McBlockRect::from_luma_rect(c * 4, r * 4, bs.width_samples(), bs.height_samples())))
    }
    /// Builds the § 7.2 / § 7.23 saved motion field for bridge and `bru_inactive` frames: every covered 8x8 cell references the selected source with a zero motion vector (§ 5.20.5.2, § 7.2).
    #[cold] #[inline(never)]
    pub fn motion_field(frame_size: FrameSize, sb_h4: usize, cur_oh: u32, ref_oh: u32, ref_ohs: &[Option<u32>]) -> Option<TemporalMotionField> {
        let (w, h) = (usize::try_from(frame_size.width).ok()?, usize::try_from(frame_size.height).ok()?);
        let (mc, mr) = (2usize.checked_mul(w.checked_add(7)? >> 3)?, 2usize.checked_mul(h.checked_add(7)? >> 3)?);
        let layout = MotionFieldLayout::new(mr, mc, sb_h4)?;
        let mut field = TemporalMotionField::new_with_metadata(mr, mc, true, (w, h), ref_ohs)?;
        field.set_band_rows8(layout.band_rows8());
        let refs = TemporalRefs::new(cur_oh, [Some(StoredRef::new(ref_oh, ref_ohs)), None]);
        field.record_block(TemporalMotionBlock::new([0, 0, mc, mr], refs.still()));
        Some(field)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::{BitDepth, FramePlanes, PixelFormat, Plane, PlaneId};

    macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
    macro_rules! test_fns { ($(fn $n:ident() $(-> $r:ty)? $b:block)*) => { $(#[test] fn $n() $(-> $r)? $b)* }; }

    helpers! {
        fn part(sb128: bool, sb256: bool) -> SequencePartitionConfig {
            SequencePartitionConfig {
                use_256x256_superblock: sb256, use_128x128_superblock: sb128 && !sb256,
                enable_sdp: false, enable_extended_sdp: false, enable_ext_partitions: true,
                enable_uneven_4way_partitions: false, reduce_pb_aspect_ratio: false, max_pb_aspect_ratio: 8,
            }
        }

        fn run_recon<T: ReconSample>(src: &DecodedFrame<T>, p: SequencePartitionConfig, intra: bool, (w, h): (u32, u32), out: u64) -> Result<DecodedFrame<T>> {
            crate::test_support::with_auto_backend!(b => reconstruct(b, &HeldFrameSamples::Settled(src), p, intra, FrameSize::new(w, h), PlaneRect::new(0, 0, w as usize, h as usize)?, out, ByteOffset::new(0)))
        }

        fn patterned_frame<T: ReconSample>(bd: BitDepth, w: usize, h: usize, pf: PixelFormat, (mx, my, mo, biases): (usize, usize, usize, [usize; 3])) -> Result<DecodedFrame<T>> {
            let (sw, sh) = (w.next_multiple_of(8), h.next_multiple_of(8));
            let info = DecodedFrameInfo::new(OutputIndex::new(0), bd, pf, PlaneSize::new(w, h)?, PlaneRect::new(0, 0, w, h)?)?.with_storage_luma_size(PlaneSize::new(sw, sh)?)?;
            let mut ws = CurrentFrameWorkspace::new(info, T::try_from_u16(0).unwrap())?;
            let (sx, sy) = (usize::from(pf.subsampling_x()), usize::from(pf.subsampling_y()));
            let planes: &[(PlaneId, usize, usize, usize)] = if pf.is_monochrome() {
                &[(PlaneId::Y, sw, sh, biases[0])]
            } else {
                &[(PlaneId::Y, sw, sh, biases[0]), (PlaneId::U, sw >> sx, sh >> sy, biases[1]), (PlaneId::V, sw >> sx, sh >> sy, biases[2])]
            };
            for &(plane, pw, ph, bias) in planes {
                let samples: Vec<T> = (0..ph).flat_map(|y| (0..pw).map(move |x| T::try_from_u16(((x * mx + y * my + bias) % mo) as u16).unwrap())).collect();
                ws.write_rect_with(crate::test_support::test_backend(), plane, PlaneRect::new(0, 0, pw, ph)?, &samples, pw)?;
            }
            Ok(ws.freeze(crate::test_support::test_backend())?)
        }

        fn pat8(w: usize, h: usize, pf: PixelFormat) -> Result<DecodedFrame<u8>> { patterned_frame(BitDepth::Eight, w, h, pf, (7, 11, 251, [13, 71, 157])) }
        fn pat10(w: usize, h: usize, pf: PixelFormat) -> Result<DecodedFrame<u16>> { patterned_frame(BitDepth::Ten, w, h, pf, (13, 19, 1021, [29, 311, 641])) }
    }

    test_fns! {
        fn bridge_reconstruction_preserves_mi_padding_for_later_references() -> Result<()> {
            let info = DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, PixelFormat::Yuv420, PlaneSize::new(10, 14)?, PlaneRect::new(0, 0, 10, 14)?)?.with_storage_luma_size(PlaneSize::new(16, 16)?)?;
            let mut source = CurrentFrameWorkspace::new(info, 0u8)?;
            for (plane, side) in [(PlaneId::Y, 16), (PlaneId::U, 8), (PlaneId::V, 8)] {
                let samples: Vec<u8> = (0..side * side).map(|i| (i % 251) as u8).collect();
                source.write_rect_with(crate::test_support::test_backend(), plane, PlaneRect::new(0, 0, side, side)?, &samples, side)?;
            }
            let (source, p) = (source.freeze(crate::test_support::test_backend())?, part(true, false));
            let bridge = run_recon(&source, p, false, (10, 14), 1)?;
            assert_eq!((bridge.coded_luma_size(), bridge.info().storage_luma_size(), bridge.info().visible_luma_rect()), (info.coded_luma_size(), info.storage_luma_size(), info.visible_luma_rect()));
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] { assert_eq!(bridge.plane(plane), source.plane(plane)); }
            assert_eq!(run_recon(&bridge, p, false, (8, 8), 2)?, run_recon(&source, p, false, (8, 8), 2)?);
            Ok(())
        }

        fn bridge_reconstruction_scaling_tiling_and_sb_boundaries() -> Result<()> {
            let (sz, rect) = (PlaneSize::new(4, 4)?, PlaneRect::new(0, 0, 4, 4)?);
            let src4 = DecodedFrame::try_new(crate::test_support::test_backend(), DecodedFrameInfo::new(OutputIndex::new(7), BitDepth::Eight, PixelFormat::Monochrome, sz, rect)?, FramePlanes::new(Plane::from_vec(sz, 4, rect, (0..16).collect::<Vec<u8>>())?, None, None))?;
            let br4 = run_recon(&src4, part(false, false), false, (2, 3), 11)?;
            assert_eq!((br4.output_index(), br4.coded_luma_size()), (OutputIndex::new(11), PlaneSize::new(2, 3)?));
            assert_ne!(br4.y().visible_rows().flatten().copied().collect::<Vec<_>>(), &[0, 1, 4, 5, 8, 9]);

            let (s420, s444) = (pat8(320, 280, PixelFormat::Yuv420)?, pat10(300, 268, PixelFormat::Yuv444)?);
            let (r420, r444) = (run_recon(&s420, part(true, false), false, (320, 280), 1)?, run_recon(&s444, part(false, true), false, (300, 268), 2)?);
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                assert_eq!(r420.plane(plane), s420.plane(plane));
                assert_eq!(r444.plane(plane), s444.plane(plane));
            }

            let src8 = pat8(400, 320, PixelFormat::Yuv420)?;
            for p in [part(false, false), part(true, false), part(false, true)] {
                assert_eq!(run_recon(&src8, p, false, (320, 280), 3)?.coded_luma_size(), PlaneSize::new(320, 280)?);
            }
            let src10 = pat10(352, 240, PixelFormat::Yuv420)?;
            assert_eq!(run_recon(&src10, part(true, false), false, (320, 200), 4)?.coded_luma_size(), PlaneSize::new(320, 200)?);

            let src_m = pat8(320, 200, PixelFormat::Yuv420)?;
            let (tsz, tvis, tst) = (PlaneSize::new(160, 100)?, PlaneRect::new(0, 0, 160, 100)?, PlaneSize::new(160, 104)?);
            let held = HeldFrameSamples::Settled(&src_m);
            let scalings = PlaneScaling::of_reference_planes(held.info(), tsz);
            let info = DecodedFrameInfo::new(OutputIndex::new(5), BitDepth::Eight, PixelFormat::Yuv420, tsz, tvis)?.with_storage_luma_size(tst)?;
            let mut single_ws = CurrentFrameWorkspace::new_recycled(info)?;
            crate::test_support::with_auto_backend!(b => motion_compensate_single_block_into(b, &mut CurrentFrameSurface::Frame(&mut single_ws), &held.samples(&scalings), McBlockRect::from_luma_rect(0, 0, 160, 104), MotionVector::ZERO, InterpolationFilter::EightTapSharp, true, ByteOffset::new(0)))?;
            let single = single_ws.freeze(crate::test_support::test_backend())?;
            for p in [part(false, false), part(true, false)] { assert_eq!(run_recon(&src_m, p, false, (160, 100), 5)?, single); }

            let src_sb = pat8(352, 240, PixelFormat::Yuv420)?;
            let sb64 = run_recon(&src_sb, part(false, false), false, (320, 200), 6)?;
            let sb128 = run_recon(&src_sb, part(true, false), false, (320, 200), 6)?;
            let sb256_intra = run_recon(&src_sb, part(false, true), true, (320, 200), 6)?;
            assert_ne!(sb64.y(), sb128.y());
            assert_eq!(sb256_intra, sb128);
            Ok(())
        }

        fn bridge_motion_field_metadata_and_bands() {
            let hints = [Some(10), Some(20), Some(30)];
            let field = motion_field(FrameSize::new(16, 16), 16, 25, 20, &hints).expect("motion field");
            assert_eq!(field.metadata(), TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &hints).expect("expected metadata").metadata());
            for y8 in 0..2 { for x8 in 0..2 { assert_eq!(field.stored_cell(y8, x8), Some([1, 0, 0, 1, 0, 0])); } }
            for (p, expected) in [(part(false, false), 8usize), (part(true, false), 16), (part(false, true), 32)] {
                let sb_h4 = crate::tile::frame_superblock_h4(p.seq_sb_size(), false);
                assert_eq!(motion_field(FrameSize::new(128, 128), sb_h4, 20, 10, &[Some(10)]).expect("bridge motion field").layout().band_rows8(), expected);
            }
            assert!(motion_field(FrameSize::new(128, 128), 0, 20, 10, &[Some(10)]).is_none());
            assert!(motion_field(FrameSize::new(128, 128), 8, 20, 10, &[Some(10)]).is_none());
        }
    }
}
