// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The amount each lookahead block of a frame passes to its references in
//! the temporal model.

/// `out[i] = (intra[i] + received[i]) * kept / max(intra[i], 1)` with
/// `kept = intra[i] - min(intra[i], best[i] + noise)`: the share of a block's
/// cost and of what it received that its best inter prediction, with `noise`
/// added for a coded reference, saves over intra. Sums and products wrap.
/// Each block ends in a 64-bit division, which has no vector form, so the
/// blocks go one at a time.
pub(crate) fn propagate(
    intra: &[u32],
    best: &[u32],
    received: &[u64],
    noise: u32,
    out: &mut [u64],
) {
    for (((out, &intra), &best), &received) in out.iter_mut().zip(intra).zip(best).zip(received) {
        let (intra, best) = (u64::from(intra), u64::from(best));
        let kept = intra - intra.min(best + u64::from(noise));
        *out = intra.wrapping_add(received).wrapping_mul(kept) / intra.max(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_share_scales_cost_and_received() {
        let mut out = [0; 3];
        propagate(&[100, 100, 0], &[40, 100, 0], &[300, 9, 5], 10, &mut out);
        assert_eq!(out, [(100 + 300) * 50 / 100, 0, 0]);
    }
}
