// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-capi` - the pre-release C API of the splot streaming AV2 decoder.
//!
//! Pre-release compatibility policy: no Splot release has shipped yet, so C
//! declarations and struct layouts may change before the first release. The
//! generated header is `include/splot.h` (produced by cbindgen; do not edit by
//! hand).
//!
//! Streaming model: open a decoder, send one complete temporal unit per
//! `splot_send_data` call, take display-order pictures with `splot_get_picture`
//! or settle submitted work with `splot_wait_picture`, end input with
//! `splot_drain`, discard/reset for seeking or error recovery with
//! `splot_flush`, and shut down with `splot_close`. A picture's plane pointers
//! borrow the decoder's immutable sample storage without copying pixels.
//!
//! Progress and blocking:
//! - `splot_send_data` copies one whole temporal unit (`SPLOT_OK` accepts all
//!   of it; `SPLOT_EAGAIN` accepts none when the input queue is full). A
//!   zero-length input (`size == 0`) is a no-op, not end of stream, and still
//!   checks session state and backpressure.
//! - `splot_get_picture` is not an unconditional nonblocking poll: it returns
//!   `SPLOT_EAGAIN` while no picture is ready and the decoder can still accept
//!   more input (even while workers are still decoding submitted units), and
//!   may block when the input queue is full or after `splot_drain` until a
//!   picture is ready, draining finishes (`SPLOT_EOF`), or an error occurs.
//! - `splot_wait_picture` returns an already-queued picture immediately, or
//!   waits until submitted units yield a picture (`SPLOT_OK`), settle with no
//!   further picture ready yet (`SPLOT_EAGAIN`, not end of stream), finish
//!   draining (`SPLOT_EOF`), or report an error.
//! - An asynchronous decode failure is reported once as `SPLOT_EDECODE`; after
//!   that, `splot_send_data` returns `SPLOT_ESTATE`, and `splot_get_picture` /
//!   `splot_wait_picture` return any pictures already queued before the failure
//!   and then `SPLOT_ESTATE` until `splot_flush` or `splot_close`. `splot_flush`
//!   waits for in-flight frame tasks, discards queued input/output, restores
//!   initial external atlases, clears any retained decoder diagnostic, and
//!   resumes at a random-access point.
//! - Diagnostics: `splot_strerror` maps any integer status to a static
//!   NUL-terminated string, and `splot_decoder_error` returns the decoder-owned
//!   diagnostic string for the last reported runtime `SPLOT_EDECODE` (retained
//!   across `SPLOT_ESTATE` until `splot_flush`). Failed `splot_open` /
//!   `splot_open_with_atlases` (no decoder handle) and context-free
//!   `splot_apply_grain` provide status text via `splot_strerror` only.
//!
//! Output ownership rules:
//! - Owning outputs (`splot_open`, `splot_open_with_atlases`,
//!   `splot_get_picture`, `splot_wait_picture`, `splot_apply_grain`,
//!   `splot_picture_ref`) require an initialized, empty destination (`*out == NULL`
//!   for decoder handles; `out->internal == NULL` for pictures). Occupied
//!   destinations are rejected with `SPLOT_EINVAL` and left unchanged. Struct
//!   assignment or `memcpy` does not retain a picture; call `splot_picture_ref`
//!   for an independent owner and release every owned reference with
//!   `splot_picture_unref` exactly once.
//! - Plain value/view outputs (`splot_default_settings`,
//!   `splot_picture_plane_storage`, `splot_picture_atlas_info`,
//!   `splot_picture_atlas_segment`) do not transfer ownership and require no
//!   release.
//!
//! Threading and lifetimes:
//! - Serialize all calls on a single `SplotDecoder` handle.
//! - Returned pictures and references from `splot_picture_ref` are immutable,
//!   remain valid after `splot_flush` and `splot_close`, and may be handed off
//!   and released on any thread.
//! - `splot_picture_ref` and `splot_apply_grain` need no decoder and may run
//!   on any thread as long as the source picture stays alive and is not
//!   concurrently released during the call.
//!
//! Every `unsafe` block here relies only on the `# Safety` contract of the
//! function it is in: the caller passes null or valid pointers, and each
//! owned handle goes back to Rust once per acquired reference.
//!
//! Feature tracking: `CAPI-DECODER-ABI`.
//!
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a
//! separate written license from Bartosz Tomczyk.

#![allow(
    unsafe_code,
    reason = "the C ABI dereferences caller pointers; each block states its contract"
)]

mod atlas;
pub use atlas::*;

use core::ffi::{c_char, c_int, c_void};
use core::num::NonZeroUsize;
use core::ptr;
use std::sync::Arc;

use splot_core::headers::content_interpretation::DerivedColorInfo;
use splot_core::types::ExtendedLayerId;
use splot_decode::{
    BitDepth, DataProps, DecodeError, Decoder, DecoderSettings, EmbeddedLayerSelection,
    ExtendedLayerSelection, ExternalAtlases, FilmGrainState, FrameDelay, FrameType, ObuLocation,
    OperatingPointSelection, Picture, PictureFrame, PictureProvenance, PictureSamples, PixelFormat,
    PlaneId, PlaneRef, SendStatus, TemporalLayerSelection, ThreadCount,
};

/// The call succeeded.
pub const SPLOT_OK: c_int = 0;
/// `splot_send_data`: the input queue is full and none of the unit was
/// accepted; take pictures with `splot_get_picture` (which blocks while the
/// input queue is full) or `splot_wait_picture`, then send the same unit again.
/// `splot_get_picture`: no display-order picture is ready yet and the decoder
/// is not draining and can accept more input (submitted work may still be
/// decoding on workers); send the next unit, call `splot_wait_picture` to
/// settle submitted work, or call `splot_drain` at end of stream.
/// `splot_wait_picture`: all units submitted so far have finished decoding and
/// yield no further picture yet (not end of stream).
pub const SPLOT_EAGAIN: c_int = -1;
/// `splot_get_picture` or `splot_wait_picture`: the decoder is drained and
/// every picture has been returned; no further picture follows until
/// `splot_flush`.
pub const SPLOT_EOF: c_int = -2;
/// An argument was null, unaligned, out of range, overlapping, or passed an
/// occupied owning output slot. Decoder session state is unchanged.
pub const SPLOT_EINVAL: c_int = -3;
/// The bitstream failed to decode, a resource limit was exceeded, external
/// atlas metadata was invalid, or worker initialization failed.
/// On an open decoder, an asynchronous decode or session failure is reported
/// once by `splot_send_data`, `splot_get_picture`, or `splot_wait_picture`.
/// After that, `splot_send_data` returns `SPLOT_ESTATE`, while
/// `splot_get_picture` and `splot_wait_picture` yield any pictures already
/// queued before the failure and then return `SPLOT_ESTATE`, until
/// `splot_flush` or `splot_close`. Call `splot_decoder_error` on an open
/// decoder to retrieve a human-readable diagnostic cause for the failure. A
/// synchronous input-byte-limit rejection on `splot_send_data` rejects that
/// unit without enqueuing it (`splot_flush` resets the input byte counter) and
/// also updates `splot_decoder_error`. On `splot_open` /
/// `splot_open_with_atlases` (no decoder handle) and context-free
/// `splot_apply_grain`, only `splot_strerror` status text is available.
pub const SPLOT_EDECODE: c_int = -4;
/// The decoder refuses input or further output until `splot_flush`:
/// `splot_send_data` was called after `splot_drain`, or `splot_send_data` /
/// `splot_get_picture` / `splot_wait_picture` was called after an earlier
/// `SPLOT_EDECODE` was already reported (and any previously queued output
/// pictures have been taken).
pub const SPLOT_ESTATE: c_int = -5;

