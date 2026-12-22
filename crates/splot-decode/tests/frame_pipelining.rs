// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-pipeline equivalence tests.

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use core::num::NonZeroU64;
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{push_obu, temporal_units};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::obu::ObuHeader;
use splot_core::types::ObuType;
use splot_decode::{
    DecodeContext, DecodeDiagnosticReport, DecodeError as E, DecodeLimitName,
    DecodeLimitThreshold as LimT, DecodeLimits, DecodeOptions as Opt, DecodeRuntimeConfig,
};
use splot_parallel::{FrameDelay, ThreadCount};

macro_rules! vb {
    ($sub:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/", $sub))
    };
}
macro_rules! pairs { ($($n:literal => $s:literal);* $(;)?) => { &[$(($n, vb!($s))),*] }; }
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const MULTIREF: &[u8] = vb!("valid/syn-3frame-multiref-64x64.ivf");
const EIGHT: &[u8] = vb!("valid/syn-8frame-opfl-refine-all-64x64-q120.ivf");
const SEF: &[u8] = vb!("valid/syn-frame-sef-families-64x64.ivf");
const TIP: &[u8] = vb!("valid/syn-frame-tip-families-64x64.ivf");
const OH_WRAP: &[u8] = vb!("valid/syn-orderhint-wrap-64x64.ivf");
const TIP_WIN: &[u8] = vb!("valid/syn-tip-output-window-64x64-q210.ivf");
const FIXTURES: &[(&str, &[u8])] = pairs!(
    "multiref" => "valid/syn-3frame-multiref-64x64.ivf"; "8frame" => "valid/syn-8frame-opfl-refine-all-64x64-q120.ivf";
    "sef" => "valid/syn-frame-sef-families-64x64.ivf"; "tip" => "valid/syn-frame-tip-families-64x64.ivf";
    "bridge" => "valid/syn-bridge-celu-64x64.ivf"; "deblock10" => "valid/syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf";
    "bawp" => "valid/syn-4frame-bawp-tile-column-256x128.ivf"; "sb256" => "valid/syn-4frame-sb256-offframe-chunk-inter-264x136-q100.ivf";
);

helpers! {
    fn fd(n: usize) -> FrameDelay { FrameDelay::from(n) }
    fn ctx(t: usize, d: FrameDelay) -> DecodeContext { DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(t)).with_frame_delay(d)).unwrap() }
    fn d1() -> DecodeContext { ctx(1, fd(1)) }
    fn raw(c: &DecodeContext, bytes: &[u8], opts: &Opt) -> Result<Vec<u8>, E> { let mut out = Vec::new(); c.decode_raw_bytes(bytes, *opts, &mut out)?; Ok(out) }
    fn raw_ok(t: usize, d: FrameDelay, b: &[u8], o: &Opt) -> Vec<u8> { raw(&ctx(t, d), b, o).unwrap() }
    fn raw_timeout(t: usize, d: FrameDelay, bytes: Vec<u8>) -> Result<Vec<u8>, E> {
        let res = Arc::new((Mutex::new(None), Condvar::new()));
        let w = Arc::clone(&res);
        std::thread::spawn(move || { *w.0.lock() = Some(raw(&ctx(t, d), &bytes, &Opt::DEFAULT)); w.1.notify_one(); });
        let (dl, mut slot) = (Instant::now() + Duration::from_secs(5), res.0.lock());
        loop {
            if let Some(dec) = slot.take() { return dec; }
            let rem = dl.saturating_duration_since(Instant::now());
            assert!(!(rem.is_zero() || res.1.wait_for(&mut slot, rem).timed_out() && slot.is_none()));
        }
    }
    fn assert_rejected_and_good_match(bad: &[(&str, &[u8])], needle: &str, good: &[(&str, &[u8])]) {
        let s = d1();
        let exp_good: Vec<_> = good.iter().map(|&(n, b)| (n, b, raw(&s, b, &Opt::DEFAULT).unwrap())).collect();
        for t in [1, 2, 8] {
            for d in [fd(1), FrameDelay::Auto] {
                let c = ctx(t, d);
                for &(n, b) in bad {
                    let err = raw(&c, b, &Opt::DEFAULT).unwrap_err();
                    assert!(matches!(err, E::MalformedSource { .. }) && err.to_string().contains(needle), "{n}: {err}");
                }
                for &(n, b, ref exp) in &exp_good { assert_eq!(&raw(&c, b, &Opt::DEFAULT).unwrap(), exp, "{n}"); }
            }
        }
    }
}

