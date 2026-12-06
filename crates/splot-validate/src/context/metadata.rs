// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Metadata dispatch plus HDR, scan-type, and timecode metadata checks.

use super::*;

const LAYER_GLOBAL: u8 = 1;
const LAYER_CURRENT: u8 = 2;
const LAYER_VALUES: u8 = 3;

/// Bitstream-derived HDR targeting (AV2 § 6.16.3, § 6.16.5–6.16.6;
/// `docs/spec/av2/1.0.0/06-syntax-structures-semantics.md`). Repeated content
/// must agree when association sets intersect, regardless of targeting encoding.
/// Unspecified/reserved targeting and LAYER_CURRENT on a global OBU have no
/// concrete association; skipping them conservatively avoids false positives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HdrAssociation {
    /// `LAYER_GLOBAL` on a `GLOBAL_XLAYER_ID` OBU: "The metadata applies to all
    /// layers" (§ 6.16.3) — every embedded layer of every extended layer.
    Universal,
    /// `LAYER_GLOBAL` on a concrete OBU: "layers with matching obu_xlayer_id
    /// only" (§ 6.16.3) — every embedded layer of that extended layer.
    XLayerWide(ExtendedLayerId),
    /// Per-xlayer (`0..32`) 8-bit `muh_mlayer_map` masks: `LAYER_CURRENT` (the
    /// carrying OBU's own pair) or `LAYER_VALUES` (§ 6.16.3 / § 5.17.3). Never all zero.
    Masks([u8; 32]),
}

fn first_pair_in_masks(masks: &[u8; 32]) -> Option<(ExtendedLayerId, EmbeddedLayerId)> {
    for (x, &mask) in masks.iter().enumerate() {
        if mask != 0 {
            let x_u8 = u8::try_from(x).ok()?;
            let m = MLayerSet::from_mask(mask).iter().next()?;
            return Some((ExtendedLayerId::from_bits(x_u8), m));
        }
    }
    None
}

impl HdrAssociation {
    /// Returns `true` when the two association sets share at least one embedded
    /// layer — the condition under which § 6.16.5 / § 6.16.6 require the two
    /// units to "have the same content".
    pub(super) fn intersects(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Universal, _) | (_, Self::Universal) => true,
            (Self::XLayerWide(a), Self::XLayerWide(b)) => a == b,
            (Self::XLayerWide(x), Self::Masks(masks))
            | (Self::Masks(masks), Self::XLayerWide(x)) => masks[usize::from(x.get())] != 0,
            (Self::Masks(a), Self::Masks(b)) => a.iter().zip(b).any(|(ma, mb)| (ma & mb) != 0),
        }
    }

    /// Returns `true` when the association includes any embedded layer of
    /// `xlayer`, i.e. the record belongs to that extended layer's
    /// coded-video-sequence scope (drives the § 7.3.6 CLK pruning; a `Universal`
    /// record touches every layer, mirroring the global-record pruning of the
    /// other CVS-scoped stores).
    pub(super) fn touches_xlayer(&self, xlayer: ExtendedLayerId) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => masks[usize::from(xlayer.get())] != 0,
        }
    }

    /// The concrete extended layers this association enumerates (`Universal`
    /// applies to all layers and enumerates none).
    pub(super) fn concrete_xlayers(&self) -> XLayerSet {
        match self {
            Self::Universal => XLayerSet::default(),
            Self::XLayerWide(x) => {
                let mut set = XLayerSet::default();
                set.insert(*x);
                set
            }
            Self::Masks(masks) => {
                let mut set = XLayerSet::default();
                for (x, &mask) in masks.iter().enumerate() {
                    if mask != 0
                        && let Ok(x_u8) = u8::try_from(x)
                    {
                        set.insert(ExtendedLayerId::from_bits(x_u8));
                    }
                }
                set
            }
        }
    }

    /// The concrete per-xlayer embedded-layer masks this association names
    /// exactly, or `None` for `Universal` / `XLayerWide`.
    pub(super) fn explicit_masks(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Universal | Self::XLayerWide(_) => None,
            Self::Masks(masks) => Some(masks),
        }
    }

    /// Whether this association contains an embedded-layer pair. Used for both
    /// CI pairing (§ 6.16.7 / Annex E.4.2) and per-pair HDR establishment
    /// (§ 6.16.5–6.16.6); an already-established different pair does not suffice.
    pub(super) fn includes_embedded_pair(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
    ) -> bool {
        match self {
            Self::Universal => true,
            Self::XLayerWide(x) => *x == xlayer,
            Self::Masks(masks) => (masks[usize::from(xlayer.get())] & (1u8 << mlayer.get())) != 0,
        }
    }
}