/// An open streaming AV2 decoder (pre-release C API; declarations and struct
/// layouts may change before the first release).
///
/// Serialize all calls on a single `SplotDecoder` handle (one thread at a time).
/// Pictures already returned from the decoder stay valid after `splot_flush`
/// and `splot_close` and may be inspected, referenced with `splot_picture_ref`,
/// and released with `splot_picture_unref` on any thread.
///
/// Canonical C decode, backpressure, drain, and seek pattern:
/// ```c
/// SplotSettings settings;
/// splot_default_settings(&settings);
/// SplotDecoder *dec = NULL;
/// if (splot_open(&dec, &settings) != SPLOT_OK) { return 1; }
///
/// // Send temporal units (handle backpressure without discarding `unit`):
/// int rc = SPLOT_OK;
/// for (size_t i = 0; i < n_units && rc == SPLOT_OK; i++) {
///     do {
///         rc = splot_send_data(dec, units[i].data, units[i].size, &units[i].props);
///         if (rc == SPLOT_EAGAIN) {
///             // Input queue is full: splot_get_picture blocks while full,
///             // yielding a picture, SPLOT_EAGAIN once an input slot opens,
///             // or an error.
///             SplotPicture pic = {0};
///             int grc = splot_get_picture(dec, &pic);
///             if (grc == SPLOT_OK) {
///                 /* consume pic */
///                 splot_picture_unref(&pic);
///             } else if (grc != SPLOT_EAGAIN) {
///                 rc = grc;
///                 break;
///             }
///         }
///     } while (rc == SPLOT_EAGAIN);
///     if (rc != SPLOT_OK) { break; }
///     for (;;) {
///         SplotPicture pic = {0};
///         int grc = splot_get_picture(dec, &pic);
///         if (grc == SPLOT_OK) {
///             /* consume pic */
///             splot_picture_unref(&pic);
///         } else if (grc == SPLOT_EAGAIN) {
///             break; // advance by sending next unit
///         } else {
///             rc = grc;
///             break;
///         }
///     }
/// }
///
/// // End of stream (only if no error occurred):
/// if (rc == SPLOT_OK) {
///     splot_drain(dec);
///     for (;;) {
///         SplotPicture pic = {0};
///         int grc = splot_get_picture(dec, &pic);
///         if (grc == SPLOT_OK) {
///             /* consume pic */
///             splot_picture_unref(&pic);
///         } else if (grc == SPLOT_EOF) {
///             break;
///         } else {
///             rc = grc;
///             break;
///         }
///     }
/// }
///
/// // Seek or recover after SPLOT_EDECODE (next unit must be a RAP):
/// splot_flush(dec);
/// splot_close(&dec);
/// ```
pub struct SplotDecoder {
    decoder: Decoder,
    drained: bool,
    last_error: Option<Box<[u8]>>,
}

const SCOPE_NONE: u8 = SplotOperatingPointScope::None as u8;
const SCOPE_GLOBAL: u8 = SplotOperatingPointScope::Global as u8;
const SCOPE_LOCAL: u8 = SplotOperatingPointScope::Local as u8;
const MAX_XLAYER_ID: u8 = 30;
const MAX_OPS_ID: u8 = 15;
const MAX_OP_INDEX: u8 = 6;
const INVALID_OPERATING_POINT: SplotOperatingPoint = SplotOperatingPoint {
    scope: u8::MAX,
    xlayer_id: 0,
    ops_id: 0,
    index: 0,
};

/// The values of `SplotOperatingPoint.scope`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplotOperatingPointScope {
    /// Do not filter by `OBU_OPERATING_POINT_SET`; use the layer output masks.
    None = 0,
    /// Select an operating point from a global `OBU_OPERATING_POINT_SET`.
    Global = 1,
    /// Select an operating point from a local `OBU_OPERATING_POINT_SET` on `xlayer_id`.
    Local = 2,
}

/// Operating-point selection (`OBU_OPERATING_POINT_SET`, AV2 § 6.10).
///
/// Zero-initialization (`{0}` in C, `{}` in C++), `splot_default_settings`,
/// and `splot_op_none` all produce the canonical `None` value (every byte `0`).
/// `splot_op_global` zeroes `xlayer_id`, and `splot_op_local` sets all fields,
/// so reassigning `settings.operating_point` across local, global, and none leaves
/// canonical bytes without manual clearing.
///
/// Constructor validation is deferred: out-of-range arguments to `splot_op_global`
/// or `splot_op_local` never wrap or become `None`; they return a canonical invalid
/// selector (`scope = 0xff`) that `splot_open` and `splot_open_with_atlases`
/// reject with `SPLOT_EINVAL`. Direct field edits are validated by the same rules.
/// Range-valid construction does not establish that a set or index exists in the
/// stream. Local selection filters embedded and temporal layers only within
/// `xlayer_id`; other extended layers remain selected.
///
/// C usage:
/// ```c
/// SplotSettings settings;
/// splot_default_settings(&settings);
/// settings.operating_point = splot_op_global(0, 2);
/// settings.operating_point = splot_op_local(5, 0, 2);
/// settings.operating_point = splot_op_none();
/// ```
///
/// C++ usage:
/// ```cpp
/// SplotSettings settings{};
/// splot_default_settings(&settings);
/// settings.operating_point = splot_op_global(0, 2);
/// settings.operating_point = splot_op_local(5, 0, 2);
/// settings.operating_point = splot_op_none();
/// ```
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SplotOperatingPoint {
    /// A `SplotOperatingPointScope` value (`0` = none, `1` = global, `2` = local).
    pub scope: u8,
    /// Target extended layer (`0..=30`) when `scope` is local; keep zero otherwise.
    pub xlayer_id: u8,
    /// `ops_id` (`0..=15`) when `scope` is global or local; keep zero for none.
    pub ops_id: u8,
    /// Operating-point index (`0..=6`) when `scope` is global or local; keep zero for none.
    pub index: u8,
}

/// Settings for `splot_open` and `splot_open_with_atlases`. Fill them with
/// `splot_default_settings` first.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SplotSettings {
    /// Worker threads; 0 picks one per logical core.
    pub n_threads: u32,
    /// Maximum number of frames admitted in flight for parallel decoding.
    /// `0` picks an automatic count from `n_threads`; `1` selects minimum
    /// frame pipelining. Effective concurrency may be capped by worker count.
    /// This is a frame count, not a time interval in milliseconds, not a
    /// promise of a one-entry input queue, and does not disable AV2 display
    /// reordering.
    pub max_frames_in_flight: u32,
    /// 1 leaves film grain out of the pictures; `splot_apply_grain` adds it
    /// to a picture later. 0 applies it.
    pub skip_film_grain: u8,
    /// Bitmask (`1..=15`) of temporal layers (`1 << temporal_layer_id`) to emit;
    /// transitive dependencies still decode. `0` emits all layers (default).
    pub temporal_output_mask: u8,
    /// Bitmask (`1..=255`) of embedded layers (`1 << embedded_layer_id`) to emit;
    /// transitive dependencies still decode. `0` emits all layers (default).
    pub embedded_output_mask: u8,
    /// Reserved; keep zero.
    pub reserved0: u8,
    /// Bitmask (`1..=0x7fffffff`) of extended layers (`1 << extended_layer_id`) to emit.
    /// `0` emits all extended layers (default). Bit 31 (`0x80000000`) is invalid.
    pub extended_output_mask: u32,
    /// Operating-point selection (`OBU_OPERATING_POINT_SET`, AV2 § 6.10).
    /// Defaults to `splot_op_none`. Cannot select global or local OPS when any
    /// output mask is non-zero.
    pub operating_point: SplotOperatingPoint,
    /// Reserved; keep zero.
    pub reserved: [u8; 20],
}

