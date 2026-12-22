// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code, reason = "each test crate uses a part of these helpers")]
#![expect(clippy::unwrap_used, reason = "fails the test")]

mod sha256;

#[allow(
    unused_imports,
    reason = "The integration tests use different fixture oracles."
)]
pub(crate) use sha256::{picture_digest, sha256_hex};
use std::io::{self, Read};

use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::ceil_log2;
use splot_core::headers::sequence::parse_sequence_header;
use splot_core::obu::ObuHeader;
use splot_core::span::ByteOffset;
use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, ObuType, TemporalLayerId};
use splot_core::write::{BitWriter, write_annexb_obu};
use splot_decode::{
    DataProps, DecodeContext, DecodeError, DecodeFrameReport, DecodeOptions, DecodeRuntimeConfig,
    DecodeSourceIssue, Decoder, DecoderSettings, FrameDelay, Picture, PictureFrame, PictureSamples,
    PlaneId, SendStatus, ThreadCount,
};

macro_rules! items { ($($item:item)*) => { $($item)* }; }

items! {
    pub(crate) struct ChunkedReader<'a> { bytes: &'a [u8], pattern: &'a [usize], step: usize }
    impl<'a> ChunkedReader<'a> {
        pub(crate) const fn new(bytes: &'a [u8], pattern: &'a [usize]) -> Self { Self { bytes, pattern, step: 0 } }
    }
    impl Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.bytes.is_empty() || buf.is_empty() { return Ok(0); }
            let lim = buf.len().min(self.pattern[self.step % self.pattern.len()]);
            self.step += 1;
            self.bytes.read(&mut buf[..lim])
        }
    }

    pub(crate) struct Bw(pub BitWriter);
    impl Bw {
        pub(crate) fn new() -> Self { Self(BitWriter::new()) }
        pub(crate) fn u(&mut self, v: u8, n: u32) -> &mut Self { self.0.write_bits_u8(v, n).unwrap(); self }
        pub(crate) fn b(&mut self, v: u32, n: u32) -> &mut Self { self.0.write_bits(v, n).unwrap(); self }
        pub(crate) fn f(&mut self, v: bool) -> &mut Self { self.0.write_flag(v).unwrap(); self }
        pub(crate) fn uv(&mut self, v: u32) -> &mut Self { self.0.write_uvlc(v).unwrap(); self }
        pub(crate) fn bits(&mut self, pairs: &[(u8, u32)]) -> &mut Self { for &(v, n) in pairs { self.u(v, n); } self }
        pub(crate) fn finish(mut self) -> Vec<u8> { self.0.write_trailing_bits(8 - self.0.bit_len() % 8).unwrap(); self.0.into_bytes() }
    }

    pub(crate) fn context(t: usize, d: usize) -> DecodeContext {
        DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(d))).unwrap()
    }
    pub(crate) fn obu_hdr(ty: ObuType, xl: ExtendedLayerId, ext: bool) -> ObuHeader {
        ObuHeader {
            has_header_extension: ext, obu_type: ty, temporal_layer_id: TemporalLayerId::BASE,
            embedded_layer_id: EmbeddedLayerId::BASE, extended_layer_id: xl, header_size_bytes: if ext { 2 } else { 1 },
        }
    }
    pub(crate) fn temporal_units(bytes: &[u8]) -> Vec<Vec<u8>> {
        let (mut rd, mut out) = (TemporalUnitReader::new(bytes), Vec::new());
        while let Some(u) = rd.next_temporal_unit().unwrap() { out.push(u.bytes.to_vec()); }
        out
    }
    pub(crate) fn write_obu(w: &mut BitWriter, h: ObuHeader, p: &[u8]) { write_annexb_obu(w, &h, p).unwrap(); }
    pub(crate) fn push_obu(out: &mut Vec<u8>, h: ObuHeader, p: &[u8]) {
        let mut bw = BitWriter::new();
        write_obu(&mut bw, h, p);
        out.extend_from_slice(&bw.into_bytes());
    }
    pub(crate) fn rewrite_obus(bytes: &[u8], mut f: impl FnMut(&ObuEnvelope<'_>, &mut Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        for obu in parse_annex_b_obus(bytes).unwrap() { f(&obu, &mut out); }
        out
    }
    pub(crate) fn find_obu<'a>(obus: &'a [ObuEnvelope<'a>], ty: ObuType, xl: ExtendedLayerId) -> &'a ObuEnvelope<'a> {
        obus.iter().find(|o| o.header.obu_type == ty && o.header.extended_layer_id == xl).unwrap()
    }
    pub(crate) fn body_bit_len(p: &[u8]) -> usize {
        p.iter().enumerate().rev().find_map(|(i, &b)| (b != 0).then_some(i * 8 + (7 - b.trailing_zeros() as usize))).unwrap_or(0)
    }
    pub(crate) fn copy_tail_and_pad(r: &mut BitReader<'_>, w: &mut BitWriter, total: usize) {
        for _ in r.consumed_bits() as usize..total { w.write_bit(u8::from(r.read_flag().unwrap())).unwrap(); }
        w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
    }
    pub(crate) fn patch_bits(p: &[u8], start: usize, width: usize, val: u32) -> Vec<u8> {
        let mut buf = p.to_vec();
        for i in 0..width {
            let (bit, mask) = (start + i, 1u8 << (7 - ((start + i) % 8)));
            if (val >> (width - 1 - i)) & 1 != 0 { buf[bit / 8] |= mask; } else { buf[bit / 8] &= !mask; }
        }
        buf
    }
    pub(crate) fn report_with(threads: usize, delay: usize, bytes: &[u8], opts: &DecodeOptions) -> Result<DecodeFrameReport<String>, DecodeError> {
        context(threads, delay).decode_frame_report_bytes(bytes, *opts, picture_digest)
    }
    pub(crate) fn report_chunked(threads: usize, delay: usize, bytes: &[u8], chunk: usize, opts: &DecodeOptions) -> Result<DecodeFrameReport<String>, DecodeError> {
        context(threads, delay).decode_frame_report_reader(ChunkedReader::new(bytes, &[chunk]), *opts, picture_digest)
    }
    pub(crate) fn raw_with(threads: usize, delay: usize, bytes: &[u8], opts: &DecodeOptions) -> Result<Vec<u8>, DecodeError> {
        let mut out = Vec::new();
        context(threads, delay).decode_raw_bytes(bytes, *opts, &mut out)?;
        Ok(out)
    }
    pub(crate) fn raw_chunked(threads: usize, delay: usize, bytes: &[u8], chunk: usize, opts: &DecodeOptions) -> Vec<u8> {
        let mut out = Vec::new();
        context(threads, delay).decode_raw_reader(ChunkedReader::new(bytes, &[chunk]), *opts, &mut out).unwrap();
        out
    }
    pub(crate) fn malformed_issue(err: DecodeError) -> DecodeSourceIssue {
        let DecodeError::MalformedSource { issue } = err else { unreachable!("expected MalformedSource, got {err:?}") };
        issue
    }
    pub(crate) fn assert_unsup(err: &DecodeError, reason: &str) {
        assert!(matches!(err, DecodeError::UnsupportedFeature { unsupported: u } if u.reason() == reason), "{err:?}");
    }
    pub(crate) fn assert_rule(err: DecodeError, rule: &str) { assert_eq!(malformed_issue(err).rule_id(), Some(rule)); }
    pub(crate) fn assert_mal_sec(err: DecodeError, sec: &str) { assert_eq!(malformed_issue(err).spec_section(), Some(sec)); }
    pub(crate) fn drain_err(dec: &mut Decoder) -> Option<DecodeError> {
        dec.drain();
        loop { match dec.get_picture() { Ok(Some(_)) => {} Ok(None) => return None, Err(err) => return Some(err) } }
    }
    pub(crate) fn check_chunks_and_threads(fx: &[u8], is_ab: bool, opts: &DecodeOptions, mk_set: impl Fn(usize) -> DecoderSettings) {
        let exp = raw_with(1, 2, fx, opts).unwrap();
        if is_ab { for c in [1usize, 7] { assert_eq!(raw_chunked(1, 2, fx, c, opts), exp); } }
        for t in [1usize, 3, 12] {
            assert_eq!(raw_with(t, 3, fx, opts).unwrap(), exp);
            assert_eq!(pictures_to_raw(&stream_decode_with_settings(fx, &mk_set(t)).unwrap()), exp);
        }
    }
    pub(crate) fn assert_sef_slot_filter(stream: &[u8], tl: u8) {
        let obus = parse_annex_b_obus(stream).unwrap();
        let sp = obus.iter().find(|o| o.header.obu_type == ObuType::SequenceHeader).unwrap().payload;
        let seq = parse_sequence_header(&mut BitReader::new(sp, ByteOffset::new(0))).unwrap();
        let ref_bits = ceil_log2(u32::from(seq.inter.as_ref().map_or(8, |i| i.num_ref_frames)));
        let mut prefix = Vec::new();
        for obu in obus[..=4].iter().chain(core::iter::once(&obus[0])) { push_obu(&mut prefix, obu.header, obu.payload); }
        let (mut acc, mut rej) = (0usize, 0usize);
        for slot in 0..8u32 {
            let mut sef = Bw::new();
            sef.uv(0).uv(u32::from(seq.general.seq_header_id.get())).b(slot, ref_bits).f(true);
            if seq.film_grain_params_present == Some(true) { sef.f(false); }
            let mut hdr = obu_hdr(ObuType::RegularSef, ExtendedLayerId::BASE, false);
            hdr.temporal_layer_id = TemporalLayerId::from_bits(tl);
            let mut cand = prefix.clone();
            push_obu(&mut cand, hdr, &sef.finish());
            let res = report_with(1, 2, &cand, &DecodeOptions::default());
            if matches!(res, Ok(_) | Err(DecodeError::ReferenceState { .. })) { acc += 1; }
            else { assert!(matches!(res, Err(DecodeError::MalformedSource { .. })), "slot {slot}: {res:?}"); rej += 1; }
        }
        assert!(rej > 0 && acc > 0, "acc={acc} rej={rej}");
    }
    pub(crate) fn stream_pictures(dec: &mut Decoder, bytes: &[u8]) -> Result<Vec<Picture>, DecodeError> {
        let mut pics = Vec::new();
        let drain = |d: &mut Decoder, out: &mut Vec<Picture>| -> Result<(), DecodeError> { while let Some(p) = d.get_picture()? { out.push(p); } Ok(()) };
        for (i, unit) in temporal_units(bytes).iter().enumerate() {
            let props = DataProps::default().with_pts(i as i64).with_user_data(i as u64);
            while dec.send_data(unit, props)? == SendStatus::Full { drain(dec, &mut pics)?; }
            drain(dec, &mut pics)?;
        }
        dec.drain();
        drain(dec, &mut pics)?;
        Ok(pics)
    }
    pub(crate) fn stream_decode_with_settings(bytes: &[u8], settings: &DecoderSettings) -> Result<Vec<Picture>, DecodeError> {
        stream_pictures(&mut Decoder::new(*settings)?, bytes)
    }
    pub(crate) fn append_picture_raw(pic: &Picture, out: &mut Vec<u8>) {
        for pl in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            match pic.plane(pl) {
                Some(PictureSamples::Eight(p)) => p.visible_rows().for_each(|r| out.extend_from_slice(r)),
                Some(PictureSamples::Ten(p)) => p.visible_rows().flatten().for_each(|s| out.extend_from_slice(&s.to_le_bytes())),
                None => {}
            }
        }
    }
    pub(crate) fn pictures_to_raw(pics: &[Picture]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in pics { append_picture_raw(p, &mut out); }
        out
    }
}
