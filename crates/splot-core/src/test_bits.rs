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
    pub(crate) fn align(&mut self) {
        while !self.bits.len().is_multiple_of(8) {
            self.bit(0);
        }
    }
    pub(crate) fn append(&mut self, other: &Bits) {
        self.bits.extend_from_slice(&other.bits);
    }
    pub(crate) fn bit_len(&self) -> usize {
        self.bits.len()
    }
    pub(crate) fn leb128_byte(&mut self, value: u32) {
        assert!(value < 128, "test helper only encodes single-byte leb128");
        self.f(value, 8);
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
    pub(crate) fn rg(&mut self, value: u32, n: u32) {
        let q = value >> n;
        let remainder = value & ((1 << n) - 1);
        for _ in 0..q {
            self.bit(1);
        }
        self.bit(0);
        self.f(remainder, n);
    }
    pub(crate) fn su(&mut self, value: i32, width: u32) {
        self.f((value as u32) & ((1u32 << width) - 1), width);
    }
    pub(crate) fn svlc(&mut self, value: i32) {
        let uvlc = if value > 0 {
            2 * (value as u32) - 1
        } else {
            2 * (value.unsigned_abs())
        };
        self.uvlc(uvlc);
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
pub(crate) fn reader_at_zero(bytes: &[u8]) -> crate::bitio::BitReader<'_> {
    crate::bitio::BitReader::new(bytes, crate::span::ByteOffset::new(0))
}

pub(crate) fn bits_bytes(build: impl FnOnce(&mut Bits)) -> Vec<u8> {
    let mut b = Bits::default();
    build(&mut b);
    b.into_bytes()
}

pub(crate) fn parse_bits<T>(
    build: impl FnOnce(&mut Bits),
    parse: impl FnOnce(&mut crate::bitio::BitReader<'_>) -> crate::error::Result<T>,
) -> crate::error::Result<T> {
    let bytes = bits_bytes(build);
    parse(&mut reader_at_zero(&bytes))
}