/// The single concrete extended layer scoping a comparison between two
/// intersecting [`HdrAssociation`]s, for [`CvsTracker::defer_or_emit`] tagging.
/// When the intersection spans several extended layers — or only the all-layers
/// `Universal` pair, which enumerates none — `GLOBAL_XLAYER_ID` tags it instead,
/// reusing the documented any-CLK-drops approximation of
/// [`CvsTracker::flush_completed_tu`] (sound: it only drops comparisons).
pub(super) fn hdr_intersection_scope(a: &HdrAssociation, b: &HdrAssociation) -> ExtendedLayerId {
    let xlayers = match (a, b) {
        (HdrAssociation::Universal, HdrAssociation::Universal) => XLayerSet::default(),
        (HdrAssociation::Universal, other) | (other, HdrAssociation::Universal) => {
            other.concrete_xlayers()
        }
        (HdrAssociation::XLayerWide(x), _) | (_, HdrAssociation::XLayerWide(x)) => {
            let mut set = XLayerSet::default();
            set.insert(*x);
            set
        }
        (HdrAssociation::Masks(ma), HdrAssociation::Masks(mb)) => {
            let mut set = XLayerSet::default();
            for (x, (&a_mask, &b_mask)) in ma.iter().zip(mb).enumerate() {
                if (a_mask & b_mask) != 0
                    && let Ok(x_u8) = u8::try_from(x)
                {
                    set.insert(ExtendedLayerId::from_bits(x_u8));
                }
            }
            set
        }
    };
    if xlayers.len() == 1
        && let Some(only) = xlayers.iter().next()
    {
        only
    } else {
        GLOBAL_XLAYER_ID
    }
}

/// Describes an embedded-layer association the two intersecting
/// [`HdrAssociation`]s share, naming a concrete `(obu_xlayer_id, obu_mlayer_id)`
/// pair whenever one is enumerable so a cross-mode § 6.16.5 / § 6.16.6 finding
/// is intelligible.
pub(super) fn describe_hdr_intersection(a: &HdrAssociation, b: &HdrAssociation) -> String {
    let common_pair = match (a, b) {
        (HdrAssociation::Masks(ma), HdrAssociation::Masks(mb)) => {
            let mut inter = [0u8; 32];
            for ((dst, &am), &bm) in inter.iter_mut().zip(ma).zip(mb) {
                *dst = am & bm;
            }
            first_pair_in_masks(&inter)
        }
        (HdrAssociation::Masks(masks), HdrAssociation::XLayerWide(x))
        | (HdrAssociation::XLayerWide(x), HdrAssociation::Masks(masks)) => {
            MLayerSet::from_mask(masks[usize::from(x.get())])
                .iter()
                .next()
                .map(|m| (*x, m))
        }
        (HdrAssociation::Masks(masks), HdrAssociation::Universal)
        | (HdrAssociation::Universal, HdrAssociation::Masks(masks)) => first_pair_in_masks(masks),
        _ => None,
    };
    if let Some((xlayer, mlayer)) = common_pair {
        return format!(
            "embedded layer obu_xlayer_id {} / obu_mlayer_id {}",
            xlayer.get(),
            mlayer.get()
        );
    }
    match (a, b) {
        (HdrAssociation::XLayerWide(x), _) | (_, HdrAssociation::XLayerWide(x)) => {
            format!("every embedded layer of obu_xlayer_id {}", x.get())
        }
        _ => "all layers".to_owned(),
    }
}

