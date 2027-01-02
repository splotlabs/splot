// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex,
    PixelFormat, Plane, PlaneId, PlaneRect, PlaneSize, ReconSample,
};

use crate::bitstream::byte_stream::{ReaderUnits, UnitSource, unit_obus};
use crate::bitstream::stream_plan::CandidateScan;
use crate::pipeline::frame_progress::{FrameProgress, FrontierRows};
use crate::{DecodeOptions, DecodePlannedObu, PictureFrame};

#[path = "../tests/common/sha256.rs"]
pub(crate) mod sha256;

pub(crate) fn frame_digest<T: ReconSample>(frame: &DecodedFrame<T>) -> String {
    let mut bytes = Vec::new();
    frame.write_raw(test_backend(), &mut bytes).unwrap();
    sha256::sha256_hex(&bytes)
}
pub(crate) fn test_backend() -> splot_core::simd::SimdBackend {
    splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).expect("auto backend")
}
pub(crate) fn test_backends() -> Vec<splot_core::simd::SimdBackend> {
    let mut out = vec![test_backend()];
    if let Ok(sse2) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Sse2)
        && sse2.kind() != out[0].kind()
    {
        out.push(sse2);
    }
    out
}
macro_rules! with_auto_backend {
    ($backend:ident => $body:expr) => {{
        let $backend = crate::test_support::test_backend();
        $body
    }};
}
pub(crate) use with_auto_backend;

/// The frame candidates that the decode loop finds in `bytes`, in stream order.
pub(crate) fn frame_candidates(
    bytes: &[u8],
    options: &DecodeOptions,
) -> crate::Result<Vec<DecodePlannedObu>> {
    let mut units = ReaderUnits::new(bytes, options.limits());
    let (mut scan, mut buffers) = (CandidateScan::new(options), Vec::new());
    let (mut found, mut eof) = (Vec::new(), 0);
    while let Some(unit) = units.next_unit(&mut buffers)? {
        let view = unit.bytes.view();
        let mut obus = unit_obus(view);
        while let Some(candidate) = scan.next(&mut obus, unit.ivf_frame, options.limits())? {
            found.push(candidate);
        }
        eof = view.end();
    }
    scan.finish_eof(splot_core::span::ByteOffset::new(eof))?;
    Ok(found)
}

pub(crate) const MINIMAL_FIXTURE: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");

