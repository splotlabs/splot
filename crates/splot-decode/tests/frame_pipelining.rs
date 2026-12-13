// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-pipeline equivalence tests.

#![expect(clippy::unwrap_used)]

mod common;

use core::num::NonZeroU64;
use parking_lot::{Condvar, Mutex};
use std::sync::Arc;
use std::time::{Duration, Instant};

use splot_decode::{
    DecodeContext, DecodeDiagnosticReport, DecodeError, DecodeLimitName, DecodeLimitThreshold,
    DecodeLimits, DecodeOptions, DecodeRuntimeConfig,
};
use splot_parallel::{FrameDelay, ThreadCount};

macro_rules! vec_bytes {
    ($sub:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/", $sub))
    };
}

const MULTIREF: &[u8] = vec_bytes!("valid/syn-3frame-multiref-64x64.ivf");
const EIGHT_FRAME: &[u8] = vec_bytes!("valid/syn-8frame-opfl-refine-all-64x64-q120.ivf");
const SEF_FAMILIES: &[u8] = vec_bytes!("valid/syn-frame-sef-families-64x64.ivf");
const TIP_FAMILIES: &[u8] = vec_bytes!("valid/syn-frame-tip-families-64x64.ivf");
const ORDER_HINT_WRAP: &[u8] = vec_bytes!("valid/syn-orderhint-wrap-64x64.ivf");
const TIP_OUTPUT_WINDOW: &[u8] = vec_bytes!("valid/syn-tip-output-window-64x64-q210.ivf");

const FIXTURES: &[(&str, &[u8])] = &[
    ("syn-3frame-multiref-64x64", MULTIREF),
    ("syn-8frame-opfl-refine-all-64x64-q120", EIGHT_FRAME),
    ("syn-frame-sef-families-64x64", SEF_FAMILIES),
    ("syn-frame-tip-families-64x64", TIP_FAMILIES),
    (
        "syn-bridge-celu-64x64",
        vec_bytes!("valid/syn-bridge-celu-64x64.ivf"),
    ),
    (
        "syn-3frame-deblock-subpu-chroma-64x32-10bit-q90",
        vec_bytes!("valid/syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf"),
    ),
    (
        "syn-4frame-bawp-tile-column-256x128",
        vec_bytes!("valid/syn-4frame-bawp-tile-column-256x128.ivf"),
    ),
    (
        "syn-4frame-sb256-offframe-chunk-inter-264x136-q100",
        vec_bytes!("valid/syn-4frame-sb256-offframe-chunk-inter-264x136-q100.ivf"),
    ),
];

fn context(threads: usize, frame_delay: FrameDelay) -> DecodeContext {
    DecodeContext::new(
        DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(frame_delay),
    )
    .unwrap()
}

fn depth_one() -> DecodeContext {
    context(1, FrameDelay::from(1usize))
}

fn collect_raw(
    ctx: &DecodeContext,
    bytes: &[u8],
    options: &DecodeOptions,
) -> Result<Vec<u8>, DecodeError> {
    let mut raw = Vec::new();
    ctx.decode_raw_bytes(bytes, *options, &mut raw)?;
    Ok(raw)
}

