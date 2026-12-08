// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact table-driven tests for [`CurrentFrameWorkspace`], [`CurrentFrameRect`],
//! [`OwnedFrameRect`], and [`CurrentFrameSurface`].

use super::*;
use crate::{BitDepth, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId, PlaneRect, PlaneSize};

fn sz(w: usize, h: usize) -> PlaneSize {
    PlaneSize::new(w, h).unwrap()
}
fn rc(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
    PlaneRect::new(x, y, w, h).unwrap()
}
fn block(lw: u8, lh: u8) -> IntraRectBlockSize {
    IntraRectBlockSize::new(lw, lh).unwrap()
}
fn info(bd: BitDepth, fmt: PixelFormat, w: usize, h: usize) -> DecodedFrameInfo {
    DecodedFrameInfo::new(OutputIndex::new(0), bd, fmt, sz(w, h), rc(0, 0, w, h)).unwrap()
}

#[test]
fn workspace_allocates_planes_writes_reads_and_freezes() {
    let fi = info(BitDepth::Ten, PixelFormat::Yuv420, 16, 16);
    let mut ws = CurrentFrameWorkspace::<u16>::new(fi, 512).unwrap();
    assert_eq!(ws.plane(PlaneId::Y).unwrap().storage_size(), sz(16, 16));
    assert_eq!(ws.plane(PlaneId::U).unwrap().storage_size(), sz(8, 8));
    assert_eq!(ws.plane(PlaneId::V).unwrap().storage_size(), sz(8, 8));

    let patch: Vec<u16> = (0..16).map(|i| 100 + i).collect();
    ws.write_rect(PlaneId::Y, rc(4, 4, 4, 4), &patch, 4)
        .unwrap();
    for r in 0..4 {
        for c in 0..4 {
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, 4 + c, 4 + r).unwrap(),
                100 + (r * 4 + c) as u16
            );
        }
    }
    let rows: Vec<Vec<u16>> = ws
        .rect_rows(PlaneId::Y, rc(4, 4, 4, 4))
        .unwrap()
        .map(<[u16]>::to_vec)
        .collect();
    assert_eq!(rows[0], &[100, 101, 102, 103]);
    assert_eq!(rows[3], &[112, 113, 114, 115]);

    ws.copy_rect_within_plane(PlaneId::Y, rc(4, 4, 4, 4), rc(6, 6, 4, 4))
        .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 6, 6).unwrap(), 100);
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 9, 9).unwrap(), 115);

    let frame = ws.freeze().unwrap();
    assert_eq!(frame.y().storage_size(), sz(16, 16));
    assert_eq!(frame.u().unwrap().storage_size(), sz(8, 8));
}

