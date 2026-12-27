// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming YUV4MPEG2 (Y4M) reader. The container is not AV2 syntax.

use std::io::{self, Read};

use splot_recon::PixelFormat;

use crate::config::Config;
use crate::content::{ChromaSamplePosition, ContentDescription};
use crate::frame::SourceFrame;

/// Longest accepted stream or frame header line, in bytes.
const MAX_HEADER_LEN: usize = 4096;

/// Layout of a stream without a colourspace tag: 4:2:0, no siting stated.
const UNSTATED_COLORSPACE: &str = "420";

/// Errors of the Y4M reader.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Y4mError {
    /// Reading the input failed.
    #[error("Y4M read failed: {0}")]
    Io(#[from] io::Error),
    /// The stream does not start with `YUV4MPEG2 `.
    #[error("input is not a YUV4MPEG2 stream")]
    BadSignature,
    /// A header line has no newline within the length limit.
    #[error("Y4M header line is longer than {MAX_HEADER_LEN} bytes or unterminated")]
    HeaderTooLong,
    /// A required stream tag is absent.
    #[error("Y4M stream header has no {0} tag")]
    MissingTag(char),
    /// A tag value cannot be parsed.
    #[error("Y4M tag {tag} has invalid value {value:?}")]
    InvalidTag {
        /// Tag letter.
        tag: char,
        /// Raw value.
        value: String,
    },
    /// The colourspace is not supported.
    #[error("Y4M colourspace {0:?} is not supported")]
    UnsupportedColorspace(String),
    /// A frame does not start with `FRAME`.
    #[error("Y4M frame {0} does not start with FRAME")]
    BadFrameHeader(u64),
    /// The input ended inside a frame.
    #[error("Y4M frame {frame} is truncated: expected {expected} bytes, got {actual}")]
    Truncated {
        /// Zero-based frame number.
        frame: u64,
        /// Bytes expected.
        expected: usize,
        /// Bytes read.
        actual: usize,
    },
}

/// Sample range stated by an `XCOLORRANGE=` tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Y4mColorRange {
    /// `XCOLORRANGE=LIMITED`.
    Limited,
    /// `XCOLORRANGE=FULL`.
    Full,
}

/// 4:2:0 chroma siting stated by the `C` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Y4mChromaSiting {
    /// `420jpeg`.
    Jpeg,
    /// `420mpeg2`.
    Mpeg2,
    /// `420paldv`.
    PalDv,
}

/// Parsed Y4M stream header. A field never claims what the stream did not
/// state: it holds the format's own unknown value, or `None` where the format
/// has none. [`Y4mReader::tags`] gives every tag as written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Y4mHeader {
    /// Luma width.
    pub width: u32,
    /// Luma height.
    pub height: u32,
    /// Frame rate as `(numerator, denominator)`. `(0, 0)` is unknown.
    pub frame_rate: (u32, u32),
    /// Pixel aspect ratio as `(numerator, denominator)`; `(0, 0)` is unknown.
    pub aspect: (u32, u32),
    /// Interlacing tag: `p`, or `?` for unknown or absent.
    pub interlace: char,
    /// Chroma layout.
    pub format: PixelFormat,
    /// Bits per sample, `8..=16`. Samples above 8 bits are 2-byte little endian.
    pub bit_depth: u8,
    /// Sample range; `None` when absent or not recognised.
    pub color_range: Option<Y4mColorRange>,
    /// Chroma siting; `None` when the colourspace value does not name one.
    pub chroma_siting: Option<Y4mChromaSiting>,
}

impl Y4mHeader {
    /// What the header declares about the samples: the sample aspect ratio,
    /// the range and the chroma sample position. `420jpeg` gives no position:
    /// writers also use it for an unknown siting.
    #[must_use]
    pub fn content_description(&self) -> ContentDescription {
        ContentDescription {
            full_range: self.color_range == Some(Y4mColorRange::Full),
            chroma_sample_position: match self.chroma_siting {
                Some(Y4mChromaSiting::Mpeg2) => Some(ChromaSamplePosition::Left),
                Some(Y4mChromaSiting::PalDv) => Some(ChromaSamplePosition::TopLeft),
                Some(Y4mChromaSiting::Jpeg) | None => None,
            },
            sample_aspect_ratio: Some(self.aspect).filter(|&(w, h)| w != 0 && h != 0),
            ..ContentDescription::default()
        }
    }

