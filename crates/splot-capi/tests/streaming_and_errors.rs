// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deterministic streaming progress, blocking, settle, drain, and recovery
//! tests for the C API.

#![allow(unsafe_code)]
#![expect(clippy::unwrap_used)]

use core::ffi::CStr;
use core::ptr;

use splot_capi::*;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    DataProps, DecodeContext, DecodeOptions, DecodeRuntimeConfig, Decoder, DecoderSettings,
    TemporalLayerSelection, ThreadCount,
};

const EIGHT_FRAME: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);
const TLAYER_DEPENDENT: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-tlayer2-dependent-8bit.ivf");
const ATLAS: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-8bit.obu"
);
const SIDECAR: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/needs-external-hls/syn-atlas-local-8bit.annexb"
);

fn units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut reader = TemporalUnitReader::new(stream);
    let mut out = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        out.push(unit.bytes.to_vec());
    }
    out
}

fn batch_raw(ivf: &[u8]) -> Vec<u8> {
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut raw = Vec::new();
    context
        .decode_raw_bytes(ivf, DecodeOptions::default(), &mut raw)
        .unwrap();
    raw
}

fn append(picture: &SplotPicture, out: &mut Vec<u8>) {
    let bytes = (picture.bit_depth as usize).div_ceil(8);
    for plane in &picture.planes {
        if plane.data.is_null() {
            continue;
        }
        let row_bytes = plane.width as usize * bytes;
        for row in 0..plane.height as usize {
            let slice = unsafe {
                core::slice::from_raw_parts(
                    plane.data.cast::<u8>().offset(row as isize * plane.stride),
                    row_bytes,
                )
            };
            out.extend_from_slice(slice);
        }
    }
}

fn open_single_thread(max_frames_in_flight: u32) -> *mut SplotDecoder {
    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        let mut settings = settings.assume_init();
        settings.n_threads = 1;
        settings.max_frames_in_flight = max_frames_in_flight;
        assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);
    }
    decoder
}

#[test]
fn zero_length_send_data_is_a_noop_and_respects_state_and_backpressure() {
    let stream_units = units(EIGHT_FRAME);
    let expected = batch_raw(EIGHT_FRAME);
    let mut decoder = open_single_thread(1);
    let mut raw = Vec::new();
    let mut backpressure_zero_len_hits = 0usize;

    unsafe {
        assert_eq!(
            splot_send_data(decoder, ptr::null(), 0, ptr::null()),
            SPLOT_OK
        );
        assert_eq!(
            splot_send_data(decoder, stream_units[0].as_ptr(), 0, ptr::null()),
            SPLOT_OK
        );
        let mut idle = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_wait_picture(decoder, &raw mut idle), SPLOT_EAGAIN);

        for unit in &stream_units {
            loop {
                match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => match splot_send_data(decoder, ptr::null(), 0, ptr::null()) {
                        SPLOT_EAGAIN => {
                            backpressure_zero_len_hits += 1;
                            let mut pic = core::mem::zeroed::<SplotPicture>();
                            match splot_get_picture(decoder, &raw mut pic) {
                                SPLOT_OK => {
                                    append(&pic, &mut raw);
                                    splot_picture_unref(&raw mut pic);
                                }
                                SPLOT_EAGAIN => {}
                                status => {
                                    panic!("unexpected backpressure get_picture status: {status}")
                                }
                            }
                        }
                        SPLOT_OK => {}
                        status => panic!("unexpected zero-length send_data status: {status}"),
                    },
                    status => panic!("unexpected send_data status: {status}"),
                }
            }
        }

        splot_drain(decoder);
        loop {
            let mut pic = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(decoder, &raw mut pic) {
                SPLOT_OK => {
                    append(&pic, &mut raw);
                    splot_picture_unref(&raw mut pic);
                }
                SPLOT_EOF => break,
                status => panic!("unexpected drain status: {status}"),
            }
        }
        splot_close(&raw mut decoder);
    }

    assert!(backpressure_zero_len_hits > 0);
    assert!(raw == expected);
}

