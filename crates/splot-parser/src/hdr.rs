// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Diagnostic HDR declarations and their scope (AV2 § 6.16.3, § 6.16.5 and § 6.16.6).

use crate::EffectiveContentInterpretation as Content;
use splot_core::annexb::ObuEnvelope;
use splot_core::headers::metadata::{
    MetadataHdrCll, MetadataHdrMdcv, MetadataPayload, MetadataType,
};
use splot_core::headers::sequence::{MAX_NUM_MLAYERS, MAX_NUM_TLAYERS, SequenceHeader};
use splot_core::hls_state::ancillary::{
    METADATA_LAYER_CURRENT, METADATA_LAYER_VALUES, MetadataPersistence as Persistence,
};
use splot_core::obu::{ObuHeader, ObuPayload, ParsedObu, PayloadStatus};
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId as M, ExtendedLayerId as X, TemporalLayerId as T};

/// The syntax that supplied one HDR value. Offsets exclude the Annex B length prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdrOrigin {
    /// Offset of the first header byte.
    pub offset: ByteOffset,
    /// Number of bytes in the header and payload.
    pub size: u32,
    /// Source OBU type and layer identifiers.
    pub header: ObuHeader,
    /// Zero-based index in a group. A short OBU has no index.
    pub group_index: Option<usize>,
    /// Prefix or suffix placement.
    pub suffix: bool,
    /// Raw layer scope.
    pub layer_idc: u8,
    /// Raw persistence mode.
    pub persistence_idc: u8,
    /// Extended layer mask for an explicit global group.
    pub xlayer_map: Option<u32>,
    /// Embedded layer mask for the queried extended layer.
    pub mlayer_map: Option<u8>,
}

/// A declaration can remain readable when its effect is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdrDeclaration<V> {
    /// Raw syntax values, before any interpretation of unspecified fields.
    pub value: V,
    /// Source of the declaration.
    pub origin: HdrOrigin,
    /// Layer that supplied this value through color inheritance, if any.
    pub inherited_from: Option<M>,
}

impl HdrDeclaration<MetadataHdrCll> {
    /// MaxCLL and MaxFALL in cd/m². Zero signals no upper bound (§ 6.16.5).
    pub fn light_bounds(&self) -> [Option<u16>; 2] {
        [self.value.max_cll, self.value.max_fall].map(|v| (v != 0).then_some(v))
    }
}

impl HdrDeclaration<MetadataHdrMdcv> {
    /// Minimum and maximum in 0.0001 cd/m² units. Unspecified codes give None (§ 6.16.6).
    pub fn luminance_codes(&self) -> [Option<u32>; 2] {
        let (min, max) = (self.value.luminance_min, self.value.luminance_max);
        [
            (1..=50_000).contains(&min).then_some(min),
            (50_000..=100_000_000).contains(&max).then_some(max),
        ]
    }

    /// The three primaries in stream order, then the white point, in 0.00002 units.
    /// Each x or y coordinate can be unspecified independently (§ 6.16.6).
    pub fn chromaticities(&self) -> [[Option<u16>; 2]; 4] {
        let d = &self.value;
        core::array::from_fn(|i| {
            let (x, y) = if i == 3 {
                (d.white_point_chromaticity_x, d.white_point_chromaticity_y)
            } else {
                (d.primary_chromaticity_x[i], d.primary_chromaticity_y[i])
            };
            [
                (5..=37000).contains(&x).then_some(x),
                (5..=42000).contains(&y).then_some(y),
            ]
        })
    }
}

/// Why a declaration cannot establish an effective value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HdrUncertainty {
    /// Missing layer, sequence or content interpretation context.
    Context,
    /// An external source must supply the layer scope.
    ExternalScope,
    /// Reserved scope or persistence mode.
    Reserved,
    /// Enhanced persistence can update part of a value. No HDR field merge is defined.
    Enhanced,
    /// A metadata OBU did not parse completely.
    Malformed(ByteOffset),
    /// The temporal unit exceeded the bound on pending HDR operations.
    Limit(ByteOffset),
    /// Frame-only metadata has no unambiguous frame boundary.
    Frame,
}

