// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::num::NonZeroU64;

use splot_core::span::ByteOffset;
use splot_parallel::{FrameDelay, ThreadCount};
use splot_recon::PixelFormat;

use super::*;
use crate::test_support::sha256::picture_digest;
use crate::test_support::{MINIMAL_FIXTURE, empty_avmenc_ivf, minimal_fixture_with_timebase};
use crate::{
    DecodeContext, DecodeError, DecodeLimitName, DecodeLimitThreshold, DecodeLimits,
    DecodeRuntimeConfig, DecodeSourceIssueKind,
};

const MONO_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-mono-intra-64x64.ivf");
const ORDER_HINT_WRAP_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-orderhint-wrap-64x64.ivf");
const CROP_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-crop-intra-64x64-q80.ivf");
const GDF_PER_BLOCK_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-gdf-per-block-intra-128x128-q120.ivf"
);
const GDF_MULTI_TILE_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-4tile-gdf-intra-128x128-q120.ivf"
);
const INTER_444_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2frame-inter-444-64x64-q128.ivf"
);
const COMPOUND_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-3frame-compound-average-64x64.ivf"
);
const REFERENCE_SCALING_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2frame-refscale-inter-64x64-51x51-q80.ivf"
);
const DIRECTIONAL_TX_PARTITION_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-txpart-d135-intra-64x64-q100.ivf"
);
const REDUCED_TX_PARTITION_INTRA_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-reduced-txpart-d135-intra-64x64-q160.ivf"
);
const REDUCED_TX_PARTITION_INTER_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2frame-reduced-txpart-inter-64x64-q160.ivf"
);
const RECT_NOEDGE_D113FOLLOW_CHROMA_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-rect-noedge-d113follow-chroma-64x64-q7.ivf"
);
const RECT_CHROMA_CHUNKS_444_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-rect-chroma-chunks-444-intra-128x64-q80.ivf"
);
const TEN_BIT_D45_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-d45-follow-intra-64x64-10bit-q128.ivf"
);
const TEN_BIT_D45_MONO_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-d45-mono-intra-64x64-10bit-q128.ivf"
);
const OUTPUT_EFFECT_MFH_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-mfh-64x64.ivf");
const OUTPUT_EFFECT_BRT_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-brt-64x64.ivf");
const OUTPUT_EFFECT_METADATA_GROUP_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-output-metadata-group-64x64.ivf"
);
const OUTPUT_EFFECT_METADATA_SHORT_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-output-metadata-short-prefix-suffix-64x64.ivf"
);
const OUTPUT_EFFECT_USER_QM_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-user-qm-64x64.ivf");
const OUTPUT_EFFECT_CI_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf");
const STANDALONE_OLK_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-standalone-olk-64x64.ivf");
const OLK_LEADING_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-frame-olk-leading-64x64.ivf");
const OLK_FWDKF_SAME_TU_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-olk-fwdkf-same-tu-64x64-q160.ivf"
);
const SEF_FAMILIES_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-frame-sef-families-64x64.ivf");
const TIP_FAMILIES_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-frame-tip-families-64x64.ivf");
const BRIDGE_CELU_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-bridge-celu-64x64.ivf");
const SCALED_BRIDGE_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-bridge-scaled-box-64x64.ivf");
const SINGLE_PICTURE_BRIDGE_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-bridge-single-picture-32x32.ivf"
);
const LARGE_BRIDGE_FIXTURE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-bridge-large-320x200.ivf");
const LARGE_BRU_INACTIVE_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-bru-inactive-large-320x200.ivf"
);
const LOSSLESS_FSC_PALETTE_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-lossless-fsc-palette-64x64.ivf"
);
const TIP_SEG_SKIP_GLOBALMV_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-tip-seg-skip-globalmv-64x64.ivf"
);
const BRIDGE_SB128_TEMPORAL_MV_FIXTURE: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-bridge-sb128-temporal-mv-128x128.ivf"
);
const EXPECTED_DIGEST: &str = "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af";
const MONO_EXPECTED_DIGEST: &str =
    "2caad75a3f9a729187deee66d839eacf3a4705e62221cbdd6ece96c022334b6b";