test_fns! {
    fn a_broken_show_existing_frame_follows_the_pictures_already_due() {
        let units: Vec<_> = temporal_units(TIP).into_iter().filter(|u| !u.is_empty()).collect();
        let (mut bytes, obus) = (units[0].clone(), parse_annex_b_obus(&units[1]).unwrap());
        for obu in &obus[..7] { push_obu(&mut bytes, obu.header, obu.payload); }
        push_obu(&mut bytes, obus[0].header, &[]);
        push_obu(&mut bytes, ObuHeader { obu_type: ObuType::RegularSef, ..obus[6].header }, &[]);
        let mut out = Vec::new();
        let err = d1().decode_raw_bytes(&bytes, Opt::DEFAULT, &mut out).unwrap_err();
        assert!(matches!(err, E::MalformedSource { .. }), "{err}");
        assert_eq!(out.len(), 3 * 64 * 64 * 3 / 2);
    }

    fn raw_hash_y4m_and_delay_resolution_match_depth_one() {
        let (s, o) = (d1(), Opt::DEFAULT);
        let digests = |c: &DecodeContext, b: &[u8]| -> Vec<String> { c.decode_frame_report_bytes(b, o, common::picture_digest).unwrap().frames.into_iter().map(|f| f.value).collect() };
        for &(n, fx) in FIXTURES {
            let (exp, exp_h) = (raw(&s, fx, &o).unwrap(), digests(&s, fx));
            assert!(!exp.is_empty(), "{n}");
            for d in [1usize, 2, 4, 64] {
                let c = ctx(4, fd(d));
                assert_eq!(raw(&c, fx, &o).unwrap(), exp, "{n} d={d}");
                assert_eq!(digests(&c, fx), exp_h, "{n} h d={d}");
            }
        }
        assert_eq!(raw_timeout(4, fd(2), EIGHT.to_vec()).unwrap(), raw(&s, EIGHT, &o).unwrap());
        let (mut ey, mut ay) = (Vec::new(), Vec::new());
        s.decode_y4m_bytes(MULTIREF, o, &mut ey).unwrap();
        ctx(4, FrameDelay::Auto).decode_y4m_bytes(MULTIREF, o, &mut ay).unwrap();
        assert_eq!(ay, ey);

        let sef_exp = raw(&s, SEF, &o).unwrap();
        for _ in 0..32 { assert_eq!(raw_ok(8, FrameDelay::Auto, SEF, &o), sef_exp); }
        let lim = o.with_output_frame_limit(NonZeroU64::new(2));
        let lim_exp = raw(&s, EIGHT, &lim).unwrap();
        for d in [2usize, 4] { assert_eq!(raw_ok(4, fd(d), EIGHT, &lim), lim_exp); }
        for (t, d, exp) in [(4, fd(64), 64), (4, FrameDelay::Auto, 4), (4, fd(2), 2), (2, FrameDelay::Auto, 2), (1, FrameDelay::Auto, 1)] { assert_eq!(ctx(t, d).frame_delay().get(), exp); }
        let mr_exp = raw(&s, MULTIREF, &o).unwrap();
        for d in [fd(1), FrameDelay::Auto] {
            assert_eq!(raw_timeout(1, d, MULTIREF.to_vec()).unwrap(), mr_exp);
            for t in [1usize, 2, 3, 4, 8, 10] { assert_eq!(raw_ok(t, d, MULTIREF, &o), mr_exp); }
        }
        let mut atlas = MULTIREF.to_vec();
        atlas.splice(46..46, [0x04, 0x44, 0x1d, 0xbe, 0x40]);
        atlas[32] += 5;
        assert_eq!(raw(&s, &atlas, &o).unwrap(), mr_exp);

        let oh_exp = raw(&s, OH_WRAP, &o).unwrap();
        for d in [1usize, 2, 4, 8, 64] { assert_eq!(raw_ok(8, fd(d), OH_WRAP, &o), oh_exp); }
        let tip_exp = raw(&s, TIP_WIN, &o).unwrap();
        for d in [8usize, 12, 16] { assert_eq!(raw_timeout(d, FrameDelay::Auto, TIP_WIN.to_vec()).unwrap(), tip_exp); }
    }

    fn corrupt_streams_fail_identically_and_release_slots() {
        let (s, o, mut checked) = (d1(), Opt::DEFAULT, 0usize);
        for off in (MULTIREF.len() - 24)..MULTIREF.len() {
            let mut b = MULTIREF.to_vec();
            b[off] ^= 0xff;
            if DecodeContext::plan_bytes(&b, o).is_err() { continue; }
            let Err(exp) = raw(&s, &b, &o) else { continue; };
            checked += 1;
            for d in [2usize, 4] { assert_eq!(format!("{:?}", raw(&ctx(4, fd(d)), &b, &o).unwrap_err()), format!("{exp:?}")); }
            if checked == 1 {
                let exp_r = DecodeDiagnosticReport::from_decode_error(&exp).unwrap();
                for t in [1usize, 2, 3, 4, 8, 10] {
                    let act = raw_timeout(t, FrameDelay::Auto, b.clone()).unwrap_err();
                    assert_eq!((core::mem::discriminant(&act), DecodeDiagnosticReport::from_decode_error(&act).unwrap(), format!("{act:?}")), (core::mem::discriminant(&exp), exp_r.clone(), format!("{exp:?}")));
                }
            }
        }
        assert!(checked > 0);
        let mut rel = 0usize;
        for off in (EIGHT.len() / 4..EIGHT.len() * 3 / 4).step_by(EIGHT.len() / 40) {
            let mut b = EIGHT.to_vec();
            b[off] ^= 0x94;
            if DecodeContext::plan_bytes(&b, o).is_err() || raw(&s, &b, &o).is_ok() { continue; }
            rel += 1;
            for t in [2usize, 3] { raw_timeout(t, fd(2), b.clone()).unwrap_err(); }
        }
        assert!(rel > 0);
    }

    fn reference_store_limits_bound_pipelined_hash_and_raw_decode() {
        const PEAK: u64 = 110_592;
        let cap = |b| Opt::new(DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(b)));
        let rep_n = |c: &DecodeContext, b| c.decode_frame_report_bytes(OH_WRAP, cap(b), common::picture_digest).unwrap().frames.len();
        let s = d1();
        assert_eq!(rep_n(&s, PEAK), 121);
        for (t, req) in [(2usize, 2usize), (2, 3), (3, 2), (3, 3), (8, 2), (8, 3)] {
            let dec = ctx(t, fd(req));
            assert_eq!((dec.frame_delay().get(), rep_n(&dec, PEAK + 12_288 * (dec.frame_delay().get().min(t) as u64 + 4))), (req, 121));
        }
        let exp = raw(&s, OH_WRAP, &cap(PEAK)).unwrap();
        for t in [1usize, 2, 8] {
            let dec = ctx(t, FrameDelay::Auto);
            assert_eq!(raw(&dec, OH_WRAP, &cap(PEAK)).unwrap(), exp);
            assert!(matches!(raw(&dec, OH_WRAP, &cap(PEAK - 1)).unwrap_err(), E::Limit { source } if source.name() == DecodeLimitName::MaxReferenceStoreBytes));
            assert_eq!(raw(&dec, OH_WRAP, &cap(PEAK)).unwrap(), exp);
        }
    }

    fn tip_without_an_inter_closest_reference_is_rejected_at_every_width() {
        assert_rejected_and_good_match(pairs!("tip-intra-pair" => "invalid/syn-tip-intra-pair-72x40.ivf"), "no inter frame as ClosestPast", &[("tip-families", TIP), ("tip-window", TIP_WIN)]);
    }

    fn intrabc_morph_offset_vector_outside_the_tile_is_rejected_at_every_width() {
        assert_rejected_and_good_match(
            pairs!("morph-offset" => "invalid/syn-intrabc-morph-offset-dv-512x128.ivf"), "is_offset_mv_valid",
            pairs!("mono-morph" => "valid/syn-mono-intrabc-morph-128x128-q100.ivf"; "morph-edge" => "valid/syn-lossless-segments-morph-edge-210x150-q180.ivf";),
        );
    }

    fn intrabc_vectors_outside_the_local_and_global_areas_are_rejected_at_every_width() {
        assert_rejected_and_good_match(
            pairs!(
                "chroma-offset" => "invalid/syn-intrabc-chroma-offset-local-edge-512x128.ivf"; "colo-coded" => "invalid/syn-intrabc-local-colo-coded-512x128.ivf";
                "delay" => "invalid/syn-intrabc-global-delay-512x128.ivf"; "wavefront" => "invalid/syn-intrabc-global-wavefront-512x128.ivf";
                "extra-range" => "invalid/syn-intrabc-extra-range-delay-512x128.ivf";
            ), "is_mv_valid",
            pairs!(
                "sdp-luma" => "valid/syn-intrabc-sdp-luma-local-edge-512x128.ivf"; "colo-uncoded" => "valid/syn-intrabc-local-colo-uncoded-512x128.ivf";
                "older-region" => "valid/syn-intrabc-global-older-region-512x128.ivf"; "wavefront" => "valid/syn-intrabc-global-wavefront-512x128.ivf";
                "extra-range" => "valid/syn-intrabc-extra-range-512x128.ivf"; "inter-local" => "valid/syn-intrabc-inter-local-128x64.ivf";
            ),
        );
    }
}