/// Caller data that goes with one temporal unit to the pictures it codes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SplotDataProps {
    /// Presentation timestamp, in the caller's time base.
    pub pts: i64,
    /// Duration, in the caller's time base.
    pub duration: i64,
    /// An opaque caller value.
    pub user_data: u64,
}

/// Chroma layout of a picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplotPixelLayout {
    /// Luma only.
    I400 = 0,
    /// 4:2:0.
    I420 = 1,
    /// 4:2:2.
    I422 = 2,
    /// 4:4:4.
    I444 = 3,
}

/// Frame type of a decoded picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SplotFrameType {
    /// A zeroed picture, or a frame whose type the decoder did not derive.
    #[default]
    None = 0,
    /// A closed-loop or open-loop key frame.
    Key = 1,
    /// An inter frame.
    Inter = 2,
    /// An intra-only frame.
    IntraOnly = 3,
    /// A switch frame.
    Switch = 4,
}

/// Film-grain state of a decoded picture's current samples (AV2 § 7.21).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SplotFilmGrainState {
    /// The stream signals no film grain for this picture (or an empty picture).
    #[default]
    None = 0,
    /// Film grain is signaled and has not been applied to these samples yet;
    /// call `splot_apply_grain` to synthesize it.
    Pending = 1,
    /// Film grain is signaled and is already applied to these samples.
    Applied = 2,
}

/// Color description of a picture, from AV2 § 5.15 content interpretation.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SplotColor {
    /// Color primaries code point.
    pub primaries: u8,
    /// Transfer characteristics code point.
    pub transfer: u8,
    /// Matrix coefficients code point.
    pub matrix: u8,
    /// 1 for full range, 0 for limited range.
    pub full_range: u8,
}

/// An OBU location in one temporal unit.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotObuLocation {
    /// The `SplotDataProps.user_data` value of the unit.
    pub user_data: u64,
    /// The byte offset from the start of the unit to the OBU header after its length prefix.
    pub offset: u64,
}

impl From<ObuLocation> for SplotObuLocation {
    fn from(value: ObuLocation) -> Self {
        Self {
            user_data: value.user_data,
            offset: value.offset.get(),
        }
    }
}

/// The AV2 input locations for a decoded picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotPictureProvenance {
    /// The frame OBU that coded the samples. This is the first tile group for a tiled frame.
    pub coded: SplotObuLocation,
    /// The frame OBU that caused display. This is `coded` unless a show-existing OBU caused display.
    pub display: SplotObuLocation,
    /// The sequence header in effect when the decoder decoded the coded frame.
    pub sequence_header: SplotObuLocation,
}

impl From<PictureProvenance> for SplotPictureProvenance {
    fn from(value: PictureProvenance) -> Self {
        Self {
            coded: value.coded.into(),
            display: value.display.into(),
            sequence_header: value.sequence_header.into(),
        }
    }
}

/// Visible view of one decoded sample plane.
///
/// `data` points to the first visible sample (`uint8_t` for 8-bit pictures,
/// native `uint16_t` in the low 10 bits for 10-bit pictures) and guarantees
/// only the alignment of its sample type (`1` byte for 8-bit, `2` bytes for
/// 10-bit), not 64-byte alignment when cropped. Do not overread outside the
/// visible rectangle `(width, height)` through this view. Call
/// `splot_picture_plane_storage` when 64-byte-aligned plane origins and
/// stored geometry are required.
///
/// Absent planes (U and V for `SPLOT_PIXEL_LAYOUT_I400`) have all fields zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotPlane {
    /// First visible sample of this plane, or `NULL` when the plane is absent.
    pub data: *const c_void,
    /// Bytes from one visible row to the next (a multiple of 64 when present).
    pub stride: isize,
    /// Visible width of this plane in samples.
    pub width: u32,
    /// Visible height of this plane in rows.
    pub height: u32,
}

/// Aligned backing storage and per-plane visible rectangle of one plane.
///
/// Returned by `splot_picture_plane_storage`. Borrows the same immutable
/// sample allocation as `SplotPicture.planes` until `splot_picture_unref`.
///
/// When `data` is non-null, `data` is 64-byte aligned, `stride` is a positive
/// multiple of 64 bytes, and the readable backing span is
/// `stride * storage_height` bytes. `storage_width` excludes stride-only row
/// padding. Samples and padding outside `(visible_x, visible_y, visible_width,
/// visible_height)` are not display pixels and make no guarantee of coded
/// extent, edge replication, or padding values.
///
/// Absent planes (U and V for `SPLOT_PIXEL_LAYOUT_I400`) have all fields zero.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplotPlaneStorage {
    /// First stored sample of this plane (64-byte aligned), or `NULL` when absent.
    pub data: *const c_void,
    /// Bytes from one stored row to the next (a multiple of 64 when present).
    pub stride: isize,
    /// Stored width of this plane in samples (excludes stride-only row padding).
    pub storage_width: u32,
    /// Stored height of this plane in rows.
    pub storage_height: u32,
    /// Horizontal offset of the first visible sample in this plane's samples.
    pub visible_x: u32,
    /// Vertical offset of the first visible row in this plane's rows.
    pub visible_y: u32,
    /// Visible width of this plane in samples.
    pub visible_width: u32,
    /// Visible height of this plane in rows.
    pub visible_height: u32,
}

