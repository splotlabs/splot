// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::write::BitWriter;

#[derive(Clone, Default)]
pub(crate) struct Bits(BitWriter);

impl Bits {
    pub(crate) fn bit(&mut self, bit: u8) -> &mut Self {
        self.0.write_bit(bit & 1).unwrap();
        self
    }
    pub(crate) fn f(&mut self, value: u32, width: u32) -> &mut Self {
        let masked = if width == 32 {
            value
        } else {
            value & ((1u32 << width) - 1)
        };
        self.0.write_bits(masked, width).unwrap();
        self
    }
    pub(crate) fn uvlc(&mut self, value: u32) {
        self.0.write_uvlc(value).unwrap();
    }
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0.into_bytes()
    }
    pub(crate) fn align(&mut self) {
        self.0.align_to_byte();
    }
    pub(crate) fn leb128_byte(&mut self, value: u32) {
        assert!(value < 128, "test helper only encodes single-byte leb128");
        self.0.write_bits(value, 8).unwrap();
    }
    pub(crate) fn pack_padded(bits: &[bool], zero_pad: usize) -> Vec<u8> {
        let mut w = BitWriter::new();
        for &bit in bits {
            w.write_flag(bit).unwrap();
        }
        let mut bytes = w.into_bytes();
        bytes.resize(bytes.len() + zero_pad, 0);
        bytes
    }
    pub(crate) fn ns(&mut self, value: u32, n: u32) {
        self.0.write_ns(value, n).unwrap();
    }
    pub(crate) fn raw(&mut self, s: &str) {
        for b in s.bytes().filter(|b| matches!(b, b'0' | b'1')) {
            self.0.write_bit(b - b'0').unwrap();
        }
    }
    pub(crate) fn su(&mut self, value: i32, width: u32) {
        self.0.write_su(value, width).unwrap();
    }
    pub(crate) fn tu(&mut self, value: u32, mx: u32) {
        self.0.write_tu(value, mx).unwrap();
    }
}

macro_rules! tbits {
    ($b:ident; $($m:ident($($arg:expr),*)),+ $(,)?) => {{ $( $b.$m($($arg),*); )+ }};
}
pub(crate) use tbits;

/// A `BitReader` over `bytes` starting at offset 0.
pub(crate) fn reader_at_zero(bytes: &[u8]) -> splot_core::bitio::BitReader<'_> {
    splot_core::bitio::BitReader::new(bytes, splot_core::span::ByteOffset::new(0))
}

pub(crate) fn bits_bytes(build: impl FnOnce(&mut Bits)) -> Vec<u8> {
    let mut b = Bits::default();
    build(&mut b);
    b.into_bytes()
}
