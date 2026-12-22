// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Deterministic streaming progress, blocking, settle, drain, and recovery tests.

#![allow(unsafe_code, reason = "the tests call the C ABI")]
#![expect(clippy::unwrap_used, clippy::panic, reason = "fails the test")]

mod common;
use common::{
    ATLAS, SIDECAR, append, batch_raw, default_settings, get_pic, open_with, send_empty, send_null,
    units, unref, wait_pic,
};

use core::ffi::CStr;
use core::ptr;
use splot_capi::*;
use splot_decode::{
    DataProps, DecodeContext, DecodeOptions, DecodeRuntimeConfig, Decoder, DecoderSettings,
    TemporalLayerSelection, ThreadCount,
};

const EIGHT_FRAME: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
);
const TLAYER_DEPENDENT: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-tlayer2-dependent-8bit.ivf");

fn open_single(mf: u32) -> *mut SplotDecoder {
    open_with(|s| {
        s.n_threads = 1;
        s.max_frames_in_flight = mf;
    })
}
fn dec_err(dec: *const SplotDecoder) -> Option<String> {
    let p = unsafe { splot_decoder_error(dec) };
    (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned())
}
fn drain_all(dec: *mut SplotDecoder, raw: &mut Vec<u8>) -> usize {
    let mut n = 0;
    loop {
        match get_pic(dec) {
            (SPLOT_OK, mut p) => {
                n += 1;
                append(&p, raw);
                unref(&mut p);
            }
            (SPLOT_EOF, _) => return n,
            (e, _) => panic!("drain {e}"),
        }
    }
}

#[test]
fn streaming_progress_settle_drain_and_backpressure() {
    let (su, expected) = (units(EIGHT_FRAME), batch_raw(EIGHT_FRAME, false));
    let (mut dec, mut raw, mut hits) = (open_single(1), Vec::new(), 0usize);
    assert_eq!(send_empty(dec), SPLOT_OK);
    assert_eq!(
        unsafe { splot_send_data(dec, su[0].as_ptr(), 0, ptr::null()) },
        SPLOT_OK
    );
    assert_eq!(wait_pic(dec).0, SPLOT_EAGAIN);
    for u in &su {
        loop {
            match send_null(dec, u) {
                SPLOT_OK => break,
                SPLOT_EAGAIN => match send_empty(dec) {
                    SPLOT_EAGAIN => {
                        hits += 1;
                        match get_pic(dec) {
                            (SPLOT_OK, mut p) => {
                                append(&p, &mut raw);
                                unref(&mut p);
                            }
                            (SPLOT_EAGAIN, _) => {}
                            (e, _) => panic!("backpressure get {e}"),
                        }
                    }
                    SPLOT_OK => {}
                    e => panic!("zero-len send {e}"),
                },
                e => panic!("send {e}"),
            }
        }
    }
    unsafe { splot_drain(dec) };
    drain_all(dec, &mut raw);
    unsafe { splot_close(&raw mut dec) };
    assert!(hits > 0 && raw == expected);

    let (mut dec2, mut raw2) = (open_single(1), Vec::new());
    assert_eq!(send_null(dec2, &su[0]), SPLOT_OK);
    unsafe {
        splot_drain(dec2);
        splot_drain(dec2);
    }
    assert!(send_null(dec2, &su[0]) == SPLOT_ESTATE && send_empty(dec2) == SPLOT_ESTATE);
    let count = drain_all(dec2, &mut raw2);
    unsafe { splot_drain(dec2) };
    assert!(get_pic(dec2).0 == SPLOT_EOF && wait_pic(dec2).0 == SPLOT_EOF);
    assert!(send_empty(dec2) == SPLOT_ESTATE && count == 1);
    unsafe { splot_close(&raw mut dec2) };

    let tsu = units(TLAYER_DEPENDENT);
    assert_eq!(tsu.len(), 4);
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut texp = Vec::new();
    let opts = DecodeOptions::default()
        .with_temporal_layer_selection(TemporalLayerSelection::OutputMask(2));
    ctx.decode_raw_bytes(TLAYER_DEPENDENT, opts, &mut texp)
        .unwrap();
    let mut tdec =
        open_with(|s| (s.n_threads, s.max_frames_in_flight, s.temporal_output_mask) = (1, 1, 2));
    let (mut traw, mut counts) = (Vec::new(), Vec::new());
    for u in &tsu {
        assert_eq!(send_null(tdec, u), SPLOT_OK);
        let mut emitted = 0;
        loop {
            match wait_pic(tdec) {
                (SPLOT_OK, mut p) => {
                    emitted += 1;
                    append(&p, &mut traw);
                    unref(&mut p);
                }
                (SPLOT_EAGAIN, _) => break,
                (e, _) => panic!("wait {e}"),
            }
        }
        counts.push(emitted);
    }
    unsafe { splot_drain(tdec) };
    assert_eq!(wait_pic(tdec).0, SPLOT_EOF);
    unsafe { splot_close(&raw mut tdec) };
    assert!(counts == [0, 1, 0, 1] && traw == texp);
}