/// A decoded picture.
///
/// Returned into an empty owning slot by `splot_get_picture`,
/// `splot_wait_picture`, `splot_picture_ref`, or `splot_apply_grain`, and
/// valid until released with `splot_picture_unref`. Samples and metadata are
/// immutable, survive `splot_flush` and `splot_close`, and may be handed
/// off and released on any thread. Struct assignment or `memcpy` does not
/// retain ownership; call `splot_picture_ref` for an independent owner and
/// release each owned reference exactly once.
#[repr(C)]
#[derive(Debug)]
pub struct SplotPicture {
    /// Visible views of the Y, U, and V planes (`planes[0..3]`).
    /// Each present plane starts at its first visible sample with its own
    /// visible `width` and `height` and a 64-byte-aligned byte `stride`.
    /// 8-bit pictures hold one byte per sample; 10-bit pictures hold one native
    /// `uint16_t` per sample in the low bits. U and V are zeroed for
    /// `SPLOT_PIXEL_LAYOUT_I400`. Use `splot_picture_plane_storage` for
    /// 64-byte-aligned backing bases and per-plane crop rectangles.
    pub planes: [SplotPlane; 3],
    /// Visible width in luma samples.
    pub width: u32,
    /// Visible height in luma samples.
    pub height: u32,
    /// Bits per sample: 8 or 10.
    pub bit_depth: u32,
    /// Chroma layout.
    pub layout: SplotPixelLayout,
    /// Color description.
    pub color: SplotColor,
    /// The caller data of the unit that coded or showed this picture.
    pub props: SplotDataProps,
    /// Film-grain state of this picture's current samples (`NONE`, `PENDING`,
    /// or `APPLIED`).
    pub film_grain_state: SplotFilmGrainState,
    /// The type of the frame this picture shows.
    pub frame_type: SplotFrameType,
    /// Temporal layer ID (`obu_tlayer_id`, `0..=3`) of the output picture.
    /// A show-existing frame with a derived order hint uses the reference layer ID.
    pub temporal_layer_id: u8,
    /// Embedded layer ID (`obu_mlayer_id`, `0..=7`) of the output picture.
    /// A show-existing frame with a derived order hint uses the reference layer ID.
    pub embedded_layer_id: u8,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`) of the picture.
    pub extended_layer_id: u8,
    /// Input OBU locations for this picture (all zero on an empty picture).
    pub provenance: SplotPictureProvenance,
    /// Number of atlas associations accessible through `splot_picture_atlas_info`.
    pub atlas_count: usize,
    /// The decoder's handle on the picture; do not touch.
    pub internal: *mut c_void,
}

/// The library version as a NUL-terminated string.
#[unsafe(no_mangle)]
pub extern "C" fn splot_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Returns a static NUL-terminated human-readable description for `status`.
///
/// Safe for every `int` value: defined `SPLOT_*` codes return their description
/// and any other value returns `"unknown status code"`. Requires no decoder
/// handle and no caller allocation or release; the returned pointer stays valid
/// for the lifetime of the process.
///
/// The text is intended for human diagnostics and logging, not as a stable
/// machine-parsed taxonomy; branch on the integer `SPLOT_*` codes for control
/// flow.
#[unsafe(no_mangle)]
pub extern "C" fn splot_strerror(status: c_int) -> *const c_char {
    let text = match status {
        SPLOT_OK => c"success",
        SPLOT_EAGAIN => c"try again",
        SPLOT_EOF => c"end of stream",
        SPLOT_EINVAL => c"invalid argument",
        SPLOT_EDECODE => c"decode error",
        SPLOT_ESTATE => c"invalid decoder state",
        _ => c"unknown status code",
    };
    text.as_ptr()
}

/// Returns the decoder-owned NUL-terminated diagnostic string for the last
/// runtime `SPLOT_EDECODE` reported on `decoder`, or `NULL` if none exists.
///
/// Returns `NULL` when `decoder` is null or unaligned, when no runtime
/// `SPLOT_EDECODE` has been reported in the current session, or after
/// `splot_flush` clears the session diagnostic. A retained fatal cause stays
/// available across subsequent `SPLOT_ESTATE`, `SPLOT_EINVAL`, `SPLOT_OK`,
/// `SPLOT_EAGAIN`, and `SPLOT_EOF` calls until `splot_flush` or another
/// substantive `SPLOT_EDECODE` replaces it.
///
/// Pointer lifetime and threading: copy the returned string before the next
/// mutating call on `decoder` (`splot_send_data`, `splot_get_picture`,
/// `splot_wait_picture`, `splot_drain`, `splot_flush`) or `splot_close`.
/// Calls on a single `SplotDecoder` handle must be serialized.
///
/// Diagnostic text is human-readable and not a stable machine-parsed taxonomy;
/// use the integer `SPLOT_*` status codes for control flow.
///
/// Scope limits: failed `splot_open` and `splot_open_with_atlases` calls
/// produce no `SplotDecoder`, and `splot_apply_grain` is context-free; those
/// paths expose status descriptions through `splot_strerror` only.
///
/// # Safety
/// `decoder` is null or points to an open decoder (serialized with all other
/// calls on the same handle).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_decoder_error(decoder: *const SplotDecoder) -> *const c_char {
    if decoder.is_null() || !decoder.is_aligned() {
        return ptr::null();
    }
    let decoder = unsafe { &*decoder };
    decoder
        .last_error
        .as_deref()
        .map_or(ptr::null(), |bytes| bytes.as_ptr().cast())
}

/// Returns the canonical `None` `SplotOperatingPoint` selection (all bytes zero).
#[unsafe(no_mangle)]
pub extern "C" fn splot_op_none() -> SplotOperatingPoint {
    SplotOperatingPoint {
        scope: SCOPE_NONE,
        xlayer_id: 0,
        ops_id: 0,
        index: 0,
    }
}

/// Selects operating point `index` (`0..=6`) from global OPS `ops_id` (`0..=15`).
///
/// Zeroes `xlayer_id`. If `ops_id > 15` or `index > 6`, returns a canonical
/// invalid selector that `splot_open` and `splot_open_with_atlases` reject
/// with `SPLOT_EINVAL`.
#[unsafe(no_mangle)]
pub extern "C" fn splot_op_global(ops_id: u32, index: u32) -> SplotOperatingPoint {
    if ops_id > u32::from(MAX_OPS_ID) || index > u32::from(MAX_OP_INDEX) {
        return INVALID_OPERATING_POINT;
    }
    SplotOperatingPoint {
        scope: SCOPE_GLOBAL,
        xlayer_id: 0,
        ops_id: ops_id as u8,
        index: index as u8,
    }
}

/// Selects operating point `index` (`0..=6`) from local OPS `ops_id` (`0..=15`)
/// on extended layer `xlayer_id` (`0..=30`).
///
/// Filters embedded and temporal layers only within `xlayer_id`; other extended
/// layers remain selected. If `xlayer_id > 30`, `ops_id > 15`, or `index > 6`,
/// returns a canonical invalid selector that `splot_open` and
/// `splot_open_with_atlases` reject with `SPLOT_EINVAL`.
#[unsafe(no_mangle)]
pub extern "C" fn splot_op_local(xlayer_id: u32, ops_id: u32, index: u32) -> SplotOperatingPoint {
    if xlayer_id > u32::from(MAX_XLAYER_ID)
        || ops_id > u32::from(MAX_OPS_ID)
        || index > u32::from(MAX_OP_INDEX)
    {
        return INVALID_OPERATING_POINT;
    }
    SplotOperatingPoint {
        scope: SCOPE_LOCAL,
        xlayer_id: xlayer_id as u8,
        ops_id: ops_id as u8,
        index: index as u8,
    }
}

/// Fills `settings` with the defaults.
///
/// `settings` is a plain value output; uninitialized aligned storage is
/// permitted.
///
/// # Safety
/// `settings` is null or points to writable, aligned memory for one
/// `SplotSettings`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_default_settings(settings: *mut SplotSettings) {
    if !settings.is_null() && settings.is_aligned() {
        unsafe {
            settings.write(SplotSettings {
                n_threads: 0,
                max_frames_in_flight: 0,
                skip_film_grain: 0,
                temporal_output_mask: 0,
                embedded_output_mask: 0,
                reserved0: 0,
                extended_output_mask: 0,
                operating_point: splot_op_none(),
                reserved: [0; 20],
            });
        }
    }
}

/// Opens a decoder and stores it in `*out`.
///
/// `*out` is an owning output slot and must be initialized to `NULL`. If `out`
/// is null, unaligned, overlaps `settings`, or already holds a non-null handle,
/// this returns `SPLOT_EINVAL` and leaves `*out` unchanged.
///
/// Returns `SPLOT_OK`, `SPLOT_EINVAL` for invalid pointers, an occupied
/// `*out`, a `skip_film_grain` above 1, `temporal_output_mask` above `15`,
/// invalid operating-point settings, or nonzero reserved bytes, or
/// `SPLOT_EDECODE` when the worker pool cannot start. On failure with a valid
/// null-initialized `*out`, `*out` remains `NULL`, so no `SplotDecoder` is
/// produced and only `splot_strerror` status text is available.
///
/// # Safety
/// `out` is null or points to aligned, writable storage initialized to `NULL`
/// (or an existing handle, which is rejected unchanged). `settings` is null or
/// points to an initialized `SplotSettings` that does not overlap `out`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_open(
    out: *mut *mut SplotDecoder,
    settings: *const SplotSettings,
) -> c_int {
    unsafe { splot_open_with_atlases(out, settings, ptr::null(), 0) }
}

fn ranges_overlap<A, B>(a: *const A, b: *const B) -> bool {
    slice_overlaps(a, b, 1)
}

fn slice_overlaps<A, B>(item: *const A, slice: *const B, count: usize) -> bool {
    let Some(byte_len) = count.checked_mul(size_of::<B>()) else {
        return true;
    };
    if byte_len == 0 {
        return false;
    }
    let a_start = item.addr();
    let a_end = a_start.saturating_add(size_of::<A>());
    let b_start = slice.addr();
    let b_end = b_start.saturating_add(byte_len);
    a_start < b_end && b_start < a_end
}

type PictureOwner = Picture;

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PictureOwner>();
};

/// Validates a non-overlapping plain view destination `out`, clears `*out` to
/// `empty`, borrows the live [`Picture`] behind `picture`, and writes the built
/// value into `*out`.
///
/// # Safety
/// `picture` is null or points to an initialized live or empty [`SplotPicture`]
/// that stays alive and is not concurrently released during this call. `out` is
/// null or points to writable, aligned storage for one `T` that does not
/// overlap `picture`.
pub(crate) unsafe fn write_picture_view<T>(
    picture: *const SplotPicture,
    out: *mut T,
    empty: T,
    build: impl FnOnce(&Picture) -> Option<T>,
) -> c_int {
    if out.is_null() || !out.is_aligned() || (!picture.is_null() && ranges_overlap(out, picture)) {
        return SPLOT_EINVAL;
    }
    let owner = if picture.is_null() || !picture.is_aligned() {
        ptr::null()
    } else {
        unsafe { (*picture).internal }
            .cast::<PictureOwner>()
            .cast_const()
    };
    if let Some(value) = (!owner.is_null())
        .then(|| unsafe { &*owner })
        .and_then(build)
    {
        unsafe { out.write(value) };
        SPLOT_OK
    } else {
        unsafe { out.write(empty) };
        SPLOT_EINVAL
    }
}

fn open_decoder(
    out: &mut *mut SplotDecoder,
    settings: &SplotSettings,
    atlases: ExternalAtlases,
) -> c_int {
    if settings.skip_film_grain > 1
        || settings.temporal_output_mask > 0x0F
        || settings.reserved0 != 0
        || (settings.extended_output_mask & (1u32 << 31)) != 0
        || settings.reserved.iter().any(|&byte| byte != 0)
    {
        return SPLOT_EINVAL;
    }
    let has_output_masks = settings.temporal_output_mask != 0
        || settings.embedded_output_mask != 0
        || settings.extended_output_mask != 0;
    let op = settings.operating_point;
    let operating_point_selection = match op.scope {
        SCOPE_NONE => {
            if op.xlayer_id != 0 || op.ops_id != 0 || op.index != 0 {
                return SPLOT_EINVAL;
            }
            OperatingPointSelection::None
        }
        SCOPE_GLOBAL => {
            if has_output_masks
                || op.xlayer_id != 0
                || op.ops_id > MAX_OPS_ID
                || op.index > MAX_OP_INDEX
            {
                return SPLOT_EINVAL;
            }
            OperatingPointSelection::Global {
                ops_id: op.ops_id,
                op_index: op.index,
            }
        }
        SCOPE_LOCAL => {
            if has_output_masks
                || op.xlayer_id > MAX_XLAYER_ID
                || op.ops_id > MAX_OPS_ID
                || op.index > MAX_OP_INDEX
            {
                return SPLOT_EINVAL;
            }
            OperatingPointSelection::Local {
                xlayer_id: ExtendedLayerId::from_bits(op.xlayer_id),
                ops_id: op.ops_id,
                op_index: op.index,
            }
        }
        _ => return SPLOT_EINVAL,
    };
    let temporal_selection = if settings.temporal_output_mask != 0 {
        TemporalLayerSelection::OutputMask(settings.temporal_output_mask)
    } else {
        TemporalLayerSelection::All
    };
    let embedded_selection = if settings.embedded_output_mask != 0 {
        EmbeddedLayerSelection::OutputMask(settings.embedded_output_mask)
    } else {
        EmbeddedLayerSelection::All
    };
    let extended_selection = if settings.extended_output_mask != 0 {
        ExtendedLayerSelection::OutputMask(settings.extended_output_mask)
    } else {
        ExtendedLayerSelection::All
    };
    let count = |value: u32| NonZeroUsize::new(value as usize);
    let settings = DecoderSettings::default()
        .with_threads(count(settings.n_threads).map_or(ThreadCount::Auto, ThreadCount::Fixed))
        .with_frame_delay(
            count(settings.max_frames_in_flight)
                .map_or(FrameDelay::Auto, |depth| FrameDelay::from(depth.get())),
        )
        .with_skip_film_grain(settings.skip_film_grain == 1)
        .with_temporal_layer_selection(temporal_selection)
        .with_embedded_layer_selection(embedded_selection)
        .with_extended_layer_selection(extended_selection)
        .with_operating_point_selection(operating_point_selection);
    match Decoder::new_with_external_atlases(settings, atlases) {
        Ok(decoder) => {
            *out = Box::into_raw(Box::new(SplotDecoder {
                decoder,
                drained: false,
                last_error: None,
            }));
            SPLOT_OK
        }
        Err(_) => SPLOT_EDECODE,
    }
}

/// Sends one complete temporal unit of `size` bytes. The decoder copies it.
///
/// `SPLOT_OK` accepts the entire unit; the caller may release or reuse `data`
/// immediately after return. `SPLOT_EAGAIN` accepts none of the unit because
/// the input queue is full; take pictures with `splot_get_picture` (which
/// blocks while the input queue is full) or `splot_wait_picture`, then send
/// the same unit again.
///
/// An accepted zero-length call (`size == 0`, with `data` null or non-null) is
/// a no-op and does not end the stream; ordinary session-state and
/// backpressure checks still apply.
///
/// Returns:
/// - `SPLOT_OK`: the whole unit was accepted and copied (or `size == 0`).
/// - `SPLOT_EAGAIN`: the input queue is full; no bytes were accepted.
/// - `SPLOT_EINVAL`: `decoder` is null/unaligned, or `size > 0` with null
///   `data` or `size > PTRDIFF_MAX`.
/// - `SPLOT_EDECODE`: an asynchronous decode failure ended the session (reported
///   once; later calls return `SPLOT_ESTATE` until `splot_flush`), or the unit
///   exceeds the input byte limit (rejected synchronously without enqueuing;
///   `splot_flush` resets the byte counter).
/// - `SPLOT_ESTATE`: the decoder is draining (after `splot_drain`) or an
///   earlier `SPLOT_EDECODE` was already reported; call `splot_flush` to start
///   a new session.
///
/// # Safety
/// `decoder` is null or points to an open decoder (serialized with all other
/// calls on the same handle). `data` points to `size` readable bytes (it may
/// be null when `size` is 0); `props` is null or points to a `SplotDataProps`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_send_data(
    decoder: *mut SplotDecoder,
    data: *const u8,
    size: usize,
    props: *const SplotDataProps,
) -> c_int {
    let Some(SplotDecoder {
        decoder,
        last_error,
        ..
    }) = (unsafe { decoder.as_mut() })
    else {
        return SPLOT_EINVAL;
    };
    // SAFETY: The caller keeps the input readable for this call.
    let Some(data) = (unsafe { borrowed_slice(data, size) }) else {
        return SPLOT_EINVAL;
    };
    let props = unsafe { props.as_ref() }.copied().unwrap_or_default();
    let props = DataProps::default()
        .with_pts(props.pts)
        .with_duration(props.duration)
        .with_user_data(props.user_data);
    match decoder.send_data(data, props) {
        Ok(SendStatus::Accepted) => SPLOT_OK,
        Ok(SendStatus::Full) => SPLOT_EAGAIN,
        Err(error) => record_decoder_error(last_error, &error),
    }
}

/// # Safety
/// For a nonempty slice, the caller supplies one live, readable array of
/// `count` initialized elements. Its bytes must remain immutable during the borrow.
unsafe fn borrowed_slice<'a, T>(data: *const T, count: usize) -> Option<&'a [T]> {
    if count == 0 {
        return Some(&[]);
    }
    if data.is_null()
        || !data.is_aligned()
        || count.checked_mul(size_of::<T>())? > isize::MAX as usize
    {
        return None;
    }
    // SAFETY: The checks cover alignment and size. The caller guarantees the array.
    Some(unsafe { core::slice::from_raw_parts(data, count) })
}

/// Marks end of input so held units finish decoding and `splot_get_picture` /
/// `splot_wait_picture` return all remaining pictures followed by `SPLOT_EOF`.
///
/// Calling `splot_drain` repeatedly is idempotent and does not clear a failed
/// session. After `splot_drain`, `splot_send_data` returns `SPLOT_ESTATE` (or
/// an unreported `SPLOT_EDECODE` once) until `splot_flush`.
///
/// # Safety
/// `decoder` is null or points to an open decoder (serialized with all other
/// calls on the same handle).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_drain(decoder: *mut SplotDecoder) {
    if let Some(SplotDecoder {
        decoder, drained, ..
    }) = unsafe { decoder.as_mut() }
    {
        decoder.drain();
        *drained = true;
    }
}

/// Discards all queued input and unread output pictures and starts a new
/// session on the same worker threads and sample storage, for seeking or to
/// recover after `SPLOT_EDECODE`.
///
/// May wait for frames currently in decode to finish (in-flight frame tasks
/// are not interrupted mid-frame). Clears draining and failed states, clears
/// any diagnostic retained for `splot_decoder_error`, resets input byte limits,
/// and restores any initial external atlas layouts supplied to
/// `splot_open_with_atlases`. Decoding resumes at a temporal unit starting a
/// random-access point (a sequence header with a closed-loop key, open-loop
/// key, or RAS frame). Pictures already returned stay valid until released
/// with `splot_picture_unref`.
///
/// # Safety
/// `decoder` is null or points to an open decoder (serialized with all other
/// calls on the same handle).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_flush(decoder: *mut SplotDecoder) {
    if let Some(SplotDecoder {
        decoder,
        drained,
        last_error,
    }) = unsafe { decoder.as_mut() }
    {
        decoder.flush();
        *drained = false;
        *last_error = None;
    }
}

/// Takes the next picture in display order into the empty owning slot `*out`.
///
/// `*out` must be initialized and empty (`out->internal == NULL`). If `out` is
/// null, unaligned, overlaps `decoder`, or already owns a picture, this returns
/// `SPLOT_EINVAL` and leaves `*out` unchanged without consuming decoder output.
///
/// This is not an unconditional nonblocking poll:
/// - If a picture is ready in the output queue, returns `SPLOT_OK`.
/// - If no picture is ready and the decoder is not draining and can still
///   accept more input, returns `SPLOT_EAGAIN` immediately (even while worker
///   threads are still decoding already-submitted units). Advance by sending
///   the next temporal unit, calling `splot_wait_picture` to settle submitted
///   work, or calling `splot_drain` at end of stream.
/// - If the input queue is full or the decoder is draining, this blocks until
///   a picture is ready (`SPLOT_OK`), draining completes (`SPLOT_EOF`), or a
///   decode failure occurs (`SPLOT_EDECODE` once, then `SPLOT_ESTATE`).
///
/// Returns `SPLOT_OK`, `SPLOT_EAGAIN`, `SPLOT_EOF`, `SPLOT_EINVAL`,
/// `SPLOT_EDECODE` (once for the substantive session failure), or
/// `SPLOT_ESTATE` (once any previously queued pictures have been taken after
/// `SPLOT_EDECODE` was already reported, until `splot_flush`). With a valid
/// empty `*out`, any non-`SPLOT_OK` result leaves `*out` in the canonical empty
/// state.
///
/// # Safety
/// `decoder` is null or points to an open decoder (serialized with all other
/// calls on the same handle). `out` is null or points to an initialized
/// `SplotPicture` (zero-initialized, previously released with
/// `splot_picture_unref`, or currently live, which is rejected unchanged).
/// Uninitialized storage or fabricated ownership tokens are undefined behavior.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_get_picture(
    decoder: *mut SplotDecoder,
    out: *mut SplotPicture,
) -> c_int {
    unsafe { take_picture(decoder, out, Decoder::get_picture) }
}

/// Takes the next picture in display order, returning an already-queued
/// picture immediately or blocking until a picture is ready or all temporal
/// units submitted so far have settled.
///
/// Unlike `splot_get_picture`, when no picture is ready yet this does not
/// return `SPLOT_EAGAIN` while submitted units are still decoding:
/// - `SPLOT_OK`: a display-order picture was stored in `*out` (returned
///   immediately if already queued, without waiting for later units to settle).
/// - `SPLOT_EAGAIN`: every temporal unit submitted so far has finished
///   decoding and yields no further display-order picture yet (for example, a
///   non-displayed reference frame). Does not declare end of stream.
/// - `SPLOT_EOF`: after `splot_drain`, every picture has been returned.
/// - `SPLOT_EINVAL`: invalid/overlapping/occupied `*out` (leaving `*out`
///   unchanged) or null/unaligned `decoder` (leaving valid empty `*out`
///   canonically empty).
/// - `SPLOT_EDECODE`: substantive session failure (reported once, after any
///   already-queued pictures are taken).
/// - `SPLOT_ESTATE`: subsequent calls after `SPLOT_EDECODE` (and any
///   already-queued pictures) until `splot_flush`.
///
/// After `splot_drain`, behaves like `splot_get_picture`.
///
/// # Safety
/// As `splot_get_picture`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_wait_picture(
    decoder: *mut SplotDecoder,
    out: *mut SplotPicture,
) -> c_int {
    unsafe { take_picture(decoder, out, Decoder::wait_picture) }
}

/// Validates an empty, non-overlapping owning picture destination `out`.
/// Returns `false` leaving `*out` untouched when `out` is null, unaligned,
/// occupied, or overlaps `other`. Otherwise, if `other` is null or unaligned,
/// writes the canonical empty picture into `*out` and returns `false`.
///
/// # Safety
/// `out` is null or points to an initialized `SplotPicture`.
unsafe fn prepare_picture_out<T>(out: *mut SplotPicture, other: *const T) -> bool {
    if out.is_null()
        || !out.is_aligned()
        || (!other.is_null() && ranges_overlap(out, other))
        || !(unsafe { (*out).internal }).is_null()
    {
        return false;
    }
    if other.is_null() || !other.is_aligned() {
        unsafe { out.write(empty_picture()) };
        return false;
    }
    true
}

/// # Safety
/// As [`splot_get_picture`].
unsafe fn take_picture(
    decoder: *mut SplotDecoder,
    out: *mut SplotPicture,
    take: fn(&mut Decoder) -> splot_decode::Result<Option<Picture>>,
) -> c_int {
    if !unsafe { prepare_picture_out(out, decoder.cast_const()) } {
        return SPLOT_EINVAL;
    }
    let SplotDecoder {
        decoder,
        drained,
        last_error,
    } = unsafe { &mut *decoder };
    match take(decoder) {
        Ok(Some(picture)) => {
            unsafe { out.write(c_picture(picture)) };
            SPLOT_OK
        }
        Ok(None) => {
            unsafe { out.write(empty_picture()) };
            if *drained { SPLOT_EOF } else { SPLOT_EAGAIN }
        }
        Err(error) => {
            unsafe { out.write(empty_picture()) };
            record_decoder_error(last_error, &error)
        }
    }
}

/// Validates an empty owning destination `out` and live non-overlapping
/// `source`. Writes the canonical empty picture into `out` when `out` is valid
/// and empty but `source` is null, unaligned, or empty.
///
/// # Safety
/// `out` and `source` satisfy the preconditions of [`splot_picture_ref`] and
/// [`splot_apply_grain`].
unsafe fn prepare_picture_source(
    out: *mut SplotPicture,
    source: *const SplotPicture,
) -> Option<*const PictureOwner> {
    if !unsafe { prepare_picture_out(out, source) } {
        return None;
    }
    let owner = unsafe { (*source).internal }
        .cast::<PictureOwner>()
        .cast_const();
    if owner.is_null() {
        unsafe { out.write(empty_picture()) };
        return None;
    }
    Some(owner)
}

/// Acquires an independent releasable reference to `source` in `*out`.
///
/// Both `*out` and `*source` borrow the same immutable sample planes, metadata,
/// and deferred film-grain state without copying pixels, decoding, or applying
/// film grain. Struct assignment or `memcpy` does not acquire ownership; release
/// each owned reference with `splot_picture_unref` exactly once, in any order
/// and on any thread, even after `splot_flush` or `splot_close`.
///
/// `*out` must be initialized and empty (`out->internal == NULL`). Returns
/// `SPLOT_EINVAL` and leaves `*out` unchanged when `out` is null, unaligned,
/// occupied, or aliases/overlaps `source`. Returns `SPLOT_EINVAL` with a
/// canonical empty `*out` when `source` is null, unaligned, or empty.
///
/// # Safety
/// `out` is null or points to an initialized `SplotPicture` (zeroed, released,
/// or live, which is rejected unchanged). `source` is null or points to a live
/// or empty `SplotPicture` that stays alive and is not concurrently released
/// during this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_picture_ref(
    out: *mut SplotPicture,
    source: *const SplotPicture,
) -> c_int {
    let Some(owner) = (unsafe { prepare_picture_source(out, source) }) else {
        return SPLOT_EINVAL;
    };
    unsafe {
        Arc::increment_strong_count(owner);
        out.write(c_picture_from_owner(owner));
    }
    SPLOT_OK
}

/// Stores in the empty owning slot `*out` the picture `picture` with the film
/// grain of AV2 § 7.21.7 applied.
///
/// This operation is context-free (needs no decoder), source-preserving, and
/// idempotent:
/// - `SPLOT_FILM_GRAIN_STATE_PENDING`: synthesizes grain into new sample
///   planes and returns `SPLOT_FILM_GRAIN_STATE_APPLIED` (`picture` stays
///   unchanged with `SPLOT_FILM_GRAIN_STATE_PENDING`).
/// - `SPLOT_FILM_GRAIN_STATE_APPLIED` or `SPLOT_FILM_GRAIN_STATE_NONE`: returns
///   a separately owned picture sharing `picture`'s existing samples without
///   re-applying grain, preserving `APPLIED` or `NONE`.
///
/// Release both references independently with `splot_picture_unref`.
///
/// `*out` must be initialized and empty (`out->internal == NULL`). Returns
/// `SPLOT_OK`, `SPLOT_EINVAL` (leaving `*out` unchanged if `out` is
/// occupied or aliases/overlaps `picture`, or leaving `*out` canonically empty
/// if `picture` is null or empty), or `SPLOT_EDECODE` when synthesis fails
/// (leaving `*out` canonically empty; because this call is context-free, only
/// `splot_strerror` status text is available and no decoder error is updated).
///
/// # Safety
/// `picture` is null or points to a live or empty `SplotPicture` that stays
/// alive and is not concurrently released during this call. `out` is null or
/// points to an initialized `SplotPicture` (zeroed, released, or live, which is
/// rejected unchanged).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_apply_grain(
    out: *mut SplotPicture,
    picture: *const SplotPicture,
) -> c_int {
    let Some(owner) = (unsafe { prepare_picture_source(out, picture) }) else {
        return SPLOT_EINVAL;
    };
    let source = unsafe { &*owner };
    if let Ok(grained) = source.apply_film_grain() {
        unsafe { out.write(c_picture(grained)) };
        SPLOT_OK
    } else {
        unsafe { out.write(empty_picture()) };
        SPLOT_EDECODE
    }
}

/// Reads the 64-byte-aligned backing storage geometry and visible rectangle of
/// `plane` (`0` = Y, `1` = U, `2` = V) for a live `picture`.
///
/// `*out` is a plain borrowed view output (no ownership transfer and no release
/// required); writable, aligned, uninitialized storage is permitted. The view
/// borrows `picture`'s existing sample buffer without copying or allocating,
/// remains valid while that picture reference stays live (including after
/// `splot_flush` and `splot_close`), and describes the actual returned
/// picture (for example, when `splot_apply_grain` synthesizes pending grain,
/// the output reports its materialized planes with visible origin `(0, 0)`,
/// while grain-free or already-grained passthrough keeps the shared storage).
///
/// For every present plane, `picture->planes[plane].data` equals
/// `(const uint8_t *)out->data + out->visible_y * out->stride +
/// out->visible_x * bytes_per_sample`.
///
/// Returns `SPLOT_OK` with a populated descriptor for present planes, or
/// `SPLOT_OK` with a zeroed descriptor for valid U/V indices (`1` or `2`) on
/// a monochrome (`SPLOT_PIXEL_LAYOUT_I400`) picture. Returns `SPLOT_EINVAL`
/// for a null, unaligned, or overlapping `out` (leaving overlapping storage
/// untouched), or for a null, unaligned, or empty `picture` or `plane > 2`
/// (zeroing a valid non-overlapping `*out`).
///
/// # Safety
/// `picture` is null or points to a live or empty `SplotPicture` that stays
/// alive and is not concurrently released during this call. `out` is null or
/// points to writable, aligned storage for one `SplotPlaneStorage` that does
/// not overlap `picture`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_picture_plane_storage(
    picture: *const SplotPicture,
    plane: u32,
    out: *mut SplotPlaneStorage,
) -> c_int {
    unsafe {
        write_picture_view(picture, out, EMPTY_PLANE_STORAGE, |picture| {
            let plane_id = match plane {
                0 => PlaneId::Y,
                1 => PlaneId::U,
                2 => PlaneId::V,
                _ => return None,
            };
            let storage = match picture.decoded_frame() {
                Some(PictureFrame::Eight(frame)) => frame.plane(plane_id).map(|p| {
                    let size = p.storage_size();
                    plane_storage(p.as_plane_ref(), size.width(), size.height())
                }),
                Some(PictureFrame::Ten(frame)) => frame.plane(plane_id).map(|p| {
                    let size = p.storage_size();
                    plane_storage(p.as_plane_ref(), size.width(), size.height())
                }),
                None => None,
            };
            Some(storage.unwrap_or(EMPTY_PLANE_STORAGE))
        })
    }
}

