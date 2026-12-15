// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use core::mem;
use libfuzzer_sys::fuzz_target;
use splot_fuzz::FuzzInput;
use splot_fuzz::recon::{FrameModel, PlaneModel, bit_depth, pixel_format, samples_from_u16};
use splot_recon::*;

macro_rules! expect_err {
    ($e:expr, $p:pat) => {
        assert!(matches!($e, Err($p)));
    };
}

fuzz_target!(|data: &[u8]| {
    let mut input = FuzzInput::new(data);
    let (b, c) = (input.byte() % 4, input.byte() % 6);
    assert!(
        matches!(
            (b, BitDepth::from_av2_bit_depth_idc(b)),
            (0, Ok(BitDepth::Ten)) | (1, Ok(BitDepth::Eight))
        ) || matches!(
            BitDepth::from_av2_bit_depth_idc(b),
            Err(ReconError::UnsupportedBitDepthIdc { idc }) if idc == b
        )
    );
    assert!(
        matches!(PixelFormat::from_av2_chroma_format_idc(c), Ok(pf) if pf.chroma_format_idc() == c && c <= 3)
            || matches!(PixelFormat::from_av2_chroma_format_idc(c), Err(ReconError::UnsupportedChromaFormatIdc { idc }) if idc == c && c > 3)
    );
    exercise_fixed_invalid();
    let sel = input.byte();
    let (bd, pf) = (bit_depth(sel), pixel_format(sel >> 1));
    if bd == BitDepth::Eight && sel & 8 == 0 {
        run_case::<u8>(&mut input, bd, pf);
    } else {
        run_case::<u16>(&mut input, bd, pf);
    }
});

fn run_case<T: ReconSample>(input: &mut FuzzInput<'_>, bd: BitDepth, pf: PixelFormat) {
    let Some(m) = FrameModel::new(input, bd, pf, 0, true) else {
        return;
    };
    let Some(frame) = m.build::<T>(0) else { return };
    assert!(
        frame.info() == m.info
            && frame.output_index() == m.info.output_index()
            && frame.bit_depth() == m.bd
            && frame.pixel_format() == m.pf
    );
    assert!(
        frame.coded_luma_size() == m.info.coded_luma_size()
            && frame.visible_luma_rect() == m.info.visible_luma_rect()
    );
    assert!(
        frame.plane(PlaneId::Y).map(Plane::visible_size) == Some(m.y.visible.size())
            && frame.u().is_some() == m.u.is_some()
            && frame.v().is_some() == m.v.is_some()
    );
    assert_plane(frame.y(), &m.y, m.bd);
    if let (Some(p), Some(pm)) = (frame.u(), m.u.as_ref()) {
        assert_plane(p, pm, m.bd);
    }
    if let (Some(p), Some(pm)) = (frame.v(), m.v.as_ref()) {
        assert_plane(p, pm, m.bd);
    }
    assert_frame_ref(frame.as_frame_ref(), &m);
    assert!(
        FrameRef::new(
            m.info,
            frame.y().as_plane_ref(),
            frame.u().map(Plane::as_plane_ref),
            frame.v().map(Plane::as_plane_ref)
        )
        .is_ok()
    );
    exercise_mut::<T>();
    let (sto, vis, st) = (m.y.storage, m.y.visible, m.y.stride);
    let bad_s = sto.width().saturating_sub(1);
    if let Some(s) = samples_from_u16::<T>(&vec![0; bad_s * sto.height()]) {
        expect_err!(
            Plane::from_vec(sto, bad_s, vis, s),
            ReconError::StrideTooSmall { .. }
        );
    }
    if let Some(s) = samples_from_u16::<T>(&vec![0; (st * sto.height()).saturating_sub(1)]) {
        expect_err!(
            Plane::from_vec(sto, st, vis, s),
            ReconError::BufferLengthMismatch { .. }
        );
    }
    let shared = SharedFrame::new(frame);
    let s2 = shared.share();
    assert!(shared.handle_count() == 2 && s2.handle_count() == 2 && s2.get().info() == m.info);
    assert_frame_ref(shared.as_frame_ref(), &m);
    drop(s2);
    assert_eq!(shared.handle_count(), 1);
}