    /// Y, U and V plane sizes as `(width, height)`; chroma is `(0, 0)` for monochrome.
    #[must_use]
    pub fn plane_sizes(&self) -> [(usize, usize); 3] {
        let luma = (self.width as usize, self.height as usize);
        if self.format.is_monochrome() {
            return [luma, (0, 0), (0, 0)];
        }
        let sub_x = usize::from(self.format.subsampling_x());
        let sub_y = usize::from(self.format.subsampling_y());
        let chroma = ((luma.0 + sub_x) >> sub_x, (luma.1 + sub_y) >> sub_y);
        [luma, chroma, chroma]
    }

    fn bytes_per_sample(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    pub(crate) fn frame_bytes(&self) -> usize {
        let samples: usize = self.plane_sizes().iter().map(|(w, h)| w * h).sum();
        samples * self.bytes_per_sample()
    }
}

/// Reads Y4M frames from any [`Read`]. Wrap unbuffered sources in a
/// [`std::io::BufReader`]; headers are read one byte at a time.
#[derive(Debug)]
pub struct Y4mReader<R> {
    reader: R,
    header: Y4mHeader,
    backend: Option<splot_core::simd::SimdBackend>,
    tags: String,
    frames_read: u64,
    buffer: Vec<u8>,
}

impl<R: Read> Y4mReader<R> {
    /// Reads the stream header and requires a positive frame rate.
    ///
    /// # Errors
    /// Returns a [`Y4mError`] for I/O failures and malformed or unsupported headers.
    pub fn new(reader: R) -> Result<Self, Y4mError> {
        Self::open(reader, false)
    }

    /// Reads the stream header for sample access when timing is optional.
    ///
    /// If the `F` tag is absent or `F0:0`, the header reports an unknown rate `(0, 0)`.
    ///
    /// # Errors
    /// Returns a [`Y4mError`] for I/O failures and malformed or unsupported headers.
    /// A frame rate with only one zero component is malformed.
    pub fn new_for_samples(reader: R) -> Result<Self, Y4mError> {
        Self::open(reader, true)
    }

    fn open(mut reader: R, allow_unknown_rate: bool) -> Result<Self, Y4mError> {
        let line = read_line(&mut reader)?.ok_or(Y4mError::BadSignature)?;
        let line = String::from_utf8(line).map_err(|_| Y4mError::BadSignature)?;
        let tags = line
            .strip_prefix("YUV4MPEG2 ")
            .ok_or(Y4mError::BadSignature)?;
        let header = parse_stream_header(tags, allow_unknown_rate)?;
        Ok(Self {
            reader,
            header,
            backend: SourceFrame::input_backend(),
            tags: tags.to_owned(),
            frames_read: 0,
            buffer: Vec::new(),
        })
    }

    /// The stream header.
    #[must_use]
    pub fn header(&self) -> &Y4mHeader {
        &self.header
    }

    /// Every stream header tag as `(letter, value)`, in stream order and as
    /// written: repeated tags, extension (`X`) tags and unknown letters included.
    pub fn tags(&self) -> impl Iterator<Item = (char, &str)> {
        split_tags(&self.tags)
    }

    /// The number of frames in a stream of `stream_bytes` bytes when no frame header has a tag.
    pub(crate) fn frames_in(&self, stream_bytes: u64) -> u64 {
        let header = "YUV4MPEG2 \n".len() + self.tags.len();
        let frame = "FRAME\n".len() + self.header.frame_bytes();
        stream_bytes.saturating_sub(header as u64) / frame as u64
    }

    /// Reads the next frame as Y, U and V planes of `u16` samples, packed with
    /// stride equal to width. Chroma planes are empty for monochrome. Returns
    /// `None` at the end of the stream.
    ///
    /// # Errors
    /// Returns a [`Y4mError`] for I/O failures, a malformed frame header, or a
    /// truncated frame.
    pub fn read_frame(&mut self) -> Result<Option<[Vec<u16>; 3]>, Y4mError> {
        let wide = self.header.bytes_per_sample() == 2;
        let planes = self.read_planes()?;
        Ok(planes.map(|planes| {
            planes.map(|bytes| {
                if wide {
                    words(bytes)
                } else {
                    bytes.iter().map(|&sample| u16::from(sample)).collect()
                }
            })
        }))
    }

