// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical decoded-frame hash input byte serialization and digest computation.

use std::{
    fmt,
    io::{self, Write},
};

use sha2::{Digest, Sha256};

use crate::{BitDepth, DecodedFrame, DecodedFrameInfo, Plane, ReconError, ReconSample, Result};

const SHA256_DIGEST_BYTES: usize = 32;
const BYTE_STREAM_ID: &str = "av2-output-samples-v1";
const VARIANT_ID: &str = "raw_intermediate_output";

macro_rules! with_hash_simd {
    ($simd:ident => $body:expr) => {
        if let Some(backend) = crate::auto_backend() {
            splot_core::with_simd!(backend, $simd => $body)
        } else {
            fearless_simd::dispatch!(fearless_simd::Level::baseline(), $simd => $body)
        }
    };
}

/// Repository-owned decoded-frame hash digest.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DecodedFrameHash([u8; SHA256_DIGEST_BYTES]);

impl DecodedFrameHash {
    /// Stable decoded-frame hash contract identifier.
    pub const CONTRACT_ID: &'static str = "splot.decoded_frame_hash";

    /// Stable decoded-frame hash contract version.
    pub const CONTRACT_VERSION: u32 = 1;

    /// Stable digest algorithm identifier.
    pub const ALGORITHM_ID: &'static str = "splot-dfh-sha256-v1";

    /// Stable digest byte-stream identifier.
    pub const BYTE_STREAM_ID: &'static str = BYTE_STREAM_ID;

    /// Stable digest variant identifier.
    pub const VARIANT_ID: &'static str = VARIANT_ID;

    /// Number of raw bytes in the digest.
    pub const BYTE_LEN: usize = SHA256_DIGEST_BYTES;

    /// Returns the raw 32-byte digest.
    pub const fn as_bytes(&self) -> &[u8; SHA256_DIGEST_BYTES] {
        &self.0
    }

    /// Returns the digest as 64 lowercase hexadecimal characters.
    pub fn to_hex(&self) -> String {
        let mut hex = String::with_capacity(2 * Self::BYTE_LEN);
        hex.extend(self.hex_digits());
        hex
    }

    fn hex_digits(&self) -> impl Iterator<Item = char> {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        self.0
            .iter()
            .flat_map(|&byte| [byte >> 4, byte & 15].map(|n| char::from(DIGITS[usize::from(n)])))
    }
}

impl AsRef<[u8]> for DecodedFrameHash {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl fmt::Display for DecodedFrameHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use fmt::Write;
        self.hex_digits().try_for_each(|digit| f.write_char(digit))
    }
}

/// Canonical byte-stream view used as input to decoded-frame hashes.
#[derive(Clone, Copy, Debug)]
pub struct DecodedFrameHashInput<'a, T: ReconSample> {
    frame: &'a DecodedFrame<T>,
}

impl<'a, T: ReconSample> DecodedFrameHashInput<'a, T> {
    /// Repository-owned canonical decoded-output sample byte stream identifier.
    pub const BYTE_STREAM_ID: &'static str = BYTE_STREAM_ID;

    /// Hash-input variant for raw § 7.21.2 intermediate output samples (`docs/spec/av2/1.0.0/07-decoding-process.md#s-7-21-2`).
    pub const VARIANT_ID: &'static str = VARIANT_ID;

    /// Creates a byte-stream view over `frame`.
    pub const fn new(frame: &'a DecodedFrame<T>) -> Self {
        Self { frame }
    }

    /// Returns the decoded frame used as byte-stream input.
    pub const fn frame(&self) -> &'a DecodedFrame<T> {
        self.frame
    }

    /// Returns the exact number of bytes that `Self::write_to` will emit.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn byte_len(&self) -> Result<usize> {
        visible_byte_len(self.frame.info())
    }

    /// Writes canonical decoded output sample bytes to `writer`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn write_to<W: Write + ?Sized>(&self, writer: &mut W) -> io::Result<()> {
        let bit_depth = self.frame.bit_depth();
        for plane in self.planes() {
            write_visible_plane(bit_depth, plane.as_plane_ref(), writer)?;
        }
        Ok(())
    }

    /// Computes the repository-owned `splot-dfh-sha256-v1` digest.
    pub fn compute_hash(&self) -> DecodedFrameHash {
        let mut hasher = Sha256::new();
        let bit_depth = self.frame.bit_depth();
        if bit_depth == BitDepth::Eight && T::u8_slice(&[]).is_some() {
            for plane in self.planes() {
                for row in plane.visible_rows() {
                    if let Some(bytes) = T::u8_slice(row) {
                        hasher.update(bytes);
                    }
                }
            }
            return DecodedFrameHash(hasher.finalize().into());
        }
        with_hash_simd!(simd => {
            let bytes_per_sample = bytes_per_sample(bit_depth);
            let mut chunk = [0u8; 4096];
            for plane in self.planes() {
                for row in plane.visible_rows() {
                    for samples in row.chunks(chunk.len() / bytes_per_sample) {
                        let filled = &mut chunk[..samples.len() * bytes_per_sample];
                        fill_sample_bytes_simd(simd, bit_depth, samples, filled);
                        hasher.update(filled);
                    }
                }
            }
        });
        DecodedFrameHash(hasher.finalize().into())
    }

    fn planes(&self) -> impl Iterator<Item = &'a Plane<T>> {
        [Some(self.frame.y()), self.frame.u(), self.frame.v()]
            .into_iter()
            .flatten()
    }
}

