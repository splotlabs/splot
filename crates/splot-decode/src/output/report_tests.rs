// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::num::NonZeroU64;

use splot_core::span::ByteOffset;
use splot_parallel::{FrameDelay, ThreadCount as Tc};
use splot_recon::PixelFormat;

use super::*;
use crate::test_support::sha256::picture_digest;
use crate::test_support::{MINIMAL_FIXTURE, empty_avmenc_ivf, minimal_fixture_with_timebase as tb};
use crate::{
    DecodeContext, DecodeError as E, DecodeLimitName as LimN, DecodeLimitThreshold as LimT,
    DecodeLimits, DecodeOptions as Opt, DecodeRuntimeConfig, DecodeSourceIssueKind as IssueK,
};

macro_rules! ivf {
    ($n:literal) => {
        include_bytes!(concat!("../../../../tests/conformance/vectors/valid/", $n)).as_slice()
    };
}
macro_rules! chk1 {
    ($n:literal => $($h:expr),+ $(,)?) => { assert_eq!(digests(Tc::from(1usize), ivf!($n)), [$($h),+]); };
}
macro_rules! chk_mt {
    ($n:literal, $ts:expr => $($h:expr),+ $(,)?) => {
        for &t in $ts { assert_eq!(digests(Tc::from(t), ivf!($n)), [$($h),+], "t={t}"); }
    };
}
macro_rules! chk_ra {
    ($n:literal => $($h:expr),+ $(,)?) => {
        let cut = cut_first_ivf(ivf!($n));
        for t in [1usize, 2] { assert_eq!(digests(Tc::from(t), &cut), [$($h),+]); }
    };
}
macro_rules! chk_fmt {
    ($n:literal => $fmt:expr, $bd:expr, $ch:expr; $($h:expr),+) => {
        check_fmt(ivf!($n), $fmt, $bd, $ch, &[$($h),+]);
    };
}

const EXP_SHA: &str = "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af";

fn ctx(t: Tc) -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(t)).unwrap()
}
fn ctx_d(t: usize, d: FrameDelay) -> DecodeContext {
    let cfg = DecodeRuntimeConfig::new(Tc::from(t)).with_frame_delay(d);
    DecodeContext::new(cfg).unwrap()
}
fn rep_res(t: Tc, b: &[u8], opts: &Opt) -> Result<DecodeFrameReport<String>> {
    ctx(t).decode_frame_report_bytes(b, *opts, picture_digest)
}
fn rep(t: Tc, b: &[u8], opts: &Opt) -> DecodeFrameReport<String> {
    rep_res(t, b, opts).unwrap()
}
fn digests(t: Tc, b: &[u8]) -> Vec<String> {
    rep(t, b, &Opt::DEFAULT)
        .frames
        .into_iter()
        .map(|f| f.value)
        .collect()
}
fn cut_first_ivf(ivf: &[u8]) -> Vec<u8> {
    let sz = u32::from_le_bytes(ivf[32..36].try_into().unwrap()) as usize;
    let cnt = u32::from_le_bytes(ivf[24..28].try_into().unwrap());
    [
        &ivf[..24],
        &(cnt - 1).to_le_bytes(),
        &ivf[28..32],
        &ivf[44 + sz..],
    ]
    .concat()
}
fn check_fmt(fx: &[u8], fmt: PixelFormat, bd: u8, ch: Option<(u32, u32)>, exp: &[&str]) {
    let r = rep(Tc::from(1usize), fx, &Opt::DEFAULT);
    assert_eq!(r.frames.len(), exp.len());
    for (fr, &h) in r.frames.iter().zip(exp) {
        assert_eq!((fr.pixel_format, fr.bit_depth), (fmt, bd));
        assert_eq!(
            (fr.chroma_width.zip(fr.chroma_height), fr.value.as_str()),
            (ch, h)
        );
    }
}

