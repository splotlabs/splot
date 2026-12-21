// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical byte order for visible frame samples.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use std::io::{self, Write};

use crate::error::ovf;
use crate::wide_kernels::KernelSelection;
use crate::{BitDepth, DecodedFrame, DecodedFrameInfo, Plane, ReconSample, Result};

macro_rules! with_sample_simd {
    ($simd:ident => $body:expr) => {
        if let Some(backend) = crate::auto_backend() {
            splot_core::with_simd!(backend, $simd => $body)
        } else {
            fearless_simd::dispatch!(fearless_simd::Level::baseline(), $simd => $body)
        }
    };
}

const fn bytes_per_sample(bd: BitDepth) -> usize {
    match bd {
        BitDepth::Eight => 1,
        BitDepth::Ten => 2,
    }
}

#[inline]
fn visit_converted<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    bd: BitDepth,
    samples: &[T],
    chunk: &mut [u8],
    visit: &mut impl FnMut(&[u8]),
) {
    let bps = bytes_per_sample(bd);
    for slice in samples.chunks(chunk.len() / bps) {
        let filled = &mut chunk[..slice.len() * bps];
        fill_sample_bytes_simd(simd, bd, slice, filled);
        visit(filled);
    }
}

impl<T: ReconSample> DecodedFrame<T> {
    /// Writes canonical decoded output sample bytes to `writer`.
    pub fn write_raw<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        for plane in self.planes() {
            write_visible_plane(self.bit_depth(), plane.as_plane_ref(), writer)?;
        }
        Ok(())
    }
    crate::pub_getters! {
        "Visits visible Y, U and V samples in raw output order (1 byte/sample for 8-bit, 2 LE bytes for 10-bit)."
        fn for_each_visible_byte_chunk(&self, mut visit: impl FnMut(&[u8])) => {
            let (bd, mut chunk) = (self.bit_depth(), [0u8; 4096]);
            with_sample_simd!(simd => for plane in self.planes() { for row in plane.visible_rows() { if bd == BitDepth::Eight && let Some(bytes) = T::u8_slice(row) { visit(bytes); } else { visit_converted(simd, bd, row, &mut chunk, &mut visit); } } });
        };
    }
    fn planes(&self) -> impl Iterator<Item = &Plane<T>> {
        [Some(self.y()), self.u(), self.v()].into_iter().flatten()
    }
}

crate::pub_getters! {
    "Returns the exact number of canonical decoded-output sample bytes for `info`."
    fn visible_byte_len(info: DecodedFrameInfo) -> Result<usize> => {
        let (bps, luma, err) = (bytes_per_sample(info.bit_depth()), info.visible_luma_rect().size(), ovf("decoded frame byte length"));
        let chroma = info.pixel_format().chroma_size(luma)?;
        [Some(luma), chroma, chroma].into_iter().flatten().try_fold(0usize, |tot, sz| sz.width().checked_mul(sz.height()).and_then(|n| n.checked_mul(bps)).and_then(|len| tot.checked_add(len)).ok_or(err))
    };
}

/// Writes the visible plane in raw output order.
pub fn write_visible_plane<T: ReconSample, W: Write + ?Sized>(
    bd: BitDepth,
    plane: crate::PlaneRef<'_, T>,
    writer: &mut W,
) -> io::Result<()> {
    write_visible_plane_with_kernels(KernelSelection::default(), bd, plane, writer)
}

/// Writes the visible plane in raw output order using `kernels`.
pub fn write_visible_plane_with_kernels<T: ReconSample, W: Write + ?Sized>(
    kernels: KernelSelection,
    bd: BitDepth,
    plane: crate::PlaneRef<'_, T>,
    writer: &mut W,
) -> io::Result<()> {
    let (bps, mut batch, mut filled) = (bytes_per_sample(bd), [0u8; 16 * 1024], 0);
    with_sample_simd!(simd => {
        for row in plane.visible_rows() {
            for samples in row.chunks(batch.len() / bps) {
                let len = samples.len() * bps;
                if filled + len > batch.len() {
                    writer.write_all(&batch[..filled])?;
                    filled = 0;
                }
                let dst = &mut batch[filled..filled + len];
                if bd == BitDepth::Eight && let Some(bytes) = T::u8_slice(samples) {
                    dst.copy_from_slice(bytes); // splot-copy-ok: batch 8-bit plane rows for output writer
                } else {
                    fill_sample_bytes_with_kernels(simd, kernels, bd, samples, dst);
                }
                filled += len;
            }
        }
        writer.write_all(&batch[..filled])
    })
}

