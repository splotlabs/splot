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
    ws.write_rect_with(crate::test_backend(), PlaneId::Y, rc(4, 4, 4, 4), &patch, 4)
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
    let backend = crate::test_backend();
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
        ws.write_rect_with(backend, PlaneId::Y, rc(0, 0, 4, 4), &[0; 16], 3),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        ws.write_rect_with(backend, PlaneId::Y, rc(0, 0, 4, 4), &[0; 8], 4),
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
        ws10.write_rect_with(backend, PlaneId::Y, rc(0, 0, 2, 2), &[0, 0, 1024, 0], 2),
        Err(ReconError::SampleOutOfRange { .. })
    ));
}

#[test]
fn residual_blocks_clipped_by_the_frame_edge_add_column_aligned() {
    fn check<T: ReconSample>(bd: BitDepth, base: u16) {
        let max = i32::from(bd.max_sample());
        let residual_at = |r: usize, c: usize| (r as i32 * 7 + c as i32 * 3) % 41 - 20;
        for (frame, log2, adjusted) in [(12, 4, false), (20, 5, false), (40, 6, true)] {
            let fi = info(bd, PixelFormat::Monochrome, frame, frame);
            let mut ws =
                CurrentFrameWorkspace::<T>::new(fi, T::try_from_u16(base).unwrap()).unwrap();
            let side = 1usize << log2;
            let src = if adjusted { side / 2 } else { side };
            let residual: Vec<i32> = (0..src * src)
                .map(|i| residual_at(i / src, i % src))
                .collect();
            let mut s = CurrentFrameSurface::Frame(&mut ws);
            let size = block(log2, log2);
            if adjusted {
                s.add_adjusted_residual_rect_block_with(
                    crate::test_backend(),
                    PlaneId::Y,
                    0,
                    0,
                    size,
                    &residual,
                )
                .unwrap();
            } else {
                s.add_residual_rect_block_with(
                    crate::test_backend(),
                    PlaneId::Y,
                    0,
                    0,
                    size,
                    &residual,
                )
                .unwrap();
            }
            for r in 0..frame {
                for c in 0..frame {
                    let (sr, sc) = if adjusted { (r / 2, c / 2) } else { (r, c) };
                    let expected = (i32::from(base) + residual_at(sr, sc)).clamp(0, max) as u16;
                    assert_eq!(
                        ws.reconstructed_sample(PlaneId::Y, c, r).unwrap().to_u16(),
                        expected,
                        "{bd:?} frame {frame} block {side} at ({c}, {r})"
                    );
                }
            }
        }
    }
    check::<u8>(BitDepth::Eight, 128);
    check::<u16>(BitDepth::Ten, 512);
}

#[test]
fn invalid_chroma_origin_returns_an_error_without_retargeting() {
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let kernels = crate::KernelSelection::default();
    let original = rc(0, 0, 4, 4);
    let mut owned = OwnedFrameRect::<u8>::new(fi, kernels, original, 7).unwrap();
    for rect in [rc(20, 0, 4, 4), rc(0, 20, 4, 4)] {
        for error in [
            owned.retarget(rect),
            owned.reshape(fi, kernels, rect),
            CurrentFrameRect::<u8>::from_bands(fi, kernels, rect, [None, None, None]).map(drop),
        ] {
            assert!(matches!(
                error,
                Err(ReconError::WorkspaceRectOutOfBounds {
                    plane: PlaneId::Y,
                    ..
                })
            ));
        }
        assert_eq!(owned.luma_rect(), original);
    }
}

#[test]
fn surfaces_frame_rect_and_owned_rect_support_writes_and_residuals() {
    let backend = crate::test_backend();
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 10).unwrap();
    {
        let mut s = CurrentFrameSurface::Frame(&mut ws);
        s.write_u16_rect_with(backend, PlaneId::Y, rc(0, 0, 4, 4), &[20; 16], 4)
            .unwrap();
        s.add_residual_rect_block_with(backend, PlaneId::Y, 0, 0, block(2, 2), &[5; 16])
            .unwrap();
        s.add_constant_residual_rect_block_with(backend, PlaneId::Y, 0, 0, block(2, 2), -3)
            .unwrap();
    }
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 22);

    let mut owned =
        OwnedFrameRect::<u8>::new(fi, crate::KernelSelection::default(), rc(0, 0, 8, 8), 7)
            .unwrap();
    {
        let mut s = CurrentFrameSurface::OwnedRect(&mut owned);
        s.write_rect_with(backend, PlaneId::Y, rc(0, 0, 4, 4), &[50; 16], 4)
            .unwrap();
        s.add_residual_rect_block_with(backend, PlaneId::Y, 0, 0, block(2, 2), &[10; 16])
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
        s.write_rect_with(backend, PlaneId::Y, rc(0, 8, 4, 4), &[33; 16], 4)
            .unwrap();
        assert!(matches!(
            s.write_rect_with(backend, PlaneId::Y, rc(0, 0, 4, 4), &[1; 16], 4),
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

#[test]
fn packed_rectangles_publish_each_row_at_the_workspace_stride() {
    let fi = info(BitDepth::Ten, PixelFormat::Yuv420, 288, 16);
    for width in [32, 64, 128, 256, 268] {
        let rect = rc(8, 4, width, 8);
        let mut ws = CurrentFrameWorkspace::<u16>::new(fi, 0).unwrap();
        let mut owned =
            OwnedFrameRect::new(fi, crate::KernelSelection::default(), rect, 9).unwrap();
        let samples: Vec<_> = (0..width * 8).map(|i| (i % 1023 + 1) as u16).collect();
        let mut surface = CurrentFrameSurface::OwnedRect(&mut owned);
        surface
            .write_rect_with(crate::test_backend(), PlaneId::Y, rect, &samples, width)
            .unwrap();
        let chroma = rc(4, 2, width / 2, 4);
        let planes = [(PlaneId::U, 31), (PlaneId::V, 83)];
        for (plane, value) in planes {
            assert!(
                surface
                    .rect_rows(plane, chroma)
                    .unwrap()
                    .flatten()
                    .all(|&v| v == 9)
            );
            surface
                .write_rect_with(
                    crate::test_backend(),
                    plane,
                    chroma,
                    &vec![value; width * 2],
                    width / 2,
                )
                .unwrap();
        }
        owned.publish_into(&mut ws).unwrap();
        for (plane, value) in planes {
            assert_eq!(ws.reconstructed_sample(plane, 4, 2).unwrap(), value);
            assert_eq!(ws.reconstructed_sample(plane, 5, 3).unwrap(), value);
            assert_eq!(
                ws.reconstructed_sample(plane, 3 + width / 2, 5).unwrap(),
                value
            );
            assert_eq!(ws.reconstructed_sample(plane, 4 + width / 2, 5).unwrap(), 0);
        }
        for (row, expected) in samples.chunks_exact(width).enumerate() {
            for (col, &sample) in expected.iter().enumerate() {
                assert_eq!(
                    ws.reconstructed_sample(PlaneId::Y, col + 8, row + 4)
                        .unwrap(),
                    sample
                );
            }
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, width + 8, row + 4)
                    .unwrap(),
                0
            );
        }
    }
}