/// Names a set of concrete `(obu_xlayer_id, obu_mlayer_id)` embedded-layer pairs for
/// a § 6.16.5 / § 6.16.6 first-coded-picture finding, so a unit late for a *subset*
/// of its targeted layers reports exactly which layers.
pub(super) fn describe_embedded_pairs(pairs: &[(ExtendedLayerId, EmbeddedLayerId)]) -> String {
    let names: Vec<String> = pairs
        .iter()
        .map(|(xlayer, mlayer)| {
            format!(
                "obu_xlayer_id {} / obu_mlayer_id {}",
                xlayer.get(),
                mlayer.get()
            )
        })
        .collect();
    format!("embedded layer(s) {}", names.join(", "))
}

/// One observed HDR CLL / MDCV unit's content within its coded-video-sequence
/// scope (AV2 § 6.16.5 / § 6.16.6), compared against every later unit of the
/// same metadata type whose [`HdrAssociation`] intersects this one.
#[derive(Debug)]
pub(super) struct HdrBaselineRecord {
    /// The unit's bitstream-derived embedded-layer association.
    pub(super) association: HdrAssociation,
    /// `true` for `metadata_hdr_mdcv()`, `false` for `metadata_hdr_cll()` —
    /// § 6.16.5 and § 6.16.6 state the rule identically but each binds only its
    /// own metadata type.
    pub(super) is_mdcv: bool,
    /// The parsed `metadata_hdr_cll()` / `metadata_hdr_mdcv()` payload, compared
    /// field-for-field against every later intersecting unit.
    pub(super) payload: MetadataPayload,
    /// Source byte offset of the OBU that produced this record.
    pub(super) offset: ByteOffset,
    /// Temporal unit ([`CvsTracker::tu_index`]) of this record's latest appearance,
    /// used by the exact § 7.3.6 CVS scoping (CLK pruning and deferral decisions).
    pub(super) tu_index: u64,
}

/// The parsed `muh_*` unit-header fields the stateful metadata observers consume
/// for one non-cancel metadata unit (AV2 § 5.17.2 / § 5.17.3 / § 6.16.3).
pub(super) struct MetadataUnitHeader<'a> {
    /// `muh_layer_idc` (short form: parsed from the 1-byte header; group form:
    /// per-unit).
    pub(super) layer_idc: u8,
    /// `muh_xlayer_map` (global group-form `LAYER_VALUES` only, § 5.17.3).
    pub(super) xlayer_map: Option<u32>,
    /// Every parsed `muh_mlayer_map` byte: one per set `muh_xlayer_map` bit when
    /// global, a single byte when local, empty for the short form (§ 5.17.3).
    pub(super) mlayer_maps: &'a [u8],
}

/// Derives the [`HdrAssociation`] of one non-cancel metadata unit from its
/// carrying OBU's layer ids and its `muh_*` layer targeting (AV2 § 6.16.3
/// per-`muh_layer_idc` modes; § 5.17.3 map layout). Returns `None` when the
/// association is not derivable from the bitstream (see [`HdrAssociation`]) or
/// when explicit `LAYER_VALUES` maps select no layer.
pub(super) fn derive_hdr_association(
    obu: &ObuEnvelope<'_>,
    header: &MetadataUnitHeader<'_>,
) -> Option<HdrAssociation> {
    let xlayer = obu.header.extended_layer_id;
    match header.layer_idc {
        LAYER_GLOBAL if xlayer.is_global() => Some(HdrAssociation::Universal),
        LAYER_GLOBAL => Some(HdrAssociation::XLayerWide(xlayer)),
        LAYER_CURRENT if !xlayer.is_global() => {
            let mut masks = [0u8; 32];
            masks[usize::from(xlayer.get())] = 1u8 << obu.header.embedded_layer_id.get();
            Some(HdrAssociation::Masks(masks))
        }
        LAYER_VALUES => {
            let mut masks = [0u8; 32];
            let mut any = false;
            if xlayer.is_global() {
                let xlayer_map = header.xlayer_map?;
                let mut maps = header.mlayer_maps.iter();
                for x in 0..31u8 {
                    if xlayer_map & (1 << x) == 0 {
                        continue;
                    }
                    let &mlayer_map = maps.next()?;
                    if mlayer_map != 0 {
                        masks[usize::from(x)] |= mlayer_map;
                        any = true;
                    }
                }
            } else if let [single] = header.mlayer_maps
                && *single != 0
            {
                masks[usize::from(xlayer.get())] = *single;
                any = true;
            }
            any.then_some(HdrAssociation::Masks(masks))
        }
        _ => None,
    }
}

