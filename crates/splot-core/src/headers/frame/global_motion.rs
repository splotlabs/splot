// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.18.9 global-motion parameters and subexponential decoding.

use super::get_ref_frames::{RESTRICTED_OH, RESTRICTED_ORDER_HINT, get_relative_dist};
use super::info::FrameType;
use super::ref_state::ReferenceHeaderState;
use crate::bitio::BitReader;
use crate::error::{GlobalMotionErrorKind, Result};
use crate::math::{round2_signed, round2_unsigned};
use crate::syntax::{SyntaxObserver, SyntaxReader};
#[doc(hidden)]
pub const WARPEDMODEL_PREC_BITS: u32 = 16;
#[doc(hidden)]
pub const GM_ALPHA_PREC_BITS: u32 = 10;
#[doc(hidden)]
pub const GM_TRANS_PREC_BITS: u32 = 3;
const GM_ABS_ALPHA_BITS: u32 = 9;
const GM_ABS_TRANS_BITS: u32 = 14;
#[doc(hidden)]
pub const GM_ALPHA_MAX: i32 = (1i32 << GM_ABS_ALPHA_BITS) - 1;
#[doc(hidden)]
pub const GM_TRANS_MAX: i32 = (1i32 << GM_ABS_TRANS_BITS) - 1;
#[doc(hidden)]
pub const GLOBAL_PARAM_K: u32 = 3;
/// `REFS_PER_FRAME` (AV2 § 3): per-frame `GmType` / `gm_params` table size.
pub const REFS_PER_FRAME: usize = 7;
/// One frame's § 7.23 `SavedGmParams[slot]` table.
pub type SavedGlobalMotionParams = [[i32; 6]; REFS_PER_FRAME];
/// One frame's § 7.23 `SavedOrderHints[slot]` table.
pub type SavedGlobalMotionOrderHints = [u32; REFS_PER_FRAME];
/// `Default_Warp_Params[6]` (AV2 § 7): identity warp model.
pub const DEFAULT_WARP_PARAMS: [i32; 6] = [
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
    0,
    0,
    1 << WARPEDMODEL_PREC_BITS,
];
pub_enums! {
    /// Warp model kind selected for one reference by § 5.18.9.1.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum GmType {
        /// The reference has no global motion.
        Identity,
        /// Rotation, zoom and translation.
        RotZoom,
        /// All six parameters are signaled.
        Affine,
    }
    /// Coverage stop reason for the § 5.18.9.1 inter global-motion parse.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum GlobalMotionStop {
        /// The state of the reference that `our_ref` selects is not known.
        RefNumTotalRefsUnmodeled,
        /// The order hint of a reference is not known.
        OrderHintsUnmodeled,
    }
}
pub_structs! {
    /// Cross-frame § 7.23 state consumed by the inter `global_motion_params()` arm.
    #[derive(Debug, Clone, Copy)]
    pub struct GlobalMotionReferenceState<'a> {
        /// `OrderHint` of the current frame.
        pub order_hint: u32,
        /// Reference slots with their saved global motion.
        pub state: &'a ReferenceHeaderState,
    }
    /// Parsed § 5.18.9.1 inter global-motion state.
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct GlobalMotionParams {
        /// `use_global_motion`; without it, all models are the identity.
        pub use_global_motion: bool,
        /// Reference that supplies the prediction; `NumTotalRefs` selects the default parameters.
        pub our_ref: Option<u32>,
        /// Reason that the parse is not complete; `None` for a complete parse.
        pub stop: Option<GlobalMotionStop>,
        /// Model for each entry of `ref_frame_idx`; the others are the identity.
        pub references: [GlobalMotionRef; REFS_PER_FRAME],
    }
    /// One reference's parsed warp model (AV2 § 5.18.9.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct GlobalMotionRef {
        /// Kind of the model.
        pub gm_type: GmType,
        /// Two translations and a 2x2 matrix, with 16 fraction bits.
        pub gm_params: [i32; 6],
    }
    /// Inputs consumed by the § 5.18.9.1 inter global-motion parser.
    #[derive(Debug, Clone, Copy)]
    #[expect(
        missing_docs,
        reason = "the other fields are syntax elements and variables that § 5.18.9.1 uses"
    )]
    pub struct GlobalMotionInput<'a> {
        pub frame_is_intra: bool, pub frame_type: FrameType, pub enable_global_motion: bool,
        pub num_total_refs: u32, pub ref_frame_idx: &'a [u32],
        /// `None` when it is not known; the parse can then stop early.
        pub reference_state: Option<GlobalMotionReferenceState<'a>>,
    }
}
enum_labels! {
    /// Stable snake-case label.
    GmType.label { Self::Identity => "identity", Self::RotZoom => "rotzoom", Self::Affine => "affine" }
    /// Stable snake-case label.
    GlobalMotionStop.label { Self::RefNumTotalRefsUnmodeled => "ref_num_total_refs_unmodeled", Self::OrderHintsUnmodeled => "order_hints_unmodeled" }
}
impl GmType {
    /// Numeric `GmType` value (AV2 § 3).
    pub const fn value(self) -> u8 {
        self as u8
    }
}
impl GlobalMotionRef {
    /// Identity warp model (`GmType = IDENTITY`, `DEFAULT_WARP_PARAMS`).
    pub const fn identity() -> Self {
        Self {
            gm_type: GmType::Identity,
            gm_params: DEFAULT_WARP_PARAMS,
        }
    }
}
/// Parses `global_motion_params()` (AV2 § 5.18.9.1).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or [`Error::InvalidGlobalMotion`](crate::error::Error::InvalidGlobalMotion).
pub fn parse_global_motion_params(
    reader: &mut BitReader<'_>,
    input: &GlobalMotionInput<'_>,
) -> Result<GlobalMotionParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_global_motion_params_with_reader(sr, input)
    })
}
fn fail_gm<T, O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    kind: GlobalMotionErrorKind,
) -> Result<T> {
    let err = invalid_global_motion(sr.reader(), kind);
    sr.fail_here(None, err)
}
pub(crate) fn parse_global_motion_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: &GlobalMotionInput<'_>,
) -> Result<GlobalMotionParams> {
    use GlobalMotionErrorKind as K;
    sr.in_struct("global_motion_params", Some("5.18.9.1"), |sr| {
        let mut references = [GlobalMotionRef::identity(); REFS_PER_FRAME];
        let use_gm = sr.read_flag_or(
            !input.frame_is_intra && input.enable_global_motion,
            "use_global_motion",
            "FrameIsIntra || !enable_global_motion",
            false,
        )?;
        if !use_gm {
            return Ok(GlobalMotionParams {
                use_global_motion: false,
                our_ref: None,
                stop: None,
                references,
            });
        }
        let our_ref = if input.frame_type == FrameType::Switch {
            sr.inferred_u64(
                "our_ref",
                "FrameType == SWITCH_FRAME",
                u64::from(input.num_total_refs),
            );
            input.num_total_refs
        } else {
            sr.read_ns("our_ref", input.num_total_refs.saturating_add(1))?
        };
        let done = |stop, references| {
            Ok(GlobalMotionParams {
                use_global_motion: true,
                our_ref: Some(our_ref),
                stop,
                references,
            })
        };
        let count = usize::try_from(input.num_total_refs).unwrap_or(usize::MAX);
        if count > REFS_PER_FRAME || input.ref_frame_idx.len() < count {
            return fail_gm(sr, K::ReferenceCountOutOfRange);
        }
        if count == 0 {
            return done(None, references);
        }
        let Some(state) = input.reference_state else {
            return done(
                Some(if our_ref == input.num_total_refs {
                    GlobalMotionStop::OrderHintsUnmodeled
                } else {
                    GlobalMotionStop::RefNumTotalRefsUnmodeled
                }),
                references,
            );
        };
        let (mut base_params, mut base_distance) = (DEFAULT_WARP_PARAMS, 1);
        if our_ref != input.num_total_refs {
            let Ok(our_idx) = usize::try_from(our_ref) else {
                return fail_gm(sr, K::ReferenceCountOutOfRange);
            };
            let ref_idx = mapped_reference_slot(sr.reader(), input.ref_frame_idx, our_idx, state)
                .map_err(|err| {
                let _ = sr.fail_here::<()>(None, err);
                invalid_global_motion(sr.reader(), K::ReferenceSlotOutOfRange)
            })?;
            let Some(facts) = state.state.slot_facts_or_default(ref_idx) else {
                return done(Some(GlobalMotionStop::RefNumTotalRefsUnmodeled), references);
            };
            let our_hint = order_hint_to_spec(sr.reader(), facts.order_hint)?;
            if our_hint == RESTRICTED_OH {
                return fail_gm(sr, K::OurReferenceRestricted);
            }
            let saved_count = facts.num_total_refs;
            if usize::try_from(saved_count).unwrap_or(usize::MAX) > REFS_PER_FRAME {
                return fail_gm(sr, K::ReferenceCountOutOfRange);
            }
            if saved_count > 0 {
                let their_ref = sr.read_ns("their_ref", saved_count)? as usize;
                let (saved_hints, saved_gm) = state.state.saved_gm_for(ref_idx);
                let (Some(&bp), Some(&raw_hint)) =
                    (saved_gm.get(their_ref), saved_hints.get(their_ref))
                else {
                    return fail_gm(sr, K::ReferenceCountOutOfRange);
                };
                base_params = bp;
                let saved_hint = order_hint_to_spec(sr.reader(), raw_hint)?;
                if saved_hint == RESTRICTED_OH {
                    return fail_gm(sr, K::SavedReferenceRestricted);
                }
                base_distance = get_relative_dist(our_hint, saved_hint);
            }
        }
        let cur_hint = order_hint_to_spec(sr.reader(), state.order_hint)?;
        for (ref_idx, (reference, &slot)) in references
            .iter_mut()
            .zip(input.ref_frame_idx.iter())
            .take(count)
            .enumerate()
        {
            let Some(slot) = usize::try_from(slot)
                .ok()
                .filter(|&s| s < state.state.active_len())
            else {
                return fail_gm(sr, K::ReferenceSlotOutOfRange);
            };
            let Some(facts) = state.state.slot_facts_or_default(slot) else {
                return done(Some(GlobalMotionStop::OrderHintsUnmodeled), references);
            };
            let oh = order_hint_to_spec(sr.reader(), facts.order_hint)?;
            let dist = get_relative_dist(cur_hint, oh);
            if dist == 0 || oh == RESTRICTED_OH {
                continue;
            }
            let prev = scale_warp_model(base_params, base_distance, dist);
            sr.in_loop_item("ref", ref_idx, |sr| {
                let gm_type = if !sr.read_flag("is_global")? {
                    GmType::Identity
                } else if sr.read_flag("is_rot_zoom")? {
                    GmType::RotZoom
                } else {
                    GmType::Affine
                };
                reference.gm_type = gm_type;
                if gm_type == GmType::Identity {
                    return Ok(());
                }
                let mut read_p = |idx: usize, name| {
                    sr.read_subexp(name, |r| read_global_param(r, idx, prev[idx]))
                };
                reference.gm_params[2] = read_p(2, "gm_params[2]")?;
                reference.gm_params[3] = read_p(3, "gm_params[3]")?;
                if gm_type == GmType::Affine {
                    reference.gm_params[4] = read_p(4, "gm_params[4]")?;
                    reference.gm_params[5] = read_p(5, "gm_params[5]")?;
                } else {
                    (reference.gm_params[4], reference.gm_params[5]) =
                        (-reference.gm_params[3], reference.gm_params[2]);
                }
                reference.gm_params[0] = read_p(0, "gm_params[0]")?;
                reference.gm_params[1] = read_p(1, "gm_params[1]")?;
                Ok(())
            })?;
        }
        done(None, references)
    })
}
fn mapped_reference_slot(
    reader: &BitReader<'_>,
    ref_frame_idx: &[u32],
    logical_ref: usize,
    state: GlobalMotionReferenceState<'_>,
) -> Result<usize> {
    let slot = *ref_frame_idx.get(logical_ref).ok_or_else(|| {
        invalid_global_motion(reader, GlobalMotionErrorKind::ReferenceCountOutOfRange)
    })?;
    usize::try_from(slot)
        .ok()
        .filter(|&s| s < state.state.active_len())
        .ok_or_else(|| {
            invalid_global_motion(reader, GlobalMotionErrorKind::ReferenceSlotOutOfRange)
        })
}
fn order_hint_to_spec(reader: &BitReader<'_>, raw: u32) -> Result<i32> {
    if raw == RESTRICTED_ORDER_HINT {
        Ok(RESTRICTED_OH)
    } else {
        i32::try_from(raw)
            .map_err(|_| invalid_global_motion(reader, GlobalMotionErrorKind::OrderHintOutOfRange))
    }
}
/// `PrevGmParams` of a reference with order hint `ref_hint` (§ 5.18.9.1).
pub fn base_prediction(
    order_hint: u32,
    ref_hint: u32,
    (base_params, base_distance): ([i32; 6], i32),
) -> Option<[i32; 6]> {
    let (current, hint) = (
        i32::try_from(order_hint).ok()?,
        i32::try_from(ref_hint).ok()?,
    );
    let dist = get_relative_dist(current, hint);
    (dist != 0 && hint != RESTRICTED_OH).then(|| scale_warp_model(base_params, base_distance, dist))
}
/// `scale_warp_model()` from AV2 § 5.18.9.1.
pub fn scale_warp_model(
    base_params: [i32; 6],
    mut base_distance: i32,
    mut distance: i32,
) -> [i32; 6] {
    if base_distance == 0 {
        return DEFAULT_WARP_PARAMS;
    }
    if base_distance < 0 {
        (base_distance, distance) = (-base_distance, -distance);
    }
    let (div_shift, div_factor) = resolve_positive_divisor(base_distance as u32);
    let mut params = DEFAULT_WARP_PARAMS;
    for i in 0..6 {
        let center = DEFAULT_WARP_PARAMS[i];
        let input =
            (i64::from(base_params[i]) - i64::from(center)).clamp(-(1 << 22) + 1, (1 << 22) - 1);
        let scaled = round2_signed(input * div_factor, div_shift);
        let (shift, limit) = if i < 2 {
            (WARPEDMODEL_PREC_BITS - GM_TRANS_PREC_BITS, GM_TRANS_MAX)
        } else {
            (WARPEDMODEL_PREC_BITS - GM_ALPHA_PREC_BITS, GM_ALPHA_MAX)
        };
        let out = round2_signed(scaled * i64::from(distance), shift)
            .clamp(-i64::from(limit), i64::from(limit))
            << shift;
        params[i] = center + out as i32;
    }
    params
}
fn resolve_positive_divisor(denominator: u32) -> (u32, i64) {
    let n = denominator.ilog2();
    let excess = u64::from(denominator) - (1u64 << n);
    let index = if n > 7 {
        round2_unsigned(excess, n - 7)
    } else {
        excess << (7 - n)
    };
    let divisor = 128 + index;
    (n + 9, ((65_536 + divisor / 2) / divisor) as i64)
}
fn invalid_global_motion(
    reader: &BitReader<'_>,
    kind: GlobalMotionErrorKind,
) -> crate::error::Error {
    crate::error::Error::InvalidGlobalMotion {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind,
    }
}
/// Reads `read_global_param(ref, idx)` (AV2 § 5.18.9.2).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or [`Error::InvalidNs`](crate::error::Error::InvalidNs).
pub fn read_global_param(
    reader: &mut BitReader<'_>,
    idx: usize,
    prev_gm_param: i32,
) -> Result<i32> {
    let (prec_bits, mx) = if idx < 2 {
        (GM_TRANS_PREC_BITS, GM_TRANS_MAX)
    } else {
        (GM_ALPHA_PREC_BITS, GM_ALPHA_MAX)
    };
    let prec_diff = WARPEDMODEL_PREC_BITS - prec_bits;
    let is_scale = (idx % 3) == 2;
    let (round, sub) = if is_scale {
        (1i32 << WARPEDMODEL_PREC_BITS, 1i32 << prec_bits)
    } else {
        (0, 0)
    };
    let decoded = decode_signed_subexp_with_ref(
        reader,
        -mx,
        mx + 1,
        (prev_gm_param >> prec_diff) - sub,
        GLOBAL_PARAM_K,
    )?;
    Ok((decoded << prec_diff) + round)
}
/// `decode_signed_subexp_with_ref(low, high, r, k)` (AV2 § 5.18.9.3).
///
/// # Errors
/// Propagates truncated subexp reads or degenerate `ns(0)`.
pub fn decode_signed_subexp_with_ref(
    reader: &mut BitReader<'_>,
    low: i32,
    high: i32,
    r: i32,
    k: u32,
) -> Result<i32> {
    Ok(
        decode_unsigned_subexp_with_ref(
            reader,
            high.saturating_sub(low),
            r.saturating_sub(low),
            k,
        )?
        .saturating_add(low),
    )
}
/// `decode_unsigned_subexp_with_ref(mx, r, k)` (AV2 § 5.18.9.4).
///
/// # Errors
/// Propagates truncated subexp reads or degenerate `ns(0)`.
pub fn decode_unsigned_subexp_with_ref(
    reader: &mut BitReader<'_>,
    mx: i32,
    r: i32,
    k: u32,
) -> Result<i32> {
    let v = decode_subexp(reader, mx, k)?;
    let r = r.clamp(0, mx.saturating_sub(1));
    if r <= mx / 2 {
        Ok(inverse_recenter(r, v))
    } else {
        Ok(mx
            .wrapping_sub(1)
            .wrapping_sub(inverse_recenter(mx.wrapping_sub(1).wrapping_sub(r), v)))
    }
}
/// `decode_subexp(numSyms, k)` (AV2 § 5.18.9.5).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) or [`Error::InvalidNs`](crate::error::Error::InvalidNs).
pub fn decode_subexp(reader: &mut BitReader<'_>, num_syms: i32, k: u32) -> Result<i32> {
    let (num_syms_u, mut i, mut mk) = (u32::try_from(num_syms).unwrap_or(0), 0u32, 0u32);
    loop {
        let b2 = if i == 0 {
            k
        } else {
            k.saturating_add(i).saturating_sub(1)
        };
        let a = 1u32 << b2.min(31);
        if num_syms_u <= mk.saturating_add(a.saturating_mul(3)) {
            let final_bits = reader.read_ns(num_syms_u - mk)?;
            return i32::try_from(final_bits.saturating_add(mk))
                .map_err(|_| invalid_subexp_value(reader));
        }
        if reader.read_flag()? {
            i = i.saturating_add(1);
            mk = mk.saturating_add(a);
        } else {
            let bits = reader.read_bits(b2)?;
            return i32::try_from(bits.saturating_add(mk))
                .map_err(|_| invalid_subexp_value(reader));
        }
    }
}
/// `inverse_recenter(r, v)` (AV2 § 5.18.9.6).
pub fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > r.wrapping_mul(2) {
        v
    } else if v & 1 != 0 {
        r.wrapping_sub((v.wrapping_add(1)) >> 1)
    } else {
        r.wrapping_add(v >> 1)
    }
}
fn invalid_subexp_value(reader: &BitReader<'_>) -> crate::error::Error {
    crate::error::Error::InvalidNs {
        offset: reader.byte_offset(),
        bit_offset: reader.bit_offset(),
        kind: crate::error::NsErrorKind::SubexpOverflow,
    }
}
#[cfg(test)]
mod tests {
    use super::super::ref_state::{IDENTITY_GLOBAL_MOTION, RefSlotFacts, RefSlotState};
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    fn base_input(refs: &[u32]) -> GlobalMotionInput<'_> {
        GlobalMotionInput {
            frame_is_intra: false,
            frame_type: FrameType::Inter,
            enable_global_motion: true,
            num_total_refs: u32::try_from(refs.len()).unwrap(),
            ref_frame_idx: refs,
            reference_state: None,
        }
    }
    fn parse_with_state(raw: &str, state: &ReferenceHeaderState) -> Result<GlobalMotionParams> {
        let mut input = base_input(&[0]);
        input.reference_state = Some(GlobalMotionReferenceState {
            order_hint: 2,
            state,
        });
        parse_global_motion_params(&mut reader_at_zero(&bits_bytes(|b| b.raw(raw))), &input)
    }
    fn state_with_slot0(oh: u32, nref: u32) -> ReferenceHeaderState {
        let mut rs = ReferenceHeaderState::empty(1);
        let mut f = RefSlotFacts::minimal(64, 64, oh);
        f.num_total_refs = nref;
        rs.slots[0] = RefSlotState::Valid(f);
        rs
    }
    #[test]
    fn subexp_models_gating_stops_and_errors() {
        for (r, v, exp) in [
            (0, 0, 0),
            (5, 12, 12),
            (5, 3, 3),
            (5, 4, 7),
            (10, 7, 6),
            (16383, 1, 16382),
        ] {
            assert_eq!(inverse_recenter(r, v), exp);
        }
        for (raw, n, k, exp, used) in [
            ("101", 10, 3, 5, 3),
            ("0110", 100, 3, 6, 4),
            ("10010", 100, 3, 10, 5),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (decode_subexp(&mut r, n, k).unwrap(), r.consumed_bits()),
                (exp, used)
            );
        }
        assert!(matches!(
            decode_subexp(&mut reader_at_zero(&[0xFF]), 0, 3),
            Err(Error::InvalidNs { .. })
        ));
        assert!(matches!(
            decode_subexp(&mut reader_at_zero(&[]), 100, 3),
            Err(Error::UnexpectedEof { .. })
        ));
        for (raw, n, rv, k, exp) in [("01", 9, 4, 1, 3), ("100", 9, 8, 1, 6)] {
            assert_eq!(
                decode_unsigned_subexp_with_ref(
                    &mut reader_at_zero(&bits_bytes(|b| b.raw(raw))),
                    n,
                    rv,
                    k
                )
                .unwrap(),
                exp
            );
        }
        for (raw, lo, hi, rv, k, exp) in [("01", -4, 5, 0, 1, -1), ("01", 10, 15, 10, 1, 11)] {
            let v = decode_signed_subexp_with_ref(
                &mut reader_at_zero(&bits_bytes(|b| b.raw(raw))),
                lo,
                hi,
                rv,
                k,
            )
            .unwrap();
            assert!(v == exp && (lo..hi).contains(&v));
        }
        for (raw, idx, prev, exp) in [
            ("0001", 0, 0, -8192),
            ("0000", 2, 1 << WARPEDMODEL_PREC_BITS, 65536),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (
                    read_global_param(&mut r, idx, prev).unwrap(),
                    r.consumed_bits()
                ),
                (exp, 4)
            );
        }
        assert!(matches!(
            read_global_param(&mut reader_at_zero(&[]), 0, 0),
            Err(Error::UnexpectedEof { .. })
        ));
        let _ =
            decode_signed_subexp_with_ref(&mut reader_at_zero(&[0; 4]), i32::MIN, i32::MAX, 0, 1);
        let _ = decode_unsigned_subexp_with_ref(
            &mut reader_at_zero(&[0; 4]),
            i32::MAX,
            i32::MAX - 1,
            1,
        );
        let _ = decode_unsigned_subexp_with_ref(&mut reader_at_zero(&[0; 4]), 8, i32::MIN, 1);
        assert_eq!(
            (
                scale_warp_model(DEFAULT_WARP_PARAMS, 3, -7),
                GmType::Identity.value(),
                GmType::RotZoom.value(),
                GmType::Affine.value()
            ),
            (DEFAULT_WARP_PARAMS, 0, 1, 2)
        );
        let rs = state_with_slot0(1, 0);
        for (raw, ty) in [
            ("110", GmType::Identity),
            ("11110000000000000000", GmType::RotZoom),
            ("1110000000000000000000000000", GmType::Affine),
        ] {
            let gm = parse_with_state(raw, &rs).unwrap();
            assert_eq!(
                (
                    gm.stop,
                    gm.references[0].gm_type,
                    gm.references[0].gm_params
                ),
                (None, ty, DEFAULT_WARP_PARAMS)
            );
        }
        assert!(matches!(
            parse_with_state("1111", &rs),
            Err(Error::UnexpectedEof { .. })
        ));
        assert!(matches!(
            parse_with_state("1", &state_with_slot0(u32::MAX, 0)),
            Err(Error::InvalidGlobalMotion {
                kind: GlobalMotionErrorKind::OurReferenceRestricted,
                ..
            })
        ));
        let saved = [131_072, 65_536, 65_600, 256, -256, 65_600];
        let mut rs_saved = state_with_slot0(1, 1);
        let mut saved_gm = IDENTITY_GLOBAL_MOTION.1;
        saved_gm[0] = saved;
        rs_saved.set_saved_gm(1, false, (IDENTITY_GLOBAL_MOTION.0, saved_gm));
        let gm = parse_with_state("10110000000000000000", &rs_saved).unwrap();
        assert_eq!(
            (
                gm.our_ref,
                gm.references[0].gm_type,
                gm.references[0].gm_params
            ),
            (Some(0), GmType::RotZoom, saved)
        );
        let mut rs_bad = state_with_slot0(1, 1);
        let mut hints = IDENTITY_GLOBAL_MOTION.0;
        hints[0] = u32::MAX;
        rs_bad.set_saved_gm(1, false, (hints, IDENTITY_GLOBAL_MOTION.1));
        assert!(matches!(
            parse_with_state("1", &rs_bad),
            Err(Error::InvalidGlobalMotion {
                kind: GlobalMotionErrorKind::SavedReferenceRestricted,
                ..
            })
        ));
        assert!(matches!(
            parse_with_state("10011100", &state_with_slot0(1, 3)),
            Err(Error::UnexpectedEof { .. })
        ));
        let (mut intra, mut disabled) = (base_input(&[0, 1]), base_input(&[0, 1]));
        (intra.frame_is_intra, disabled.enable_global_motion) = (true, false);
        for input in [intra, disabled] {
            let mut r = reader_at_zero(&[0xFF]);
            let gm = parse_global_motion_params(&mut r, &input).unwrap();
            assert_eq!(
                (
                    gm.use_global_motion,
                    gm.our_ref,
                    gm.stop,
                    gm.references[0],
                    r.consumed_bits()
                ),
                (false, None, None, GlobalMotionRef::identity(), 0)
            );
        }
        for (raw, refs, ft, use_gm, our_ref, stop, used) in [
            (
                "1",
                &[0u32; 0][..],
                FrameType::Inter,
                true,
                Some(0),
                None,
                1u64,
            ),
            ("0", &[0, 1], FrameType::Inter, false, None, None, 1),
            (
                "111",
                &[0, 1],
                FrameType::Inter,
                true,
                Some(2),
                Some(GlobalMotionStop::OrderHintsUnmodeled),
                3,
            ),
            (
                "10",
                &[3, 5],
                FrameType::Inter,
                true,
                Some(0),
                Some(GlobalMotionStop::RefNumTotalRefsUnmodeled),
                2,
            ),
            (
                "1",
                &[0, 1, 2],
                FrameType::Switch,
                true,
                Some(3),
                Some(GlobalMotionStop::OrderHintsUnmodeled),
                1,
            ),
            (
                "11",
                &[4],
                FrameType::Inter,
                true,
                Some(1),
                Some(GlobalMotionStop::OrderHintsUnmodeled),
                2,
            ),
            (
                "10",
                &[4],
                FrameType::Inter,
                true,
                Some(0),
                Some(GlobalMotionStop::RefNumTotalRefsUnmodeled),
                2,
            ),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            let mut input = base_input(refs);
            input.frame_type = ft;
            let gm = parse_global_motion_params(&mut r, &input).unwrap();
            assert_eq!(
                (gm.use_global_motion, gm.our_ref, gm.stop, r.consumed_bits()),
                (use_gm, our_ref, stop, used)
            );
            assert!(
                gm.references
                    .iter()
                    .all(|m| *m == GlobalMotionRef::identity())
            );
        }
        assert!(matches!(
            parse_global_motion_params(&mut reader_at_zero(&[]), &base_input(&[0, 1])),
            Err(Error::UnexpectedEof { .. })
        ));
        let d_eof = bits_bytes(|b| tbits! { b; f(0, 7), bit(1) });
        let mut r = reader_at_zero(&d_eof);
        r.read_bits(7).unwrap();
        assert!(matches!(
            parse_global_motion_params(&mut r, &base_input(&[0, 1, 2, 3, 4, 5, 6])),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn global_motion_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..64),
            num_syms in any::<i32>(), k in 0u32..=20,
            low in -100_000i32..100_000, span in 1i32..200_000,
            r_val in -200_000i32..200_000, idx in 0usize..6, prev in any::<i32>(),
            flags in any::<(bool, bool, bool)>(), ref_count in 0usize..=7, ref_seed in any::<u32>(),
        ) {
            let _ = decode_subexp(&mut reader_at_zero(&data), num_syms, k);
            let _ = decode_signed_subexp_with_ref(&mut reader_at_zero(&data), low, low + span, r_val, k);
            let _ = read_global_param(&mut reader_at_zero(&data), idx, prev);
            let _ = inverse_recenter(r_val, prev);
            let refs: Vec<u32> = (0..ref_count).map(|i| ref_seed.wrapping_add(i as u32) % 16).collect();
            let input = GlobalMotionInput {
                frame_is_intra: flags.0, frame_type: if flags.1 { FrameType::Switch } else { FrameType::Inter },
                enable_global_motion: flags.2, num_total_refs: ref_count as u32, ref_frame_idx: &refs, reference_state: None,
            };
            let _ = parse_global_motion_params(&mut reader_at_zero(&data), &input);
        }
    }
}
