// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.10.6 frame-level Wiener non-separable filter syntax.

#[cfg(test)]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::frame::decode_signed_subexp_with_ref;
use crate::syntax::{SyntaxObserver, SyntaxReader};
use crate::tables::loop_restoration::PC_WIENER_FILTERS;
#[cfg(any(test, feature = "bitstream-writer"))]
use crate::write::bit_writer::BitWriter;
#[cfg(any(test, feature = "bitstream-writer"))]
use crate::write::error::{WriteError, WriteResult};

use crate::headers::sequence::SequenceFilterConfig;

const WIENER_NS_LUMA_COEFFS: usize = 16;
const WIENER_NS_CHROMA_COEFFS: usize = 18;
const WIENER_NS_SHORT_COEFFS: usize = 6;

const WIENER_NS_TAPS_MIN: [[i16; WIENER_NS_CHROMA_COEFFS]; 2] = [
    [
        -24, -24, -14, -14, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8, -8,
    ],
    [
        -24, -24, -14, -14, -16, -16, -16, -16, -16, -16, -8, -8, -8, -8, -8, -8, -8, -8,
    ],
];

const WIENER_NS_TAPS_K: [[u8; WIENER_NS_CHROMA_COEFFS]; 2] = [
    [6, 6, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4],
    [6, 6, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, 4, 4, 4, 4, 4],
];

const WIENER_NS_TAPS_MASK: [[u32; 4]; 2] = [
    [0x0003F, 0x00FC3, 0x00FFF, 0x0FFFF],
    [0x0003F, 0x003FF, 0x3FFFF, 0],
];

const fn tap_present(plane: usize, subset: usize, j: usize) -> bool {
    subset < 4 && j < WIENER_NS_CHROMA_COEFFS && (WIENER_NS_TAPS_MASK[plane][subset] >> j) & 1 != 0
}

const SHUFFLED_INDEX: [usize; 64] = [
    16, 7, 58, 21, 12, 61, 26, 38, 18, 30, 50, 45, 23, 49, 43, 62, 42, 54, 27, 36, 17, 44, 32, 34,
    4, 24, 52, 31, 37, 11, 33, 19, 35, 6, 22, 53, 63, 25, 41, 47, 1, 59, 0, 28, 40, 55, 48, 8, 5,
    51, 9, 46, 56, 60, 15, 2, 13, 14, 57, 29, 3, 20, 39, 10,
];

/// The resolved frame-level `FrameLrWienerNs[plane]` bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct WienerNsFrameFilterBank {
    /// One resolved class entry per `numClasses`, held inline: AV2 bounds a bank at `MAX_WIENER_NS_CLASSES` classes.
    pub classes: crate::tile::InlineVec<WienerNsFrameFilterClass, MAX_WIENER_NS_CLASSES>,
}

/// Classes a frame-level Wiener NS bank may carry (`DECODE_NUM_FILTER_CLASSES`).
pub const MAX_WIENER_NS_CLASSES: usize = 16;

/// One class's `FrameLrWienerNs` coefficients, held inline: a chroma class codes the most, `WIENER_NS_CHROMA_COEFFS`.
pub type WienerNsCoeffs = crate::tile::InlineVec<i16, WIENER_NS_CHROMA_COEFFS>;

/// One class from a resolved frame-level Wiener NS filter bank.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct WienerNsFrameFilterClass {
    /// The frame-filter match index selected before the merge flags, or the class ordinal for a bank copied by the frame-header temporal-prediction arm.
    pub match_index: u8,
    /// `merged[c]`: whether the class reuses its selected reference bank entry. Temporal copies set this because their coefficients are inherited rather than coded locally.
    pub merged: bool,
    /// `refBank[c]`; the frame-level fixed-coded path always selects bank slot `0`.
    pub ref_bank: u8,
    /// The decoded subset for an explicitly coded class, or `None` when `merged`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subset: Option<u8>,
    /// `wiener_ns_uv_sym`, only meaningful for chroma classes with `subset > 0`.
    pub wiener_ns_uv_sym: bool,
    /// The parsed `FrameLrWienerNs[plane][c]` coefficients.
    pub coeffs: WienerNsCoeffs,
}

