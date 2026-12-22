// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Atlas availability and picture associations (AV2 §§ 6.8–6.9 and 7.3.8.4).

use std::sync::Arc;

use splot_core::annexb::{AnnexBObuCursor, ObuEnvelope};
use splot_core::bitio::BitReader;
use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegment, parse_scoped_atlas_segment};
use splot_core::headers::layer_config_record::{
    LcrGlobalInfo, LcrLocalInfo, LcrXlayerAtlasRef, LcrXlayerInfo,
};
use splot_core::headers::sequence::SequenceHeaderId;
use splot_core::obu::finish_obu_payload;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID};

use crate::{DecodeError, DecodeSourceIssue, Result};

type LocalRecord = (ByteOffset, Arc<LcrLocalInfo>);
pub(super) type GlobalRecord = (u64, ByteOffset, Arc<LcrGlobalInfo>);

pub_structs! {
    /// An immutable atlas description and its position in the input.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AtlasLayout {
        /// Offset of the atlas OBU header, in the stream or in the source given to [`ExternalAtlases::insert`].
        pub offset: ByteOffset,
        /// The caller supplied the OBU through [`ExternalAtlases`].
        pub external: bool,
        /// Parsed segment labels and geometry (§ 5.9).
        pub atlas: AtlasSegment,
    }
    /// The association between one decoded picture and one scoped atlas.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct AtlasAssociation {
        /// Extended layer that owns the atlas id; 31 is the global scope.
        pub scope: ExtendedLayerId,
        /// Id of the atlas in `scope`.
        pub atlas_id: u8,
        /// Offset of the layer configuration record that names the atlas; `None` for a multistream association.
        pub lcr_offset: Option<ByteOffset>,
        /// Label of the segment that shows the picture; `None` when the stream assigns none.
        pub segment_id: Option<u8>,
        segment_index: Option<usize>,
        /// Rendering priority from the layer configuration record (§ 6.8), lowest first; `None` when no record gives the picture a segment.
        pub priority_order: Option<u8>,
        /// Rendering method from the layer configuration record (§ 6.8), how the picture blends with earlier ones; `None` when no record gives the picture a segment.
        pub rendering_method: Option<u8>,
        /// Layout in effect for the picture; `None` when no OBU has supplied it.
        pub layout: Option<Arc<AtlasLayout>>,
    }
    /// Caller-supplied atlas OBUs for a new decode or a random access point.
    #[derive(Clone, Debug, Default)]
    pub struct ExternalAtlases { pub(super) scopes: Vec<Option<ScopedAtlases>> }
    #[derive(Clone, Debug, Default)]
    pub(super) struct ScopedAtlases { layouts: Option<Box<[Option<Arc<AtlasLayout>>; 8]>> }
    #[derive(Default, Clone)]
    pub(super) struct SequenceLcr {
        pub(super) local_parent: Option<u8>, local: Option<LocalRecord>, pub(super) global: Option<GlobalRecord>,
    }
    #[derive(Default)]
    pub(super) struct LayerAtlases {
        pub(super) layouts: ScopedAtlases, pub(super) local_ids: u8,
        records: Option<Box<[Option<LocalRecord>; 8]>>, sequences: Vec<SequenceLcr>, pub(super) active: SequenceLcr,
    }
}

impl AtlasAssociation {
    pub_getters! {
        "Returns the segment index in the attached layout, when available."
        #[must_use] const fn segment_index(&self) -> Option<usize> => self.segment_index;
    }
}

impl ExternalAtlases {
    /// Supplies one Annex B length-delimited atlas OBU.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub fn insert(&mut self, obu: &[u8], base_offset: ByteOffset) -> Result<()> {
        if base_offset.get().checked_add(obu.len() as u64).is_none() {
            return Err(invalid(
                base_offset,
                "B",
                "external atlas source offset overflows".into(),
            ));
        }
        let mut cursor = AnnexBObuCursor::new(obu, base_offset);
        let env = cursor
            .next_obu()
            .map_err(|err| parse_error(&err))?
            .ok_or_else(|| invalid(base_offset, "B", "expected one external atlas OBU".into()))?;
        if env.header.obu_type != splot_core::types::ObuType::AtlasSegment || cursor.has_remaining()
        {
            return Err(invalid(
                env.offset,
                "5.9",
                "expected exactly one external atlas OBU".into(),
            ));
        }
        let layout = AtlasLayout::parse(env, true)?;
        scope_mut(&mut self.scopes, env.header.extended_layer_id).store(layout);
        Ok(())
    }
}