/// Returns the exact number of canonical decoded-output sample bytes a frame described by `info` serializes to.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn visible_byte_len(info: DecodedFrameInfo) -> Result<usize> {
    let bps = bytes_per_sample(info.bit_depth());
    let luma = info.visible_luma_rect().size();
    let chroma = info.pixel_format().chroma_size(luma)?;
    let mut total = 0usize;
    for size in [Some(luma), chroma, chroma].into_iter().flatten() {
        let plane_len = size
            .width()
            .checked_mul(size.height())
            .and_then(|n| n.checked_mul(bps))
            .ok_or(ReconError::ArithmeticOverflow {
                context: BYTE_LEN_OVERFLOW_CONTEXT,
            })?;
        total = total
            .checked_add(plane_len)
            .ok_or(ReconError::ArithmeticOverflow {
                context: BYTE_LEN_OVERFLOW_CONTEXT,
            })?;
    }
    Ok(total)
}

const BYTE_LEN_OVERFLOW_CONTEXT: &str = "decoded frame hash input byte length";

const fn bytes_per_sample(bit_depth: BitDepth) -> usize {
    match bit_depth {
        BitDepth::Eight => 1,
        BitDepth::Ten => 2,
    }
}

/// Writes the visible plane in raw output order.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn write_visible_plane<T: ReconSample, W: Write + ?Sized>(
    bit_depth: BitDepth,
    plane: crate::PlaneRef<'_, T>,
    writer: &mut W,
) -> io::Result<()> {
    let bytes_per_sample = bytes_per_sample(bit_depth);
    let mut batch = [0u8; 16 * 1024];
    let mut filled = 0;
    if bit_depth == BitDepth::Eight && T::u8_slice(&[]).is_some() {
        for row in plane.visible_rows() {
            let Some(bytes) = T::u8_slice(row) else {
                continue;
            };
            for chunk in bytes.chunks(batch.len()) {
                if filled + chunk.len() > batch.len() {
                    writer.write_all(&batch[..filled])?;
                    filled = 0;
                }
                batch[filled..filled + chunk.len()].copy_from_slice(chunk); // splot-copy-ok: batch 8-bit plane rows for output writer
                filled += chunk.len();
            }
        }
        return writer.write_all(&batch[..filled]);
    }
    with_hash_simd!(simd => {
        for row in plane.visible_rows() {
            for samples in row.chunks(batch.len() / bytes_per_sample) {
                let len = samples.len() * bytes_per_sample;
                if filled + len > batch.len() {
                    writer.write_all(&batch[..filled])?;
                    filled = 0;
                }
                fill_sample_bytes_simd(simd, bit_depth, samples, &mut batch[filled..filled + len]);
                filled += len;
            }
        }
        writer.write_all(&batch[..filled])
    })
}

