// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::io;

use splot_core::symbol::CDF_COUNT_SHIFT;

pub struct FuzzInput<'a> {
    bytes: std::slice::Iter<'a, u8>,
}

impl<'a> FuzzInput<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes: bytes.iter(),
        }
    }
    pub fn byte(&mut self) -> u8 {
        self.bytes.next().copied().unwrap_or(0)
    }
    pub fn word(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }
    pub fn u32_le(&mut self) -> u32 {
        u32::from_le_bytes([self.byte(), self.byte(), self.byte(), self.byte()])
    }
    pub fn bounded(&mut self, max: usize) -> usize {
        usize::from(self.byte()) % (max + 1)
    }
    pub fn range1(&mut self, max: usize) -> usize {
        1 + usize::from(self.byte()) % max
    }
    pub fn rest(&self) -> &'a [u8] {
        self.bytes.as_slice()
    }
}

pub fn malformed_cdf_row(input: &mut FuzzInput<'_>, rate_rows: u8) -> Vec<i32> {
    match input.byte() % 6 {
        0 => vec![1, 0],
        1 => vec![0, 0, 0],
        2 => vec![100, 99, 0, 0],
        3 => vec![
            16_384,
            i32::from(rate_rows) + i32::from(input.byte() % 3),
            0,
        ],
        4 => vec![16_384, (33 + i32::from(input.byte())) << CDF_COUNT_SHIFT, 0],
        _ => vec![-(1 + i32::from(input.byte())), 0, 0],
    }
}

#[derive(Debug)]
pub struct BoundedCaptureWriter {
    bytes: Vec<u8>,
    max_bytes: usize,
}
impl BoundedCaptureWriter {
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Vec::new(),
            max_bytes,
        }
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
impl io::Write for BoundedCaptureWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self
            .bytes
            .len()
            .checked_add(buf.len())
            .is_none_or(|n| n > self.max_bytes)
        {
            return Err(io::Error::other("byte budget"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct FailAfterBytes {
    pub bytes_written: usize,
    max_bytes: usize,
}
impl FailAfterBytes {
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            bytes_written: 0,
            max_bytes,
        }
    }
}
impl io::Write for FailAfterBytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes_written >= self.max_bytes {
            return Err(io::Error::other("byte budget"));
        }
        let n = (self.max_bytes - self.bytes_written).min(buf.len());
        self.bytes_written += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(feature = "recon")]
pub mod recon {
    use splot_core::simd::{SimdBackend, SimdPolicy, resolve_backend};
    use splot_recon::{
        BitDepth, DecodedFrame, DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, Plane,
        PlaneRect, PlaneSize, ReconSample,
    };

    use crate::FuzzInput;

    pub fn backend() -> SimdBackend {
        resolve_backend(SimdPolicy::Auto).expect("auto backend")
    }
    pub fn bit_depth(s: u8) -> BitDepth {
        [BitDepth::Eight, BitDepth::Ten][usize::from(s & 1)]
    }
    pub fn pixel_format(s: u8) -> PixelFormat {
        use PixelFormat as P;
        [P::Monochrome, P::Yuv420, P::Yuv422, P::Yuv444][usize::from(s & 3)]
    }
    pub fn sample_u16(input: &mut FuzzInput<'_>, bd: BitDepth) -> u16 {
        let b = u16::from(input.byte());
        if bd == BitDepth::Eight {
            b
        } else {
            ((b << 2) | u16::from(input.byte() & 3)) & 1023
        }
    }
    pub fn sample<T: ReconSample>(input: &mut FuzzInput<'_>, bd: BitDepth) -> Option<T> {
        T::try_from_u16(sample_u16(input, bd)).ok()
    }
    fn try_collect<T>(n: usize, mut f: impl FnMut(usize) -> Option<T>) -> Option<Vec<T>> {
        let mut out = Vec::new();
        out.try_reserve_exact(n).ok()?;
        for k in 0..n {
            out.push(f(k)?);
        }
        Some(out)
    }
    pub fn samples<T: ReconSample>(
        i: &mut FuzzInput<'_>,
        n: usize,
        bd: BitDepth,
    ) -> Option<Vec<T>> {
        try_collect(n, |_| sample(i, bd))
    }
    pub fn samples_from_u16<T: ReconSample>(src: &[u16]) -> Option<Vec<T>> {
        try_collect(src.len(), |k| T::try_from_u16(src[k]).ok())
    }

    pub struct PlaneModel {
        pub storage: PlaneSize,
        pub visible: PlaneRect,
        pub stride: usize,
        pub visible_samples: Vec<u16>,
        pub seed: u8,
    }
    pub struct FrameModel {
        pub bd: BitDepth,
        pub pf: PixelFormat,
        pub info: DecodedFrameInfo,
        pub y: PlaneModel,
        pub u: Option<PlaneModel>,
        pub v: Option<PlaneModel>,
    }

