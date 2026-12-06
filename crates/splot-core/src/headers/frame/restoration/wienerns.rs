// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.10.6 frame-level Wiener non-separable filter syntax.

#[cfg(test)]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::headers::frame::decode_signed_subexp_with_ref;
use crate::syntax::{SyntaxDescriptor, SyntaxObserver, SyntaxReader, SyntaxValue};
use crate::tables::loop_restoration::PC_WIENER_FILTERS;
#[cfg(any(test, feature = "bitstream-writer"))]
use crate::write::bit_writer::BitWriter;
#[cfg(any(test, feature = "bitstream-writer"))]
use crate::write::error::{WriteError, WriteResult};

use super::CoreSeqRestorationView;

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

const WIENER_NS_TAPS_PRESENT: [[[bool; WIENER_NS_CHROMA_COEFFS]; 4]; 2] = [
    [
        [
            true, true, true, true, true, true, false, false, false, false, false, false, false,
            false, false, false, false, false,
        ],
        [
            true, true, false, false, false, false, true, true, true, true, true, true, false,
            false, false, false, false, false,
        ],
        [
            true, true, true, true, true, true, true, true, true, true, true, true, false, false,
            false, false, false, false,
        ],
        [
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, false, false,
        ],
    ],
    [
        [
            true, true, true, true, true, true, false, false, false, false, false, false, false,
            false, false, false, false, false,
        ],
        [
            true, true, true, true, true, true, true, true, true, true, false, false, false, false,
            false, false, false, false,
        ],
        [
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true,
        ],
        [false; WIENER_NS_CHROMA_COEFFS],
    ],
];

const SHUFFLED_INDEX: [usize; 64] = [
    16, 7, 58, 21, 12, 61, 26, 38, 18, 30, 50, 45, 23, 49, 43, 62, 42, 54, 27, 36, 17, 44, 32, 34,
    4, 24, 52, 31, 37, 11, 33, 19, 35, 6, 22, 53, 63, 25, 41, 47, 1, 59, 0, 28, 40, 55, 48, 8, 5,
    51, 9, 46, 56, 60, 15, 2, 13, 14, 57, 29, 3, 20, 39, 10,
];

/// The resolved frame-level `FrameLrWienerNs[plane]` bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WienerNsFrameFilterBank {
    /// One resolved class entry per `numClasses`, held inline: AV2 bounds a
    /// bank at `MAX_WIENER_NS_CLASSES` classes.
    pub classes: crate::tile::InlineVec<WienerNsFrameFilterClass, MAX_WIENER_NS_CLASSES>,
}

/// Classes a frame-level Wiener NS bank may carry (`DECODE_NUM_FILTER_CLASSES`).
pub const MAX_WIENER_NS_CLASSES: usize = 16;

/// One class's `FrameLrWienerNs` coefficients, held inline: a chroma class
/// codes the most, `WIENER_NS_CHROMA_COEFFS`.
pub type WienerNsCoeffs = crate::tile::InlineVec<i16, WIENER_NS_CHROMA_COEFFS>;

/// One class from a resolved frame-level Wiener NS filter bank.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WienerNsFrameFilterClass {
    /// The frame-filter match index selected before the merge flags, or the class ordinal
    /// for a bank copied by the frame-header temporal-prediction arm.
    pub match_index: u8,
    /// `merged[c]`: whether the class reuses its selected reference bank entry. Temporal
    /// copies set this because their coefficients are inherited rather than coded locally.
    pub merged: bool,
    /// `refBank[c]`; the frame-level fixed-coded path always selects bank slot `0`.
    pub ref_bank: u8,
    /// The decoded subset for an explicitly coded class, or `None` when `merged`.
    pub subset: Option<u8>,
    /// `wiener_ns_uv_sym`, only meaningful for chroma classes with `subset > 0`.
    pub wiener_ns_uv_sym: bool,
    /// The parsed `FrameLrWienerNs[plane][c]` coefficients.
    pub coeffs: WienerNsCoeffs,
}

