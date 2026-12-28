// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::test_support::MINIMAL_FIXTURE;
use crate::test_support::sha256::picture_digest;
use splot_parallel::ThreadCount;

#[test]
fn context_config_discard_reuse_and_simd_policy() {
    assert_eq!(
        DecodeRuntimeConfig::default().thread_count,
        ThreadCount::Auto
    );
    assert_eq!(
        DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(4usize)))
            .unwrap()
            .threads()
            .get(),
        4
    );
    assert!(
        DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(0usize)))
            .unwrap()
            .threads()
            .get()
            >= 1
    );

    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    ctx.decode_discard_reader(MINIMAL_FIXTURE, DecodeOptions::DEFAULT)
        .unwrap();
    let fg =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");
    ctx.decode_discard_reader(&fg[..], DecodeOptions::DEFAULT)
        .unwrap();

    let dec = |opts| ctx.decode_frame_report_bytes(MINIMAL_FIXTURE, opts, picture_digest);
    let exp = dec(DecodeOptions::DEFAULT).unwrap();
    let cap = ctx.session.envelope_capacity();
    assert!(cap > 0);
    for (lim, name) in [
        (
            crate::DecodeLimits::unlimited().with_max_obus(crate::DecodeLimitThreshold::Max(1)),
            crate::DecodeLimitName::MaxObus,
        ),
        (
            crate::DecodeLimits::unlimited()
                .with_max_reference_store_bytes(crate::DecodeLimitThreshold::Max(1)),
            crate::DecodeLimitName::MaxReferenceStoreBytes,
        ),
    ] {
        assert!(
            matches!(dec(DecodeOptions::new(lim)), Err(crate::DecodeError::Limit { source }) if source.name() == name)
        );
        assert_eq!(ctx.session.envelope_capacity(), cap);
    }
    assert_eq!(dec(DecodeOptions::DEFAULT).unwrap(), exp);

    let streams: [&[u8]; 4] = [
        include_bytes!("../../../tests/conformance/vectors/valid/syn-3frame-multiref-64x64.ivf"),
        include_bytes!(
            "../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
        ),
        include_bytes!("../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"),
        include_bytes!("../../../tests/conformance/vectors/valid/syn-warp-inter-128x128.ivf"),
    ];
    let mk = || {
        DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(4usize))
                .with_frame_delay(splot_parallel::FrameDelay::from(4usize)),
        )
        .unwrap()
    };
    let raw = |c: &DecodeContext, b: &[u8]| {
        let mut out = Vec::new();
        c.decode_raw_bytes(b, DecodeOptions::DEFAULT, &mut out)
            .unwrap();
        out
    };
    let reused = mk();
    for b in streams.into_iter().chain(streams) {
        assert_eq!(raw(&reused, b), raw(&mk(), b));
    }

    let c_auto = DecodeContext::new(DecodeRuntimeConfig::default()).unwrap();
    #[cfg(target_arch = "x86_64")]
    {
        use crate::{DecodeError, SelectedBackend, SimdPolicy};
        let caps = splot_core::simd::detect_capabilities();
        let want = if caps.has_avx512() {
            SelectedBackend::Avx512
        } else if caps.has_avx2() {
            SelectedBackend::Avx2
        } else {
            SelectedBackend::Sse2
        };
        assert_eq!(c_auto.selected_backend(), want);
        for pol in [
            Some(SimdPolicy::Neon),
            (!caps.has_avx512()).then_some(SimdPolicy::Avx512),
        ]
        .into_iter()
        .flatten()
        {
            assert!(matches!(
                DecodeContext::new(DecodeRuntimeConfig::default().with_simd_policy(pol)),
                Err(DecodeError::UnsupportedBackend { .. })
            ));
        }
    }
    #[cfg(target_arch = "aarch64")]
    assert_eq!(c_auto.selected_backend(), crate::SelectedBackend::Neon);
}

#[test]
fn output_observer_reports_every_output_picture_of_each_output_kind() {
    let ivf: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-3frame-multiref-64x64.ivf");
    let annex_b: &[u8] = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-2seq-compatible-intra-64x64.obu"
    );
    let grain: &[u8] = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-3frame-filmgrain-inter-64x64-10bit.ivf"
    );
    for (threads, input, units) in [
        (1usize, ivf, (30, 1)),
        (4, ivf, (30, 1)),
        (1, grain, (30, 1)),
        (4, grain, (30, 1)),
        (1, annex_b, (1, 1)),
    ] {
        let seen = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let events = std::sync::Arc::clone(&seen);
        let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(threads)))
            .unwrap()
            .with_output_observer(move |picture| events.lock().push(picture));
        let options = DecodeOptions::DEFAULT;
        let report = ctx
            .decode_frame_report_bytes(input, options, |_| ())
            .unwrap();
        let reported = std::mem::take(&mut *seen.lock());
        assert_eq!(reported.len(), report.frames.len());
        for (picture, frame) in reported.iter().zip(&report.frames) {
            assert_eq!(
                (picture.width as u32, picture.height as u32),
                (frame.visible_luma_width, frame.visible_luma_height)
            );
            assert_eq!(picture.bit_depth.bits(), frame.bit_depth);
            assert_eq!(picture.pixel_format, frame.pixel_format);
            assert_eq!(picture.frame_rate, None);
        }
        for (picture, pts) in reported.iter().zip(0..) {
            let pts = if input == annex_b { 0 } else { pts };
            assert_eq!(picture.timestamp, Some((pts, units)));
        }
        assert!(reported.is_sorted_by_key(|picture| picture.input_end));
        assert_eq!(reported.last().unwrap().input_end, input.len() as u64);
        ctx.decode_raw_bytes(input, options, std::io::sink())
            .unwrap();
        assert_eq!(std::mem::take(&mut *seen.lock()), reported);
        ctx.decode_discard_reader(input, options).unwrap();
        assert_eq!(*seen.lock(), reported);
    }
}