/// Releases one owned picture reference from `splot_get_picture`,
/// `splot_wait_picture`, `splot_picture_ref`, or `splot_apply_grain` and
/// resets `*picture` to the canonical empty state. Safe on null or empty
/// pictures.
///
/// # Safety
/// `picture` is null or points to an initialized live or empty `SplotPicture`.
/// Do not call concurrently with another operation on the same `SplotPicture`
/// slot.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_picture_unref(picture: *mut SplotPicture) {
    if picture.is_null() || !picture.is_aligned() {
        return;
    }
    let internal = unsafe { (*picture).internal };
    unsafe { picture.write(empty_picture()) };
    if !internal.is_null() {
        drop(unsafe { Arc::from_raw(internal.cast::<PictureOwner>()) });
    }
}

/// Stops worker threads, frees the decoder, and sets `*decoder` to `NULL`.
///
/// May wait for worker shutdown. Safe on null `decoder` or `*decoder == NULL`.
/// Pictures already returned stay valid until released with
/// `splot_picture_unref`.
///
/// # Safety
/// `decoder` is null or points to a null handle or an open decoder handle
/// (not accessed concurrently by any other thread).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn splot_close(decoder: *mut *mut SplotDecoder) {
    let Some(decoder) = (unsafe { decoder.as_mut() }) else {
        return;
    };
    let owned = core::mem::replace(decoder, ptr::null_mut());
    if !owned.is_null() {
        drop(unsafe { Box::from_raw(owned) });
    }
}

