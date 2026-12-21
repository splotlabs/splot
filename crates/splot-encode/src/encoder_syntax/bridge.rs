// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `OBU_BRIDGE_FRAME` encoder facade (§ 5.18.2, § 5.20.5.2, § 7.23):
//! deterministic bridge-frame reconstruction and reference-buffer update over
//! [`EncoderReferences`].

use std::sync::Arc;

use splot_core::headers::frame::FrameHeaderCore;
use splot_core::span::ByteOffset;
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_recon::{DecodedFrame, SharedFrame};

use super::EncoderReferences;
use super::{EncoderSyntaxError, Result, rule};
use splot_decode::codec_shared::pipeline::{derive_visible_luma_rect, frame_ref_update_from_core};
use splot_decode::codec_shared::prediction::inter::{
    MotionFieldHandle, bridge, hold_reference_slot, resolve_initial_frame_cdfs,
    validate_bridge_frame_core,
};

impl EncoderReferences {
    /// Reconstructs the `OBU_BRIDGE_FRAME` described by `core` against the
    /// current § 7.23 reference buffer by delegating to the decoder's
    /// deterministic `bridge::reconstruct` path (§ 5.20.5.2).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `core` is not a complete
    /// `OBU_BRIDGE_FRAME` header, the referenced slot is missing, the target
    /// size violates § 5.18.4.2 / § 6.17.2 scaling bounds, or reconstruction
    /// fails.
    #[cold]
    #[inline(never)]
    pub fn bridge_frame(&self, core: &FrameHeaderCore) -> Result<DecodedFrame<u16>> {
        if !core.is_bridge || core.obu_type != ObuType::BridgeFrame {
            return Err(EncoderSyntaxError::Unsupported(
                "bridge_frame requires an OBU_BRIDGE_FRAME header",
            ));
        }
        validate_bridge_frame_core(core).map_err(rule("bridge frame header"))?;
        let frame_size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing bridge frame size"))?;
        let ref_slot = core
            .bridge_frame_ref_idx
            .ok_or(EncoderSyntaxError::Unsupported(
                "bridge frame without bridge_frame_ref_idx",
            ))?;
        let source =
            hold_reference_slot(&self.state, ref_slot).map_err(rule("bridge reference slot"))?;
        let ref_size = source.info().coded_luma_size();
        let ref_w = ref_size.width() as u64;
        let ref_h = ref_size.height() as u64;
        let w = u64::from(frame_size.width);
        let h = u64::from(frame_size.height);
        if w > ref_w || h > ref_h || w * 2 < ref_w || h * 2 < ref_h {
            return Err(EncoderSyntaxError::Unsupported(
                "bridge frame size outside reference scaling bounds",
            ));
        }
        let partition = self
            .sequence
            .partition
            .ok_or(EncoderSyntaxError::Unsupported(
                "missing sequence partition config",
            ))?;
        let frame_is_intra = core
            .frame_is_intra
            .ok_or(EncoderSyntaxError::Unsupported("missing frame_is_intra"))?;
        let visible = derive_visible_luma_rect(&self.sequence, frame_size.width, frame_size.height)
            .map_err(rule("bridge visible rect"))?;
        bridge::reconstruct(
            self.backend,
            &source,
            partition,
            frame_is_intra,
            frame_size,
            visible,
            0,
            ByteOffset::new(0),
        )
        .map_err(rule("bridge reconstruction"))
    }