#[cfg(test)]
fn parse_frame_wiener_ns_filter_for_test(
    reader: &mut BitReader<'_>,
    plane: usize,
    num_filter_classes: u8,
    num_ref_filters: usize,
    ref_taps: &[Option<&[i16]>],
    view: &SequenceFilterConfig,
) -> Result<WienerNsFrameFilterBank> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_frame_wiener_ns_filter(
            sr,
            plane,
            num_filter_classes,
            num_ref_filters,
            ref_taps,
            view,
        )
    })
}

pub(super) fn parse_frame_wiener_ns_filter<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    plane: usize,
    num_filter_classes: u8,
    num_ref_filters: usize,
    ref_taps: &[Option<&[i16]>],
    view: &SequenceFilterConfig,
) -> Result<WienerNsFrameFilterBank> {
    sr.in_struct("read_wienerns_filter", Some("5.20.10.6"), |sr| {
        let plane_is_chroma = plane > 0;
        let plane_index = usize::from(plane_is_chroma);
        let num_classes = if plane_is_chroma {
            1
        } else {
            usize::from(num_filter_classes.max(1))
        };
        let n_coeffs = if plane_is_chroma {
            WIENER_NS_CHROMA_COEFFS
        } else {
            WIENER_NS_LUMA_COEFFS
        };
        let nopcw = view.lr_pc_wiener_disabled;
        let counts = wiener_group_counts(plane, num_classes, num_ref_filters, nopcw);
        let capped_ref = counts[1];
        let match_indices = read_match_indices(sr, num_classes, counts)?;
        let ref_taps = ref_taps
            .get(..capped_ref.min(ref_taps.len()))
            .unwrap_or(&[]);
        for &match_index in &match_indices {
            if (num_classes..num_classes + capped_ref).contains(&match_index)
                && matches!(ref_taps.get(match_index - num_classes), Some(None))
            {
                return Err(crate::error::Error::Unimplemented {
                    feature: "lr_temporal_reference_filter_match",
                });
            }
        }
        let mut merged = crate::tile::InlineVec::<bool, MAX_WIENER_NS_CLASSES>::default();
        for c in 0..num_classes {
            let flag = sr.in_loop_item("class", c, |sr| sr.read_flag("wiener_ns_merged"))?;
            merged
                .push(flag)
                .ok_or(crate::error::Error::Unimplemented {
                    feature: "wienerns_filter_bank_classes",
                })?;
        }
        let mut classes = crate::tile::InlineVec::default();
        for c in 0..num_classes {
            let class = sr.in_loop_item("class", c, |sr| {
                let mut subset = None;
                let mut wiener_ns_uv_sym = false;
                if !merged[c] {
                    let read_subset =
                        sr.read_tu("wiener_ns_length", if plane_is_chroma { 2 } else { 3 })? as u8;
                    if plane_is_chroma && read_subset > 0 {
                        wiener_ns_uv_sym = sr.read_flag("wiener_ns_uv_sym")?;
                    }
                    subset = Some(read_subset);
                }
                let mut coeffs = WienerNsCoeffs::default();
                coeffs.extend_within(core::iter::repeat_n(0, n_coeffs));
                let mut j = 0usize;
                while j < n_coeffs {
                    let mut value = filter_match_coeff(
                        plane_is_chroma,
                        match_indices[c],
                        num_classes,
                        capped_ref,
                        ref_taps,
                        &classes,
                        j,
                    );
                    if !merged[c] {
                        let tap_subset = usize::from(subset.unwrap_or(0));
                        value = if tap_present(plane_index, tap_subset, j) {
                            let min = i32::from(WIENER_NS_TAPS_MIN[plane_index][j]);
                            let k = u32::from(WIENER_NS_TAPS_K[plane_index][j]);
                            sr.read_subexp("wiener_ns_coeff", |r| {
                                decode_signed_subexp_with_ref(
                                    r,
                                    min,
                                    min + (1i32 << k),
                                    i32::from(value),
                                    k.saturating_sub(3),
                                )
                            })? as i16
                        } else {
                            0
                        };
                    }
                    coeffs[j] = value;
                    let paired =
                        is_uv_sym_pair(merged[c], plane_is_chroma, wiener_ns_uv_sym, j, n_coeffs);
                    if paired {
                        coeffs[j + 1] = value;
                    }
                    j += 1 + usize::from(paired);
                }
                Ok(WienerNsFrameFilterClass {
                    match_index: match_indices[c] as u8,
                    merged: merged[c],
                    ref_bank: 0,
                    subset,
                    wiener_ns_uv_sym,
                    coeffs,
                })
            })?;
            classes
                .push(class)
                .ok_or(crate::error::Error::Unimplemented {
                    feature: "wienerns_filter_bank_classes",
                })?;
        }
        Ok(WienerNsFrameFilterBank { classes })
    })
}