    /// Reads the next frame for an encoder of `config`, which has the size,
    /// chroma format and bit depth of the stream. Returns `None` at the end of
    /// the stream.
    pub(crate) fn read_source(
        &mut self,
        config: &Config,
        pts: u64,
    ) -> Result<Option<crate::Result<SourceFrame>>, Y4mError> {
        let header = self.header;
        let backend = self.backend;
        let planes = self.read_planes()?;
        Ok(planes.map(|planes| {
            if header.bytes_per_sample() == 2 {
                return SourceFrame::new_with_backend(backend, config, pts, planes.map(words));
            }
            let sizes = header.plane_sizes();
            SourceFrame::from_u8(config, pts, [0, 1, 2].map(|p| (planes[p], sizes[p].0)))
        }))
    }

    /// The bytes of the Y, U and V planes of the next frame.
    fn read_planes(&mut self) -> Result<Option<[&[u8]; 3]>, Y4mError> {
        let Some(line) = read_line(&mut self.reader)? else {
            return Ok(None);
        };
        if line != b"FRAME" && !line.starts_with(b"FRAME ") {
            return Err(Y4mError::BadFrameHeader(self.frames_read));
        }
        let bytes_per_sample = self.header.bytes_per_sample();
        let sizes = self.header.plane_sizes();
        let expected = self.header.frame_bytes();
        self.buffer.clear();
        // Grows with the data actually read, so a lying header cannot force a huge allocation.
        (&mut self.reader)
            .take(expected as u64)
            .read_to_end(&mut self.buffer)?;
        if self.buffer.len() != expected {
            return Err(Y4mError::Truncated {
                frame: self.frames_read,
                expected,
                actual: self.buffer.len(),
            });
        }
        self.frames_read += 1;

        let mut rest = self.buffer.as_slice();
        Ok(Some(sizes.map(|(width, height)| {
            let (plane, tail) = rest.split_at(width * height * bytes_per_sample);
            rest = tail;
            plane
        })))
    }
}

/// The little-endian 16-bit samples of `bytes`.
fn words(bytes: &[u8]) -> Vec<u16> {
    let pairs = bytes.as_chunks().0.iter();
    pairs.map(|&pair| u16::from_le_bytes(pair)).collect()
}

/// Reads one `\n`-terminated line without the newline. Returns `None` at a
/// clean end of input.
fn read_line(reader: &mut impl Read) -> Result<Option<Vec<u8>>, Y4mError> {
    let mut line = Vec::new();
    let mut byte = [0_u8];
    loop {
        if reader.read(&mut byte)? == 0 {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(Y4mError::HeaderTooLong)
            };
        }
        if byte[0] == b'\n' {
            return Ok(Some(line));
        }
        if line.len() == MAX_HEADER_LEN {
            return Err(Y4mError::HeaderTooLong);
        }
        line.push(byte[0]);
    }
}

/// Splits the tags of a stream header line into `(letter, value)` pairs.
fn split_tags(tags: &str) -> impl Iterator<Item = (char, &str)> {
    tags.split(' ').filter_map(|token| {
        let mut chars = token.chars();
        Some((chars.next()?, chars.as_str()))
    })
}