#[test]
fn fixtures_decode_to_expected_metadata_and_reference_hashes() {
    let t1 = Tc::from(1usize);
    let rep0 = rep(t1, MINIMAL_FIXTURE, &Opt::DEFAULT);
    let fr0 = &rep0.frames[0];
    assert_eq!(
        (rep0.threads.get(), rep0.frames.len(), fr0.output_index),
        (1, 1, 0)
    );
    assert_eq!(
        (fr0.bit_depth, fr0.pixel_format, fr0.value.as_str()),
        (8, PixelFormat::Yuv420, EXP_SHA)
    );
    assert_eq!((fr0.visible_luma_width, fr0.visible_luma_height), (64, 64));
    assert_eq!((fr0.chroma_width, fr0.chroma_height), (Some(32), Some(32)));

    let crop = &rep(t1, ivf!("syn-crop-intra-64x64-q80.ivf"), &Opt::DEFAULT).frames[0];
    assert_eq!((crop.visible_luma_left, crop.visible_luma_top), (2, 2));
    assert_eq!(
        (crop.visible_luma_width, crop.visible_luma_height),
        (60, 60)
    );
    assert_eq!((crop.chroma_left, crop.chroma_top), (Some(1), Some(1)));
    assert_eq!(
        (crop.chroma_width, crop.chroma_height),
        (Some(30), Some(30))
    );
    assert_eq!(
        crop.value,
        "db63b846c386f8b66acb6f4750abd436a4c2e5b9cbe63166d1c93f1fcc4e20b9"
    );

    let mono = &rep(t1, ivf!("syn-mono-intra-64x64.ivf"), &Opt::DEFAULT).frames[0];
    assert_eq!(
        (mono.visible_luma_width, mono.visible_luma_height),
        (64, 64)
    );
    assert_eq!(
        (mono.chroma_width, mono.chroma_height, mono.pixel_format),
        (None, None, PixelFormat::Monochrome)
    );
    assert_eq!(
        mono.value,
        "2caad75a3f9a729187deee66d839eacf3a4705e62221cbdd6ece96c022334b6b"
    );

    let h444 = "0a4ca451c7bf5d983e30b01f2d003aa3ba6f29281247fa1c924a1e60ab162fb8";
    chk_fmt!("syn-2frame-inter-444-64x64-q128.ivf" => PixelFormat::Yuv444, 8, Some((64, 64)); h444, h444);
    chk_fmt!("syn-rect-chroma-chunks-444-intra-128x64-q80.ivf" => PixelFormat::Yuv444, 8, Some((128, 64)); "7cbec0da6486a3ef302af168bcd58cdf5658acef05ffbfb64dbb14b068e6e3a6");
    chk_fmt!("syn-d45-follow-intra-64x64-10bit-q128.ivf" => PixelFormat::Yuv420, 10, Some((32, 32)); "176168529b5970cafe650525f68cdd34df4a9bd9cca1e784005248ec71aa7ed7");
    chk_fmt!("syn-d45-mono-intra-64x64-10bit-q128.ivf" => PixelFormat::Monochrome, 10, None; "2efc7a2cdb39694755fb06ff31e70bc06b5711e26196d5a756daad43e546d6cc");

    let eff = "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53";
    let b0 = "6305864e33464444002180e560bbdef88ecf5fe09561a208e9f25c4163bcdf88";
    let bi1 = "e9b6e28090e18cc9f997c1789406127a2dbbe624d8a6753c050e9db7391f12f3";
    let bi2 = "ee0772839c33f4c80e5de8e303fcb3946eb1fb1941c20343aa5425a780e22e32";
    chk1!("syn-output-mfh-64x64.ivf" => eff);
    chk1!("syn-output-brt-64x64.ivf" => eff);
    chk1!("syn-output-metadata-group-64x64.ivf" => eff);
    chk1!("syn-output-metadata-short-prefix-suffix-64x64.ivf" => eff);
    chk1!("syn-output-user-qm-64x64.ivf" => "0f43b4de99455e2cc4d1444290bdb07240f92f2a505211351ee0e3cb70826d86");
    chk1!("syn-standalone-olk-64x64.ivf" => "7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab");
    chk1!("syn-bridge-celu-64x64.ivf" => "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5", "66eba64a8824334395164d4db56990daa9f1928bbbb8959bc76107dd7f3cc6e8");
    chk1!("syn-bridge-scaled-box-64x64.ivf" => b0, "d8e966fdea08175cd96050fac10cabf76c42ccb1ba9b39e1f389283641500f65");
    chk1!("syn-bridge-single-picture-32x32.ivf" => b0, "103a6bbd35c54def7f63a723a2a90f502763778f6e0d25603a02eac274bf8a3a");
    chk1!("syn-bridge-large-320x200.ivf" => "43f8690b9f735de1c4fdd2051c93a66025d9b294f4baf675f253b354f3916957", "a0d41713ce27d46c159257262f4fd19ae5937bbecb7a8a97ba70c1515b421ac0");
    chk1!("syn-bru-inactive-large-320x200.ivf" => "fb4c380803957ec78eca747cbee7b4eff78d6b9121a420b40ab521c7a32e0eb2", bi1, bi2, bi1, bi2, bi1);
    chk1!("syn-txpart-d135-intra-64x64-q100.ivf" => "5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1");
    chk1!("syn-rect-noedge-d113follow-chroma-64x64-q7.ivf" => "f831430d302267653add61fbc5054c1f3ab193a10ab7529fbcda74be6cdff70e");
    assert_eq!(digests(t1, &MINIMAL_FIXTURE[44..]), [EXP_SHA]);
    assert_eq!(digests(t1, ivf!("syn-output-ci-2frame-64x64.ivf")).len(), 2);
    for inp in [tb(0, 30), tb(1, 0)] {
        assert_eq!(digests(t1, &inp), [EXP_SHA]);
    }
    let auto = ctx(Tc::Auto);
    let ar = auto
        .decode_frame_report_bytes(MINIMAL_FIXTURE, Opt::DEFAULT, picture_digest)
        .unwrap();
    assert_eq!(ar.threads, auto.threads());
    for tc in [t1, Tc::Auto, Tc::from(2usize)] {
        assert_eq!(digests(tc, MINIMAL_FIXTURE), [EXP_SHA]);
        assert!(digests(tc, &empty_avmenc_ivf()).is_empty());
    }
}

