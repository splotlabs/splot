// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::PresetParams;

/// The resolution class of a frame, by luma area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionClass {
    /// At most 480p (854x480).
    #[default]
    Sd,
    /// At most 1080p (1920x1088).
    Hd,
    /// Larger than 1080p.
    Uhd,
}

impl ResolutionClass {
    /// The class of a `width` x `height` frame.
    #[must_use]
    pub const fn of(width: u32, height: u32) -> Self {
        match width as u64 * height as u64 {
            ..=409_920 => Self::Sd,
            409_921..=2_088_960 => Self::Hd,
            _ => Self::Uhd,
        }
    }
}

/// The kind of a frame in the mini-GOP hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameKind {
    /// A key frame or an intra-only frame.
    #[default]
    Key,
    /// An inter frame of mini-GOP layer 0, or one of layer 1 that refreshes a
    /// reference slot: half of the mini-GOP or more predicts from it.
    Base,
    /// An inter frame above layer 1 that refreshes a reference slot.
    Mid,
    /// An inter frame above layer 0 that refreshes no reference slot.
    Leaf,
}

impl FrameKind {
    /// The kind of a frame with or without inter blocks on mini-GOP `layer`
    /// that refreshes the slots of `refresh_frame_flags`.
    #[must_use]
    pub const fn of(is_intra: bool, layer: u8, refresh_frame_flags: u32) -> Self {
        match (is_intra, layer, refresh_frame_flags) {
            (true, ..) => Self::Key,
            (_, 0, _) => Self::Base,
            (_, _, 0) => Self::Leaf,
            (_, 1, _) => Self::Base,
            _ => Self::Mid,
        }
    }
}

/// The coefficient level of a frame, from its qindex: a fine quantizer
/// leaves high levels.
///
/// The limit 104 is the qindex of a base frame at CRF 32. Up to it, the wider
/// partition search of [`PresetParams::fast_partition`] costs more work at p5
/// and p6 than its gain in rate is worth; the gain grows with the qindex. No
/// preset row uses the limit 192.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoeffLevel {
    /// qindex above 192.
    Low,
    /// qindex 105..=192.
    #[default]
    Normal,
    /// qindex at most 104.
    High,
}

impl CoeffLevel {
    /// The level of a frame coded at `qindex`.
    #[must_use]
    pub const fn of(qindex: u32) -> Self {
        match qindex {
            ..=104 => Self::High,
            105..=192 => Self::Normal,
            _ => Self::Low,
        }
    }
}

/// The context a [`Levels`] field takes its value for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PresetContext {
    /// The resolution class.
    pub resolution: ResolutionClass,
    /// The frame kind.
    pub frame: FrameKind,
    /// The coefficient level.
    pub coeff: CoeffLevel,
}

impl PresetContext {
    /// All stored contexts in frame, resolution and coefficient order.
    pub const ALL: [Self; 36] = {
        let frames = [
            FrameKind::Key,
            FrameKind::Base,
            FrameKind::Mid,
            FrameKind::Leaf,
        ];
        let resolutions = [
            ResolutionClass::Sd,
            ResolutionClass::Hd,
            ResolutionClass::Uhd,
        ];
        let levels = [CoeffLevel::Low, CoeffLevel::Normal, CoeffLevel::High];
        let mut contexts = [Self {
            frame: FrameKind::Key,
            resolution: ResolutionClass::Sd,
            coeff: CoeffLevel::Low,
        }; 36];
        let mut i = 0;
        while i < contexts.len() {
            contexts[i] = Self {
                frame: frames[i / 9],
                resolution: resolutions[(i / 3) % 3],
                coeff: levels[i % 3],
            };
            i += 1;
        }
        contexts
    };
}

/// One value of a preset field per [`PresetContext`]: 4 frame kinds by 3
/// resolution classes by 3 coefficient levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levels<T>(pub(super) [T; 36]);