const CROP_EXPECTED_DIGEST: &str =
    "db63b846c386f8b66acb6f4750abd436a4c2e5b9cbe63166d1c93f1fcc4e20b9";
const GDF_PER_BLOCK_EXPECTED_DIGEST: &str =
    "13af253aff07dbbdcd9cd9e904597376e5cdca89e4be02d6900419ad9dbaf599";
const GDF_MULTI_TILE_EXPECTED_DIGEST: &str =
    "3d74979b2e766b285c535c6ff68078b8175f8b835d6f8a4380f215cc19874107";
const INTER_444_EXPECTED_DIGEST: &str =
    "0a4ca451c7bf5d983e30b01f2d003aa3ba6f29281247fa1c924a1e60ab162fb8";
const REFERENCE_SCALING_EXPECTED_DIGESTS: [&str; 2] = [
    "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
    "eb2d49b9f7ab4b0d1ab105fd8fb3cfabea4ef49d27afcfb4a0761c604527e300",
];
const DIRECTIONAL_TX_PARTITION_EXPECTED_DIGEST: &str =
    "5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1";
const REDUCED_TX_PARTITION_INTRA_EXPECTED_DIGEST: &str =
    "608619fe3b10c3464841b2269baa417c29d48d7e4793ca38913a68c107caa0a9";
const REDUCED_TX_PARTITION_INTER_EXPECTED_DIGESTS: [&str; 2] = [
    "5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1",
    "a9737f02c3d0b7cbd208527ad35b750d0866f8c6c6a8c1d1b17d6ea63f2b6355",
];
const RECT_NOEDGE_D113FOLLOW_CHROMA_EXPECTED_DIGEST: &str =
    "f831430d302267653add61fbc5054c1f3ab193a10ab7529fbcda74be6cdff70e";
const RECT_CHROMA_CHUNKS_444_EXPECTED_DIGEST: &str =
    "7cbec0da6486a3ef302af168bcd58cdf5658acef05ffbfb64dbb14b068e6e3a6";
const TEN_BIT_D45_EXPECTED_DIGEST: &str =
    "176168529b5970cafe650525f68cdd34df4a9bd9cca1e784005248ec71aa7ed7";
const TEN_BIT_D45_MONO_EXPECTED_DIGEST: &str =
    "2efc7a2cdb39694755fb06ff31e70bc06b5711e26196d5a756daad43e546d6cc";

fn context(threads: ThreadCount) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(threads)).unwrap()
}

fn assert_minimal_fixture_limit(limits: DecodeLimits, expected: DecodeLimitName) {
    let error = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::new(limits), picture_digest)
        .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Limit { source } if source.name() == expected
    ));
}

#[test]
fn minimal_fixture_decodes_to_hash_report() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(report.threads.get(), 1);
    assert_eq!(report.frames.len(), 1);
    let frame = &report.frames[0];
    assert_eq!(frame.output_index, 0);
    assert_eq!(frame.visible_luma_width, 64);
    assert_eq!(frame.visible_luma_height, 64);
    assert_eq!(frame.chroma_width, Some(32));
    assert_eq!(frame.chroma_height, Some(32));
    assert_eq!(frame.bit_depth, 8);
    assert_eq!(frame.pixel_format, PixelFormat::Yuv420);
    assert_eq!(frame.value, EXPECTED_DIGEST);
}

#[test]
fn output_effect_single_frame_fixtures_match_reference_hashes() {
    let fixtures = [
        (
            OUTPUT_EFFECT_MFH_FIXTURE,
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
        ),
        (
            OUTPUT_EFFECT_BRT_FIXTURE,
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
        ),
        (
            OUTPUT_EFFECT_METADATA_GROUP_FIXTURE,
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
        ),
        (
            OUTPUT_EFFECT_METADATA_SHORT_FIXTURE,
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
        ),
        (
            OUTPUT_EFFECT_USER_QM_FIXTURE,
            "0f43b4de99455e2cc4d1444290bdb07240f92f2a505211351ee0e3cb70826d86",
        ),
    ];
    for (fixture, expected) in fixtures {
        let report = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(fixture, DecodeOptions::default(), picture_digest)
            .unwrap();
        assert_eq!(report.frames.len(), 1);
        assert_eq!(report.frames[0].value, expected);
    }
}

