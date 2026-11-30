// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deterministic streaming progress, blocking, settle, drain, and recovery
//! tests for the C API.

#![allow(unsafe_code)]
#![expect(clippy::unwrap_used)]

use core::ptr;

use splot_capi::*;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    DecodeContext, DecodeOptions, DecodeRuntimeConfig, TemporalLayerSelection, ThreadCount,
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