#[inline]
fn fill_sample_bytes_with_kernels<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    kernels: KernelSelection,
    bd: BitDepth,
    row: &[T],
    out: &mut [u8],
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = kernels.avx512_v4()
        && let Some(words) = T::u16_slice(row)
        && words.len() >= 32
        && out.len() >= words.len() * bytes_per_sample(bd)
    {
        match bd {
            BitDepth::Eight => crate::avx512_v4::sample_bytes_narrow(v4, words, out),
            BitDepth::Ten => crate::avx512_v4::sample_bytes_le16(v4, words, out),
        }
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = kernels;
    fill_sample_bytes_simd(simd, bd, row, out);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn narrow_u16_to_u8_v4(words: &[u16], out: &mut [u8]) {
    use core::arch::x86_64::_mm512_cvtepi16_epi8;
    let len = words.len().min(out.len());
    let (wchunks, wrest) = words[..len].as_chunks::<32>();
    let (ochunks, _) = out[..len].as_chunks_mut::<32>();
    let n = wchunks.len().min(ochunks.len());
    for i in 0..n {
        let v = crate::avx512_v4::load_u16x32(&wchunks[i]);
        crate::avx512_v4::store_u8x32(&mut ochunks[i], _mm512_cvtepi16_epi8(v));
    }
    if !wrest.is_empty()
        && let (Some(src), Some(dst)) = (
            words[..len].last_chunk::<32>(),
            out[..len].last_chunk_mut::<32>(),
        )
    {
        crate::avx512_v4::store_u8x32(
            dst,
            _mm512_cvtepi16_epi8(crate::avx512_v4::load_u16x32(src)),
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512dq,avx512vl")]
pub(crate) fn le16_u16_to_bytes_v4(words: &[u16], out: &mut [u8]) {
    let count = words.len().min(out.len() / 2);
    let (Some(words), Some(out)) = (words.get(..count), out.get_mut(..count * 2)) else {
        return;
    };
    let (wchunks, wrest) = words.as_chunks::<32>();
    let (ochunks, _) = out.as_chunks_mut::<64>();
    let (wpairs, wsingle) = wchunks.as_chunks::<2>();
    let (opairs, osingle) = ochunks.as_chunks_mut::<2>();
    let n = wpairs.len().min(opairs.len());
    for i in 0..n {
        let v0 = crate::avx512_v4::load_u16x32(&wpairs[i][0]);
        let v1 = crate::avx512_v4::load_u16x32(&wpairs[i][1]);
        crate::avx512_v4::store_u8x64(&mut opairs[i][0], v0);
        crate::avx512_v4::store_u8x64(&mut opairs[i][1], v1);
    }
    if let (Some(src), Some(dst)) = (wsingle.first(), osingle.first_mut()) {
        crate::avx512_v4::store_u8x64(dst, crate::avx512_v4::load_u16x32(src));
    }
    if !wrest.is_empty()
        && let (Some(src), Some(dst)) = (words.last_chunk::<32>(), out.last_chunk_mut::<64>())
    {
        crate::avx512_v4::store_u8x64(dst, crate::avx512_v4::load_u16x32(src));
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Narrows 32 words per iteration to 32 bytes via AVX2 `vpackuswb` + `vpermq`.
    #[inline]
    fn narrow_u16_to_u8_avx2(t: Avx2, words: &[u16], out: &mut [u8]) {
        use core::arch::x86_64::{
            __m256i, _mm256_and_si256, _mm256_packus_epi16, _mm256_permute4x64_epi64,
            _mm256_set1_epi16,
        };
        use fearless_simd::{SimdBase, SimdInto, u8x32, u16x16};
        let mask = _mm256_set1_epi16(0x00FF);
        let (wchunks, wrest) = words.as_chunks::<32>();
        let (ochunks, orest) = out.as_chunks_mut::<32>();
        for i in 0..wchunks.len().min(ochunks.len()) {
            let lo: __m256i = u16x16::from_slice(t, &wchunks[i][..16]).into();
            let hi: __m256i = u16x16::from_slice(t, &wchunks[i][16..]).into();
            let packed =
                _mm256_packus_epi16(_mm256_and_si256(lo, mask), _mm256_and_si256(hi, mask));
            let ordered: u8x32<_> = _mm256_permute4x64_epi64::<0xD8>(packed).simd_into(t);
            ordered.store_array(&mut ochunks[i]);
        }
        if !wrest.is_empty() {
            let p = crate::sample_range::zero_padded_group::<u16, 32>(wrest);
            let lo: __m256i = u16x16::from_slice(t, &p[..16]).into();
            let hi: __m256i = u16x16::from_slice(t, &p[16..]).into();
            let packed =
                _mm256_packus_epi16(_mm256_and_si256(lo, mask), _mm256_and_si256(hi, mask));
            let ordered: u8x32<_> = _mm256_permute4x64_epi64::<0xD8>(packed).simd_into(t);
            let bytes: [u8; 32] = ordered.into();
            orest.copy_from_slice(&bytes[..wrest.len()]); // splot-copy-ok: serialize 8-bit tail into output byte stream
        }
    }
);

#[inline]
fn fill_sample_bytes_simd<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    bd: BitDepth,
    row: &[T],
    out: &mut [u8],
) {
    use fearless_simd::{Bytes as _, SimdBase, u8x16, u8x32, u16x8, u16x16};
    let Some(words) = T::u16_slice(row) else {
        return;
    };
    match bd {
        BitDepth::Eight => {
            let len = words.len().min(out.len());
            #[cfg(target_arch = "x86_64")]
            if let Some(t) = simd.level().as_avx2() {
                narrow_u16_to_u8_avx2(t, &words[..len], &mut out[..len]);
                return;
            }
            let (chunks, rest) = words[..len].as_chunks::<16>();
            for (dst, src) in out[..len].as_chunks_mut::<16>().0.iter_mut().zip(chunks) {
                simd.relaxed_narrow_u16x8(
                    u16x8::from_slice(simd, &src[..8]),
                    u16x8::from_slice(simd, &src[8..]),
                )
                .store_array(dst);
            }
            if !rest.is_empty() {
                let p = crate::sample_range::zero_padded_group::<u16, 16>(rest);
                let bytes: [u8; 16] = simd
                    .relaxed_narrow_u16x8(
                        u16x8::from_slice(simd, &p[..8]),
                        u16x8::from_slice(simd, &p[8..]),
                    )
                    .into();
                out[chunks.len() * 16..len].copy_from_slice(&bytes[..rest.len()]); // splot-copy-ok: serialize 8-bit tail into output byte stream
            }
        }
        BitDepth::Ten => {
            let to_le16 = |v: u16x16<S>| -> u8x32<S> {
                (if cfg!(target_endian = "little") {
                    v
                } else {
                    (v >> 8) | (v << 8)
                })
                .bitcast()
            };
            let to_le8 = |v: u16x8<S>| -> u8x16<S> {
                (if cfg!(target_endian = "little") {
                    v
                } else {
                    (v >> 8) | (v << 8)
                })
                .bitcast()
            };
            let count = words.len().min(out.len() / 2);
            let (chunks16, rest16) = words[..count].as_chunks::<16>();
            let (out32, out_rest) = out[..count * 2].as_chunks_mut::<32>();
            for i in 0..chunks16.len().min(out32.len()) {
                to_le16(u16x16::from_slice(simd, &chunks16[i])).store_array(&mut out32[i]);
            }
            let (chunks8, rest) = rest16.as_chunks::<8>();
            let (out16, tail_out) = out_rest.as_chunks_mut::<16>();
            if let (Some(dst), Some(src)) = (out16.first_mut(), chunks8.first()) {
                to_le8(u16x8::from_slice(simd, src)).store_array(dst);
            }
            if !rest.is_empty() {
                let p = crate::sample_range::zero_padded_group::<u16, 8>(rest);
                let bytes: [u8; 16] = to_le8(u16x8::from_slice(simd, &p)).into();
                tail_out.copy_from_slice(&bytes[..rest.len() * 2]); // splot-copy-ok: serialize 10-bit tail into output byte stream
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_output_bytes() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let (policy, host) = crate::kernel_backend::policy_and_backend();
    for width in [17, 1919, 4097] {
        let stride = width + 9;
        let label = format!("recon/output_bytes/8bit/{width}x3");
        let source: Vec<u8> = (0..3 * stride).map(|i| (i * 193 + 37) as u8).collect();
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{width},3],"source_stride":{stride},"source_offset_samples":1,"pixels_per_call":{},"timed_work":"borrow visible byte chunks"}}"#,
            3 * width
        );
        let fixture = Fixture {
            workload_id: &label,
            descriptor: &descriptor,
            input_fingerprint: fingerprint(source.iter().copied()),
            requested_policy: policy.as_str(),
            resolved_backend: host.name(),
            implementation: "output.bytes-direct",
            source: KernelSource::Scalar,
            production_dispatch: true,
        };
        let guard = (usize::MAX, usize::MAX);
        checked_case(
            &label,
            &fixture,
            &mut [guard; 8],
            |spans| {
                let mut next = 1;
                for row in source.chunks_exact(stride) {
                    for_each_sample_byte_chunk(
                        BitDepth::Eight,
                        &black_box(row)[1..=width],
                        |bytes| {
                            spans[next] = (bytes.as_ptr() as usize, bytes.len());
                            next += 1;
                        },
                    );
                }
                next
            },
            |spans, end| {
                let mut expected = Vec::new();
                for row in source.chunks_exact(stride) {
                    expected.push((row[1..].as_ptr() as usize, width.min(4096)));
                    if width > 4096 {
                        expected.push((row[4097..].as_ptr() as usize, width - 4096));
                    }
                }
                assert_eq!(&spans[1..end], &expected);
                assert_eq!(spans[0], guard);
                assert!(spans[end..].iter().all(|span| *span == guard));
            },
        );
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_output_words() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
    use std::hint::black_box;

    let (policy, host) = crate::kernel_backend::policy_and_backend();
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let bytes = usize::from(depth == BitDepth::Ten) + 1;
        let lanes = 16 / bytes;
        for width in [lanes - 1, lanes, lanes + 1, 1919] {
            let stride = width + 9;
            let pitch = width * bytes + 11;
            let label = format!("recon/output_words/{}bit/{width}x3", depth.bits());
            if !selected_case(&label) {
                continue;
            }
            let source: Vec<u16> = (0..3 * stride)
                .map(|i| ((i * 193 + 37) & usize::from(depth.max_sample())) as u16)
                .collect();
            let guard = 0xa5;
            let mut out = vec![guard; 3 * pitch];
            for row in out.chunks_exact_mut(pitch) {
                row[3..3 + width * bytes].fill(!guard);
            }
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"width":{width},"height":3,"source_stride":{stride},"output_stride_bytes":{pitch},"source_offset_samples":1,"output_offset_bytes":3,"source_bytes_per_sample":2,"output_bytes_per_sample":{bytes},"pixels_per_call":{},"logical_bytes":{},"output_guard":{guard}}}"#,
                depth.bits(),
                3 * width,
                3 * width * (2 + bytes)
            );
            let implementation = format!(
                "output.words-{}.{}",
                if bytes == 1 {
                    "narrow"
                } else {
                    "little-endian"
                },
                host.backend().kind().as_str()
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    source.iter().flat_map(|sample| sample.to_le_bytes()),
                ),
                requested_policy: policy.as_str(),
                resolved_backend: host.name(),
                implementation: &implementation,
                source: KernelSource::generic(host.backend().kind().as_str()),
                production_dispatch: false,
            };
            let check = |got: &[u8], ()| {
                let mut expected = vec![guard; 3 * pitch];
                for (src, dst) in source
                    .chunks_exact(stride)
                    .zip(expected.chunks_exact_mut(pitch))
                {
                    for (sample, pixel) in
                        src[1..=width].iter().zip(dst[3..].chunks_exact_mut(bytes))
                    {
                        pixel[0] = *sample as u8;
                        if bytes == 2 {
                            pixel[1] = (sample >> 8) as u8;
                        }
                    }
                }
                assert_eq!(got, expected);
            };
            splot_core::with_simd!(host.backend(), simd => checked_case(
                &label, &fixture, out.as_mut_slice(),
                |output| {
                    for (src, dst) in source.chunks_exact(stride).zip(output.chunks_exact_mut(pitch)) {
                        fill_sample_bytes_simd(simd, depth, &black_box(src)[1..=width], &mut dst[3..3 + width * bytes]);
                    }
                },
                check,
            ));
        }
    }
}

