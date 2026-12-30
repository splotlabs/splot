// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Private rate-control contract separating objective, buffer constraint,
//! stream extent, and available evidence behind [`super::RateController`].

use splot_recon::BitDepth;

use crate::config::{Config, RateControlMode};
use crate::error::{Error, Result};

use super::{Cbr, ConstantQp, Crf, MAX_BUFFER_MS, RateController, Vbr};

/// What the built-in rate controller optimizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateGoal {
    /// Fixed quantizer index (`0` codes lossless).
    FixedQp { qp: u16 },
    /// Constant visual quality at the depth-adjusted `crf` scale.
    Quality { crf: u8 },
    /// Long-run average bitrate target.
    Average { bitrate_kbps: u32 },
    /// Steady bitrate tracking constrained by a decoder buffer.
    Track { bitrate_kbps: u32 },
}

impl RateGoal {
    pub(crate) const fn from_mode(mode: RateControlMode) -> Self {
        match mode {
            RateControlMode::ConstantQp { qp } => Self::FixedQp { qp },
            RateControlMode::Crf { crf } | RateControlMode::CappedCrf { crf, .. } => {
                Self::Quality { crf }
            }
            RateControlMode::Vbr { bitrate_kbps } => Self::Average { bitrate_kbps },
            RateControlMode::Cbr { bitrate_kbps, .. } => Self::Track { bitrate_kbps },
        }
    }

    pub(crate) const fn has_target_bitrate(self) -> bool {
        matches!(self, Self::Average { .. } | Self::Track { .. })
    }

    pub(crate) const fn bitrate_kbps(self) -> Option<u32> {
        match self {
            Self::Average { bitrate_kbps, .. } | Self::Track { bitrate_kbps, .. } => {
                Some(bitrate_kbps)
            }
            Self::FixedQp { .. } | Self::Quality { .. } => None,
        }
    }
}

/// Optional leaky-bucket decoder buffer limit and explicit padding policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BufferConstraint {
    pub(crate) bitrate_kbps: u32,
    pub(crate) buffer_ms: u32,
    pub(crate) initial_ms: u32,
    pub(crate) capacity_bits: u64,
    pub(crate) initial_bits: u64,
    pub(crate) padding: bool,
}

impl BufferConstraint {
    pub(crate) const fn from_config(config: &Config) -> Option<Self> {
        let (bitrate_kbps, buffer_ms, initial_ms, padding) = match config.rate_control {
            RateControlMode::CappedCrf {
                max_bitrate_kbps,
                buffer_ms,
                initial_ms,
                ..
            } => (max_bitrate_kbps, buffer_ms, initial_ms, false),
            RateControlMode::Cbr {
                bitrate_kbps,
                buffer_ms,
                initial_ms,
            } => (bitrate_kbps, buffer_ms, initial_ms, config.cbr_padding),
            RateControlMode::ConstantQp { .. }
            | RateControlMode::Crf { .. }
            | RateControlMode::Vbr { .. } => return None,
        };
        Some(Self {
            bitrate_kbps,
            buffer_ms,
            initial_ms,
            capacity_bits: bitrate_kbps as u64 * buffer_ms as u64,
            initial_bits: bitrate_kbps as u64 * initial_ms as u64,
            padding,
        })
    }
}

/// What the encoder knows about the total stream length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamExtent {
    /// Open-ended stream with no length signal.
    Unknown,
    /// Caller ceiling or non-verified frame count hint.
    Hint(u64),
    /// Verified frame count from a seekable source.
    Verified(u64),
    /// Input has flushed and all remaining frames are known.
    Drained(u64),
}

impl StreamExtent {
    pub(crate) const fn from_config_hint(hint: Option<u64>) -> Self {
        match hint {
            Some(frames) => Self::Hint(frames),
            None => Self::Unknown,
        }
    }

    /// Verified total frame count when the extent is exact (`Verified` or `Drained`).
    pub(crate) const fn verified_total(self) -> Option<u64> {
        match self {
            Self::Verified(frames) | Self::Drained(frames) => Some(frames),
            Self::Unknown | Self::Hint(_) => None,
        }
    }

