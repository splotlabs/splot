// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::frame::{SourceFrame, SourcePlanes};
use crate::lookahead::Lookahead;

#[derive(Default, Debug, Eq, PartialEq)]
pub(crate) struct Detail {
    samples: u64,
    gradient: u64,
    curvature: u64,
    high: u64,
}

fn sample<T: Copy + Into<i32>>((y, w): (&[T], usize), scale: u32) -> Detail {
    let mut d = Detail::default();
    let h = y.len() / w;
    if w < 3 || h < 3 {
        return d;
    }
    let nx = w.div_ceil(8).min(32);
    let ny = h.div_ceil(8).min(32);
    let coord = |n, bins, len, sub| 1 + (n * 8 + sub) * (len - 2) / (bins * 8);
    for row in 0..ny {
        for col in 0..nx {
            let x = coord(col, nx, w, (row * 3 + col * 5 + 2) % 8);
            let line = coord(row, ny, h, (col * 3 + row * 7 + 4) % 8);
            let i = line * w + x;
            let v: i32 = y[i].into();
            for stride in [1, w] {
                let left: i32 = y[i - stride].into();
                let right: i32 = y[i + stride].into();
                let a = v - left;
                let b = right - v;
                d.gradient += u64::from(a.unsigned_abs() + b.unsigned_abs());
                d.curvature += u64::from((a - b).unsigned_abs());
                d.high += u64::from(a.unsigned_abs().max(b.unsigned_abs()) >= 16 * scale);
                d.samples += 1;
            }
        }
    }
    d
}

impl Detail {
    pub(crate) fn of(frame: &SourceFrame) -> Self {
        match frame.planes() {
            SourcePlanes::Eight([plane, ..]) => sample(plane, 1),
            SourcePlanes::Ten([plane, ..]) => sample(plane, 4),
        }
    }
    pub(crate) fn report(self, pass: u8, display: u64, coded: &SourceFrame) {
        let c = Self::of(coded);
        eprintln!(
            "edge pass={pass} display={display} raw_n={} raw_d={} raw_c={} raw_hi={} scaled_n={} scaled_d={} scaled_c={} scaled_hi={}",
            self.samples,
            self.gradient,
            self.curvature,
            self.high,
            c.samples,
            c.gradient,
            c.curvature,
            c.high
        );
    }
}

pub(crate) fn report(pass: u8, index: u64, primary: u64, look: &Lookahead) {
    let intra = look.intra(index).unwrap_or_default();
    let sum = |x: &[u32]| x.iter().map(|&v| u64::from(v)).sum::<u64>();
    let visibility = look.visibility(index);
    let prev = index.checked_sub(1);
    let pair = [Some(primary), prev].into_iter().flatten().find_map(|r| {
        if r == u64::MAX || r == index {
            return None;
        }
        let blocks = look.cached_motion(index, r)?;
        (blocks.len() == intra.len()).then_some((r, blocks))
    });
    let (reference, blocks) = pair.unwrap_or((u64::MAX, &[]));
    let (mut cost, mut error, mut inter, mut motion, mut best) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for (&i, b) in intra.iter().zip(blocks) {
        cost += u64::from(b.cost);
        error += u64::from(b.error);
        inter += u64::from(b.cost < i);
        motion += u64::from(b.mv != (0, 0));
        best += u64::from(b.cost.min(i));
    }
    eprintln!(
        "cached pass={pass} display={index} reference={reference} n={} intra={} vis_n={} visibility={} pairs={} cost={cost} error={error} inter={inter} motion={motion} best={best}",
        intra.len(),
        sum(intra),
        visibility.len(),
        sum(visibility),
        blocks.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_is_bounded_and_distinguishes_edges_from_curvature() {
        for w in 1..=35 {
            for h in 1..=35 {
                let plane = vec![255u8; w * h];
                let d = sample((&plane, w), 1);
                assert_eq!(d.samples == 0, w < 3 || h < 3);
                assert_eq!(d.gradient + d.curvature + d.high, 0);
            }
        }
        let w = 521;
        let y: Vec<_> = (0..w * 409).map(|i| ((i % w) / 3) as u8).collect();
        let d = sample((&y, w), 1);
        assert_eq!(d.samples, 2048);
        let ramp: Vec<u8> = (0..128).collect();
        let ramp = ramp.repeat(128);
        let d = sample((&ramp, 128), 1);
        assert_eq!((d.gradient, d.curvature, d.high), (d.samples, 0, 0));
        let check: Vec<_> = (0..65 * 65)
            .map(|i| if i % 2 == 0 { 255u8 } else { 0 })
            .collect();
        let a = sample((&check, 65), 1);
        let ten: Vec<_> = check.iter().map(|&v| 4 * u16::from(v)).collect();
        let b = sample((&ten, 65), 4);
        assert_eq!(a.gradient, a.curvature);
        assert_eq!(a.high, a.samples);
        assert_eq!(a.gradient * 4, b.gradient);
        assert_eq!(a.curvature * 4, b.curvature);
        assert_eq!(a.high, b.high);
    }
}