    impl PlaneModel {
        pub fn new(
            i: &mut FuzzInput<'_>,
            bd: BitDepth,
            storage: PlaneSize,
            visible: PlaneRect,
            sp: usize,
        ) -> Option<Self> {
            let n = visible.width().checked_mul(visible.height())?;
            Some(Self {
                storage,
                visible,
                stride: storage.width() + sp,
                visible_samples: (0..n).map(|_| sample_u16(i, bd)).collect(),
                seed: i.byte(),
            })
        }
        pub fn full_samples(&self, bd: BitDepth, pad_var: u8) -> Option<Vec<u16>> {
            let mut out = Vec::new();
            out.try_reserve_exact(self.stride.checked_mul(self.storage.height())?)
                .ok()?;
            let (mut vi, xr, yr) = (
                0,
                self.visible.x()..self.visible.x() + self.visible.width(),
                self.visible.y()..self.visible.y() + self.visible.height(),
            );
            let base = usize::from(self.seed).wrapping_add(usize::from(pad_var) * 37);
            for y in 0..self.storage.height() {
                for x in 0..self.stride {
                    let v = if xr.contains(&x) && yr.contains(&y) {
                        vi += 1;
                        self.visible_samples[vi - 1]
                    } else {
                        (base.wrapping_add(x * 13 + y * 17) as u16) & bd.max_sample()
                    };
                    out.push(v);
                }
            }
            Some(out)
        }
        pub fn build<T: ReconSample>(&self, bd: BitDepth, pad_var: u8) -> Option<Plane<T>> {
            Plane::from_vec(
                self.storage,
                self.stride,
                self.visible,
                samples_from_u16(&self.full_samples(bd, pad_var)?)?,
            )
            .ok()
        }
    }

    impl FrameModel {
        pub fn new(
            i: &mut FuzzInput<'_>,
            bd: BitDepth,
            pf: PixelFormat,
            out_idx: u64,
            crop_on: bool,
        ) -> Option<Self> {
            let (vw, vh) = (i.range1(16), i.range1(16));
            let align = |s: u8, sub: u8| match (crop_on, sub) {
                (false, _) => 0,
                (true, 0) => usize::from(s) % 3,
                (true, _) => (usize::from(s) % 2) << usize::from(sub),
            };
            let (cx, cy, sp) = (
                align(i.byte(), pf.subsampling_x()),
                align(i.byte(), pf.subsampling_y()),
                i.bounded(2),
            );
            let sto = PlaneSize::new(cx + vw + i.bounded(2), cy + vh + i.bounded(2)).ok()?;
            let vis = PlaneRect::new(cx, cy, vw, vh).ok()?;
            let info = DecodedFrameInfo::new(OutputIndex::new(out_idx), bd, pf, sto, vis).ok()?;
            let y = PlaneModel::new(i, bd, sto, vis, sp)?;
            let (u, v) = match pf.chroma_size(vis.size()).ok()? {
                None => (None, None),
                Some(cs) => {
                    let (ccx, ccy) = (cx >> pf.subsampling_x(), cy >> pf.subsampling_y());
                    let csto = PlaneSize::new(
                        ccx + cs.width() + i.bounded(2),
                        ccy + cs.height() + i.bounded(2),
                    )
                    .ok()?;
                    let cvis = PlaneRect::new(ccx, ccy, cs.width(), cs.height()).ok()?;
                    (
                        Some(PlaneModel::new(i, bd, csto, cvis, sp)?),
                        Some(PlaneModel::new(i, bd, csto, cvis, sp)?),
                    )
                }
            };
            Some(Self {
                bd,
                pf,
                info,
                y,
                u,
                v,
            })
        }
        pub fn build<T: ReconSample>(&self, pad_var: u8) -> Option<DecodedFrame<T>> {
            let idx = self
                .info
                .output_index()
                .get()
                .wrapping_add(u64::from(pad_var));
            let info = DecodedFrameInfo::new(
                OutputIndex::new(idx),
                self.bd,
                self.pf,
                self.y.storage,
                self.y.visible,
            )
            .ok()?;
            let build_opt = |p: &Option<PlaneModel>| {
                p.as_ref()
                    .map_or(Some(None), |m| m.build::<T>(self.bd, pad_var).map(Some))
            };
            DecodedFrame::try_new(
                backend(),
                info,
                FramePlanes::new(
                    self.y.build::<T>(self.bd, pad_var)?,
                    build_opt(&self.u)?,
                    build_opt(&self.v)?,
                ),
            )
            .ok()
        }
    }
}