#[test]
fn content_interpretation_fixture_decodes_both_frames() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            OUTPUT_EFFECT_CI_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 2);
}

#[test]
fn empty_ivf_decodes_to_deterministic_empty_hash_report() {
    let input = empty_avmenc_ivf();
    for threads in [
        ThreadCount::from(1usize),
        ThreadCount::Auto,
        ThreadCount::from(2usize),
    ] {
        let report = context(threads)
            .decode_frame_report_bytes(&input, DecodeOptions::default(), picture_digest)
            .unwrap();
        assert!(report.frames.is_empty());
    }
}

#[test]
fn truncated_empty_ivf_fails_as_malformed_source() {
    let input = empty_avmenc_ivf();
    let error = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            &input[..input.len() - 1],
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap_err();
    assert!(matches!(error, DecodeError::MalformedSource { .. }));
}

#[test]
fn standalone_open_loop_key_matches_expected_output_hash() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            STANDALONE_OLK_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    assert_eq!(
        report.frames[0].value,
        "7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab"
    );
}

fn ivf_without_first_record(ivf: &[u8]) -> Vec<u8> {
    let first_size = u32::from_le_bytes(ivf[32..36].try_into().unwrap()) as usize;
    let frame_count = u32::from_le_bytes(ivf[24..28].try_into().unwrap());
    let mut cut = Vec::with_capacity(ivf.len() - 12 - first_size);
    cut.extend_from_slice(&ivf[..24]);
    cut.extend_from_slice(&(frame_count - 1).to_le_bytes());
    cut.extend_from_slice(&ivf[28..32]);
    cut.extend_from_slice(&ivf[32 + 12 + first_size..]);
    cut
}

#[test]
fn open_loop_key_random_access_discards_leading_frames() {
    let cases: [(&str, &[u8], &[&str]); 4] = [
        (
            "olk-leading",
            OLK_LEADING_FIXTURE,
            &["7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab"],
        ),
        (
            "olk-fwdkf-same-tu",
            OLK_FWDKF_SAME_TU_FIXTURE,
            &[
                "f8a9692d07d1f6f9711bc661a9b2a0d63b47b520e7b9366fb27ab127cc2fcb5a",
                "ae1a987bfc609ba9cb699c89b1e2facd446a8a4ab59be567185920c565fb1be1",
                "4e54da1b51c6b0df758c80e5178444faf9bea5543e3c5b99291ec542256c6473",
                "b5f1d6adb7a1c606f84b6946636c3de7292397056c387319c6e12f0d55a82860",
                "fc941ba33f12d006ed9654e8c479baa539ee89a102ef296a65da888204869f10",
                "2037c7801f61edda9b805b71e95e0af1971c0d25f8d2d339d2c2e3d215a5b283",
                "da65f3972ee762de9b20a6252a3795828ed7bc2c470e43948a441edb1881bb7a",
            ],
        ),
        (
            "sef-families",
            SEF_FAMILIES_FIXTURE,
            &["28a9c7060cb79bf8f4255a943cf6c1dfeacf398f05f4ba6da9de0f698d68f793"],
        ),
        (
            "tip-families",
            TIP_FAMILIES_FIXTURE,
            &[
                "28a9c7060cb79bf8f4255a943cf6c1dfeacf398f05f4ba6da9de0f698d68f793",
                "d3d55e8f2d10b3f778884bbdb39fe1fb0a8c0abf02cf80b55af308cc0558aef9",
                "4b022e92f03609965450d9db8c938ba78600f2ba8dc5e45e20f52bc6eb94802d",
            ],
        ),
    ];
    for (name, fixture, expected) in cases {
        let cut = ivf_without_first_record(fixture);
        for threads in [ThreadCount::from(1usize), ThreadCount::from(2usize)] {
            let report = context(threads)
                .decode_frame_report_bytes(&cut, DecodeOptions::default(), picture_digest)
                .unwrap();
            let actual: Vec<&str> = report
                .frames
                .iter()
                .map(|frame| frame.value.as_str())
                .collect();
            assert_eq!(actual, expected, "{name} on {threads:?}");
        }
    }
}