#[inline]
fn fill_sample_bytes_simd<S: fearless_simd::Simd, T: ReconSample>(
    simd: S,
    bit_depth: BitDepth,
    row: &[T],
    row_bytes: &mut [u8],
) {
    use fearless_simd::{Bytes as _, SimdBase, u8x16, u16x8};

    let to_le_bytes = |v: u16x8<S>| -> u8x16<S> {
        let le = if cfg!(target_endian = "little") {
            v
        } else {
            (v >> 8) | (v << 8)
        };
        le.bitcast()
    };

    let Some(words) = T::u16_slice(row) else {
        return;
    };
    match bit_depth {
        BitDepth::Eight => {
            let len = words.len().min(row_bytes.len());
            let (words, row_bytes) = (&words[..len], &mut row_bytes[..len]);
            let (chunks, rest) = words.as_chunks::<16>();
            for (dst, src) in row_bytes.as_chunks_mut::<16>().0.iter_mut().zip(chunks) {
                let low = u16x8::from_slice(simd, &src[..8]);
                let high = u16x8::from_slice(simd, &src[8..]);
                simd.relaxed_narrow_u16x8(low, high).store_array(dst);
            }
            if !rest.is_empty() {
                let padded = crate::sample_range::zero_padded_group::<u16, 16>(rest);
                let low = u16x8::from_slice(simd, &padded[..8]);
                let high = u16x8::from_slice(simd, &padded[8..]);
                let bytes: [u8; 16] = simd.relaxed_narrow_u16x8(low, high).into();
                let offset = chunks.len() * 16;
                row_bytes[offset..].copy_from_slice(&bytes[..rest.len()]); // splot-copy-ok: serialize 8-bit tail into output byte stream
            }
        }
        BitDepth::Ten => {
            let count = words.len().min(row_bytes.len() / 2);
            let (words, out_bytes) = (&words[..count], &mut row_bytes[..count * 2]);
            let (chunks, rest) = words.as_chunks::<8>();
            for (dst, src) in out_bytes.as_chunks_mut::<16>().0.iter_mut().zip(chunks) {
                to_le_bytes(u16x8::from_slice(simd, src)).store_array(dst);
            }
            if !rest.is_empty() {
                let padded = crate::sample_range::zero_padded_group::<u16, 8>(rest);
                let bytes: [u8; 16] = to_le_bytes(u16x8::from_slice(simd, &padded)).into();
                let offset = chunks.len() * 16;
                out_bytes[offset..].copy_from_slice(&bytes[..rest.len() * 2]); // splot-copy-ok: serialize 10-bit tail into output byte stream
            }
        }
    }
}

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