/// The coefficient range `min..=max` of tap `j` of a luma or chroma filter (`Wiener_Ns_Taps_Min`, `Wiener_Ns_Taps_K`, § 5.20.10.6), or `None` past the last coefficient.
#[must_use]
pub fn wiener_ns_coeff_range(chroma: bool, j: usize) -> Option<(i16, i16)> {
    let plane = usize::from(chroma);
    let min = *WIENER_NS_TAPS_MIN[plane].get(j)?;
    Some((min, min + (1i16 << WIENER_NS_TAPS_K[plane][j]) - 1))
}

/// Whether `wiener_ns_length` subset `subset` codes coefficient `j` (`Wiener_Ns_Taps_Present`, § 5.20.10.6).
#[must_use]
pub fn wiener_ns_tap_present(chroma: bool, subset: usize, j: usize) -> bool {
    tap_present(usize::from(chroma), subset, j)
}

/// Writes `bank` as `read_wienerns_filter(plane, 0, 0, 1)` (§ 5.20.10.6), the inverse of the § 5.18.7.11 bank parse with the same reference inputs.
///
/// # Errors
/// [`WriteError::NonCanonicalFrameHeader`] (`lr_frame_filter_bank`) for a class count, match index, subset or coefficient the syntax cannot code, or a merged class whose coefficients differ from its match.
#[cfg(any(test, feature = "bitstream-writer"))]
pub fn write_frame_wiener_ns_filter(
    writer: &mut BitWriter,
    plane: usize,
    (num_ref_filters, ref_taps): (usize, &[Option<&[i16]>]),
    view: &SequenceFilterConfig,
    bank: &WienerNsFrameFilterBank,
) -> WriteResult<()> {
    let bad = || WriteError::NonCanonicalFrameHeader {
        what: "lr_frame_filter_bank",
    };
    let chroma = plane > 0;
    let num_classes = bank.classes.len();
    if num_classes == 0 || (chroma && num_classes != 1) {
        return Err(bad());
    }
    let n_coeffs = if chroma {
        WIENER_NS_CHROMA_COEFFS
    } else {
        WIENER_NS_LUMA_COEFFS
    };
    let counts = wiener_group_counts(
        plane,
        num_classes,
        num_ref_filters,
        view.lr_pc_wiener_disabled,
    );
    let capped_ref = counts[1];
    let ref_taps = ref_taps
        .get(..capped_ref.min(ref_taps.len()))
        .unwrap_or(&[]);
    let mut w = BitWriter::with_capacity(64);
    let mut prior = crate::tile::InlineVec::<usize, MAX_WIENER_NS_CLASSES>::default();
    for (c, class) in bank.classes.iter().enumerate() {
        let m = usize::from(class.match_index);
        let group = index_to_group(m, counts);
        let base = group_base(group, counts);
        let n = if group == 0 { c + 1 } else { counts[group] };
        if m >= base + n {
            return Err(bad());
        }
        let pred = predict_group(c, &prior, counts);
        if only_group_available(counts, pred) {
            if group != pred {
                return Err(bad());
            }
        } else {
            w.write_flag(group != pred)?;
            if group != pred && first_zero_group(counts, pred).is_none() {
                w.write_flag(if group > pred { group - 1 } else { group } != 0)?;
            }
        }
        if n > 1 {
            write_signed_subexp_with_ref(
                &mut w,
                (base as i32, (base + n) as i32),
                (base + (n >> 1)) as i32,
                4,
                m as i32,
            )?;
        }
        prior.push(m).ok_or_else(bad)?;
    }
    for class in &bank.classes {
        w.write_flag(class.merged)?;
    }
    for (c, class) in bank.classes.iter().enumerate() {
        if class.coeffs.len() != n_coeffs {
            return Err(bad());
        }
        let subset = usize::from(class.subset.unwrap_or(0));
        if !class.merged {
            let num_subsets = if chroma { 3 } else { 4 };
            if class.subset.is_none() || subset >= num_subsets {
                return Err(bad());
            }
            w.write_tu(subset as u32, (num_subsets - 1) as u32)?;
            if chroma && subset > 0 {
                w.write_flag(class.wiener_ns_uv_sym)?;
            } else if class.wiener_ns_uv_sym {
                return Err(bad());
            }
        }
        let mut j = 0;
        while j < n_coeffs {
            let reference = filter_match_coeff(
                chroma,
                usize::from(class.match_index),
                num_classes,
                capped_ref,
                ref_taps,
                &bank.classes[..c],
                j,
            );
            let value = class.coeffs[j];
            if class.merged {
                if value != reference {
                    return Err(bad());
                }
            } else if tap_present(usize::from(chroma), subset, j) {
                let min = i32::from(WIENER_NS_TAPS_MIN[usize::from(chroma)][j]);
                let k = u32::from(WIENER_NS_TAPS_K[usize::from(chroma)][j]);
                write_signed_subexp_with_ref(
                    &mut w,
                    (min, min + (1 << k)),
                    i32::from(reference),
                    k.saturating_sub(3),
                    i32::from(value),
                )?;
            } else if value != 0 {
                return Err(bad());
            }
            let paired = is_uv_sym_pair(class.merged, chroma, class.wiener_ns_uv_sym, j, n_coeffs);
            if paired && class.coeffs[j + 1] != value {
                return Err(bad());
            }
            j += 1 + usize::from(paired);
        }
    }
    writer.append(&w)
}