/// One independent HDR field at the end of a temporal unit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HdrStatus<V> {
    /// No declaration applies.
    Absent,
    /// The value follows from the observed syntax. The validator checks consistency.
    Effective(HdrDeclaration<V>),
    /// The syntax cannot establish an effective value.
    Unresolved {
        /// Cause of the uncertainty.
        reason: HdrUncertainty,
        /// Available source syntax, if known.
        declaration: Option<HdrDeclaration<V>>,
    },
}

/// Effective HDR metadata for one layer. The values do not measure decoded samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HdrMetadata {
    /// Content light level metadata.
    pub content_light: HdrStatus<MetadataHdrCll>,
    /// Mastering display color volume.
    pub mastering_display: HdrStatus<MetadataHdrMdcv>,
}

impl HdrMetadata {
    pub(crate) fn unknown(reason: HdrUncertainty) -> Self {
        Self {
            content_light: HdrStatus::Unresolved {
                reason,
                declaration: None,
            },
            mastering_display: HdrStatus::Unresolved {
                reason,
                declaration: None,
            },
        }
    }
}

#[derive(Debug)]
struct Field<V> {
    global: Option<HdrDeclaration<V>>,
    local: Option<HdrDeclaration<V>>,
}

impl<V> Default for Field<V> {
    fn default() -> Self {
        Self {
            global: None,
            local: None,
        }
    }
}
impl<V: Copy> Field<V> {
    fn apply(&mut self, value: V, origin: HdrOrigin) {
        let declaration = Some(HdrDeclaration {
            value,
            origin,
            inherited_from: None,
        });
        if Persistence::from_idc(origin.persistence_idc) == Persistence::Global {
            self.global = declaration;
            self.local = None;
        } else {
            self.local = declaration;
        }
    }
    fn expire(&mut self) {
        self.local
            .take_if(|d| Persistence::from_idc(d.origin.persistence_idc) == Persistence::No);
    }
    fn status(&self, inherited_from: Option<M>, uncertain: bool) -> HdrStatus<V> {
        let Some(mut d) = self.local.or(self.global) else {
            return HdrStatus::Absent;
        };
        d.inherited_from = inherited_from;
        let reason = match (
            d.origin.layer_idc,
            Persistence::from_idc(d.origin.persistence_idc),
        ) {
            (0, _) => HdrUncertainty::ExternalScope,
            (METADATA_LAYER_CURRENT, _) if d.origin.header.extended_layer_id.is_global() => {
                HdrUncertainty::Context
            }
            (METADATA_LAYER_VALUES, _) if d.origin.mlayer_map.is_none() => HdrUncertainty::Reserved,
            (4.., _) | (_, Persistence::Reserved) => HdrUncertainty::Reserved,
            (_, Persistence::Enhanced) => HdrUncertainty::Enhanced,
            (_, Persistence::No) if uncertain => HdrUncertainty::Frame,
            _ => return HdrStatus::Effective(d),
        };
        HdrStatus::Unresolved {
            reason,
            declaration: Some(d),
        }
    }
}

#[derive(Debug, Default)]
struct Fields {
    uncertain: bool,
    cll: Field<MetadataHdrCll>,
    mdcv: Field<MetadataHdrMdcv>,
}

#[derive(Debug, Clone, Copy)]
enum Change {
    Light(MetadataHdrCll),
    Display(MetadataHdrMdcv),
    Cancel(MetadataType),
}

#[derive(Debug, Default, Clone, Copy)]
struct Frame {
    previous: Option<ByteOffset>,
    last: Option<(ByteOffset, T)>,
    uncertain: bool,
}

impl Frame {
    fn includes(&self, origin: HdrOrigin, t: T) -> bool {
        let Some((offset, layer)) = self.last else {
            return self.uncertain;
        };
        layer == t
            && if origin.suffix {
                origin.offset > offset
            } else {
                origin.offset < offset && self.previous.is_none_or(|p| origin.offset > p)
            }
    }
}

#[derive(Debug, Default)]
struct Layer {
    limits: Option<(M, T)>,
    fields: Vec<Fields>,
    frames: [Frame; MAX_NUM_MLAYERS],
    pending: Vec<(HdrOrigin, Change)>,
    failure: Option<HdrUncertainty>,
    pending_failure: Option<HdrUncertainty>,
    reset: bool,
}

#[derive(Default, Debug)]
pub(crate) struct HdrState {
    layers: [Layer; 31],
}

