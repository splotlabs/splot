// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! A streaming decoder: send temporal units, take pictures that share the decoder's sample storage.

mod composition;
pub use composition::{
    AtlasComposite, AtlasCompositionError, AtlasCompositor, AtlasResamplingFilter,
    AtlasSampleInputs, AtlasSampleSource, AtlasSourceMap, ParseAtlasResamplingFilterError,
    ResamplingFunction,
};

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use splot_core::headers::content_interpretation::ContentInterpretation;
use splot_core::headers::frame::FrameType;
use splot_core::headers::metadata::MetadataUnit;
use splot_core::ivf::IvfHeader;
use splot_core::simd::{SelectedBackend, SimdBackend, SimdPolicy};
use splot_core::span::ByteOffset;
use splot_core::types::TemporalLayerId;
use splot_parallel::{FrameDelay, ThreadCount};
use splot_recon::{
    BitDepth, DecodedFrame, DecodedFrameInfo, PixelFormat, PlaneId, PlanePool, PlaneRef,
};

use crate::bitstream::byte_stream::{SourceUnit, UnitBytes, UnitSource, fill_buffer};
#[cfg(feature = "block-evidence")]
use crate::block_evidence::{BlockEvidenceCapture, BlockEvidenceRequest, BlockEvidenceState};
use crate::error::{DecodeError, DecoderStateError, Result};
use crate::pipeline::frame_store::{CodedFrameObserver, DecodeObserver};
use crate::pipeline::{ActiveFilmGrain, DecodeSession, PipelineDecodedFrame, PipelineFrame};
use crate::{
    DecodeLimitName, DecodeLimits, DecodeOptions, EmbeddedLayerId, EmbeddedLayerSelection,
    ExtendedLayerId, ExtendedLayerSelection, OperatingPointSelection, TemporalLayerSelection,
};

const MAX_OUTPUTS_PER_UNIT: usize = 2 * splot_core::headers::sequence::MAX_REF_FRAMES + 2;