fn sanitize_c_message(message: &str) -> Box<[u8]> {
    let mut bytes = Vec::with_capacity(message.len().saturating_add(1));
    bytes.extend(
        message
            .as_bytes()
            .iter()
            .map(|&byte| if byte == 0 { b'?' } else { byte }),
    );
    bytes.push(0);
    bytes.into_boxed_slice()
}

fn record_decoder_error(last_error: &mut Option<Box<[u8]>>, error: &DecodeError) -> c_int {
    if matches!(error, DecodeError::State { .. }) {
        SPLOT_ESTATE
    } else {
        *last_error = Some(sanitize_c_message(&error.to_string()));
        SPLOT_EDECODE
    }
}

const EMPTY_PLANE: SplotPlane = SplotPlane {
    data: ptr::null(),
    stride: 0,
    width: 0,
    height: 0,
};

const EMPTY_PLANE_STORAGE: SplotPlaneStorage = SplotPlaneStorage {
    data: ptr::null(),
    stride: 0,
    storage_width: 0,
    storage_height: 0,
    visible_x: 0,
    visible_y: 0,
    visible_width: 0,
    visible_height: 0,
};

const EMPTY_OBU_LOCATION: SplotObuLocation = SplotObuLocation {
    user_data: 0,
    offset: 0,
};