pub(crate) fn minimal_fixture_with_timebase(num: u32, den: u32) -> Vec<u8> {
    let mut b = MINIMAL_FIXTURE.to_vec();
    b[16..20].copy_from_slice(&den.to_le_bytes());
    b[20..24].copy_from_slice(&num.to_le_bytes());
    b
}
pub(crate) fn empty_avmenc_ivf() -> Vec<u8> {
    include_bytes!("../../../tests/conformance/vectors/valid/syn-empty-avmenc-64x64.ivf").to_vec()
}
pub(crate) fn yuv420_workspace_with<T: ReconSample>(
    bit_depth: BitDepth,
    w: usize,
    h: usize,
    fill: T,
) -> CurrentFrameWorkspace<T> {
    let (sz, rc) = (
        PlaneSize::new(w, h).unwrap(),
        PlaneRect::new(0, 0, w, h).unwrap(),
    );
    let info =
        DecodedFrameInfo::new(OutputIndex::new(0), bit_depth, PixelFormat::Yuv420, sz, rc).unwrap();
    CurrentFrameWorkspace::<T>::new(info, fill).unwrap()
}
pub(crate) fn yuv420_workspace(w: usize, h: usize, fill: u8) -> CurrentFrameWorkspace<u8> {
    yuv420_workspace_with(BitDepth::Eight, w, h, fill)
}
pub(crate) fn decoded_frame(w: usize, h: usize) -> DecodedFrame<u8> {
    let (sz, rc) = (
        PlaneSize::new(w, h).unwrap(),
        PlaneRect::new(0, 0, w, h).unwrap(),
    );
    let info = DecodedFrameInfo::new(
        OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Monochrome,
        sz,
        rc,
    )
    .unwrap();
    let y = Plane::from_vec(sz, w, rc, vec![0; w * h]).unwrap();
    DecodedFrame::try_new(test_backend(), info, FramePlanes::new(y, None, None)).unwrap()
}
pub(crate) fn packed<T: ReconSample>(plane: &Plane<T>) -> Vec<T> {
    let w = plane.storage_size().width();
    plane
        .samples()
        .chunks(plane.stride_samples())
        .flat_map(|r| &r[..w])
        .copied()
        .collect()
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
    let (w, h) = rows.plane_size(plane)?;
    let pack = |s: &[T], st| s.chunks(st).flat_map(|r| &r[..w]).copied().collect();
    let mut samples = splot_recon::plane_buf();
    let packed = if rows.append_rows(plane, 0, h, &mut samples).is_some() {
        pack(&samples, rows.plane_stride(plane)?)
    } else {
        rows.with_plane_rows_mut(plane, 0, h, |r, st, _, _, _| pack(r, st))?
    };
    Some((packed, w))
}
pub(crate) fn copy_rows_to_workspace<T: ReconSample>(
    rows: &mut FrontierRows<T>,
    ws: &mut CurrentFrameWorkspace<T>,
) {
    for pl in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        let Some((samples, w)) = frontier_plane(rows, pl) else {
            continue;
        };
        for (y, row) in samples.chunks(w).enumerate() {
            for (x, &s) in row.iter().enumerate() {
                ws.set_reconstructed_sample(pl, x, y, s).unwrap();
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
    use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
    let stream = parse_ivf_partial(MINIMAL_FIXTURE);
    assert!(stream.error.is_none());
    let obus = parse_annex_b_obus(stream.frames[0].payload).unwrap();
    let find = |ty| {
        obus.iter()
            .find(|o| o.header.obu_type == ty)
            .unwrap()
            .payload
    };
    let mut seq = parse_sequence_header(&mut BitReader::new(
        find(ObuType::SequenceHeader),
        ByteOffset::new(0),
    ))
    .unwrap();
    let p = &mut seq.partition;
    (p.use_128x128_superblock, p.use_256x256_superblock) = (false, false);
    let mut reader = BitReader::new(find(ObuType::ClosedLoopKey), ByteOffset::new(0));
    assert!(reader.read_flag().unwrap());
    let inp = FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        first_picture_in_tu: true,
        active_sequence: Some(&seq),
        mfh_record: None,
        reference_state: None,
    };
    let core = parse_frame_header_core(&mut reader, &inp).unwrap();
    (seq, core)
}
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
pub(crate) fn lcg_next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

pub(crate) mod symbol_encoder {
    use splot_core::headers::frame::size::floor_log2_u32;
    use splot_core::symbol::{
        CDF_PROB_SCALE, CdfUpdateMode, EC_PROB_SHIFT, SYMBOL_RANGE_INIT, Symbol, update_cdf,
        validate_cdf_shape,
    };
    use splot_core::tables::conversion::PROB_INC;
    use splot_core::write::{WriteError, WriteResult};

    #[derive(Clone, Copy, Debug)]
    pub(crate) struct SymbolEncoderConfig {
        cdf_update: CdfUpdateMode,
    }
    impl SymbolEncoderConfig {
        pub(crate) const fn new() -> Self {
            Self {
                cdf_update: CdfUpdateMode::Enabled,
            }
        }
        pub(crate) const fn with_cdf_update_mode(mut self, mode: CdfUpdateMode) -> Self {
            self.cdf_update = mode;
            self
        }
    }
    pub(crate) struct SymbolEncoderOutput(Vec<u8>);
    impl SymbolEncoderOutput {
        pub(crate) fn into_bytes(self) -> Vec<u8> {
            self.0
        }
    }
    pub(crate) struct SymbolEncoder {
        update: CdfUpdateMode,
        range: u32,
        low: u64,
        low_bits: u32,
        settled: Vec<u8>,
        coded_bits: u64,
    }
    impl SymbolEncoder {
        pub(crate) const fn new() -> Self {
            Self::with_config(SymbolEncoderConfig::new())
        }
        pub(crate) const fn with_config(cfg: SymbolEncoderConfig) -> Self {
            Self {
                update: cfg.cdf_update,
                range: SYMBOL_RANGE_INIT,
                low: 0,
                low_bits: 15,
                settled: Vec::new(),
                coded_bits: 0,
            }
        }
        pub(crate) fn write_bool(&mut self, value: bool) -> WriteResult<()> {
            self.write_literal(u32::from(value), 1)
        }
        #[expect(
            clippy::unnecessary_wraps,
            reason = "matches SymbolEncoder test call sites"
        )]
        pub(crate) fn write_literal(&mut self, value: u32, mut rem: u32) -> WriteResult<()> {
            while rem > 0 {
                let c = rem.min(8);
                rem -= c;
                let mask = (1u32 << c) - 1;
                let zeros = mask - ((value >> rem) & mask);
                self.low = (self.low << c) + u64::from(self.range) * u64::from(zeros);
                self.advance(c);
            }
            Ok(())
        }
        pub(crate) fn write_symbol_u16(&mut self, cdf: &mut [u16], sym: Symbol) -> WriteResult<()> {
            let shape =
                validate_cdf_shape(cdf).map_err(|kind| WriteError::InvalidSymbolCdf { kind })?;
            let tgt = usize::from(sym.get());
            if tgt >= shape.n {
                return Err(WriteError::SymbolOutOfRange {
                    symbol: sym.get(),
                    symbols: shape.n,
                });
            }
            let split = |s: usize| {
                let f = if s == shape.n - 1 {
                    0
                } else {
                    CDF_PROB_SCALE.saturating_sub(u32::from(cdf[s]))
                };
                ((f >> EC_PROB_SHIFT) << 4) + PROB_INC[shape.n - 2][s] as u32
            };
            let r8 = self.range >> 8;
            let prev = if tgt == 0 {
                self.range
            } else {
                ((r8 * split(tgt - 1)) >> 7) << 3
            };
            let cur = if tgt == shape.n - 1 {
                0
            } else {
                ((r8 * split(tgt)) >> 7) << 3
            };
            let width = prev
                .checked_sub(cur)
                .filter(|&w| w != 0)
                .ok_or(WriteError::SymbolArithmeticRange)?;
            let bits = 15 - floor_log2_u32(width);
            self.low = (self.low + u64::from(cur)) << bits;
            self.range = width << bits;
            self.advance(bits);
            if self.update == CdfUpdateMode::Enabled {
                update_cdf(cdf, shape, tgt);
            }
            Ok(())
        }
        #[expect(
            clippy::unnecessary_wraps,
            reason = "matches SymbolEncoder test call sites"
        )]
        pub(crate) fn finish(mut self) -> WriteResult<SymbolEncoderOutput> {
            let len = (self.coded_bits + 8) as usize / 8;
            self.low += ((1u64 << 14) - 1).wrapping_sub(self.low) & ((1 << 15) - 1);
            let pad = (8 - self.low_bits % 8) % 8;
            self.low = (self.low << pad) | ((1 << pad) - 1);
            self.low_bits += pad;
            self.drain_bytes(8);
            self.settled.truncate(len);
            self.settled.iter_mut().for_each(|b| *b = !*b);
            Ok(SymbolEncoderOutput(self.settled))
        }
        pub(crate) fn write_unary(&mut self, value: u32, max_ones: u32) -> WriteResult<()> {
            if value > max_ones {
                return Err(WriteError::SymbolArithmeticRange);
            }
            for _ in 0..value {
                self.write_bool(false)?;
            }
            if value < max_ones {
                self.write_bool(true)?;
            }
            Ok(())
        }
        fn advance(&mut self, bits: u32) {
            self.low_bits += bits;
            self.coded_bits += u64::from(bits);
            self.drain_bytes(32);
        }
        fn drain_bytes(&mut self, min_bits: u32) {
            while self.low_bits >= min_bits {
                self.low_bits -= 8;
                let byte = self.low >> self.low_bits;
                self.low &= (1 << self.low_bits) - 1;
                if byte > 0xff {
                    for s in self.settled.iter_mut().rev() {
                        *s = s.wrapping_add(1);
                        if *s != 0 {
                            break;
                        }
                    }
                }
                self.settled.push(byte as u8);
            }
        }
    }
}
