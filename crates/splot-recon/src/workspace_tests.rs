// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compact table-driven tests for [`CurrentFrameWorkspace`],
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
    let (b, y) = (crate::test_backend(), PlaneId::Y);
    let fi = info(BitDepth::Ten, PixelFormat::Yuv420, 16, 16);
    let mut ws = CurrentFrameWorkspace::<u16>::new(fi, 512).unwrap();
    assert_eq!(
        [y, PlaneId::U, PlaneId::V].map(|p| ws.plane(p).unwrap().storage_size()),
        [sz(16, 16), sz(8, 8), sz(8, 8)]
    );
    let patch: Vec<u16> = (100..116).collect();
    ws.write_rect_with(b, y, rc(4, 4, 4, 4), &patch, 4).unwrap();
    let sample = |ws: &CurrentFrameWorkspace<u16>, x, r| ws.reconstructed_sample(y, x, r).unwrap();
    assert!((0..16).all(|i| sample(&ws, 4 + i % 4, 4 + i / 4) == 100 + i as u16));
    let mut rows = ws.rect_rows(y, rc(4, 4, 4, 4)).unwrap();
    assert_eq!(rows.next(), Some(&[100, 101, 102, 103][..]));
    assert_eq!(rows.nth(2), Some(&[112, 113, 114, 115][..]));
    ws.copy_rect_within_plane(y, rc(4, 4, 4, 4), rc(6, 6, 4, 4))
        .unwrap();
    assert_eq!((sample(&ws, 6, 6), sample(&ws, 9, 9)), (100, 115));
    let frame = ws.freeze(crate::test_backend()).unwrap();
    assert_eq!(
        (frame.y().storage_size(), frame.u().unwrap().storage_size()),
        (sz(16, 16), sz(8, 8))
    );

    let fi8 = info(BitDepth::Eight, PixelFormat::Monochrome, 8, 8);
    let fi10 = info(BitDepth::Ten, PixelFormat::Monochrome, 8, 8);
    let mut w8 = CurrentFrameWorkspace::<u8>::new(fi8, 128).unwrap();
    let mut w10 = CurrentFrameWorkspace::<u16>::new(fi10, 0).unwrap();
    let errs = [
        w8.plane(PlaneId::U).unwrap_err(),
        w8.reconstructed_sample(y, 8, 0).unwrap_err(),
        w8.write_rect_with(b, y, rc(0, 0, 4, 4), &[0; 16], 3)
            .unwrap_err(),
        w8.write_rect_with(b, y, rc(0, 0, 4, 4), &[0; 8], 4)
            .unwrap_err(),
        w8.copy_rect_within_plane(y, rc(0, 0, 4, 4), rc(0, 0, 2, 2))
            .unwrap_err(),
        CurrentFrameWorkspace::<u8>::new(fi10, 0).unwrap_err(),
        w10.write_rect_with(b, y, rc(0, 0, 2, 2), &[0, 0, 1024, 0], 2)
            .unwrap_err(),
    ];
    assert!(matches!(
        errs,
        [
            ReconError::MissingChromaPlane { plane: PlaneId::U },
            ReconError::WorkspaceRectOutOfBounds { .. },
            ReconError::StrideTooSmall { .. },
            ReconError::BufferLengthMismatch { .. },
            ReconError::InvalidBounds { .. },
            ReconError::SampleTypeUnsupportedBitDepth { .. },
            ReconError::SampleOutOfRange { .. },
        ]
    ));
}