#[test]
fn bridge_celu_matches_expected_output_hashes() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            BRIDGE_CELU_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 2);
    assert_eq!(
        report
            .frames
            .iter()
            .map(|frame| frame.value.as_str())
            .collect::<Vec<_>>(),
        [
            "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5",
            "66eba64a8824334395164d4db56990daa9f1928bbbb8959bc76107dd7f3cc6e8",
        ]
    );
}

#[test]
fn scaled_bridge_matches_expected_output_hashes() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            SCALED_BRIDGE_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 2);
    assert_eq!(
        report
            .frames
            .iter()
            .map(|frame| frame.value.as_str())
            .collect::<Vec<_>>(),
        [
            "6305864e33464444002180e560bbdef88ecf5fe09561a208e9f25c4163bcdf88",
            "d8e966fdea08175cd96050fac10cabf76c42ccb1ba9b39e1f389283641500f65",
        ]
    );
}

#[test]
fn single_picture_bridge_matches_expected_output_hashes() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            SINGLE_PICTURE_BRIDGE_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 2);
    assert_eq!(
        report
            .frames
            .iter()
            .map(|frame| frame.value.as_str())
            .collect::<Vec<_>>(),
        [
            "6305864e33464444002180e560bbdef88ecf5fe09561a208e9f25c4163bcdf88",
            "103a6bbd35c54def7f63a723a2a90f502763778f6e0d25603a02eac274bf8a3a",
        ]
    );
}

#[test]
fn large_scaled_bridge_matches_expected_output_hashes() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            LARGE_BRIDGE_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 2);
    assert_eq!(
        report
            .frames
            .iter()
            .map(|frame| frame.value.as_str())
            .collect::<Vec<_>>(),
        [
            "43f8690b9f735de1c4fdd2051c93a66025d9b294f4baf675f253b354f3916957",
            "a0d41713ce27d46c159257262f4fd19ae5937bbecb7a8a97ba70c1515b421ac0",
        ]
    );
}

#[test]
fn large_bru_inactive_matches_expected_output_hashes() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            LARGE_BRU_INACTIVE_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 6);
    assert_eq!(
        report
            .frames
            .iter()
            .map(|frame| frame.value.as_str())
            .collect::<Vec<_>>(),
        [
            "fb4c380803957ec78eca747cbee7b4eff78d6b9121a420b40ab521c7a32e0eb2",
            "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
            "ee0772839c33f4c80e5de8e303fcb3946eb1fb1941c20343aa5425a780e22e32",
            "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
            "ee0772839c33f4c80e5de8e303fcb3946eb1fb1941c20343aa5425a780e22e32",
            "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
        ]
    );
}

#[test]
fn lossless_fsc_palette_matches_expected_output_hash() {
    for threads in [1usize, 8] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                LOSSLESS_FSC_PALETTE_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), 1);
        assert_eq!(
            report.frames[0].value,
            "f4bdff99de4a459564974b6a63a57490cac3d79fbaa48d36a1389075080d76cf"
        );
    }
}

#[test]
fn tip_seg_skip_globalmv_matches_expected_output_hashes_at_1_and_8_threads() {
    let expected = [
        "d75fb0dc176ee2015cf68eac7e2ad7521ea37dc49a2e0eb6d7bd09982db0ffa4",
        "7f38da1c7b7915ead73521a22e8dc3549fc217ea9a61a410edee6d3e7ecd04b7",
        "d077470f012bc5eb32d6762f1b4204e8dcf86ef56624a6c6102b14e878c4b38d",
    ];
    for threads in [1usize, 8usize] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                TIP_SEG_SKIP_GLOBALMV_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), expected.len(), "threads={threads}");
        assert_eq!(
            report
                .frames
                .iter()
                .map(|frame| frame.value.as_str())
                .collect::<Vec<_>>(),
            expected,
            "threads={threads}"
        );
    }
}