/// Writes `value` in `low..high` as `decode_signed_subexp_with_ref(low, high, r, k)`.
#[cfg(any(test, feature = "bitstream-writer"))]
fn write_signed_subexp_with_ref(
    writer: &mut BitWriter,
    (low, high): (i32, i32),
    reference: i32,
    k: u32,
    value: i32,
) -> WriteResult<()> {
    let mx = high - low;
    let offset = value - low;
    if !(0..mx).contains(&offset) {
        return Err(WriteError::ValueOutOfRange {
            descriptor: "subexp",
            value: i64::from(value),
        });
    }
    let reference = (reference - low).clamp(0, mx - 1);
    let coded = if reference <= mx / 2 {
        recenter(reference, offset)
    } else {
        recenter(mx - 1 - reference, mx - 1 - offset)
    };
    let (mut round, mut base) = (0u32, 0i32);
    loop {
        let bits = if round == 0 { k } else { k + round - 1 };
        let step = 1i32 << bits;
        if mx <= base + 3 * step {
            return writer.write_ns((coded - base) as u32, (mx - base) as u32);
        }
        let more = coded >= base + step;
        writer.write_flag(more)?;
        if !more {
            return writer.write_bits((coded - base) as u32, bits);
        }
        round += 1;
        base += step;
    }
}