/// Parses a § 5.18 frame-level Wiener-NS filter bank. `ref_taps` are the
/// retained taps of the § 5.18 `search_frame_filters` reference entries, in
/// order; a `Some(None)` entry is a stored reference whose bank was LR
/// temporal-copied rather than locally parsed, so a match that selects it
/// fails closed. An absent entry (a counts-only caller supplies no taps)
/// keeps the bit-exact index parse with the unresolved value's zero seed.
#[cfg(test)]
fn parse_frame_wiener_ns_filter_for_test(
    reader: &mut BitReader<'_>,
    plane: usize,
    num_filter_classes: u8,
    num_ref_filters: usize,
    ref_taps: &[Option<&[i16]>],
    view: CoreSeqRestorationView,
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
    view: CoreSeqRestorationView,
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

        let match_indices = read_match_indices(sr, plane, num_classes, num_ref_filters, nopcw)?;
        let capped_ref = capped_reference_filter_count(plane, num_classes, num_ref_filters, nopcw);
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
        let merged = read_merged_flags(sr, num_classes)?;
        let mut classes = crate::tile::InlineVec::default();
        for c in 0..num_classes {
            let class = sr.in_loop_item("class", c, |sr| {
                let mut subset = None;
                let mut wiener_ns_uv_sym = false;
                if !merged[c] {
                    let read_subset = read_wiener_ns_subset(sr, plane_is_chroma)?;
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
                        if WIENER_NS_TAPS_PRESENT[plane_index][tap_subset][j] {
                            let min = i32::from(WIENER_NS_TAPS_MIN[plane_index][j]);
                            let k = u32::from(WIENER_NS_TAPS_K[plane_index][j]);
                            let start = sr.rel_bit();
                            let decoded = match decode_signed_subexp_with_ref(
                                sr.reader_mut(),
                                min,
                                min + (1i32 << k),
                                i32::from(value),
                                k.saturating_sub(3),
                            ) {
                                Ok(v) => v,
                                Err(err) => return sr.fail(start, Some("wiener_ns_coeff"), err),
                            };
                            sr.emit_read(
                                "wiener_ns_coeff",
                                SyntaxDescriptor::Subexp,
                                SyntaxValue::Signed(i64::from(decoded)),
                                start,
                            );
                            value = decoded as i16;
                        } else {
                            value = 0;
                        }
                    }
                    coeffs[j] = value;
                    if !merged[c]
                        && plane_is_chroma
                        && j >= WIENER_NS_SHORT_COEFFS
                        && wiener_ns_uv_sym
                        && j + 1 < n_coeffs
                    {
                        coeffs[j + 1] = value;
                        j += 2;
                    } else {
                        j += 1;
                    }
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

/// The coefficient range `min..=max` of tap `j` of a luma or chroma filter
/// (`Wiener_Ns_Taps_Min`, `Wiener_Ns_Taps_K`, § 5.20.10.6), or `None` past the
/// last coefficient.
#[must_use]
pub fn wiener_ns_coeff_range(chroma: bool, j: usize) -> Option<(i16, i16)> {
    let plane = usize::from(chroma);
    let min = *WIENER_NS_TAPS_MIN[plane].get(j)?;
    Some((min, min + (1i16 << WIENER_NS_TAPS_K[plane][j]) - 1))
}

/// Whether `wiener_ns_length` subset `subset` codes coefficient `j`
/// (`Wiener_Ns_Taps_Present`, § 5.20.10.6).
#[must_use]
pub fn wiener_ns_tap_present(chroma: bool, subset: usize, j: usize) -> bool {
    WIENER_NS_TAPS_PRESENT[usize::from(chroma)]
        .get(subset)
        .and_then(|taps| taps.get(j))
        .copied()
        .unwrap_or(false)
}

/// Writes `bank` as `read_wienerns_filter(plane, 0, 0, 1)` (§ 5.20.10.6), the
/// inverse of the § 5.18.7.11 bank parse with the same reference inputs.
/// Nothing is written when the bank is not one the parser could produce.
///
/// # Errors
/// [`WriteError::NonCanonicalFrameHeader`] (`lr_frame_filter_bank`) for a class
/// count, match index, subset or coefficient the syntax cannot code, or a
/// merged class whose coefficients differ from its match.
#[cfg(any(test, feature = "bitstream-writer"))]
pub fn write_frame_wiener_ns_filter(
    writer: &mut BitWriter,
    plane: usize,
    (num_ref_filters, ref_taps): (usize, &[Option<&[i16]>]),
    view: CoreSeqRestorationView,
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
    let nopcw = view.lr_pc_wiener_disabled;
    let capped_ref = capped_reference_filter_count(plane, num_classes, num_ref_filters, nopcw);
    let ref_taps = ref_taps
        .get(..capped_ref.min(ref_taps.len()))
        .unwrap_or(&[]);
    let counts = [
        num_classes,
        capped_ref,
        sampled_pc_wiener_filter_count(plane, num_classes, capped_ref, nopcw),
    ];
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
        let pred = if c == 0 {
            most_probable_group(c, counts)
        } else {
            predict_group_from_prior_matches(&prior, counts)
        };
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
            for _ in 0..subset {
                w.write_bit(1)?;
            }
            if subset < num_subsets - 1 {
                w.write_bit(0)?;
            }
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
            } else if WIENER_NS_TAPS_PRESENT[usize::from(chroma)][subset][j] {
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
            let paired = !class.merged
                && chroma
                && j >= WIENER_NS_SHORT_COEFFS
                && class.wiener_ns_uv_sym
                && j + 1 < n_coeffs;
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
    plane: usize,
    num_classes: usize,
    num_ref_filters: usize,
    nopcw: bool,
) -> Result<crate::tile::InlineVec<usize, MAX_WIENER_NS_CLASSES>> {
    let capped_ref = capped_reference_filter_count(plane, num_classes, num_ref_filters, nopcw);
    let group_counts = [
        num_classes,
        capped_ref,
        sampled_pc_wiener_filter_count(plane, num_classes, capped_ref, nopcw),
    ];
    let mut match_indices = crate::tile::InlineVec::default();

    for c in 0..num_classes {
        let match_index = sr.in_loop_item("class", c, |sr| {
            let pred_group = if c == 0 {
                most_probable_group(c, group_counts)
            } else {
                predict_group_from_prior_matches(&match_indices, group_counts)
            };

            let group = if only_group_available(group_counts, pred_group)
                || sr.read_bit("wiener_ns_match_group_diff")? == 0
            {
                pred_group
            } else {
                let zero_group = first_zero_group(group_counts, pred_group);
                if let Some(zero_group) = zero_group {
                    3usize.saturating_sub(pred_group + zero_group)
                } else {
                    let group_bit = sr.read_bit("wiener_ns_match_group_bit")?;
                    if group_bit != 0 {
                        [2usize, 2, 1][pred_group]
                    } else {
                        [1usize, 0, 0][pred_group]
                    }
                }
            };

            let n = if group == 0 {
                c + 1
            } else {
                group_counts[group]
            };
            let base = group_base(group, group_counts);
            let match_index = if n == 1 {
                base
            } else {
                let ref_index = base + (n >> 1);
                let start = sr.rel_bit();
                let decoded = match decode_signed_subexp_with_ref(
                    sr.reader_mut(),
                    base as i32,
                    (base + n) as i32,
                    ref_index as i32,
                    4,
                ) {
                    Ok(v) => v,
                    Err(err) => return sr.fail(start, Some("wiener_ns_match_index"), err),
                };
                sr.emit_read(
                    "wiener_ns_match_index",
                    SyntaxDescriptor::Subexp,
                    SyntaxValue::Signed(i64::from(decoded)),
                    start,
                );
                usize::try_from(decoded).unwrap_or(base)
            };
            Ok(match_index)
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

fn num_dictionary_slots(nopcw: bool) -> usize {
    if nopcw {
        16
    } else {
        MAX_WIENER_DICTIONARY_SLOTS
    }
}

fn max_num_base_filters(num_classes: usize, nopcw: bool) -> usize {
    num_dictionary_slots(nopcw).saturating_sub(num_classes)
}

fn sampled_pc_wiener_filter_count(
    plane: usize,
    num_classes: usize,
    num_ref_filters: usize,
    nopcw: bool,
) -> usize {
    if plane != 0 || nopcw {
        0
    } else {
        max_num_base_filters(num_classes, false).saturating_sub(num_ref_filters)
    }
}

fn capped_reference_filter_count(
    plane: usize,
    num_classes: usize,
    num_ref_filters: usize,
    nopcw: bool,
) -> usize {
    let min_pc_wiener = if plane == 0 && !nopcw { 16 } else { 0 };
    let allowed = max_num_base_filters(num_classes, nopcw).saturating_sub(min_pc_wiener);
    num_ref_filters.min(allowed)
}

fn read_merged_flags<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_classes: usize,
) -> Result<crate::tile::InlineVec<bool, MAX_WIENER_NS_CLASSES>> {
    let mut merged = crate::tile::InlineVec::default();
    for c in 0..num_classes {
        let flag = sr.in_loop_item("class", c, |sr| sr.read_flag("wiener_ns_merged"))?;
        merged
            .push(flag)
            .ok_or(crate::error::Error::Unimplemented {
                feature: "wienerns_filter_bank_classes",
            })?;
    }
    Ok(merged)
}

fn read_wiener_ns_subset<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    plane_is_chroma: bool,
) -> Result<u8> {
    let num_subsets = if plane_is_chroma { 3u32 } else { 4u32 };
    let start = sr.rel_bit();
    let mut subset = 0u8;
    while u32::from(subset) < num_subsets - 1 {
        let bit = match sr.reader_mut().read_bit() {
            Ok(b) => b,
            Err(err) => return sr.fail(start, Some("wiener_ns_length"), err),
        };
        if bit == 0 {
            break;
        }
        subset = subset.saturating_add(1);
    }
    sr.emit_read(
        "wiener_ns_length",
        SyntaxDescriptor::Tu(num_subsets - 1),
        SyntaxValue::Unsigned(u64::from(subset)),
        start,
    );
    Ok(subset)
}

fn most_probable_group(c: usize, counts: [usize; 3]) -> usize {
    let group_count_0 = c + 1;
    if group_count_0 > 2 || counts[1] > 2 {
        return usize::from(group_count_0 <= counts[1]);
    }
    if group_count_0 >= counts[1] && group_count_0 >= counts[2] {
        0
    } else if counts[1] >= counts[2] {
        1
    } else {
        2
    }
}

fn predict_group_from_prior_matches(match_indices: &[usize], group_counts: [usize; 3]) -> usize {
    let mut counts = [0usize; 3];
    for &match_index in match_indices {
        counts[index_to_group(match_index, group_counts)] += 1;
    }
    let mut pred = 0usize;
    for i in 1..=2 {
        if counts[i] > counts[pred] {
            pred = i;
        }
    }
    pred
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

/// § 5.18 `fill_first_slot_of_bank_with_filter_match` value resolution: match
/// `m == 0` seeds zero, `m < numClasses` copies an earlier class of the frame
/// bank, `m < numClasses + numRefFilters` copies the matched REFERENCE frame's
/// retained taps (`RefFrameLrWienerNs`, 05:17763-17780), and the remainder
/// translates a sampled PC-Wiener filter offset by both group sizes.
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
    use crate::span::ByteOffset;

    use super::*;

    use crate::test_bits::Bits;

    fn reader(data: &[u8]) -> BitReader<'_> {
        BitReader::new(data, ByteOffset::new(0))
    }

    fn restoration_without_pc_wiener() -> CoreSeqRestorationView {
        CoreSeqRestorationView {
            enable_restoration: true,
            lr_pc_wiener_disabled: true,
            lr_wiener_nonsep_disabled: false,
            lr_uv_pc_wiener_disabled: true,
            lr_uv_wiener_nonsep_disabled: false,
        }
    }

    #[test]
    fn luma_two_class_merged_bank_shape() {
        let mut bits = Bits::default();
        bits.bit(0); // c=1 match index decodes to prior class 0.
        bits.bit(1); // merged[0]
        bits.bit(1); // merged[1]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let bank = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            2,
            0,
            &[],
            restoration_without_pc_wiener(),
        )
        .unwrap();

        assert_eq!(r.consumed_bits(), 3);
        assert_eq!(bank.classes.len(), 2);
        assert_eq!(bank.classes[0].match_index, 0);
        assert_eq!(bank.classes[1].match_index, 1);
        assert!(bank.classes.iter().all(|class| class.merged));
        assert!(bank.classes.iter().all(|class| class.ref_bank == 0));
        assert!(bank.classes.iter().all(|class| class.coeffs.len() == 16));
        assert!(
            bank.classes
                .iter()
                .all(|class| class.coeffs.as_ref() == [0; 16].as_slice())
        );
    }

    #[test]
    fn luma_reference_match_resolves_retained_taps() {
        let taps: Vec<i16> = (0..WIENER_NS_LUMA_COEFFS as i16).map(|v| v - 3).collect();
        let ref_taps: [Option<&[i16]>; 1] = [Some(taps.as_slice())];
        let mut bits = Bits::default();
        bits.bit(1); // c=0 selects the reference group (match index 1).
        bits.bit(1); // merged[0] -> class copies the reference bank slot verbatim.
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let bank = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            1,
            1,
            &ref_taps,
            restoration_without_pc_wiener(),
        )
        .unwrap();

        assert_eq!(bank.classes.len(), 1);
        assert_eq!(bank.classes[0].match_index, 1);
        assert_eq!(bank.classes[0].coeffs.as_ref(), taps.as_slice());
    }

    #[test]
    fn luma_reference_match_counts_only_parses_without_taps() {
        let mut bits = Bits::default();
        bits.bit(1); // c=0 selects the reference group (match index 1).
        bits.bit(1); // merged[0]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let bank = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            1,
            1,
            &[],
            restoration_without_pc_wiener(),
        )
        .unwrap();

        assert_eq!(bank.classes.len(), 1);
        assert_eq!(bank.classes[0].match_index, 1);
        assert_eq!(
            bank.classes[0].coeffs.as_ref(),
            [0; WIENER_NS_LUMA_COEFFS].as_slice()
        );
    }

    #[test]
    fn luma_reference_match_without_retained_taps_fails_closed() {
        let ref_taps: [Option<&[i16]>; 1] = [None];
        let mut bits = Bits::default();
        bits.bit(1); // c=0 selects the reference group (match index 1).
        bits.bit(1); // merged[0]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let outcome = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            1,
            1,
            &ref_taps,
            restoration_without_pc_wiener(),
        );
        assert!(matches!(
            outcome,
            Err(crate::error::Error::Unimplemented {
                feature: "lr_temporal_reference_filter_match"
            })
        ));
    }

    #[test]
    fn luma_reference_filter_group_reads_selection_bit() {
        let mut bits = Bits::default();
        bits.bit(0); // keep c=0 in the predicted previous-class group, not the ref group.
        bits.bit(1); // merged[0]
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let bank = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            1,
            1,
            &[],
            restoration_without_pc_wiener(),
        )
        .unwrap();

        assert_eq!(r.consumed_bits(), 2);
        assert_eq!(bank.classes.len(), 1);
        assert_eq!(bank.classes[0].match_index, 0);
        assert!(bank.classes[0].merged);
    }

    #[test]
    fn luma_nonmerged_subset_zero_reads_present_taps() {
        let mut bits = Bits::default();
        bits.bit(0); // merged[0] == 0.
        bits.bit(0); // subset 0.
        bits.raw("01010010"); // tap 0: decode -23 from midpoint 8.
        bits.raw("01010010"); // tap 1.
        bits.raw("01010"); // tap 2.
        bits.raw("01010"); // tap 3.
        bits.raw("01010"); // tap 4.
        bits.raw("01010"); // tap 5.
        let data = bits.into_bytes();
        let mut r = reader(&data);
        let bank = parse_frame_wiener_ns_filter_for_test(
            &mut r,
            0,
            1,
            0,
            &[],
            restoration_without_pc_wiener(),
        )
        .unwrap();

        assert_eq!(bank.classes.len(), 1);
        let class = &bank.classes[0];
        assert!(!class.merged);
        assert_eq!(class.subset, Some(0));
        assert_eq!(&class.coeffs[..6], &[-3, 1, 1, -3, -1, 1]);
        assert!(class.coeffs[6..].iter().all(|&coeff| coeff == 0));
    }

    #[test]
    fn pc_wiener_group_is_sized_from_the_capped_reference_count() {
        let view = CoreSeqRestorationView {
            lr_pc_wiener_disabled: false,
            ..restoration_without_pc_wiener()
        };
        let mut bits = Bits::default();
        bits.bit(1); // c=0 leaves the predicted reference group.
        bits.bit(1); // and selects the sampled PC-Wiener group.
        bits.raw("0110"); // match index offset inside that group.
        bits.bit(1); // merged[0]
        let data = bits.into_bytes();
        let parse = |num_ref_filters| {
            let mut r = reader(&data);
            let bank =
                parse_frame_wiener_ns_filter_for_test(&mut r, 0, 1, num_ref_filters, &[], view);
            (bank.unwrap(), r.consumed_bits())
        };

        assert_eq!(parse(50), parse(47));
    }

    #[test]
    fn eof_inside_frame_bank_is_structured_error() {
        let mut r = reader(&[]);
        assert!(
            parse_frame_wiener_ns_filter_for_test(
                &mut r,
                0,
                1,
                0,
                &[],
                restoration_without_pc_wiener()
            )
            .is_err()
        );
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
            let plane = (next() % 3) as usize;
            let num_classes = (1 + next() % 16) as u8;
            let num_ref_filters = (next() % 64) as usize;
            let view = CoreSeqRestorationView {
                enable_restoration: true,
                lr_pc_wiener_disabled: next() & 1 == 1,
                lr_wiener_nonsep_disabled: false,
                lr_uv_pc_wiener_disabled: true,
                lr_uv_wiener_nonsep_disabled: false,
            };
            let len = 4 + (next() % 60) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let mut r = reader(&data);
            let result = parse_frame_wiener_ns_filter_for_test(
                &mut r,
                plane,
                num_classes,
                num_ref_filters,
                &[],
                view,
            );
            parsed += u32::from(result.is_ok());
        }
        assert!(parsed > 0);
    }

    #[test]
    fn no_reachable_group_count_combination_has_a_zero_sized_prediction_group() {
        for plane in 0..3usize {
            for num_classes in 1..=16usize {
                let classes = if plane > 0 { 1 } else { num_classes };
                for pc_wiener_disabled in [false, true] {
                    for num_ref_filters in 0..64usize {
                        let capped = capped_reference_filter_count(
                            plane,
                            classes,
                            num_ref_filters,
                            pc_wiener_disabled,
                        );
                        let counts = [
                            classes,
                            capped,
                            sampled_pc_wiener_filter_count(
                                plane,
                                classes,
                                capped,
                                pc_wiener_disabled,
                            ),
                        ];
                        assert!(
                            counts[most_probable_group(0, counts)] > 0,
                            "{plane} {num_classes} {num_ref_filters} {pc_wiener_disabled} {counts:?}"
                        );
                    }
                }
            }
        }
    }
}
