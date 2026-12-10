// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code)]
#![expect(clippy::unwrap_used)]

mod sha256;

#[allow(
    unused_imports,
    reason = "The integration tests use different fixture oracles."
)]
pub(crate) use sha256::sha256_hex;
use std::io::{self, Read};

use splot_core::obu::ObuHeader;
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_decode::{
    DataProps, DecodeContext, DecodeError, DecodeRuntimeConfig, Decoder, DecoderSettings,
    FrameDelay, Picture, PictureSamples, PlaneId, SendStatus, ThreadCount,
};

pub(crate) struct ChunkedReader<'a> {
    bytes: &'a [u8],
    offset: usize,
    chunk_size: usize,
}

impl<'a> ChunkedReader<'a> {
    pub(crate) const fn new(bytes: &'a [u8], chunk_size: usize) -> Self {
        Self {
            bytes,
            offset: 0,
            chunk_size,
        }
    }
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = &self.bytes[self.offset..];
        if remaining.is_empty() || buf.is_empty() {
            return Ok(0);
        }
        let n = remaining.len().min(buf.len()).min(self.chunk_size);
        buf[..n].copy_from_slice(&remaining[..n]);
        self.offset += n;
        Ok(n)
    }
}

pub(crate) fn context(threads: usize, frame_delay: usize) -> DecodeContext {
    DecodeContext::new(
        DecodeRuntimeConfig::new(ThreadCount::from(threads))
            .with_frame_delay(FrameDelay::from(frame_delay)),
    )
    .unwrap()
}

pub(crate) fn temporal_units(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut reader = TemporalUnitReader::new(bytes);
    let mut out = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        out.push(unit.bytes.to_vec());
    }
    out
}

pub(crate) fn write_obu(writer: &mut BitWriter, header: ObuHeader, payload: &[u8]) {
    write_annexb_obu(writer, &header, payload).unwrap();
}

pub(crate) fn stream_pictures(
    decoder: &mut Decoder,
    bytes: &[u8],
) -> Result<Vec<Picture>, DecodeError> {
    let mut pictures = Vec::new();
    for (idx, unit) in temporal_units(bytes).iter().enumerate() {
        let props = DataProps::default()
            .with_pts(i64::try_from(idx).unwrap())
            .with_user_data(idx as u64);
        loop {
            match decoder.send_data(unit, props)? {
                SendStatus::Accepted => break,
                SendStatus::Full => {
                    while let Some(picture) = decoder.get_picture()? {
                        pictures.push(picture);
                    }
                }
            }
        }
        while let Some(picture) = decoder.get_picture()? {
            pictures.push(picture);
        }
    }
    decoder.drain();
    while let Some(picture) = decoder.get_picture()? {
        pictures.push(picture);
    }
    Ok(pictures)
}

pub(crate) fn stream_decode_with_settings(
    bytes: &[u8],
    settings: &DecoderSettings,
) -> Result<Vec<Picture>, DecodeError> {
    stream_pictures(&mut Decoder::new(*settings)?, bytes)
}

pub(crate) fn append_picture_raw(picture: &Picture, out: &mut Vec<u8>) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        match picture.plane(plane) {
            Some(PictureSamples::Eight(plane)) => {
                for row in plane.visible_rows() {
                    out.extend_from_slice(row);
                }
            }
            Some(PictureSamples::Ten(plane)) => {
                for sample in plane.visible_rows().flatten() {
                    out.extend_from_slice(&sample.to_le_bytes());
                }
            }
            None => {}
        }
    }
}

pub(crate) fn pictures_to_raw(pictures: &[Picture]) -> Vec<u8> {
    let mut out = Vec::new();
    for picture in pictures {
        append_picture_raw(picture, &mut out);
    }
    out
}