const fn empty_picture() -> SplotPicture {
    SplotPicture {
        planes: [EMPTY_PLANE; 3],
        width: 0,
        height: 0,
        bit_depth: 0,
        layout: SplotPixelLayout::I400,
        color: SplotColor {
            primaries: 0,
            transfer: 0,
            matrix: 0,
            full_range: 0,
        },
        props: SplotDataProps {
            pts: 0,
            duration: 0,
            user_data: 0,
        },
        film_grain_state: SplotFilmGrainState::None,
        frame_type: SplotFrameType::None,
        temporal_layer_id: 0,
        embedded_layer_id: 0,
        extended_layer_id: 0,
        provenance: SplotPictureProvenance {
            coded: EMPTY_OBU_LOCATION,
            display: EMPTY_OBU_LOCATION,
            sequence_header: EMPTY_OBU_LOCATION,
        },
        atlas_count: 0,
        internal: ptr::null_mut(),
    }
}

fn c_picture(picture: Picture) -> SplotPicture {
    let owner = Arc::into_raw(Arc::new(picture));
    unsafe { c_picture_from_owner(owner) }
}

/// Builds a `SplotPicture` descriptor referencing `owner` (an owned `Arc`
/// pointer whose strong count has already been accounted for).
///
/// # Safety
/// `owner` must be a valid pointer returned by `Arc::into_raw` for a live
/// `PictureOwner`.
unsafe fn c_picture_from_owner(owner: *const PictureOwner) -> SplotPicture {
    let picture = unsafe { &*owner };
    let mut out = empty_picture();
    for (index, plane) in [PlaneId::Y, PlaneId::U, PlaneId::V].into_iter().enumerate() {
        out.planes[index] = match picture.plane(plane) {
            Some(PictureSamples::Eight(plane)) => visible_plane(plane),
            Some(PictureSamples::Ten(plane)) => visible_plane(plane),
            None => EMPTY_PLANE,
        };
    }
    let color = picture
        .content_interpretation()
        .map_or(DerivedColorInfo::UNSPECIFIED, |content| {
            content.derived_color()
        });
    let props = picture.props();
    out.width = picture.width() as u32;
    out.height = picture.height() as u32;
    out.bit_depth = match picture.bit_depth() {
        BitDepth::Eight => 8,
        BitDepth::Ten => 10,
    };
    out.layout = match picture.pixel_format() {
        PixelFormat::Monochrome => SplotPixelLayout::I400,
        PixelFormat::Yuv420 => SplotPixelLayout::I420,
        PixelFormat::Yuv422 => SplotPixelLayout::I422,
        PixelFormat::Yuv444 => SplotPixelLayout::I444,
    };
    out.color = SplotColor {
        primaries: color.code_points.color_primaries,
        transfer: color.code_points.transfer_characteristics,
        matrix: color.code_points.matrix_coefficients,
        full_range: u8::from(color.full_range),
    };
    out.props = SplotDataProps {
        pts: props.pts,
        duration: props.duration,
        user_data: props.user_data,
    };
    out.film_grain_state = match picture.film_grain_state() {
        FilmGrainState::None => SplotFilmGrainState::None,
        FilmGrainState::Pending => SplotFilmGrainState::Pending,
        FilmGrainState::Applied => SplotFilmGrainState::Applied,
    };
    out.frame_type = match picture.frame_type() {
        Some(FrameType::Key) => SplotFrameType::Key,
        Some(FrameType::Inter) => SplotFrameType::Inter,
        Some(FrameType::IntraOnly) => SplotFrameType::IntraOnly,
        Some(FrameType::Switch) => SplotFrameType::Switch,
        _ => SplotFrameType::None,
    };
    out.temporal_layer_id = picture.temporal_layer_id().get();
    out.embedded_layer_id = picture.embedded_layer_id().get();
    out.extended_layer_id = picture.extended_layer_id().get();
    out.atlas_count = picture.atlas_associations().len();
    out.provenance = picture.provenance().into();
    out.internal = owner.cast_mut().cast();
    out
}

