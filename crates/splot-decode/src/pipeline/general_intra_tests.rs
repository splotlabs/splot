// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! General intra decode tests for the minimal-tier.

use splot_recon::{BitDepth, PixelFormat, PlaneSize, ReconSample, SharedFrame};
use std::{collections::BTreeSet, fmt::Debug};

use super::*;
use crate::test_support::{frame_digest as frame_hash, packed};

macro_rules! vec_bytes {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/valid/",
            $name
        ))
    };
}

fn decode_fixture(fixture: &[u8]) -> PipelineDecodedFrame {
    decode_frame_from_plan(fixture, &DecodeOptions::default()).expect("decode")
}

pub(super) fn decode_eight(fixture: &[u8]) -> SharedFrame<u8> {
    let PipelineDecodedFrame::Eight(frame) = decode_fixture(fixture) else {
        panic!("fixture decoded as 10-bit");
    };
    frame
}

fn decode_ten(fixture: &[u8]) -> SharedFrame<u16> {
    let PipelineDecodedFrame::Ten(frame) = decode_fixture(fixture) else {
        panic!("fixture decoded as 8-bit");
    };
    frame
}

pub(super) fn assert_yuv420_frame<T: ReconSample>(
    frame: &DecodedFrame<T>,
    bit_depth: BitDepth,
    width: usize,
    height: usize,
) {
    assert_eq!(frame.bit_depth(), bit_depth);
    assert_eq!(frame.pixel_format(), PixelFormat::Yuv420);
    assert_eq!(
        frame.y().visible_size(),
        PlaneSize::new(width, height).unwrap()
    );
}

pub(super) fn assert_chroma_size<T: ReconSample>(
    frame: &DecodedFrame<T>,
    width: usize,
    height: usize,
) {
    let size = PlaneSize::new(width, height).unwrap();
    assert_eq!(frame.u().unwrap().visible_size(), size);
    assert_eq!(frame.v().unwrap().visible_size(), size);
}

pub(super) fn assert_hash<T: ReconSample>(frame: &DecodedFrame<T>, expected: &str) {
    assert_eq!(frame_hash(frame), expected);
}

pub(super) fn assert_eight_bit_oracle(
    fixture: &[u8],
    frame_size: (usize, usize),
    chroma_size: (usize, usize),
    expected_hash: &str,
) {
    let frame = decode_eight(fixture);
    assert_yuv420_frame(&frame, BitDepth::Eight, frame_size.0, frame_size.1);
    assert_chroma_size(&frame, chroma_size.0, chroma_size.1);
    assert_hash(&frame, expected_hash);
}

fn assert_all_eq<T: Copy + Debug + PartialEq>(samples: &[T], expected: T, label: &str) {
    assert!(
        samples.iter().all(|&s| s == expected),
        "{label} expected {expected:?}; first samples: {:?}",
        &samples[..samples.len().min(8)]
    );
}

fn assert_chroma_eq<T: Copy + Debug + PartialEq + ReconSample>(
    frame: &DecodedFrame<T>,
    u: T,
    v: T,
) {
    assert_all_eq(&packed(frame.u().unwrap()), u, "U");
    assert_all_eq(&packed(frame.v().unwrap()), v, "V");
}

fn distinct<T: Ord>(samples: &[T]) -> usize {
    samples.iter().collect::<BTreeSet<_>>().len()
}

pub(super) fn assert_lossless_directional_luma_oracle(
    fixture: &[u8],
    expected_len: usize,
    width: usize,
    height: usize,
    cw: usize,
    ch: usize,
    expected_hash: &str,
) {
    assert_eq!(fixture.len(), expected_len);
    let frame = decode_eight(fixture);
    assert_yuv420_frame(&frame, BitDepth::Eight, width, height);
    assert_chroma_size(&frame, cw, ch);
    assert_eq!(distinct(&packed(frame.y())), 3);
    assert_chroma_eq(&frame, 128, 128);
    assert_hash(&frame, expected_hash);
}

pub(super) fn assert_lossless_explicit_chroma_oracle(
    fixture: &[u8],
    expected_len: usize,
    frame_size: (usize, usize),
    chroma_size: (usize, usize),
    label: &str,
    expected_hash: &str,
) {
    assert_eq!(fixture.len(), expected_len);
    let frame = decode_eight(fixture);
    assert_yuv420_frame(&frame, BitDepth::Eight, frame_size.0, frame_size.1);
    assert_chroma_size(&frame, chroma_size.0, chroma_size.1);
    assert_all_eq(&packed(frame.y()), 128, label);
    assert!(distinct(&packed(frame.u().unwrap())) > 4, "{label} U");
    assert!(distinct(&packed(frame.v().unwrap())) > 4, "{label} V");
    assert_hash(&frame, expected_hash);
}