#[test]
fn bridge_sb128_temporal_mv_matches_expected_output_hashes_across_thread_counts() {
    let expected = [
        "bc7e0c9933128a907f38f529f0076d7b574db8923fdcdf8e4fe5cd8d19a7b73a",
        "faf3584b8d5183416a305a7fc4ea40cb3cd3e658ae212afea49d58ef25dc2da1",
        "5709f49c1e89af75ce14279df21b8fe631a1e1c4e18567a8eeef316890747d12",
        "faf3584b8d5183416a305a7fc4ea40cb3cd3e658ae212afea49d58ef25dc2da1",
        "a40ae1d8e4b44350fd7495265730ac513f0f1768d9f6ee2a7fdf8ad6af578a44",
    ];
    for threads in [1usize, 2usize, 8usize] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                BRIDGE_SB128_TEMPORAL_MV_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), expected.len(), "threads={threads}");
        assert_eq!(
            report
                .frames
                .iter()
                .map(|frame| frame.value.as_str())
                .collect::<Vec<_>>(),
            expected,
            "threads={threads}"
        );
    }
}

#[test]
fn crop_window_fixture_reports_and_hashes_only_visible_samples() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(CROP_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    let frame = &report.frames[0];
    assert_eq!(frame.visible_luma_left, 2);
    assert_eq!(frame.visible_luma_top, 2);
    assert_eq!(frame.visible_luma_width, 60);
    assert_eq!(frame.visible_luma_height, 60);
    assert_eq!(frame.chroma_left, Some(1));
    assert_eq!(frame.chroma_top, Some(1));
    assert_eq!(frame.chroma_width, Some(30));
    assert_eq!(frame.chroma_height, Some(30));
    assert_eq!(frame.value, CROP_EXPECTED_DIGEST);
}

#[test]
fn per_block_gdf_fixture_matches_reference_output_hash() {
    for threads in [1usize, 2, 4, 10] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                GDF_PER_BLOCK_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), 1);
        assert_eq!(report.frames[0].value, GDF_PER_BLOCK_EXPECTED_DIGEST);
    }
}

#[test]
fn multi_tile_gdf_fixture_matches_reference_output_hash() {
    for threads in [1usize, 2, 4, 10] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                GDF_MULTI_TILE_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), 1);
        assert_eq!(report.frames[0].value, GDF_MULTI_TILE_EXPECTED_DIGEST);
    }
}

#[test]
fn inter_444_fixture_matches_reference_output_hash() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(INTER_444_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(report.frames.len(), 2);
    for frame in report.frames {
        assert_eq!(frame.pixel_format, PixelFormat::Yuv444);
        assert_eq!(
            (frame.chroma_width, frame.chroma_height),
            (Some(64), Some(64))
        );
        assert_eq!(frame.value, INTER_444_EXPECTED_DIGEST);
    }
}

#[test]
fn reference_scaling_fixture_matches_reference_output_hashes() {
    for threads in [1usize, 4] {
        let report = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                REFERENCE_SCALING_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(report.frames.len(), 2);
        assert_eq!(
            (
                report.frames[0].visible_luma_width,
                report.frames[0].visible_luma_height,
                report.frames[0].chroma_width,
                report.frames[0].chroma_height,
            ),
            (64, 64, Some(32), Some(32))
        );
        assert_eq!(
            (
                report.frames[1].visible_luma_width,
                report.frames[1].visible_luma_height,
                report.frames[1].chroma_width,
                report.frames[1].chroma_height,
            ),
            (51, 51, Some(26), Some(26))
        );
        for (frame, expected) in report.frames.iter().zip(REFERENCE_SCALING_EXPECTED_DIGESTS) {
            assert_eq!(frame.value, expected);
        }
    }
}

#[test]
fn directional_tx_partition_fixture_matches_reference_output_hash() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            DIRECTIONAL_TX_PARTITION_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    assert_eq!(
        report.frames[0].value,
        DIRECTIONAL_TX_PARTITION_EXPECTED_DIGEST
    );
}

#[test]
fn reduced_tx_partition_fixtures_match_reference_output_hashes_at_one_and_eight_threads() {
    for threads in [1usize, 8] {
        let intra = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                REDUCED_TX_PARTITION_INTRA_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(intra.frames.len(), 1);
        assert_eq!(
            intra.frames[0].value,
            REDUCED_TX_PARTITION_INTRA_EXPECTED_DIGEST
        );
        let inter = context(ThreadCount::from(threads))
            .decode_frame_report_bytes(
                REDUCED_TX_PARTITION_INTER_FIXTURE,
                DecodeOptions::default(),
                picture_digest,
            )
            .unwrap();
        assert_eq!(inter.frames.len(), 2);
        for (frame, expected) in inter
            .frames
            .iter()
            .zip(REDUCED_TX_PARTITION_INTER_EXPECTED_DIGESTS)
        {
            assert_eq!(frame.value, expected);
        }
    }
}