#[cfg(feature = "decode")]
pub mod decode_runtime {
    use std::sync::OnceLock;

    use splot_decode::{
        DecodeContext, DecodeLimitThreshold, DecodeLimits, DecodeOptions, DecodeRuntimeConfig,
    };
    use splot_parallel::ThreadCount;

    pub const FIXTURE_MODE_FLAG: u8 = 0b1000_0000;
    pub const FAILING_WRITER_FLAG: u8 = 0b0100_0000;
    /// Selects the frame pipeline, which needs more than one thread.
    pub const PIPELINED_FLAG: u8 = 0b0010_0000;
    pub const MAX_RAW_INPUT_BYTES: usize = 4096;
    /// Frames of one execution. A motion field from an earlier inter frame needs three.
    pub const MAX_FRAMES: u64 = 4;
    const MAX_FRAME_BYTES: u64 = 256 * 256 * 3;
    pub const MAX_OUTPUT_BYTES: usize = (MAX_FRAMES * MAX_FRAME_BYTES) as usize;
    pub const MINIMAL_LUMA_BYTES: usize = 64 * 64;
    pub const MINIMAL_PAYLOAD_BYTES: usize = MINIMAL_LUMA_BYTES + 32 * 32 * 2;
    pub const MINIMAL_LUMA_SAMPLE: u8 = 128;
    pub const MINIMAL_FIXTURE: &[u8] =
        include_bytes!("../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.ivf");
    pub const MINIMAL_EXPECTED_RAW: &[u8] =
        include_bytes!("../../tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal.raw");

    static CONTEXTS: [OnceLock<Option<DecodeContext>>; 2] = [const { OnceLock::new() }; 2];

    pub fn context(flags: u8) -> Option<&'static DecodeContext> {
        let pipelined = usize::from(flags & PIPELINED_FLAG != 0);
        CONTEXTS[pipelined]
            .get_or_init(|| {
                let threads = ThreadCount::from([1usize, 3][pipelined]);
                DecodeContext::new(DecodeRuntimeConfig::new(threads)).ok()
            })
            .as_ref()
    }
    pub fn mutated_minimal_fixture(mutations: &[u8]) -> Vec<u8> {
        let mut bytes = MINIMAL_FIXTURE.to_vec();
        let (count, rest) = mutations
            .split_first()
            .map_or((0, &[][..]), |(c, r)| (usize::from(*c), r));
        for c in rest.chunks_exact(3).take(count.min(8)) {
            let off = usize::from(u16::from_le_bytes([c[0], c[1]])) % bytes.len();
            bytes[off] = c[2];
        }
        bytes
    }
    pub fn limits(flags: u8, input_len: usize) -> DecodeLimits {
        let (s, m) = (1 + u64::from(flags & 0x0f), DecodeLimitThreshold::Max);
        DecodeLimits::DEFAULT
            .with_max_input_bytes(m(input_len.max(MINIMAL_FIXTURE.len()).max(1) as u64))
            .with_max_obus(m(4 + s * 4))
            .with_max_ivf_frame_records(m(1 + s))
            .with_max_frames_to_decode(m(s.min(MAX_FRAMES)))
            .with_max_output_frames(m(s.min(MAX_FRAMES)))
            .with_max_frame_width(m(256))
            .with_max_frame_height(m(256))
            .with_max_luma_samples_per_frame(m(256 * 256))
            .with_max_decoded_frame_bytes(m(MAX_FRAME_BYTES))
            .with_max_reference_slots(m(8))
            .with_max_reference_store_bytes(m(MAX_FRAME_BYTES * 8))
            .with_max_tile_count(m(1 + s))
            .with_max_tile_partition_steps(m(64 + s * 32))
            .with_max_tile_payload_bytes(m(s * 256))
            .with_max_loop_restoration_source_reads(m((64 + s * 32) * 16))
    }
    pub fn prepare<'a>(
        data: &'a [u8],
        owned: &'a mut Vec<u8>,
    ) -> Option<(
        &'static DecodeContext,
        u8,
        &'a [u8],
        &'a [u8],
        DecodeOptions,
    )> {
        let (flags, payload) = data.split_first().map_or((0, &[][..]), |(f, p)| (*f, p));
        let ctx = context(flags)?;
        let bitstream = if flags & FIXTURE_MODE_FLAG == 0 {
            &payload[..payload.len().min(MAX_RAW_INPUT_BYTES)]
        } else {
            *owned = mutated_minimal_fixture(payload);
            owned.as_slice()
        };
        Some((
            ctx,
            flags,
            payload,
            bitstream,
            DecodeOptions::new(limits(flags, bitstream.len())),
        ))
    }
}