impl From<ScopedAtlases> for LayerAtlases {
    fn from(layouts: ScopedAtlases) -> Self {
        Self {
            layouts,
            ..Self::default()
        }
    }
}

impl ScopedAtlases {
    def_fns! {
        pub(super) fn observe(&mut self, env: ObuEnvelope<'_>) -> Result<()> => { self.store(AtlasLayout::parse(env, false)?); Ok(()) };
        fn store(&mut self, layout: AtlasLayout) => { let id = usize::from(layout.atlas.atlas_segment_id); self.layouts.get_or_insert_with(Default::default)[id] = Some(Arc::new(layout)); };
        fn get(&self, id: u8) -> Option<&Arc<AtlasLayout>> => self.layouts.as_ref()?[usize::from(id)].as_ref();
        pub(super) fn msdo_associations(&self, xlayer: ExtendedLayerId, out: &mut Vec<AtlasAssociation>) => {
            let Some(layouts) = &self.layouts else { return };
            for layout in layouts.iter().flatten() {
                if let Some((index, id)) = layout.stream_segment(xlayer) {
                    out.push(AtlasAssociation {
                        scope: GLOBAL_XLAYER_ID, atlas_id: layout.atlas.atlas_segment_id, lcr_offset: None,
                        segment_id: Some(id), segment_index: Some(index), priority_order: None,
                        rendering_method: None, layout: Some(layout.clone()),
                    });
                }
            }
        };
        fn association(
            &self, atlas_id: u8, lcr_offset: ByteOffset, scope: ExtendedLayerId,
            xlayer: ExtendedLayerId, mlayer: EmbeddedLayerId, xlayer_info: Option<&LcrXlayerInfo>,
        ) -> Result<AtlasAssociation> => {
            let layout = self.get(atlas_id);
            let reference = xlayer_info.and_then(|info| {
                info.xlayer_atlas.or_else(|| {
                    let layer = info.embedded_layer_info.as_ref()?.layers.iter().find(|e| e.mlayer_index == mlayer.get())?;
                    Some(LcrXlayerAtlasRef {
                        atlas_segment_id: layer.atlas_segment_id?,
                        priority_order: layer.priority_order?,
                        rendering_method: layer.rendering_method?,
                    })
                })
            });
            let (segment_id, segment_index) = match (reference, layout) {
                (Some(r), Some(lay)) => {
                    let id = r.atlas_segment_id;
                    let idx = lay.atlas.label.segment_ids.iter().rposition(|lbl| *lbl == id).ok_or_else(|| {
                        invalid(if lay.external { lcr_offset } else { lcr_offset.max(lay.offset) }, "6.9.2", format!("atlas {atlas_id} has no segment with ID {id}"))
                    })?;
                    (Some(id), Some(idx))
                }
                (Some(r), None) => (Some(r.atlas_segment_id), None),
                (None, lay) => lay.and_then(|l| l.stream_segment(xlayer)).map_or((None, None), |(i, id)| (Some(id), Some(i))),
            };
            Ok(AtlasAssociation {
                scope, atlas_id, lcr_offset: Some(lcr_offset), segment_id, segment_index,
                priority_order: reference.map(|r| r.priority_order),
                rendering_method: reference.map(|r| r.rendering_method),
                layout: layout.cloned(),
            })
        };
    }
}

impl AtlasLayout {
    def_fns! {
        fn parse(env: ObuEnvelope<'_>, external: bool) -> Result<Self> => {
            if env.header.temporal_layer_id.get() != 0 || env.header.embedded_layer_id.get() != 0 {
                return Err(invalid(env.offset, "6.2.2", "atlas must use temporal and embedded layer zero".into()));
            }
            let mut reader = BitReader::new(env.payload, env.payload_offset());
            let atlas = parse_scoped_atlas_segment(&mut reader, env.header.extended_layer_id).map_err(|e| parse_error(&e))?;
            finish_obu_payload(&mut reader, env.payload, env.header.obu_type.is_extensible_obu()).map_err(|e| parse_error(&e))?;
            Ok(Self { offset: env.offset, external, atlas })
        };
        fn stream_segment(&self, xlayer: ExtendedLayerId) -> Option<(usize, u8)> => {
            let idx = match &self.atlas.mode_info {
                AtlasModeInfo::Multistream(i) | AtlasModeInfo::MultistreamAlpha(i) => i.segments.iter().position(|s| s.input_stream_id == xlayer.get()),
                AtlasModeInfo::Basic(i) => i.segments.iter().position(|s| s.input_stream_id == Some(xlayer.get())),
                _ => None,
            }?;
            self.atlas.label.segment_ids.get(idx).map(|&id| (idx, id))
        };
    }
}

impl SequenceLcr {
    pub(super) fn direct_global_for(&self, xlayer: ExtendedLayerId) -> bool {
        self.local_parent.is_none()
            && self
                .global
                .as_ref()
                .is_some_and(|(_, _, g)| g.xlayer_map & (1 << xlayer.get()) != 0)
    }
}

impl LayerAtlases {
    def_fns! {
        pub(super) fn has_local(&self, id: u8) -> bool => (1..=7).contains(&id) && self.local_ids & (1 << id) != 0;
        pub(super) fn observe_local_lcr(&mut self, offset: ByteOffset, info: LcrLocalInfo) -> Result<()> => {
            if let Some(id) = info.local_atlas_id && self.layouts.get(id).is_none() {
                return Err(invalid(offset, "7.3.8.4", format!("local LCR references unavailable atlas {id} in extended layer {}", info.xlayer_id)));
            }
            self.local_ids |= 1 << info.local_id;
            let id = usize::from(info.local_id);
            if info.local_atlas_id.is_some() || info.global_id != 0 {
                self.records.get_or_insert_with(Default::default)[id] = Some((offset, Arc::new(info)));
            } else if let Some(records) = &mut self.records {
                records[id] = None;
            }
            Ok(())
        };
        pub(super) fn bind(&mut self, seq: SequenceHeaderId, id: u8, globals: &[Option<GlobalRecord>; 8]) => {
            let idx = usize::from(seq.get());
            if id == 0 {
                if let Some(b) = self.sequences.get_mut(idx) { *b = SequenceLcr::default(); }
                return;
            }
            let local = self.records.as_ref().and_then(|r| r[usize::from(id)].clone());
            let local_parent = self.has_local(id).then(|| local.as_ref().map_or(0, |(_, r)| r.global_id));
            let global = globals[usize::from(local_parent.unwrap_or(id))].clone();
            if self.sequences.len() <= idx {
                if local_parent.is_none() && global.is_none() { return; }
                self.sequences.resize_with(idx + 1, SequenceLcr::default);
            }
            self.sequences[idx] = SequenceLcr { local_parent, local, global };
        };
        pub(super) fn binding(&self, seq: SequenceHeaderId) -> Option<&SequenceLcr> => self.sequences.get(usize::from(seq.get()));
        pub(super) fn activate(&mut self, seq: SequenceHeaderId) => { self.active = self.binding(seq).cloned().unwrap_or_default(); };
        pub(super) fn snapshot(
            &self, globals: &ScopedAtlases, msdo_stream: bool, xlayer: ExtendedLayerId,
            mlayer: EmbeddedLayerId, out: &mut Vec<AtlasAssociation>,
        ) -> Result<()> => {
            if let Some((_, off, rec)) = &self.active.global
                && rec.xlayer_map & (1u32 << xlayer.get()) != 0
                && (rec.global_atlas_id.is_some() || globals.get(0).is_some())
            {
                let info = rec.payloads.iter().find(|p| p.xlayer_id == xlayer.get());
                out.push(globals.association(rec.global_atlas_id.unwrap_or(0), *off, GLOBAL_XLAYER_ID, xlayer, mlayer, info.map(|p| &p.xlayer_info))?);
            } else if msdo_stream {
                globals.msdo_associations(xlayer, out);
            }
            if let Some((off, rec)) = &self.active.local && let Some(id) = rec.local_atlas_id {
                out.push(self.layouts.association(id, *off, xlayer, xlayer, mlayer, Some(&rec.xlayer_info))?);
            }
            Ok(())
        };
    }
}

def_fns! {
    pub(super) fn scope_mut[T: Default](scopes: &mut Vec<Option<T>>, id: ExtendedLayerId) -> &mut T => {
        let idx = usize::from(id.get());
        if scopes.len() <= idx { scopes.resize_with(idx + 1, || None); }
        scopes[idx].get_or_insert_with(T::default)
    };
    fn parse_error(err: &splot_core::Error) -> DecodeError => DecodeError::MalformedSource {
        issue: crate::stream_plan::issue_from_core_error(crate::DecodeSourceIssueKind::ObuPayloadParseError, None, err),
    };
    fn invalid(off: ByteOffset, sec: &'static str, msg: String) -> DecodeError => DecodeError::MalformedSource {
        issue: DecodeSourceIssue::obu_payload_parse(off, sec, msg),
    };
}
