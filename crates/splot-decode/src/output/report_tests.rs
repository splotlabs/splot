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

macro_rules! valid_ivf {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/valid/",
            $name
        ))
        .as_slice()
    };
}

const EXPECTED_DIGEST: &str = "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af";

fn context(threads: ThreadCount) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(threads)).unwrap()
}

fn digests(threads: ThreadCount, bytes: &[u8]) -> Vec<String> {
    context(threads)
        .decode_frame_report_bytes(bytes, DecodeOptions::default(), picture_digest)
        .unwrap()
        .frames
        .into_iter()
        .map(|f| f.value)
        .collect()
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
fn fixtures_decode_to_expected_metadata_and_reference_hashes() {
    let rep = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    let f = &rep.frames[0];
    assert_eq!(
        (
            rep.threads.get(),
            rep.frames.len(),
            f.output_index,
            f.visible_luma_width,
            f.visible_luma_height,
            f.chroma_width,
            f.chroma_height,
            f.bit_depth,
            f.pixel_format,
            f.value.as_str(),
        ),
        (
            1,
            1,
            0,
            64,
            64,
            Some(32),
            Some(32),
            8,
            PixelFormat::Yuv420,
            EXPECTED_DIGEST
        )
    );

    let crop = &context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            valid_ivf!("syn-crop-intra-64x64-q80.ivf"),
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap()
        .frames[0];
    assert_eq!(
        (
            crop.visible_luma_left,
            crop.visible_luma_top,
            crop.visible_luma_width,
            crop.visible_luma_height,
            crop.chroma_left,
            crop.chroma_top,
            crop.chroma_width,
            crop.chroma_height,
            crop.value.as_str(),
        ),
        (
            2,
            2,
            60,
            60,
            Some(1),
            Some(1),
            Some(30),
            Some(30),
            "db63b846c386f8b66acb6f4750abd436a4c2e5b9cbe63166d1c93f1fcc4e20b9",
        )
    );

    let mono = &context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            valid_ivf!("syn-mono-intra-64x64.ivf"),
            DecodeOptions::default(),
            picture_digest,
        )
        .unwrap()
        .frames[0];
    assert_eq!(
        (
            mono.visible_luma_width,
            mono.visible_luma_height,
            mono.chroma_width,
            mono.chroma_height,
            mono.pixel_format,
            mono.value.as_str(),
        ),
        (
            64,
            64,
            None,
            None,
            PixelFormat::Monochrome,
            "2caad75a3f9a729187deee66d839eacf3a4705e62221cbdd6ece96c022334b6b",
        )
    );

    for (fx, fmt, bd, chroma, exp) in [
        (
            valid_ivf!("syn-2frame-inter-444-64x64-q128.ivf"),
            PixelFormat::Yuv444,
            8,
            Some((64, 64)),
            &[
                "0a4ca451c7bf5d983e30b01f2d003aa3ba6f29281247fa1c924a1e60ab162fb8",
                "0a4ca451c7bf5d983e30b01f2d003aa3ba6f29281247fa1c924a1e60ab162fb8",
            ][..],
        ),
        (
            valid_ivf!("syn-rect-chroma-chunks-444-intra-128x64-q80.ivf"),
            PixelFormat::Yuv444,
            8,
            Some((128, 64)),
            &["7cbec0da6486a3ef302af168bcd58cdf5658acef05ffbfb64dbb14b068e6e3a6"][..],
        ),
        (
            valid_ivf!("syn-d45-follow-intra-64x64-10bit-q128.ivf"),
            PixelFormat::Yuv420,
            10,
            Some((32, 32)),
            &["176168529b5970cafe650525f68cdd34df4a9bd9cca1e784005248ec71aa7ed7"][..],
        ),
        (
            valid_ivf!("syn-d45-mono-intra-64x64-10bit-q128.ivf"),
            PixelFormat::Monochrome,
            10,
            None,
            &["2efc7a2cdb39694755fb06ff31e70bc06b5711e26196d5a756daad43e546d6cc"][..],
        ),
    ] {
        let rep = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(fx, DecodeOptions::default(), picture_digest)
            .unwrap();
        assert_eq!(rep.frames.len(), exp.len());
        for (fr, &hash) in rep.frames.iter().zip(exp) {
            assert_eq!(
                (
                    fr.pixel_format,
                    fr.bit_depth,
                    fr.chroma_width.zip(fr.chroma_height),
                    fr.value.as_str()
                ),
                (fmt, bd, chroma, hash)
            );
        }
    }

    let eff = "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53";
    for (fx, exp) in [
        (valid_ivf!("syn-output-mfh-64x64.ivf"), &[eff][..]),
        (valid_ivf!("syn-output-brt-64x64.ivf"), &[eff][..]),
        (
            valid_ivf!("syn-output-metadata-group-64x64.ivf"),
            &[eff][..],
        ),
        (
            valid_ivf!("syn-output-metadata-short-prefix-suffix-64x64.ivf"),
            &[eff][..],
        ),
        (
            valid_ivf!("syn-output-user-qm-64x64.ivf"),
            &["0f43b4de99455e2cc4d1444290bdb07240f92f2a505211351ee0e3cb70826d86"][..],
        ),
        (
            valid_ivf!("syn-standalone-olk-64x64.ivf"),
            &["7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab"][..],
        ),
        (
            valid_ivf!("syn-bridge-celu-64x64.ivf"),
            &[
                "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5",
                "66eba64a8824334395164d4db56990daa9f1928bbbb8959bc76107dd7f3cc6e8",
            ][..],
        ),
        (
            valid_ivf!("syn-bridge-scaled-box-64x64.ivf"),
            &[
                "6305864e33464444002180e560bbdef88ecf5fe09561a208e9f25c4163bcdf88",
                "d8e966fdea08175cd96050fac10cabf76c42ccb1ba9b39e1f389283641500f65",
            ][..],
        ),
        (
            valid_ivf!("syn-bridge-single-picture-32x32.ivf"),
            &[
                "6305864e33464444002180e560bbdef88ecf5fe09561a208e9f25c4163bcdf88",
                "103a6bbd35c54def7f63a723a2a90f502763778f6e0d25603a02eac274bf8a3a",
            ][..],
        ),
        (
            valid_ivf!("syn-bridge-large-320x200.ivf"),
            &[
                "43f8690b9f735de1c4fdd2051c93a66025d9b294f4baf675f253b354f3916957",
                "a0d41713ce27d46c159257262f4fd19ae5937bbecb7a8a97ba70c1515b421ac0",
            ][..],
        ),
        (
            valid_ivf!("syn-bru-inactive-large-320x200.ivf"),
            &[
                "fb4c380803957ec78eca747cbee7b4eff78d6b9121a420b40ab521c7a32e0eb2",
                "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
                "ee0772839c33f4c80e5de8e303fcb3946eb1fb1941c20343aa5425a780e22e32",
                "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
                "ee0772839c33f4c80e5de8e303fcb3946eb1fb1941c20343aa5425a780e22e32",
                "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3",
            ][..],
        ),
        (
            valid_ivf!("syn-txpart-d135-intra-64x64-q100.ivf"),
            &["5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1"][..],
        ),
        (
            valid_ivf!("syn-rect-noedge-d113follow-chroma-64x64-q7.ivf"),
            &["f831430d302267653add61fbc5054c1f3ab193a10ab7529fbcda74be6cdff70e"][..],
        ),
        (&MINIMAL_FIXTURE[44..], &[EXPECTED_DIGEST][..]),
    ] {
        assert_eq!(digests(ThreadCount::from(1usize), fx), exp);
    }

    assert_eq!(
        digests(
            ThreadCount::from(1usize),
            valid_ivf!("syn-output-ci-2frame-64x64.ivf")
        )
        .len(),
        2
    );
    for input in [
        minimal_fixture_with_timebase(0, 30),
        minimal_fixture_with_timebase(1, 0),
    ] {
        assert_eq!(
            digests(ThreadCount::from(1usize), &input),
            [EXPECTED_DIGEST]
        );
    }
    let ctx = context(ThreadCount::Auto);
    let rep = ctx
        .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::default(), picture_digest)
        .unwrap();
    assert_eq!(rep.threads, ctx.threads());
    for threads in [
        ThreadCount::from(1usize),
        ThreadCount::Auto,
        ThreadCount::from(2usize),
    ] {
        assert_eq!(digests(threads, MINIMAL_FIXTURE), [EXPECTED_DIGEST]);
        assert!(digests(threads, &empty_avmenc_ivf()).is_empty());
    }
}