/// Passes the § 6.16.13 hash input bytes of `samples` to `update` in chunks.
pub fn for_each_sample_byte_chunk<T: ReconSample>(
    bd: BitDepth,
    samples: &[T],
    mut update: impl FnMut(&[u8]),
) {
    const CHUNK_BYTES: usize = 4096;
    if bd == BitDepth::Eight
        && let Some(bytes) = T::u8_slice(samples)
    {
        bytes.chunks(CHUNK_BYTES).for_each(update);
        return;
    }
    let mut chunk = [0u8; CHUNK_BYTES];
    with_sample_simd!(simd => visit_converted(simd, bd, samples, &mut chunk, &mut update));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, PlaneRect, PlaneSize};
    use BitDepth::{Eight as B8, Ten as B10};
    use PixelFormat::{Monochrome as Mono, Yuv420, Yuv422, Yuv444};

    fn sz(w: usize, h: usize) -> PlaneSize {
        PlaneSize::new(w, h).unwrap()
    }
    fn rc(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
        PlaneRect::new(x, y, w, h).unwrap()
    }
    fn pl<T: ReconSample>(
        (w, h, st): (usize, usize, usize),
        vis: PlaneRect,
        v: Vec<T>,
    ) -> Plane<T> {
        Plane::from_vec(sz(w, h), st, vis, v).unwrap()
    }
    fn mk_mono<T: ReconSample>(
        bd: BitDepth,
        g: (usize, usize, usize),
        vis: PlaneRect,
        v: Vec<T>,
    ) -> DecodedFrame<T> {
        let info = DecodedFrameInfo::new(OutputIndex::new(0), bd, Mono, sz(g.0, g.1), vis).unwrap();
        DecodedFrame::try_new(info, FramePlanes::new(pl(g, vis, v), None, None)).unwrap()
    }
    fn emit<T: ReconSample>(f: &DecodedFrame<T>) -> Vec<u8> {
        let mut out = Vec::new();
        f.write_raw(&mut out).unwrap();
        assert_eq!(visible_byte_len(f.info()).unwrap(), out.len());
        let mut rem = out.as_slice();
        f.for_each_visible_byte_chunk(|c| rem = rem.strip_prefix(c).unwrap());
        assert!(rem.is_empty());
        out
    }

    struct Writer {
        fail: bool,
        writes: usize,
        bytes: Vec<u8>,
    }
    impl Write for Writer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
            }
            self.writes += 1;
            self.bytes.extend_from_slice(buf); // splot-copy-ok: test writer buffer accumulation
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn visible_plane_layouts_match_golden_vectors() {
        let row: Vec<_> = (0..4097).map(|i| (i % 251) as u8).collect();
        let mut rem = row.as_slice();
        for_each_sample_byte_chunk(B8, &row, |c| {
            rem = rem.strip_prefix(c).unwrap();
        });
        assert!(rem.is_empty());

        let m = mk_mono(
            B8,
            (4, 3, 5),
            rc(1, 1, 2, 2),
            vec![
                90u8, 91, 92, 93, 94, 100, 101, 102, 103, 104, 110, 111, 112, 113, 114,
            ],
        );
        assert_eq!(emit(&m), [101, 102, 111, 112]);
        assert_eq!(
            emit(&mk_mono(B8, (3, 1, 3), rc(0, 0, 3, 1), vec![1u16, 2, 255])),
            [1, 2, 255]
        );
        assert_eq!(
            emit(&mk_mono(
                B10,
                (3, 1, 3),
                rc(0, 0, 3, 1),
                vec![1u16, 0x0102, 1023]
            )),
            [1, 0, 2, 1, 255, 3]
        );

        let i10 = DecodedFrameInfo::new(OutputIndex::new(0), B10, Yuv420, sz(2, 2), rc(0, 0, 2, 2))
            .unwrap();
        let f10 = DecodedFrame::try_new(
            i10,
            FramePlanes::new(
                pl((2, 2, 2), rc(0, 0, 2, 2), vec![1u16, 0x0102, 511, 1023]),
                Some(pl((1, 1, 1), rc(0, 0, 1, 1), vec![33u16])),
                Some(pl((1, 1, 1), rc(0, 0, 1, 1), vec![0x0201u16])),
            ),
        )
        .unwrap();
        let want10 = [1, 0, 2, 1, 255, 1, 255, 3, 33, 0, 1, 2];
        assert_eq!(emit(&f10), want10);

        for (fmt, h, cw, ch, base_u, base_v) in [
            (Yuv420, 3, 2, 2, 10u8, 20u8),
            (Yuv422, 2, 2, 2, 10, 20),
            (Yuv444, 2, 3, 2, 41, 51),
        ] {
            let (yv, uv, vv): (Vec<u8>, Vec<u8>, Vec<u8>) = (
                (1..=(3 * h) as u8).collect(),
                (base_u..base_u + (cw * ch) as u8).collect(),
                (base_v..base_v + (cw * ch) as u8).collect(),
            );
            let want: Vec<u8> = yv.iter().chain(&uv).chain(&vv).copied().collect();
            let info =
                DecodedFrameInfo::new(OutputIndex::new(0), B8, fmt, sz(3, h), rc(0, 0, 3, h))
                    .unwrap();
            let f = DecodedFrame::try_new(
                info,
                FramePlanes::new(
                    pl((3, h, 3), rc(0, 0, 3, h), yv),
                    Some(pl((cw, ch, cw), rc(0, 0, cw, ch), uv)),
                    Some(pl((cw, ch, cw), rc(0, 0, cw, ch), vv)),
                ),
            )
            .unwrap();
            assert_eq!(emit(&f), want);
        }

        let compact = mk_mono(B8, (1, 1, 1), rc(0, 0, 1, 1), vec![77u8]);
        let padded = mk_mono(
            B8,
            (3, 3, 4),
            rc(1, 1, 1, 1),
            vec![1u8, 2, 3, 4, 5, 77, 7, 8, 9, 10, 11, 12],
        );
        assert_eq!(emit(&compact), emit(&padded));
        let mut w = Writer {
            fail: false,
            writes: 0,
            bytes: Vec::new(),
        };
        f10.write_raw(&mut w).unwrap();
        assert_eq!((w.writes, w.bytes.as_slice()), (3, &want10[..]));
        let mut fw = Writer {
            fail: true,
            writes: 0,
            bytes: Vec::new(),
        };
        assert_eq!(
            compact.write_raw(&mut fw).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn fill_sample_bytes_matches_scalar_oracle_across_lane_boundaries() {
        #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
        let mut selections = vec![KernelSelection::default()];
        #[cfg(target_arch = "x86_64")]
        if let Some(_v4) = crate::wide_kernels::test_support::native_avx512() {
            let resolved = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
                .expect("avx512 host");
            selections.push(KernelSelection::of(resolved));
        }
        let mut st = 0x517c_c1b7_2722_0a95u64;
        let mut next = |bound: u64| {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            (st % bound) as u16
        };
        for len in [
            0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 67, 96, 129, 131,
        ] {
            for pat in 0..4u8 {
                for (depth, max) in [(B8, 255u16), (B10, 1023u16)] {
                    let words: Vec<u16> = (0..len)
                        .map(|i| match pat {
                            0 => 0,
                            1 => max,
                            2 => max * u16::from(i % 2 == 1),
                            _ => next(u64::from(max) + 1),
                        })
                        .collect();
                    let want: Vec<u8> = match depth {
                        B8 => words.iter().map(|&s| s as u8).collect(),
                        B10 => words.iter().flat_map(|s| s.to_le_bytes()).collect(),
                    };
                    for &kernels in &selections {
                        for backend in [crate::auto_backend(), None] {
                            let mut got = vec![0xaa; words.len() * bytes_per_sample(depth)];
                            if let Some(b) = backend {
                                splot_core::with_simd!(b, simd => fill_sample_bytes_with_kernels(simd, kernels, depth, &words, &mut got));
                            } else {
                                fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => fill_sample_bytes_with_kernels(simd, kernels, depth, &words, &mut got));
                            }
                            assert_eq!(got, want, "{depth:?} len={len} kernels={kernels:?}");
                        }
                    }
                    if depth == B8 {
                        let bytes: Vec<u8> = words.iter().map(|&v| v as u8).collect();
                        let mut got = Vec::new();
                        for_each_sample_byte_chunk(B8, &bytes, |c| got.extend(c.iter().copied()));
                        assert_eq!(got, bytes);
                    }
                }
            }
        }
    }
}