fn exercise_fixed_invalid() {
    let (s4, r4) = (
        PlaneSize::new(4, 4).unwrap(),
        PlaneRect::new(0, 0, 4, 4).unwrap(),
    );
    let info = |bd, pf, r| DecodedFrameInfo::new(OutputIndex::new(0), bd, pf, s4, r);
    let p8 = |w, h| {
        Plane::from_vec(
            PlaneSize::new(w, h).unwrap(),
            w,
            PlaneRect::new(0, 0, w, h).unwrap(),
            vec![0_u8; w * h],
        )
        .unwrap()
    };
    expect_err!(
        Plane::from_vec(s4, 3, r4, vec![0_u8; 12]),
        ReconError::StrideTooSmall { .. }
    );
    expect_err!(
        Plane::from_vec(s4, 4, r4, vec![0_u8; 15]),
        ReconError::BufferLengthMismatch { .. }
    );
    expect_err!(
        info(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            PlaneRect::new(1, 0, 2, 2).unwrap()
        ),
        ReconError::CropOriginNotAligned { .. }
    );
    let (mono, yuv, ten) = (
        info(BitDepth::Eight, PixelFormat::Monochrome, r4).unwrap(),
        info(BitDepth::Eight, PixelFormat::Yuv420, r4).unwrap(),
        info(BitDepth::Ten, PixelFormat::Monochrome, r4).unwrap(),
    );
    let fp = |u, v| FramePlanes::new(p8(4, 4), u, v);
    expect_err!(
        DecodedFrame::try_new(mono, fp(Some(p8(2, 2)), None)),
        ReconError::UnexpectedChromaPlane { plane: PlaneId::U }
    );
    expect_err!(
        DecodedFrame::try_new(yuv, fp(None, None)),
        ReconError::MissingChromaPlane { plane: PlaneId::U }
    );
    expect_err!(
        DecodedFrame::try_new(yuv, fp(Some(p8(1, 2)), Some(p8(2, 2)))),
        ReconError::PlaneSizeMismatch {
            plane: PlaneId::U,
            ..
        }
    );
    expect_err!(
        DecodedFrame::try_new(ten, fp(None, None)),
        ReconError::SampleTypeUnsupportedBitDepth { .. }
    );
    let oob = Plane::from_vec(s4, 4, r4, vec![256_u16; 16]).unwrap();
    expect_err!(
        DecodedFrame::try_new(mono, FramePlanes::new(oob, None, None)),
        ReconError::SampleOutOfRange {
            plane: PlaneId::Y,
            ..
        }
    );
    let mut s = [0_u8; 4];
    expect_err!(
        PlaneRef::new(&s, 1, PlaneRect::new(0, 0, 2, 2).unwrap()),
        ReconError::StrideTooSmall { .. }
    );
    expect_err!(
        PlaneMut::new(&mut s, 2, PlaneRect::new(0, 0, 2, 3).unwrap()),
        ReconError::BufferLengthMismatch { .. }
    );
}

fn exercise_mut<T: ReconSample>() {
    let (s4, r4) = (
        PlaneSize::new(4, 4).unwrap(),
        PlaneRect::new(0, 0, 4, 4).unwrap(),
    );
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        s4,
        r4,
    )
    .unwrap();
    let Some(mut samples) = samples_from_u16::<T>(&[0; 16]) else {
        return;
    };
    let mut y = PlaneMut::new(&mut samples, 4, r4).unwrap();
    let st = y.stride_samples();
    assert_eq!(y.samples_mut().chunks_exact_mut(st).count(), 4);
    let fr = FrameRef::new(info, y.as_plane_ref(), None, None).unwrap();
    assert!(
        fr.info() == info && fr.y().visible_size() == s4 && fr.u().is_none() && fr.v().is_none()
    );
}

fn assert_frame_ref<T: ReconSample>(fr: FrameRef<'_, T>, m: &FrameModel) {
    assert!(
        fr.info() == m.info
            && fr.plane(PlaneId::Y).map(|p| p.visible_size()) == Some(m.y.visible.size())
    );
    assert_plane_ref(fr.y(), &m.y, m.bd);
    if let (Some(p), Some(pm)) = (fr.u(), m.u.as_ref()) {
        assert_plane_ref(p, pm, m.bd);
    }
    if let (Some(p), Some(pm)) = (fr.v(), m.v.as_ref()) {
        assert_plane_ref(p, pm, m.bd);
    }
}

fn assert_plane<T: ReconSample>(p: &Plane<T>, m: &PlaneModel, bd: BitDepth) {
    let exp = m.full_samples(bd, 0).unwrap();
    assert!(
        p.storage_size() == m.storage
            && p.stride_samples() == m.stride
            && p.visible_rect() == m.visible
    );
    assert!(
        p.required_samples() == exp.len()
            && p.allocation_bytes() == exp.len() * mem::size_of::<T>()
    );
    assert_plane_ref(p.as_plane_ref(), m, bd);
}

fn assert_plane_ref<T: ReconSample>(v: PlaneRef<'_, T>, m: &PlaneModel, bd: BitDepth) {
    let exp = m.full_samples(bd, 0).unwrap();
    assert!(
        v.stride_samples() == m.stride
            && v.visible_rect() == m.visible
            && v.samples().len() == exp.len()
    );
    assert!(v.samples().iter().zip(&exp).all(|(a, &e)| a.to_u16() == e));
    let rows: Vec<_> = v.visible_rows().collect();
    assert_eq!(rows.len(), m.visible.height());
    for (r, row) in rows.into_iter().enumerate() {
        assert!(
            row.len() == m.visible.width()
                && row
                    .iter()
                    .enumerate()
                    .all(|(c, s)| s.to_u16() == m.visible_samples[r * m.visible.width() + c])
        );
    }
}
