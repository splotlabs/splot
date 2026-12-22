// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#![allow(dead_code, reason = "each test crate uses a part of these helpers")]

use core::ptr;

use splot_capi::*;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{DecodeContext, DecodeOptions, DecodeRuntimeConfig, ThreadCount};

pub const ATLAS: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-8bit.obu"
);
pub const SIDECAR: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/needs-external-hls/syn-atlas-local-8bit.annexb"
);

pub fn units(stream: &[u8]) -> Vec<Vec<u8>> {
    let (mut r, mut out) = (TemporalUnitReader::new(stream), Vec::new());
    while let Some(u) = r.next_temporal_unit().unwrap() {
        out.push(u.bytes.to_vec());
    }
    out
}

pub fn default_settings() -> SplotSettings {
    let mut s = core::mem::MaybeUninit::<SplotSettings>::uninit();
    unsafe {
        splot_default_settings(s.as_mut_ptr());
        s.assume_init()
    }
}

pub fn zero_pic() -> SplotPicture {
    unsafe { core::mem::zeroed() }
}

pub fn send_null(dec: *mut SplotDecoder, data: &[u8]) -> core::ffi::c_int {
    unsafe { splot_send_data(dec, data.as_ptr(), data.len(), ptr::null()) }
}

pub fn send_empty(dec: *mut SplotDecoder) -> core::ffi::c_int {
    unsafe { splot_send_data(dec, ptr::null(), 0, ptr::null()) }
}

pub fn get_pic(dec: *mut SplotDecoder) -> (core::ffi::c_int, SplotPicture) {
    let mut p = zero_pic();
    (unsafe { splot_get_picture(dec, &raw mut p) }, p)
}

pub fn wait_pic(dec: *mut SplotDecoder) -> (core::ffi::c_int, SplotPicture) {
    let mut p = zero_pic();
    (unsafe { splot_wait_picture(dec, &raw mut p) }, p)
}

pub fn unref(pic: &mut SplotPicture) {
    unsafe { splot_picture_unref(&raw mut *pic) };
}

pub fn append(pic: &SplotPicture, out: &mut Vec<u8>) {
    let bps = (pic.bit_depth as usize).div_ceil(8);
    for pl in &pic.planes {
        if pl.data.is_null() {
            assert_eq!((pl.stride, pl.width, pl.height), (0, 0, 0));
            continue;
        }
        assert_eq!((pl.data.addr() % bps, pl.stride % 64), (0, 0));
        let row_bytes = pl.width as usize * bps;
        for row in 0..pl.height as usize {
            let s = unsafe {
                core::slice::from_raw_parts(
                    pl.data.cast::<u8>().offset(row as isize * pl.stride),
                    row_bytes,
                )
            };
            out.extend_from_slice(s);
        }
    }
}

pub fn batch_raw(ivf: &[u8], skip_film_grain: bool) -> Vec<u8> {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut raw = Vec::new();
    let opts = DecodeOptions::default().with_skip_film_grain(skip_film_grain);
    ctx.decode_raw_bytes(ivf, opts, &mut raw).unwrap();
    raw
}

pub fn open_with(configure: impl FnOnce(&mut SplotSettings)) -> *mut SplotDecoder {
    let mut s = default_settings();
    configure(&mut s);
    let mut dec = ptr::null_mut();
    assert_eq!(unsafe { splot_open(&raw mut dec, &raw const s) }, SPLOT_OK);
    dec
}

pub fn collect_units(
    dec: *mut SplotDecoder,
    us: &[Vec<u8>],
    with_props: bool,
) -> Vec<SplotPicture> {
    let mut pics = Vec::new();
    let mut take = |d| loop {
        match get_pic(d) {
            (SPLOT_OK, p) => pics.push(p),
            (SPLOT_EAGAIN | SPLOT_EOF, _) => break,
            (e, _) => panic!("splot_get_picture failed: {e}"),
        }
    };
    unsafe {
        for (i, u) in us.iter().enumerate() {
            let props = SplotDataProps {
                pts: i as i64 * 100,
                duration: 100,
                user_data: i as u64,
            };
            let pp = if with_props {
                &raw const props
            } else {
                ptr::null()
            };
            loop {
                match splot_send_data(dec, u.as_ptr(), u.len(), pp) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => take(dec),
                    e => panic!("splot_send_data failed: {e}"),
                }
            }
            take(dec);
        }
        splot_drain(dec);
        take(dec);
        assert_eq!(get_pic(dec).0, SPLOT_EOF);
    }
    pics
}

pub fn collect_pictures(dec: *mut SplotDecoder, stream: &[u8]) -> Vec<SplotPicture> {
    collect_units(dec, &units(stream), true)
}
