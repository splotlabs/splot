// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Trellis-coded quantization (TCQ): the § 5.20.7.27 state machine, the
//! per-state reconstruction index, and the blocks that use it, all from the
//! decoder's own coefficient passes.

use std::borrow::Cow;

use super::{
    EncoderSyntaxError, IntraTileSyntax, MAX_QUANT_MAGNITUDE, Result, TransformBlock, rule,
};
use splot_decode::codec_shared::tile_payload::coeff_loop::quant_state::{
    CoeffQuantStateAccumulator, CoeffQuantStateConfig, next_tcq_state,
};
use splot_recon::TransformClass;

/// The number of `tcqState` values.
pub const TCQ_STATES: usize = 8;

/// `Tcq_Next_State[state][parity & 1]` (§ 5.20.7.27).
#[must_use]
pub fn tcq_next_state(state: usize, parity: u32) -> usize {
    next_tcq_state(state % TCQ_STATES, parity)
}

/// The quantizer of `state`, `(tcqState >> 1) & 1`: it selects the
/// `coeff_base` rows (§ 8.3.2) and the reconstruction offset of a level.
#[must_use]
pub const fn tcq_quantizer(state: usize) -> usize {
    (state >> 1) & 1
}

/// The reconstruction index the decoder dequantizes for a level of magnitude
/// `quant` coded in `state`: `quant * 2 - q0` for a nonzero level.
///
/// # Errors
/// Returns [`EncoderSyntaxError::Rule`] for a magnitude the decoder rejects.
pub fn tcq_index(state: usize, quant: u32) -> Result<u32> {
    quant_walk()
        .quant_magnitude(0, quant, tcq_quantizer(state) == 1)
        .map_err(rule("TCQ reconstruction index"))
}

/// The `(Level, remainder)` that code the magnitude `coded` of a TCQ level
/// whose `maxLevel` is `max_level` (§ 5.20.7.28).
#[must_use]
#[inline]
pub const fn split_tcq_level(coded: u32, max_level: u32) -> (u32, Option<u32>) {
    let threshold = max_level - 1;
    if coded < threshold {
        return (coded, None);
    }
    let level = threshold + ((coded - threshold) & 1);
    (level, Some((coded - level) >> 1))
}

impl IntraTileSyntax {
    /// Whether the levels of `tx` are TCQ levels (`useTcq` of § 5.20.7.27):
    /// the frame has `allow_tcq` and `tx` is a luma block of class
    /// `TX_CLASS_2D` without FSC. Such a block dequantizes with `dqDenom`
    /// doubled (§ 7.14.4).
    #[must_use]
    pub fn uses_tcq(&self, tx: &TransformBlock) -> bool {
        self.tools.tcq
            && !self.tools.scalar_trial
            && tx.plane == 0
            && splot_recon::tx_class(tx.tx_type as usize) == TransformClass::TwoD
            && !(self.tools.enable_fsc && self.uses_fsc(tx))
    }

    /// Whether the planned leaf transforms with DDT kernels (§ 7.15.4
    /// `get_transform_1d_type`): an inter leaf that is not an IntraBC block,
    /// in a sequence with `enable_inter_ddt`; its ADST and FDST sides of
    /// length 8 or 16 take DDTX and FDDT.
    #[must_use]
    pub fn uses_ddt(&self) -> bool {
        self.tools.enable_inter_ddt && self.leaf_is_inter() && !self.leaf_uses_intrabc()
    }

    /// The § 7.14.4 quantizer-matrix levels of a frame with `using_qmatrix`,
    /// for [`super::recon_params`].
    #[must_use]
    pub const fn quant_matrices(&self) -> Option<splot_recon::QmFrameLevels> {
        self.tools.qm
    }

    /// The § 5.13 user-defined quantizer-matrix planes attached to the frame,
    /// for [`super::recon_params_with_user_qm`].
    #[must_use]
    pub const fn user_quant_matrices(&self) -> Option<&super::EncoderUserQm> {
        self.tools.user_qm.as_ref()
    }

    /// The § 7.14.2 plane quantizer deltas of the frame, for [`super::recon_params`].
    #[must_use]
    pub const fn quantizer_deltas(&self) -> splot_recon::QuantizerDeltas {
        self.tools.deltas
    }

    /// Prices a search trial of a TCQ frame with plain levels: until set back,
    /// no block [`Self::uses_tcq`]. A trial coded so must not reach the bitstream.
    pub const fn set_scalar_trial(&mut self, on: bool) {
        self.tools.scalar_trial = on;
    }

    /// The decoder's `Quant` of row-major coded `levels` of `tx`: the levels
    /// themselves, or their reconstruction indices along the TCQ states of the
    /// scan when [`Self::uses_tcq`].
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for short `levels` or a magnitude the
    /// decoder rejects.
    pub fn decoder_quant<'a>(
        &self,
        tx: &TransformBlock,
        levels: &'a [i32],
    ) -> Result<Cow<'a, [i32]>> {
        if levels.is_empty() || !self.uses_tcq(tx) {
            return Ok(Cow::Borrowed(levels));
        }
        let mut out = Vec::new();
        self.decoder_quant_into(tx, levels, None, &mut out)?;
        Ok(Cow::Owned(out))
    }

    /// [`Self::decoder_quant`] reusing `out` for TCQ blocks and skipping the
    /// end-of-block scan when `known_eob` is provided.
    pub(crate) fn decoder_quant_into<'a>(
        &self,
        tx: &TransformBlock,
        levels: &'a [i32],
        known_eob: Option<usize>,
        out: &'a mut Vec<i32>,
    ) -> Result<&'a [i32]> {
        if levels.is_empty() || !self.uses_tcq(tx) {
            return Ok(levels);
        }
        let scan = super::coefficient_scan(tx)?;
        let eob = match known_eob {
            Some(end) if end <= scan.len() => end,
            _ => super::block_eob(self.backend, tx, levels)?,
        };
        let short = || EncoderSyntaxError::Unsupported("levels shorter than the block");
        out.clear();
        out.extend_from_slice(levels);
        let (mut state, mut magnitudes) = (0, 0);
        for &pos in scan[..eob].iter().rev() {
            let slot = out.get_mut(usize::from(pos)).ok_or_else(short)?;
            let level = *slot;
            let index =
                2 * i64::from(level) - i64::from(level.signum()) * tcq_quantizer(state) as i64;
            *slot = index as i32;
            magnitudes |= index.unsigned_abs();
            state = tcq_next_state(state, level as u32);
        }
        const { assert!(MAX_QUANT_MAGNITUDE.is_power_of_two()) };
        if magnitudes >= u64::from(MAX_QUANT_MAGNITUDE) {
            return Err(EncoderSyntaxError::Unsupported(
                "a TCQ reconstruction index above the largest of the decoder",
            ));
        }
        Ok(out.as_slice())
    }
}

/// The decoder's quant pass of a TCQ block.
const fn quant_walk() -> CoeffQuantStateAccumulator {
    CoeffQuantStateAccumulator::new(CoeffQuantStateConfig {
        is_hidden: false,
        sum_abs1: 0,
        use_tcq: true,
        lossless: false,
    })
}
