// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Atlas metadata in inspect and decode reports.

use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};
use splot_core::headers::atlas_segment::AtlasSegment;
use splot_decode::{AtlasAssociation, DecodeFrameSummary};

#[derive(Serialize)]
pub(super) struct AtlasSegmentView {
    atlas_id: u8,
    mode: u32,
    explicit_segment_ids: bool,
    segment_ids: Vec<u8>,
}

impl AtlasSegmentView {
    pub(super) fn new(a: AtlasSegment) -> Self {
        Self {
            atlas_id: a.atlas_segment_id,
            mode: a.mode.idc(),
            explicit_segment_ids: a.label.signaled_atlas_segment_ids,
            segment_ids: a.label.segment_ids,
        }
    }
}

pub(super) struct PictureAtlasView<'a>(&'a [AtlasAssociation], u8, u8);
impl<'a> PictureAtlasView<'a> {
    pub(super) fn of<T>(f: &'a DecodeFrameSummary<T>) -> Option<Self> {
        (!f.atlas_associations.is_empty()).then(|| {
            Self(
                &f.atlas_associations,
                f.extended_layer_id.get(),
                f.embedded_layer_id.get(),
            )
        })
    }
}
impl Serialize for PictureAtlasView<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut m = ser.serialize_map(Some(3))?;
        ser_kv!(m; "extended_layer_id" => self.1, "embedded_layer_id" => self.2, "associations" => self.0.iter().map(AssocView).collect::<Vec<_>>());
        m.end()
    }
}

struct AssocView<'a>(&'a AtlasAssociation);
impl Serialize for AssocView<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let (a, mut m) = (self.0, ser.serialize_map(Some(8))?);
        ser_kv!(m; "scope_xlayer_id" => a.scope.get(), "atlas_id" => a.atlas_id, "lcr_offset" => a.lcr_offset.map(splot_core::span::ByteOffset::get), "segment_id" => a.segment_id, "segment_index" => a.segment_index(), "priority_order" => a.priority_order, "rendering_method" => a.rendering_method, "layout" => a.layout.as_deref().map(LayoutView));
        m.end()
    }
}

struct LayoutView<'a>(&'a splot_decode::AtlasLayout);
impl Serialize for LayoutView<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let (l, mut m) = (self.0, ser.serialize_map(Some(5))?);
        ser_kv!(m; "byte_offset" => l.offset.get(), "external" => l.external, "mode" => l.atlas.mode.idc(), "explicit_segment_ids" => l.atlas.label.signaled_atlas_segment_ids, "segment_ids" => &l.atlas.label.segment_ids);
        m.end()
    }
}