#[test]
fn wait_picture_settles_non_displayed_reference_without_eof() {
    let stream_units = units(TLAYER_DEPENDENT);
    assert_eq!(stream_units.len(), 4);
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut expected = Vec::new();
    context
        .decode_raw_bytes(
            TLAYER_DEPENDENT,
            DecodeOptions::default()
                .with_temporal_layer_selection(TemporalLayerSelection::OutputMask(2)),
            &mut expected,
        )
        .unwrap();

    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    let mut raw = Vec::new();
    let mut per_unit_counts = Vec::new();

    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        let mut settings = settings.assume_init();
        settings.n_threads = 1;
        settings.max_frames_in_flight = 1;
        settings.temporal_output_mask = 2;
        assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);

        for unit in &stream_units {
            assert_eq!(
                splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()),
                SPLOT_OK
            );
            let mut emitted = 0usize;
            loop {
                let mut pic = core::mem::zeroed::<SplotPicture>();
                match splot_wait_picture(decoder, &raw mut pic) {
                    SPLOT_OK => {
                        emitted += 1;
                        append(&pic, &mut raw);
                        splot_picture_unref(&raw mut pic);
                    }
                    SPLOT_EAGAIN => break,
                    status => panic!("unexpected wait_picture status: {status}"),
                }
            }
            per_unit_counts.push(emitted);
        }
        splot_drain(decoder);
        let mut pic = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_wait_picture(decoder, &raw mut pic), SPLOT_EOF);
        splot_close(&raw mut decoder);
    }

    assert_eq!(per_unit_counts, [0, 1, 0, 1]);
    assert!(raw == expected);
}

#[test]
fn drain_is_idempotent_rejects_further_input_and_emits_eof() {
    let stream_units = units(EIGHT_FRAME);
    let mut decoder = open_single_thread(1);
    let mut count = 0usize;

    unsafe {
        assert_eq!(
            splot_send_data(
                decoder,
                stream_units[0].as_ptr(),
                stream_units[0].len(),
                ptr::null()
            ),
            SPLOT_OK
        );
        splot_drain(decoder);
        splot_drain(decoder);
        assert_eq!(
            splot_send_data(
                decoder,
                stream_units[0].as_ptr(),
                stream_units[0].len(),
                ptr::null()
            ),
            SPLOT_ESTATE
        );
        assert_eq!(
            splot_send_data(decoder, ptr::null(), 0, ptr::null()),
            SPLOT_ESTATE
        );

        loop {
            let mut pic = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(decoder, &raw mut pic) {
                SPLOT_OK => {
                    count += 1;
                    splot_picture_unref(&raw mut pic);
                }
                SPLOT_EOF => break,
                status => panic!("unexpected drain status: {status}"),
            }
        }
        splot_drain(decoder);
        let mut pic = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_get_picture(decoder, &raw mut pic), SPLOT_EOF);
        assert_eq!(splot_wait_picture(decoder, &raw mut pic), SPLOT_EOF);
        assert_eq!(
            splot_send_data(decoder, ptr::null(), 0, ptr::null()),
            SPLOT_ESTATE
        );
        splot_close(&raw mut decoder);
    }

    assert_eq!(count, 1);
}

