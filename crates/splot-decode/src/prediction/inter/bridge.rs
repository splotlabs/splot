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
use super::find_mv_stack::{MotionFieldLayout, TemporalMotionBlock, TemporalMotionField};
use super::mc::{McBlockRect, motion_compensate_single_block_into};
use super::mv_scaling::PlaneScaling;
use super::reference::HeldFrameSamples;

/// Maximum luma tile side accepted by `splot-recon` subpel MC (AV2 max superblock side).
const MAX_UNSCALED_TILE: usize = 256;

/// Reconstructs an `OBU_BRIDGE_FRAME` or `bru_inactive = 1` frame from its sole reference.
///
/// AV2 § 5.20.2.1 forces `bru_mode = BRU_INACTIVE`; § 5.20.5.2 then fixes every
/// block to reference 0, zero motion vector, skip, and `EIGHTTAP_SHARP`. With bridge
/// frame filters disabled by § 5.18.2, the resulting coded frame is a sharp-filtered,
/// zero-motion prediction from the selected reference, including reference scaling.
#[expect(clippy::too_many_arguments)]
pub fn reconstruct_u16(
    backend: splot_core::simd::SimdBackend,
    held: &HeldFrameSamples<'_, u16>,
    partition: SequencePartitionConfig,
    frame_is_intra: bool,
    frame_size: FrameSize,
    visible: PlaneRect,
    output_index: u64,
    offset: ByteOffset,
) -> Result<DecodedFrame<u16>> {
    reconstruct(
        backend,
        held,
        partition,
        frame_is_intra,
        frame_size,
        visible,
        output_index,
        offset,
    )
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    held: &HeldFrameSamples<'_, T>,
    partition: SequencePartitionConfig,
    frame_is_intra: bool,
    frame_size: FrameSize,
    visible: PlaneRect,
    output_index: u64,
    offset: ByteOffset,
) -> Result<DecodedFrame<T>> {
    let width = usize::try_from(frame_size.width).map_err(|_| {
        splot_recon::ReconError::ArithmeticOverflow {
            context: "bridge frame width",
        }
    })?;
    let height = usize::try_from(frame_size.height).map_err(|_| {
        splot_recon::ReconError::ArithmeticOverflow {
            context: "bridge frame height",
        }
    })?;
    let luma_size = PlaneSize::new(width, height)?;
    let storage_width =
        width
            .checked_next_multiple_of(8)
            .ok_or(splot_recon::ReconError::ArithmeticOverflow {
                context: "bridge storage width",
            })?;
    let storage_height =
        height
            .checked_next_multiple_of(8)
            .ok_or(splot_recon::ReconError::ArithmeticOverflow {
                context: "bridge storage height",
            })?;
    visible.ensure_within(luma_size)?;
    let reference_info = held.info();
    let scalings = PlaneScaling::of_reference_planes(reference_info, luma_size);
    let reference = held.samples(&scalings);
    let info = DecodedFrameInfo::new(
        OutputIndex::new(output_index),
        reference_info.bit_depth(),
        reference_info.pixel_format(),
        luma_size,
        visible,
    )?
    .with_storage_luma_size(PlaneSize::new(storage_width, storage_height)?)?;
    let mut workspace =
        CurrentFrameWorkspace::new_recycled(info, splot_recon::KernelSelection::default())?; // the § 7.23 copy below covers the whole frame rect
    let pixel_format = reference_info.pixel_format();
    let has_chroma = !pixel_format.is_monochrome();
    visit_bridge_rects(
        scalings[0].is_scaled(),
        partition,
        frame_is_intra,
        pixel_format,
        storage_width,
        storage_height,
        &mut |rect| {
            motion_compensate_single_block_into(
                backend,
                &mut CurrentFrameSurface::Frame(&mut workspace),
                reference,
                rect,
                MotionVector::ZERO,
                InterpolationFilter::EightTapSharp,
                has_chroma,
                offset,
            )
        },
    )?;
    Ok(workspace.freeze()?)
}