pub(super) fn assert_lossless_explicit_chroma_leftedge_pair_oracle(
    normal: &[u8],
    normal_len: usize,
    sdp: &[u8],
    sdp_len: usize,
    mode: &str,
    expected_hash: &str,
) {
    for (fx, len) in [(normal, normal_len), (sdp, sdp_len)] {
        assert_lossless_explicit_chroma_oracle(fx, len, (128, 64), (64, 32), mode, expected_hash);
    }
}

#[test]
fn ten_bit_intra_fixtures_decode_to_oracles() {
    let q80 = decode_ten(vec_bytes!("syn-flat-intra-64x64-10bit-q80.ivf"));
    assert_yuv420_frame(&q80, BitDepth::Ten, 64, 64);
    assert_chroma_size(&q80, 32, 32);
    assert_all_eq(&packed(q80.y()), 400, "10-bit Y");
    assert_chroma_eq(&q80, 480, 520);
    assert_hash(
        &q80,
        "973eb3fc4b112c865f939dc1339824ca0b2a1522ca2b5ec70311afb459436e2d",
    );

    let two_sb = decode_ten(vec_bytes!("syn-2sb-intra-128x64-10bit-q80.ivf"));
    assert_yuv420_frame(&two_sb, BitDepth::Ten, 128, 64);
    let y = packed(two_sb.y());
    assert_eq!((y[0], y[64]), (400, 460));
    assert_hash(
        &two_sb,
        "ceff974fde25c8d05c9010d2a7f414845dc3a626ab3c45a9dabb08634c29dd66",
    );

    let q255 = decode_ten(vec_bytes!("syn-flat-intra-64x64-10bit-q255.ivf"));
    assert_yuv420_frame(&q255, BitDepth::Ten, 64, 64);

    for (fx, len, (w, h), min_y_distinct, chroma, hash) in [
        (
            vec_bytes!("syn-cos-intra-64x64-10bit-q180.ivf").as_slice(),
            None,
            (64, 64),
            4,
            None,
            "bfec72ffcddf982499eebfa21bdfb400fc66aa96b40281298387420ef2124649",
        ),
        (
            vec_bytes!("syn-smchroma-intra-64x64-10bit-q160.ivf"),
            None,
            (64, 64),
            0,
            None,
            "4fe932e5e5dea4a1830eae4853b198c738e8d1919049736d2f4a234c491d5397",
        ),
        (
            vec_bytes!("syn-smooth-intra-64x64-10bit-q80.ivf"),
            None,
            (64, 64),
            0,
            None,
            "7412ac765a66580283a9b67120bb0124df4ac03687c9e449f3dbd1f60921ba4f",
        ),
        (
            vec_bytes!("syn-split-intra-64x64-10bit-q110.ivf"),
            None,
            (64, 64),
            0,
            None,
            "527cf3cdc7bca2ccfca21573f175c0ffcde73189f1f94fd02a65e09cc9dfdcbf",
        ),
        (
            vec_bytes!("syn-2sb-smchroma-intra-128x64-10bit-q160.ivf"),
            None,
            (128, 64),
            0,
            None,
            "dd96ae02ba422d0da6c38f9f748ee06c74d89a5d70170db29550c6916cb5fbaa",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-paeth-intra-64x64-10bit.ivf"),
            Some(159),
            (64, 64),
            0,
            None,
            "c48f76e4dee5eee8980bd7da14bebe2eb1e24d566fc972d1fb10aaf87963940b",
        ),
        (
            vec_bytes!("syn-lossless-cardinal-y-v-intra-64x64-10bit.ivf"),
            Some(69),
            (64, 64),
            0,
            None,
            "840b2119b3f2459bab99bc2e5814c5e9a35a4969301030d2808ebd8a08da90c6",
        ),
        (
            vec_bytes!("syn-lossless-fsc-d135-intra-32x32-10bit.ivf"),
            Some(203),
            (32, 32),
            4,
            Some((512u16, 512u16)),
            "7c5ddec5653a8baddfbfa039dd8048666a3526e1a7a62a4f77d0a4e58bc82ac8",
        ),
    ] {
        if let Some(l) = len {
            assert_eq!(fx.len(), l);
        }
        let frame = decode_ten(fx);
        assert_yuv420_frame(&frame, BitDepth::Ten, w, h);
        assert_chroma_size(&frame, w / 2, h / 2);
        if min_y_distinct > 0 {
            assert!(distinct(&packed(frame.y())) > min_y_distinct);
        }
        if let Some((u, v)) = chroma {
            assert_chroma_eq(&frame, u, v);
        }
        assert_hash(&frame, hash);
    }

    let v10 = vec_bytes!("syn-lossless-nondc-chroma-v-intra-64x64-10bit.ivf");
    let v10_sdp = vec_bytes!("syn-lossless-sdp-nondc-chroma-v-intra-64x64-10bit.ivf");
    assert_ne!(v10, v10_sdp);
    for fx in [v10.as_slice(), v10_sdp] {
        assert_eq!(fx.len(), 102);
        let f = decode_ten(fx);
        assert_yuv420_frame(&f, BitDepth::Ten, 64, 64);
        assert_all_eq(&packed(f.y()), 512, "10-bit V Y");
        assert_eq!(
            (
                distinct(&packed(f.u().unwrap())),
                distinct(&packed(f.v().unwrap()))
            ),
            (2, 2)
        );
        assert_hash(
            &f,
            "7ffd0c993409687c97ff25a4f75d407ccda6b73cfd9fdb8d60790b87cf4ffe6f",
        );
    }
}