#[test]
fn decode_error_transitions_to_estate_and_flush_recovers_with_external_atlases() {
    let local_start = 1931;
    let local_end = local_start + SIDECAR.len();
    assert_eq!(&ATLAS[local_start..local_end], SIDECAR);
    let suffix = [&ATLAS[1862..local_start], &ATLAS[local_end..]].concat();

    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    let entry = SplotAtlasInput {
        data: SIDECAR.as_ptr(),
        size: SIDECAR.len(),
        source_offset: 700,
    };

    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        let mut settings = settings.assume_init();
        settings.n_threads = 1;
        assert_eq!(
            splot_open_with_atlases(&raw mut decoder, &raw const settings, &raw const entry, 1),
            SPLOT_OK
        );

        let garbage = [0x01u8, 0x08, 0x05, 0x10];
        assert_eq!(
            splot_send_data(decoder, garbage.as_ptr(), garbage.len(), ptr::null()),
            SPLOT_OK
        );
        let mut pic = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_wait_picture(decoder, &raw mut pic), SPLOT_EDECODE);
        assert_eq!(splot_get_picture(decoder, &raw mut pic), SPLOT_ESTATE);
        assert_eq!(splot_wait_picture(decoder, &raw mut pic), SPLOT_ESTATE);
        assert_eq!(
            splot_send_data(decoder, garbage.as_ptr(), garbage.len(), ptr::null()),
            SPLOT_ESTATE
        );
        assert_eq!(
            splot_send_data(decoder, ptr::null(), 0, ptr::null()),
            SPLOT_ESTATE
        );
        splot_drain(decoder);
        assert_eq!(splot_get_picture(decoder, &raw mut pic), SPLOT_ESTATE);

        splot_flush(decoder);
        let mut recovered = Vec::new();
        for unit in units(&suffix) {
            loop {
                match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => {
                        let mut p = core::mem::zeroed::<SplotPicture>();
                        if splot_get_picture(decoder, &raw mut p) == SPLOT_OK {
                            recovered.push(p);
                        }
                    }
                    status => panic!("unexpected post-flush send_data status: {status}"),
                }
            }
        }
        splot_drain(decoder);
        loop {
            let mut p = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(decoder, &raw mut p) {
                SPLOT_OK => recovered.push(p),
                SPLOT_EOF => break,
                status => panic!("unexpected post-flush drain status: {status}"),
            }
        }
        splot_close(&raw mut decoder);

        assert_eq!(recovered.len(), 4);
        let mut saw_external_local = false;
        for mut picture in recovered {
            if picture.extended_layer_id == 3 {
                let mut info = core::mem::MaybeUninit::<SplotAtlasInfo>::uninit();
                assert_eq!(
                    splot_picture_atlas_info(&raw const picture, 1, info.as_mut_ptr()),
                    SPLOT_OK
                );
                let info = info.assume_init();
                assert!(info.has_layout && info.layout.external);
                assert_eq!((info.scope_xlayer_id, info.layout.atlas_offset), (3, 701));
                saw_external_local = true;
            }
            splot_picture_unref(&raw mut picture);
        }
        assert!(saw_external_local);
    }
}

#[test]
fn strerror_covers_all_statuses_and_unknown_values() {
    for (status, expected) in [
        (SPLOT_OK, "success"),
        (SPLOT_EAGAIN, "try again"),
        (SPLOT_EOF, "end of stream"),
        (SPLOT_EINVAL, "invalid argument"),
        (SPLOT_EDECODE, "decode error"),
        (SPLOT_ESTATE, "invalid decoder state"),
    ] {
        let ptr = splot_strerror(status);
        assert!(!ptr.is_null());
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
        assert_eq!(text, expected, "unexpected description for {status}");
    }

    for status in [1, 42, -6, -999, i32::MIN, i32::MAX] {
        let ptr = splot_strerror(status);
        assert!(!ptr.is_null());
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
        assert_eq!(text, "unknown status code");
    }
}

fn rust_decoder_error_for_units(stream_units: &[&[u8]]) -> Option<String> {
    let settings = DecoderSettings::default().with_threads(ThreadCount::from(1usize));
    let mut decoder = Decoder::new(settings).unwrap();
    for unit in stream_units {
        if let Err(err) = decoder.send_data(unit, DataProps::default()) {
            return Some(err.to_string());
        }
        loop {
            match decoder.wait_picture() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(err) => return Some(err.to_string()),
            }
        }
    }
    None
}