/// The inverse of `inverse_recenter(r, v)` (§ 5.18.9.6) for `x` in `0..mx`.
#[cfg(any(test, feature = "bitstream-writer"))]
const fn recenter(r: i32, x: i32) -> i32 {
    if x > 2 * r {
        x
    } else if x >= r {
        (x - r) << 1
    } else {
        ((r - x) << 1) - 1
    }
}

fn read_match_indices<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_classes: usize,
    group_counts: [usize; 3],
) -> Result<crate::tile::InlineVec<usize, MAX_WIENER_NS_CLASSES>> {
    let mut match_indices = crate::tile::InlineVec::default();
    for c in 0..num_classes {
        let match_index = sr.in_loop_item("class", c, |sr| {
            let pred_group = predict_group(c, &match_indices, group_counts);
            let group = if only_group_available(group_counts, pred_group)
                || sr.read_bit("wiener_ns_match_group_diff")? == 0
            {
                pred_group
            } else if let Some(zero_group) = first_zero_group(group_counts, pred_group) {
                3usize.saturating_sub(pred_group + zero_group)
            } else if sr.read_bit("wiener_ns_match_group_bit")? != 0 {
                [2usize, 2, 1][pred_group]
            } else {
                [1usize, 0, 0][pred_group]
            };
            let n = if group == 0 {
                c + 1
            } else {
                group_counts[group]
            };
            let base = group_base(group, group_counts);
            if n == 1 {
                Ok(base)
            } else {
                let decoded = sr.read_subexp("wiener_ns_match_index", |r| {
                    decode_signed_subexp_with_ref(
                        r,
                        base as i32,
                        (base + n) as i32,
                        (base + (n >> 1)) as i32,
                        4,
                    )
                })?;
                Ok(usize::try_from(decoded).unwrap_or(base))
            }
        })?;
        match_indices
            .push(match_index)
            .ok_or(crate::error::Error::Unimplemented {
                feature: "wienerns_filter_bank_classes",
            })?;
    }
    Ok(match_indices)
}

pub(crate) const MAX_WIENER_DICTIONARY_SLOTS: usize = 64;

const fn is_uv_sym_pair(
    merged: bool,
    chroma: bool,
    uv_sym: bool,
    j: usize,
    n_coeffs: usize,
) -> bool {
    !merged && chroma && j >= WIENER_NS_SHORT_COEFFS && uv_sym && j + 1 < n_coeffs
}

fn wiener_group_counts(
    plane: usize,
    num_classes: usize,
    num_ref_filters: usize,
    nopcw: bool,
) -> [usize; 3] {
    let slots = if nopcw {
        16
    } else {
        MAX_WIENER_DICTIONARY_SLOTS
    };
    let max_base = slots.saturating_sub(num_classes);
    let min_pcw = if plane == 0 && !nopcw { 16 } else { 0 };
    let capped_ref = num_ref_filters.min(max_base.saturating_sub(min_pcw));
    let sampled_pcw = if plane != 0 || nopcw {
        0
    } else {
        max_base.saturating_sub(capped_ref)
    };
    [num_classes, capped_ref, sampled_pcw]
}

fn predict_group(c: usize, prior: &[usize], group_counts: [usize; 3]) -> usize {
    if c == 0 {
        let g0 = c + 1;
        if g0 > 2 || group_counts[1] > 2 {
            usize::from(g0 <= group_counts[1])
        } else if g0 >= group_counts[1] && g0 >= group_counts[2] {
            0
        } else if group_counts[1] >= group_counts[2] {
            1
        } else {
            2
        }
    } else {
        let mut counts = [0usize; 3];
        for &match_index in prior {
            counts[index_to_group(match_index, group_counts)] += 1;
        }
        let mut pred = 0;
        for i in 1..=2 {
            if counts[i] > counts[pred] {
                pred = i;
            }
        }
        pred
    }
}

