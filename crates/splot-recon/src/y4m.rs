// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-backed Y4M output writing for decoded frames.

use std::{
    io::{self, Write},
    num::NonZeroU32,
};

use crate::{BitDepth, DecodedFrame, DecodedFrameHashInput, PixelFormat, PlaneSize, ReconSample};

/// Result alias used by Y4M writer APIs.
pub type Y4mResult<T> = core::result::Result<T, Y4mError>;

/// Errors reported by the source-backed Y4M writer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Y4mError {
    /// The caller supplied an invalid Y4M frame rate.
    #[error(
        "invalid Y4M frame rate {numerator}:{denominator}; numerator and denominator must be nonzero"
    )]
    InvalidFrameRate {
        /// Frame-rate numerator.
        numerator: u32,
        /// Frame-rate denominator.
        denominator: u32,
    },
    /// A frame did not match the stream header format.
    #[error("Y4M stream/frame mismatch: expected {}x{} {}-bit {:?}, got {}x{} {}-bit {:?}",
        .expected.visible_luma_size().width(), .expected.visible_luma_size().height(),
        .expected.bit_depth().bits(), .expected.pixel_format(),
        .actual.visible_luma_size().width(), .actual.visible_luma_size().height(),
        .actual.bit_depth().bits(), .actual.pixel_format())]
    StreamParameterMismatch {
        /// Format committed by the stream header.
        expected: Box<Y4mFrameFormat>,
        /// Format derived from the frame being appended.
        actual: Box<Y4mFrameFormat>,
    },
    /// The caller-provided writer returned an I/O error.
    #[error("Y4M writer I/O error: {source}")]
    Io {
        /// Original I/O error.
        #[from]
        source: io::Error,
    },
}

/// Valid nonzero Y4M frame rate.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mFrameRate {
    numerator: NonZeroU32,
    denominator: NonZeroU32,
}

impl Y4mFrameRate {
    /// Creates a Y4M frame rate.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(numerator: u32, denominator: u32) -> Y4mResult<Self> {
        match (NonZeroU32::new(numerator), NonZeroU32::new(denominator)) {
            (Some(numerator), Some(denominator)) => Ok(Self {
                numerator,
                denominator,
            }),
            _ => Err(Y4mError::InvalidFrameRate {
                numerator,
                denominator,
            }),
        }
    }

    /// Returns the frame-rate numerator.
    pub const fn numerator(self) -> u32 {
        self.numerator.get()
    }

    /// Returns the frame-rate denominator.
    pub const fn denominator(self) -> u32 {
        self.denominator.get()
    }
}

/// Repository-owned Y4M chroma tag.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Y4mChromaTag {
    /// `Cmono`.
    Mono,
    /// `Cmono10`.
    Mono10,
    /// `C420`.
    Yuv420,
    /// `C420p10`.
    Yuv420P10,
    /// `C422`.
    Yuv422,
    /// `C422p10`.
    Yuv422P10,
    /// `C444`.
    Yuv444,
    /// `C444p10`.
    Yuv444P10,
}

impl Y4mChromaTag {
    /// Derives the pinned Y4M chroma tag for an AV2-derived output format.
    pub const fn from_format(bit_depth: BitDepth, pixel_format: PixelFormat) -> Self {
        match (bit_depth, pixel_format) {
            (BitDepth::Eight, PixelFormat::Monochrome) => Self::Mono,
            (BitDepth::Ten, PixelFormat::Monochrome) => Self::Mono10,
            (BitDepth::Eight, PixelFormat::Yuv420) => Self::Yuv420,
            (BitDepth::Ten, PixelFormat::Yuv420) => Self::Yuv420P10,
            (BitDepth::Eight, PixelFormat::Yuv422) => Self::Yuv422,
            (BitDepth::Ten, PixelFormat::Yuv422) => Self::Yuv422P10,
            (BitDepth::Eight, PixelFormat::Yuv444) => Self::Yuv444,
            (BitDepth::Ten, PixelFormat::Yuv444) => Self::Yuv444P10,
        }
    }

    /// Returns the full serialized Y4M `C...` token.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mono => "Cmono",
            Self::Mono10 => "Cmono10",
            Self::Yuv420 => "C420",
            Self::Yuv420P10 => "C420p10",
            Self::Yuv422 => "C422",
            Self::Yuv422P10 => "C422p10",
            Self::Yuv444 => "C444",
            Self::Yuv444P10 => "C444p10",
        }
    }
}