#[test]
fn multithreaded_and_random_access_fixtures_match_oracles() {
    for (fx, threads, exp) in [
        (
            valid_ivf!("syn-lossless-fsc-palette-64x64.ivf"),
            &[1usize, 8][..],
            &["f4bdff99de4a459564974b6a63a57490cac3d79fbaa48d36a1389075080d76cf"][..],
        ),
        (
            valid_ivf!("syn-tip-seg-skip-globalmv-64x64.ivf"),
            &[1, 8][..],
            &[
                "d75fb0dc176ee2015cf68eac7e2ad7521ea37dc49a2e0eb6d7bd09982db0ffa4",
                "7f38da1c7b7915ead73521a22e8dc3549fc217ea9a61a410edee6d3e7ecd04b7",
                "d077470f012bc5eb32d6762f1b4204e8dcf86ef56624a6c6102b14e878c4b38d",
            ][..],
        ),
        (
            valid_ivf!("syn-bridge-sb128-temporal-mv-128x128.ivf"),
            &[1, 2, 8][..],
            &[
                "bc7e0c9933128a907f38f529f0076d7b574db8923fdcdf8e4fe5cd8d19a7b73a",
                "faf3584b8d5183416a305a7fc4ea40cb3cd3e658ae212afea49d58ef25dc2da1",
                "5709f49c1e89af75ce14279df21b8fe631a1e1c4e18567a8eeef316890747d12",
                "faf3584b8d5183416a305a7fc4ea40cb3cd3e658ae212afea49d58ef25dc2da1",
                "a40ae1d8e4b44350fd7495265730ac513f0f1768d9f6ee2a7fdf8ad6af578a44",
            ][..],
        ),
        (
            valid_ivf!("syn-gdf-per-block-intra-128x128-q120.ivf"),
            &[1, 2, 4, 10][..],
            &["13af253aff07dbbdcd9cd9e904597376e5cdca89e4be02d6900419ad9dbaf599"][..],
        ),
        (
            valid_ivf!("syn-4tile-gdf-intra-128x128-q120.ivf"),
            &[1, 2, 4, 10][..],
            &["3d74979b2e766b285c535c6ff68078b8175f8b835d6f8a4380f215cc19874107"][..],
        ),
        (
            valid_ivf!("syn-reduced-txpart-d135-intra-64x64-q160.ivf"),
            &[1, 8][..],
            &["608619fe3b10c3464841b2269baa417c29d48d7e4793ca38913a68c107caa0a9"][..],
        ),
        (
            valid_ivf!("syn-2frame-reduced-txpart-inter-64x64-q160.ivf"),
            &[1, 8][..],
            &[
                "5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1",
                "a9737f02c3d0b7cbd208527ad35b750d0866f8c6c6a8c1d1b17d6ea63f2b6355",
            ][..],
        ),
    ] {
        for &t in threads {
            assert_eq!(digests(ThreadCount::from(t), fx), exp, "threads={t}");
        }
    }

    let refscale = valid_ivf!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf");
    for t in [1usize, 4] {
        let rep = context(ThreadCount::from(t))
            .decode_frame_report_bytes(refscale, DecodeOptions::default(), picture_digest)
            .unwrap();
        assert_eq!(
            rep.frames
                .iter()
                .map(|f| (
                    f.visible_luma_width,
                    f.visible_luma_height,
                    f.chroma_width,
                    f.chroma_height,
                    f.value.as_str(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    64,
                    64,
                    Some(32),
                    Some(32),
                    "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
                ),
                (
                    51,
                    51,
                    Some(26),
                    Some(26),
                    "eb2d49b9f7ab4b0d1ab105fd8fb3cfabea4ef49d27afcfb4a0761c604527e300",
                ),
            ]
        );
    }

    for (name, fx, exp) in [
        (
            "olk-leading",
            valid_ivf!("syn-frame-olk-leading-64x64.ivf"),
            &["7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab"][..],
        ),
        (
            "olk-fwdkf-same-tu",
            valid_ivf!("syn-olk-fwdkf-same-tu-64x64-q160.ivf"),
            &[
                "f8a9692d07d1f6f9711bc661a9b2a0d63b47b520e7b9366fb27ab127cc2fcb5a",
                "ae1a987bfc609ba9cb699c89b1e2facd446a8a4ab59be567185920c565fb1be1",
                "4e54da1b51c6b0df758c80e5178444faf9bea5543e3c5b99291ec542256c6473",
                "b5f1d6adb7a1c606f84b6946636c3de7292397056c387319c6e12f0d55a82860",
                "fc941ba33f12d006ed9654e8c479baa539ee89a102ef296a65da888204869f10",
                "2037c7801f61edda9b805b71e95e0af1971c0d25f8d2d339d2c2e3d215a5b283",
                "da65f3972ee762de9b20a6252a3795828ed7bc2c470e43948a441edb1881bb7a",
            ][..],
        ),
        (
            "sef-families",
            valid_ivf!("syn-frame-sef-families-64x64.ivf"),
            &["28a9c7060cb79bf8f4255a943cf6c1dfeacf398f05f4ba6da9de0f698d68f793"][..],
        ),
        (
            "tip-families",
            valid_ivf!("syn-frame-tip-families-64x64.ivf"),
            &[
                "28a9c7060cb79bf8f4255a943cf6c1dfeacf398f05f4ba6da9de0f698d68f793",
                "d3d55e8f2d10b3f778884bbdb39fe1fb0a8c0abf02cf80b55af308cc0558aef9",
                "4b022e92f03609965450d9db8c938ba78600f2ba8dc5e45e20f52bc6eb94802d",
            ][..],
        ),
    ] {
        let cut = ivf_without_first_record(fx);
        for t in [1usize, 2] {
            assert_eq!(digests(ThreadCount::from(t), &cut), exp, "{name} t={t}");
        }
    }
}

#[test]
fn malformed_truncated_and_mutated_inputs_fail_closed() {
    assert!(matches!(
        context(ThreadCount::from(1usize)).decode_frame_report_bytes(
            &[0x01, 0x14, 0x05, 0x10],
            DecodeOptions::default(),
            picture_digest,
        ),
        Err(DecodeError::MalformedSource { issue })
            if issue.kind() == DecodeSourceIssueKind::AnnexBParseError
                && issue.offset() == Some(ByteOffset::new(3))
    ));
    let empty = empty_avmenc_ivf();
    for (fx, threads) in [
        (&empty[..], &[1usize][..]),
        (
            valid_ivf!("syn-gdf-per-block-intra-128x128-q120.ivf"),
            &[1][..],
        ),
        (valid_ivf!("syn-4tile-gdf-intra-128x128-q120.ivf"), &[1][..]),
        (valid_ivf!("syn-2frame-inter-444-64x64-q128.ivf"), &[1][..]),
        (
            valid_ivf!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf"),
            &[1][..],
        ),
        (valid_ivf!("syn-txpart-d135-intra-64x64-q100.ivf"), &[1][..]),
        (
            valid_ivf!("syn-rect-chroma-chunks-444-intra-128x64-q80.ivf"),
            &[1][..],
        ),
        (
            valid_ivf!("syn-reduced-txpart-d135-intra-64x64-q160.ivf"),
            &[1, 8][..],
        ),
        (
            valid_ivf!("syn-2frame-reduced-txpart-inter-64x64-q160.ivf"),
            &[1, 8][..],
        ),
    ] {
        let trunc = &fx[..fx.len() - 1];
        for &t in threads {
            assert!(matches!(
                context(ThreadCount::from(t)).decode_frame_report_bytes(
                    trunc,
                    DecodeOptions::default(),
                    picture_digest,
                ),
                Err(DecodeError::MalformedSource { .. })
            ));
        }
    }

    let compound = valid_ivf!("syn-3frame-compound-average-64x64.ivf");
    for (fx, off, val) in [
        (
            MINIMAL_FIXTURE,
            MINIMAL_FIXTURE.len() - 1,
            MINIMAL_FIXTURE[MINIMAL_FIXTURE.len() - 1] ^ 1,
        ),
        (MINIMAL_FIXTURE, MINIMAL_FIXTURE.len() - 2, 0xFF),
        (
            compound,
            compound.len() - 1,
            compound[compound.len() - 1] ^ 1,
        ),
    ] {
        let mut bytes = fx.to_vec();
        bytes[off] = val;
        let mut expected = None;
        for (threads, delay) in [
            (1usize, FrameDelay::Fixed(NonZeroUsize::MIN)),
            (8, FrameDelay::Auto),
        ] {
            let err = DecodeContext::new(
                DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(delay),
            )
            .unwrap()
            .decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
            .unwrap_err();
            let DecodeError::MalformedSource { issue } = err else {
                panic!("unexpected error: {err}");
            };
            assert_eq!(
                (issue.kind(), issue.spec_section()),
                (DecodeSourceIssueKind::TilePayloadParseError, Some("8.2.4"))
            );
            assert!(issue.offset().is_some());
            let actual = (issue.offset(), issue.message().to_owned());
            if let Some(exp) = &expected {
                assert_eq!(&actual, exp);
            } else {
                expected = Some(actual);
            }
        }
    }

    let ctx = context(ThreadCount::from(1usize));
    for off in (MINIMAL_FIXTURE.len() - 2)..MINIMAL_FIXTURE.len() {
        for val in u8::MIN..=u8::MAX {
            let mut bytes = MINIMAL_FIXTURE.to_vec();
            let orig = bytes[off];
            bytes[off] = val;
            if let Ok(mut rep) =
                ctx.decode_frame_report_bytes(&bytes, DecodeOptions::default(), picture_digest)
            {
                assert_eq!(rep.frames.len(), 1);
                let d = rep.frames.remove(0).value;
                assert!(d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
                if val == orig {
                    assert_eq!(d, EXPECTED_DIGEST);
                }
            }
        }
    }
}

#[test]
fn limits_reference_store_bounds_and_mt_order_hint_wrap_parity() {
    for (limits, name) in [
        (
            DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::Max(0)),
            DecodeLimitName::MaxOutputFrames,
        ),
        (
            DecodeLimits::default().with_max_tile_partition_steps(DecodeLimitThreshold::Max(0)),
            DecodeLimitName::MaxTilePartitionSteps,
        ),
    ] {
        let err = context(ThreadCount::from(1usize))
            .decode_frame_report_bytes(MINIMAL_FIXTURE, DecodeOptions::new(limits), picture_digest)
            .unwrap_err();
        assert!(matches!(err, DecodeError::Limit { source } if source.name() == name));
    }

    let wrap = valid_ivf!("syn-orderhint-wrap-64x64.ivf");
    let one = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            wrap,
            DecodeOptions::default().with_output_frame_limit(NonZeroU64::new(1)),
            picture_digest,
        )
        .unwrap();
    assert_eq!(
        (one.frames.len(), one.frames[0].value.as_str()),
        (
            1,
            "548b1f0574d2f692141da2f326aa5d94fb8af45d9f6af7f3ccec9e0326e3e4b6"
        )
    );

    let err = context(ThreadCount::from(1usize))
        .decode_frame_report_bytes(
            wrap,
            DecodeOptions::new(
                DecodeLimits::default()
                    .with_max_reference_store_bytes(DecodeLimitThreshold::Max(110_591)),
            ),
            picture_digest,
        )
        .unwrap_err();
    let DecodeError::Limit { source } = err else {
        panic!("expected limit error: {err}")
    };
    let chk = source.check().unwrap();
    assert_eq!(
        (source.name(), chk.actual(), chk.threshold()),
        (
            DecodeLimitName::MaxReferenceStoreBytes,
            110_592,
            DecodeLimitThreshold::Max(110_591)
        )
    );

    let capped = DecodeOptions::new(
        DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(110_592)),
    );
    let depth_one = FrameDelay::Fixed(NonZeroUsize::MIN);
    for delay in [depth_one, FrameDelay::from(4usize), FrameDelay::Auto] {
        let rep = DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(1usize)).with_frame_delay(delay),
        )
        .unwrap()
        .decode_frame_report_bytes(wrap, capped, picture_digest)
        .unwrap();
        assert_eq!(
            (rep.frames.len(), rep.frames[119].value.as_str()),
            (
                121,
                "c6e91fa41a421a666ea3846bef406127d88c253b3d800a89bacabfd7ab0e4437"
            )
        );
    }

    let run = |threads: usize, delay: FrameDelay| {
        DecodeContext::new(
            DecodeRuntimeConfig::new(ThreadCount::from(threads)).with_frame_delay(delay),
        )
        .unwrap()
        .decode_frame_report_bytes(wrap, DecodeOptions::default(), picture_digest)
        .unwrap()
    };
    let canon: Vec<String> = run(1, depth_one)
        .frames
        .into_iter()
        .map(|f| f.value)
        .collect();
    assert_eq!(canon.len(), 121);
    for threads in [1usize, 2, 3, 4, 8, 10] {
        for delay in [
            depth_one,
            FrameDelay::from(2usize),
            FrameDelay::from(4usize),
            FrameDelay::Auto,
        ] {
            let rep = run(threads, delay);
            assert!(rep.frames.iter().map(|f| f.output_index).eq(0..121));
            assert_eq!(
                rep.frames.into_iter().map(|f| f.value).collect::<Vec<_>>(),
                canon,
                "threads {threads}, frame delay {delay}"
            );
        }
    }
}
