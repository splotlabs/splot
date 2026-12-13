// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::test_support::MINIMAL_FIXTURE;
use crate::test_support::sha256::picture_digest;
use splot_parallel::ThreadCount;

#[test]
fn default_runtime_config_is_auto() {
    assert_eq!(
        DecodeRuntimeConfig::default().thread_count,
        ThreadCount::Auto
    );
}

#[test]
fn context_resolves_fixed_thread_count() {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(4usize))).unwrap();
    assert_eq!(ctx.threads().get(), 4);
}

#[test]
fn zero_threads_maps_to_auto() {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(0usize))).unwrap();
    assert!(ctx.threads().get() >= 1);
}

#[test]
fn discard_output_decodes_supported_fixture() {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    ctx.decode_discard_reader(MINIMAL_FIXTURE, DecodeOptions::default())
        .unwrap();
    ctx.decode_discard_reader(
        &include_bytes!("../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf")[..],
        DecodeOptions::default(),
    )
    .unwrap();
}

#[test]
fn rejected_prefix_preserves_the_warm_record_buffer() {
    let ctx = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let decode = |options| ctx.decode_frame_report_bytes(MINIMAL_FIXTURE, options, picture_digest);
    let expected = decode(DecodeOptions::default()).unwrap();
    let capacity = ctx.session.envelope_capacity();
    assert!(capacity > 0);
    let limits =
        crate::DecodeLimits::unlimited().with_max_obus(crate::DecodeLimitThreshold::Max(1));
    assert!(matches!(
        decode(DecodeOptions::new(limits)),
        Err(crate::DecodeError::Limit { source }) if source.name() == crate::DecodeLimitName::MaxObus
    ));
    assert_eq!(ctx.session.envelope_capacity(), capacity);
    let limits = crate::DecodeLimits::unlimited()
        .with_max_reference_store_bytes(crate::DecodeLimitThreshold::Max(1));
    assert!(matches!(
        decode(DecodeOptions::new(limits)),
        Err(crate::DecodeError::Limit { source }) if source.name() == crate::DecodeLimitName::MaxReferenceStoreBytes
    ));
    assert_eq!(ctx.session.envelope_capacity(), capacity);
    assert_eq!(decode(DecodeOptions::default()).unwrap(), expected);
}

#[test]
fn a_context_reused_across_streams_decodes_like_a_new_one() {
    const STREAMS: [&[u8]; 4] = [
        include_bytes!("../../../tests/conformance/vectors/valid/syn-3frame-multiref-64x64.ivf"),
        include_bytes!(
            "../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
        ),
        include_bytes!("../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf"),
        include_bytes!("../../../tests/conformance/vectors/valid/syn-warp-inter-128x128.ivf"),
    ];
    let context = || {
        DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(4usize))
                .with_frame_delay(splot_parallel::FrameDelay::from(4usize)),
        )
        .unwrap()
    };
    let decode = |context: &DecodeContext, bytes: &[u8]| {
        let mut output = Vec::new();
        context
            .decode_raw_bytes(bytes, DecodeOptions::default(), &mut output)
            .unwrap();
        output
    };
    let reused = context();
    for bytes in STREAMS.into_iter().chain(STREAMS) {
        assert_eq!(decode(&reused, bytes), decode(&context(), bytes));
    }
}

#[test]
fn context_validates_simd_policy_at_startup() {
    use crate::SelectedBackend;
    let ctx = DecodeContext::new(DecodeRuntimeConfig::default()).unwrap();
    #[cfg(target_arch = "x86_64")]
    assert_eq!(
        ctx.selected_backend(),
        if splot_core::simd::detect_capabilities().has_avx512() {
            SelectedBackend::Avx512
        } else if splot_core::simd::detect_capabilities().has_avx2() {
            SelectedBackend::Avx2
        } else {
            SelectedBackend::Sse2
        }
    );
    #[cfg(target_arch = "aarch64")]
    assert_eq!(ctx.selected_backend(), SelectedBackend::Neon);
    #[cfg(target_arch = "x86_64")]
    {
        use crate::{DecodeError, SimdPolicy};
        let err =
            DecodeContext::new(DecodeRuntimeConfig::default().with_simd_policy(SimdPolicy::Neon))
                .unwrap_err();
        assert!(
            matches!(err, DecodeError::UnsupportedBackend { .. }),
            "{err}"
        );
        if !splot_core::simd::detect_capabilities().has_avx512() {
            let err = DecodeContext::new(
                DecodeRuntimeConfig::default().with_simd_policy(SimdPolicy::Avx512),
            )
            .unwrap_err();
            assert!(
                matches!(err, DecodeError::UnsupportedBackend { .. }),
                "{err}"
            );
        }
    }
}
