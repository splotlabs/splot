// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Canonical high-level syntax (HLS) state machines shared by `splot-decode` and `splot-validate`.

pub mod ancillary;
pub mod cmvs;
pub mod lcr;
pub mod msdo;
pub mod ops;

/// Computes a stable 64-bit FNV-1a fingerprint over an OBU payload.
#[must_use]
pub const fn payload_fingerprint(payload: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    let mut i = 0;
    while i < payload.len() {
        hash ^= payload[i] as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
        i += 1;
    }
    hash
}