#[test]
fn errors_recovery_strerror_and_instance_isolation() {
    let local_end = 1931 + SIDECAR.len();
    assert_eq!(&ATLAS[1931..local_end], SIDECAR);
    let suffix = [&ATLAS[1862..1931], &ATLAS[local_end..]].concat();
    let (mut s, mut dec) = (default_settings(), ptr::null_mut());
    s.n_threads = 1;
    let entry = SplotAtlasInput {
        data: SIDECAR.as_ptr(),
        size: SIDECAR.len(),
        source_offset: 700,
    };
    let g = [0x01u8, 0x08, 0x05, 0x10];
    unsafe {
        assert_eq!(
            splot_open_with_atlases(&raw mut dec, &raw const s, &raw const entry, 1),
            SPLOT_OK
        );
        assert!(send_null(dec, &g) == SPLOT_OK && wait_pic(dec).0 == SPLOT_EDECODE);
        assert!(get_pic(dec).0 == SPLOT_ESTATE && wait_pic(dec).0 == SPLOT_ESTATE);
        assert!(send_null(dec, &g) == SPLOT_ESTATE && send_empty(dec) == SPLOT_ESTATE);
        splot_drain(dec);
        assert_eq!(get_pic(dec).0, SPLOT_ESTATE);
        splot_flush(dec);
        let recovered = common::collect_units(dec, &units(&suffix), false);
        splot_close(&raw mut dec);
        assert_eq!(recovered.len(), 4);
        let mut saw_ext = false;
        for mut p in recovered {
            if p.extended_layer_id == 3 {
                let mut info = core::mem::MaybeUninit::<SplotAtlasInfo>::uninit();
                assert_eq!(
                    splot_picture_atlas_info(&raw const p, 1, info.as_mut_ptr()),
                    SPLOT_OK
                );
                let i = info.assume_init();
                assert!(
                    i.has_layout
                        && i.layout.external
                        && i.scope_xlayer_id == 3
                        && i.layout.atlas_offset == 701
                );
                saw_ext = true;
            }
            unref(&mut p);
        }
        assert!(saw_ext);
    }

    for (st, want) in [
        (SPLOT_OK, "success"),
        (SPLOT_EAGAIN, "try again"),
        (SPLOT_EOF, "end of stream"),
        (SPLOT_EINVAL, "invalid argument"),
        (SPLOT_EDECODE, "decode error"),
        (SPLOT_ESTATE, "invalid decoder state"),
        (1, "unknown status code"),
        (42, "unknown status code"),
        (-6, "unknown status code"),
        (-999, "unknown status code"),
        (i32::MIN, "unknown status code"),
        (i32::MAX, "unknown status code"),
    ] {
        let p = splot_strerror(st);
        assert!(!p.is_null() && unsafe { CStr::from_ptr(p) }.to_str().unwrap() == want);
    }

    let rust_err = |su: &[&[u8]]| -> Option<String> {
        let mut dec =
            Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1usize)))
                .unwrap();
        for u in su {
            if let Err(e) = dec.send_data(u, DataProps::default()) {
                return Some(e.to_string());
            }
            loop {
                match dec.wait_picture() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => return Some(e.to_string()),
                }
            }
        }
        None
    };
    let (su, missing_units) = (units(EIGHT_FRAME), units(&suffix));
    let err_a_exp = rust_err(&[&g]).unwrap();
    let err_b_exp = rust_err(&missing_units.iter().map(Vec::as_slice).collect::<Vec<_>>()).unwrap();
    assert_ne!(err_a_exp, err_b_exp);
    let (mut da, mut db) = (open_single(1), open_single(1));
    unsafe {
        assert!(dec_err(ptr::null()).is_none() && dec_err(da.wrapping_byte_add(1)).is_none());
        assert!(dec_err(da).is_none() && dec_err(db).is_none());
        assert_eq!(send_null(da, &su[0]), SPLOT_OK);
        let (rc, mut pic) = wait_pic(da);
        assert_eq!(rc, SPLOT_OK);
        unref(&mut pic);
        assert_eq!(wait_pic(da).0, SPLOT_EAGAIN);
        splot_drain(da);
        assert!(
            get_pic(da).0 == SPLOT_EOF && send_empty(da) == SPLOT_ESTATE && dec_err(da).is_none()
        );
        splot_flush(da);
        assert!(
            dec_err(da).is_none()
                && send_null(da, &g) == SPLOT_OK
                && wait_pic(da).0 == SPLOT_EDECODE
        );
        let err_a = dec_err(da).unwrap();
        let mut saw_b = false;
        'outer: for u in &missing_units {
            match send_null(db, u) {
                SPLOT_OK => {}
                SPLOT_EDECODE => {
                    saw_b = true;
                    break;
                }
                e => panic!("db send {e}"),
            }
            loop {
                match wait_pic(db) {
                    (SPLOT_OK, mut p) => unref(&mut p),
                    (SPLOT_EAGAIN, _) => break,
                    (SPLOT_EDECODE, _) => {
                        saw_b = true;
                        break 'outer;
                    }
                    (e, _) => panic!("db wait {e}"),
                }
            }
        }
        assert!(saw_b);
        let err_b = dec_err(db).unwrap();
        assert!(err_a == err_a_exp && err_b == err_b_exp);
        assert!(get_pic(da).0 == SPLOT_ESTATE && wait_pic(da).0 == SPLOT_ESTATE);
        assert!(
            send_null(da, &g) == SPLOT_ESTATE
                && splot_get_picture(da, ptr::null_mut()) == SPLOT_EINVAL
        );
        assert!(dec_err(da) == Some(err_a) && dec_err(db) == Some(err_b.clone()));
        splot_flush(da);
        assert!(dec_err(da).is_none() && dec_err(db) == Some(err_b.clone()));
        splot_close(&raw mut da);
        assert_eq!(dec_err(db), Some(err_b));
        splot_close(&raw mut db);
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
static int g_mode, g_open_count, g_close_count, g_open_files, g_live_pictures, g_send_calls, g_drain_calls, g_dummy;
static FILE *g_out_stream;
static unsigned char g_pixel[16];
void splot_default_settings(SplotSettings *s) { memset(s, 0, sizeof *s); }
int splot_open(SplotDecoder **o, const SplotSettings *s) { (void)s; if (g_mode == 5) { *o = NULL; return SPLOT_EINVAL; } g_open_count++; *o = (SplotDecoder *)&g_dummy; return SPLOT_OK; }
int splot_send_data(SplotDecoder *d, const uint8_t *p, size_t n, const SplotDataProps *pr) { (void)d; (void)p; (void)n; (void)pr; g_send_calls++; if ((g_mode == 1 || g_mode == 2) && g_send_calls == 1) return SPLOT_EAGAIN; return (g_mode == 2 && g_send_calls > 1) ? SPLOT_ESTATE : SPLOT_OK; }
int splot_get_picture(SplotDecoder *d, SplotPicture *o) {
    (void)d; memset(o, 0, sizeof *o); if (g_mode == 2) return SPLOT_EDECODE;
    if (g_mode == 1 && g_live_pictures == 0) { o->planes[0] = (SplotPlane){g_pixel, 4, 4, 1}; o->width = 4; o->height = 1; o->bit_depth = 8; o->layout = SPLOT_PIXEL_LAYOUT_I400; o->internal = &g_dummy; g_live_pictures++; return SPLOT_OK; }
    return g_drain_calls ? SPLOT_EOF : SPLOT_EAGAIN;
}
void splot_picture_unref(SplotPicture *p) { if (p && p->internal) g_live_pictures--; if (p) memset(p, 0, sizeof *p); }
void splot_drain(SplotDecoder *d) { (void)d; g_drain_calls++; }
void splot_close(SplotDecoder **d) { if (d && *d) { g_close_count++; *d = NULL; } }
const char *splot_version(void) { return "test"; }
const char *splot_strerror(int s) { switch (s) { case SPLOT_OK: return "success"; case SPLOT_EAGAIN: return "try again"; case SPLOT_EOF: return "end of stream"; case SPLOT_EINVAL: return "invalid argument"; case SPLOT_EDECODE: return "decode error"; case SPLOT_ESTATE: return "invalid decoder state"; default: return "unknown status code"; } }
const char *splot_decoder_error(const SplotDecoder *d) { assert(d != NULL && g_close_count == 0); return g_mode == 2 ? "stubbed bitstream failure" : NULL; }
static FILE *stub_fopen(const char *p, const char *m) { FILE *f = fopen(p, m); if (f) { g_open_files++; if (m[0] == 'w') g_out_stream = f; } return f; }
static int stub_fclose(FILE *f) { assert(g_open_files > 0); g_open_files--; int fail = (g_mode == 4 && f == g_out_stream); int rc = fclose(f); return fail ? EOF : rc; }
static size_t stub_fwrite(const void *p, size_t s, size_t n, FILE *f) { return g_mode == 1 ? 0 : fwrite(p, s, n, f); }
static size_t stub_fread(void *p, size_t s, size_t n, FILE *f) { return (g_mode == 3 && s == 1 && n == 12) ? 0 : fread(p, s, n, f); }
static int stub_ferror(FILE *f) { return g_mode == 3 ? 1 : ferror(f); }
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
    assert(argc == 4); g_mode = atoi(argv[1]); char *args[3] = { argv[0], argv[2], argv[3] };
    int rc = example_main(3, args);
    assert(g_open_count == g_close_count && g_open_files == 0 && g_live_pictures == 0);
    if (g_mode == 1 || g_mode == 2) assert(g_send_calls == 1);
    if (g_mode == 5) assert(g_open_count == 0);
    assert(g_drain_calls == (rc == 0 || g_mode == 4));
    return rc;
}
"#;
    let (src, bin) = (scratch.join("harness.c"), scratch.join("decode_harness"));
    std::fs::write(&src, harness).unwrap();
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let out = Command::new(&cc)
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
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut ivf = vec![0u8; 32];
    ivf[..4].copy_from_slice(b"DKIF");
    ivf[6] = 32;
    ivf.extend_from_slice(&[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]);
    let mut partial = ivf.clone();
    partial.extend_from_slice(&[0u8; 5]);
    let trunc = ivf[..ivf.len() - 2].to_vec();
    let mut trunc_ext = vec![0u8; 32];
    trunc_ext[..4].copy_from_slice(b"DKIF");
    trunc_ext[6] = 64;
    let (inp, outp) = (scratch.join("input.ivf"), scratch.join("output.raw"));
    let run = |lbl: &str,
               mode: &str,
               bytes: &[u8],
               code: i32,
               must: Option<&str>,
               forbid: Option<&str>| {
        std::fs::write(&inp, bytes).unwrap();
        let res = Command::new(&bin)
            .args([mode])
            .arg(&inp)
            .arg(&outp)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&res.stderr);
        assert_eq!(res.status.code(), Some(code), "{lbl}: {err}");
        if let Some(m) = must {
            assert!(err.contains(m), "{lbl}: {err}");
        }
        if let Some(f) = forbid {
            assert!(!err.contains(f), "{lbl}: {err}");
        }
    };
    run("clean EOF", "0", &ivf, 0, None, None);
    run(
        "write err",
        "1",
        &ivf,
        1,
        Some("output write failed"),
        Some("-1"),
    );
    run(
        "decode err",
        "2",
        &ivf,
        1,
        Some("decode error (-4): stubbed bitstream failure"),
        Some("-5"),
    );
    run("read err", "3", &ivf, 1, Some("input read failed"), None);
    run("close err", "4", &ivf, 1, Some("output write failed"), None);
    run(
        "open err",
        "5",
        &ivf,
        1,
        Some("invalid argument (-3)"),
        Some("stubbed bitstream failure"),
    );
    run(
        "partial hdr",
        "0",
        &partial,
        1,
        Some("truncated IVF record header"),
        None,
    );
    run(
        "trunc payload",
        "0",
        &trunc,
        1,
        Some("truncated IVF frame"),
        None,
    );
    run(
        "trunc ext hdr",
        "0",
        &trunc_ext,
        1,
        Some("invalid IVF header"),
        None,
    );
    let _ = std::fs::remove_dir_all(&scratch);
}