fn collect_raw_with_timeout(
    threads: usize,
    frame_delay: FrameDelay,
    bytes: Vec<u8>,
) -> Result<Vec<u8>, DecodeError> {
    let result = Arc::new((Mutex::new(None), Condvar::new()));
    let worker = Arc::clone(&result);
    std::thread::spawn(move || {
        let decoded = collect_raw(
            &context(threads, frame_delay),
            &bytes,
            &DecodeOptions::default(),
        );
        let (slot, ready) = &*worker;
        *slot.lock() = Some(decoded);
        ready.notify_one();
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let (slot, ready) = &*result;
    let mut slot = slot.lock();
    loop {
        if let Some(decoded) = slot.take() {
            return decoded;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "{threads}-worker decode timed out");
        assert!(
            !(ready.wait_for(&mut slot, rem).timed_out() && slot.is_none()),
            "{threads}-worker decode timed out"
        );
    }
}

fn assert_rejected_and_good_match(bad: &[(&str, &[u8])], needle: &str, good: &[(&str, &[u8])]) {
    let d1 = depth_one();
    let expected_good: Vec<_> = good
        .iter()
        .map(|&(name, bytes)| {
            (
                name,
                bytes,
                collect_raw(&d1, bytes, &DecodeOptions::default()).unwrap(),
            )
        })
        .collect();
    for threads in [1, 2, 8] {
        for delay in [FrameDelay::from(1usize), FrameDelay::Auto] {
            let ctx = context(threads, delay);
            for &(name, bytes) in bad {
                let err = collect_raw(&ctx, bytes, &DecodeOptions::default()).unwrap_err();
                assert!(
                    matches!(err, DecodeError::MalformedSource { .. })
                        && err.to_string().contains(needle),
                    "{name} at {threads} workers: {err}"
                );
            }
            for &(name, bytes, ref exp) in &expected_good {
                let act = collect_raw(&ctx, bytes, &DecodeOptions::default()).unwrap();
                assert_eq!(&act, exp, "{name} at {threads} workers");
            }
        }
    }
}

#[test]
fn raw_hash_y4m_and_delay_resolution_match_depth_one() {
    let (d1, opts) = (depth_one(), DecodeOptions::default());
    let digests = |ctx: &DecodeContext, bytes: &[u8]| -> Vec<String> {
        ctx.decode_frame_report_bytes(bytes, opts, common::picture_digest)
            .unwrap()
            .frames
            .into_iter()
            .map(|f| f.value)
            .collect()
    };
    for &(name, fixture) in FIXTURES {
        let exp = collect_raw(&d1, fixture, &opts).unwrap();
        let exp_h = digests(&d1, fixture);
        assert!(!exp.is_empty(), "{name}");
        for depth in [1usize, 2, 4, 64] {
            let ctx = context(4, FrameDelay::from(depth));
            assert_eq!(
                collect_raw(&ctx, fixture, &opts).unwrap(),
                exp,
                "{name} d={depth}"
            );
            assert_eq!(digests(&ctx, fixture), exp_h, "{name} hash d={depth}");
        }
    }
    assert_eq!(
        collect_raw_with_timeout(4, FrameDelay::from(2usize), EIGHT_FRAME.to_vec()).unwrap(),
        collect_raw(&d1, EIGHT_FRAME, &opts).unwrap()
    );
    let (mut exp_y4m, mut act_y4m) = (Vec::new(), Vec::new());
    d1.decode_y4m_bytes(MULTIREF, opts, &mut exp_y4m).unwrap();
    context(4, FrameDelay::Auto)
        .decode_y4m_bytes(MULTIREF, opts, &mut act_y4m)
        .unwrap();
    assert_eq!(act_y4m, exp_y4m);

    let sef_exp = collect_raw(&d1, SEF_FAMILIES, &opts).unwrap();
    for _ in 0..32 {
        assert_eq!(
            collect_raw(&context(8, FrameDelay::Auto), SEF_FAMILIES, &opts).unwrap(),
            sef_exp
        );
    }

    let lim = opts.with_output_frame_limit(Some(NonZeroU64::new(2).unwrap()));
    let lim_exp = collect_raw(&d1, EIGHT_FRAME, &lim).unwrap();
    for depth in [2usize, 4] {
        assert_eq!(
            collect_raw(&context(4, FrameDelay::from(depth)), EIGHT_FRAME, &lim).unwrap(),
            lim_exp
        );
    }

    for (t, d, exp) in [
        (4, FrameDelay::from(64usize), 64),
        (4, FrameDelay::Auto, 4),
        (4, FrameDelay::from(2usize), 2),
        (2, FrameDelay::Auto, 2),
        (1, FrameDelay::Auto, 1),
    ] {
        assert_eq!(context(t, d).frame_delay().get(), exp);
    }

    let mr_exp = collect_raw(&d1, MULTIREF, &opts).unwrap();
    for delay in [FrameDelay::from(1usize), FrameDelay::Auto] {
        assert_eq!(
            collect_raw_with_timeout(1, delay, MULTIREF.to_vec()).unwrap(),
            mr_exp
        );
        for threads in [1usize, 2, 3, 4, 8, 10] {
            assert_eq!(
                collect_raw(&context(threads, delay), MULTIREF, &opts).unwrap(),
                mr_exp
            );
        }
    }

    let mut atlas = MULTIREF.to_vec();
    atlas.splice(46..46, [0x04, 0x44, 0x1d, 0xbe, 0x40]);
    atlas[32] += 5;
    assert_eq!(collect_raw(&d1, &atlas, &opts).unwrap(), mr_exp);

    let oh_exp = collect_raw(&d1, ORDER_HINT_WRAP, &opts).unwrap();
    for depth in [1usize, 2, 4, 8, 64] {
        assert_eq!(
            collect_raw(&context(8, FrameDelay::from(depth)), ORDER_HINT_WRAP, &opts).unwrap(),
            oh_exp
        );
    }
    let tip_exp = collect_raw(&d1, TIP_OUTPUT_WINDOW, &opts).unwrap();
    for depth in [8usize, 12, 16] {
        assert_eq!(
            collect_raw_with_timeout(depth, FrameDelay::Auto, TIP_OUTPUT_WINDOW.to_vec()).unwrap(),
            tip_exp
        );
    }
}

#[test]
fn corrupt_streams_fail_identically_and_release_slots() {
    let (d1, opts) = (depth_one(), DecodeOptions::default());
    let mut checked = 0usize;
    for offset in (MULTIREF.len() - 24)..MULTIREF.len() {
        let mut bytes = MULTIREF.to_vec();
        bytes[offset] ^= 0xff;
        if DecodeContext::plan_bytes(&bytes, opts).is_err() {
            continue;
        }
        let Err(expected) = collect_raw(&d1, &bytes, &opts) else {
            continue;
        };
        checked += 1;
        for depth in [2usize, 4] {
            let act = collect_raw(&context(4, FrameDelay::from(depth)), &bytes, &opts).unwrap_err();
            assert_eq!(format!("{act:?}"), format!("{expected:?}"));
        }
        if checked == 1 {
            let exp_rep = DecodeDiagnosticReport::from_decode_error(&expected).unwrap();
            for threads in [1usize, 2, 3, 4, 8, 10] {
                let act =
                    collect_raw_with_timeout(threads, FrameDelay::Auto, bytes.clone()).unwrap_err();
                assert_eq!(
                    core::mem::discriminant(&act),
                    core::mem::discriminant(&expected)
                );
                assert_eq!(
                    DecodeDiagnosticReport::from_decode_error(&act).unwrap(),
                    exp_rep
                );
                assert_eq!(format!("{act:?}"), format!("{expected:?}"));
            }
        }
    }
    assert!(checked > 0);

    let mut released = 0usize;
    let step = EIGHT_FRAME.len() / 40;
    for offset in (EIGHT_FRAME.len() / 4..EIGHT_FRAME.len() * 3 / 4).step_by(step) {
        let mut bytes = EIGHT_FRAME.to_vec();
        bytes[offset] ^= 0x94;
        if DecodeContext::plan_bytes(&bytes, opts).is_err()
            || collect_raw(&d1, &bytes, &opts).is_ok()
        {
            continue;
        }
        released += 1;
        for threads in [2usize, 3] {
            collect_raw_with_timeout(threads, FrameDelay::from(2usize), bytes.clone()).unwrap_err();
        }
    }
    assert!(released > 0);
}

#[test]
fn reference_store_limits_bound_pipelined_hash_and_raw_decode() {
    const SERIAL_PEAK: u64 = 110_592;
    let cap = |bytes| {
        DecodeOptions::new(
            DecodeLimits::default()
                .with_max_reference_store_bytes(DecodeLimitThreshold::Max(bytes)),
        )
    };
    let d1 = depth_one();
    assert_eq!(
        d1.decode_frame_report_bytes(ORDER_HINT_WRAP, cap(SERIAL_PEAK), common::picture_digest)
            .unwrap()
            .frames
            .len(),
        121
    );
    for (threads, req) in [(2usize, 2usize), (2, 3), (3, 2), (3, 3), (8, 2), (8, 3)] {
        let dec = context(threads, FrameDelay::from(req));
        assert_eq!(dec.frame_delay().get(), req);
        let ceiling = SERIAL_PEAK + 12_288 * (dec.frame_delay().get().min(threads) as u64 + 4);
        assert_eq!(
            dec.decode_frame_report_bytes(ORDER_HINT_WRAP, cap(ceiling), common::picture_digest)
                .unwrap()
                .frames
                .len(),
            121
        );
    }
    let exp = collect_raw(&d1, ORDER_HINT_WRAP, &cap(SERIAL_PEAK)).unwrap();
    for threads in [1usize, 2, 8] {
        let dec = context(threads, FrameDelay::Auto);
        assert_eq!(
            collect_raw(&dec, ORDER_HINT_WRAP, &cap(SERIAL_PEAK)).unwrap(),
            exp
        );
        let DecodeError::Limit { source } =
            collect_raw(&dec, ORDER_HINT_WRAP, &cap(SERIAL_PEAK - 1)).unwrap_err()
        else {
            panic!("expected limit error at {threads} workers");
        };
        assert_eq!(source.name(), DecodeLimitName::MaxReferenceStoreBytes);
        assert_eq!(
            collect_raw(&dec, ORDER_HINT_WRAP, &cap(SERIAL_PEAK)).unwrap(),
            exp
        );
    }
}

#[test]
fn tip_without_an_inter_closest_reference_is_rejected_at_every_width() {
    assert_rejected_and_good_match(
        &[(
            "tip-intra-pair",
            vec_bytes!("invalid/syn-tip-intra-pair-72x40.ivf"),
        )],
        "no inter frame as ClosestPast",
        &[
            ("tip-families", TIP_FAMILIES),
            ("tip-window", TIP_OUTPUT_WINDOW),
        ],
    );
}

#[test]
fn intrabc_morph_offset_vector_outside_the_tile_is_rejected_at_every_width() {
    assert_rejected_and_good_match(
        &[(
            "morph-offset",
            vec_bytes!("invalid/syn-intrabc-morph-offset-dv-512x128.ivf"),
        )],
        "is_offset_mv_valid",
        &[
            (
                "mono-morph",
                vec_bytes!("valid/syn-mono-intrabc-morph-128x128-q100.ivf"),
            ),
            (
                "morph-edge",
                vec_bytes!("valid/syn-lossless-segments-morph-edge-210x150-q180.ivf"),
            ),
        ],
    );
}

macro_rules! pairs {
    ($($name:literal => $sub:literal);* $(;)?) => {
        &[$(($name, vec_bytes!($sub))),*]
    };
}

#[test]
fn intrabc_vectors_outside_the_local_and_global_areas_are_rejected_at_every_width() {
    assert_rejected_and_good_match(
        pairs!(
            "chroma-offset" => "invalid/syn-intrabc-chroma-offset-local-edge-512x128.ivf";
            "colo-coded" => "invalid/syn-intrabc-local-colo-coded-512x128.ivf";
            "delay" => "invalid/syn-intrabc-global-delay-512x128.ivf";
            "wavefront" => "invalid/syn-intrabc-global-wavefront-512x128.ivf";
            "extra-range" => "invalid/syn-intrabc-extra-range-delay-512x128.ivf";
        ),
        "is_mv_valid",
        pairs!(
            "sdp-luma" => "valid/syn-intrabc-sdp-luma-local-edge-512x128.ivf";
            "colo-uncoded" => "valid/syn-intrabc-local-colo-uncoded-512x128.ivf";
            "older-region" => "valid/syn-intrabc-global-older-region-512x128.ivf";
            "wavefront" => "valid/syn-intrabc-global-wavefront-512x128.ivf";
            "extra-range" => "valid/syn-intrabc-extra-range-512x128.ivf";
            "inter-local" => "valid/syn-intrabc-inter-local-128x64.ivf";
        ),
    );
}
