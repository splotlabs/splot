// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lossless DPCM of the encoder facade (§ 5.20.5.5, § 5.20.5.6, § 7.14.4).
//!
//! The DPCM of a leaf is a side input, [`IntraTileSyntax::set_leaf_dpcm`],
//! that only a lossless frame reads, and the bodies stay out of line, so the
//! lossy plan and mode writers keep their code and [`IntraModes`] its size.

use crate::symbol_encoder::SymbolSink;
use fearless_simd::{
    Simd, SimdBase as _, SimdInt as _, SimdWiden as _, i32x4, i32x8, u64x2, u64x4,
};
use splot_core::simd::SimdBackend;
use splot_recon::DpcmDirection;

use super::intra::{ChromaMode, IntraModes, Mrl};
use super::{
    EncoderSyntaxError, IntraMode, IntraTileSyntax, LeafBlock, Result, TransformBlock, rule,
    tx_log2,
};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::cdf::block_context::IntraJointMode;
use splot_decode::codec_shared::tile_payload::general_intra_block::{
    DPCM_HORIZONTAL_JOINT_MODE, DPCM_VERTICAL_JOINT_MODE, GeneralIntraBlockModes,
    GeneralIntraChromaBlockMode,
};

/// `use_dpcm_y` and `use_dpcm_uv` of one intra leaf of a lossless frame.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Dpcm {
    /// `use_dpcm_y`: the leaf's `V_PRED` or `H_PRED` luma, without angle
    /// delta, MRL, DIP or palette, codes `dpcm_mode_y` (§ 5.20.5.5).
    pub y: bool,
    /// `use_dpcm_uv`: the leaf's `V_PRED` or `H_PRED` chroma codes
    /// `dpcm_mode_uv` (§ 5.20.5.6).
    pub uv: bool,
}

impl Dpcm {
    /// No DPCM.
    pub const OFF: Self = Self {
        y: false,
        uv: false,
    };
}

const DPCM_MODE: EncoderSyntaxError = EncoderSyntaxError::Unsupported("DPCM mode");

/// The § 7.14.4 direction of the DPCM `mode`: `V_PRED` sums down the columns,
/// `H_PRED` along the rows; `dpcm_mode_y` / `dpcm_mode_uv` is 0 or 1.
fn direction(mode: IntraMode) -> Result<DpcmDirection> {
    match mode {
        IntraMode::Vertical => Ok(DpcmDirection::Vertical),
        IntraMode::Horizontal => Ok(DpcmDirection::Horizontal),
        _ => Err(DPCM_MODE),
    }
}