impl HdrState {
    pub(crate) fn reset_layer(&mut self, x: X) {
        if let Some(layer) = self.layers.get_mut(usize::from(x.get())) {
            layer.reset = true;
        }
    }
    pub(crate) fn frame(&mut self, obu: &ObuEnvelope<'_>, boundary: Option<crate::FrameBoundary>) {
        let h = obu.header;
        let Some(layer) = self.layers.get_mut(usize::from(h.extended_layer_id.get())) else {
            return;
        };
        let frame = &mut layer.frames[usize::from(h.embedded_layer_id.get())];
        match boundary {
            Some(crate::FrameBoundary::OpensNewUnit) => {
                frame.previous = frame.last.map(|(o, _)| o);
                frame.last = Some((obu.offset, h.temporal_layer_id));
            }
            Some(crate::FrameBoundary::ContinuesUnit) => {}
            _ => frame.uncertain = true,
        }
    }
    pub(crate) fn observe(&mut self, obu: &ObuEnvelope<'_>, payload: Option<&ObuPayload<'_>>) {
        let x = obu.header.extended_layer_id;
        let mut record = |group_index,
                          suffix,
                          layer_idc,
                          persistence_idc,
                          xlayer_map: Option<u32>,
                          maps: &[u8],
                          change: Change| {
            for (id, layer) in (0u8..).zip(&mut self.layers) {
                if (!x.is_global() && x.get() != id) || layer.pending_failure.is_some() {
                    continue;
                }
                let index = if let Some(mask) = xlayer_map {
                    let bit = 1u32 << id;
                    if mask & bit == 0 {
                        continue;
                    }
                    (mask & (bit - 1)).count_ones() as usize
                } else {
                    0
                };
                let origin = HdrOrigin {
                    offset: obu.offset,
                    size: obu.size,
                    header: obu.header,
                    group_index,
                    suffix,
                    layer_idc,
                    persistence_idc,
                    xlayer_map,
                    mlayer_map: maps.get(index).copied(),
                };
                if layer.pending.len() >= 1024 {
                    layer.pending_failure = Some(HdrUncertainty::Limit(obu.offset));
                } else {
                    layer.pending.push((origin, change));
                }
            }
        };
        match payload {
            Some(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::MetadataShort(s)),
                tail: Some(Ok(())),
            }) => {
                if let Some(change) = change(s.metadata_type, s.muh_cancel_flag, s.unit.as_ref()) {
                    record(
                        None,
                        s.metadata_is_suffix,
                        s.muh_layer_idc,
                        s.muh_persistence_idc,
                        None,
                        &[],
                        change,
                    );
                }
            }
            Some(ObuPayload {
                syntax: PayloadStatus::Parsed(ParsedObu::MetadataGroup(g)),
                tail: Some(Ok(())),
            }) => {
                for (i, u) in g.units.iter().enumerate() {
                    if let Some(change) =
                        change(u.metadata_type, u.muh_cancel_flag, u.unit.as_ref())
                    {
                        record(
                            Some(i),
                            g.metadata_is_suffix,
                            u.muh_layer_idc.unwrap_or_default(),
                            u.muh_persistence_idc.unwrap_or_default(),
                            u.muh_xlayer_map,
                            &u.muh_mlayer_maps,
                            change,
                        );
                    }
                }
            }
            _ => {
                for (id, layer) in (0u8..).zip(&mut self.layers) {
                    if x.is_global() || x.get() == id {
                        layer.pending_failure = Some(HdrUncertainty::Malformed(obu.offset));
                    }
                }
            }
        }
    }
}
fn change(
    ty: MetadataType,
    cancel: bool,
    unit: Option<&splot_core::headers::metadata::MetadataUnit>,
) -> Option<Change> {
    if cancel && matches!(ty, MetadataType::HdrCll | MetadataType::HdrMdcv) {
        return Some(Change::Cancel(ty));
    }
    match &unit?.payload {
        MetadataPayload::HdrCll(c) => Some(Change::Light(*c)),
        MetadataPayload::HdrMdcv(d) => Some(Change::Display(*d)),
        _ => None,
    }
}