#[test]
fn workspace_rejects_invalid_geometry_and_out_of_range_samples() {
    let mono = info(BitDepth::Eight, PixelFormat::Monochrome, 8, 8);
    let mut ws = CurrentFrameWorkspace::<u8>::new(mono, 128).unwrap();
    assert!(matches!(
        ws.plane(PlaneId::U),
        Err(ReconError::MissingChromaPlane { plane: PlaneId::U })
    ));
    assert!(matches!(
        ws.reconstructed_sample(PlaneId::Y, 8, 0),
        Err(ReconError::WorkspaceRectOutOfBounds { .. })
    ));
    assert!(matches!(
        ws.write_rect(PlaneId::Y, rc(0, 0, 4, 4), &[0; 16], 3),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        ws.write_rect(PlaneId::Y, rc(0, 0, 4, 4), &[0; 8], 4),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(matches!(
        ws.copy_rect_within_plane(PlaneId::Y, rc(0, 0, 4, 4), rc(0, 0, 2, 2)),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        ws.take_intra_prediction_buffer(IntraPredictionScratchBuffer::Primary, PlaneId::Y, 65 * 65),
        Err(ReconError::InvalidBounds { .. })
    ));
    let fi10 = info(BitDepth::Ten, PixelFormat::Monochrome, 8, 8);
    assert!(matches!(
        CurrentFrameWorkspace::<u8>::new(fi10, 0),
        Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
    ));
    let mut ws10 = CurrentFrameWorkspace::<u16>::new(fi10, 0).unwrap();
    assert!(matches!(
        ws10.write_rect(PlaneId::Y, rc(0, 0, 2, 2), &[0, 0, 1024, 0], 2),
        Err(ReconError::SampleOutOfRange { .. })
    ));
}

#[test]
fn surfaces_frame_rect_and_owned_rect_support_writes_and_residuals() {
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 10).unwrap();
    {
        let mut s = CurrentFrameSurface::Frame(&mut ws);
        s.write_u16_rect_with(
            crate::test_backend(),
            PlaneId::Y,
            rc(0, 0, 4, 4),
            &[20; 16],
            4,
        )
        .unwrap();
        s.add_residual_rect_block(PlaneId::Y, 0, 0, block(2, 2), &[5; 16])
            .unwrap();
        s.add_constant_residual_rect_block_with(
            crate::test_backend(),
            PlaneId::Y,
            0,
            0,
            block(2, 2),
            -3,
        )
        .unwrap();
    }
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 22);

    let mut owned =
        OwnedFrameRect::<u8>::new(fi, crate::KernelSelection::default(), rc(0, 0, 8, 8), 7)
            .unwrap();
    {
        let mut s = CurrentFrameSurface::OwnedRect(&mut owned);
        s.write_rect(PlaneId::Y, rc(0, 0, 4, 4), &[50; 16], 4)
            .unwrap();
        s.add_residual_rect_block(PlaneId::Y, 0, 0, block(2, 2), &[10; 16])
            .unwrap();
        assert_eq!(
            s.rect_rows(PlaneId::Y, rc(0, 0, 4, 1)).unwrap().next(),
            Some(&[60u8; 4][..])
        );
    }
    owned.publish_into(&mut ws).unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 60);
    owned.retarget(rc(8, 8, 8, 8)).unwrap();
    owned.fill(99);
    owned.publish_into(&mut ws).unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 8, 8).unwrap(), 99);

    let mut y_band = vec![0u8; 16 * 8];
    let mut u_band = vec![0u8; 8 * 4];
    let mut v_band = vec![0u8; 8 * 4];
    let mut rect_target = CurrentFrameRect::from_bands(
        fi,
        crate::KernelSelection::default(),
        rc(0, 8, 16, 8),
        [
            Some((&mut y_band, 16)),
            Some((&mut u_band, 8)),
            Some((&mut v_band, 8)),
        ],
    )
    .unwrap();
    {
        let mut s = CurrentFrameSurface::Rect(&mut rect_target);
        s.write_rect(PlaneId::Y, rc(0, 8, 4, 4), &[33; 16], 4)
            .unwrap();
        assert!(matches!(
            s.write_rect(PlaneId::Y, rc(0, 0, 4, 4), &[1; 16], 4),
            Err(ReconError::InvalidBounds { .. })
        ));
    }
    assert_eq!(y_band[0], 33);
}

#[test]
fn band_workspace_and_intra_edges_behave_as_expected() {
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let band =
        CurrentFrameWorkspace::<u8>::new_band(fi, crate::KernelSelection::default(), 8, None)
            .unwrap();
    assert!(band.as_frame_ref().is_err());

    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 42).unwrap();
    let edges = ws
        .intra_dc_edges_for_rect(PlaneId::Y, 4, 4, block(2, 2))
        .unwrap();
    assert_eq!(edges.left_samples(), Some(&[42u8; 4][..]));
    assert_eq!(edges.above_samples(), Some(&[42u8; 4][..]));
    let corner = ws
        .intra_dc_edges_for_rect(PlaneId::Y, 0, 0, block(2, 2))
        .unwrap();
    assert_eq!(corner.left_samples(), None);
    assert_eq!(corner.above_samples(), None);

    let mut scratch = IntraPredictionScratch::with_capacity(64);
    let buf = scratch
        .take_buffer(IntraPredictionScratchBuffer::Primary, PlaneId::Y, 16)
        .unwrap();
    assert_eq!(buf.len(), 16);
    scratch.recycle_buffer(IntraPredictionScratchBuffer::Primary, buf);
    ws.swap_intra_prediction_scratch(&mut scratch);

    let frozen = ws.freeze_in_place_clamped().unwrap();
    let mut recycled = frozen.into_plane_samples();
    let mut ws2 = CurrentFrameWorkspace::<u8>::new_recycled_for_frame(
        fi,
        crate::KernelSelection::default(),
        &mut recycled,
        true,
    )
    .unwrap();
    assert_eq!(ws2.plane(PlaneId::Y).unwrap().storage_size(), sz(16, 16));
    ws2.fill_rect(PlaneId::Y, rc(0, 0, 16, 16), 10).unwrap();
    ws2.set_reconstructed_sample(PlaneId::Y, 0, 0, 99).unwrap();
    let frame2 = ws2.freeze_in_place_clamped_with_borders(false).unwrap();
    let y2 = frame2.y().as_plane_ref();
    assert_eq!(
        y2.borders(),
        (
            crate::PLANE_BORDER as u16,
            crate::PLANE_BORDER as u16,
            crate::PLANE_BORDER as u16
        )
    );
    assert_eq!(y2.samples()[0], 99);
    let raw_y = frame2.into_plane_samples().take(PlaneId::Y);
    assert_eq!(raw_y[0], 99);
}
