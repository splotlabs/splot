// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-backed Y4M output writing for decoded frames.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::{BitDepth, DecodedFrame, PixelFormat, PlaneSize, ReconSample};
use splot_core::simd::SimdBackend;
use std::{
    io::{self, Write},
    num::NonZeroU32,
};

/// Result alias used by Y4M writer APIs.
pub type Y4mResult<T> = core::result::Result<T, Y4mError>;

macro_rules! y4m_errors {
    ($($v:ident ($vd:literal, $($err:tt)+) { $( $(#[$fa:meta])* $f:ident: $t:ty => $fd:literal),+ $(,)? }),+ $(,)?) => {
        /// Errors reported by the source-backed Y4M writer.
        #[derive(thiserror::Error)]
        #[non_exhaustive]
        pub enum Y4mError {
            $(#[doc = $vd] #[error($($err)+)] $v { $(#[doc = $fd] $(#[$fa])* $f: $t),+ }),+
        }
        impl core::fmt::Debug for Y4mError {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                core::fmt::Display::fmt(self, f)
            }
        }
    };
}
y4m_errors! {
    InvalidFrameRate("The caller supplied an invalid Y4M frame rate.", "invalid Y4M frame rate {numerator}:{denominator}; numerator and denominator must be nonzero") {
        numerator: u32 => "Frame-rate numerator.", denominator: u32 => "Frame-rate denominator.",
    },
    StreamParameterMismatch("A frame did not match the stream header format.",
        "Y4M stream/frame mismatch: expected {}x{} {}-bit {:?}, got {}x{} {}-bit {:?}",
        .expected.visible_luma_size().width(), .expected.visible_luma_size().height(), .expected.bit_depth().bits(), .expected.pixel_format(),
        .actual.visible_luma_size().width(), .actual.visible_luma_size().height(), .actual.bit_depth().bits(), .actual.pixel_format()) {
        expected: Box<Y4mFrameFormat> => "Format committed by the stream header.", actual: Box<Y4mFrameFormat> => "Format derived from the frame being appended.",
    },
    Io("The caller-provided writer returned an I/O error.", "Y4M writer I/O error: {source}") {
        #[from] source: io::Error => "Original I/O error.",
    },
}

/// Valid nonzero Y4M frame rate.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mFrameRate {
    numerator: NonZeroU32,
    denominator: NonZeroU32,
}
impl Y4mFrameRate {
    crate::pub_getters! {
        "Creates a Y4M frame rate." fn new(numerator: u32, denominator: u32) -> Y4mResult<Self> => match (NonZeroU32::new(numerator), NonZeroU32::new(denominator)) { (Some(numerator), Some(denominator)) => Ok(Self { numerator, denominator }), _ => Err(Y4mError::InvalidFrameRate { numerator, denominator }) };
        "Returns the frame-rate numerator." const fn numerator(self) -> u32 => self.numerator.get();
        "Returns the frame-rate denominator." const fn denominator(self) -> u32 => self.denominator.get();
    }
}

macro_rules! y4m_tags {
    ($($v:ident ($bd:ident, $pf:ident, $s:literal)),+ $(,)?) => {
        /// Repository-owned Y4M chroma tag.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub enum Y4mChromaTag { $(#[doc = $s] $v),+ }
        impl Y4mChromaTag {
            crate::pub_getters! {
                "Derives the pinned Y4M chroma tag for an AV2-derived output format."
                const fn from_format(bd: BitDepth, fmt: PixelFormat) -> Self => match (bd, fmt) { $((BitDepth::$bd, PixelFormat::$pf) => Self::$v),+ };
                "Returns the full serialized Y4M `C...` token."
                const fn as_str(self) -> &'static str => match self { $(Self::$v => $s),+ };
            }
        }
    };
}
y4m_tags!(
    Mono(Eight, Monochrome, "Cmono"),
    Mono10(Ten, Monochrome, "Cmono10"),
    Yuv420(Eight, Yuv420, "C420"),
    Yuv420P10(Ten, Yuv420, "C420p10"),
    Yuv422(Eight, Yuv422, "C422"),
    Yuv422P10(Ten, Yuv422, "C422p10"),
    Yuv444(Eight, Yuv444, "C444"),
    Yuv444P10(Ten, Yuv444, "C444p10"),
);

/// Decoded-frame format committed by a Y4M stream header.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mFrameFormat {
    visible_luma_size: PlaneSize,
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
    chroma_tag: Y4mChromaTag,
}
impl Y4mFrameFormat {
    /// Derives a Y4M frame format from a decoded frame's visible output format.
    pub fn from_frame<T: ReconSample>(frame: &DecodedFrame<T>) -> Self {
        Self::new(
            frame.visible_luma_rect().size(),
            frame.bit_depth(),
            frame.pixel_format(),
        )
    }
    crate::pub_getters! {
        "Creates a Y4M frame format from visible luma size and decoded format."
        const fn new(visible_luma_size: PlaneSize, bit_depth: BitDepth, pixel_format: PixelFormat) -> Self => Self { visible_luma_size, bit_depth, pixel_format, chroma_tag: Y4mChromaTag::from_format(bit_depth, pixel_format) };
        "Returns the visible luma size written to the Y4M stream header." const fn visible_luma_size(self) -> PlaneSize => self.visible_luma_size;
        "Returns the decoded sample bit depth." const fn bit_depth(self) -> BitDepth => self.bit_depth;
        "Returns the decoded output pixel format." const fn pixel_format(self) -> PixelFormat => self.pixel_format;
        "Returns the pinned Y4M chroma tag." const fn chroma_tag(self) -> Y4mChromaTag => self.chroma_tag;
    }
}

/// Y4M stream header metadata.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mStreamHeader {
    frame_format: Y4mFrameFormat,
    frame_rate: Y4mFrameRate,
}
impl Y4mStreamHeader {
    /// Derives stream header metadata from a decoded frame and frame rate.
    pub fn from_frame<T: ReconSample>(frame: &DecodedFrame<T>, rate: Y4mFrameRate) -> Self {
        Self::new(Y4mFrameFormat::from_frame(frame), rate)
    }
    crate::pub_getters! {
        "Creates stream header metadata from a validated frame format and rate." const fn new(frame_format: Y4mFrameFormat, frame_rate: Y4mFrameRate) -> Self => Self { frame_format, frame_rate };
        "Returns the frame format committed by this stream header." const fn frame_format(self) -> Y4mFrameFormat => self.frame_format;
        "Returns the stream frame rate." const fn frame_rate(self) -> Y4mFrameRate => self.frame_rate;
    }
    /// Writes the serialized Y4M stream header.
    pub fn write_to<W: Write + ?Sized>(&self, w: &mut W) -> Y4mResult<()> {
        let (sz, r) = (self.frame_format.visible_luma_size(), self.frame_rate);
        writeln!(
            w,
            "YUV4MPEG2 W{} H{} F{}:{} Ip A0:0 {}",
            sz.width(),
            sz.height(),
            r.numerator(),
            r.denominator(),
            self.frame_format.chroma_tag().as_str()
        )?;
        Ok(())
    }
}

/// Y4M per-frame header metadata.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Y4mFrameHeader;
impl Y4mFrameHeader {
    crate::pub_getters! {
        "Creates the repository-owned empty Y4M frame header." const fn new() -> Self => Self;
        "Returns the serialized Y4M frame header bytes." const fn as_bytes(self) -> &'static [u8] => b"FRAME\n";
    }
    /// Writes the serialized Y4M frame header.
    pub fn write_to<W: Write + ?Sized>(&self, w: &mut W) -> Y4mResult<()> {
        w.write_all(self.as_bytes())?;
        Ok(())
    }
}

/// Source-backed Y4M writer for caller-supplied decoded frames.
#[derive(Debug)]
pub struct Y4mWriter<W: Write> {
    writer: W,
    frame_format: Y4mFrameFormat,
    frames_written: u64,
}
impl<W: Write> Y4mWriter<W> {
    /// Derives the stream format from `frame`, writes the stream header, and creates a Y4M writer.
    pub fn from_frame<T: ReconSample>(
        w: W,
        frame: &DecodedFrame<T>,
        rate: Y4mFrameRate,
    ) -> Y4mResult<Self> {
        Self::new(w, Y4mStreamHeader::from_frame(frame, rate))
    }
    crate::pub_getters! {
        "Writes the stream header and creates a Y4M writer." fn new(mut writer: W, hdr: Y4mStreamHeader) -> Y4mResult<Self> => { hdr.write_to(&mut writer)?; Ok(Self { writer, frame_format: hdr.frame_format(), frames_written: 0 }) };
        "Returns the number of accepted frames written after the stream header." const fn frames_written(&self) -> u64 => self.frames_written;
        "Flushes the wrapped writer." fn flush(&mut self) -> Y4mResult<()> => { self.writer.flush()?; Ok(()) };
        "Consumes the Y4M writer and returns the wrapped writer." fn into_inner(self) -> W => self.writer;
    }
    /// Appends one decoded frame to the stream using `backend`, rejecting format mismatches before writing.
    pub fn write_frame<T: ReconSample>(
        &mut self,
        backend: SimdBackend,
        frame: &DecodedFrame<T>,
    ) -> Y4mResult<()> {
        let actual = Y4mFrameFormat::from_frame(frame);
        if actual != self.frame_format {
            return Err(Y4mError::StreamParameterMismatch {
                expected: Box::new(self.frame_format),
                actual: Box::new(actual),
            });
        }
        Y4mFrameHeader::new().write_to(&mut self.writer)?;
        frame.write_raw(backend, &mut self.writer)?;
        self.frames_written += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodedFrameInfo, FramePlanes, OutputIndex, Plane, PlaneRect};

    fn sz(w: usize, h: usize) -> PlaneSize {
        PlaneSize::new(w, h).unwrap()
    }
    fn rc(x: usize, y: usize, w: usize, h: usize) -> PlaneRect {
        PlaneRect::new(x, y, w, h).unwrap()
    }
    fn fps() -> Y4mFrameRate {
        Y4mFrameRate::new(24_000, 1001).unwrap()
    }
    fn pl<T: ReconSample>(s: PlaneSize, st: usize, vis: PlaneRect, v: Vec<T>) -> Plane<T> {
        Plane::from_vec(s, st, vis, v).unwrap()
    }
    fn frame<T: ReconSample>(
        bd: BitDepth,
        fmt: PixelFormat,
        s: PlaneSize,
        vis: PlaneRect,
        p: FramePlanes<T>,
    ) -> DecodedFrame<T> {
        crate::test_frame(
            DecodedFrameInfo::new(OutputIndex::new(0), bd, fmt, s, vis).unwrap(),
            p,
        )
        .unwrap()
    }
    fn mono<T: ReconSample>(
        bd: BitDepth,
        s: PlaneSize,
        st: usize,
        vis: PlaneRect,
        v: Vec<T>,
    ) -> DecodedFrame<T> {
        frame(
            bd,
            PixelFormat::Monochrome,
            s,
            vis,
            FramePlanes::new(pl(s, st, vis, v), None, None),
        )
    }
    fn stream<T: ReconSample>(f: &DecodedFrame<T>) -> Vec<u8> {
        let mut out = Vec::new();
        Y4mWriter::from_frame(&mut out, f, fps())
            .unwrap()
            .write_frame(crate::test_backend(), f)
            .unwrap();
        out
    }

    #[test]
    fn y4m_headers_and_payloads_match_expected_wire_format() {
        for (bd, fmt, tag) in [
            (BitDepth::Eight, PixelFormat::Monochrome, "Cmono"),
            (BitDepth::Ten, PixelFormat::Monochrome, "Cmono10"),
            (BitDepth::Eight, PixelFormat::Yuv420, "C420"),
            (BitDepth::Ten, PixelFormat::Yuv420, "C420p10"),
            (BitDepth::Eight, PixelFormat::Yuv422, "C422"),
            (BitDepth::Ten, PixelFormat::Yuv422, "C422p10"),
            (BitDepth::Eight, PixelFormat::Yuv444, "C444"),
            (BitDepth::Ten, PixelFormat::Yuv444, "C444p10"),
        ] {
            let mut out = Vec::new();
            Y4mStreamHeader::new(Y4mFrameFormat::new(sz(2, 2), bd, fmt), fps())
                .write_to(&mut out)
                .unwrap();
            assert_eq!(
                out,
                format!("YUV4MPEG2 W2 H2 F24000:1001 Ip A0:0 {tag}\n").as_bytes()
            );
        }
        assert_eq!(
            stream(&mono(
                BitDepth::Eight,
                sz(4, 3),
                5,
                rc(1, 1, 2, 2),
                (0u8..15).collect()
            )),
            b"YUV4MPEG2 W2 H2 F24000:1001 Ip A0:0 Cmono\nFRAME\n\x06\x07\x0b\x0c"
        );
        let yuv2 = frame(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            sz(2, 2),
            rc(0, 0, 2, 2),
            FramePlanes::new(
                pl(sz(2, 2), 2, rc(0, 0, 2, 2), vec![1u8, 2, 3, 4]),
                Some(pl(sz(1, 1), 1, rc(0, 0, 1, 1), vec![10u8])),
                Some(pl(sz(1, 1), 1, rc(0, 0, 1, 1), vec![20u8])),
            ),
        );
        assert_eq!(
            stream(&yuv2),
            b"YUV4MPEG2 W2 H2 F24000:1001 Ip A0:0 C420\nFRAME\n\x01\x02\x03\x04\x0a\x14"
        );
        let odd = frame(
            BitDepth::Eight,
            PixelFormat::Yuv420,
            sz(3, 3),
            rc(0, 0, 3, 3),
            FramePlanes::new(
                pl(sz(3, 3), 3, rc(0, 0, 3, 3), (1u8..=9).collect()),
                Some(pl(sz(2, 2), 2, rc(0, 0, 2, 2), (10u8..=13).collect())),
                Some(pl(sz(2, 2), 2, rc(0, 0, 2, 2), (20u8..=23).collect())),
            ),
        );
        assert_eq!(stream(&odd), b"YUV4MPEG2 W3 H3 F24000:1001 Ip A0:0 C420\nFRAME\n\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x14\x15\x16\x17");
        assert_eq!(
            stream(&mono(
                BitDepth::Eight,
                sz(2, 1),
                2,
                rc(0, 0, 2, 1),
                vec![255u16, 255]
            )),
            b"YUV4MPEG2 W2 H1 F24000:1001 Ip A0:0 Cmono\nFRAME\n\xff\xff"
        );
        assert_eq!(
            stream(&mono(
                BitDepth::Ten,
                sz(3, 1),
                3,
                rc(0, 0, 3, 1),
                vec![1u16, 0x0102, 1023]
            )),
            b"YUV4MPEG2 W3 H1 F24000:1001 Ip A0:0 Cmono10\nFRAME\n\x01\x00\x02\x01\xff\x03"
        );
        let (f1, f2) = (
            mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![3u8, 3]),
            mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![4u8, 4]),
        );
        let mut bytes = Vec::new();
        {
            let mut w = Y4mWriter::from_frame(&mut bytes, &f1, fps()).unwrap();
            w.write_frame(crate::test_backend(), &f1).unwrap();
            w.write_frame(crate::test_backend(), &f2).unwrap();
            assert_eq!(w.frames_written(), 2);
        }
        assert_eq!(
            bytes,
            b"YUV4MPEG2 W2 H1 F24000:1001 Ip A0:0 Cmono\nFRAME\n\x03\x03FRAME\n\x04\x04"
        );
    }

    #[test]
    fn y4m_rejects_invalid_rate_mismatched_frame_and_propagates_io_errors() {
        for (n, d) in [(0, 1), (1, 0)] {
            assert!(
                matches!(Y4mFrameRate::new(n, d), Err(Y4mError::InvalidFrameRate { numerator, denominator }) if numerator == n && denominator == d)
            );
        }
        let (f1, mismatch) = (
            mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![3u8, 3]),
            mono(BitDepth::Eight, sz(2, 2), 2, rc(0, 0, 2, 2), vec![5u8; 4]),
        );
        let mut bytes = Vec::new();
        {
            let mut w = Y4mWriter::from_frame(&mut bytes, &f1, fps()).unwrap();
            w.write_frame(crate::test_backend(), &f1).unwrap();
            assert!(
                matches!(w.write_frame(crate::test_backend(), &mismatch), Err(Y4mError::StreamParameterMismatch { expected, actual }) if *expected == Y4mFrameFormat::from_frame(&f1) && *actual == Y4mFrameFormat::from_frame(&mismatch))
            );
        }
        assert_eq!(
            bytes,
            b"YUV4MPEG2 W2 H1 F24000:1001 Ip A0:0 Cmono\nFRAME\n\x03\x03"
        );
        let f = mono(BitDepth::Eight, sz(1, 1), 1, rc(0, 0, 1, 1), vec![5u8]);
        assert!(
            matches!(Y4mWriter::from_frame(FailAt { fail_on: 0, seen_fh: false, bytes: Vec::new() }, &f, fps()), Err(Y4mError::Io { source }) if source.kind() == io::ErrorKind::BrokenPipe)
        );
        for fail_on in [1, 2] {
            let mut w = Y4mWriter::from_frame(
                FailAt {
                    fail_on,
                    seen_fh: false,
                    bytes: Vec::new(),
                },
                &f,
                fps(),
            )
            .unwrap();
            assert!(
                matches!(w.write_frame(crate::test_backend(), &f), Err(Y4mError::Io { source }) if source.kind() == io::ErrorKind::BrokenPipe)
            );
            assert_eq!(w.frames_written(), 0);
            if fail_on == 1 {
                assert_eq!(
                    w.into_inner().bytes,
                    b"YUV4MPEG2 W1 H1 F24000:1001 Ip A0:0 Cmono\n"
                );
            }
        }
    }

    #[derive(Debug)]
    struct FailAt {
        fail_on: u8,
        seen_fh: bool,
        bytes: Vec<u8>,
    }
    impl Write for FailAt {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let is_fh = buf == Y4mFrameHeader::new().as_bytes();
            if self.fail_on == 0
                || (self.fail_on == 1 && is_fh)
                || (self.fail_on == 2 && self.seen_fh)
            {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
            }
            self.seen_fh |= is_fh;
            self.bytes.extend_from_slice(buf); // splot-copy-ok: test writer buffer accumulation
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
