// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code)]

use splot_recon::{BitDepth, ReconSample};

pub struct FuzzInput<'a> {
    bytes: std::slice::Iter<'a, u8>,
}

impl<'a> FuzzInput<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes: bytes.iter(),
        }
    }

    pub fn byte(&mut self) -> u8 {
        self.bytes.next().copied().unwrap_or(0)
    }

    pub fn word(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    pub fn sample(&mut self, bit_depth: BitDepth) -> u16 {
        self.word() % (bit_depth.max_sample() + 1)
    }
}

pub fn sample_from_input<T: ReconSample>(
    input: &mut FuzzInput<'_>,
    bit_depth: BitDepth,
) -> Option<T> {
    let value = match bit_depth {
        BitDepth::Eight => u16::from(input.byte()),
        BitDepth::Ten => {
            let high = u16::from(input.byte());
            let low = u16::from(input.byte() & 0b0000_0011);
            ((high << 2) | low) & bit_depth.max_sample()
        }
    };
    T::try_from_u16(value).ok()
}