macro_rules! with_setters {
    ($($doc:literal $method:ident($field:ident: $ty:ty);)*) => {$(
        #[doc = $doc] #[must_use]
        pub const fn $method(mut self, $field: $ty) -> Self { self.$field = $field; self }
    )*};
}
macro_rules! def_fns {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) -> $t $b def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) -> $t { $b } def_fns! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n($($a)*) $b def_fns! { $($r)* } };
}
pub_structs! {
    /// How a [`Decoder`] runs.
    #[derive(Clone, Copy, Debug, Default)]
    #[non_exhaustive]
    pub struct DecoderSettings {
        /// Worker threads that decode; `Auto`, the default, uses one per available logical core.
        pub threads: ThreadCount,
        /// Most frames in flight, and most queued units (at least two); `Auto`, the default, is the thread count.
        pub frame_delay: FrameDelay,
        /// Resource limits for the whole session; unlimited by default.
        pub limits: DecodeLimits,
        /// Leaves film grain out, for [`Picture::apply_film_grain`] to add later; `false` by default.
        pub skip_film_grain: bool,
        /// SIMD backend to use; [`Decoder::new`] fails when the host lacks the requested one.
        pub simd_policy: SimdPolicy,
        /// Temporal layers to decode and output; all by default.
        pub temporal_layer_selection: TemporalLayerSelection,
        /// Embedded layers to decode and output; all by default.
        pub embedded_layer_selection: EmbeddedLayerSelection,
        /// Extended layers to decode and output; all by default.
        pub extended_layer_selection: ExtendedLayerSelection,
        /// Operating point to decode (§ 6.10), instead of an explicit layer selection; none by default.
        pub operating_point_selection: OperatingPointSelection,
    }
    /// Caller data attached to one temporal unit and propagated to its pictures.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct DataProps {
        /// Presentation timestamp in the caller's time base; the decoder does not interpret it.
        pub pts: i64,
        /// Duration in the caller's time base; the decoder does not interpret it.
        pub duration: i64,
        /// Opaque caller value that also identifies the unit in [`ObuLocation::user_data`].
        pub user_data: u64,
    }
    /// The location of an OBU in a temporal unit submitted with [`Decoder::send_data`].
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct ObuLocation {
        /// [`DataProps::user_data`] of the temporal unit that contains the OBU.
        pub user_data: u64,
        /// Bytes from the start of the temporal unit to the OBU header, after its length prefix.
        pub offset: ByteOffset,
    }
    /// The coded frame's base quantizer index and its source.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BaseQuantizer {
        /// `base_q_idx` of the frame, before segment and block deltas.
        pub index: u32,
        /// How the decoder obtained `index`.
        pub origin: BaseQuantizerOrigin,
    }
    /// The AV2 input locations for a decoded picture.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct PictureProvenance {
        /// Frame OBU that coded the samples; the first tile group for a frame in several OBUs.
        pub coded: ObuLocation,
        /// Frame OBU that caused the output; differs from `coded` only for a show-existing-frame OBU.
        pub display: ObuLocation,
        /// Sequence header that was active when the coded frame was decoded.
        pub sequence_header: ObuLocation,
    }
    /// A decoded picture.
    #[derive(Debug)]
    pub struct Picture {
        samples: Option<PipelineDecodedFrame>, pending_grain: Option<ActiveFilmGrain>,
        meta: PictureMeta, backend: SimdBackend,
    }
    #[derive(Clone, Debug)]
    struct PictureMeta {
        info: DecodedFrameInfo, props: DataProps, provenance: PictureProvenance,
        content_interpretation: Option<ContentInterpretation>,
        metadata: Option<Arc<[MetadataUnit]>>, atlas: Vec<crate::AtlasAssociation>,
        pool: Arc<PlanePool>, has_film_grain: bool, frame_type: Option<FrameType>,
        extended_layer_id: ExtendedLayerId, embedded_layer_id: EmbeddedLayerId,
        temporal_layer_id: TemporalLayerId,
    }
    /// A streaming AV2 decoder running on its own threads.
    #[derive(Debug)]
    pub struct Decoder {
        shared: Arc<Shared>, selected_backend: SelectedBackend,
        buffers: Vec<Arc<Vec<u8>>>, driver: Option<std::thread::JoinHandle<()>>,
    }
    #[derive(Debug)]
    struct Shared { options: DecodeOptions, state: Mutex<State>, caller: Condvar, driver: Condvar }
    #[derive(Debug, Default)]
    struct State {
        input: VecDeque<SourceUnit>, input_capacity: usize, output: VecDeque<Picture>,
        output_capacity: usize, sent_bytes: u64, draining: bool, closing: bool,
        flushing: bool, stopped: bool, settle: Settle, outcome: Outcome,
    }
}
pub_enums! {
    /// Where a coded frame obtains its base quantizer index.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BaseQuantizerOrigin {
        /// The frame header codes the index in `quantization_params()` (§ 5.18.6.1).
        Signaled,
        /// The decoder averages the indices of the two TIP references (§ 5.18.2).
        Derived,
        /// The decoder copies the index of the bridge reference or of the inactive BRU reference (§ 5.18.2).
        Inherited,
    }
    /// A coded frame or one of its continuation OBUs admitted by the decoder.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum CodedFrameEvent {
        /// The decoder admitted a coded frame, which need not produce a picture.
        #[non_exhaustive] Frame {
            /// First OBU of the frame, equal to [`PictureProvenance::coded`] of its picture.
            coded: ObuLocation,
            /// Active sequence header of the frame.
            sequence_header: ObuLocation,
            /// Extended layer from the header of the `coded` OBU.
            extended_layer_id: ExtendedLayerId,
            /// Embedded layer from the header of the `coded` OBU.
            embedded_layer_id: EmbeddedLayerId,
            /// Temporal layer from the header of the `coded` OBU.
            temporal_layer_id: TemporalLayerId,
            /// Base quantizer of the frame; `None` when its header has no quantization parameters.
            base_quantizer: Option<BaseQuantizer>,
        },
        /// A further tile group of a frame that an earlier [`Self::Frame`] reported.
        #[non_exhaustive] Continuation {
            /// First OBU of the frame, equal to `coded` of its [`Self::Frame`].
            coded: ObuLocation,
            /// The OBU that continues the frame.
            obu: ObuLocation,
        },
    }
    /// What [`Decoder::send_data`] did with a temporal unit.
    #[must_use]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum SendStatus {
        /// The decoder took the unit; it ignores an empty one.
        Accepted,
        /// The input queue is full and took nothing: call [`Decoder::get_picture`], then send the same unit again.
        Full,
    }
    /// Film-grain state of a decoded [`Picture`] (AV2 § 7.21.1 / § 7.21.7).
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum FilmGrainState {
        /// The stream signals no film grain for the picture.
        #[default] None,
        /// The stream signals film grain, and the samples do not have it yet.
        Pending,
        /// The samples include the signaled film grain.
        Applied,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    enum Settle { #[default] Idle, Requested, Running, Done }
    #[derive(Debug, Default)]
    enum Outcome { #[default] Running, Finished, Failed(Option<DecodeError>) }
}
impl DecoderSettings {
    with_setters! {
        "Replaces the worker-thread count." with_threads(threads: ThreadCount);
        "Replaces the frame delay." with_frame_delay(frame_delay: FrameDelay);
        "Replaces the resource limits." with_limits(limits: DecodeLimits);
        "Toggles skipping film grain synthesis on output pictures." with_skip_film_grain(skip_film_grain: bool);
        "Replaces the startup SIMD backend policy." with_simd_policy(simd_policy: SimdPolicy);
        "Replaces the temporal-layer selection policy." with_temporal_layer_selection(temporal_layer_selection: TemporalLayerSelection);
        "Replaces the embedded-layer selection policy." with_embedded_layer_selection(embedded_layer_selection: EmbeddedLayerSelection);
        "Replaces the extended-layer selection policy." with_extended_layer_selection(extended_layer_selection: ExtendedLayerSelection);
        "Replaces the operating-point selection policy." with_operating_point_selection(operating_point_selection: OperatingPointSelection);
    }
}
impl DataProps {
    with_setters! {
        "Replaces the presentation timestamp." with_pts(pts: i64);
        "Replaces the duration." with_duration(duration: i64);
        "Replaces the opaque caller value." with_user_data(user_data: u64);
    }
}
impl PictureProvenance {
    def_fns! {
        pub(crate) const fn direct(coded: ObuLocation, sequence_header: ObuLocation) -> Self => Self { coded, display: coded, sequence_header };
    }
    #[cfg(test)]
    pub(crate) const TEST: Self = Self::direct(
        ObuLocation {
            user_data: 0,
            offset: ByteOffset::new(0),
        },
        ObuLocation {
            user_data: 0,
            offset: ByteOffset::new(0),
        },
    );
}
impl PipelineDecodedFrame {
    def_fns! {
        pub(crate) fn as_picture_frame(&self) -> PictureFrame<'_> => match self { Self::Eight(fr) => PictureFrame::Eight(fr), Self::Ten(fr) => PictureFrame::Ten(fr) };
        pub(crate) fn info(&self) -> DecodedFrameInfo => match self { Self::Eight(fr) => fr.info(), Self::Ten(fr) => fr.info() };
    }
}
/// A decoded frame borrowed from a [`Picture`].
#[derive(Clone, Copy, Debug)]
pub enum PictureFrame<'a> {
    /// Eight-bit decoded samples and their geometry.
    Eight(&'a DecodedFrame<u8>),
    /// Ten-bit decoded samples and their geometry.
    Ten(&'a DecodedFrame<u16>),
}
impl PictureFrame<'_> {
    def_fns! {
        /// Visits the visible raw sample bytes in plane order using `backend`, without copying the frame.
        pub fn for_each_visible_byte_chunk(self, backend: SimdBackend, visit: impl FnMut(&[u8])) => {
            match self { Self::Eight(fr) => fr.for_each_visible_byte_chunk(backend, visit), Self::Ten(fr) => fr.for_each_visible_byte_chunk(backend, visit) }
        };
    }
}
/// The samples of one picture plane, cropped to the visible area.
#[derive(Clone, Copy, Debug)]
pub enum PictureSamples<'a> {
    /// Eight-bit samples.
    Eight(PlaneRef<'a, u8>),
    /// Ten-bit samples, one per `u16`, in the low bits.
    Ten(PlaneRef<'a, u16>),
}
impl Picture {
    def_fns! {
        fn new(frame: &PipelineFrame, samples: PipelineDecodedFrame, backend: SimdBackend, pool: &Arc<PlanePool>, options: &DecodeOptions) -> Self => {
            let grain = frame.output_grain(options);
            let md = &frame.output_effects.metadata;
            let meta = PictureMeta {
                info: samples.info(), props: frame.props, provenance: frame.provenance,
                content_interpretation: frame.output_effects.content_interpretation,
                atlas: frame.output_effects.atlas.clone(),
                metadata: (!md.is_empty()).then(|| Arc::from(md.as_slice())), pool: Arc::clone(pool),
                has_film_grain: frame.display_grain.is_some(),
                frame_type: frame.ccso_header.as_ref().and_then(|hdr| hdr.frame_type),
                extended_layer_id: frame.extended_layer_id, embedded_layer_id: frame.embedded_layer_id,
                temporal_layer_id: frame.temporal_layer_id,
            };
            Self { samples: Some(samples), pending_grain: grain.is_none().then(|| frame.display_grain.clone()).flatten(), meta, backend }
        };
        /// This picture with the film grain of AV2 § 7.21.7 applied.
        ///
        /// # Errors
        /// Returns [`DecodeError::Reconstruction`] when synthesis fails.
        pub fn apply_film_grain(&self) -> Result<Self> => {
            let samples = self.samples.as_ref().map(|s| s.apply_grain(self.backend, self.pending_grain.as_ref(), &self.meta.pool, None)).transpose()?;
            let mut meta = self.meta.clone();
            if let Some(s) = &samples { meta.info = s.info(); }
            Ok(Self { samples, pending_grain: None, meta, backend: self.backend })
        };
    }
    pub_getters! {
        "Film-grain state of this picture's current samples." #[must_use] const fn film_grain_state(&self) -> FilmGrainState => if !self.meta.has_film_grain { FilmGrainState::None } else if self.pending_grain.is_some() { FilmGrainState::Pending } else { FilmGrainState::Applied };
        "Whether the stream signals film grain for this picture (AV2 § 7.21.1)." #[must_use] const fn has_film_grain(&self) -> bool => self.meta.has_film_grain;
        "The `FrameType` of the frame this picture shows (AV2 § 5.18.2)." #[must_use] const fn frame_type(&self) -> Option<FrameType> => self.meta.frame_type;
        "Extended layer id (`obu_xlayer_id`, AV2 § 6.2.2)." #[must_use] const fn extended_layer_id(&self) -> ExtendedLayerId => self.meta.extended_layer_id;
        "Embedded layer ID (`obu_mlayer_id`, AV2 § 6.2.2)." #[must_use] const fn embedded_layer_id(&self) -> EmbeddedLayerId => self.meta.embedded_layer_id;
        "Temporal layer ID (`obu_tlayer_id`, AV2 § 6.2.2)." #[must_use] const fn temporal_layer_id(&self) -> TemporalLayerId => self.meta.temporal_layer_id;
        "Visible width in luma samples." #[must_use] const fn width(&self) -> usize => self.meta.info.visible_luma_rect().width();
        "Visible height in luma samples." #[must_use] const fn height(&self) -> usize => self.meta.info.visible_luma_rect().height();
        "Sample bit depth." #[must_use] const fn bit_depth(&self) -> BitDepth => self.meta.info.bit_depth();
        "Chroma subsampling, or monochrome." #[must_use] const fn pixel_format(&self) -> PixelFormat => self.meta.info.pixel_format();
        "Caller data of the temporal unit that coded or showed this picture." #[must_use] const fn props(&self) -> DataProps => self.meta.props;
        "Coded, display, and sequence header locations for this picture." #[must_use] const fn provenance(&self) -> PictureProvenance => self.meta.provenance;
        "Content interpretation in effect for this picture (AV2 § 5.15)." #[must_use] const fn content_interpretation(&self) -> Option<&ContentInterpretation> => self.meta.content_interpretation.as_ref();
        "The SIMD backend of the decoder that made this picture, for the output functions that take one." #[must_use] const fn simd_backend(&self) -> SimdBackend => self.backend;
        "Borrows the decoded frame without a copy." #[must_use] fn decoded_frame(&self) -> Option<PictureFrame<'_>> => self.samples.as_ref().map(PipelineDecodedFrame::as_picture_frame);
        "Applicable global and local atlas associations in source order." #[must_use] fn atlas_associations(&self) -> &[crate::AtlasAssociation] => &self.meta.atlas;
        "Metadata units that apply to this picture, in source order (AV2 § 6.16.3). A persistent unit replaces the older one of its type. Units with a reserved type, persistence or layer mode are absent." #[must_use] fn metadata(&self) -> &[MetadataUnit] => self.meta.metadata.as_deref().unwrap_or_default();
        "The visible samples of `plane`, or `None` for a chroma plane of a monochrome picture."
        #[must_use] fn plane(&self, plane: PlaneId) -> Option<PictureSamples<'_>> => Some(match self.samples.as_ref()? {
            PipelineDecodedFrame::Eight(fr) => PictureSamples::Eight(fr.plane(plane)?.as_plane_ref()),
            PipelineDecodedFrame::Ten(fr) => PictureSamples::Ten(fr.plane(plane)?.as_plane_ref()),
        });
    }
}
impl Drop for Picture {
    def_fns! { fn drop(&mut self) => { if let Some(samples) = self.samples.take() { samples.recycle(&self.meta.pool); } }; }
}
impl Shared {
    def_fns! {
        fn bump(&self, state: parking_lot::MutexGuard<'_, State>) => { drop(state); self.driver.notify_all(); };
        fn push_picture(&self, picture: Picture) => {
            let mut st = self.state.lock();
            if !st.closing && !st.flushing { st.output.push_back(picture); }
            drop(st);
            self.caller.notify_all();
        };
        fn park(&self, result: Result<()>) -> bool => {
            let mut st = self.state.lock();
            if !st.flushing && matches!(st.outcome, Outcome::Running) {
                st.outcome = match result { Ok(()) => Outcome::Finished, Err(error) => Outcome::Failed(Some(error)) };
            }
            st.input.clear();
            self.caller.notify_all();
            while !st.flushing && !st.closing { self.driver.wait(&mut st); }
            if st.closing { return false; }
            st.output.clear();
            (st.sent_bytes, st.draining, st.flushing, st.settle, st.outcome) = Default::default();
            drop(st);
            self.caller.notify_all();
            true
        };
    }
}
struct DriverGuard(Arc<Shared>);
impl Drop for DriverGuard {
    def_fns! {
        fn drop(&mut self) => {
            let mut st = self.0.state.lock();
            if matches!(st.outcome, Outcome::Running) { st.outcome = Outcome::Failed(Some(DecoderStateError::Failed.into())); }
            st.stopped = true;
            drop(st);
            self.0.caller.notify_all();
        };
    }
}
def_fns! {
    fn run_driver_session(shared: &Shared, session: &DecodeSession) => {
        let options = &shared.options;
        loop {
            let mut units = shared;
            let result = crate::pipeline::emit_frames(
                &mut units, options, session, crate::pipeline::OutputProgress::Independent, |_| Ok(()),
                |frame, samples, display| {
                    shared.push_picture(Picture::new(frame, samples, session.backend(), &display.pool, options));
                    Ok(())
                },
            );
            #[cfg(feature = "block-evidence")]
            if let Some(evidence) = &session.block_evidence { evidence.finish(result.is_ok()); }
            #[cfg(feature = "block-evidence")]
            if let Some(recorder) = session.observer.as_ref().and_then(|obs| obs.timing()) {
                let state = shared.state.lock();
                recorder.stop(result.is_ok() && state.draining && !state.closing && !state.flushing);
            }
            if !shared.park(result) { break; }
        }
    };
}
impl Decoder {
    pub_getters! {
        "Opens a decoder, validates settings/SIMD policy, and starts its driver and row workers.\n\n# Errors\nReturns [`DecodeError`] on invalid selection, unsupported SIMD backend, reservation, or thread errors." fn new(settings: DecoderSettings) -> Result<Self> => Self::open_std(&settings, crate::ExternalAtlases::default(), None);
        "Opens a decoder with caller-supplied atlas metadata.\n\n# Errors\nReturns the errors from [`Self::new`]." fn new_with_external_atlases(settings: DecoderSettings, atlases: crate::ExternalAtlases) -> Result<Self> => Self::open_std(&settings, atlases, None);
        "Opens a decoder with an observer for frames admitted on its decode path.\n\n# Errors\nReturns the errors from [`Self::new`]." fn new_with_coded_frame_observer(settings: DecoderSettings, observer: impl Fn(CodedFrameEvent) + Send + Sync + 'static) -> Result<Self> => Self::open_std(&settings, crate::ExternalAtlases::default(), Some(Box::new(CodedFrameObserver(observer))));
        "Opens a decoder with an observer for admitted coded frames' reference states.\n\n# Errors\nReturns the errors from [`Self::new`]." fn new_with_reference_observer(settings: DecoderSettings, observer: impl Fn(crate::ReferenceFrameEvent) + Send + Sync + 'static) -> Result<Self> => Self::open_std(&settings, crate::ExternalAtlases::default(), Some(Box::new(crate::reference::observation::CaptureReferences::new(observer))));
        "The concrete SIMD backend selected when this decoder opened." #[must_use] const fn selected_backend(&self) -> SelectedBackend => self.selected_backend;
        "Takes the next picture in display order.\n\n# Errors\nReturns the session error, then [`DecoderStateError::Failed`]." fn get_picture(&mut self) -> Result<Option<Picture>> => self.poll_picture(false);
        "Takes the next picture in display order, waiting for held units.\n\n# Errors\nReturns the session error, then [`DecoderStateError::Failed`]." fn wait_picture(&mut self) -> Result<Option<Picture>> => self.poll_picture(true);
    }
    def_fns! {
        /// Records the first session's coded frame tasks with a monotonic wall clock.
        /// The event limit bounds storage. Use unique input tokens to identify frames.
        ///
        /// # Errors
        /// Returns decoder setup errors or a storage reservation error.
        #[cfg(feature = "block-evidence")]
        pub fn new_with_stage_timing(settings: DecoderSettings, max_events: usize) -> Result<(Self, crate::block_evidence::StageTimingCapture)> => {
            let (capture, observer) = crate::block_evidence::StageTimingCapture::new(max_events)?;
            let decoder = Self::open_std(&settings, crate::ExternalAtlases::default(), Some(observer))?;
            Ok((decoder, capture))
        };
        /// Opens a decoder with a bounded capture for partitions and coding blocks.
        ///
        /// # Errors
        /// Returns the errors from [`Self::new`].
        #[cfg(feature = "block-evidence")]
        pub fn new_with_block_evidence(settings: DecoderSettings, request: BlockEvidenceRequest) -> Result<(Self, BlockEvidenceCapture)> => {
            let ev = Arc::new(BlockEvidenceState::new(request, splot_core::simd::resolve_backend(settings.simd_policy)?));
            let dec = Self::open(&settings, crate::ExternalAtlases::default(), None, Some(Arc::clone(&ev)))?;
            Ok((dec, BlockEvidenceCapture(ev)))
        };
        /// Drops held units/pictures and starts a new session on the same threads and storage.
        pub fn flush(&mut self) => {
            let mut state = self.shared.state.lock();
            state.flushing = true;
            self.shared.driver.notify_all();
            while state.flushing && !state.stopped { self.shared.caller.wait(&mut state); }
        };
        /// Ends the input; call [`Self::get_picture`] to retrieve remaining pictures.
        pub fn drain(&mut self) => {
            let mut state = self.shared.state.lock();
            state.draining = true;
            self.shared.bump(state);
        };
        fn open_std(settings: &DecoderSettings, atlases: crate::ExternalAtlases, observer: Option<Box<dyn DecodeObserver>>) -> Result<Self> => {
            Self::open(settings, atlases, observer, #[cfg(feature = "block-evidence")] None)
        };
        fn open(settings: &DecoderSettings, atlases: crate::ExternalAtlases, observer: Option<Box<dyn DecodeObserver>>, #[cfg(feature = "block-evidence")] block_evidence: Option<Arc<BlockEvidenceState>>) -> Result<Self> => {
            let options = DecodeOptions::new(settings.limits)
                .with_skip_film_grain(settings.skip_film_grain)
                .with_temporal_layer_selection(settings.temporal_layer_selection)
                .with_embedded_layer_selection(settings.embedded_layer_selection)
                .with_extended_layer_selection(settings.extended_layer_selection)
                .with_operating_point_selection(settings.operating_point_selection);
            options.validate_selections()?;
            let resolved = splot_core::simd::resolve_backend(settings.simd_policy)?;
            let threads = settings.threads.resolve();
            let frame_delay = settings.frame_delay.resolve(threads);
            let cap = frame_delay.get().max(2);
            let (mut input, mut output) = (VecDeque::new(), VecDeque::new());
            input.try_reserve_exact(cap)?;
            output.try_reserve_exact(cap.saturating_add(MAX_OUTPUTS_PER_UNIT))?;
            let shared = Arc::new(Shared { options, state: Mutex::new(State { input, input_capacity: cap, output, output_capacity: cap, ..State::default() }), caller: Condvar::new(), driver: Condvar::new() });
            let driver = Arc::clone(&shared);
            let rows = crate::pipeline::row_scheduler(threads, resolved)?;
            let driver = splot_parallel::spawn_thread("splot-driver", move || {
                let guard = DriverGuard(driver);
                let mut session = DecodeSession::detaching_held(frame_delay, rows, resolved);
                session.external_atlases = atlases;
                session.observer = observer;
                #[cfg(feature = "block-evidence")]
                { session.block_evidence = block_evidence; }
                run_driver_session(&guard.0, &session);
            })?;
            Ok(Self { shared, selected_backend: resolved.kind(), buffers: Vec::new(), driver: Some(driver) })
        };
        /// Sends one whole temporal unit.
        ///
        /// # Errors
        /// Returns session errors, [`DecoderStateError::Draining`], or [`DecodeError::Limit`].
        pub fn send_data(&mut self, data: &[u8], props: DataProps) -> Result<SendStatus> => {
            let (base, sent) = {
                let mut state = self.shared.state.lock();
                state.take_failure()?;
                if state.draining || !matches!(state.outcome, Outcome::Running) { return Err(DecoderStateError::Draining.into()); }
                if state.input.len() >= state.input_capacity { return Ok(SendStatus::Full); }
                if data.is_empty() { state.settle = Settle::Idle; return Ok(SendStatus::Accepted); }
                let base = state.sent_bytes;
                let sent = base.saturating_add(data.len() as u64);
                self.shared.options.limits().ensure(DecodeLimitName::MaxInputBytes, sent)?;
                (base, sent)
            };
            let bytes = UnitBytes::new(fill_buffer(&mut self.buffers, data), base);
            let mut state = self.shared.state.lock();
            state.take_failure()?;
            state.settle = Settle::Idle;
            state.sent_bytes = sent;
            state.input.push_back(SourceUnit { bytes, ivf_frame: None, props });
            self.shared.bump(state);
            Ok(SendStatus::Accepted)
        };
        fn poll_picture(&mut self, wait_settle: bool) -> Result<Option<Picture>> => {
            let mut state = self.shared.state.lock();
            if wait_settle { state.settle = Settle::Requested; self.shared.driver.notify_all(); }
            loop {
                if let Some(picture) = state.output.pop_front() { self.shared.bump(state); return Ok(Some(picture)); }
                match state.outcome {
                    Outcome::Running => {}
                    Outcome::Finished => return Ok(None),
                    Outcome::Failed(_) => return state.take_failure().map(|()| None),
                }
                if wait_settle {
                    if state.settle == Settle::Done { state.settle = Settle::Idle; return Ok(None); }
                } else if !state.draining && state.input.len() < state.input_capacity { return Ok(None); }
                self.shared.caller.wait(&mut state);
            }
        };
    }
}
impl Drop for Decoder {
    def_fns! {
        fn drop(&mut self) => {
            let mut state = self.shared.state.lock();
            state.closing = true;
            state.output.clear();
            self.shared.bump(state);
            if let Some(driver) = self.driver.take() { let _ = driver.join(); }
        };
    }
}
impl State {
    def_fns! {
        fn take_failure(&mut self) -> Result<()> => match &mut self.outcome {
            Outcome::Failed(error) => Err(error.take().unwrap_or(DecoderStateError::Failed.into())),
            Outcome::Running | Outcome::Finished => Ok(()),
        };
    }
}
impl UnitSource for &Shared {
    def_fns! {
        fn next_unit(&mut self, _: &mut Vec<Arc<Vec<u8>>>) -> Result<Option<SourceUnit>> => {
            let mut state = self.state.lock();
            loop {
                if state.closing || state.flushing { return Ok(None); }
                if state.output.len() < state.output_capacity {
                    if let Some(unit) = state.input.pop_front() { drop(state); self.caller.notify_all(); return Ok(Some(unit)); }
                    if state.draining { return Ok(None); }
                }
                self.driver.wait(&mut state);
            }
        };
        fn ivf_header(&self) -> Option<IvfHeader> => None;
        fn await_input(&mut self) -> bool => {
            let mut state = self.state.lock();
            loop {
                let ready = state.output.len() < state.output_capacity && !state.input.is_empty();
                if ready || state.closing || state.flushing || state.draining { return false; }
                if state.input.is_empty() {
                    match state.settle {
                        Settle::Requested => { state.settle = Settle::Running; return true; }
                        Settle::Running => { state.settle = Settle::Done; self.caller.notify_all(); }
                        Settle::Idle | Settle::Done => {}
                    }
                }
                self.driver.wait(&mut state);
            }
        };
    }
}
