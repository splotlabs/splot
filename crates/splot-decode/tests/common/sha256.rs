// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::fmt::Write as _;

pub(crate) fn picture_digest(frame: super::PictureFrame<'_>) -> String {
    let backend = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).unwrap();
    let mut bytes = Vec::new();
    frame.for_each_visible_byte_chunk(backend, |chunk| bytes.extend_from_slice(chunk));
    sha256_hex(&bytes)
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4, 0xab1c_5ed5,
        0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe, 0x9bdc_06a7, 0xc19b_f174,
        0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f, 0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da,
        0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7, 0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967,
        0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc, 0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85,
        0xa2bf_e8a1, 0xa81a_664b, 0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070,
        0x19a4_c116, 0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
        0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7, 0xc671_78f2,
    ];
    #[rustfmt::skip]
    let mut state = [
        0x6a09_e667u32, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab, 0x5be0_cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    msg.resize((msg.len() + 8).next_multiple_of(64) - 8, 0);
    msg.extend_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut words = [0u32; 64];
        for idx in 0..16 {
            words[idx] = u32::from_be_bytes(chunk[idx * 4..idx * 4 + 4].try_into().unwrap());
        }
        for idx in 16..64 {
            let s0 = words[idx - 15].rotate_right(7)
                ^ words[idx - 15].rotate_right(18)
                ^ (words[idx - 15] >> 3);
            let s1 = words[idx - 2].rotate_right(17)
                ^ words[idx - 2].rotate_right(19)
                ^ (words[idx - 2] >> 10);
            words[idx] = words[idx - 16]
                .wrapping_add(s0)
                .wrapping_add(words[idx - 7])
                .wrapping_add(s1);
        }
        let [
            mut r0,
            mut r1,
            mut r2,
            mut r3,
            mut r4,
            mut r5,
            mut r6,
            mut r7,
        ] = state;
        for idx in 0..64 {
            let s1 = r4.rotate_right(6) ^ r4.rotate_right(11) ^ r4.rotate_right(25);
            let t1 = r7
                .wrapping_add(s1)
                .wrapping_add((r4 & r5) ^ ((!r4) & r6))
                .wrapping_add(K[idx])
                .wrapping_add(words[idx]);
            let s0 = r0.rotate_right(2) ^ r0.rotate_right(13) ^ r0.rotate_right(22);
            let t2 = s0.wrapping_add((r0 & r1) ^ (r0 & r2) ^ (r1 & r2));
            (r7, r6, r5, r4, r3, r2, r1, r0) = (
                r6,
                r5,
                r4,
                r3.wrapping_add(t1),
                r2,
                r1,
                r0,
                t1.wrapping_add(t2),
            );
        }
        for (slot, delta) in state.iter_mut().zip([r0, r1, r2, r3, r4, r5, r6, r7]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in state {
        write!(out, "{word:08x}").unwrap();
    }
    out
}
