// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    LeafRefine, Levels, PresetContext, PresetError, PresetFieldShape, PresetFieldValue,
    PresetIntegerRange, PresetValueKind,
};

/// A [`super::PresetParams`] field type that [`super::PresetParams::set`] parses.
pub(super) trait FieldValue: Sized {
    /// The accepted values, for [`PresetError::InvalidValue`].
    const EXPECTED: &'static str;
    const SHAPE: PresetFieldShape = PresetFieldShape::Scalar(Self::KIND);
    const KIND: PresetValueKind;
    const INTEGER_RANGE: Option<PresetIntegerRange>;
    fn value_at(&self, context: PresetContext) -> PresetFieldValue;
    fn parse(value: &str) -> Option<Self>;
}

impl FieldValue for u8 {
    const KIND: PresetValueKind = PresetValueKind::U8;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, u8::MAX as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8(*self)
    }

    const EXPECTED: &'static str = "an integer in 0..=255";
    fn parse(value: &str) -> Option<Self> {
        value.parse().ok()
    }
}

const PLANE_DELTA_RANGE: PresetIntegerRange = PresetIntegerRange::new(-64, 63);

impl FieldValue for i8 {
    const KIND: PresetValueKind = PresetValueKind::I8;
    const INTEGER_RANGE: Option<PresetIntegerRange> = Some(PLANE_DELTA_RANGE);
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::I8(*self)
    }

    const EXPECTED: &'static str = "an integer in -64..=63 (su(7), § 5.18.6.3)";
    fn parse(value: &str) -> Option<Self> {
        value
            .parse()
            .ok()
            .filter(|&v| (PLANE_DELTA_RANGE.min..=PLANE_DELTA_RANGE.max).contains(&i32::from(v)))
    }
}

impl FieldValue for u16 {
    const KIND: PresetValueKind = PresetValueKind::U16;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, u16::MAX as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U16(*self)
    }

    const EXPECTED: &'static str = "an integer in 0..=65535";
    fn parse(value: &str) -> Option<Self> {
        value.parse().ok()
    }
}

impl FieldValue for bool {
    const KIND: PresetValueKind = PresetValueKind::Bool;
    const INTEGER_RANGE: Option<PresetIntegerRange> = None;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::Bool(*self)
    }

    const EXPECTED: &'static str = "0, 1, false or true";
    fn parse(value: &str) -> Option<Self> {
        match value {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        }
    }
}

impl FieldValue for LeafRefine {
    const KIND: PresetValueKind = PresetValueKind::U8;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, Self::Splits as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8(*self as u8)
    }

    const EXPECTED: &'static str = "0 or false, 1 or true, or 2";
    fn parse(value: &str) -> Option<Self> {
        match value {
            "0" | "false" => Some(Self::Off),
            "1" | "true" => Some(Self::All),
            "2" => Some(Self::Splits),
            _ => None,
        }
    }
}

impl FieldValue for [u8; 3] {
    const KIND: PresetValueKind = PresetValueKind::U8Triple;
    const INTEGER_RANGE: Option<PresetIntegerRange> = u8::INTEGER_RANGE;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8Triple(*self)
    }

    const EXPECTED: &'static str = "three comma-separated integers in 0..=255, such as 6,2,4";
    fn parse(value: &str) -> Option<Self> {
        parse_triple(value)
    }
}

fn parse_levels_dyn(
    value: &str,
    parse_one: &mut dyn FnMut(usize, &str) -> Option<()>,
) -> Option<bool> {
    if parse_one(0, value).is_some() {
        return Some(true);
    }
    let separator = if value.contains('/') { '/' } else { ',' };
    let mut parts = value.split(separator);
    for idx in 0..4 {
        parse_one(idx, parts.next()?)?;
    }
    parts.next().is_none().then_some(false)
}

impl<T: FieldValue + Copy + Default> FieldValue for Levels<T> {
    const SHAPE: PresetFieldShape = PresetFieldShape::Contextual(Self::KIND);
    const KIND: PresetValueKind = T::KIND;
    const INTEGER_RANGE: Option<PresetIntegerRange> = T::INTEGER_RANGE;
    fn value_at(&self, context: PresetContext) -> PresetFieldValue {
        self.at(context).value_at(context)
    }

    const EXPECTED: &'static str = "one value for every frame, or four values for key, base, mid and leaf frames, separated by commas (by slashes for mds0_budgets)";
    fn parse(value: &str) -> Option<Self> {
        let mut parsed = [T::default(); 4];
        let all = parse_levels_dyn(value, &mut |idx, part| {
            parsed[idx] = T::parse(part)?;
            Some(())
        })?;
        Some(if all {
            Self::all(parsed[0])
        } else {
            Self::by_frame(parsed)
        })
    }
}

impl FieldValue for [bool; 3] {
    const KIND: PresetValueKind = PresetValueKind::BoolTriple;
    const INTEGER_RANGE: Option<PresetIntegerRange> = None;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::BoolTriple(*self)
    }

    const EXPECTED: &'static str = "three comma-separated flags, such as 1,0,1";
    fn parse(value: &str) -> Option<Self> {
        parse_triple(value)
    }
}

fn parse_triple_dyn(
    value: &str,
    parse_one: &mut dyn FnMut(usize, &str) -> Option<()>,
) -> Option<()> {
    let mut parts = value.split(',');
    for idx in 0..3 {
        parse_one(idx, parts.next()?)?;
    }
    parts.next().is_none().then_some(())
}

fn parse_triple<T: FieldValue + Copy + Default>(value: &str) -> Option<[T; 3]> {
    let mut parsed = [T::default(); 3];
    parse_triple_dyn(value, &mut |idx, part| {
        parsed[idx] = T::parse(part)?;
        Some(())
    })?;
    Some(parsed)
}

pub(super) trait AssignField {
    fn assign(&mut self, value: &str) -> core::result::Result<(), &'static str>;
}

impl<T: FieldValue> AssignField for T {
    fn assign(&mut self, value: &str) -> core::result::Result<(), &'static str> {
        *self = T::parse(value).ok_or(T::EXPECTED)?;
        Ok(())
    }
}

pub(super) fn assign_field(
    slot: &mut dyn AssignField,
    field: &'static str,
    value: &str,
) -> core::result::Result<&'static str, PresetError> {
    slot.assign(value)
        .map(|()| field)
        .map_err(|expected| PresetError::InvalidValue {
            field,
            value: value.to_owned(),
            expected,
        })
}