fn index_to_group(match_index: usize, group_counts: [usize; 3]) -> usize {
    if match_index < group_counts[0] {
        0
    } else if match_index < group_counts[0] + group_counts[1] {
        1
    } else {
        2
    }
}

fn only_group_available(group_counts: [usize; 3], pred_group: usize) -> bool {
    group_counts
        .iter()
        .enumerate()
        .all(|(group, count)| group == pred_group || *count == 0)
}

fn first_zero_group(group_counts: [usize; 3], pred_group: usize) -> Option<usize> {
    group_counts
        .iter()
        .enumerate()
        .find_map(|(group, count)| (group != pred_group && *count == 0).then_some(group))
}

const fn group_base(group: usize, group_counts: [usize; 3]) -> usize {
    match group {
        0 => 0,
        1 => group_counts[0],
        _ => group_counts[0] + group_counts[1],
    }
}

fn filter_match_coeff(
    plane_is_chroma: bool,
    match_index: usize,
    num_classes: usize,
    capped_ref: usize,
    ref_taps: &[Option<&[i16]>],
    classes: &[WienerNsFrameFilterClass],
    j: usize,
) -> i16 {
    if match_index == 0 {
        0
    } else if match_index < num_classes {
        let old_class = match_index - 1;
        classes
            .get(old_class)
            .and_then(|class| class.coeffs.get(j))
            .copied()
            .unwrap_or(0)
    } else if match_index < num_classes + capped_ref {
        ref_taps
            .get(match_index - num_classes)
            .copied()
            .flatten()
            .and_then(|taps| taps.get(j))
            .copied()
            .unwrap_or(0)
    } else if plane_is_chroma {
        0
    } else {
        translated_pc_wiener(match_index.saturating_sub(num_classes + capped_ref), j)
    }
}