    /// Reconstructs the `OBU_BRIDGE_FRAME` described by `core` and applies the
    /// § 7.23 reference buffer update (inheriting initial CDFs, storing the
    /// § 7.2 zero-MV motion field when `enable_ref_frame_mvs` is on, and
    /// storing no CCSO grid), matching the decoder's `decode_bridge_frame`
    /// path bit-for-bit.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when [`Self::bridge_frame`] fails or the
    /// § 7.23 reference update cannot settle.
    #[cold]
    #[inline(never)]
    pub fn update_bridge(
        &mut self,
        core: &FrameHeaderCore,
        (mlayer, tlayer): (EmbeddedLayerId, TemporalLayerId),
    ) -> Result<SharedFrame<u16>> {
        let frame = self.bridge_frame(core)?;
        let frame_size = core
            .frame_size
            .ok_or(EncoderSyntaxError::Unsupported("missing bridge frame size"))?;
        let ref_slot = core
            .bridge_frame_ref_idx
            .ok_or(EncoderSyntaxError::Unsupported(
                "bridge frame without bridge_frame_ref_idx",
            ))?;
        let ref_slot_index = usize::try_from(ref_slot)
            .map_err(|_| EncoderSyntaxError::Unsupported("bridge_frame_ref_idx"))?;
        let reference_order_hint = self
            .state
            .header_state
            .slot_facts_or_default(ref_slot_index)
            .map(|f| f.order_hint)
            .ok_or(EncoderSyntaxError::Unsupported("bridge ref order hint"))?;
        let current_order_hint = core
            .display_order_hint()
            .ok_or(EncoderSyntaxError::Unsupported("missing bridge order hint"))?;
        let cdfs =
            resolve_initial_frame_cdfs(core, &self.sequence, &self.state, None, ByteOffset::new(0))
                .map_err(rule("bridge CDFs"))?;
        let stores_motion = core.refresh_frame_flags.is_some_and(|flags| flags != 0)
            && self
                .sequence
                .inter
                .as_ref()
                .is_some_and(|inter| inter.enable_ref_frame_mvs);
        let motion = if stores_motion {
            let partition = self
                .sequence
                .partition
                .ok_or(EncoderSyntaxError::Unsupported(
                    "missing sequence partition config",
                ))?;
            let frame_is_intra = core
                .frame_is_intra
                .ok_or(EncoderSyntaxError::Unsupported("missing frame_is_intra"))?;
            let sb_h4 = splot_decode::codec_shared::tile::frame_superblock_h4(
                partition.seq_sb_size(),
                frame_is_intra,
            );
            let single_hint = [Some(reference_order_hint)];
            let field = bridge::motion_field(
                frame_size,
                sb_h4,
                current_order_hint,
                reference_order_hint,
                &single_hint,
            )
            .ok_or(EncoderSyntaxError::Unsupported("bridge motion field"))?;
            Some(MotionFieldHandle::settled(field))
        } else {
            None
        };

        self.buffer.prepare_for_frame(core.obu_type, true);
        let update = frame_ref_update_from_core(core, ByteOffset::new(0), mlayer, tlayer)
            .map_err(rule("bridge reference update"))?;
        let index = (0..=self.frames.len())
            .find(|&index| !self.buffer.retains(index))
            .unwrap_or(self.frames.len());
        if index == self.frames.len() {
            self.frames.push(None);
        }
        let segment_ids = super::merge_frame_segment_ids(core, &[])?;
        let shared = SharedFrame::new(frame);
        self.frames[index] = Some((
            shared.share(),
            cdfs,
            motion,
            Arc::new(core.clone()),
            None,
            segment_ids,
            Arc::default(),
        ));
        self.buffer.update(index, &update, false);
        self.buffer.note_frame(core.obu_type, true, &update);
        self.leading = self.leading && !core.obu_type.is_regular_frame();
        self.settle()?;
        Ok(shared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::{
        BridgeFrameParams, EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles,
        KeyFrameTxParams, build_bridge_frame_header, build_encoder_sequence_header,
        build_key_frame_header,
    };
    use splot_core::headers::frame::FrameSize;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};
    use splot_recon::{
        BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneId,
        PlaneRect, PlaneSize,
    };

    fn patterned_u16_frame(
        width: usize,
        height: usize,
        bit_depth: BitDepth,
        pixel_format: PixelFormat,
    ) -> DecodedFrame<u16> {
        let storage_w = width.next_multiple_of(8);
        let storage_h = height.next_multiple_of(8);
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bit_depth,
            pixel_format,
            PlaneSize::new(width, height).unwrap(),
            PlaneRect::new(0, 0, width, height).unwrap(),
        )
        .unwrap()
        .with_storage_luma_size(PlaneSize::new(storage_w, storage_h).unwrap())
        .unwrap();
        let mut ws = CurrentFrameWorkspace::new(info, 0u16).unwrap();
        let max_val = (1u16 << bit_depth.bits()) - 1;
        let sub_x = usize::from(pixel_format.subsampling_x());
        let sub_y = usize::from(pixel_format.subsampling_y());
        for (plane, pw, ph, bias) in [
            (PlaneId::Y, storage_w, storage_h, 19usize),
            (PlaneId::U, storage_w >> sub_x, storage_h >> sub_y, 73),
            (PlaneId::V, storage_w >> sub_x, storage_h >> sub_y, 131),
        ] {
            let mut samples = Vec::with_capacity(pw * ph);
            for y in 0..ph {
                for x in 0..pw {
                    samples.push(((x * 7 + y * 13 + bias) % usize::from(max_val)) as u16);
                }
            }
            ws.write_rect_with(
                splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto)
                    .unwrap()
                    .backend(),
                plane,
                PlaneRect::new(0, 0, pw, ph).unwrap(),
                &samples,
                pw,
            )
            .unwrap();
        }
        ws.freeze().unwrap()
    }

    #[test]
    fn encoder_references_bridge_chains_over_256px_and_updates_dpb() {
        for (bit_depth_idc, bit_depth, chroma_idc, pixel_format) in [
            (
                BitDepthIdc::Eight,
                BitDepth::Eight,
                ChromaFormatIdc::Yuv420,
                PixelFormat::Yuv420,
            ),
            (
                BitDepthIdc::Ten,
                BitDepth::Ten,
                ChromaFormatIdc::Yuv444,
                PixelFormat::Yuv444,
            ),
        ] {
            let params = EncoderStreamParams {
                width: 320,
                height: 200,
                bit_depth: bit_depth_idc,
                chroma: chroma_idc,
                sb_size: SuperblockSize::Block64x64,
                tools: EncoderToolFlags {
                    ref_frame_mvs: true,
                    ..EncoderToolFlags::default()
                },
            };
            let seq = build_encoder_sequence_header(&params).unwrap();
            let view = seq.clone();
            let mut refs = EncoderReferences::new(&seq).unwrap();

            let key_core = build_key_frame_header(
                &view,
                96,
                0,
                &FrameFilterParams::default(),
                KeyFrameTxParams::default(),
                &FrameTiles::default(),
            )
            .unwrap();
            let start = refs.frame_start(&key_core).unwrap();
            let tile = crate::encoder_syntax::IntraTileSyntax::with_start(
                &seq, &key_core, &refs, &start, 0,
            )
            .unwrap()
            .finish()
            .unwrap()
            .1;
            let key_frame = patterned_u16_frame(320, 200, bit_depth, pixel_format);
            refs.update(
                &key_core,
                key_frame,
                &start,
                &[tile],
                &[],
                (EmbeddedLayerId::BASE, TemporalLayerId::BASE),
            )
            .unwrap();

            let b1 = build_bridge_frame_header(
                &view,
                refs.header_view(),
                &BridgeFrameParams::in_place(0, FrameSize::new(160, 100)),
            )
            .unwrap();
            let preview1 = refs.bridge_frame(&b1.core).unwrap();
            let committed1 = refs
                .update_bridge(&b1.core, (EmbeddedLayerId::BASE, TemporalLayerId::BASE))
                .unwrap();
            assert_eq!(committed1.get(), &preview1);
            assert_eq!(refs.header_view().valid_facts(0).unwrap().width, 160);
            assert_eq!(refs.header_view().valid_facts(0).unwrap().height, 100);

            let mut b2_params = BridgeFrameParams::in_place(0, FrameSize::new(120, 80));
            b2_params.overwrite_refresh_flags = Some(1 << 2);
            let b2 = build_bridge_frame_header(&view, refs.header_view(), &b2_params).unwrap();
            let committed2 = refs
                .update_bridge(&b2.core, (EmbeddedLayerId::BASE, TemporalLayerId::BASE))
                .unwrap();
            assert_eq!(
                committed2.get().coded_luma_size(),
                PlaneSize::new(120, 80).unwrap()
            );
            assert_eq!(refs.header_view().valid_facts(0).unwrap().width, 160);
            assert_eq!(refs.header_view().valid_facts(2).unwrap().width, 120);
            assert_eq!(refs.header_view().valid_facts(2).unwrap().height, 80);
            assert_eq!(refs.header_view().valid_facts(2).unwrap().base_q_idx, 96);

            assert!(refs.bridge_frame(&key_core).is_err());
        }
    }
}