/// `dpcm_mode_y` / `dpcm_mode_uv` of `direction`.
fn mode_symbol(direction: DpcmDirection) -> u8 {
    u8::from(direction == DpcmDirection::Horizontal)
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn dpcm_sads_simd<S: Simd>(
    simd: S,
    unit: &[i32],
    w: usize,
    h: usize,
    horizontal: bool,
) -> (u64, u64) {
    if w == 4 {
        let zero = i32x4::splat(simd, 0);
        let mut raw_acc = u64x2::splat(simd, 0);
        let mut dpcm_acc = u64x2::splat(simd, 0);
        let mut prev = zero;
        for chunk in unit.as_chunks::<4>().0 {
            let cur = i32x4::load_array_ref(simd, chunk);
            let (rl, rh) = cur.unsigned_abs().widen();
            raw_acc = raw_acc + rl + rh;
            let ref_v = if horizontal {
                zero.slide::<3>(cur)
            } else {
                let p = prev;
                prev = cur;
                p
            };
            let (dl, dh) = (cur - ref_v).unsigned_abs().widen();
            dpcm_acc = dpcm_acc + dl + dh;
        }
        return (raw_acc.reduce_sum(), dpcm_acc.reduce_sum());
    }
    let zero = i32x8::splat(simd, 0);
    let mut raw_acc = u64x4::splat(simd, 0);
    let mut dpcm_acc = u64x4::splat(simd, 0);
    for y in 0..h {
        let row = &unit[y * w..(y + 1) * w];
        let prev_row = if y > 0 {
            &unit[(y - 1) * w..y * w]
        } else {
            row
        };
        let mut prev_chunk = zero;
        for (chunk, pchunk) in row
            .as_chunks::<8>()
            .0
            .iter()
            .zip(prev_row.as_chunks::<8>().0)
        {
            let cur = i32x8::load_array_ref(simd, chunk);
            let (rl, rh) = cur.unsigned_abs().widen();
            raw_acc = raw_acc + rl + rh;
            let ref_v = if horizontal {
                let left = prev_chunk.slide::<7>(cur);
                prev_chunk = cur;
                left
            } else if y > 0 {
                i32x8::load_array_ref(simd, pchunk)
            } else {
                zero
            };
            let (dl, dh) = (cur - ref_v).unsigned_abs().widen();
            dpcm_acc = dpcm_acc + dl + dh;
        }
    }
    (raw_acc.reduce_sum(), dpcm_acc.reduce_sum())
}

fn dpcm_sads(
    backend: SimdBackend,
    unit: &[i32],
    w: usize,
    h: usize,
    horizontal: bool,
) -> (u64, u64) {
    if (w == 4 || (w >= 8 && w.is_multiple_of(8))) && unit.len() >= w * h {
        return crate::kernels::encode_simd!(Some(backend), simd => {
            dpcm_sads_simd(simd, &unit[..w * h], w, h, horizontal)
        });
    }
    let (mut raw_sad, mut dpcm_sad) = (0u64, 0u64);
    for y in 0..h {
        for x in 0..w {
            let cur = unit[y * w + x];
            raw_sad += u64::from(cur.unsigned_abs());
            let prev = if horizontal {
                if x > 0 { unit[y * w + x - 1] } else { 0 }
            } else if y > 0 {
                unit[(y - 1) * w + x]
            } else {
                0
            };
            dpcm_sad += u64::from((cur - prev).unsigned_abs());
        }
    }
    (raw_sad, dpcm_sad)
}

impl IntraTileSyntax {
    /// Whether the leaves code `use_dpcm_y` and `use_dpcm_uv`: every block is lossless.
    #[must_use]
    #[inline]
    pub const fn dpcm_allowed(&self) -> bool {
        self.tools.lossless
    }

    /// Sets the DPCM of the next intra leaf that a lossless frame plans; the
    /// plan takes it, so a later plan without a new call codes no DPCM.
    pub const fn set_leaf_dpcm(&mut self, dpcm: Dpcm) {
        self.next_dpcm = dpcm;
    }

    /// The § 7.14.4 DPCM direction of `tx` of the planned leaf, `None` without DPCM.
    #[must_use]
    #[inline]
    pub const fn dpcm(&self, tx: &TransformBlock) -> Option<DpcmDirection> {
        self.dpcm_leaf[if tx.plane == 0 { 0 } else { 1 }]
    }

    /// Takes the next leaf DPCM for `leaf` with `modes`, checks it against
    /// the syntax, and adds it to the decoder's `block_modes`.
    #[cold]
    #[inline(never)]
    pub(super) fn plan_dpcm(
        &mut self,
        leaf: &LeafBlock,
        modes: IntraModes,
        block_modes: &mut GeneralIntraBlockModes,
    ) -> Result<()> {
        let dpcm = core::mem::take(&mut self.next_dpcm);
        let luma = if dpcm.y {
            if leaf.is_chroma_part()
                || modes.angle_delta != 0
                || modes.mrl != Mrl::OFF
                || modes.dip.is_some()
                || modes.palette.is_some()
            {
                return Err(DPCM_MODE);
            }
            Some(direction(modes.y_mode)?)
        } else {
            None
        };
        let chroma = match modes.uv_mode {
            ChromaMode::Intra(mode) if dpcm.uv && leaf.has_chroma() => Some(direction(mode)?),
            _ if dpcm.uv => return Err(DPCM_MODE),
            _ => None,
        };
        self.dpcm_leaf = [luma, chroma];
        self.apply_dpcm(block_modes)
    }

    /// Adds the DPCM of the planned leaf to its decoder `block_modes`: the
    /// `IntraJointMode` that § 5.20.5.5 sets and the DPCM chroma mode.
    #[cold]
    #[inline(never)]
    pub(super) fn apply_dpcm(&self, block_modes: &mut GeneralIntraBlockModes) -> Result<()> {
        if let Some(luma) = self.dpcm_leaf[0] {
            let joint = match luma {
                DpcmDirection::Vertical => DPCM_VERTICAL_JOINT_MODE,
                DpcmDirection::Horizontal => DPCM_HORIZONTAL_JOINT_MODE,
            };
            block_modes.intra_joint_mode =
                IntraJointMode::try_new(joint).map_err(rule("DPCM joint mode"))?;
            block_modes.use_dpcm_y = 1;
            block_modes.dpcm_mode_y = mode_symbol(luma);
        }
        if let Some(chroma) = self.dpcm_leaf[1] {
            block_modes.chroma = Some(GeneralIntraChromaBlockMode::dpcm(mode_symbol(chroma)));
        }
        Ok(())
    }

    /// `use_dpcm_y` of the planned leaf, and whether it is set.
    #[cold]
    #[inline(never)]
    pub(super) fn write_use_dpcm_y(&mut self, symbols: &mut dyn SymbolSink) -> Result<bool> {
        let dpcm = self.dpcm_leaf[0].is_some();
        self.put(symbols, TileCdfSelector::UseDpcmY, dpcm.into())?;
        Ok(dpcm)
    }

    /// `dpcm_mode_y` of the planned DPCM luma (§ 5.20.5.5).
    #[cold]
    #[inline(never)]
    pub(super) fn write_dpcm_mode_y(&mut self, symbols: &mut dyn SymbolSink) -> Result<()> {
        let direction = self.dpcm_leaf[0].ok_or(DPCM_MODE)?;
        self.put(
            symbols,
            TileCdfSelector::DpcmModeY,
            mode_symbol(direction).into(),
        )
    }

    /// `use_dpcm_uv` and `dpcm_mode_uv` of the planned leaf (§ 5.20.5.6),
    /// and whether it is set.
    #[cold]
    #[inline(never)]
    pub(super) fn write_dpcm_uv(&mut self, symbols: &mut dyn SymbolSink) -> Result<bool> {
        let dpcm = self.dpcm_leaf[1];
        self.put(symbols, TileCdfSelector::UseDpcmUv, dpcm.is_some().into())?;
        if let Some(direction) = dpcm {
            self.put(
                symbols,
                TileCdfSelector::DpcmModeUv,
                mode_symbol(direction).into(),
            )?;
        }
        Ok(dpcm.is_some())
    }

    /// Pre-screens `[Vertical, Horizontal]` DPCM on `4x4` TU-bounded residuals
    /// of `V_PRED` / `H_PRED` plus `UseDpcm` / `DpcmMode` syntax penalty.
    #[cold]
    #[inline(never)]
    pub(crate) fn dpcm_screen_directions(
        &mut self,
        leaf: &LeafBlock,
        luma: bool,
    ) -> Result<[bool; 2]> {
        if !self.dpcm_allowed() || (luma && leaf.is_chroma_part()) || (!luma && !leaf.has_chroma())
        {
            return Ok([false, false]);
        }
        let use_rates = self.symbol_rates::<2>(if luma {
            TileCdfSelector::UseDpcmY
        } else {
            TileCdfSelector::UseDpcmUv
        })?;
        let mode_rates = self.symbol_rates::<2>(if luma {
            TileCdfSelector::DpcmModeY
        } else {
            TileCdfSelector::DpcmModeUv
        })?;
        let base = match leaf.chroma_part_luma() {
            Some((y_mode, angle_delta)) => IntraModes {
                y_mode,
                angle_delta,
                ..IntraModes::DC
            },
            None => IntraModes::DC,
        };
        let mut keep = [false; 2];
        let mut residual = Vec::new();
        for (dir_idx, &mode) in [IntraMode::Vertical, IntraMode::Horizontal]
            .iter()
            .enumerate()
        {
            self.set_leaf_dpcm(Dpcm::OFF);
            let modes = if luma {
                IntraModes {
                    y_mode: mode,
                    ..base
                }
            } else {
                IntraModes {
                    uv_mode: ChromaMode::Intra(mode),
                    ..base
                }
            };
            let blocks = self.plan_leaf(leaf, modes)?;
            let (mut raw_sad, mut dpcm_sad) = (0u64, 0u64);
            for (index, tx) in blocks.iter().enumerate() {
                if (tx.plane == 0) != luma {
                    continue;
                }
                self.predict(index)?;
                self.samples.block_residual(tx, &mut residual)?;
                let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
                let (w, h) = (1usize << log2_w, 1usize << log2_h);
                let unit = &residual[..w * h];
                let (raw, dpcm) = dpcm_sads(self.samples.backend(), unit, w, h, dir_idx != 0);
                raw_sad += raw;
                dpcm_sad += dpcm;
            }
            let extra_bits =
                (use_rates[1].0 + mode_rates[dir_idx].0).saturating_sub(use_rates[0].0);
            let penalty = extra_bits >> crate::rd::Bits::FRAC_BITS;
            keep[dir_idx] = raw_sad > 0 && dpcm_sad.saturating_add(penalty) <= raw_sad;
        }
        Ok(keep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oracle_dpcm_sads(unit: &[i32], w: usize, h: usize, horizontal: bool) -> (u64, u64) {
        let raw_sad: u64 = unit[..w * h]
            .iter()
            .map(|&v| u64::from(v.unsigned_abs()))
            .sum();
        let dpcm_sad: u64 = (0..h)
            .flat_map(|y| {
                (0..w).map(move |x| {
                    let cur = unit[y * w + x];
                    let pred = match (horizontal, x, y) {
                        (true, 1.., _) => unit[y * w + x - 1],
                        (false, _, 1..) => unit[(y - 1) * w + x],
                        _ => 0,
                    };
                    u64::from((cur - pred).unsigned_abs())
                })
            })
            .sum();
        (raw_sad, dpcm_sad)
    }

    #[test]
    fn dpcm_sads_simd_matches_scalar_oracle() {
        let backend = crate::test_simd_backend();
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next_val = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((seed >> 33) % 2047) as i32 - 1023
        };
        for (w, h) in [
            (4, 4),
            (4, 8),
            (8, 4),
            (8, 8),
            (16, 16),
            (32, 32),
            (64, 64),
            (6, 6),
        ] {
            let n = w * h;
            let patterns: [Vec<i32>; 7] = [
                vec![0; n],
                vec![-1023; n],
                vec![1023; n],
                (0..n)
                    .map(|i| {
                        if (i / w + i % w) & 1 == 0 {
                            1023
                        } else {
                            -1023
                        }
                    })
                    .collect(),
                (0..n).map(|i| (i as i32) * 3 - (n as i32)).collect(),
                (0..n)
                    .map(|i| {
                        if i & 1 == 0 {
                            1_000_000_000
                        } else {
                            -1_000_000_000
                        }
                    })
                    .collect(),
                (0..n).map(|_| next_val()).collect(),
            ];
            for buf in &patterns {
                for horizontal in [false, true] {
                    assert_eq!(
                        dpcm_sads(backend, buf, w, h, horizontal),
                        oracle_dpcm_sads(buf, w, h, horizontal),
                        "shape {w}x{h} horizontal={horizontal}"
                    );
                }
            }
        }
    }
}