/// Parses the tags of a stream header line. A repeated tag replaces the earlier one.
fn parse_stream_header(tags: &str, allow_unknown_rate: bool) -> Result<Y4mHeader, Y4mError> {
    let (mut width, mut height, mut frame_rate) = (None, None, None);
    let mut aspect = (0, 0);
    let mut interlace = '?';
    let (mut colorspace, mut extended, mut color_range) = (None, None, None);
    for (tag, value) in split_tags(tags) {
        let invalid = || Y4mError::InvalidTag {
            tag,
            value: value.to_owned(),
        };
        match tag {
            'W' => width = Some(parse_dimension(value).ok_or_else(invalid)?),
            'H' => height = Some(parse_dimension(value).ok_or_else(invalid)?),
            'F' => {
                frame_rate = match parse_ratio(value) {
                    Some((0, 0)) if allow_unknown_rate => Some((0, 0)),
                    Some((num, den)) if num != 0 && den != 0 => Some((num, den)),
                    _ => return Err(invalid()),
                };
            }
            'A' => aspect = parse_ratio(value).ok_or_else(invalid)?,
            'I' => {
                interlace = match value {
                    "p" => 'p',
                    "?" => '?',
                    _ => return Err(invalid()),
                };
            }
            'C' => colorspace = Some(value),
            'X' => {
                if let Some(subsampling) = value.strip_prefix("YSCSS=") {
                    extended = Some(subsampling);
                } else if let Some(range) = value.strip_prefix("COLORRANGE=") {
                    color_range = parse_color_range(range);
                }
            }
            _ => {}
        }
    }
    let width = width.ok_or(Y4mError::MissingTag('W'))?;
    let height = height.ok_or(Y4mError::MissingTag('H'))?;
    let frame_rate = match frame_rate {
        Some(rate) => rate,
        None if allow_unknown_rate => (0, 0),
        None => return Err(Y4mError::MissingTag('F')),
    };
    let colorspace = colorspace.or(extended).unwrap_or(UNSTATED_COLORSPACE);
    let (format, bit_depth, chroma_siting) = parse_colorspace(colorspace)
        .ok_or_else(|| Y4mError::UnsupportedColorspace(colorspace.to_owned()))?;
    Ok(Y4mHeader {
        width,
        height,
        frame_rate,
        aspect,
        interlace,
        format,
        bit_depth,
        color_range,
        chroma_siting,
    })
}

fn parse_color_range(value: &str) -> Option<Y4mColorRange> {
    if value.eq_ignore_ascii_case("FULL") {
        Some(Y4mColorRange::Full)
    } else if value.eq_ignore_ascii_case("LIMITED") {
        Some(Y4mColorRange::Limited)
    } else {
        None
    }
}

fn parse_dimension(value: &str) -> Option<u32> {
    value
        .parse()
        .ok()
        .filter(|&value| (1..=crate::config::MAX_FRAME_DIMENSION).contains(&value))
}

fn parse_ratio(value: &str) -> Option<(u32, u32)> {
    let (numerator, denominator) = value.split_once(':')?;
    Some((numerator.parse().ok()?, denominator.parse().ok()?))
}

/// Maps a `C` (or `XYSCSS=`) colourspace value to a layout, bit depth and siting.
fn parse_colorspace(value: &str) -> Option<(PixelFormat, u8, Option<Y4mChromaSiting>)> {
    let value = value.to_ascii_lowercase();
    let (format, depth) = if let Some(depth) = value.strip_prefix("mono") {
        (PixelFormat::Monochrome, depth)
    } else {
        let (layout, depth) = value.split_at_checked(3)?;
        let format = match layout {
            "420" => PixelFormat::Yuv420,
            "422" => PixelFormat::Yuv422,
            "444" => PixelFormat::Yuv444,
            _ => return None,
        };
        (format, depth)
    };
    let siting = match (format, depth) {
        (PixelFormat::Yuv420, "jpeg") => Some(Y4mChromaSiting::Jpeg),
        (PixelFormat::Yuv420, "mpeg2") => Some(Y4mChromaSiting::Mpeg2),
        (PixelFormat::Yuv420, "paldv") => Some(Y4mChromaSiting::PalDv),
        _ => None,
    };
    let bit_depth = match (format, depth) {
        _ if depth.is_empty() || siting.is_some() => 8,
        (PixelFormat::Monochrome, _) => depth.parse().ok()?,
        _ => depth.strip_prefix('p')?.parse().ok()?,
    };
    (8..=16)
        .contains(&bit_depth)
        .then_some((format, bit_depth, siting))
}

#[cfg(test)]
mod tests {
    use splot_recon::BitDepth;

    use super::*;

    fn read(input: &[u8]) -> Result<Y4mReader<&[u8]>, Y4mError> {
        Y4mReader::new(input)
    }

