// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Error and result types for the splot encoder API.

use splot_core::headers::sequence::{CroppingWindow, LevelIdx, ProfileIdc, Tier};
use splot_recon::{BitDepth, PixelFormat};

/// An error from the splot encoder API.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Frame dimensions are zero or larger than AV2 can signal.
    #[error("frame size {width}x{height} is outside 1..={max} per dimension", max = crate::config::MAX_FRAME_DIMENSION)]
    InvalidDimensions {
        /// Configured width.
        width: u32,
        /// Configured height.
        height: u32,
    },

    /// The chroma format is not supported.
    #[error("chroma format {chroma:?} is not supported")]
    UnsupportedChroma {
        /// Configured chroma format.
        chroma: PixelFormat,
    },

    /// A resize denominator is outside [`crate::Config::RESIZE_DENOMINATORS`].
    #[error("resize denominator {denominator} is outside 9..=16")]
    InvalidResize {
        /// Requested denominator.
        denominator: u8,
    },

    /// A per-frame resize schedule denominator is outside the allowed range
    /// (`8..=16`, or `8..=32` when [`crate::Config::bridge_frames`] is enabled).
    #[error(
        "resize schedule denominator {denominator} is outside 8..=16 (or 8..=32 with bridge_frames)"
    )]
    InvalidResizeSchedule {
        /// Requested denominator.
        denominator: u8,
    },

    /// A [`crate::Config::resize_schedule`] configuration asks for a setting
    /// that per-frame resize does not support.
    #[error("resize_schedule cannot use {what}")]
    ResizeScheduleWith {
        /// The refused setting.
        what: &'static str,
    },

    /// A [`crate::Config::bridge_frames`] configuration asks for a setting
    /// that bridge-frame emission does not support.
    #[error("bridge_frames cannot use {what}")]
    BridgeFramesWith {
        /// The refused setting.
        what: &'static str,
    },

    /// The cropping window does not fit the coded frame
    /// ([`CroppingWindow::fits`]).
    #[error("crop {},{},{},{} does not fit the {width}x{height} coded frame or its chroma grid", window.left, window.right, window.top, window.bottom)]
    InvalidCrop {
        /// Requested window.
        window: CroppingWindow,
        /// Coded width.
        width: u32,
        /// Coded height.
        height: u32,
    },

    /// The requested profile is reserved or does not allow the chroma format
    /// (Annex A.2 Table A.1).
    #[error("profile {} does not allow {chroma:?} (Annex A.2 Table A.1)", profile.get())]
    InvalidProfile {
        /// Requested profile.
        profile: ProfileIdc,
        /// Chroma format of the input.
        chroma: PixelFormat,
    },

    /// The requested level and tier are not codable or do not fit the
    /// profile (Annex A.4 Table A.7, § 5.4.1, Annex A.2 Table A.2).
    #[error("seq_level_idx {} with {tier:?} tier: {reason}", level.get())]
    InvalidLevel {
        /// Requested level.
        level: LevelIdx,
        /// Requested tier; the main tier when the tier is automatic.
        tier: Tier,
        /// Why the request is refused.
        reason: &'static str,
    },

    /// The stream breaks a limit of the requested level and tier that the
    /// encoder checks before the first frame (Annex A.4).
    #[error("seq_level_idx {} with {tier:?} tier: {limit} {value} exceeds {max} (Annex A.4)", level.get())]
    LevelExceeded {
        /// Requested level.
        level: LevelIdx,
        /// Requested tier.
        tier: Tier,
        /// The Annex A.4 quantity.
        limit: &'static str,
        /// The value of the stream.
        value: u64,
        /// The largest value of the level.
        max: u64,
    },

    /// A frame-rate term is zero.
    #[error("frame rate {numerator}:{denominator} must have nonzero terms")]
    InvalidFrameRate {
        /// Numerator.
        numerator: u32,
        /// Denominator.
        denominator: u32,
    },

    /// The constant quantizer is outside `0..=MaxQ` of the bit depth.
    #[error("qp {qp} is outside 0..={max}")]
    InvalidQp {
        /// Requested `base_q_idx`.
        qp: u16,
        /// `MaxQ` of the configured bit depth (§ 6.4.1 Table 6.3).
        max: u16,
    },

    /// A lossless configuration (`qp` 0) asks for a tool that has no
    /// lossless meaning.
    #[error("lossless coding cannot use {what}")]
    LosslessWith {
        /// The refused tool or preset field.
        what: String,
    },

    /// A [`crate::Config::single_picture`] configuration asks for a form that
    /// the single-picture header cannot code.
    #[error("a single picture cannot use {what}")]
    SinglePictureWith {
        /// The refused preset field.
        what: String,
    },

    /// A [`crate::Config::decoder_model`] configuration asks for a form that
    /// the decoder model does not cover.
    #[error("the decoder model cannot code {what}")]
    DecoderModelWith {
        /// The refused setting and the reason.
        what: &'static str,
    },

    /// [`crate::Config::embedded_layers`] is outside `1..=2`.
    #[error("embedded_layers {count} is outside 1..=2")]
    InvalidEmbeddedLayers {
        /// Requested embedded layer count.
        count: u8,
    },

    /// A [`crate::Config::embedded_layers`] configuration asks for a form that
    /// multi-layer coding does not cover.
    #[error("embedded layers cannot use {what}")]
    EmbeddedLayersWith {
        /// The refused setting and the reason.
        what: &'static str,
    },

    /// [`crate::Config::extended_layer`] is outside `0..=30`.
    #[error("extended_layer {id} is outside 0..=30")]
    InvalidExtendedLayer {
        /// Requested extended layer id.
        id: u8,
    },

    /// A [`crate::Config::atlas`] configuration asks for a form that
    /// single-stream atlas coding does not cover.
    #[error("atlas cannot use {what}")]
    AtlasWith {
        /// The refused setting and the reason.
        what: &'static str,
    },

    /// A [`crate::Config::bru`] configuration asks for a form that
    /// backward reference update coding does not allow (§ 6.18.2).
    #[error("BRU cannot use {what}")]
    BruWith {
        /// The refused setting and the reason.
        what: &'static str,
    },

    /// [`crate::mux_streams`] received fewer than 2 or more than 8 streams.
    #[error("mux requires 2..=8 streams, got {count}")]
    InvalidMuxStreamCount {
        /// Number of input streams supplied.
        count: usize,
    },

    /// Two inputs to [`crate::mux_streams`] target the same extended layer id.
    #[error("duplicate extended layer {id} in mux input")]
    DuplicateMuxExtendedLayer {
        /// Repeated extended layer id.
        id: u8,
    },

    /// [`crate::MuxOptions::layer_records`] is outside `0..=2`.
    #[error("mux layer_records {value} is outside 0..=2")]
    InvalidMuxLayerRecords {
        /// Requested layer_records level.
        value: u8,
    },

    /// A sub-stream in [`crate::mux_streams`] has a different temporal-unit
    /// count than the first stream.
    #[error("mux stream xlayer {xlayer} has {actual} temporal units, expected {expected}")]
    MuxTemporalUnitCountMismatch {
        /// Extended layer id of the disagreeing stream.
        xlayer: u8,
        /// Temporal unit count of that stream.
        actual: usize,
        /// Temporal unit count of the first stream.
        expected: usize,
    },

    /// A sub-stream in [`crate::mux_streams`] is malformed or breaks a
    /// multistream constraint.
    #[error("mux stream xlayer {xlayer}: {what}")]
    MuxInputInvalid {
        /// Extended layer id of the offending stream.
        xlayer: u8,
        /// The constraint that failed.
        what: String,
    },

    /// The rate factor is outside `1..=63`.
    #[error("crf {crf} is outside 1..={max}", max = crate::rate_control::Crf::MAX)]
    InvalidCrf {
        /// Requested rate factor.
        crf: u8,
    },

    /// The key frame interval is above the longest one temporal layers allow
    /// (`PresetParams::max_tlayer_id` above 0).
    #[error("keyint {keyint} is above {max}, the longest interval with temporal layers")]
    KeyintWithTemporalLayers {
        /// Requested key frame interval.
        keyint: u32,
        /// The longest interval with temporal layers.
        max: u32,
    },

    /// [`crate::Config::min_keyint`] is above [`crate::Config::keyint`].
    #[error("min_keyint {min_keyint} is above keyint {keyint}")]
    MinKeyintAboveKeyint {
        /// Requested fewest frames to the key frame of a scene cut.
        min_keyint: u32,
        /// Requested key frame interval.
        keyint: u32,
    },

    /// [`crate::Config::min_keyint`] is set and [`crate::Config::scene_cut`] is
    /// off.
    #[error("min_keyint needs scene_cut: without it no scene cut starts a key frame")]
    MinKeyintWithoutSceneCut,

    /// [`crate::Config::cbr_padding`] is set without CBR rate control.
    #[error("CBR padding needs CBR rate control")]
    PaddingWithoutCbr,

    /// [`crate::Config::denoise_noise_level`] is outside `0..=50`.
    #[error("denoise_noise_level {level} is outside 0..={max}", max = crate::Config::MAX_DENOISE_NOISE_LEVEL)]
    InvalidDenoiseNoiseLevel {
        /// Requested noise level.
        level: u8,
    },

    /// A film-grain mode setting is non-default while both
    /// [`crate::Config::film_grain`] is off and
    /// [`crate::Config::denoise_noise_level`] is 0.
    #[error("{what} needs film grain")]
    FilmGrainOptionWithoutFilmGrain {
        /// The film-grain setting that was enabled.
        what: &'static str,
    },

    /// A bitrate setting is zero or too large.
    #[error("{what} {value} is outside 1..={max}")]
    InvalidBitrate {
        /// The setting.
        what: &'static str,
        /// Its value.
        value: u32,
        /// Its largest value.
        max: u32,
    },

    /// The initial CBR buffer level is above the buffer size.
    #[error("initial buffer {initial_ms} ms is above the buffer of {buffer_ms} ms")]
    InvalidInitialBuffer {
        /// The initial level in milliseconds.
        initial_ms: u32,
        /// The buffer size in milliseconds.
        buffer_ms: u32,
    },

    /// The content description does not fit the input.
    #[error("content description: {what}")]
    InvalidContentDescription {
        /// The rule the description breaks.
        what: &'static str,
    },

    /// A mastering display field is outside its § 6.16.6 range and not 0.
    #[error("mastering display {field} {value} is outside {min}..={max} (or 0 for unknown)")]
    InvalidMasteringDisplay {
        /// The offending field.
        field: &'static str,
        /// Its value.
        value: u32,
        /// Smallest non-zero valid value.
        min: u32,
        /// Largest valid value.
        max: u32,
    },

    /// A metadata payload that its syntax cannot carry.
    #[error("{field}: {what}")]
    InvalidMetadata {
        /// The `Config` field that holds the record: `key_frame_metadata` or
        /// `frame_metadata`.
        field: &'static str,
        /// The rule the payload breaks.
        what: &'static str,
    },

    /// A tile layout that the frames cannot code.
    #[error("tile layout {tiles:?}: {reason}")]
    InvalidTiles {
        /// Requested layout.
        tiles: Box<crate::config::TileLayout>,
        /// The rule the layout breaks.
        reason: &'static str,
    },

    /// The speed preset is outside `0..=10`.
    #[error("preset {preset} is outside 0..={max}", max = crate::preset::Preset::MAX)]
    InvalidPreset {
        /// Requested preset.
        preset: u8,
    },

    /// A preset field override names no field or does not fit it.
    #[error(transparent)]
    Preset(Box<crate::preset::PresetError>),

    /// Input samples have a different bit depth than the configuration.
    #[error("input bit depth {actual:?} does not match the configured {expected:?}")]
    BitDepthMismatch {
        /// Configured bit depth.
        expected: BitDepth,
        /// Input bit depth.
        actual: BitDepth,
    },

    /// An input plane has the wrong number of samples.
    #[error("input plane {plane} needs {expected} samples, got {actual}")]
    PlaneSizeMismatch {
        /// Plane index: 0 = Y, 1 = U, 2 = V.
        plane: usize,
        /// Samples needed.
        expected: usize,
        /// Samples given.
        actual: usize,
    },

    /// An input plane stride is smaller than its width.
    #[error("input plane {plane} stride {stride} is smaller than its width {width}")]
    InvalidStride {
        /// Plane index: 0 = Y, 1 = U, 2 = V.
        plane: usize,
        /// Given stride.
        stride: usize,
        /// Plane width.
        width: usize,
    },

    /// An input sample exceeds the configured bit depth.
    #[error("input plane {plane} has sample {sample} above the maximum {max}")]
    SampleOutOfRange {
        /// Plane index: 0 = Y, 1 = U, 2 = V.
        plane: usize,
        /// Offending sample.
        sample: u16,
        /// Largest allowed sample.
        max: u16,
    },

    /// A frame was built for a different configuration than the encoder's.
    #[error("frame plane sizes or bit depth do not match the encoder configuration")]
    FrameConfigMismatch,

    /// A second frame was sent to a [`crate::Config::single_picture`] encoder.
    #[error("a single-picture stream codes one frame")]
    SecondSinglePicture,

    /// A frame was sent after `flush`.
    #[error("send_frame was called after flush")]
    SendAfterFlush,

    /// `reconfigure` was called after `flush`.
    #[error("reconfigure was called after flush")]
    ReconfigureAfterFlush,

    /// An earlier coding error stopped the encoder.
    #[error("the encoder stopped after an earlier error")]
    Failed,

    /// [`crate::CancelToken::cancel`] stopped the encoder.
    #[error("the encoder was cancelled")]
    Cancelled,

    /// A frame coder returned reconstruction planes of the wrong size.
    #[error("the frame coder returned reconstruction planes of the wrong size")]
    ReconSizeMismatch,

    /// A frame-coding stage failed.
    #[error("frame coding failed at {stage}: {source}")]
    Coding {
        /// The failing stage.
        stage: &'static str,
        /// The stage error.
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },

    /// A frame header decodes to another `OrderHint` than the planned one.
    #[error("the decoder derives OrderHint {derived:?}, not the planned {planned}")]
    OrderHintMismatch {
        /// The planned `OrderHint`.
        planned: u32,
        /// The `OrderHint` the parsed header derives.
        derived: Option<u32>,
    },

    /// The requested feature is not implemented.
    #[error("{what} is not supported yet")]
    Unsupported {
        /// The missing feature.
        what: &'static str,
    },
}

/// A specialized [`Result`](core::result::Result) for encoder operations.
pub type Result<T> = core::result::Result<T, Error>;

impl From<crate::preset::PresetError> for Error {
    #[cold]
    fn from(source: crate::preset::PresetError) -> Self {
        Self::Preset(Box::new(source))
    }
}

pub(crate) fn coding<E: std::error::Error + Send + Sync + 'static>(
    stage: &'static str,
) -> impl FnOnce(E) -> Error {
    move |source| Error::Coding {
        stage,
        source: Box::new(source),
    }
}

#[cfg(test)]
mod size_tests {
    use super::Error;
    use crate::kernels::KernelError;
    use crate::tile_writer::TileWriterError;

    #[test]
    fn encode_errors_stay_compact() {
        assert!(core::mem::size_of::<Error>() <= 48);
        assert!(core::mem::size_of::<TileWriterError>() <= 40);
        assert!(core::mem::size_of::<KernelError>() <= 24);
    }
}