#[test]
fn decoder_error_retains_cause_across_estate_clears_on_flush_and_isolates_instances() {
    let stream_units = units(EIGHT_FRAME);
    let missing_local_atlas_suffix = [&ATLAS[1862..1931], &ATLAS[1931 + SIDECAR.len()..]].concat();
    let missing_atlas_units = units(&missing_local_atlas_suffix);
    let garbage = [0x01u8, 0x08, 0x05, 0x10];
    let expected_err_a = rust_decoder_error_for_units(&[&garbage]).unwrap();
    let missing_atlas_slices: Vec<&[u8]> = missing_atlas_units.iter().map(Vec::as_slice).collect();
    let expected_err_b = rust_decoder_error_for_units(&missing_atlas_slices).unwrap();
    assert_ne!(expected_err_a, expected_err_b);

    let mut dec_a = open_single_thread(1);
    let mut dec_b = open_single_thread(1);

    unsafe {
        assert!(splot_decoder_error(ptr::null()).is_null());
        assert!(splot_decoder_error(dec_a.wrapping_byte_add(1)).is_null());
        assert!(splot_decoder_error(dec_a).is_null());
        assert!(splot_decoder_error(dec_b).is_null());

        assert_eq!(
            splot_send_data(
                dec_a,
                stream_units[0].as_ptr(),
                stream_units[0].len(),
                ptr::null()
            ),
            SPLOT_OK
        );
        let mut pic = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_wait_picture(dec_a, &raw mut pic), SPLOT_OK);
        splot_picture_unref(&raw mut pic);
        assert_eq!(splot_wait_picture(dec_a, &raw mut pic), SPLOT_EAGAIN);
        splot_drain(dec_a);
        assert_eq!(splot_get_picture(dec_a, &raw mut pic), SPLOT_EOF);
        assert_eq!(
            splot_send_data(dec_a, ptr::null(), 0, ptr::null()),
            SPLOT_ESTATE
        );
        assert!(splot_decoder_error(dec_a).is_null());

        splot_flush(dec_a);
        assert!(splot_decoder_error(dec_a).is_null());

        assert_eq!(
            splot_send_data(dec_a, garbage.as_ptr(), garbage.len(), ptr::null()),
            SPLOT_OK
        );
        assert_eq!(splot_wait_picture(dec_a, &raw mut pic), SPLOT_EDECODE);
        let err_a_ptr = splot_decoder_error(dec_a);
        assert!(!err_a_ptr.is_null());
        let err_a = CStr::from_ptr(err_a_ptr).to_str().unwrap().to_owned();
        assert!(!err_a.is_empty());

        let mut saw_b_decode_error = false;
        for unit in &missing_atlas_units {
            match splot_send_data(dec_b, unit.as_ptr(), unit.len(), ptr::null()) {
                SPLOT_OK => {}
                SPLOT_EDECODE => {
                    saw_b_decode_error = true;
                    break;
                }
                status => panic!("unexpected dec_b send_data status: {status}"),
            }
            loop {
                let mut p = core::mem::zeroed::<SplotPicture>();
                match splot_wait_picture(dec_b, &raw mut p) {
                    SPLOT_OK => splot_picture_unref(&raw mut p),
                    SPLOT_EAGAIN => break,
                    SPLOT_EDECODE => {
                        saw_b_decode_error = true;
                        break;
                    }
                    status => panic!("unexpected dec_b wait_picture status: {status}"),
                }
            }
            if saw_b_decode_error {
                break;
            }
        }
        assert!(saw_b_decode_error);
        let err_b_ptr = splot_decoder_error(dec_b);
        assert!(!err_b_ptr.is_null());
        let err_b = CStr::from_ptr(err_b_ptr).to_str().unwrap().to_owned();
        assert_eq!(err_a, expected_err_a);
        assert_eq!(err_b, expected_err_b);
        assert_ne!(err_a, err_b);

        assert_eq!(splot_get_picture(dec_a, &raw mut pic), SPLOT_ESTATE);
        assert_eq!(splot_wait_picture(dec_a, &raw mut pic), SPLOT_ESTATE);
        assert_eq!(
            splot_send_data(dec_a, garbage.as_ptr(), garbage.len(), ptr::null()),
            SPLOT_ESTATE
        );
        assert_eq!(splot_get_picture(dec_a, ptr::null_mut()), SPLOT_EINVAL);
        assert_eq!(
            CStr::from_ptr(splot_decoder_error(dec_a)).to_str().unwrap(),
            err_a
        );
        assert_eq!(
            CStr::from_ptr(splot_decoder_error(dec_b)).to_str().unwrap(),
            err_b
        );

        splot_flush(dec_a);
        assert!(splot_decoder_error(dec_a).is_null());
        assert_eq!(
            CStr::from_ptr(splot_decoder_error(dec_b)).to_str().unwrap(),
            err_b
        );

        splot_close(&raw mut dec_a);
        assert_eq!(
            CStr::from_ptr(splot_decoder_error(dec_b)).to_str().unwrap(),
            err_b
        );
        splot_close(&raw mut dec_b);
    }
}