#[test]
fn clipped_residuals_surfaces_bands_and_packed_publish() {
    fn check_res<T: ReconSample>(bd: BitDepth, base: u16) {
        let (max, be, py) = (
            i32::from(bd.max_sample()),
            crate::test_backend(),
            PlaneId::Y,
        );
        let res_at = |row: usize, col: usize| (row as i32 * 7 + col as i32 * 3) % 41 - 20;
        for (frame, log2, adj) in [(12, 4, false), (20, 5, false), (40, 6, true)] {
            let fi = info(bd, PixelFormat::Monochrome, frame, frame);
            let mut ws =
                CurrentFrameWorkspace::<T>::new(fi, T::try_from_u16(base).unwrap()).unwrap();
            let src = (1usize << log2) >> usize::from(adj);
            let res: Vec<i32> = (0..src * src).map(|i| res_at(i / src, i % src)).collect();
            let mut surf = CurrentFrameSurface::Frame(&mut ws);
            let op = if adj {
                CurrentFrameSurface::add_adjusted_residual_rect_block_with
            } else {
                CurrentFrameSurface::add_residual_rect_block_with
            };
            op(&mut surf, be, py, 0, 0, block(log2, log2), &res).unwrap();
            for row in 0..frame {
                for col in 0..frame {
                    let (sr, sc) = if adj { (row / 2, col / 2) } else { (row, col) };
                    let want = (i32::from(base) + res_at(sr, sc)).clamp(0, max) as u16;
                    assert_eq!(
                        ws.reconstructed_sample(py, col, row).unwrap().to_u16(),
                        want
                    );
                }
            }
        }
    }
    check_res::<u8>(BitDepth::Eight, 128);
    check_res::<u16>(BitDepth::Ten, 512);

    let (be, py) = (crate::test_backend(), PlaneId::Y);
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 16, 16);
    let orig = rc(0, 0, 4, 4);
    let mut owned = OwnedFrameRect::<u8>::new(fi, orig, 7).unwrap();
    for rect in [rc(20, 0, 4, 4), rc(0, 20, 4, 4)] {
        assert!(matches!(
            owned.reshape(fi, rect),
            Err(ReconError::WorkspaceRectOutOfBounds {
                plane: PlaneId::Y,
                ..
            })
        ));
        assert_eq!(owned.luma_rect(), orig);
    }

    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 10).unwrap();
    let mut surf = CurrentFrameSurface::Frame(&mut ws);
    surf.write_rect_with(be, py, orig, &[20; 16], 4).unwrap();
    surf.add_residual_rect_block_with(be, py, 0, 0, block(2, 2), &[5; 16])
        .unwrap();
    surf.add_constant_residual_rect_block_with(be, py, 0, 0, block(2, 2), -3)
        .unwrap();
    assert_eq!(ws.reconstructed_sample(py, 0, 0).unwrap(), 22);

    let mut owned = OwnedFrameRect::<u8>::new(fi, rc(0, 0, 8, 8), 7).unwrap();
    let mut surf = CurrentFrameSurface::OwnedRect(&mut owned);
    surf.write_rect_with(be, py, orig, &[50; 16], 4).unwrap();
    surf.add_residual_rect_block_with(be, py, 0, 0, block(2, 2), &[10; 16])
        .unwrap();
    assert_eq!(
        surf.rect_rows(py, rc(0, 0, 4, 1)).unwrap().next(),
        Some(&[60u8; 4][..])
    );
    assert!(matches!(
        surf.write_rect_with(be, py, rc(8, 8, 4, 4), &[1; 16], 4),
        Err(ReconError::InvalidBounds { .. })
    ));
    owned.publish_into(&mut ws).unwrap();
    owned.reshape(fi, rc(8, 8, 8, 8)).unwrap();
    owned.fill(99);
    owned.publish_into(&mut ws).unwrap();
    assert_eq!(ws.reconstructed_sample(py, 0, 0).unwrap(), 60);
    assert_eq!(ws.reconstructed_sample(py, 8, 8).unwrap(), 99);

    let mut band = CurrentFrameWorkspace::<u8>::new_band(fi, 7, None).unwrap();
    let mut surf = CurrentFrameSurface::Frame(&mut band);
    surf.write_rect_with(be, py, rc(0, 4, 4, 4), &[33; 16], 4)
        .unwrap();
    assert!(matches!(
        surf.write_rect_with(be, py, rc(0, 8, 4, 4), &[1; 16], 4),
        Err(ReconError::WorkspaceRectOutOfBounds { .. })
    ));
    assert_eq!(band.reconstructed_sample(py, 0, 4).unwrap(), 33);

    assert!(
        CurrentFrameWorkspace::<u8>::new_band(fi, 8, None)
            .unwrap()
            .as_frame_ref()
            .is_err()
    );
    let mut ws = CurrentFrameWorkspace::<u8>::new(fi, 42).unwrap();
    let edg = ws.intra_dc_edges_for_rect(py, 4, 4, block(2, 2)).unwrap();
    let crn = ws.intra_dc_edges_for_rect(py, 0, 0, block(2, 2)).unwrap();
    assert_eq!(
        (edg.left_samples(), edg.above_samples()),
        (Some(&[42u8; 4][..]), Some(&[42u8; 4][..]))
    );
    assert_eq!((crn.left_samples(), crn.above_samples()), (None, None));
    let mut rec = ws.freeze_in_place_clamped().unwrap().into_plane_samples();
    let mut w2 = CurrentFrameWorkspace::<u8>::new_recycled_for_frame(fi, &mut rec, true).unwrap();
    w2.fill_rect(py, rc(0, 0, 16, 16), 10).unwrap();
    w2.set_reconstructed_sample(py, 0, 0, 99).unwrap();
    let f2 = w2.freeze_in_place_clamped_with_borders(false).unwrap();
    let pb = crate::PLANE_BORDER as u16;
    assert_eq!(f2.y().as_plane_ref().borders(), (pb, pb, pb));
    assert_eq!(f2.y().samples().as_ptr().addr() % 64, 0);
    assert_eq!(f2.into_plane_samples().take(py)[48], 99);

    let fi288 = info(BitDepth::Ten, PixelFormat::Yuv420, 288, 16);
    for wid in [32, 64, 128, 256, 268] {
        let rect = rc(8, 4, wid, 8);
        let mut ws = CurrentFrameWorkspace::<u16>::new(fi288, 0).unwrap();
        let mut owned = OwnedFrameRect::new(fi288, rect, 9).unwrap();
        let samples: Vec<_> = (0..wid * 8).map(|i| (i % 1023 + 1) as u16).collect();
        let mut surf = CurrentFrameSurface::OwnedRect(&mut owned);
        surf.write_rect_with(be, py, rect, &samples, wid).unwrap();
        let chroma = rc(4, 2, wid / 2, 4);
        for (plane, val) in [(PlaneId::U, 31), (PlaneId::V, 83)] {
            assert!(
                surf.rect_rows(plane, chroma)
                    .unwrap()
                    .flatten()
                    .all(|&x| x == 9)
            );
            surf.write_rect_with(be, plane, chroma, &vec![val; wid * 2], wid / 2)
                .unwrap();
        }
        owned.publish_into(&mut ws).unwrap();
        for (plane, val) in [(PlaneId::U, 31), (PlaneId::V, 83)] {
            let at = |x, r| ws.reconstructed_sample(plane, x, r).unwrap();
            assert_eq!(
                [at(4, 2), at(3 + wid / 2, 5), at(4 + wid / 2, 5)],
                [val, val, 0]
            );
        }
        for (row, exp) in samples.chunks_exact(wid).enumerate() {
            assert!(
                exp.iter()
                    .enumerate()
                    .all(
                        |(col, &val)| ws.reconstructed_sample(py, col + 8, row + 4).unwrap() == val
                    )
            );
            assert_eq!(ws.reconstructed_sample(py, wid + 8, row + 4).unwrap(), 0);
        }
    }
}

#[test]
fn a_frozen_frame_gives_its_storage_to_the_next_workspace_of_its_pool() {
    let fi = info(BitDepth::Eight, PixelFormat::Yuv420, 256, 128);
    let mut spare = crate::FramePlaneSamples::default().with_pool(Some(&std::sync::Arc::default()));
    let ws = CurrentFrameWorkspace::<u8>::new_recycled_for_frame(fi, &mut spare, true).unwrap();
    let freeze = |ws: CurrentFrameWorkspace<u8>| ws.freeze(crate::test_backend()).unwrap();
    let luma = |frame: &crate::DecodedFrame<u8>| frame.y().samples().as_ptr();
    let first = freeze(ws);
    let second = freeze(CurrentFrameWorkspace::new_like(&first).unwrap());
    let (old, live) = (luma(&first), luma(&second));
    drop(first);
    let third = freeze(CurrentFrameWorkspace::new_like(&second).unwrap());
    assert_eq!((luma(&third) == old, old == live), (true, false));
}
