// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Every byte and word prediction entry writes only its rectangle of a canary-filled plane.

use super::super::block::{self, Block, Sink};
use super::super::{NUM_FILTER_TYPES, eight_bit, portable, sixteen_bit};
use crate::StridedMut;
use splot_core::simd::SimdBackend;

const SRC: usize = 320;
const DST: usize = 300;
const AT: [usize; 2] = [7, 3];
const SHAPES: [(usize, usize); 14] = [
    (2, 2),
    (2, 16),
    (4, 2),
    (4, 4),
    (4, 8),
    (8, 4),
    (8, 8),
    (12, 3),
    (16, 16),
    (20, 4),
    (32, 8),
    (48, 6),
    (128, 2),
    (256, 4),
];
const PHASES: [[usize; 2]; 5] = [[0, 0], [8, 8], [1, 15], [5, 0], [0, 11]];

type Entry<P> = (
    &'static str,
    fn(SimdBackend, [&Block<'_, P>; 2], StridedMut<'_, P>),
);

const BYTES: &[Entry<u8>] = &[
    ("put", |be, [b, _], out| eight_bit::put(be, b, out)),
    ("put-portable", |be, [b, _], output| {
        block::portable(be, b, &mut Sink::Put { output }, None);
    }),
    ("put-kernels", |be, [b, _], output| {
        block::kernels(be, b, &mut Sink::Put { output }, None);
    }),
    ("compound", |be, blocks, out| {
        eight_bit::compound(be, blocks, 11, out);
    }),
    ("compound-blocks", |be, blocks, out| {
        block::compound_blocks(be, blocks, (8, 255), out);
    }),
    ("two-pass", |be, blocks, out| {
        block::two_pass(be, blocks, (5, 255), out);
    }),
    #[cfg(target_arch = "x86_64")]
    ("put-avx2", |be, [b, _], out| {
        if let Some(t) = be.avx2_token().filter(|_| eight_bit::avx2::fits(b)) {
            eight_bit::avx2::put(t, b, out);
        }
    }),
    #[cfg(target_arch = "x86_64")]
    ("compound-cell-avx2", |be, blocks, out| {
        if let Some(t) = be.avx2_token().filter(|_| matches!(blocks[0].w, 4 | 8)) {
            eight_bit::avx2::cell::compound(t, blocks, blocks[0].w, 11, out);
        }
    }),
    #[cfg(target_arch = "x86_64")]
    ("compound-fullpel-avx2", |be, blocks, out| {
        if let Some(t) = be.avx2_token() {
            eight_bit::avx2::compound_fullpel(t, blocks, 8, out);
        }
    }),
];

const WORDS: &[Entry<u16>] = &[
    ("put-wide-kernels", |be, [b, _], output| {
        block::kernels(be, b, &mut Sink::PutWide { output, max: 1023 }, None);
    }),
    ("put-wide-portable", |be, [b, _], output| {
        block::portable(be, b, &mut Sink::PutWide { output, max: 1023 }, None);
    }),
    ("compound-blocks", |be, blocks, out| {
        block::compound_blocks(be, blocks, (11, 1023), out);
    }),
    ("compound-cell", |be, blocks, out| {
        sixteen_bit::compound(be, blocks, (8, 1023), out);
    }),
    ("compound-portable", |be, blocks, out| {
        let mut stage = vec![
            0;
            blocks
                .map(block::stage_needed)
                .into_iter()
                .max()
                .unwrap_or(0)
        ];
        portable::compound_u16(be, blocks, 5, 1023, &mut stage, out);
    }),
];

fn check<P: Copy + PartialEq + core::fmt::Debug>(entries: &[Entry<P>], source: &[P], canary: P) {
    let be = crate::test_backend();
    for &(name, run) in entries {
        let mut wrote = false;
        for flt in 0..NUM_FILTER_TYPES {
            for [xp, yp] in PHASES {
                let taps = |ph: usize| block::TAPS[flt][ph].as_ref();
                for (w, h) in SHAPES {
                    let first = Block {
                        source,
                        stride: SRC,
                        origin: 8 + 8 * SRC,
                        w,
                        h,
                        horizontal: taps(xp),
                        vertical: taps(yp),
                    };
                    let second = Block {
                        origin: first.origin + SRC + 3,
                        horizontal: taps(yp),
                        vertical: taps(xp),
                        ..first
                    };
                    let rows = h + 2 * AT[1];
                    let mut plane = vec![canary; DST * rows];
                    let out =
                        StridedMut::new(&mut plane[AT[1] * DST + AT[0]..], DST, w, h).unwrap();
                    run(be, [&first, &second], out);
                    for (at, &sample) in plane.iter().enumerate() {
                        let [x, y] = [at % DST, at / DST];
                        let inside =
                            (AT[0]..AT[0] + w).contains(&x) && (AT[1]..AT[1] + h).contains(&y);
                        assert!(
                            inside || sample == canary,
                            "{name} {w}x{h} filter {flt} phase {xp},{yp} wrote ({x}, {y})"
                        );
                        wrote |= sample != canary;
                    }
                }
            }
        }
        assert!(wrote, "{name} never wrote its rectangle");
    }
}

#[test]
fn prediction_writes_stay_inside_their_rectangle() {
    let bytes: Vec<u8> = (0..SRC * SRC)
        .map(|i| (i * 73 + i / SRC * 29) as u8)
        .collect();
    check(BYTES, &bytes, 0xa5);
    let words: Vec<u16> = bytes.iter().map(|&v| u16::from(v) << 2 | 3).collect();
    check(WORDS, &words, 0xa5a5);
}