    #[test]
    fn parses_tags_and_8_bit_frames() -> Result<(), Y4mError> {
        let mut input = b"YUV4MPEG2 W3 H2 F25:1 Ip A1:1 C420mpeg2 XCOLORRANGE=FULL\n".to_vec();
        input.extend_from_slice(b"FRAME\n");
        input.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        input.extend_from_slice(b"FRAME Ixyz\n");
        input.extend_from_slice(&[0; 10]);
        let mut reader = read(&input)?;
        let untagged = (input.len() - " Ixyz".len()) as u64;
        assert_eq!(
            [untagged, untagged - 1, 0].map(|bytes| reader.frames_in(bytes)),
            [2, 1, 0]
        );
        let header = *reader.header();
        assert_eq!((header.width, header.height), (3, 2));
        assert_eq!((header.frame_rate, header.aspect), ((25, 1), (1, 1)));
        assert_eq!((header.format, header.bit_depth), (PixelFormat::Yuv420, 8));
        assert_eq!(header.interlace, 'p');
        assert_eq!(header.color_range, Some(Y4mColorRange::Full));
        assert_eq!(header.chroma_siting, Some(Y4mChromaSiting::Mpeg2));
        let content = header.content_description();
        assert!(content.full_range);
        assert_eq!(
            content.chroma_sample_position,
            Some(ChromaSamplePosition::Left)
        );
        assert_eq!(content.sample_aspect_ratio, Some((1, 1)));
        let plain = *read(b"YUV4MPEG2 W2 H2 F1:1 A0:0 C420jpeg\n")?.header();
        assert_eq!(plain.content_description(), ContentDescription::default());
        let frame = reader.read_frame()?;
        assert_eq!(
            frame,
            Some([vec![1, 2, 3, 4, 5, 6], vec![7, 8], vec![9, 10]])
        );
        assert!(reader.read_frame()?.is_some());
        assert_eq!(reader.read_frame()?, None);
        Ok(())
    }

    #[test]
    fn parses_high_bit_depth_little_endian() -> Result<(), Y4mError> {
        let mut input = b"YUV4MPEG2 W1 H1 F30000:1001 XYSCSS=444P10\nFRAME\n".to_vec();
        input.extend_from_slice(&[0xff, 0x03, 0x00, 0x02, 0x01, 0x00]);
        let mut reader = read(&input)?;
        assert_eq!(reader.header().format, PixelFormat::Yuv444);
        assert_eq!(reader.header().bit_depth, 10);
        assert_eq!(reader.read_frame()?, Some([vec![1023], vec![512], vec![1]]));
        Ok(())
    }

    #[test]
    fn source_frames_have_the_samples_of_the_stream() -> Result<(), Box<dyn std::error::Error>> {
        for (tag, chroma, bit_depth) in [
            ("420jpeg", PixelFormat::Yuv420, BitDepth::Eight),
            ("422", PixelFormat::Yuv422, BitDepth::Eight),
            ("mono", PixelFormat::Monochrome, BitDepth::Eight),
            ("444p10", PixelFormat::Yuv444, BitDepth::Ten),
        ] {
            let mut input = format!("YUV4MPEG2 W5 H3 F1:1 C{tag}\n").into_bytes();
            let frame_bytes = read(&input)?.header().frame_bytes();
            input.extend_from_slice(b"FRAME\n");
            input.extend((0..frame_bytes).map(|i| match bit_depth {
                BitDepth::Eight => (i * 37) as u8,
                BitDepth::Ten => [(i * 5) as u8, 3][i % 2],
            }));
            let mut config = Config::new(5, 3);
            (config.chroma, config.bit_depth) = (chroma, bit_depth);
            let planes = read(&input)?.read_frame()?.ok_or("no frame")?;
            let mut reader = read(&input)?;
            let frame = reader.read_source(&config, 7)?.ok_or("no frame")??;
            assert_eq!(frame, SourceFrame::new(&config, 7, planes)?, "{tag}");
            assert!(reader.read_source(&config, 8)?.is_none(), "{tag}");
        }
        Ok(())
    }