#[test]
fn multithreaded_and_random_access_fixtures_match_oracles() {
    let br1 = "faf3584b8d5183416a305a7fc4ea40cb3cd3e658ae212afea49d58ef25dc2da1";
    chk_mt!("syn-lossless-fsc-palette-64x64.ivf", &[1, 8] => "f4bdff99de4a459564974b6a63a57490cac3d79fbaa48d36a1389075080d76cf");
    chk_mt!("syn-tip-seg-skip-globalmv-64x64.ivf", &[1, 8] => "d75fb0dc176ee2015cf68eac7e2ad7521ea37dc49a2e0eb6d7bd09982db0ffa4", "7f38da1c7b7915ead73521a22e8dc3549fc217ea9a61a410edee6d3e7ecd04b7", "d077470f012bc5eb32d6762f1b4204e8dcf86ef56624a6c6102b14e878c4b38d");
    chk_mt!("syn-bridge-sb128-temporal-mv-128x128.ivf", &[1, 2, 8] => "bc7e0c9933128a907f38f529f0076d7b574db8923fdcdf8e4fe5cd8d19a7b73a", br1, "5709f49c1e89af75ce14279df21b8fe631a1e1c4e18567a8eeef316890747d12", br1, "a40ae1d8e4b44350fd7495265730ac513f0f1768d9f6ee2a7fdf8ad6af578a44");
    chk_mt!("syn-gdf-per-block-intra-128x128-q120.ivf", &[1, 2, 4, 10] => "13af253aff07dbbdcd9cd9e904597376e5cdca89e4be02d6900419ad9dbaf599");
    chk_mt!("syn-4tile-gdf-intra-128x128-q120.ivf", &[1, 2, 4, 10] => "3d74979b2e766b285c535c6ff68078b8175f8b835d6f8a4380f215cc19874107");
    chk_mt!("syn-reduced-txpart-d135-intra-64x64-q160.ivf", &[1, 8] => "608619fe3b10c3464841b2269baa417c29d48d7e4793ca38913a68c107caa0a9");
    chk_mt!("syn-2frame-reduced-txpart-inter-64x64-q160.ivf", &[1, 8] => "5fffbdc79140da104a1721ed649130f0a2409fadeeb58632cdba54a1add778a1", "a9737f02c3d0b7cbd208527ad35b750d0866f8c6c6a8c1d1b17d6ea63f2b6355");

    let rs = ivf!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf");
    for t in [1usize, 4] {
        let r = rep(Tc::from(t), rs, &Opt::DEFAULT);
        let (f0, f1) = (&r.frames[0], &r.frames[1]);
        assert_eq!(
            (
                f0.visible_luma_width,
                f0.visible_luma_height,
                f0.chroma_width,
                f0.chroma_height
            ),
            (64, 64, Some(32), Some(32))
        );
        assert_eq!(
            f0.value,
            "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979"
        );
        assert_eq!(
            (
                f1.visible_luma_width,
                f1.visible_luma_height,
                f1.chroma_width,
                f1.chroma_height
            ),
            (51, 51, Some(26), Some(26))
        );
        assert_eq!(
            f1.value,
            "eb2d49b9f7ab4b0d1ab105fd8fb3cfabea4ef49d27afcfb4a0761c604527e300"
        );
    }

    let sef0 = "28a9c7060cb79bf8f4255a943cf6c1dfeacf398f05f4ba6da9de0f698d68f793";
    chk_ra!("syn-frame-olk-leading-64x64.ivf" => "7ccdd8e95f70849d93650136562854419f79379ab897edca10fba785a61d46ab");
    chk_ra!("syn-olk-fwdkf-same-tu-64x64-q160.ivf" => "f8a9692d07d1f6f9711bc661a9b2a0d63b47b520e7b9366fb27ab127cc2fcb5a", "ae1a987bfc609ba9cb699c89b1e2facd446a8a4ab59be567185920c565fb1be1", "4e54da1b51c6b0df758c80e5178444faf9bea5543e3c5b99291ec542256c6473", "b5f1d6adb7a1c606f84b6946636c3de7292397056c387319c6e12f0d55a82860", "fc941ba33f12d006ed9654e8c479baa539ee89a102ef296a65da888204869f10", "2037c7801f61edda9b805b71e95e0af1971c0d25f8d2d339d2c2e3d215a5b283", "da65f3972ee762de9b20a6252a3795828ed7bc2c470e43948a441edb1881bb7a");
    chk_ra!("syn-frame-sef-families-64x64.ivf" => sef0);
    chk_ra!("syn-frame-tip-families-64x64.ivf" => sef0, "d3d55e8f2d10b3f778884bbdb39fe1fb0a8c0abf02cf80b55af308cc0558aef9", "4b022e92f03609965450d9db8c938ba78600f2ba8dc5e45e20f52bc6eb94802d");
}