#[test]
fn reduced_tx_partition_fixtures_eof_fail_closed() {
    for fixture in [
        REDUCED_TX_PARTITION_INTRA_FIXTURE,
        REDUCED_TX_PARTITION_INTER_FIXTURE,
    ] {
        let truncated = &fixture[..fixture.len() - 1];
        for threads in [1usize, 8] {
            let error = context(ThreadCount::from(threads))
                .decode_frame_report_bytes(truncated, DecodeOptions::default(), picture_digest)
                .unwrap_err();
            assert!(matches!(error, DecodeError::MalformedSource { .. }));
        }
    }
}

#[test]
fn rect_noedge_d113follow_chroma_fixture_matches_reference_output_hash() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            RECT_NOEDGE_D113FOLLOW_CHROMA_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    assert_eq!(
        report.frames[0].value,
        RECT_NOEDGE_D113FOLLOW_CHROMA_EXPECTED_DIGEST
    );
}

#[test]
fn rect_chroma_chunks_444_fixture_matches_reference_output_hash() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            RECT_CHROMA_CHUNKS_444_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    let frame = &report.frames[0];
    assert_eq!(frame.pixel_format, PixelFormat::Yuv444);
    assert_eq!(
        (frame.chroma_width, frame.chroma_height),
        (Some(128), Some(64))
    );
    assert_eq!(frame.value, RECT_CHROMA_CHUNKS_444_EXPECTED_DIGEST);
}

#[test]
fn ten_bit_d45_fixtures_match_reference_output_hashes() {
    let cases = [
        (
            TEN_BIT_D45_FIXTURE,
            PixelFormat::Yuv420,
            TEN_BIT_D45_EXPECTED_DIGEST,
        ),
        (
            TEN_BIT_D45_MONO_FIXTURE,
            PixelFormat::Monochrome,
            TEN_BIT_D45_MONO_EXPECTED_DIGEST,
        ),
    ];
    for (fixture, pixel_format, expected_digest) in cases {
        let report = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(fixture, DecodeOptions::default(), picture_digest)
            .unwrap();
        let frame = &report.frames[0];
        assert_eq!(report.frames.len(), 1);
        assert_eq!(frame.bit_depth, 10);
        assert_eq!(frame.pixel_format, pixel_format);
        assert_eq!(frame.value, expected_digest);
    }
}

#[test]
fn zero_ivf_timebase_does_not_block_hash_output() {
    for input in [
        minimal_fixture_with_timebase(0, 30),
        minimal_fixture_with_timebase(1, 0),
    ] {
        let report = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(&input, DecodeOptions::default(), picture_digest)
            .unwrap();
        assert_eq!(report.frames[0].value, EXPECTED_DIGEST);
    }
}

#[test]
fn hash_report_records_resolved_thread_count() {
    let context = context(ThreadCount::Auto);
    let resolved = context.threads();
    let report = context
        .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(report.threads, resolved);
}

#[test]
fn monochrome_fixture_decodes_to_luma_only_hash_report() {
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(MONO_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    let frame = &report.frames[0];
    assert_eq!(frame.visible_luma_width, 64);
    assert_eq!(frame.visible_luma_height, 64);
    assert_eq!(frame.chroma_width, None);
    assert_eq!(frame.chroma_height, None);
    assert_eq!(frame.pixel_format, PixelFormat::Monochrome);
    assert_eq!(frame.value, MONO_EXPECTED_DIGEST);
}

#[test]
fn malformed_annex_b_fails_in_planner_before_runtime() {
    let error = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            &[0x01, 0x14, 0x05, 0x10],
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        DecodeError::MalformedSource {
            issue
        } if issue.kind() == DecodeSourceIssueKind::AnnexBParseError
            && issue.offset() == Some(ByteOffset::new(3))
    ));
}