impl ValidatorContext {
    /// Observes a metadata OBU (short or group form), feeding the § 6.16.5 / § 6.16.6
    /// HDR repeat-content baselines plus the scan-type and timecode consistency
    /// checks. A parse failure is silent, matching
    /// `observe_content_interpretation` — the stateless `MetadataSyntax` check owns
    /// failure reporting.
    pub(super) fn observe_metadata_short(
        &mut self,
        obu: &ObuEnvelope<'_>,
        short: &splot_core::headers::metadata::MetadataShortObu,
        report: &mut ValidationReport,
    ) {
        let Some(unit) = &short.unit else {
            return;
        };
        self.observe_metadata_unit(
            obu,
            &MetadataUnitHeader {
                layer_idc: short.muh_layer_idc,
                xlayer_map: None,
                mlayer_maps: &[],
            },
            unit,
            report,
        );
    }

    pub(super) fn observe_metadata_group(
        &mut self,
        obu: &ObuEnvelope<'_>,
        group: &splot_core::headers::metadata::MetadataGroupObu,
        report: &mut ValidationReport,
    ) {
        for group_unit in &group.units {
            let (Some(layer_idc), Some(unit)) = (group_unit.muh_layer_idc, &group_unit.unit) else {
                continue;
            };
            self.observe_metadata_unit(
                obu,
                &MetadataUnitHeader {
                    layer_idc,
                    xlayer_map: group_unit.muh_xlayer_map,
                    mlayer_maps: &group_unit.muh_mlayer_maps,
                },
                unit,
                report,
            );
        }
    }

    /// Runs the stateful checks for one parsed non-cancel metadata unit.
    pub(super) fn observe_metadata_unit(
        &mut self,
        obu: &ObuEnvelope<'_>,
        header: &MetadataUnitHeader<'_>,
        unit: &MetadataUnit,
        report: &mut ValidationReport,
    ) {
        self.check_hdr_repeat_content(obu, header, unit, report);
        if let MetadataPayload::ScanType(scan) = &unit.payload {
            self.check_scan_type_consistency(obu, *scan, report);
        }
        if let MetadataPayload::Timecode(timecode) = &unit.payload {
            let targeting = derive_hdr_association(obu, header);
            self.check_timecode_consistency(obu, timecode, targeting, report);
        }
    }

    /// Checks § 6.16.5–6.16.6 repeat content across intersecting layer associations.
    /// Cancellation does not erase the baseline; disjoint or underivable associations
    /// are not compared. Earlier-TU comparisons defer through CvsTracker so a later
    /// CLK can place them in different CVSs. First-picture placement is checked by
    /// Self::check_hdr_first_coded_picture.
    pub(super) fn check_hdr_repeat_content(
        &mut self,
        obu: &ObuEnvelope<'_>,
        header: &MetadataUnitHeader<'_>,
        unit: &MetadataUnit,
        report: &mut ValidationReport,
    ) {
        let is_mdcv = match unit.payload {
            MetadataPayload::HdrCll(_) => false,
            MetadataPayload::HdrMdcv(_) => true,
            _ => return,
        };
        let Some(association) = derive_hdr_association(obu, header) else {
            return;
        };
        let tu_index = self.cvs.tu_index;
        self.check_hdr_first_coded_picture(obu, &association, is_mdcv, report);
        for record in &self.hdr_baselines {
            if record.is_mdcv != is_mdcv
                || record.payload == unit.payload
                || !record.association.intersects(&association)
            {
                continue;
            }
            let (rule_id, spec_section, unit_name) = if is_mdcv {
                (
                    "metadata/hdr-mdcv-repeat-content-differs",
                    "6.16.6",
                    "metadata_hdr_mdcv",
                )
            } else {
                (
                    "metadata/hdr-cll-repeat-content-differs",
                    "6.16.5",
                    "metadata_hdr_cll",
                )
            };
            let diagnostic = Diagnostic::error(
                rule_id,
                format!(
                    "{unit_name} metadata associated with {} is repeated within the coded \
                     video sequence with different content (previous copy at byte {})",
                    describe_hdr_intersection(&record.association, &association),
                    record.offset
                ),
            )
            .with_spec_section(spec_section)
            .with_byte_offset(obu.offset);
            self.cvs.defer_or_emit(
                hdr_intersection_scope(&record.association, &association),
                record.tu_index,
                diagnostic,
                report,
            );
        }
        if let Some(record) = self
            .hdr_baselines
            .iter_mut()
            .find(|record| record.is_mdcv == is_mdcv && record.association == association)
        {
            record.payload = unit.payload.clone();
            record.offset = obu.offset;
            record.tu_index = tu_index;
        } else {
            self.hdr_baselines.push(HdrBaselineRecord {
                association,
                is_mdcv,
                payload: unit.payload.clone(),
                offset: obu.offset,
                tu_index,
            });
        }
    }

