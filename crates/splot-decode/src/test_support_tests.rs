// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex,
    PixelFormat, Plane, PlaneId, PlaneRect, PlaneSize, ReconSample,
};

use crate::PictureFrame;
use crate::pipeline::frame_progress::{FrameProgress, FrontierRows};

#[path = "../tests/common/sha256.rs"]
pub(crate) mod sha256;

pub(crate) fn frame_digest<T: ReconSample>(frame: &DecodedFrame<T>) -> String {
    let mut bytes = Vec::new();
    frame.write_raw(&mut bytes).unwrap();
    sha256::sha256_hex(&bytes)
}

pub(crate) fn test_backend() -> splot_core::simd::SimdBackend {
    splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
        .expect("auto backend")
        .backend()
}

macro_rules! with_auto_backend {
    ($backend:ident => $body:expr) => {{
        let $backend = crate::test_support::test_backend();
        $body
    }};
}

pub(crate) use with_auto_backend;

pub(crate) const MINIMAL_FIXTURE: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");

pub(crate) fn minimal_fixture_with_timebase(numerator: u32, denominator: u32) -> Vec<u8> {
    let mut bytes = MINIMAL_FIXTURE.to_vec();
    bytes[16..20].copy_from_slice(&denominator.to_le_bytes());
    bytes[20..24].copy_from_slice(&numerator.to_le_bytes());
    bytes
}

pub(crate) fn empty_avmenc_ivf() -> Vec<u8> {
    include_bytes!("../../../tests/conformance/vectors/valid/syn-empty-avmenc-64x64.ivf").to_vec()
}

pub(crate) fn yuv420_workspace_with<T: ReconSample>(
    bit_depth: BitDepth,
    width: usize,
    height: usize,
    fill: T,
) -> CurrentFrameWorkspace<T> {
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bit_depth,
        PixelFormat::Yuv420,
        PlaneSize::new(width, height).unwrap(),
        PlaneRect::new(0, 0, width, height).unwrap(),
    )
    .unwrap();
    CurrentFrameWorkspace::<T>::new(info, fill).unwrap()
}

pub(crate) fn yuv420_workspace(width: usize, height: usize, fill: u8) -> CurrentFrameWorkspace<u8> {
    yuv420_workspace_with(BitDepth::Eight, width, height, fill)
}

pub(crate) fn decoded_frame(width: usize, height: usize) -> DecodedFrame<u8> {
    let size = PlaneSize::new(width, height).unwrap();
    let rect = PlaneRect::new(0, 0, width, height).unwrap();
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        size,
        rect,
    )
    .unwrap();
    let y = Plane::from_vec(size, width, rect, vec![0; width * height]).unwrap();
    DecodedFrame::try_new(info, FramePlanes::new(y, None, None)).unwrap()
}

pub(crate) fn packed<T: ReconSample>(plane: &Plane<T>) -> Vec<T> {
    let width = plane.storage_size().width();
    let rows = plane.samples().chunks(plane.stride_samples());
    rows.flat_map(|row| &row[..width]).copied().collect()
}

pub(crate) fn workspace_rows<T: ReconSample>(
    workspace: &CurrentFrameWorkspace<T>,
    plane: PlaneId,
) -> Vec<T> {
    let plane = workspace.plane(plane).unwrap();
    let width = plane.storage_size().width();
    let rows = plane.samples().chunks(plane.stride_samples());
    rows.flat_map(|row| &row[..width]).copied().collect()
}

pub(crate) fn stripe_rows<T: ReconSample>(
    plane: &crate::filters::source::StripePlane<T>,
) -> Vec<T> {
    let rows = plane.origin_y()..plane.end_y().unwrap();
    rows.flat_map(|y| plane.row(y).unwrap()).copied().collect()
}

pub(crate) fn frontier_rows<T: ReconSample>(
    workspace: CurrentFrameWorkspace<T>,
) -> (Arc<FrameProgress<T>>, FrontierRows<T>) {
    let progress = Arc::new(FrameProgress::from_workspace(workspace, None).unwrap());
    let rows = progress.frontier_rows().unwrap();
    (progress, rows)
}

pub(crate) fn frontier_plane<T: ReconSample>(
    rows: &mut FrontierRows<T>,
    plane: PlaneId,
) -> Option<(Vec<T>, usize)> {
    let (width, height) = rows.plane_size(plane)?;
    let mut samples = splot_recon::plane_buf();
    if rows.append_rows(plane, 0, height, &mut samples).is_some() {
        return Some((samples.to_vec(), width));
    }
    let samples = rows.with_plane_rows_mut(plane, 0, height, |rows, stride, width, _, _| {
        let rows = rows.chunks(stride).flat_map(|row| &row[..width]);
        rows.copied().collect()
    })?;
    Some((samples, width))
}

pub(crate) fn copy_rows_to_workspace<T: ReconSample>(
    rows: &mut FrontierRows<T>,
    workspace: &mut CurrentFrameWorkspace<T>,
) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let Some((samples, width)) = frontier_plane(rows, plane) else {
            continue;
        };
        for (y, row) in samples.chunks(width).enumerate() {
            for (x, &sample) in row.iter().enumerate() {
                workspace
                    .set_reconstructed_sample(plane, x, y, sample)
                    .unwrap();
            }
        }
    }
}

pub(crate) fn minimal_intra_sequence_and_core() -> (
    splot_core::headers::sequence::SequenceHeader,
    splot_core::headers::frame::FrameHeaderCore,
) {
    use splot_core::annexb::parse_annex_b_obus;
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{FrameHeaderParseInput, parse_frame_header_core};
    use splot_core::headers::sequence::parse_sequence_header;
    use splot_core::ivf::parse_ivf_partial;
    use splot_core::span::ByteOffset;
    use splot_core::types::ObuType;
    let ivf =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");
    let stream = parse_ivf_partial(ivf);
    assert!(stream.error.is_none());
    let obus = parse_annex_b_obus(stream.frames[0].payload).unwrap();
    let seq_payload = obus
        .iter()
        .find(|obu| obu.header.obu_type == ObuType::SequenceHeader)
        .unwrap()
        .payload;
    let mut seq =
        parse_sequence_header(&mut BitReader::new(seq_payload, ByteOffset::new(0))).unwrap();
    if let Some(p) = seq.partition.as_mut() {
        p.use_128x128_superblock = false;
        p.use_256x256_superblock = false;
    }
    let clk_payload = obus
        .iter()
        .find(|obu| obu.header.obu_type == ObuType::ClosedLoopKey)
        .unwrap()
        .payload;
    let mut reader = BitReader::new(clk_payload, ByteOffset::new(0));
    assert!(reader.read_flag().unwrap());
    let core = parse_frame_header_core(
        &mut reader,
        &FrameHeaderParseInput {
            obu_type: ObuType::ClosedLoopKey,
            obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
            obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: Some(&seq),
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    (seq, core)
}

/// Checks the mutable output of one decoder workload with the method used by its measured call.
pub(crate) fn check_kernel<S: ?Sized, R>(
    label: &str,
    descriptor: &str,
    input_fingerprint: u64,
    (implementation, source, production_dispatch): (
        &str,
        crate::kernel_timing::KernelSource<'_>,
        bool,
    ),
    state: &mut S,
    run: impl FnMut(&mut S) -> R,
    check: impl FnOnce(&S, R),
) {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let fixture = crate::kernel_timing::Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation,
        source,
        production_dispatch,
    };
    crate::kernel_timing::checked_case(label, &fixture, state, run, check);
}

/// Advances the shared test LCG and returns its top 31 bits.
pub(crate) fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}