#[test]
fn eight_bit_lossless_and_directional_oracles() {
    let stream = vec_bytes!("syn-2frame-inter-64x64.ivf");
    let size0 = u32::from_le_bytes(stream[32..36].try_into().unwrap()) as usize;
    let mut key_ivf = stream[..32].to_vec();
    key_ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
    key_ivf.extend_from_slice(&stream[32..44 + size0]);
    for fx in [
        key_ivf.as_slice(),
        vec_bytes!("syn-flat-intra-64x64-q80.ivf"),
    ] {
        let f = decode_eight(fx);
        assert_yuv420_frame(&f, BitDepth::Eight, 64, 64);
        assert_all_eq(&packed(f.y()), 100, "Y");
        assert_chroma_eq(&f, 120, 130);
    }
    assert_eight_bit_oracle(
        vec_bytes!("syn-flat-intra-64x64-q80.ivf"),
        (64, 64),
        (32, 32),
        "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
    );

    for (fx, (w, h), hash) in [
        (
            vec_bytes!("syn-seqdeltaq-intra-128x64.ivf").as_slice(),
            (128, 64),
            "3febac78b0b0e4c27e1a080073d7f4ecf51b5a6d689f495169354834d4659c11",
        ),
        (
            vec_bytes!("syn-quad-intra-64x64-q80.ivf"),
            (64, 64),
            "c54ed4e996841e2178e74033d765dda1e1127d5d89c3012be3266c3e24a7fd28",
        ),
        (
            vec_bytes!("syn-smoothnondc-intra-64x64-q132.ivf"),
            (64, 64),
            "f1621607dfcd2737e8a4c308fc26cd1596cb001444437f0440e34883a59b519b",
        ),
        (
            vec_bytes!("syn-shsplit-intra-64x64-q80.ivf"),
            (64, 64),
            "296f15949d88b26b5797bffdb15c6c36dc46bf6976bad59f7995e2443e1b418a",
        ),
        (
            vec_bytes!("syn-svsplit-intra-64x64-q140.ivf"),
            (64, 64),
            "c2b46d534744db9fc146b460f438a6ae450c711e43e537f80a13886297ddbaa5",
        ),
    ] {
        assert_eight_bit_oracle(fx, (w, h), (w / 2, h / 2), hash);
    }

    for (fx, len, y_val, hash) in [
        (
            vec_bytes!("syn-lossless-intra-64x64.ivf").as_slice(),
            None,
            128u8,
            "cb11e05cb5da949c0e0f5b5a7cb310df35a96a22c45d1ada70d950859fe697d1",
        ),
        (
            vec_bytes!("syn-lossless-nonzero-intra-64x64.ivf"),
            Some(72),
            96,
            "1af4a4343927b77994b57ce50d3e0b09d57dc698e2ec122d8abcdc1667d70782",
        ),
        (
            vec_bytes!("syn-hpred-top-left-intra-64x64-q96.ivf"),
            Some(66),
            129,
            "f06ae152103a1abcb6d853faf078d35c770734acd99827c625763bd8b73a2854",
        ),
        (
            vec_bytes!("syn-d45-top-left-intra-64x64-q96.ivf"),
            Some(66),
            127,
            "6a8317f2ca517cb85a9157c9e8e86ffe7b4ad9580374cbfee7394e974a5cf06b",
        ),
    ] {
        if let Some(l) = len {
            assert_eq!(fx.len(), l);
        }
        let f = decode_eight(fx);
        assert_yuv420_frame(&f, BitDepth::Eight, 64, 64);
        assert_all_eq(&packed(f.y()), y_val, "flat Y");
        assert_chroma_eq(&f, 128, 128);
        assert_hash(&f, hash);
    }

    for (fx, len, (w, h), min_y, chroma, hash) in [
        (
            vec_bytes!("syn-cos-intra-64x64-q180.ivf").as_slice(),
            None,
            (64, 64),
            4,
            None,
            "8a6751d4517073bad0bbe71f4b5537df8e8b0bfee85fcd6af1ac2d5878dd59e8",
        ),
        (
            vec_bytes!("syn-qmseg-intra-64x64.ivf"),
            None,
            (64, 64),
            16,
            None,
            "e6d6dc0726e808ddbc5f4410a3d0d0cc351b17803edd76f012157d912e47396e",
        ),
        (
            vec_bytes!("syn-lossless-dpcm-y-intra-64x64.ivf"),
            Some(846),
            (64, 64),
            16,
            None,
            "f294ce1a7dbe1d19840f716fc284a0e9c144548fb0699fef2b44e7c0c1f91d90",
        ),
        (
            vec_bytes!("syn-lossless-cardinal-y-v-intra-64x64.ivf"),
            Some(182),
            (64, 64),
            16,
            Some((128, 128)),
            "1ed57e96fd8e3107284d54007af41a0974ea5f75b2adb16de2d3c9943dc5a7fc",
        ),
        (
            vec_bytes!("syn-lossless-cardinal-y-h-intra-64x64.ivf"),
            Some(177),
            (64, 64),
            16,
            Some((128, 128)),
            "9b37c3e091251b52640f7574105d307a638bbefd0042e900249e3f93bc5148ea",
        ),
        (
            vec_bytes!("syn-vpred-top-left-intra-64x64-q96.ivf"),
            Some(721),
            (64, 64),
            16,
            Some((96, 144)),
            "3b0a07a4c0686c9d3d4c7715691159468e545bd70989707c25dbeee330e33ae5",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-paeth-intra-64x64.ivf"),
            Some(176),
            (64, 64),
            16,
            Some((128, 128)),
            "9b37c3e091251b52640f7574105d307a638bbefd0042e900249e3f93bc5148ea",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d113-chroma-follow-leftedge-128x64.ivf"),
            Some(2939),
            (128, 64),
            16,
            None,
            "9bee7cd3840dd6ea99742cbbef41dc6f55643352bcff0452144208f7b1531284",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d157-chroma-follow-leftedge-128x64.ivf"),
            Some(761),
            (128, 64),
            16,
            Some((128, 128)),
            "01e55c1f2112e99af5bdae258410262ca5e0641e74b73bfec366c7df222d00b4",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d203-chroma-follow-leftedge-128x64.ivf"),
            Some(1235),
            (128, 64),
            16,
            Some((120, 130)),
            "3b95907f8808cc9d0bdd2eb376c8726019f7a4490cf8ecfcccab883fb11f8a3f",
        ),
    ] {
        if let Some(l) = len {
            assert_eq!(fx.len(), l);
        }
        let f = decode_eight(fx);
        assert_yuv420_frame(&f, BitDepth::Eight, w, h);
        assert!(distinct(&packed(f.y())) > min_y);
        if let Some((u, v)) = chroma {
            assert_chroma_eq(&f, u, v);
        }
        assert_hash(&f, hash);
    }

    for (fx, len, (w, h), hash) in [
        (
            vec_bytes!("syn-lossless-nondc-luma-d135-intra-64x64.ivf").as_slice(),
            68,
            (64, 64),
            "71248f8ced1be4c7b0ac9a1c5b4d4eda9b616249b91b0c1464029f06e86cb942",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d45-intra-64x64.ivf"),
            76,
            (64, 64),
            "f545bb90a2b6ae346fef77c06b92f5e632df636bc364d860158ff0d1cf782dd3",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d45-leftedge-128x64.ivf"),
            84,
            (128, 64),
            "386bf9550c5623bc5eb0fba92f0985b2bd0f9d06c5fa991d32407f3b17f99c6f",
        ),
        (
            vec_bytes!("syn-lossless-nondc-luma-d135-chroma-follow-leftedge-128x64.ivf"),
            132,
            (128, 64),
            "a79860d10164c5b4f17a10491a17280856a424b47846e90989af62d8f609bfa1",
        ),
    ] {
        assert_lossless_directional_luma_oracle(fx, len, w, h, w / 2, h / 2, hash);
    }

    let cv = vec_bytes!("syn-lossless-nondc-chroma-v-intra-64x64.ivf");
    let cv_sdp = vec_bytes!("syn-lossless-sdp-nondc-chroma-v-intra-64x64.ivf");
    assert_ne!(cv, cv_sdp);
    for (fx, len, (du, dv), hash) in [
        (
            vec_bytes!("syn-lossless-nondc-chroma-h-intra-64x64.ivf").as_slice(),
            278,
            (2, 2),
            "d72b424056b3f818fea000d6847c90733ac85e36a87396c4d8731f0d16e0820f",
        ),
        (
            vec_bytes!("syn-lossless-sdp-nondc-chroma-h-intra-64x64.ivf"),
            160,
            (2, 2),
            "d72b424056b3f818fea000d6847c90733ac85e36a87396c4d8731f0d16e0820f",
        ),
        (
            cv,
            98,
            (2, 2),
            "f9e6cee7db3659e1c280789df8307ff8168a8b4ff043b64d489fa50816ebdba4",
        ),
        (
            cv_sdp,
            98,
            (2, 2),
            "f9e6cee7db3659e1c280789df8307ff8168a8b4ff043b64d489fa50816ebdba4",
        ),
        (
            vec_bytes!("syn-lossless-nondc-chroma-d135-intra-64x64.ivf"),
            71,
            (3, 3),
            "b0ca9c37b56e8144a85510c024dbf468738cbda9bb77218bcffbc68d4b634725",
        ),
        (
            vec_bytes!("syn-lossless-sdp-nondc-chroma-d135-intra-64x64.ivf"),
            221,
            (2, 3),
            "73ffedb0ffe07b92f4f48c4da43f2572687397ad3e136e4553629de993096f5d",
        ),
    ] {
        assert_eq!(fx.len(), len);
        let f = decode_eight(fx);
        assert_yuv420_frame(&f, BitDepth::Eight, 64, 64);
        assert_all_eq(&packed(f.y()), 128, "chroma Y");
        assert_eq!(
            (
                distinct(&packed(f.u().unwrap())),
                distinct(&packed(f.v().unwrap()))
            ),
            (du, dv)
        );
        assert_hash(&f, hash);
    }

    for (fx, len, (w, h), label, hash) in [
        (
            vec_bytes!("syn-lossless-nondc-chroma-d45-intra-64x64.ivf").as_slice(),
            123,
            (64, 64),
            "d45",
            "fda4ade10312b47ac3e2d8803a2aaaccb6f24a2b04ca6a5acb420c8770521ff4",
        ),
        (
            vec_bytes!("syn-lossless-sdp-nondc-chroma-d45-intra-64x64.ivf"),
            118,
            (64, 64),
            "sdp d45",
            "fda4ade10312b47ac3e2d8803a2aaaccb6f24a2b04ca6a5acb420c8770521ff4",
        ),
        (
            vec_bytes!("syn-lossless-nondc-chroma-paeth-intra-64x64.ivf"),
            131,
            (64, 64),
            "paeth",
            "82bece3a5ee82789940b30339ec764d664f12c8fdd0f6201a7a25cbc74dcda53",
        ),
        (
            vec_bytes!("syn-lossless-sdp-nondc-chroma-paeth-intra-64x64.ivf"),
            131,
            (64, 64),
            "sdp paeth",
            "82bece3a5ee82789940b30339ec764d664f12c8fdd0f6201a7a25cbc74dcda53",
        ),
        (
            vec_bytes!("syn-lossless-nondc-chroma-d203-intra-64x64.ivf"),
            645,
            (64, 64),
            "d203",
            "41b6d153f6804d2c6b898c9e1458a171f3bfb4ef4c7941c43d18131d115b5576",
        ),
        (
            vec_bytes!("syn-lossless-sdp-nondc-chroma-d203-intra-64x64.ivf"),
            645,
            (64, 64),
            "sdp d203",
            "41b6d153f6804d2c6b898c9e1458a171f3bfb4ef4c7941c43d18131d115b5576",
        ),
        (
            vec_bytes!("syn-lossless-nondc-chroma-d203-leftedge-128x64.ivf"),
            1248,
            (128, 64),
            "d203 left",
            "78d0d448f8c327f44ccb2598e68ad9560923aff0f8c0c98eb3febb1b7cb36d38",
        ),
        (
            vec_bytes!("syn-lossless-dpcm-uv-intra-64x64.ivf"),
            418,
            (64, 64),
            "dpcm uv",
            "2df572366da9b9c816f21f2c605552a5d6925d0e155eb197f16d9d3fc65aff3c",
        ),
        (
            vec_bytes!("syn-lossless-sdp-dpcm-uv-intra-64x64.ivf"),
            418,
            (64, 64),
            "sdp dpcm uv",
            "2df572366da9b9c816f21f2c605552a5d6925d0e155eb197f16d9d3fc65aff3c",
        ),
        (
            vec_bytes!("syn-lossless-sdp-dpcm-uv-h-intra-64x64.ivf"),
            477,
            (64, 64),
            "sdp dpcm uv h",
            "d679eb28950917cd3a2ae230e1a3e1e7aa3cfd720ecbf8656ed8deb1e6d28878",
        ),
    ] {
        assert_lossless_explicit_chroma_oracle(fx, len, (w, h), (w / 2, h / 2), label, hash);
    }

    assert_lossless_explicit_chroma_leftedge_pair_oracle(
        vec_bytes!("syn-lossless-nondc-chroma-d135-leftedge-128x64.ivf"),
        276,
        vec_bytes!("syn-lossless-sdp-nondc-chroma-d135-leftedge-128x64.ivf"),
        275,
        "D135",
        "2f7c27a87a7af7eaa9cc4d44b137a777bf323a7098d8ae33152e30a4060f4576",
    );
    assert_lossless_explicit_chroma_leftedge_pair_oracle(
        vec_bytes!("syn-lossless-nondc-chroma-d113-leftedge-128x64.ivf"),
        269,
        vec_bytes!("syn-lossless-sdp-nondc-chroma-d113-leftedge-128x64.ivf"),
        242,
        "D113",
        "31e9ff391a6e9eb3872aa4aef9fadced89d0fe5da1f5bfeaf8a143e8208ad9bd",
    );
    assert_lossless_explicit_chroma_leftedge_pair_oracle(
        vec_bytes!("syn-lossless-nondc-chroma-d157-leftedge-128x64.ivf"),
        331,
        vec_bytes!("syn-lossless-sdp-nondc-chroma-d157-leftedge-128x64.ivf"),
        331,
        "D157",
        "88077765e8df42e0b3a6d00e8f84c705caf83080cc0fb1c0b79f04e855f015bc",
    );

    let sdp_d203_l = vec_bytes!("syn-lossless-sdp-nondc-chroma-d203-leftedge-128x64.ivf");
    assert_eq!(sdp_d203_l.len(), 73);
    let f = decode_eight(sdp_d203_l);
    assert_yuv420_frame(&f, BitDepth::Eight, 128, 64);
    assert_all_eq(&packed(f.u().unwrap()), 128, "sdp d203 U");
    assert!(distinct(&packed(f.v().unwrap())) > 1);
    assert_hash(
        &f,
        "904929c7d5b575bec168d7f46ae69f77f503ed30af05ca6966c18e0b42914b40",
    );
}