#[test]
fn decode_example_preserves_failures_and_cleans_up_resources() {
    use std::process::Command;

    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let scratch =
        std::env::temp_dir().join(format!("splot-capi-decode-example-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    let harness = r#"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "splot.h"

static int g_mode;
static int g_open_count;
static int g_close_count;
static int g_open_files;
static int g_live_pictures;
static int g_send_calls;
static int g_drain_calls;
static FILE *g_out_stream;
static unsigned char g_pixel[16];
static int g_dummy_decoder;

void splot_default_settings(SplotSettings *settings) {
    memset(settings, 0, sizeof *settings);
}

int splot_open(SplotDecoder **out, const SplotSettings *settings) {
    (void)settings;
    if (g_mode == 5) {
        *out = NULL;
        return SPLOT_EINVAL;
    }
    g_open_count++;
    *out = (SplotDecoder *)&g_dummy_decoder;
    return SPLOT_OK;
}

int splot_send_data(
    SplotDecoder *decoder, const uint8_t *data, size_t size, const SplotDataProps *props) {
    (void)decoder;
    (void)data;
    (void)size;
    (void)props;
    g_send_calls++;
    if ((g_mode == 1 || g_mode == 2) && g_send_calls == 1)
        return SPLOT_EAGAIN;
    if (g_mode == 2 && g_send_calls > 1)
        return SPLOT_ESTATE;
    return SPLOT_OK;
}

int splot_get_picture(SplotDecoder *decoder, SplotPicture *out) {
    (void)decoder;
    memset(out, 0, sizeof *out);
    if (g_mode == 2)
        return SPLOT_EDECODE;
    if (g_mode == 1 && g_live_pictures == 0) {
        out->planes[0].data = g_pixel;
        out->planes[0].stride = 4;
        out->planes[0].width = 4;
        out->planes[0].height = 1;
        out->width = 4;
        out->height = 1;
        out->bit_depth = 8;
        out->layout = SPLOT_PIXEL_LAYOUT_I400;
        out->internal = &g_dummy_decoder;
        g_live_pictures++;
        return SPLOT_OK;
    }
    return g_drain_calls ? SPLOT_EOF : SPLOT_EAGAIN;
}

void splot_picture_unref(SplotPicture *picture) {
    if (picture && picture->internal)
        g_live_pictures--;
    if (picture)
        memset(picture, 0, sizeof *picture);
}

void splot_drain(SplotDecoder *decoder) {
    (void)decoder;
    g_drain_calls++;
}

void splot_close(SplotDecoder **decoder) {
    if (decoder && *decoder) {
        g_close_count++;
        *decoder = NULL;
    }
}

const char *splot_version(void) {
    return "test";
}

const char *splot_strerror(int status) {
    switch (status) {
        case SPLOT_OK: return "success";
        case SPLOT_EAGAIN: return "try again";
        case SPLOT_EOF: return "end of stream";
        case SPLOT_EINVAL: return "invalid argument";
        case SPLOT_EDECODE: return "decode error";
        case SPLOT_ESTATE: return "invalid decoder state";
        default: return "unknown status code";
    }
}

const char *splot_decoder_error(const SplotDecoder *decoder) {
    assert(decoder != NULL);
    assert(g_close_count == 0);
    return g_mode == 2 ? "stubbed bitstream failure" : NULL;
}

static FILE *stub_fopen(const char *path, const char *mode) {
    FILE *stream = fopen(path, mode);
    if (stream) {
        g_open_files++;
        if (mode[0] == 'w')
            g_out_stream = stream;
    }
    return stream;
}

static int stub_fclose(FILE *stream) {
    assert(g_open_files > 0);
    g_open_files--;
    int fail = (g_mode == 4 && stream == g_out_stream);
    int rc = fclose(stream);
    return fail ? EOF : rc;
}

static size_t stub_fwrite(const void *ptr, size_t size, size_t nmemb, FILE *stream) {
    if (g_mode == 1)
        return 0;
    return fwrite(ptr, size, nmemb, stream);
}

static size_t stub_fread(void *ptr, size_t size, size_t nmemb, FILE *stream) {
    if (g_mode == 3 && size == 1 && nmemb == 12)
        return 0;
    return fread(ptr, size, nmemb, stream);
}

static int stub_ferror(FILE *stream) {
    if (g_mode == 3)
        return 1;
    return ferror(stream);
}

#undef fopen
#undef fclose
#undef fwrite
#undef fread
#undef ferror
#define fopen stub_fopen
#define fclose stub_fclose
#define fwrite stub_fwrite
#define fread stub_fread
#define ferror stub_ferror
#define main example_main
#include "decode.c"
#undef main
#undef ferror
#undef fread
#undef fwrite
#undef fclose
#undef fopen

int main(int argc, char **argv) {
    assert(argc == 4);
    g_mode = atoi(argv[1]);
    char *args[3] = { argv[0], argv[2], argv[3] };
    int rc = example_main(3, args);
    assert(g_open_count == g_close_count);
    assert(g_open_files == 0);
    assert(g_live_pictures == 0);
    if (g_mode == 1 || g_mode == 2)
        assert(g_send_calls == 1);
    if (g_mode == 5)
        assert(g_open_count == 0);
    assert(g_drain_calls == (rc == 0 || g_mode == 4));
    return rc;
}
"#;

    let src = scratch.join("harness.c");
    let bin = scratch.join("decode_harness");
    std::fs::write(&src, harness).unwrap();
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let compiled = Command::new(&compiler)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Wpedantic",
            "-Werror",
            "-I",
        ])
        .arg(crate_dir.join("include"))
        .arg("-I")
        .arg(crate_dir.join("examples"))
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "failed to compile decode.c harness:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut ivf_one_frame = vec![0u8; 32];
    ivf_one_frame[..4].copy_from_slice(b"DKIF");
    ivf_one_frame[6] = 32;
    ivf_one_frame.extend_from_slice(&4u32.to_le_bytes());
    ivf_one_frame.extend_from_slice(&0u64.to_le_bytes());
    ivf_one_frame.extend_from_slice(&[1, 2, 3, 4]);

    let mut partial_header = ivf_one_frame.clone();
    partial_header.extend_from_slice(&[0u8; 5]);

    let truncated_payload = ivf_one_frame[..ivf_one_frame.len() - 2].to_vec();

    let mut truncated_ext_header = vec![0u8; 32];
    truncated_ext_header[..4].copy_from_slice(b"DKIF");
    truncated_ext_header[6] = 64;

    let input = scratch.join("input.ivf");
    let output = scratch.join("output.raw");
    let cases = [
        ("clean EOF", "0", ivf_one_frame.as_slice(), 0, None, None),
        (
            "write error during EAGAIN",
            "1",
            ivf_one_frame.as_slice(),
            1,
            Some("output write failed"),
            Some("-1"),
        ),
        (
            "decode error during EAGAIN",
            "2",
            ivf_one_frame.as_slice(),
            1,
            Some("decode error (-4): stubbed bitstream failure"),
            Some("-5"),
        ),
        (
            "input read error",
            "3",
            ivf_one_frame.as_slice(),
            1,
            Some("input read failed"),
            None,
        ),
        (
            "output close error",
            "4",
            ivf_one_frame.as_slice(),
            1,
            Some("output write failed"),
            None,
        ),
        (
            "failed open status only",
            "5",
            ivf_one_frame.as_slice(),
            1,
            Some("invalid argument (-3)"),
            Some("stubbed bitstream failure"),
        ),
        (
            "partial record header",
            "0",
            partial_header.as_slice(),
            1,
            Some("truncated IVF record header"),
            None,
        ),
        (
            "truncated payload",
            "0",
            truncated_payload.as_slice(),
            1,
            Some("truncated IVF frame"),
            None,
        ),
        (
            "truncated extended IVF header",
            "0",
            truncated_ext_header.as_slice(),
            1,
            Some("invalid IVF header"),
            None,
        ),
    ];

    for (label, mode, bytes, expected_code, must_contain, must_not_contain) in cases {
        std::fs::write(&input, bytes).unwrap();
        let out = Command::new(&bin)
            .arg(mode)
            .arg(&input)
            .arg(&output)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(expected_code), "{label}: {stderr}");
        if let Some(needle) = must_contain {
            assert!(stderr.contains(needle), "{label}: {stderr}");
        }
        if let Some(forbidden) = must_not_contain {
            assert!(!stderr.contains(forbidden), "{label}: {stderr}");
        }
    }

    let _ = std::fs::remove_dir_all(&scratch);
}