#[test]
fn raw_annex_b_payload_decodes_to_hash_report() {
    let ivf_payload = &MINIMAL_FIXTURE[44..];
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(ivf_payload, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(report.frames[0].value, EXPECTED_DIGEST);
}

#[test]
fn tile_symbol_mutations_are_malformed_identically_across_decode_paths() {
    let cases: [(&[u8], usize, u8); 3] = [
        (
            MINIMAL_FIXTURE,
            MINIMAL_FIXTURE.len() - 1,
            MINIMAL_FIXTURE[MINIMAL_FIXTURE.len() - 1] ^ 0x01,
        ),
        (MINIMAL_FIXTURE, MINIMAL_FIXTURE.len() - 2, 0xFF),
        (
            COMPOUND_FIXTURE,
            COMPOUND_FIXTURE.len() - 1,
            COMPOUND_FIXTURE[COMPOUND_FIXTURE.len() - 1] ^ 0x01,
        ),
    ];
    for (fixture, offset, value) in cases {
        let mut bytes = fixture.to_vec();
        bytes[offset] = value;
        let mut expected = None;
        for (threads, frame_delay) in [
            (1usize, FrameDelay::Fixed(NonZeroUsize::MIN)),
            (8, FrameDelay::Auto),
        ] {
            let error = DecodeContext::new(
                DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(frame_delay),
            )
            .unwrap()
            .decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
            .unwrap_err();
            let DecodeError::MalformedSource { issue } = error else {
                assert!(
                    matches!(error, DecodeError::MalformedSource { .. }),
                    "threads {threads}, frame delay {frame_delay:?}: {error}"
                );
                continue;
            };
            assert_eq!(issue.kind(), DecodeSourceIssueKind::TilePayloadParseError);
            assert_eq!(issue.spec_section(), Some("8.2.4"));
            assert!(issue.offset().is_some());
            let actual = (issue.offset(), issue.message().to_owned());
            if let Some(expected) = &expected {
                assert_eq!(&actual, expected);
            } else {
                expected = Some(actual);
            }
        }
    }
}

#[test]
fn tile_payload_byte_mutations_return_typed_results() {
    let context = context(ThreadCount::from(1usize));
    let tile_payload_offsets = (MINIMAL_FIXTURE.len() - 2)..MINIMAL_FIXTURE.len();
    for offset in tile_payload_offsets {
        for value in u8::MIN..=u8::MAX {
            let mut bytes = MINIMAL_FIXTURE.to_vec();
            let original = bytes[offset];
            bytes[offset] = value;
            if let Ok(mut report) =
                context.decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
            {
                assert_eq!(report.frames.len(), 1);
                let digest = report.frames.remove(0).value;
                assert_eq!(digest.len(), 64);
                assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
                if value == original {
                    assert_eq!(digest, EXPECTED_DIGEST);
                }
            }
        }
    }
}

#[test]
fn long_hash_decode_keeps_reference_storage_bounded() {
    let options = DecodeOptions::new(
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(110_592)),
    );
    for frame_delay in [
        FrameDelay::Fixed(NonZeroUsize::MIN),
        FrameDelay::from(4usize),
        FrameDelay::Auto,
    ] {
        let report = DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(1usize)).with_frame_delay(frame_delay),
        )
        .unwrap()
        .decode_frame_report_bytes(ORDER_HINT_WRAP_FIXTURE, options, picture_digest)
        .unwrap();
        assert_eq!(report.frames.len(), 121);
        assert_eq!(
            report.frames[119].value,
            "c6e91fa41a421a666ea3846bef406127d88c253b3d800a89bacabfd7ab0e4437"
        );
    }
}

#[test]
fn long_hash_decode_rejects_live_store_cap_below_peak() {
    let options = DecodeOptions::new(
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(110_591)),
    );
    let error = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(ORDER_HINT_WRAP_FIXTURE, options, picture_digest)
        .unwrap_err();
    assert!(matches!(error, DecodeError::Limit { .. }));
    let DecodeError::Limit { source } = error else {
        return;
    };
    let check = source.check().unwrap();
    assert_eq!(source.name(), DecodeLimitName::MaxReferenceStoreBytes);
    assert_eq!(check.actual(), 110_592);
    assert_eq!(check.threshold(), DecodeLimitThreshold::Max(110_591));
}