#[test]
fn multiblock_edge_and_directional_spatial_invariants_match_oracles() {
    let d45_re = vec_bytes!("syn-d45-right-edge-intra-128x128-q80.ivf");
    assert_eq!(d45_re.len(), 180);
    let f = decode_eight(d45_re);
    let y = packed(f.y());
    assert_chroma_eq(&f, 120, 130);
    assert_eq!(
        (y[64 * 128 + 64], y[64 * 128 + 126], y[64 * 128 + 127]),
        (42, 227, 227)
    );
    assert_hash(
        &f,
        "fd131679dbf64ae6ad63cf2b51894995c86bda529ff5299545225b00d478ba76",
    );

    let deep = decode_eight(vec_bytes!("syn-deep-intra-64x64-q120.ivf"));
    let y = packed(deep.y());
    let at64 = |c: usize, r: usize| y[r * 64 + c];
    assert_eq!(
        (
            at64(8, 8),
            at64(24, 8),
            at64(8, 24),
            at64(24, 24),
            at64(48, 16),
            at64(16, 48),
            at64(48, 48)
        ),
        (240, 21, 21, 240, 130, 70, 200)
    );
    assert_all_eq(&packed(deep.v().unwrap()), 130, "deep V");
    assert_hash(
        &deep,
        "73123e51c66787b59fb6b93a6221e9d78a550c6e0d1c4e0c1adfd21a41ed39ab",
    );

    let two_sb = decode_eight(vec_bytes!("syn-2sb-intra-128x64-q80.ivf"));
    let y = packed(two_sb.y());
    assert!(
        (0..64)
            .all(|r| (0..64).all(|c| y[r * 128 + c] == 80)
                && (64..128).all(|c| y[r * 128 + c] == 180))
    );
    assert_chroma_eq(&two_sb, 120, 130);
    assert_hash(
        &two_sb,
        "18ba32ffb8d818689cbded3dbd5c44602bb091c1f9750c1bb062e6f80498540f",
    );

    let col = decode_eight(vec_bytes!("syn-2sbcol-intra-64x128-q80.ivf"));
    let y = packed(col.y());
    assert!(
        (0..64).all(|r| (0..64).all(|c| y[r * 64 + c] == 80))
            && (64..128).all(|r| (0..64).all(|c| y[r * 64 + c] == 180))
    );
    assert_hash(
        &col,
        "3ee739a805e13597ff7d75659dd1e0150113bf4782c4d69e1d27ae942d6c10a0",
    );

    let grid = decode_eight(vec_bytes!("syn-grid-intra-128x128-q80.ivf"));
    assert_all_eq(&packed(grid.y()), 100, "grid Y");
    let u = packed(grid.u().unwrap());
    let u_bl_0 = u[32 * 64];
    assert_eq!(u_bl_0, 110);
    assert!(u[32 * 64 + 31] > u_bl_0);
    assert_hash(
        &grid,
        "42bd99faae1ac0acb15c3e24fbededd8fc670612d08987bebb8942de5f4f4874",
    );

    for (fx, (w, h), hash) in [
        (
            vec_bytes!("syn-vsmooth-intra-64x64-q120.ivf").as_slice(),
            (64, 64),
            "3aebe2eb215d4878bbc40aa2f97e2178b6140ef51c03afaaae478e69dbbf6bcd",
        ),
        (
            vec_bytes!("syn-hsmooth-intra-64x64-q120.ivf"),
            (64, 64),
            "cfc6debd26760cdebf1d1a4497792461f0f68bc7e7773741ddf2cbc34561e702",
        ),
        (
            vec_bytes!("syn-smooth-intra-64x64-q124.ivf"),
            (64, 64),
            "9b054c6fff47397fbe88a9eb45a34fac018efc7748fc697edebddd3f14bd88d3",
        ),
        (
            vec_bytes!("syn-hedge-intra-64x64-q80.ivf"),
            (64, 64),
            "b15f267ec6e99ca4d96a70f38bffe5f798ee4c33ad3aaec23761a1ea74b0be33",
        ),
        (
            vec_bytes!("syn-dfchroma-intra-64x64-q80.ivf"),
            (64, 64),
            "628b759dcb63356ad3174063652c54d7ebf6f54d1566ab9f1b64b3a74542154f",
        ),
        (
            vec_bytes!("syn-mbvg-intra-128x64-q80.ivf"),
            (128, 64),
            "269b4969800751c63f7f0605f1f7b8f178f7bf85590ec62fe64313ff394d6dfd",
        ),
        (
            vec_bytes!("syn-dirneigh-intra-128x64-q80.ivf"),
            (128, 64),
            "ad1515885df5620a31c37f855934ae2432167edbf1b1b62081552b9df3957426",
        ),
        (
            vec_bytes!("syn-vgrid-intra-192x128-q120.ivf"),
            (192, 128),
            "c62dd0eb74ab1129e9cd4d6a326cfef9026f62ab4144a378b38cb325b45462d2",
        ),
        (
            vec_bytes!("syn-shgrid-intra-128x128-q80.ivf"),
            (128, 128),
            "d1ce39cc3d79f5c46fdea67ad57ec4edd5dfed088ee39fd7029fda1bbb11e0e8",
        ),
        (
            vec_bytes!("syn-rdir-intra-128x64-q80.ivf"),
            (128, 64),
            "9ea9254abc7d7507558099d5ae3e78eaf5d88625e1cc8184038321650b2b54a4",
        ),
        (
            vec_bytes!("syn-vpred-intra-64x128-q160.ivf"),
            (64, 128),
            "5b2761c0d2eb2502af5cbe544b2cadbb676a4b84b60953d86a3e42d7df910e39",
        ),
        (
            vec_bytes!("syn-hpred-intra-128x64-q180.ivf"),
            (128, 64),
            "826cea4e59f8280b538c3efc26e7be72cd1912aa19f235ebf3f862fc8832a885",
        ),
        (
            vec_bytes!("syn-d157-intra-128x64-q80.ivf"),
            (128, 64),
            "bf93ca6b8f55e1fb7db2584f3e3821ad67f21018b774c6e326634362ee5ef046",
        ),
        (
            vec_bytes!("syn-d135row-intra-128x128-q80.ivf"),
            (128, 128),
            "85583e5a46ac6a2db97854b86f643735c1b9710bee2c2d2bc65d1aa5a16fe3a1",
        ),
        (
            vec_bytes!("syn-d113-intra-128x128-q80.ivf"),
            (128, 128),
            "d32bc2b11585e7ea55f0d2401f18402c55e781c0a861bb613b55f5dc26a2a395",
        ),
        (
            vec_bytes!("syn-d45-intra-192x128-q80.ivf"),
            (192, 128),
            "d08056c0d1ed3f379e3072c7f1ebced04da0f6df994efd0b5f8d39b76c0b683f",
        ),
        (
            vec_bytes!("syn-flat-intra-64x64-minimal.ivf"),
            (64, 64),
            "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af",
        ),
        (
            vec_bytes!("syn-d203-intra-128x64-q80.ivf"),
            (128, 64),
            "3b95907f8808cc9d0bdd2eb376c8726019f7a4490cf8ecfcccab883fb11f8a3f",
        ),
        (
            vec_bytes!("syn-hrect-intra-64x64-q120.ivf"),
            (64, 64),
            "6d2e94d795d46cae62d1e2cf06cf4fe5b727b0917742745af998b002a7686142",
        ),
    ] {
        assert_eight_bit_oracle(fx, (w, h), (w / 2, h / 2), hash);
    }
}

