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
fn workspace_alloc_copy_freeze_and_validation() {
    let b = crate::test_backend();
    let fi = info(BitDepth::Ten, PixelFormat::Yuv420, 16, 16);
    let mut ws = CurrentFrameWorkspace::<u16>::new(fi, 512).unwrap();
    assert_eq!(
        (
            ws.plane(PlaneId::Y).unwrap().storage_size(),
            ws.plane(PlaneId::U).unwrap().storage_size(),
            ws.plane(PlaneId::V).unwrap().storage_size()
        ),
        (sz(16, 16), sz(8, 8), sz(8, 8))
    );
    let patch: Vec<u16> = (0..16).map(|i| 100 + i).collect();
    ws.write_rect_with(b, PlaneId::Y, rc(4, 4, 4, 4), &patch, 4)
        .unwrap();
    assert!((0..16).all(|i| {
        ws.reconstructed_sample(PlaneId::Y, 4 + i % 4, 4 + i / 4)
            .unwrap()
            == 100 + i as u16
    }));
    let rows: Vec<_> = ws
        .rect_rows(PlaneId::Y, rc(4, 4, 4, 4))
        .unwrap()
        .map(<[u16]>::to_vec)
        .collect();
    assert_eq!(
        (rows[0].as_slice(), rows[3].as_slice()),
        (&[100, 101, 102, 103][..], &[112, 113, 114, 115][..])
    );
    ws.copy_rect_within_plane(PlaneId::Y, rc(4, 4, 4, 4), rc(6, 6, 4, 4))
        .unwrap();
    assert_eq!(
        (
            ws.reconstructed_sample(PlaneId::Y, 6, 6).unwrap(),
            ws.reconstructed_sample(PlaneId::Y, 9, 9).unwrap()
        ),
        (100, 115)
    );
    let frame = ws.freeze().unwrap();
    assert_eq!(
        (frame.y().storage_size(), frame.u().unwrap().storage_size()),
        (sz(16, 16), sz(8, 8))
    );

    let mut ws8 =
        CurrentFrameWorkspace::<u8>::new(info(BitDepth::Eight, PixelFormat::Monochrome, 8, 8), 128)
            .unwrap();
    assert!(matches!(
        ws8.plane(PlaneId::U),
        Err(ReconError::MissingChromaPlane { plane: PlaneId::U })
    ));
    assert!(matches!(
        ws8.reconstructed_sample(PlaneId::Y, 8, 0),
        Err(ReconError::WorkspaceRectOutOfBounds { .. })
    ));
    assert!(matches!(
        ws8.write_rect_with(b, PlaneId::Y, rc(0, 0, 4, 4), &[0; 16], 3),
        Err(ReconError::StrideTooSmall { .. })
    ));
    assert!(matches!(
        ws8.write_rect_with(b, PlaneId::Y, rc(0, 0, 4, 4), &[0; 8], 4),
        Err(ReconError::BufferLengthMismatch { .. })
    ));
    assert!(matches!(
        ws8.copy_rect_within_plane(PlaneId::Y, rc(0, 0, 4, 4), rc(0, 0, 2, 2)),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert!(matches!(
        ws8.take_intra_prediction_buffer(
            IntraPredictionScratchBuffer::Primary,
            PlaneId::Y,
            65 * 65
        ),
        Err(ReconError::InvalidBounds { .. })
    ));
    let fi10 = info(BitDepth::Ten, PixelFormat::Monochrome, 8, 8);
    assert!(matches!(
        CurrentFrameWorkspace::<u8>::new(fi10, 0),
        Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
    ));
    let mut ws10 = CurrentFrameWorkspace::<u16>::new(fi10, 0).unwrap();
    assert!(matches!(
        ws10.write_rect_with(b, PlaneId::Y, rc(0, 0, 2, 2), &[0, 0, 1024, 0], 2),
        Err(ReconError::SampleOutOfRange { .. })
    ));
}

#[test]
fn clipped_residuals_surfaces_bands_and_packed_publish() {
    fn check_res<T: ReconSample>(bd: BitDepth, base: u16) {
        let max = i32::from(bd.max_sample());
        let res_at = |r: usize, c: usize| (r as i32 * 7 + c as i32 * 3) % 41 - 20;
        for (frame, log2, adj) in [(12, 4, false), (20, 5, false), (40, 6, true)] {
            let mut ws = CurrentFrameWorkspace::<T>::new(
                info(bd, PixelFormat::Monochrome, frame, frame),
                T::try_from_u16(base).unwrap(),
            )
            .unwrap();
            let side = 1usize << log2;
            let src = if adj { side / 2 } else { side };
            let res: Vec<i32> = (0..src * src).map(|i| res_at(i / src, i % src)).collect();
            let mut s = CurrentFrameSurface::Frame(&mut ws);
            if adj {
                s.add_adjusted_residual_rect_block_with(
                    crate::test_backend(),
                    PlaneId::Y,
                    0,
                    0,
                    block(log2, log2),
                    &res,
                )
                .unwrap();
            } else {
                s.add_residual_rect_block_with(
                    crate::test_backend(),
                    PlaneId::Y,
                    0,
                    0,
                    block(log2, log2),
                    &res,
                )
                .unwrap();
            }
            for r in 0..frame {
                for c in 0..frame {
                    let (sr, sc) = if adj { (r / 2, c / 2) } else { (r, c) };
                    assert_eq!(
                        ws.reconstructed_sample(PlaneId::Y, c, r).unwrap().to_u16(),
                        (i32::from(base) + res_at(sr, sc)).clamp(0, max) as u16
                    );
                }
            }
        }
    }
    check_res::<u8>(BitDepth::Eight, 128);
    check_res::<u16>(BitDepth::Ten, 512);

    let b = crate::test_backend();
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let ks = crate::KernelSelection::default();
    let orig = rc(0, 0, 4, 4);
    let mut owned = OwnedFrameRect::<u8>::new(fi, ks, orig, 7).unwrap();
    for rect in [rc(20, 0, 4, 4), rc(0, 20, 4, 4)] {
        for err in [
            owned.reshape(fi, ks, rect),
            CurrentFrameRect::<u8>::from_bands(fi, ks, rect, [None, None, None]).map(drop),
        ] {
            assert!(matches!(
                err,
                Err(ReconError::WorkspaceRectOutOfBounds {
                    plane: PlaneId::Y,
                    ..
                })
            ));
        }
        assert_eq!(owned.luma_rect(), orig);
    }

    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 10).unwrap();
    let mut surf = CurrentFrameSurface::Frame(&mut ws);
    surf.write_u16_rect_with(b, PlaneId::Y, rc(0, 0, 4, 4), &[20; 16], 4)
        .unwrap();
    surf.add_residual_rect_block_with(b, PlaneId::Y, 0, 0, block(2, 2), &[5; 16])
        .unwrap();
    surf.add_constant_residual_rect_block_with(b, PlaneId::Y, 0, 0, block(2, 2), -3)
        .unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 22);

    let mut owned = OwnedFrameRect::<u8>::new(fi, ks, rc(0, 0, 8, 8), 7).unwrap();
    let mut surf = CurrentFrameSurface::OwnedRect(&mut owned);
    surf.write_rect_with(b, PlaneId::Y, rc(0, 0, 4, 4), &[50; 16], 4)
        .unwrap();
    surf.add_residual_rect_block_with(b, PlaneId::Y, 0, 0, block(2, 2), &[10; 16])
        .unwrap();
    assert_eq!(
        surf.rect_rows(PlaneId::Y, rc(0, 0, 4, 1)).unwrap().next(),
        Some(&[60u8; 4][..])
    );
    owned.publish_into(&mut ws).unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 0, 0).unwrap(), 60);
    owned.reshape(fi, ks, rc(8, 8, 8, 8)).unwrap();
    owned.fill(99);
    owned.publish_into(&mut ws).unwrap();
    assert_eq!(ws.reconstructed_sample(PlaneId::Y, 8, 8).unwrap(), 99);

    let (mut yb, mut ub, mut vb) = (vec![0u8; 128], vec![0u8; 32], vec![0u8; 32]);
    let mut rt = CurrentFrameRect::from_bands(
        fi,
        ks,
        rc(0, 8, 16, 8),
        [Some((&mut yb, 16)), Some((&mut ub, 8)), Some((&mut vb, 8))],
    )
    .unwrap();
    let mut surf = CurrentFrameSurface::Rect(&mut rt);
    surf.write_rect_with(b, PlaneId::Y, rc(0, 8, 4, 4), &[33; 16], 4)
        .unwrap();
    assert!(matches!(
        surf.write_rect_with(b, PlaneId::Y, rc(0, 0, 4, 4), &[1; 16], 4),
        Err(ReconError::InvalidBounds { .. })
    ));
    assert_eq!(yb[0], 33);

    assert!(
        CurrentFrameWorkspace::<u8>::new_band(fi, ks, 8, None)
            .unwrap()
            .as_frame_ref()
            .is_err()
    );
    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 42).unwrap();
    let edges = ws
        .intra_dc_edges_for_rect(PlaneId::Y, 4, 4, block(2, 2))
        .unwrap();
    let corner = ws
        .intra_dc_edges_for_rect(PlaneId::Y, 0, 0, block(2, 2))
        .unwrap();
    assert_eq!(
        (
            edges.left_samples(),
            edges.above_samples(),
            corner.left_samples(),
            corner.above_samples()
        ),
        (Some(&[42u8; 4][..]), Some(&[42u8; 4][..]), None, None)
    );
    let mut sc = IntraPredictionScratch::with_capacity(64);
    let buf = sc
        .take_buffer(IntraPredictionScratchBuffer::Primary, PlaneId::Y, 16)
        .unwrap();
    assert_eq!(buf.len(), 16);
    sc.recycle_buffer(IntraPredictionScratchBuffer::Primary, buf);
    ws.swap_intra_prediction_scratch(&mut sc);
    let mut rec = ws.freeze_in_place_clamped().unwrap().into_plane_samples();
    let mut ws2 =
        CurrentFrameWorkspace::<u8>::new_recycled_for_frame(fi, ks, &mut rec, true).unwrap();
    assert_eq!(ws2.plane(PlaneId::Y).unwrap().storage_size(), sz(16, 16));
    ws2.fill_rect(PlaneId::Y, rc(0, 0, 16, 16), 10).unwrap();
    ws2.set_reconstructed_sample(PlaneId::Y, 0, 0, 99).unwrap();
    let f2 = ws2.freeze_in_place_clamped_with_borders(false).unwrap();
    let pb = crate::PLANE_BORDER as u16;
    assert_eq!(
        (
            f2.y().as_plane_ref().borders(),
            f2.y().as_plane_ref().samples()[0]
        ),
        ((pb, pb, pb), 99)
    );
    assert_eq!(f2.into_plane_samples().take(PlaneId::Y)[0], 99);

    let fi288 = info(BitDepth::Ten, PixelFormat::Yuv420, 288, 16);
    for width in [32, 64, 128, 256, 268] {
        let rect = rc(8, 4, width, 8);
        let mut ws = CurrentFrameWorkspace::<u16>::new(fi288, 0).unwrap();
        let mut owned = OwnedFrameRect::new(fi288, ks, rect, 9).unwrap();
        let samples: Vec<_> = (0..width * 8).map(|i| (i % 1023 + 1) as u16).collect();
        let mut surface = CurrentFrameSurface::OwnedRect(&mut owned);
        surface
            .write_rect_with(b, PlaneId::Y, rect, &samples, width)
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
                .write_rect_with(b, plane, chroma, &vec![value; width * 2], width / 2)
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
        for (r, exp) in samples.chunks_exact(width).enumerate() {
            assert!(
                exp.iter()
                    .enumerate()
                    .all(|(c, &s)| ws.reconstructed_sample(PlaneId::Y, c + 8, r + 4).unwrap() == s)
            );
            assert_eq!(
                ws.reconstructed_sample(PlaneId::Y, width + 8, r + 4)
                    .unwrap(),
                0
            );
        }
    }
}