    #[test]
    fn maps_every_colourspace_tag() {
        use Y4mChromaSiting::{Jpeg, Mpeg2, PalDv};
        for (tag, siting) in [("420jpeg", Jpeg), ("420MPEG2", Mpeg2), ("420paldv", PalDv)] {
            let expected = Some((PixelFormat::Yuv420, 8, Some(siting)));
            assert_eq!(parse_colorspace(tag), expected, "{tag}");
        }
        let cases = [
            ("420", PixelFormat::Yuv420, 8),
            ("420p10", PixelFormat::Yuv420, 10),
            ("422", PixelFormat::Yuv422, 8),
            ("422p10", PixelFormat::Yuv422, 10),
            ("444", PixelFormat::Yuv444, 8),
            ("444p10", PixelFormat::Yuv444, 10),
            ("444p16", PixelFormat::Yuv444, 16),
            ("mono", PixelFormat::Monochrome, 8),
            ("mono12", PixelFormat::Monochrome, 12),
        ];
        for (tag, format, depth) in cases {
            assert_eq!(parse_colorspace(tag), Some((format, depth, None)), "{tag}");
        }
        for tag in [
            "411", "444alpha", "420p7", "420p17", "422jpeg", "444mpeg2", "422p", "",
        ] {
            assert_eq!(parse_colorspace(tag), None, "{tag}");
        }
    }

    /// 4:2:2 halves the chroma width only; 4:4:4 keeps full-size chroma.
    #[test]
    fn reads_422_and_444_frames() -> Result<(), Y4mError> {
        let mut input = b"YUV4MPEG2 W3 H2 F25:1 C422\nFRAME\n".to_vec();
        input.extend(1..=14);
        let mut reader = read(&input)?;
        assert_eq!(reader.header().plane_sizes(), [(3, 2), (2, 2), (2, 2)]);
        let planes = [(1..=6).collect(), (7..=10).collect(), (11..=14).collect()];
        assert_eq!(reader.read_frame()?, Some(planes));
        assert_eq!(reader.read_frame()?, None);

        let mut input = b"YUV4MPEG2 W2 H1 F25:1 C444p10\nFRAME\n".to_vec();
        input.extend([1, 0, 2, 0, 3, 0, 4, 0, 0xff, 0x03, 6, 0]);
        let mut reader = read(&input)?;
        assert_eq!(
            (reader.header().format, reader.header().bit_depth),
            (PixelFormat::Yuv444, 10)
        );
        assert_eq!(
            reader.read_frame()?,
            Some([vec![1, 2], vec![3, 4], vec![1023, 6]])
        );

        let mut reader = read(b"YUV4MPEG2 W3 H2 F25:1 C422p10\nFRAME\n\x01")?;
        assert!(matches!(
            reader.read_frame(),
            Err(Y4mError::Truncated {
                frame: 0,
                expected: 28,
                actual: 1
            })
        ));
        Ok(())
    }

    /// What the stream does not state stays unknown, and no tag is dropped.
    #[test]
    fn keeps_unstated_values_unknown_and_every_tag() -> Result<(), Y4mError> {
        let reader = read(b"YUV4MPEG2 W2 H2 F1:1\n")?;
        let header = reader.header();
        assert_eq!((header.interlace, header.aspect), ('?', (0, 0)));
        assert_eq!((header.color_range, header.chroma_siting), (None, None));
        assert_eq!((header.format, header.bit_depth), (PixelFormat::Yuv420, 8));

        let reader = read(
            b"YUV4MPEG2 W2 H2  F1:1 Ip I? XCOLORRANGE=FULL Zq XCOLORRANGE=limited XFOO=1 X\n",
        )?;
        assert_eq!(reader.header().interlace, '?');
        assert_eq!(reader.header().color_range, Some(Y4mColorRange::Limited));
        let tags: Vec<_> = reader.tags().collect();
        let expected = [
            ('W', "2"),
            ('H', "2"),
            ('F', "1:1"),
            ('I', "p"),
            ('I', "?"),
            ('X', "COLORRANGE=FULL"),
            ('Z', "q"),
            ('X', "COLORRANGE=limited"),
            ('X', "FOO=1"),
            ('X', ""),
        ];
        assert_eq!(tags, expected);

        let reader = read(b"YUV4MPEG2 W2 H2 F1:1 XCOLORRANGE=FULL XCOLORRANGE=wide\n")?;
        assert_eq!(reader.header().color_range, None);
        Ok(())
    }

