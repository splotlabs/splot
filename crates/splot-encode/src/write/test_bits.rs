// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[derive(Clone, Default)]
pub(crate) struct Bits {
    pub(crate) bits: Vec<u8>,
}

impl Bits {
    pub(crate) fn bit(&mut self, bit: u8) -> &mut Self {
        self.bits.push(bit & 1);
        self
    }
    pub(crate) fn f(&mut self, value: u32, width: u32) -> &mut Self {
        for shift in (0..width).rev() {
            self.bit(((value >> shift) & 1) as u8);
        }
        self
    }
    pub(crate) fn uvlc(&mut self, value: u32) {
        let code_num = value + 1;
        let leading_zeros = u32::BITS - 1 - code_num.leading_zeros();
        for _ in 0..leading_zeros {
            self.bit(0);
        }
        self.bit(1);
        if leading_zeros > 0 {
            self.f(code_num - (1 << leading_zeros), leading_zeros);
        }
    }
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for chunk in self.bits.chunks(8) {
            let mut byte = 0u8;
            for (i, bit) in chunk.iter().enumerate() {
                byte |= *bit << (7 - i);
            }
            bytes.push(byte);
        }
        bytes
    }
    pub(crate) fn pack_padded(bits: &[bool], zero_pad: usize) -> Vec<u8> {
        let mut out = Self::default();
        for &bit in bits {
            out.bit(u8::from(bit));
        }
        let mut bytes = out.into_bytes();
        bytes.resize(bytes.len() + zero_pad, 0);
        bytes
    }
    pub(crate) fn ns(&mut self, value: u32, n: u32) {
        let w = u32::BITS - n.leading_zeros();
        let m = (1u32 << w) - n;
        if value < m {
            self.f(value, w - 1);
        } else {
            self.f(value + m, w);
        }
    }
    pub(crate) fn raw(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '0' => {
                    self.bit(0);
                }
                '1' => {
                    self.bit(1);
                }
                _ => {}
            }
        }
    }
    pub(crate) fn su(&mut self, value: i32, width: u32) {
        self.f((value as u32) & ((1u32 << width) - 1), width);
    }
    pub(crate) fn tu(&mut self, value: u32, mx: u32) {
        for _ in 0..value {
            self.bit(1);
        }
        if value < mx {
            self.bit(0);
        }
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