/// Decoded-frame format committed by a Y4M stream header.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mFrameFormat {
    visible_luma_size: PlaneSize,
    bit_depth: BitDepth,
    pixel_format: PixelFormat,
    chroma_tag: Y4mChromaTag,
}

impl Y4mFrameFormat {
    /// Creates a Y4M frame format from visible luma size and decoded format.
    pub const fn new(
        visible_luma_size: PlaneSize,
        bit_depth: BitDepth,
        pixel_format: PixelFormat,
    ) -> Self {
        Self {
            visible_luma_size,
            bit_depth,
            pixel_format,
            chroma_tag: Y4mChromaTag::from_format(bit_depth, pixel_format),
        }
    }

    /// Derives a Y4M frame format from a decoded frame's visible output format.
    pub fn from_frame<T: ReconSample>(frame: &DecodedFrame<T>) -> Self {
        Self::new(
            frame.visible_luma_rect().size(),
            frame.bit_depth(),
            frame.pixel_format(),
        )
    }

    /// Returns the visible luma size written to the Y4M stream header.
    pub const fn visible_luma_size(self) -> PlaneSize {
        self.visible_luma_size
    }
    /// Returns the decoded sample bit depth.
    pub const fn bit_depth(self) -> BitDepth {
        self.bit_depth
    }
    /// Returns the decoded output pixel format.
    pub const fn pixel_format(self) -> PixelFormat {
        self.pixel_format
    }
    /// Returns the pinned Y4M chroma tag.
    pub const fn chroma_tag(self) -> Y4mChromaTag {
        self.chroma_tag
    }
}

/// Y4M stream header metadata.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Y4mStreamHeader {
    frame_format: Y4mFrameFormat,
    frame_rate: Y4mFrameRate,
}

impl Y4mStreamHeader {
    /// Creates stream header metadata from a validated frame format and rate.
    pub const fn new(frame_format: Y4mFrameFormat, frame_rate: Y4mFrameRate) -> Self {
        Self {
            frame_format,
            frame_rate,
        }
    }

    /// Derives stream header metadata from a decoded frame and frame rate.
    pub fn from_frame<T: ReconSample>(frame: &DecodedFrame<T>, frame_rate: Y4mFrameRate) -> Self {
        Self::new(Y4mFrameFormat::from_frame(frame), frame_rate)
    }

    /// Returns the frame format committed by this stream header.
    pub const fn frame_format(self) -> Y4mFrameFormat {
        self.frame_format
    }
    /// Returns the stream frame rate.
    pub const fn frame_rate(self) -> Y4mFrameRate {
        self.frame_rate
    }

    /// Writes the serialized Y4M stream header.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_to<W: Write + ?Sized>(&self, writer: &mut W) -> Y4mResult<()> {
        let size = self.frame_format.visible_luma_size();
        writeln!(
            writer,
            "YUV4MPEG2 W{} H{} F{}:{} Ip A0:0 {}",
            size.width(),
            size.height(),
            self.frame_rate.numerator(),
            self.frame_rate.denominator(),
            self.frame_format.chroma_tag().as_str()
        )?;
        Ok(())
    }
}

/// Y4M per-frame header metadata.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Y4mFrameHeader;

