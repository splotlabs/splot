// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-local coefficient level and sign grid buffer pooling on [`CoeffLevels`].

use core::cell::Cell;

use splot_decode::codec_shared::tile_payload::coeff_state::{
    LEVEL_GRID_LEN, LEVEL_GRID_PAD, LEVEL_STRIDE, LevelGrid,
};

use super::{CoeffLevels, NonzeroPositions, Result, rule};

const MAX_ADJUSTED_TX_EXTENT: usize = 32;
const MAX_PADDED_COEFF_LEN: usize = LEVEL_STRIDE * (MAX_ADJUSTED_TX_EXTENT + LEVEL_GRID_PAD);
static ZERO_LEVEL_GRID: LevelGrid = [0; LEVEL_GRID_LEN];
static ZERO_QUANT_SIGN: [i8; MAX_PADDED_COEFF_LEN] = [0; MAX_PADDED_COEFF_LEN];

/// The level grid with a length, the sign grid with a length, and the nonzero
/// positions.
pub(super) type CoeffLevelBuffers = (Vec<u8>, usize, Vec<i8>, usize, NonzeroPositions);

std::thread_local! {
    static COEFF_LEVEL_BUFFERS: Cell<Option<CoeffLevelBuffers>> = const { Cell::new(None) };
}

impl Drop for CoeffLevels {
    fn drop(&mut self) {
        if self.level.len() != LEVEL_GRID_LEN {
            return;
        }
        let _ = COEFF_LEVEL_BUFFERS.try_with(|slot| {
            slot.set(Some((
                core::mem::take(&mut self.level),
                self.dirty_len,
                core::mem::take(&mut self.quant_sign),
                self.sign_end,
                core::mem::take(&mut self.nonzero),
            )));
        });
    }
}

impl CoeffLevels {
    #[expect(
        clippy::inline_always,
        reason = "measured: an out-of-line return spills the state through memory"
    )]
    #[inline(always)]
    pub(super) fn take_buffers(height: usize) -> Result<CoeffLevelBuffers> {
        let level_len = LEVEL_STRIDE * (height + LEVEL_GRID_PAD);
        let (mut level, dirty_len, mut quant_sign, sign_end, mut nonzero) =
            COEFF_LEVEL_BUFFERS.with(Cell::take).unwrap_or_default();
        if level.len() == LEVEL_GRID_LEN {
            if let Some(used) = level.get_mut(..dirty_len) {
                used.fill(0);
            }
        } else {
            level.clear();
            level
                .try_reserve_exact(LEVEL_GRID_LEN)
                .map_err(rule("coefficient grid"))?;
            level.resize(LEVEL_GRID_LEN, 0);
        }
        quant_sign.clear();
        nonzero.0 = 0;
        nonzero
            .1
            .resize(MAX_ADJUSTED_TX_EXTENT * MAX_ADJUSTED_TX_EXTENT, 0);
        Ok((level, level_len, quant_sign, sign_end, nonzero))
    }

    #[must_use]
    pub(crate) fn level(&self) -> &LevelGrid {
        self.level.first_chunk().unwrap_or(&ZERO_LEVEL_GRID)
    }

    #[must_use]
    pub(super) fn quant_sign(&self) -> &[i8] {
        if self.quant_sign.is_empty() {
            &ZERO_QUANT_SIGN[..self.level_len]
        } else {
            &self.quant_sign
        }
    }

    pub(super) fn ensure_quant_sign(&mut self) {
        if self.quant_sign.is_empty() {
            let mut buf = core::mem::take(&mut self.quant_sign);
            buf.truncate(self.level_len);
            let dirty = self.sign_end.min(buf.len());
            buf[..dirty].fill(0);
            if buf.len() < self.level_len {
                buf.resize(self.level_len, 0);
            }
            (self.quant_sign, self.sign_end) = (buf, 0);
        }
    }

    pub(super) fn grid_index(&self, row: usize, col: usize, stage: &'static str) -> Result<usize> {
        if row >= self.height || col >= self.width {
            Err(rule(stage)(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "coefficient coordinate out of bounds",
            )))
        } else {
            Ok(row * LEVEL_STRIDE + col)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder_syntax::{EncoderSyntaxError, TxType};

    #[test]
    fn block_state_invariants() {
        let mut blk = CoeffLevels::new(4, 8, TxType::Idtx).unwrap();
        let pad_len = LEVEL_STRIDE * (8 + LEVEL_GRID_PAD);
        assert_eq!(blk.quant_sign(), vec![0; pad_len].as_slice());
        assert!(blk.level().iter().all(|&l| l == 0));
        assert!(blk.quant_sign.is_empty());
        blk.set(2, 1, 7).unwrap();
        blk.set_sign(2, 1, true).unwrap();
        assert_eq!(blk.level()[2 * LEVEL_STRIDE + 1], 7);
        assert_eq!(blk.quant_sign()[2 * LEVEL_STRIDE + 1], -1);
        assert!(!blk.quant_sign.is_empty());

        let mut lg = CoeffLevels::new(32, 32, TxType::DctDct).unwrap();
        lg.set(31, 31, 5).unwrap();
        drop(lg);
        assert!(
            CoeffLevels::new(4, 4, TxType::DctDct)
                .unwrap()
                .level()
                .iter()
                .all(|&l| l == 0)
        );

        let mut fsc = CoeffLevels::new(4, 8, TxType::Idtx).unwrap();
        fsc.quant_sign.reserve(pad_len);
        let ptr = fsc.quant_sign.as_ptr();
        fsc.ensure_quant_sign();
        assert_eq!(fsc.quant_sign.as_ptr(), ptr);
        assert_eq!(fsc.quant_sign, vec![0; pad_len]);

        let mut blk4 = CoeffLevels::new(4, 4, TxType::Idtx).unwrap();
        assert!(matches!(
            CoeffLevels::new(0, 4, TxType::DctDct),
            Err(EncoderSyntaxError::Rule {
                stage: "coefficient scan",
                ..
            })
        ));
        assert!(matches!(
            CoeffLevels::new(33, 4, TxType::DctDct),
            Err(EncoderSyntaxError::Rule {
                stage: "coefficient scan",
                ..
            })
        ));
        assert!(matches!(
            blk4.set(4, 0, 1),
            Err(EncoderSyntaxError::Rule {
                stage: "coefficient grid",
                ..
            })
        ));
        assert!(matches!(
            blk4.set_sign(4, 0, false),
            Err(EncoderSyntaxError::Rule {
                stage: "FSC signs",
                ..
            })
        ));
        assert!(blk4.quant_sign.is_empty());
    }
}