/// Visible plane view derived from `plane`'s backing slice and visible rectangle.
fn visible_plane<T: splot_decode::ReconSample>(plane: PlaneRef<'_, T>) -> SplotPlane {
    let visible = plane.visible_rect();
    let stride_samples = plane.stride_samples();
    let offset_samples = visible.y() * stride_samples + visible.x();
    SplotPlane {
        data: plane.samples().as_ptr().wrapping_add(offset_samples).cast(),
        stride: (stride_samples * size_of::<T>()) as isize,
        width: visible.width() as u32,
        height: visible.height() as u32,
    }
}

/// Backing storage descriptor for one plane.
fn plane_storage<T: splot_decode::ReconSample>(
    plane: PlaneRef<'_, T>,
    storage_width: usize,
    storage_height: usize,
) -> SplotPlaneStorage {
    let visible = plane.visible_rect();
    SplotPlaneStorage {
        data: plane.samples().as_ptr().cast(),
        stride: (plane.stride_samples() * size_of::<T>()) as isize,
        storage_width: storage_width as u32,
        storage_height: storage_height as u32,
        visible_x: visible.x() as u32,
        visible_y: visible.y() as u32,
        visible_width: visible.width() as u32,
        visible_height: visible.height() as u32,
    }
}

#[cfg(test)]
mod tests {
    use core::ffi::CStr;

    use super::sanitize_c_message;

    #[test]
    fn sanitize_c_message_replaces_interior_nuls_without_panicking() {
        for (input, expected) in [
            ("", ""),
            ("corrupt frame", "corrupt frame"),
            ("bad\0byte\0end", "bad?byte?end"),
            ("\0\0", "??"),
        ] {
            let sanitized = sanitize_c_message(input);
            let cstr = CStr::from_bytes_with_nul(&sanitized)
                .expect("sanitized diagnostic must contain one trailing NUL");
            assert_eq!(cstr.to_str().expect("UTF-8 diagnostic"), expected);
        }
    }
}