/// Passes the § 6.16.13 hash input bytes of `samples`, in order, to `update` in chunks: one byte per 8-bit sample, two little-endian bytes per 10-bit sample.
pub fn for_each_sample_byte_chunk<T: ReconSample>(
    bit_depth: BitDepth,
    samples: &[T],
    mut update: impl FnMut(&[u8]),
) {
    const CHUNK_BYTES: usize = 4096;
    if bit_depth == BitDepth::Eight
        && let Some(bytes) = T::u8_slice(samples)
    {
        bytes.chunks(CHUNK_BYTES).for_each(update);
        return;
    }
    let bytes_per_sample = bytes_per_sample(bit_depth);
    let mut chunk = [0u8; CHUNK_BYTES];
    with_hash_simd!(simd => {
        for samples in samples.chunks(chunk.len() / bytes_per_sample) {
            let filled = &mut chunk[..samples.len() * bytes_per_sample];
            fill_sample_bytes_simd(simd, bit_depth, samples, filled);
            update(filled);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodedFrameInfo, FramePlanes, OutputIndex, PixelFormat, PlaneRect, PlaneSize};

    fn sz(w: usize, h: usize) -> PlaneSize {
        PlaneSize::new(w, h).unwrap()
    }

    fn rc(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
        PlaneRect::new(x, y, w, h).unwrap()
    }

    fn mk_plane<T: ReconSample>(
        s: PlaneSize,
        stride: usize,
        vis: PlaneRect,
        v: Vec<T>,
    ) -> Plane<T> {
        Plane::from_vec(s, stride, vis, v).unwrap()
    }

    fn mk_frame<T: ReconSample>(
        idx: u64,
        bd: BitDepth,
        fmt: PixelFormat,
        s: PlaneSize,
        vis: PlaneRect,
        planes: FramePlanes<T>,
    ) -> DecodedFrame<T> {
        DecodedFrame::try_new(
            DecodedFrameInfo::new(OutputIndex::new(idx), bd, fmt, s, vis).unwrap(),
            planes,
        )
        .unwrap()
    }

    fn emit<T: ReconSample>(f: &DecodedFrame<T>) -> Vec<u8> {
        let inp = DecodedFrameHashInput::new(f);
        let mut out = Vec::new();
        inp.write_to(&mut out).unwrap();
        assert_eq!(inp.byte_len().unwrap(), out.len());
        assert_eq!(inp.compute_hash().as_ref(), Sha256::digest(&out).as_slice());
        out
    }

    #[test]
    fn contracts_digests_and_plane_layouts_match_golden_vectors() {
        assert_eq!(
            (
                DecodedFrameHash::CONTRACT_ID,
                DecodedFrameHash::CONTRACT_VERSION,
                DecodedFrameHash::ALGORITHM_ID,
                DecodedFrameHash::BYTE_STREAM_ID,
                DecodedFrameHash::VARIANT_ID,
                DecodedFrameHash::BYTE_LEN,
                DecodedFrameHashInput::<u8>::BYTE_STREAM_ID,
                DecodedFrameHashInput::<u8>::VARIANT_ID,
            ),
            (
                "splot.decoded_frame_hash",
                1,
                "splot-dfh-sha256-v1",
                "av2-output-samples-v1",
                "raw_intermediate_output",
                32,
                "av2-output-samples-v1",
                "raw_intermediate_output",
            )
        );
        let row: Vec<_> = (0..4097).map(|i| (i % 251) as u8).collect();
        let mut hasher = Sha256::new();
        for_each_sample_byte_chunk(BitDepth::Eight, &row, |c| hasher.update(c));
        assert_eq!(hasher.finalize(), Sha256::digest(&row));

        let mono = mk_frame(
            7,
            BitDepth::Eight,
            PixelFormat::Monochrome,
            sz(4, 3),
            rc(1, 1, 2, 2),
            FramePlanes::new(
                mk_plane(
                    sz(4, 3),
                    5,
                    rc(1, 1, 2, 2),
                    vec![
                        90u8, 91, 92, 93, 94, 100, 101, 102, 103, 104, 110, 111, 112, 113, 114,
                    ],
                ),
                None,
                None,
            ),
        );
        assert_eq!(emit(&mono), [101, 102, 111, 112]);
        let h = DecodedFrameHashInput::new(&mono).compute_hash();
        assert_eq!(
            h.to_hex(),
            "224a16a96e1b0b8b96ee83ec8146eed4144a1fabeb478cceb9ca26cb22e6ed0f"
        );
        assert_eq!(
            (h.as_bytes().len(), h.as_ref(), h.to_string()),
            (32, h.as_bytes().as_slice(), h.to_hex())
        );

        for (bd, v, want_bytes, want_hex) in [
            (
                BitDepth::Eight,
                vec![1u16, 2, 255],
                vec![1u8, 2, 255],
                "0526d0e18ea19dfaad9d79166bec1e18d6221ef6b1830385fe9bf67022ed5f96",
            ),
            (
                BitDepth::Ten,
                vec![1u16, 0x0102, 1023],
                vec![1u8, 0, 2, 1, 255, 3],
                "2ac60eed0d8e830b4c8807c24809d6e4511cada2c1457a89fa1cc03ca00efd72",
            ),
        ] {
            let f = mk_frame(
                0,
                bd,
                PixelFormat::Monochrome,
                sz(3, 1),
                rc(0, 0, 3, 1),
                FramePlanes::new(mk_plane(sz(3, 1), 3, rc(0, 0, 3, 1), v), None, None),
            );
            assert_eq!(emit(&f), want_bytes);
            assert_eq!(
                DecodedFrameHashInput::new(&f).compute_hash().to_hex(),
                want_hex
            );
        }

        let f10 = mk_frame(
            12,
            BitDepth::Ten,
            PixelFormat::Yuv420,
            sz(2, 2),
            rc(0, 0, 2, 2),
            FramePlanes::new(
                mk_plane(sz(2, 2), 2, rc(0, 0, 2, 2), vec![1u16, 0x0102, 511, 1023]),
                Some(mk_plane(sz(1, 1), 1, rc(0, 0, 1, 1), vec![33u16])),
                Some(mk_plane(sz(1, 1), 1, rc(0, 0, 1, 1), vec![0x0201u16])),
            ),
        );
        assert_eq!(emit(&f10), [1, 0, 2, 1, 255, 1, 255, 3, 33, 0, 1, 2]);
        assert_eq!(
            DecodedFrameHashInput::new(&f10).compute_hash().to_hex(),
            "a6f36b1a26e02def03117c77bac50366d6a7c77e37bcb874fd5dcbcd34eee99c"
        );

        let f_odd = mk_frame(
            11,
            BitDepth::Eight,
            PixelFormat::Yuv420,
            sz(3, 3),
            rc(0, 0, 3, 3),
            FramePlanes::new(
                mk_plane(sz(3, 3), 3, rc(0, 0, 3, 3), (1u8..=9).collect()),
                Some(mk_plane(sz(2, 2), 2, rc(0, 0, 2, 2), (10u8..=13).collect())),
                Some(mk_plane(sz(2, 2), 2, rc(0, 0, 2, 2), (20u8..=23).collect())),
            ),
        );
        assert_eq!(
            emit(&f_odd),
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 20, 21, 22, 23]
        );
        assert_eq!(
            DecodedFrameHashInput::new(&f_odd).compute_hash().to_hex(),
            "93d30f9d5c5bca8daf2ecaef55337ac84ba835d871b199bd5c581fcd53dff922"
        );

        for (fmt, cw, u, v, want) in [
            (
                PixelFormat::Yuv422,
                2,
                vec![10u8, 11, 12, 13],
                vec![20u8, 21, 22, 23],
                vec![1u8, 2, 3, 4, 5, 6, 10, 11, 12, 13, 20, 21, 22, 23],
            ),
            (
                PixelFormat::Yuv444,
                3,
                vec![41u8, 42, 43, 44, 45, 46],
                vec![51u8, 52, 53, 54, 55, 56],
                vec![
                    1, 2, 3, 4, 5, 6, 41, 42, 43, 44, 45, 46, 51, 52, 53, 54, 55, 56,
                ],
            ),
        ] {
            let f = mk_frame(
                0,
                BitDepth::Eight,
                fmt,
                sz(3, 2),
                rc(0, 0, 3, 2),
                FramePlanes::new(
                    mk_plane(sz(3, 2), 3, rc(0, 0, 3, 2), (1u8..=6).collect()),
                    Some(mk_plane(sz(cw, 2), cw, rc(0, 0, cw, 2), u)),
                    Some(mk_plane(sz(cw, 2), cw, rc(0, 0, cw, 2), v)),
                ),
            );
            assert_eq!(emit(&f), want);
        }

        let compact = mk_frame(
            0,
            BitDepth::Eight,
            PixelFormat::Monochrome,
            sz(1, 1),
            rc(0, 0, 1, 1),
            FramePlanes::new(
                mk_plane(sz(1, 1), 1, rc(0, 0, 1, 1), vec![77u8]),
                None,
                None,
            ),
        );
        let padded = mk_frame(
            1,
            BitDepth::Eight,
            PixelFormat::Monochrome,
            sz(3, 3),
            rc(1, 1, 1, 1),
            FramePlanes::new(
                mk_plane(
                    sz(3, 3),
                    4,
                    rc(1, 1, 1, 1),
                    vec![1u8, 2, 3, 4, 5, 77, 7, 8, 9, 10, 11, 12],
                ),
                None,
                None,
            ),
        );
        assert_eq!(
            DecodedFrameHashInput::new(&compact).compute_hash(),
            DecodedFrameHashInput::new(&padded).compute_hash()
        );

        let mut w = Writer {
            fail: false,
            writes: 0,
            bytes: Vec::new(),
        };
        DecodedFrameHashInput::new(&f10).write_to(&mut w).unwrap();
        assert_eq!(
            (w.writes, w.bytes),
            (3, vec![1, 0, 2, 1, 255, 1, 255, 3, 33, 0, 1, 2])
        );
        let mut fw = Writer {
            fail: true,
            writes: 0,
            bytes: Vec::new(),
        };
        assert_eq!(
            DecodedFrameHashInput::new(&compact)
                .write_to(&mut fw)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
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
    fn fill_sample_bytes_matches_scalar_oracle_across_lane_boundaries() {
        let mut state = 0x517c_c1b7_2722_0a95u64;
        let mut next = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound) as u16
        };
        for len in [0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64, 67] {
            for pattern in 0..4u8 {
                for (depth, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023u16)] {
                    let words: Vec<u16> = (0..len)
                        .map(|i| match pattern {
                            0 => 0,
                            1 => max,
                            2 => max * u16::from(i % 2 == 1),
                            _ => next(u64::from(max) + 1),
                        })
                        .collect();
                    let want: Vec<u8> = match depth {
                        BitDepth::Eight => words.iter().map(|&s| s as u8).collect(),
                        BitDepth::Ten => words.iter().flat_map(|s| s.to_le_bytes()).collect(),
                    };
                    for backend in [crate::auto_backend(), None] {
                        let mut got = vec![0xaa; words.len() * bytes_per_sample(depth)];
                        if let Some(backend) = backend {
                            splot_core::with_simd!(backend, simd => {
                                fill_sample_bytes_simd(simd, depth, &words, &mut got);
                            });
                        } else {
                            fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
                                fill_sample_bytes_simd(simd, depth, &words, &mut got);
                            });
                        }
                        assert_eq!(got, want, "{depth:?} len={len}");
                    }
                    if depth == BitDepth::Eight {
                        let bytes: Vec<u8> = words.iter().map(|&v| v as u8).collect();
                        let mut got = Vec::new();
                        for_each_sample_byte_chunk(BitDepth::Eight, &bytes, |chunk| {
                            got.extend(chunk.iter().copied());
                        });
                        assert_eq!(got, bytes);
                    }
                }
            }
        }
    }
}
