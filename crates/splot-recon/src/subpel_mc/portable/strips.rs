// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    INTER_ROUND0, NUM_PHASES, NUM_TAPS, SCALE_SUBPEL_BITS, SCALED_TAPS, SUBPEL_FILTERS,
    SUBPEL_MASK, Sink, SubpelPredictParams,
};
use fearless_simd::{Simd, i16x8, i16x16, i16x32, i32x4, i32x16, prelude::*, u8x64, u16x16};

static PAIR_TAPS: [[[i16; 32]; 4]; SUBPEL_FILTERS.len()] = {
    let mut groups = [[[0; 32]; 4]; SUBPEL_FILTERS.len()];
    let mut i = 0;
    while i < SUBPEL_FILTERS.len() * NUM_PHASES * NUM_TAPS {
        let f = i / (NUM_TAPS * NUM_PHASES);
        let phase = i / NUM_TAPS % NUM_PHASES;
        let tap = i % NUM_TAPS;
        groups[f][tap / 2][2 * phase + tap % 2] = SCALED_TAPS[f][phase][tap];
        i += 1;
    }
    groups
};

#[derive(Copy, Clone)]
pub(super) struct Strip<S: Simd> {
    start: usize,
    samples: u8x64<S>,
    weights: [i16x32<S>; 4],
}

impl<S: Simd> Strip<S> {
    #[inline(always)]
    fn pair(simd: S, rows: &[&[i16]; 8], row: usize, col: usize, weight: i16x32<S>) -> i32x16<S> {
        let read = |r: usize| i16x16::from_slice(simd, &rows[r][col..col + 16]);
        let (a, b) = (read(row), read(row + 1));
        let samples = simd
            .zip_low_i16x16(a, b)
            .combine(simd.zip_high_i16x16(a, b));
        simd.pairwise_dot_product_i16x32(samples, weight)
    }
    #[inline(always)]
    pub(super) fn plan<const STRIPS: usize>(
        simd: S,
        params: &SubpelPredictParams,
        w: usize,
    ) -> [Self; STRIPS] {
        let taps = PAIR_TAPS[params.interp.pass_index(w as u32) as usize]
            .map(|a| i16x32::load_array(simd, a));
        let fraction = params.start_x & ((1 << SCALE_SUBPEL_BITS) - 1);
        let offsets =
            i32x16::load_array(simd, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15])
                * params.step_x;
        let mut plan = [Self {
            start: 0,
            samples: u8x64::splat(simd, 0),
            weights: [i16x32::splat(simd, 0); 4],
        }; STRIPS];
        for (i, group) in plan.iter_mut().take(w.div_ceil(16)).enumerate() {
            let at = fraction + (16 * i).min(w - 16) as i32 * params.step_x;
            let col = at >> SCALE_SUBPEL_BITS;
            let p = offsets + at;
            let index = |v: i32x16<S>| (v * 0x0101_0101 + 0x0302_0100).bitcast::<u8x64<S>>();
            let samples = index(((p >> SCALE_SUBPEL_BITS) - col) << 1);
            let phase = index(((p >> 6) & SUBPEL_MASK) << 2);
            *group = Self {
                start: col as usize,
                samples,
                weights: taps.map(|t| simd.swizzle_dyn_i16x32(t, phase)),
            };
        }
        plan
    }
    #[inline(always)]
    pub(super) fn horizontal(&self, simd: S, line: &[i16], slot: &mut [i16]) {
        let Some(samples) = line.get(self.start..self.start + 38) else {
            return;
        };
        let pair = |i: usize| {
            let lanes = i16x32::from_slice(simd, &samples[i * 2..i * 2 + 32]);
            simd.pairwise_dot_product_i16x32(
                simd.swizzle_dyn_i16x32(lanes, self.samples),
                self.weights[i],
            )
        };
        let sums =
            (pair(0) + pair(1) + pair(2) + pair(3) + (1 << (INTER_ROUND0 - 1))) >> INTER_ROUND0;
        simd.split_i16x32(sums.narrow(sums)).0.store_slice(slot);
    }
    #[inline(always)]
    pub(super) fn vertical(
        simd: S,
        stage: &[i16],
        sink: &mut Sink<'_>,
        (row, w, base): (usize, usize, usize),
        taps: &[i16; 8],
    ) {
        let round1 = super::super::INTER_ROUND1_NON_COMPOUND;
        let weights = i16x8::load_array_ref(simd, taps)
            .bitcast::<i32x4<S>>()
            .to_array()
            .map(|pair| i32x16::splat(simd, pair).bitcast::<i16x32<S>>());
        let window = &stage[base * w..(base + 8) * w];
        let lines = splot_core::simd::lanes_from_fn(
            #[inline(always)]
            |i| {
                let off = i * w;
                &window[off..off + w]
            },
        );
        for col in (0..w).step_by(16).map(|p| p.min(w - 16)) {
            let sum = if *taps == [0, 0, 0, 128, 0, 0, 0, 0] {
                let (lo, hi) = i16x16::from_slice(simd, &lines[3][col..col + 16]).widen();
                lo.combine(hi) << 7
            } else {
                (Self::pair(simd, &lines, 0, col, weights[0])
                    + Self::pair(simd, &lines, 2, col, weights[1]))
                    + (Self::pair(simd, &lines, 4, col, weights[2])
                        + Self::pair(simd, &lines, 6, col, weights[3]))
            };
            let trim = |m| {
                let (lo, hi) =
                    simd.split_i32x16(((sum + (1 << (round1 - 1))) >> round1).clamp(0, m));
                lo.narrow(hi).bitcast::<u16x16<S>>()
            };
            match sink {
                Sink::Put { output, stride } => {
                    let words = trim(255);
                    if let Some(slot) = output
                        .get_mut(row * *stride + col..)
                        .and_then(<[_]>::first_chunk_mut::<16>)
                    {
                        simd.split_u8x32(words.narrow(words)).0.store_array(slot);
                    }
                }
                Sink::PutWide {
                    output,
                    stride,
                    max,
                } => {
                    if let Some(slot) = output
                        .get_mut(row * *stride + col..)
                        .and_then(<[_]>::first_chunk_mut::<16>)
                    {
                        trim(i32::from(*max)).store_array(slot);
                    }
                }
                _ => return,
            }
        }
    }
}