#[test]
fn malformed_truncated_and_mutated_inputs_fail_closed() {
    let t1 = Tc::from(1usize);
    let err = rep_res(t1, &[1, 0x14, 5, 0x10], &Opt::DEFAULT).unwrap_err();
    assert!(
        matches!(err, E::MalformedSource { issue } if issue.kind() == IssueK::AnnexBParseError && issue.offset() == Some(ByteOffset::new(3)))
    );

    let empty = empty_avmenc_ivf();
    let trunc_cases: [(&[u8], &[usize]); 9] = [
        (&empty, &[1]),
        (ivf!("syn-gdf-per-block-intra-128x128-q120.ivf"), &[1]),
        (ivf!("syn-4tile-gdf-intra-128x128-q120.ivf"), &[1]),
        (ivf!("syn-2frame-inter-444-64x64-q128.ivf"), &[1]),
        (ivf!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf"), &[1]),
        (ivf!("syn-txpart-d135-intra-64x64-q100.ivf"), &[1]),
        (
            ivf!("syn-rect-chroma-chunks-444-intra-128x64-q80.ivf"),
            &[1],
        ),
        (
            ivf!("syn-reduced-txpart-d135-intra-64x64-q160.ivf"),
            &[1, 8],
        ),
        (
            ivf!("syn-2frame-reduced-txpart-inter-64x64-q160.ivf"),
            &[1, 8],
        ),
    ];
    for (fx, ts) in trunc_cases {
        for &tc in ts {
            assert!(matches!(
                rep_res(Tc::from(tc), &fx[..fx.len() - 1], &Opt::DEFAULT),
                Err(E::MalformedSource { .. })
            ));
        }
    }

    let (comp, ml) = (
        ivf!("syn-3frame-compound-average-64x64.ivf"),
        MINIMAL_FIXTURE.len(),
    );
    for (fx, off, val) in [
        (MINIMAL_FIXTURE, ml - 1, MINIMAL_FIXTURE[ml - 1] ^ 1),
        (MINIMAL_FIXTURE, ml - 2, 0xFF),
        (comp, comp.len() - 1, comp[comp.len() - 1] ^ 1),
    ] {
        let mut bytes = fx.to_vec();
        bytes[off] = val;
        let mut exp = None;
        for (tc, delay) in [
            (1usize, FrameDelay::Fixed(NonZeroUsize::MIN)),
            (8, FrameDelay::Auto),
        ] {
            let res =
                ctx_d(tc, delay).decode_frame_report_bytes(&bytes, Opt::DEFAULT, picture_digest);
            let E::MalformedSource { issue } = res.unwrap_err() else {
                unreachable!()
            };
            assert_eq!(
                (issue.kind(), issue.spec_section()),
                (IssueK::TilePayloadParseError, Some("8.2.4"))
            );
            assert!(issue.offset().is_some());
            let act = (issue.offset(), issue.message().to_owned());
            if let Some(prev) = &exp {
                assert_eq!(&act, prev);
            } else {
                exp = Some(act);
            }
        }
    }

    let c1 = ctx(t1);
    for off in (ml - 2)..ml {
        for val in u8::MIN..=u8::MAX {
            let mut buf = MINIMAL_FIXTURE.to_vec();
            let orig = buf[off];
            buf[off] = val;
            if let Ok(mut rep0) = c1.decode_frame_report_bytes(&buf, Opt::DEFAULT, picture_digest) {
                assert_eq!(rep0.frames.len(), 1);
                let dig = rep0.frames.remove(0).value;
                assert!(dig.len() == 64 && dig.bytes().all(|x| x.is_ascii_hexdigit()));
                assert!(val != orig || dig == EXP_SHA);
            }
        }
    }
}

#[test]
fn limits_reference_store_bounds_and_mt_order_hint_wrap_parity() {
    let t1 = Tc::from(1usize);
    for (lim, name) in [
        (
            DecodeLimits::default().with_max_output_frames(LimT::Max(0)),
            LimN::MaxOutputFrames,
        ),
        (
            DecodeLimits::default().with_max_tile_partition_steps(LimT::Max(0)),
            LimN::MaxTilePartitionSteps,
        ),
    ] {
        let res = rep_res(t1, MINIMAL_FIXTURE, &Opt::new(lim));
        assert!(matches!(res, Err(E::Limit { source }) if source.name() == name));
    }

    let wrap = ivf!("syn-orderhint-wrap-64x64.ivf");
    let one = rep(
        t1,
        wrap,
        &Opt::DEFAULT.with_output_frame_limit(NonZeroU64::new(1)),
    );
    assert_eq!(one.frames.len(), 1);
    assert_eq!(
        one.frames[0].value,
        "548b1f0574d2f692141da2f326aa5d94fb8af45d9f6af7f3ccec9e0326e3e4b6"
    );

    let lim_ref =
        |b| Opt::new(DecodeLimits::default().with_max_reference_store_bytes(LimT::Max(b)));
    let E::Limit { source } = rep_res(t1, wrap, &lim_ref(110_591)).unwrap_err() else {
        unreachable!()
    };
    let chk = source.check().unwrap();
    assert_eq!(
        (source.name(), chk.actual(), chk.threshold()),
        (LimN::MaxReferenceStoreBytes, 110_592, LimT::Max(110_591))
    );

    let d1 = FrameDelay::Fixed(NonZeroUsize::MIN);
    for d in [d1, FrameDelay::from(4usize), FrameDelay::Auto] {
        let r = ctx_d(1, d)
            .decode_frame_report_bytes(wrap, lim_ref(110_592), picture_digest)
            .unwrap();
        assert_eq!(r.frames.len(), 121);
        assert_eq!(
            r.frames[119].value,
            "c6e91fa41a421a666ea3846bef406127d88c253b3d800a89bacabfd7ab0e4437"
        );
    }

    let run = |t, d| {
        ctx_d(t, d)
            .decode_frame_report_bytes(wrap, Opt::DEFAULT, picture_digest)
            .unwrap()
    };
    let canon: Vec<String> = run(1, d1).frames.into_iter().map(|f| f.value).collect();
    assert_eq!(canon.len(), 121);
    for t in [1usize, 2, 3, 4, 8, 10] {
        for d in [
            d1,
            FrameDelay::from(2usize),
            FrameDelay::from(4usize),
            FrameDelay::Auto,
        ] {
            let r = run(t, d);
            assert!(r.frames.iter().map(|f| f.output_index).eq(0..121));
            let got: Vec<_> = r.frames.into_iter().map(|f| f.value).collect();
            assert_eq!(got, canon);
        }
    }
}