/// Visits the luma MC rectangles for a bridge or `bru_inactive = 1` frame.
///
/// Unscaled frames (AV2 § 7.2 / § 7.13.3.17: unit scale, zero MV) tile into
/// `<= 256x256` chunks; scaled frames walk the normative § 5.20.2.1 / § 5.20.3.1
/// superblock and boundary-implied partition leaves so each block preserves its
/// § 7.13.3.17 scaled origin and § 7.13.3.18 tap selection.
#[cold]
#[inline(never)]
fn visit_bridge_rects(
    is_scaled: bool,
    partition: SequencePartitionConfig,
    frame_is_intra: bool,
    pixel_format: PixelFormat,
    storage_width: usize,
    storage_height: usize,
    on_rect: &mut dyn FnMut(McBlockRect) -> Result<()>,
) -> Result<()> {
    if !is_scaled {
        for y in (0..storage_height).step_by(MAX_UNSCALED_TILE) {
            let h = (storage_height - y).min(MAX_UNSCALED_TILE);
            for x in (0..storage_width).step_by(MAX_UNSCALED_TILE) {
                let w = (storage_width - x).min(MAX_UNSCALED_TILE);
                on_rect(McBlockRect::from_luma_rect(x, y, w, h))?;
            }
        }
        return Ok(());
    }
    let num_planes = if pixel_format.is_monochrome() { 1 } else { 3 };
    let frame = bridge_partition_frame_facts(
        partition,
        frame_is_intra,
        storage_height / 4,
        storage_width / 4,
        num_planes,
        pixel_format.subsampling_x() != 0,
        pixel_format.subsampling_y() != 0,
    )
    .map_err(|_| DecodeHeaderStateError::InvalidInterPartitionState)?;
    visit_bridge_partition_leaves(&frame, &mut |r, c, b_size| {
        on_rect(McBlockRect::from_luma_rect(
            c * 4,
            r * 4,
            b_size.width_samples(),
            b_size.height_samples(),
        ))
    })
}