impl<T: Copy> Levels<T> {
    /// `value` in every context.
    #[must_use]
    pub const fn all(value: T) -> Self {
        Self([value; 36])
    }

    /// One value per frame kind (key, base, mid, leaf).
    #[must_use]
    pub const fn by_frame(values: [T; 4]) -> Self {
        let mut out = [values[0]; 36];
        let mut i = 0;
        while i < out.len() {
            out[i] = values[i / 9];
            i += 1;
        }
        Self(out)
    }

    /// The value in `context`.
    #[must_use]
    pub const fn at(&self, context: PresetContext) -> T {
        self.0
            [context.frame as usize * 9 + context.resolution as usize * 3 + context.coeff as usize]
    }

    /// The values of every context.
    #[must_use]
    pub const fn values(&self) -> &[T; 36] {
        &self.0
    }
}

/// One [`Levels::by_frame`] per preset from one row of 11 values per frame
/// kind (key, base, mid, leaf).
pub(super) const fn frames<T: Copy>(rows: [[T; 11]; 4]) -> [Levels<T>; 11] {
    let mut out = [Levels::all(rows[0][0]); 11];
    let mut i = 0;
    while i < out.len() {
        out[i] = Levels::by_frame([rows[0][i], rows[1][i], rows[2][i], rows[3][i]]);
        i += 1;
    }
    out
}

/// [`frames`] of `rows`, with the [`ResolutionClass::Sd`] contexts from
/// `sd` instead. In the table, the `sd` cells that differ search less on
/// inter frames at p7 (see `pd_window`) or boost the key frame (see
/// `key_qindex_boost`); 720p loses with them.
pub(super) const fn frames_sd<T: Copy>(rows: [[T; 11]; 4], sd: [[T; 11]; 4]) -> [Levels<T>; 11] {
    with_class(frames(rows), frames(sd), 3, ResolutionClass::Sd as usize)
}

/// [`frames`] of `rows`, with the [`CoeffLevel::High`] contexts from `high`
/// instead.
pub(super) const fn frames_high<T: Copy>(
    rows: [[T; 11]; 4],
    high: [[T; 11]; 4],
) -> [Levels<T>; 11] {
    with_class(frames(rows), frames(high), 1, CoeffLevel::High as usize)
}

/// `rows`, with the contexts of `class` from `other` instead, on the axis of
/// [`Levels`] whose classes are `stride` cells apart.
const fn with_class<T: Copy>(
    mut rows: [Levels<T>; 11],
    other: [Levels<T>; 11],
    stride: usize,
    class: usize,
) -> [Levels<T>; 11] {
    let mut i = 0;
    while i < 11 * 36 {
        let (preset, cell) = (i / 36, i % 36);
        if cell / stride % 3 == class {
            rows[preset].0[cell] = other[preset].0[cell];
        }
        i += 1;
    }
    rows
}

/// What the refinement of the leaves of a chosen partition tree tries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeafRefine {
    /// No refinement.
    #[default]
    Off,
    /// All choices of a leaf.
    All,
    /// The transform partitions of a leaf with a residual.
    Splits,
}

/// A preset field override that [`PresetParams::set`] rejects.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PresetError {
    /// No [`PresetParams`] field has this name.
    #[error("unknown preset field `{name}`; valid fields: {}", PresetParams::FIELDS.join(", "))]
    UnknownField {
        /// The requested name.
        name: String,
    },
    /// The value does not parse as the field's type or is outside its range.
    #[error("preset field `{field}` does not accept `{value}`; expected {expected}")]
    InvalidValue {
        /// The field.
        field: &'static str,
        /// The rejected value.
        value: String,
        /// The values the field accepts.
        expected: &'static str,
    },
    /// A field is outside the range the encoder supports, alone or against
    /// another field.
    #[error("preset field `{field}` = {value} is outside {allowed}")]
    OutOfRange {
        /// The field.
        field: &'static str,
        /// Its value.
        value: u16,
        /// The supported range.
        allowed: String,
    },
}