    #[test]
    fn sample_reader_accepts_unknown_rates_and_preserves_exact_positive_rates()
    -> Result<(), Y4mError> {
        for (tag, rate) in [
            ("", (0, 0)),
            (" F0:0", (0, 0)),
            (" F60000:2002", (60_000, 2002)),
        ] {
            let mut input = format!("YUV4MPEG2 W2 H2 Ip C420jpeg{tag}\nFRAME\n").into_bytes();
            input.extend([16, 17, 18, 19, 127, 129]);
            let mut reader = Y4mReader::new_for_samples(input.as_slice())?;
            assert_eq!(reader.header().frame_rate, rate);
            let declared = reader
                .tags()
                .find_map(|(name, value)| (name == 'F').then_some(value));
            assert_eq!(declared, tag.strip_prefix(" F"));
            assert_eq!(
                reader.read_frame()?,
                Some([vec![16, 17, 18, 19], vec![127], vec![129]])
            );
            assert_eq!(reader.read_frame()?, None);
        }
        Ok(())
    }

    #[test]
    fn sample_reader_refuses_mixed_zero_and_malformed_rates() {
        for rate in ["24:0", "0:24", "24", "a:1", "0:0:0", "4294967296:1"] {
            let header = format!("YUV4MPEG2 W2 H2 F{rate} Ip C420jpeg\n");
            assert!(matches!(
                Y4mReader::new_for_samples(header.as_bytes()),
                Err(Y4mError::InvalidTag { tag: 'F', value }) if value == rate
            ));
        }
    }

    #[test]
    fn rejects_malformed_input() {
        let cases: [(&[u8], &str); 7] = [
            (b"YUV4MPEG W2 H2 F1:1\n", "not a YUV4MPEG2"),
            (b"YUV4MPEG2 H2 F1:1\n", "no W tag"),
            (b"YUV4MPEG2 W0 H2 F1:1\n", "tag W"),
            (b"YUV4MPEG2 W2 H2 F0:1\n", "tag F"),
            (b"YUV4MPEG2 W2 H2 F1:1 Ix\n", "tag I"),
            (b"YUV4MPEG2 W2 H2 F1:1 C411\n", "colourspace \"411\""),
            (b"YUV4MPEG2 W2 H2 F1:1", "unterminated"),
        ];
        for (input, expected) in cases {
            let message = read(input).err().map(|error| error.to_string());
            assert!(
                message.as_deref().is_some_and(|m| m.contains(expected)),
                "{expected}: {message:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_and_truncated_frames() -> Result<(), Y4mError> {
        let mut reader = read(b"YUV4MPEG2 W2 H2 F1:1\nFRAMX\n")?;
        assert!(matches!(
            reader.read_frame(),
            Err(Y4mError::BadFrameHeader(0))
        ));
        let mut reader = read(b"YUV4MPEG2 W2 H2 F1:1\nFRAME\n\x01\x02")?;
        assert!(matches!(
            reader.read_frame(),
            Err(Y4mError::Truncated {
                frame: 0,
                expected: 6,
                actual: 2
            })
        ));
        Ok(())
    }

    /// Reads the AVM sample clips when they exist locally; CI skips them.
    #[test]
    fn reads_local_park_joy_clips() -> Result<(), Y4mError> {
        let Some(home) = std::env::var_os("HOME") else {
            return Ok(());
        };
        let dir = std::path::Path::new(&home).join("Devel/avm/build");
        for (name, depth, chroma) in [
            ("park_joy_90p_8_420.y4m", 8, 80 * 45),
            ("park_joy_90p_10_420.y4m", 10, 80 * 45),
            ("park_joy_90p_8_422.y4m", 8, 80 * 90),
            ("park_joy_90p_10_422.y4m", 10, 80 * 90),
            ("park_joy_90p_8_444.y4m", 8, 160 * 90),
            ("park_joy_90p_10_444.y4m", 10, 160 * 90),
        ] {
            let Ok(file) = std::fs::File::open(dir.join(name)) else {
                continue;
            };
            let mut reader = Y4mReader::new(io::BufReader::new(file))?;
            assert_eq!(reader.header().bit_depth, depth);
            assert_eq!((reader.header().width, reader.header().height), (160, 90));
            let mut frames = 0;
            while let Some([y, u, v]) = reader.read_frame()? {
                assert_eq!((y.len(), u.len(), v.len()), (160 * 90, chroma, chroma));
                assert!(y.iter().all(|&s| s < 1 << depth));
                frames += 1;
            }
            assert!(frames > 0, "{name}");
        }
        Ok(())
    }
}