    /// Advisory or verified frame count for progress display and key-group clamping.
    pub(crate) const fn legacy_hint(self) -> Option<u64> {
        match self {
            Self::Unknown => None,
            Self::Hint(frames) | Self::Verified(frames) | Self::Drained(frames) => Some(frames),
        }
    }
}

/// First-pass summary available to rate planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateEvidence {
    pub(crate) has_differential_first_pass: bool,
}

impl RateEvidence {
    pub(crate) fn from_config(config: &Config) -> Self {
        let has_differential_first_pass = config
            .first_pass
            .split_first()
            .is_some_and(|(&first, rest)| rest.iter().any(|&bits| bits != first));
        Self {
            has_differential_first_pass,
        }
    }
}

/// Internal rate-control contract derived from [`Config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateRequest {
    pub(crate) goal: RateGoal,
    pub(crate) buffer: Option<BufferConstraint>,
    pub(crate) extent: StreamExtent,
    pub(crate) evidence: RateEvidence,
    pub(crate) frame_rate: (u32, u32),
    pub(crate) bit_depth: BitDepth,
    pub(crate) custom_controller: bool,
}

impl RateRequest {
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            goal: RateGoal::from_mode(config.rate_control),
            buffer: BufferConstraint::from_config(config),
            extent: StreamExtent::from_config_hint(config.frame_count_hint),
            evidence: RateEvidence::from_config(config),
            frame_rate: config.frame_rate,
            bit_depth: config.bit_depth,
            custom_controller: false,
        }
    }

    pub(crate) const fn with_custom_controller(mut self, custom_controller: bool) -> Self {
        self.custom_controller = custom_controller;
        self
    }

    pub(crate) const fn has_target_bitrate(&self) -> bool {
        self.goal.has_target_bitrate()
    }

    pub(crate) const fn has_unbounded_quality_goal(&self) -> bool {
        matches!(
            self.goal,
            RateGoal::FixedQp { .. } | RateGoal::Quality { .. }
        ) && self.buffer.is_none()
    }

    pub(crate) const fn is_unconstrained_quality(&self) -> bool {
        !self.custom_controller && self.has_unbounded_quality_goal()
    }

    pub(crate) fn max_bitrate_kbps(&self) -> Option<u32> {
        self.goal
            .bitrate_kbps()
            .or_else(|| self.buffer.map(|b| b.bitrate_kbps))
    }

    pub(crate) fn buffer_mini_gop_size(&self) -> u8 {
        let Some(buffer) = self.buffer else {
            return u8::MAX;
        };
        let (numerator, denominator) = self.frame_rate;
        let frames =
            u64::from(buffer.buffer_ms) * u64::from(numerator) / (1000 * u64::from(denominator));
        1 << frames.clamp(1, 128).ilog2()
    }

    pub(crate) fn build_controller(
        &self,
        first_pass: &[u64],
    ) -> Result<Box<dyn RateController + Send>> {
        Ok(match (self.goal, self.buffer) {
            (RateGoal::FixedQp { qp }, _) => Box::new(ConstantQp { qp }),
            (RateGoal::Quality { crf }, None) => Box::new(Crf { crf }),
            (RateGoal::Quality { crf }, Some(buffer)) => {
                let cbr = Cbr::new(
                    buffer.bitrate_kbps,
                    (buffer.buffer_ms, buffer.initial_ms),
                    self.frame_rate,
                )?;
                Box::new(cbr.capped(Crf { crf }.base_qindex(self.bit_depth)))
            }
            (RateGoal::Average { bitrate_kbps, .. }, _) => {
                let vbr = Vbr::new(bitrate_kbps, self.frame_rate)?;
                if self.evidence.has_differential_first_pass {
                    Box::new(vbr.with_first_pass(first_pass))
                } else {
                    Box::new(vbr)
                }
            }
            (RateGoal::Track { bitrate_kbps, .. }, Some(buffer)) => Box::new(Cbr::new(
                bitrate_kbps,
                (buffer.buffer_ms, buffer.initial_ms),
                self.frame_rate,
            )?),
            (RateGoal::Track { .. }, None) => {
                return Err(Error::InvalidBitrate {
                    what: "buffer_ms",
                    value: 0,
                    max: MAX_BUFFER_MS,
                });
            }
        })
    }
}