    /// Checks first-coded-picture placement independently for each explicitly
    /// named pair (§ 6.16.5–6.16.6, mirror 06-syntax-structures-semantics.md).
    /// A pair is late only if no prior same-type baseline established it and its
    /// first coded frame unit has ended. Suffix metadata inside that first unit
    /// is still on time. Universal/XLayerWide targeting and color inheritance
    /// remain conservatively unchecked because no exact first-picture pair is known.
    /// Same-TU first pictures emit eagerly; earlier-TU ones defer through CvsTracker
    /// because a later CLK can start a new CVS at the current temporal unit.
    pub(super) fn check_hdr_first_coded_picture(
        &mut self,
        obu: &ObuEnvelope<'_>,
        association: &HdrAssociation,
        is_mdcv: bool,
        report: &mut ValidationReport,
    ) {
        let Some(masks) = association.explicit_masks() else {
            return;
        };
        let current_tu = self.cvs.tu_index;
        let is_suffix_metadata = metadata_is_suffix(obu) == Some(true);
        let mut eager_late: Vec<(ExtendedLayerId, EmbeddedLayerId)> = Vec::new();
        let mut deferred_late: Vec<((ExtendedLayerId, EmbeddedLayerId), u64)> = Vec::new();
        for (x, &mask) in masks.iter().enumerate() {
            if mask == 0 {
                continue;
            }
            let Ok(x_u8) = u8::try_from(x) else {
                continue;
            };
            let xlayer = ExtendedLayerId::from_bits(x_u8);
            for mlayer in MLayerSet::from_mask(mask).iter() {
                let already_established = self.hdr_baselines.iter().any(|record| {
                    record.is_mdcv == is_mdcv
                        && record.association.includes_embedded_pair(xlayer, mlayer)
                });
                if already_established {
                    continue;
                }
                let Some(seen_tu) =
                    self.embedded_layer_first_picture_seen[x][usize::from(mlayer.get())]
                else {
                    continue;
                };
                let pair = (xlayer, mlayer);
                if seen_tu == current_tu {
                    if is_suffix_metadata
                        && self
                            .frame_unit
                            .completed_units_for_embedded_layer(xlayer, mlayer)
                            == 0
                    {
                        continue;
                    }
                    eager_late.push(pair);
                } else {
                    deferred_late.push((pair, seen_tu));
                }
            }
        }
        if eager_late.is_empty() && deferred_late.is_empty() {
            return;
        }
        let (rule_id, spec_section, unit_name) = if is_mdcv {
            (
                "metadata/hdr-mdcv-first-coded-picture",
                "6.16.6",
                "metadata_hdr_mdcv",
            )
        } else {
            (
                "metadata/hdr-cll-first-coded-picture",
                "6.16.5",
                "metadata_hdr_cll",
            )
        };
        let build = |late: &[(ExtendedLayerId, EmbeddedLayerId)]| {
            Diagnostic::error(
                rule_id,
                format!(
                    "{unit_name} metadata first establishes content for {} after that embedded \
                     layer's first coded picture of the coded video sequence; it shall be \
                     indicated at the first coded picture",
                    describe_embedded_pairs(late)
                ),
            )
            .with_spec_section(spec_section)
            .with_byte_offset(obu.offset)
        };
        if !eager_late.is_empty() {
            report.push(build(&eager_late));
        }
        for (pair, seen_tu) in deferred_late {
            self.cvs
                .defer_or_emit(pair.0, seen_tu, build(std::slice::from_ref(&pair)), report);
        }
    }
}