impl Y4mFrameHeader {
    /// Creates the repository-owned empty Y4M frame header.
    pub const fn new() -> Self {
        Self
    }
    /// Returns the serialized Y4M frame header bytes.
    pub const fn as_bytes(self) -> &'static [u8] {
        b"FRAME\n"
    }

    /// Writes the serialized Y4M frame header.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_to<W: Write + ?Sized>(&self, writer: &mut W) -> Y4mResult<()> {
        writer.write_all(self.as_bytes())?;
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
    /// Writes the stream header and creates a Y4M writer.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn new(mut writer: W, stream_header: Y4mStreamHeader) -> Y4mResult<Self> {
        stream_header.write_to(&mut writer)?;
        Ok(Self {
            writer,
            frame_format: stream_header.frame_format(),
            frames_written: 0,
        })
    }

    /// Derives the stream format from `frame`, writes the stream header, and creates a Y4M writer.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn from_frame<T: ReconSample>(
        writer: W,
        frame: &DecodedFrame<T>,
        frame_rate: Y4mFrameRate,
    ) -> Y4mResult<Self> {
        Self::new(writer, Y4mStreamHeader::from_frame(frame, frame_rate))
    }

    /// Returns the number of accepted frames written after the stream header.
    pub const fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Flushes the wrapped writer.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn flush(&mut self) -> Y4mResult<()> {
        self.writer.flush()?;
        Ok(())
    }

    /// Appends one decoded frame to the stream, rejecting format mismatches before writing.
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub fn write_frame<T: ReconSample>(&mut self, frame: &DecodedFrame<T>) -> Y4mResult<()> {
        let actual = Y4mFrameFormat::from_frame(frame);
        let expected = self.frame_format;
        if actual != expected {
            return Err(Y4mError::StreamParameterMismatch {
                expected: Box::new(expected),
                actual: Box::new(actual),
            });
        }
        Y4mFrameHeader::new().write_to(&mut self.writer)?;
        DecodedFrameHashInput::new(frame).write_to(&mut self.writer)?;
        self.frames_written += 1;
        Ok(())
    }

    /// Consumes the Y4M writer and returns the wrapped writer.
    pub fn into_inner(self) -> W {
        self.writer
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
        DecodedFrame::try_new(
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
            .write_frame(f)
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
        let cropped = mono(
            BitDepth::Eight,
            sz(4, 3),
            5,
            rc(1, 1, 2, 2),
            (0u8..15).collect(),
        );
        assert_eq!(
            stream(&cropped),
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
        assert_eq!(
            stream(&odd),
            b"YUV4MPEG2 W3 H3 F24000:1001 Ip A0:0 C420\nFRAME\n\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x14\x15\x16\x17"
        );
        let u16_8 = mono(
            BitDepth::Eight,
            sz(2, 1),
            2,
            rc(0, 0, 2, 1),
            vec![255u16, 255],
        );
        assert_eq!(
            stream(&u16_8),
            b"YUV4MPEG2 W2 H1 F24000:1001 Ip A0:0 Cmono\nFRAME\n\xff\xff"
        );
        let u16_10 = mono(
            BitDepth::Ten,
            sz(3, 1),
            3,
            rc(0, 0, 3, 1),
            vec![1u16, 0x0102, 1023],
        );
        assert_eq!(
            stream(&u16_10),
            b"YUV4MPEG2 W3 H1 F24000:1001 Ip A0:0 Cmono10\nFRAME\n\x01\x00\x02\x01\xff\x03"
        );

        let f1 = mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![3u8, 3]);
        let f2 = mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![4u8, 4]);
        let mut bytes = Vec::new();
        {
            let mut w = Y4mWriter::from_frame(&mut bytes, &f1, fps()).unwrap();
            w.write_frame(&f1).unwrap();
            w.write_frame(&f2).unwrap();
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
            assert!(matches!(
                Y4mFrameRate::new(n, d),
                Err(Y4mError::InvalidFrameRate { numerator, denominator }) if numerator == n && denominator == d
            ));
        }
        let f1 = mono(BitDepth::Eight, sz(2, 1), 2, rc(0, 0, 2, 1), vec![3u8, 3]);
        let mismatch = mono(BitDepth::Eight, sz(2, 2), 2, rc(0, 0, 2, 2), vec![5u8; 4]);
        let mut bytes = Vec::new();
        {
            let mut w = Y4mWriter::from_frame(&mut bytes, &f1, fps()).unwrap();
            w.write_frame(&f1).unwrap();
            assert!(matches!(
                w.write_frame(&mismatch),
                Err(Y4mError::StreamParameterMismatch { expected, actual })
                    if *expected == Y4mFrameFormat::from_frame(&f1)
                        && *actual == Y4mFrameFormat::from_frame(&mismatch)
            ));
        }
        assert_eq!(
            bytes,
            b"YUV4MPEG2 W2 H1 F24000:1001 Ip A0:0 Cmono\nFRAME\n\x03\x03"
        );

        let f = mono(BitDepth::Eight, sz(1, 1), 1, rc(0, 0, 1, 1), vec![5u8]);
        assert!(matches!(
            Y4mWriter::from_frame(FailAt { fail_on: 0, seen_fh: false, bytes: Vec::new() }, &f, fps()),
            Err(Y4mError::Io { source }) if source.kind() == io::ErrorKind::BrokenPipe
        ));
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
            assert!(matches!(
                w.write_frame(&f),
                Err(Y4mError::Io { source }) if source.kind() == io::ErrorKind::BrokenPipe
            ));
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