impl HdrState {
    pub(crate) fn finish(&mut self, x: X, header: Option<&SequenceHeader>) {
        let Some(layer) = self.layers.get_mut(usize::from(x.get())) else {
            return;
        };
        let frames = core::mem::take(&mut layer.frames);
        if core::mem::take(&mut layer.reset) {
            layer.fields.clear();
            layer.failure = None;
        }
        if let Some(reason) = layer.pending_failure.take() {
            layer.failure = Some(reason);
        }
        layer.limits = header.map(|s| (s.general.max_mlayer_id, s.general.max_tlayer_id));
        let Some(seq) = header.filter(|_| layer.failure.is_none()) else {
            layer.pending.clear();
            return;
        };
        for f in &mut layer.fields {
            f.cll.expire();
            f.mdcv.expire();
        }
        let g = &seq.general;
        for (origin, change) in layer.pending.drain(..) {
            let global = Persistence::from_idc(origin.persistence_idc) == Persistence::Global;
            for f in &mut layer.fields {
                match change {
                    Change::Cancel(MetadataType::HdrCll) => f.cll.local = None,
                    Change::Cancel(MetadataType::HdrMdcv) => f.mdcv.local = None,
                    Change::Light(_) if global => f.cll.global = None,
                    Change::Display(_) if global => f.mdcv.global = None,
                    _ => {}
                }
            }
            if matches!(change, Change::Cancel(_)) {
                continue;
            }
            if layer.fields.is_empty() {
                layer
                    .fields
                    .resize_with(MAX_NUM_MLAYERS * MAX_NUM_TLAYERS, Fields::default);
            }
            let source = origin.header.embedded_layer_id;
            for m in 0..=g.max_mlayer_id.get() {
                let mid = M::from_bits(m);
                let frame = frames[usize::from(m)];
                match origin.layer_idc {
                    METADATA_LAYER_CURRENT
                        if !origin.header.extended_layer_id.is_global() && source != mid =>
                    {
                        continue;
                    }
                    METADATA_LAYER_VALUES
                        if origin.mlayer_map.is_some_and(|mask| {
                            mask & (1 << m) == 0 || !g.mlayer_dependency_map.depends_on(mid, source)
                        }) =>
                    {
                        continue;
                    }
                    _ => {}
                }
                for t in 0..=g.max_tlayer_id.get() {
                    let tid = T::from_bits(t);
                    if !g.tlayer_dependency_map.depends_on(
                        mid,
                        tid,
                        origin.header.temporal_layer_id,
                    ) {
                        continue;
                    }
                    if Persistence::from_idc(origin.persistence_idc) == Persistence::No
                        && !frame.includes(origin, tid)
                    {
                        continue;
                    }
                    let f = &mut layer.fields[slot(mid, tid)];
                    f.uncertain = frame.uncertain;
                    match change {
                        Change::Light(v) => f.cll.apply(v, origin),
                        Change::Display(v) => f.mdcv.apply(v, origin),
                        Change::Cancel(_) => {}
                    }
                }
            }
        }
    }

    pub(crate) fn effective(&self, x: X, m: M, t: T, content: &Content<'_>) -> HdrMetadata {
        let Some(layer) = self.layers.get(usize::from(x.get())) else {
            return HdrMetadata::unknown(HdrUncertainty::Context);
        };
        if let Some(reason) = layer.failure {
            return HdrMetadata::unknown(reason);
        }
        if layer
            .limits
            .is_none_or(|(max_m, max_t)| m > max_m || t > max_t)
        {
            return HdrMetadata::unknown(HdrUncertainty::Context);
        }
        let chain = match content {
            Content::Signaled { inherited_from, .. }
            | Content::Unspecified { inherited_from, .. } => inherited_from,
            Content::Unavailable => return HdrMetadata::unknown(HdrUncertainty::Context),
        };
        let mut content_light = HdrStatus::Absent;
        let mut mastering_display = HdrStatus::Absent;
        for source in core::iter::once(m).chain(chain.iter().copied()) {
            let Some(f) = layer.fields.get(slot(source, t)) else {
                break;
            };
            let inherited = (m != source).then_some(source);
            if content_light == HdrStatus::Absent {
                content_light = f.cll.status(inherited, f.uncertain);
            }
            if mastering_display == HdrStatus::Absent {
                mastering_display = f.mdcv.status(inherited, f.uncertain);
            }
        }
        HdrMetadata {
            content_light,
            mastering_display,
        }
    }
}
fn slot(m: M, t: T) -> usize {
    usize::from(m.get()) * MAX_NUM_TLAYERS + usize::from(t.get())
}