#[test]
fn cdef_deblock_and_chroma_pair_fixtures_decode_to_oracles() {
    for (fx, (w, h), hash) in [
        (
            vec_bytes!("syn-2sb-cdef-intra-128x64-q130.ivf").as_slice(),
            (128, 64),
            "5746153715e5537ae86879a9330048331e3bdf62246fb3fdd55a372cb8299cc9",
        ),
        (
            vec_bytes!("syn-2sb-cdef-intra-128x64-q120.ivf").as_slice(),
            (128, 64),
            "5e8576f139db38fa6cf8c9d5015bf1a7b667a9255e84d1593222848728f02362",
        ),
        (
            vec_bytes!("syn-2sb-cdefdeblock-intra-128x64-q100.ivf").as_slice(),
            (128, 64),
            "2915c2a65660fa1ff35c965f16e1c59d629ffc279539bfe9f502f7a03de2d23d",
        ),
        (
            vec_bytes!("syn-2sb-cdefuv-intra-128x64-q170.ivf").as_slice(),
            (128, 64),
            "9b11d0effa3b93e84c63306e9ac865921e33f6e098cc35fbc472cbd6096ee3e6",
        ),
        (
            vec_bytes!("syn-2sb-deblock-intra-128x64-q100.ivf").as_slice(),
            (128, 64),
            "a83cf84a6eab00d8c1e6aaf64e7aeba2049e7d1721a90147067ecc627f0aea0b",
        ),
        (
            vec_bytes!("syn-2sb-deblock-intra-128x64-q98.ivf").as_slice(),
            (128, 64),
            "3306f7ab5f192cc4f30f6c564e9b52a9d868de77ffd9fb913651cb58a8d8a3f1",
        ),
        (
            vec_bytes!("syn-2sb-deblockwide-intra-128x64-q100.ivf").as_slice(),
            (128, 64),
            "199c62093efa3b644fb4d519ae082516d9a4f9a77b13f116ddc62c49fa8648d7",
        ),
        (
            vec_bytes!("syn-grid-deblock-intra-128x128-q100.ivf").as_slice(),
            (128, 128),
            "242cb4df75288e96ab231c41f3bcb956aa0159d35a304e82c89e04814bd77ef0",
        ),
    ] {
        let frame = decode_eight(fx);
        assert_yuv420_frame(&frame, BitDepth::Eight, w, h);
        assert_hash(&frame, hash);
    }
    for (fx, hash) in [
        (
            vec_bytes!("syn-cfl-444-intra-64x64-q255.ivf").as_slice(),
            "075641becbde523eb5b6dbd542ae0df161b24f5a36710fc4cb6497dad85455bb",
        ),
        (
            vec_bytes!("syn-cfl-422-intra-64x64-q128.ivf").as_slice(),
            "8f9809413ac43dd23e7045d9c95ef27ec392beb38b5582edd71c61bea7e298f1",
        ),
        (
            vec_bytes!("syn-intra-128x128.ivf").as_slice(),
            "294d914f3d6c61339876b7d91c97a1762011b3afae36850b91f89a04e850c6ce",
        ),
        (
            vec_bytes!("syn-mhccp-intra-128x128.ivf").as_slice(),
            "4d95ed1b9a1ae7188b06a3b991355e1822ca456dcb9e58aafebb6dfc05a7258a",
        ),
        (
            vec_bytes!("syn-cctx-444-intra-128x128.ivf").as_slice(),
            "61854be209ee4caceec47baf4bd5d2b796e296d5451f89973f0e2e519a524a05",
        ),
    ] {
        assert_hash(&decode_eight(fx), hash);
    }
}