fn translated_pc_wiener(match_index: usize, j: usize) -> i16 {
    if j >= 12 {
        return 0;
    }
    let Some(&filter_index) = SHUFFLED_INDEX.get(match_index) else {
        return 0;
    };
    let coeff = PC_WIENER_FILTERS
        .first()
        .and_then(|filters| filters.get(filter_index))
        .and_then(|filter| filter.get(j))
        .copied()
        .unwrap_or(0);
    let min = i32::from(WIENER_NS_TAPS_MIN[0][j]);
    let max = min + (1i32 << WIENER_NS_TAPS_K[0][j]) - 1;
    coeff.clamp(min, max) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{bits_bytes, reader_at_zero};

    fn restoration_without_pc_wiener() -> SequenceFilterConfig {
        SequenceFilterConfig {
            enable_restoration: true,
            lr_pc_wiener_disabled: true,
            lr_uv_pc_wiener_disabled: true,
            ..SequenceFilterConfig::default()
        }
    }

    fn parse_raw(
        raw: &str,
        num_classes: u8,
        num_ref: usize,
        ref_taps: &[Option<&[i16]>],
        view: &SequenceFilterConfig,
    ) -> (Result<WienerNsFrameFilterBank>, u64) {
        let data = bits_bytes(|b| b.raw(raw));
        let mut r = reader_at_zero(&data);
        let res =
            parse_frame_wiener_ns_filter_for_test(&mut r, 0, num_classes, num_ref, ref_taps, view);
        (res, r.consumed_bits())
    }

    #[test]
    fn luma_two_class_merged_bank_shape() {
        let (res, used) = parse_raw("011", 2, 0, &[], &restoration_without_pc_wiener());
        let bank = res.unwrap();
        assert_eq!(
            (
                used,
                bank.classes.len(),
                bank.classes[0].match_index,
                bank.classes[1].match_index
            ),
            (3, 2, 0, 1)
        );
        assert!(
            bank.classes
                .iter()
                .all(|c| c.merged && c.ref_bank == 0 && c.coeffs.as_ref() == [0; 16])
        );
    }

    #[test]
    fn luma_nonmerged_subset_zero_reads_present_taps() {
        let bank = parse_raw(
            "00010100100101001001010010100101001010",
            1,
            0,
            &[],
            &restoration_without_pc_wiener(),
        )
        .0
        .unwrap();
        assert_eq!(bank.classes.len(), 1);
        let c = &bank.classes[0];
        assert_eq!(
            (c.merged, c.subset, &c.coeffs[..6]),
            (false, Some(0), &[-3, 1, 1, -3, -1, 1][..])
        );
        assert!(c.coeffs[6..].iter().all(|&v| v == 0));
    }

    #[test]
    fn eof_inside_frame_bank_is_structured_error() {
        assert!(
            parse_frame_wiener_ns_filter_for_test(
                &mut reader_at_zero(&[]),
                0,
                1,
                0,
                &[],
                &restoration_without_pc_wiener()
            )
            .is_err()
        );
    }

    #[test]
    fn luma_reference_match_pc_wiener_and_group_invariants() {
        let view = restoration_without_pc_wiener();
        let taps: Vec<i16> = (0..WIENER_NS_LUMA_COEFFS as i16).map(|v| v - 3).collect();
        let b1 = parse_raw("11", 1, 1, &[Some(taps.as_slice())], &view)
            .0
            .unwrap();
        assert_eq!(
            (
                b1.classes.len(),
                b1.classes[0].match_index,
                b1.classes[0].coeffs.as_ref()
            ),
            (1, 1, taps.as_slice())
        );

        let b2 = parse_raw("11", 1, 1, &[], &view).0.unwrap();
        assert_eq!(
            (b2.classes[0].match_index, b2.classes[0].coeffs.as_ref()),
            (1, &[0; WIENER_NS_LUMA_COEFFS][..])
        );

        assert!(matches!(
            parse_raw("11", 1, 1, &[None], &view).0,
            Err(crate::error::Error::Unimplemented {
                feature: "lr_temporal_reference_filter_match"
            })
        ));

        let (b3, used) = parse_raw("01", 1, 1, &[], &view);
        let b3 = b3.unwrap();
        assert_eq!(
            (
                used,
                b3.classes.len(),
                b3.classes[0].match_index,
                b3.classes[0].merged
            ),
            (2, 1, 0, true)
        );

        let mut pcw_view = view;
        pcw_view.lr_pc_wiener_disabled = false;
        let run = |nref| {
            let (bank, used) = parse_raw("1101101", 1, nref, &[], &pcw_view);
            (bank.unwrap(), used)
        };
        assert_eq!(run(50), run(47));

        for plane in 0..3usize {
            for num_classes in 1..=16usize {
                let classes = if plane > 0 { 1 } else { num_classes };
                for nopcw in [false, true] {
                    for num_ref in 0..64usize {
                        let counts = wiener_group_counts(plane, classes, num_ref, nopcw);
                        assert!(counts[predict_group(0, &[], counts)] > 0);
                    }
                }
            }
        }
    }

    #[test]
    fn frame_filter_header_never_panics_on_pseudo_random_bits() {
        let mut state: u64 = 0x1234_5678_9abc_def1;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut parsed = 0u32;
        for _ in 0..2_000 {
            let mut view = restoration_without_pc_wiener();
            let (plane, num_classes, num_ref) = (
                (next() % 3) as usize,
                (1 + next() % 16) as u8,
                (next() % 64) as usize,
            );
            view.lr_pc_wiener_disabled = next() & 1 == 1;
            let len = 4 + (next() % 60) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            parsed += u32::from(
                parse_frame_wiener_ns_filter_for_test(
                    &mut reader_at_zero(&data),
                    plane,
                    num_classes,
                    num_ref,
                    &[],
                    &view,
                )
                .is_ok(),
            );
        }
        assert!(parsed > 0);
    }
}
