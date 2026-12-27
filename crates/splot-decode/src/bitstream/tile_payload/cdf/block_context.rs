// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 8.3.2 block-symbol CDF context derivation.

use splot_recon::IntraSmoothMode;

pub(crate) const NON_DIRECTIONAL_MODES_COUNT: usize = 5;
pub const MODE_INDEX_COUNT: u8 = 8;
#[cfg(test)]
const MODE_OFFSET_COUNT: u8 = 6;
const DIRECTIONAL_MODES_COUNT: usize = 56;
const MAX_ANGLE_DELTA: i8 = 3;
const INTRA_JOINT_MODE_COUNT: usize = NON_DIRECTIONAL_MODES_COUNT + DIRECTIONAL_MODES_COUNT;
const TXB_SKIP_CONTEXTS: usize = 10;

pub_enums! {
    /// An intra prediction mode (§ 6.19.5.5 `YMode` or non-CFL `UVMode`).
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[repr(u8)]
    pub enum IntraYMode {
        Dc = 0, Vertical = 1, Horizontal = 2, D45 = 3, D135 = 4, D113 = 5, D157 = 6,
        D203 = 7, D67 = 8, Smooth = 9, SmoothVertical = 10, SmoothHorizontal = 11, Paeth = 12,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum IntraYModeClass {
        Dc, Directional { base_angle: u16 }, Smooth(IntraSmoothMode), Paeth,
    }
    /// An AV2 chroma intra mode outside of chroma-from-luma prediction.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum SupportedChromaMode {
        Dc, Smooth, D135Follow, D113Follow, D157Follow, VerticalFollow, Vertical,
        HorizontalFollow, Horizontal, D45Follow, D67Follow, D45, D67, D135, D113,
        D203Follow, D203, D157, Paeth, SmoothVertical, SmoothHorizontal,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
    pub enum IntraModeStateError {
        #[error("general intra mode index {value} exceeds the 0..=60 domain")] InvalidModeIndex { value: usize },
        #[error("general intra joint mode {value} exceeds the 0..=60 domain")] InvalidJointMode { value: usize },
        #[error("general intra MRL index {value} exceeds the 0..=3 domain")] InvalidMrlIndex { value: u8 },
        #[error("general intra secondary MRL selector {value} exceeds the 0..=1 domain")] InvalidMrlSecondary { value: u8 },
        #[error("general intra MRL state is missing its secondary selector")] MissingMrlSecondary,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum MrlIndex { One = 1, Two = 2, Three = 3 }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum MrlSelection { Disabled, Primary(MrlIndex), Secondary(MrlIndex) }
}

impl IntraYMode {
    crate_getters! {
        /// Whether the mode is directional (§ 5.20.7.31 `is_directional_mode`).
        #[must_use] pub const fn is_directional(self) -> bool => matches!(self.class(), IntraYModeClass::Directional { .. });
        const fn max_delta(self) -> i8 => MAX_ANGLE_DELTA * self.is_directional() as i8;
        pub(crate) const fn mode_to_angle(self) -> Option<u16> => match self.class() { IntraYModeClass::Directional { base_angle } => Some(base_angle), _ => None };
        /// Whether the mode is Paeth.
        #[must_use] pub const fn is_paeth(self) -> bool => matches!(self, Self::Paeth);
        pub(crate) const fn is_smooth(self) -> bool => matches!(self.class(), IntraYModeClass::Smooth(_));
        pub(crate) const fn value(self) -> usize => self as usize;
        pub(crate) const fn class(self) -> IntraYModeClass => match self {
            Self::Dc => IntraYModeClass::Dc,
            Self::Vertical => IntraYModeClass::Directional { base_angle: 90 },
            Self::Horizontal => IntraYModeClass::Directional { base_angle: 180 },
            Self::D45 => IntraYModeClass::Directional { base_angle: 45 },
            Self::D135 => IntraYModeClass::Directional { base_angle: 135 },
            Self::D113 => IntraYModeClass::Directional { base_angle: 113 },
            Self::D157 => IntraYModeClass::Directional { base_angle: 157 },
            Self::D203 => IntraYModeClass::Directional { base_angle: 203 },
            Self::D67 => IntraYModeClass::Directional { base_angle: 67 },
            Self::Smooth => IntraYModeClass::Smooth(IntraSmoothMode::Smooth),
            Self::SmoothVertical => IntraYModeClass::Smooth(IntraSmoothMode::SmoothVertical),
            Self::SmoothHorizontal => IntraYModeClass::Smooth(IntraSmoothMode::SmoothHorizontal),
            Self::Paeth => IntraYModeClass::Paeth,
        };
    }
}

impl SupportedChromaMode {
    crate_getters! {
        pub(crate) const fn directional_base_angle(self) -> Option<i32> => match self {
            Self::VerticalFollow | Self::Vertical => Some(90),
            Self::HorizontalFollow | Self::Horizontal => Some(180),
            Self::D45Follow | Self::D45 => Some(45),
            Self::D135Follow | Self::D135 => Some(135),
            Self::D113Follow | Self::D113 => Some(113),
            Self::D157Follow | Self::D157 => Some(157),
            Self::D203Follow | Self::D203 => Some(203),
            Self::D67Follow | Self::D67 => Some(67),
            _ => None,
        };
        pub(crate) const fn is_smooth(self) -> bool => matches!(self, Self::Smooth | Self::SmoothVertical | Self::SmoothHorizontal);
    }
}

#[rustfmt::skip]
const DEFAULT_MODE_LIST_UV: [(IntraYMode, SupportedChromaMode, SupportedChromaMode); 13] = {
    use IntraYMode as Y;
    use SupportedChromaMode as C;
    [
        (Y::Dc, C::Dc, C::Dc), (Y::Smooth, C::Smooth, C::Smooth), (Y::SmoothVertical, C::SmoothVertical, C::SmoothVertical),
        (Y::SmoothHorizontal, C::SmoothHorizontal, C::SmoothHorizontal), (Y::Paeth, C::Paeth, C::Paeth),
        (Y::Vertical, C::Vertical, C::VerticalFollow), (Y::Horizontal, C::Horizontal, C::HorizontalFollow),
        (Y::D45, C::D45, C::D45Follow), (Y::D135, C::D135, C::D135Follow), (Y::D67, C::D67, C::D67Follow),
        (Y::D113, C::D113, C::D113Follow), (Y::D157, C::D157, C::D157Follow), (Y::D203, C::D203, C::D203Follow),
    ]
};

#[derive(Clone, Copy)]
struct ChromaEntry {
    by_symbol: (u8, SupportedChromaMode),
    by_mode: (u8, SupportedChromaMode),
}
const UV_ORDERS: [[ChromaEntry; 13]; 13] = {
    let dc = (0, SupportedChromaMode::Dc);
    let empty = ChromaEntry {
        by_symbol: dc,
        by_mode: dc,
    };
    let (mut rows, mut i) = ([[empty; 13]; 13], 0);
    while i < rows.len() {
        let y = DEFAULT_MODE_LIST_UV[i].0;
        let (mut symbol, mut j) = (y.is_directional() as usize, 0);
        while j < DEFAULT_MODE_LIST_UV.len() {
            let (uv, explicit, inherited) = DEFAULT_MODE_LIST_UV[j];
            let follow = y.is_directional() && y.value() == uv.value();
            let pos = if follow { 0 } else { symbol };
            let pred = if follow { inherited } else { explicit };
            rows[y.value()][pos].by_symbol = (uv as u8, pred);
            rows[y.value()][uv.value()].by_mode = (pos as u8, pred);
            symbol += (!follow) as usize;
            j += 1;
        }
        i += 1;
    }
    rows
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ModeIndex(u8);
impl ModeIndex {
    crate_getters! {
        pub fn try_new(value: usize) -> Result<Self, IntraModeStateError> => (value < INTRA_JOINT_MODE_COUNT).then_some(Self(value as u8)).ok_or(IntraModeStateError::InvalidModeIndex { value });
        pub const fn value(self) -> usize => self.0 as usize;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntraJointMode(u8);
impl IntraJointMode {
    pub(crate) const DC: Self = Self(0);
    crate_getters! {
        pub fn try_new(value: usize) -> Result<Self, IntraModeStateError> => (value < INTRA_JOINT_MODE_COUNT).then_some(Self(value as u8)).ok_or(IntraModeStateError::InvalidJointMode { value });
        /// Position of this mode in the neighbour-dependent syntax order.
        pub fn y_mode_index(self, neighbours: [Self; 2], w: usize, h: usize) -> usize => y_order::<true>(self.value(), neighbours, (w, h));
        pub(crate) const fn value(self) -> usize => self.0 as usize;
        pub(crate) const fn is_directional(self) -> bool => self.value() >= NON_DIRECTIONAL_MODES_COUNT;
    }

    /// Joint mode before neighbour prioritisation.
    pub fn from_y_mode(mode: IntraYMode, delta: i8) -> Option<Self> {
        let base = Y_MODES.0[mode.value()];
        (delta.unsigned_abs() <= mode.max_delta() as u8)
            .then_some(Self(base.wrapping_add_signed(delta)))
    }
}

impl MrlSelection {
    pub fn from_symbols(index: u8, secondary: Option<u8>) -> Result<Self, IntraModeStateError> {
        let idx = match index {
            0 => return Ok(Self::Disabled),
            1 => MrlIndex::One,
            2 => MrlIndex::Two,
            3 => MrlIndex::Three,
            value => return Err(IntraModeStateError::InvalidMrlIndex { value }),
        };
        match secondary.ok_or(IntraModeStateError::MissingMrlSecondary)? {
            0 => Ok(Self::Primary(idx)),
            1 => Ok(Self::Secondary(idx)),
            value => Err(IntraModeStateError::InvalidMrlSecondary { value }),
        }
    }
    crate_getters! {
        pub(crate) const fn index(self) -> usize => match self { Self::Disabled => 0, Self::Primary(i) | Self::Secondary(i) => i as usize };
        pub(crate) const fn is_active(self) -> bool => !matches!(self, Self::Disabled);
        pub(crate) const fn is_secondary(self) -> bool => matches!(self, Self::Secondary(_));
    }
}

#[rustfmt::skip]
const DEFAULT_MODE_LIST_Y: [u8; DIRECTIONAL_MODES_COUNT] = [
    17, 45, 3, 10, 24, 31, 38, 52,
    15, 19, 43, 47, 1, 5, 8, 12, 22, 26, 29, 33, 36, 40, 50, 54,
    16, 18, 44, 46, 2, 4, 9, 11, 23, 25, 30, 32, 37, 39, 51, 53,
    14, 20, 42, 48, 0, 6, 7, 13, 21, 27, 28, 34, 35, 41, 49, 55,
];
#[rustfmt::skip]
const REORDERED_Y_MODE: [IntraYMode; 13] = [
    IntraYMode::Dc, IntraYMode::Smooth, IntraYMode::SmoothVertical, IntraYMode::SmoothHorizontal,
    IntraYMode::Paeth, IntraYMode::D45, IntraYMode::D67, IntraYMode::Vertical,
    IntraYMode::D113, IntraYMode::D135, IntraYMode::D157, IntraYMode::Horizontal, IntraYMode::D203,
];

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct YModeEscapeResult {
        pub y_mode: IntraYMode, pub angle_delta_y: i8, pub intra_joint_mode: IntraJointMode,
    }
}

#[inline]
pub fn reconstruct_y_mode_with_neighbours(
    mode_idx: ModeIndex,
    neighbours: [IntraJointMode; 2],
    block_n4w: usize,
    block_n4h: usize,
) -> Result<YModeEscapeResult, IntraModeStateError> {
    let index = y_order::<false>(mode_idx.value(), neighbours, (block_n4w, block_n4h));
    Ok(resolve_y_mode_delta(index))
}

const Y_MODES: ([u8; 13], [(IntraYMode, i8); INTRA_JOINT_MODE_COUNT]) = {
    let mut bases = [0; 13];
    let mut modes = [(IntraYMode::Dc, 0); INTRA_JOINT_MODE_COUNT];
    let (mut slot, mut i) = (0, 0);
    while slot < REORDERED_Y_MODE.len() {
        let mode = REORDERED_Y_MODE[slot];
        let max = mode.max_delta();
        bases[mode.value()] = i as u8 + max as u8;
        let mut delta = -max;
        while delta <= max {
            modes[i] = (mode, delta);
            i += 1;
            delta += 1;
        }
        slot += 1;
    }
    (bases, modes)
};

fn resolve_y_mode_delta(index: usize) -> YModeEscapeResult {
    let (y_mode, angle_delta_y) = Y_MODES.1[index];
    YModeEscapeResult {
        y_mode,
        angle_delta_y,
        intra_joint_mode: IntraJointMode(index as u8),
    }
}

const MODE_BIT: [u64; DIRECTIONAL_MODES_COUNT] = {
    let (mut ranks, mut i) = ([0; DIRECTIONAL_MODES_COUNT], 0);
    while i < DIRECTIONAL_MODES_COUNT {
        ranks[DEFAULT_MODE_LIST_Y[i] as usize] = 1 << i;
        i += 1;
    }
    ranks
};

/// One bit per position in the default order. Encoding counts the union of priority
/// modes and earlier entries. Decoding selects the next unseen entry at that rank.
#[inline]
fn y_order<const INV: bool>(idx: usize, nbrs: [IntraJointMode; 2], size: (usize, usize)) -> usize {
    let n = NON_DIRECTIONAL_MODES_COUNT;
    let Some(target) = idx.checked_sub(n) else {
        return idx;
    };
    let (mut seen, mut pos) = (0u64, 0);
    let mut visit = |m: usize| {
        let bit = MODE_BIT[m];
        if seen & bit != 0 {
            return None;
        }
        seen |= bit;
        let (key, out) = if INV { (m, pos) } else { (pos, m) };
        pos += 1;
        (target == key).then_some(n + out)
    };
    let area = size.0.saturating_mul(size.1);
    if area > 2 {
        let (mut bases, mut count) = ([0; 2], 0);
        for m in nbrs.into_iter().filter_map(|m| m.value().checked_sub(n)) {
            if count == 0 || m != bases[0] {
                if let Some(v) = visit(m) {
                    return v;
                }
                bases[count] = m;
                count += 1;
            }
        }
        if count != 0 && area > 4 {
            for dist in 1..=4 {
                for &base in &bases[..count] {
                    let d = DIRECTIONAL_MODES_COUNT;
                    let wrap = |m| if m >= d { m - d } else { m };
                    for m in [wrap(base + d - dist), wrap(base + dist)] {
                        if let Some(v) = visit(m) {
                            return v;
                        }
                    }
                }
            }
        }
    }
    if INV {
        return n + (seen | (MODE_BIT[target] - 1)).count_ones() as usize;
    }
    if seen == 0 {
        return n + usize::from(DEFAULT_MODE_LIST_Y[target]);
    }
    let mut rest = !seen;
    for _ in pos..target {
        rest &= rest - 1;
    }
    n + usize::from(DEFAULT_MODE_LIST_Y[rest.trailing_zeros() as usize])
}

crate_getters! {
    pub fn reconstruct_y_mode_top_left(mode_idx: ModeIndex) -> Result<YModeEscapeResult, IntraModeStateError> => Ok(resolve_y_mode_delta(y_order::<false>(mode_idx.value(), [IntraJointMode::DC; 2], (0, 0))));
    /// Chroma symbol and prediction for a known pair of modes (§ 5.20.5.6).
    pub fn chroma_mode_symbol(y: IntraYMode, uv: IntraYMode) -> (u8, SupportedChromaMode) => UV_ORDERS[y.value()][uv.value()].by_mode;
    /// Raw chroma mode and its prediction for a decoded symbol.
    pub fn resolve_chroma_mode(y: IntraYMode, symbol: u8) -> Option<(u8, SupportedChromaMode)> => UV_ORDERS[y.value()].get(usize::from(symbol)).map(|entry| entry.by_symbol);
    pub const fn uv_mode_ctx(y_mode: IntraYMode) -> usize => y_mode.is_directional() as usize;
    pub(crate) fn txb_skip_ctx_luma(above: u32, left: u32, tx_fills: bool, fsc: bool) -> usize => if fsc { TXB_SKIP_CONTEXTS - 1 } else if tx_fills { 0 } else { ((above.min(4) + left.min(4) + 3) >> 1) as usize };
    pub(crate) const fn v_txb_skip_ctx(above_nz: bool, left_nz: bool, larger: bool, eob_u_nz: bool) -> usize => above_nz as usize + left_nz as usize + if larger { 3 } else { 0 } + if eob_u_nz { 6 } else { 0 };
}

#[cfg(test)]
#[path = "block_context_tests.rs"]
mod tests;