/// Builds the § 7.2 / § 7.23 saved motion field for bridge and `bru_inactive`
/// frames: every covered 8x8 cell references the selected source with a zero
/// motion vector (§ 5.20.5.2, § 7.2).
#[cold]
#[inline(never)]
pub fn motion_field(
    frame_size: FrameSize,
    sb_h4: usize,
    current_order_hint: u32,
    reference_order_hint: u32,
    ref_order_hints: &[Option<u32>],
) -> Option<TemporalMotionField> {
    let width = usize::try_from(frame_size.width).ok()?;
    let height = usize::try_from(frame_size.height).ok()?;
    let mi_cols = 2usize.checked_mul(width.checked_add(7)? >> 3)?;
    let mi_rows = 2usize.checked_mul(height.checked_add(7)? >> 3)?;
    let layout = MotionFieldLayout::new(mi_rows, mi_cols, sb_h4)?;
    let mut field = TemporalMotionField::new_with_metadata(
        mi_rows,
        mi_cols,
        true,
        (width, height),
        ref_order_hints,
    )?;
    field.set_band_rows8(layout.band_rows8());
    field.record_block(TemporalMotionBlock::new(
        0,
        0,
        mi_cols,
        mi_rows,
        mi_rows,
        mi_cols,
        current_order_hint,
        [Some(reference_order_hint), None],
        [MotionVector::ZERO; 2],
        [None; 2],
    ));
    Some(field)
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_recon::{BitDepth, FramePlanes, PixelFormat, Plane, PlaneId};

    fn test_partition(sb128: bool, sb256: bool) -> SequencePartitionConfig {
        SequencePartitionConfig {
            use_256x256_superblock: sb256,
            use_128x128_superblock: sb128 && !sb256,
            enable_sdp: false,
            enable_extended_sdp: false,
            enable_ext_partitions: true,
            enable_uneven_4way_partitions: false,
            reduce_pb_aspect_ratio: false,
            max_pb_aspect_ratio: 8,
        }
    }

    #[test]
    fn bridge_reconstruction_preserves_mi_padding_for_later_references() -> Result<()> {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            PlaneSize::new(10, 14)?,
            PlaneRect::new(0, 0, 10, 14)?,
        )?
        .with_storage_luma_size(PlaneSize::new(16, 16)?)?;
        let mut source = CurrentFrameWorkspace::new(info, 0u8)?;
        for (plane, side) in [(PlaneId::Y, 16), (PlaneId::U, 8), (PlaneId::V, 8)] {
            let samples: Vec<u8> = (0..side * side).map(|i| (i % 251) as u8).collect();
            source.write_rect_with(
                crate::test_support::test_backend(),
                plane,
                PlaneRect::new(0, 0, side, side)?,
                &samples,
                side,
            )?;
        }
        let source = source.freeze()?;
        let partition = test_partition(true, false);
        let bridge = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            partition,
            false,
            FrameSize::new(10, 14),
            info.visible_luma_rect(),
            1,
            ByteOffset::new(0),
        ))?;
        assert_eq!(bridge.coded_luma_size(), info.coded_luma_size());
        assert_eq!(bridge.info().storage_luma_size(), info.storage_luma_size());
        assert_eq!(bridge.info().visible_luma_rect(), info.visible_luma_rect());
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(bridge.plane(plane), source.plane(plane));
        }

        let from_source = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            partition,
            false,
            FrameSize::new(8, 8),
            PlaneRect::new(0, 0, 8, 8)?,
            2,
            ByteOffset::new(0),
        ))?;
        let from_bridge = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&bridge),
            partition,
            false,
            FrameSize::new(8, 8),
            PlaneRect::new(0, 0, 8, 8)?,
            2,
            ByteOffset::new(0),
        ))?;
        assert_eq!(from_bridge, from_source);
        Ok(())
    }

    #[test]
    fn bridge_reconstruction_scales_the_selected_reference() -> Result<()> {
        let source_size = PlaneSize::new(4, 4)?;
        let source_rect = PlaneRect::new(0, 0, 4, 4)?;
        let source_info = DecodedFrameInfo::new(
            OutputIndex::new(7),
            BitDepth::Eight,
            PixelFormat::Monochrome,
            source_size,
            source_rect,
        )?;
        let source = DecodedFrame::try_new(
            source_info,
            FramePlanes::new(
                Plane::from_vec(source_size, 4, source_rect, (0..16).collect::<Vec<u8>>())?,
                None,
                None,
            ),
        )?;

        let bridge = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            test_partition(false, false),
            false,
            FrameSize::new(2, 3),
            PlaneRect::new(0, 0, 2, 3)?,
            11,
            ByteOffset::new(0),
        ))?;

        assert_eq!(bridge.output_index(), OutputIndex::new(11));
        assert_eq!(bridge.coded_luma_size(), PlaneSize::new(2, 3)?);
        let visible: Vec<_> = bridge.y().visible_rows().flatten().copied().collect();
        assert_ne!(visible, &[0, 1, 4, 5, 8, 9]);
        Ok(())
    }

    #[test]
    fn bru_inactive_motion_field_preserves_full_ref_order_hints_and_nonzero_bru_ref() {
        let hints = [Some(10), Some(20), Some(30)];
        let field = motion_field(FrameSize::new(16, 16), 16, 25, 20, &hints).expect("motion field");
        let expected_meta = TemporalMotionField::new_with_metadata(4, 4, true, (16, 16), &hints)
            .expect("expected metadata")
            .metadata();
        assert_eq!(field.metadata(), expected_meta);
        for y8 in 0..2 {
            for x8 in 0..2 {
                assert_eq!(field.stored_cell(y8, x8), Some([1, 0, 0, 1, 0, 0]));
            }
        }
    }

    #[test]
    fn bridge_motion_field_sets_band_rows_from_superblock_height() {
        let hints = [Some(10)];
        for (partition, expected_band_rows8) in [
            (test_partition(false, false), 8usize),
            (test_partition(true, false), 16usize),
            (test_partition(false, true), 32usize),
        ] {
            let sb_h4 = crate::tile::frame_superblock_h4(partition.seq_sb_size(), false);
            let field = motion_field(FrameSize::new(128, 128), sb_h4, 20, 10, &hints)
                .expect("bridge motion field");
            assert_eq!(field.layout().band_rows8(), expected_band_rows8);
        }
        assert!(motion_field(FrameSize::new(128, 128), 0, 20, 10, &hints).is_none());
        assert!(motion_field(FrameSize::new(128, 128), 8, 20, 10, &hints).is_none());
    }

    fn patterned_frame_u8(
        width: usize,
        height: usize,
        pixel_format: PixelFormat,
    ) -> Result<DecodedFrame<u8>> {
        let storage_w = width.next_multiple_of(8);
        let storage_h = height.next_multiple_of(8);
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            pixel_format,
            PlaneSize::new(width, height)?,
            PlaneRect::new(0, 0, width, height)?,
        )?
        .with_storage_luma_size(PlaneSize::new(storage_w, storage_h)?)?;
        let mut ws = CurrentFrameWorkspace::new(info, 0u8)?;
        let sub_x = usize::from(pixel_format.subsampling_x());
        let sub_y = usize::from(pixel_format.subsampling_y());
        let planes: &[(PlaneId, usize, usize)] = if pixel_format.is_monochrome() {
            &[(PlaneId::Y, storage_w, storage_h)]
        } else {
            &[
                (PlaneId::Y, storage_w, storage_h),
                (PlaneId::U, storage_w >> sub_x, storage_h >> sub_y),
                (PlaneId::V, storage_w >> sub_x, storage_h >> sub_y),
            ]
        };
        for &(plane, pw, ph) in planes {
            let mut samples = Vec::with_capacity(pw * ph);
            let bias = match plane {
                PlaneId::Y => 13usize,
                PlaneId::U => 71,
                PlaneId::V => 157,
            };
            for y in 0..ph {
                for x in 0..pw {
                    samples.push(((x * 7 + y * 11 + bias) % 251) as u8);
                }
            }
            ws.write_rect_with(
                crate::test_support::test_backend(),
                plane,
                PlaneRect::new(0, 0, pw, ph)?,
                &samples,
                pw,
            )?;
        }
        Ok(ws.freeze()?)
    }

    fn patterned_frame_u16(
        width: usize,
        height: usize,
        pixel_format: PixelFormat,
    ) -> Result<DecodedFrame<u16>> {
        let storage_w = width.next_multiple_of(8);
        let storage_h = height.next_multiple_of(8);
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Ten,
            pixel_format,
            PlaneSize::new(width, height)?,
            PlaneRect::new(0, 0, width, height)?,
        )?
        .with_storage_luma_size(PlaneSize::new(storage_w, storage_h)?)?;
        let mut ws = CurrentFrameWorkspace::new(info, 0u16)?;
        let sub_x = usize::from(pixel_format.subsampling_x());
        let sub_y = usize::from(pixel_format.subsampling_y());
        for (plane, pw, ph) in [
            (PlaneId::Y, storage_w, storage_h),
            (PlaneId::U, storage_w >> sub_x, storage_h >> sub_y),
            (PlaneId::V, storage_w >> sub_x, storage_h >> sub_y),
        ] {
            let mut samples = Vec::with_capacity(pw * ph);
            let bias = match plane {
                PlaneId::Y => 29usize,
                PlaneId::U => 311,
                PlaneId::V => 641,
            };
            for y in 0..ph {
                for x in 0..pw {
                    samples.push(((x * 13 + y * 19 + bias) % 1021) as u16);
                }
            }
            ws.write_rect_with(
                crate::test_support::test_backend(),
                plane,
                PlaneRect::new(0, 0, pw, ph)?,
                &samples,
                pw,
            )?;
        }
        Ok(ws.freeze()?)
    }

    #[test]
    fn bridge_reconstruction_tiles_unscaled_frames_over_256_samples() -> Result<()> {
        let source_420 = patterned_frame_u8(320, 280, PixelFormat::Yuv420)?;
        let rebuilt_420 = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source_420),
            test_partition(true, false),
            false,
            FrameSize::new(320, 280),
            source_420.info().visible_luma_rect(),
            1,
            ByteOffset::new(0),
        ))?;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(rebuilt_420.plane(plane), source_420.plane(plane));
        }

        let source_10bit_444 = patterned_frame_u16(300, 268, PixelFormat::Yuv444)?;
        let rebuilt_10bit_444 = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source_10bit_444),
            test_partition(false, true),
            false,
            FrameSize::new(300, 268),
            source_10bit_444.info().visible_luma_rect(),
            2,
            ByteOffset::new(0),
        ))?;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            assert_eq!(
                rebuilt_10bit_444.plane(plane),
                source_10bit_444.plane(plane)
            );
        }
        Ok(())
    }

    #[test]
    fn bridge_reconstruction_tiles_scaled_frames_over_256_samples() -> Result<()> {
        let source_8bit = patterned_frame_u8(400, 320, PixelFormat::Yuv420)?;
        for partition in [
            test_partition(false, false),
            test_partition(true, false),
            test_partition(false, true),
        ] {
            let scaled = crate::test_support::with_auto_backend!(backend => reconstruct(
                backend,
                &HeldFrameSamples::Settled(&source_8bit),
                partition,
                false,
                FrameSize::new(320, 280),
                PlaneRect::new(0, 0, 320, 280)?,
                3,
                ByteOffset::new(0),
            ))?;
            assert_eq!(scaled.coded_luma_size(), PlaneSize::new(320, 280)?);
        }

        let source_10bit = patterned_frame_u16(352, 240, PixelFormat::Yuv420)?;
        let scaled_10bit = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source_10bit),
            test_partition(true, false),
            false,
            FrameSize::new(320, 200),
            PlaneRect::new(0, 0, 320, 200)?,
            4,
            ByteOffset::new(0),
        ))?;
        assert_eq!(scaled_10bit.coded_luma_size(), PlaneSize::new(320, 200)?);
        Ok(())
    }

    #[test]
    fn bridge_reconstruction_tiled_matches_single_block_within_256_samples() -> Result<()> {
        let source = patterned_frame_u8(320, 200, PixelFormat::Yuv420)?;
        let target_size = PlaneSize::new(160, 100)?;
        let target_visible = PlaneRect::new(0, 0, 160, 100)?;
        let target_storage = PlaneSize::new(160, 104)?;

        let held = HeldFrameSamples::Settled(&source);
        let scalings = PlaneScaling::of_reference_planes(held.info(), target_size);
        let reference = held.samples(&scalings);
        let info = DecodedFrameInfo::new(
            OutputIndex::new(5),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            target_size,
            target_visible,
        )?
        .with_storage_luma_size(target_storage)?;
        let mut single_ws =
            CurrentFrameWorkspace::new_recycled(info, splot_recon::KernelSelection::default())?;
        crate::test_support::with_auto_backend!(backend => motion_compensate_single_block_into(
            backend,
            &mut CurrentFrameSurface::Frame(&mut single_ws),
            reference,
            McBlockRect::from_luma_rect(0, 0, 160, 104),
            MotionVector::ZERO,
            InterpolationFilter::EightTapSharp,
            true,
            ByteOffset::new(0),
        ))?;
        let single_frame = single_ws.freeze()?;

        for partition in [test_partition(false, false), test_partition(true, false)] {
            let tiled = crate::test_support::with_auto_backend!(backend => reconstruct(
                backend,
                &held,
                partition,
                false,
                FrameSize::new(160, 100),
                target_visible,
                5,
                ByteOffset::new(0),
            ))?;
            assert_eq!(tiled, single_frame);
        }
        Ok(())
    }

    #[test]
    fn bridge_reconstruction_scaled_honors_superblock_boundaries() -> Result<()> {
        let source = patterned_frame_u8(352, 240, PixelFormat::Yuv420)?;
        let sb64 = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            test_partition(false, false),
            false,
            FrameSize::new(320, 200),
            PlaneRect::new(0, 0, 320, 200)?,
            6,
            ByteOffset::new(0),
        ))?;
        let sb128 = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            test_partition(true, false),
            false,
            FrameSize::new(320, 200),
            PlaneRect::new(0, 0, 320, 200)?,
            6,
            ByteOffset::new(0),
        ))?;
        let single_pic_sb256 = crate::test_support::with_auto_backend!(backend => reconstruct(
            backend,
            &HeldFrameSamples::Settled(&source),
            test_partition(false, true),
            true,
            FrameSize::new(320, 200),
            PlaneRect::new(0, 0, 320, 200)?,
            6,
            ByteOffset::new(0),
        ))?;
        assert_ne!(sb64.y(), sb128.y());
        assert_eq!(single_pic_sb256, sb128);
        Ok(())
    }
}