#[test]
fn hash_report_still_enforces_output_frame_limit() {
    assert_minimal_fixture_limit(
        DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::Max(0)),
        DecodeLimitName::MaxOutputFrames,
    );
}

#[test]
fn requested_hash_output_limit_emits_one_frame() {
    let options = DecodeOptions::default().with_output_frame_limit(NonZeroU64::new(1));
    let report = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(ORDER_HINT_WRAP_FIXTURE, options, picture_digest)
        .unwrap();
    assert_eq!(report.frames.len(), 1);
    assert_eq!(
        report.frames[0].value,
        "548b1f0574d2f692141da2f326aa5d94fb8af45d9f6af7f3ccec9e0326e3e4b6"
    );
}

#[test]
fn partition_frontier_limit_preserves_resource_limit() {
    assert_minimal_fixture_limit(
        DecodeLimits::default().with_max_tile_partition_steps(DecodeLimitThreshold::Max(0)),
        DecodeLimitName::MaxTilePartitionSteps,
    );
}

#[test]
fn hash_report_numbers_frames_in_emission_order() {
    for threads in [1usize, 4] {
        for frame_delay in [FrameDelay::Fixed(NonZeroUsize::MIN), FrameDelay::Auto] {
            let context = DecodeContext::new(
                DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(frame_delay),
            )
            .unwrap();
            let report = context
                .decode_frame_report_bytes(
                    ORDER_HINT_WRAP_FIXTURE,
                    DecodeOptions::default(),
                    picture_digest,
                )
                .unwrap();
            assert_eq!(report.frames.len(), 121);
            assert!(
                report
                    .frames
                    .iter()
                    .map(|frame| frame.output_index)
                    .eq(0..121),
                "threads {threads}, frame delay {frame_delay:?}"
            );
        }
    }
}

#[test]
fn hash_decode_matches_the_canonical_one_worker_digests_at_every_depth() {
    let digests = |threads: usize, frame_delay: FrameDelay| {
        DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(frame_delay),
        )
        .unwrap()
        .decode_frame_report_bytes(
            ORDER_HINT_WRAP_FIXTURE,
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap()
        .frames
        .into_iter()
        .map(|frame| frame.value)
        .collect::<Vec<_>>()
    };
    let depth_one = FrameDelay::Fixed(NonZeroUsize::MIN);
    let single_threaded = digests(1, depth_one);
    assert_eq!(single_threaded.len(), 121);
    for threads in [1usize, 2, 3, 4, 8, 10] {
        for frame_delay in [
            depth_one,
            FrameDelay::from(2usize),
            FrameDelay::from(4usize),
            FrameDelay::Auto,
        ] {
            assert_eq!(
                digests(threads, frame_delay),
                single_threaded,
                "threads {threads}, frame delay {frame_delay}",
            );
        }
    }
}

#[test]
fn decoded_hash_is_deterministic_across_thread_policies() {
    let digest = |threads| {
        context(threads)
            .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), picture_digest)
            .unwrap()
            .frames
            .remove(0)
            .value
    };
    assert_eq!(digest(ThreadCount::from(1usize)), EXPECTED_DIGEST);
    assert_eq!(digest(ThreadCount::Auto), EXPECTED_DIGEST);
    assert_eq!(digest(ThreadCount::from(2usize)), EXPECTED_DIGEST);
}

#[test]
fn truncated_fixtures_fail_closed() {
    for (name, fixture) in [
        ("per-block GDF", GDF_PER_BLOCK_FIXTURE),
        ("multi-tile GDF", GDF_MULTI_TILE_FIXTURE),
        ("inter 4:4:4", INTER_444_FIXTURE),
        ("reference scaling", REFERENCE_SCALING_FIXTURE),
        (
            "directional transform partition",
            DIRECTIONAL_TX_PARTITION_FIXTURE,
        ),
        (
            "rectangular chroma chunks 4:4:4",
            RECT_CHROMA_CHUNKS_444_FIXTURE,
        ),
    ] {
        let truncated = &fixture[..fixture.len() - 1];
        let error = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(truncated, DecodeOptions::default(), picture_digest)
            .unwrap_err();
        assert!(
            matches!(error, DecodeError::MalformedSource { .. }),
            "{name}: {error}"
        );
    }
}
