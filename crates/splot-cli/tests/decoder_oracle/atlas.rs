// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::Arc;

use splot_core::stream_reader::TemporalUnitReader;
use splot_core::types::ExtendedLayerId;
use splot_decode::{
    AtlasCompositionError, AtlasCompositor, AtlasLayout, AtlasResamplingFilter, BitDepth,
    DataProps, DecodeContext, DecodeLimitThreshold, DecodeLimits, DecodeOptions,
    DecodeRuntimeConfig, Decoder, DecoderSettings, ExtendedLayerSelection, Picture, SendStatus,
    ThreadCount,
};

use super::{append_raw, sha256_hex};

const NATIVE_8: [(u8, &str); 2] = [
    (
        3,
        "a76f8a3d2bd55c7af06aa183f96977f144498c31587aa62a8bdcbe4534cb3fbe",
    ),
    (
        7,
        "24f5d1b318ed0085b36d6371c3ff331fb4ec329b1ca252e93b40232b1e9f1d4a",
    ),
];
const NATIVE_10: [(u8, &str); 2] = [
    (
        2,
        "a19c49839344102ea1dc266b86c2943e47ae2746145326bfa01f14f0819f507b",
    ),
    (
        9,
        "366d1de38bc4faa23e6b65e81e9cd07ecfefd5f0c3ed163d459c4c561a2baac5",
    ),
];
const ALPHA_8_SHA256: &str = "20a8e51779232b000421884c4b7e4b8f8fa74780d7c1fa93f9f1259dfe159d2d";
const ALPHA_8_BYTES: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu");

struct ShortReads<'a>(&'a [u8]);
impl Read for ShortReads<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(1 + self.0.len() % 11);
        self.0.read(&mut buf[..len])
    }
}

fn decode_timed(bytes: &[u8], pts: &[i64], settings: &DecoderSettings) -> Vec<Picture> {
    let (mut dec, mut units, mut pics) = (
        Decoder::new(*settings).expect("dec"),
        TemporalUnitReader::new(ShortReads(bytes)),
        Vec::new(),
    );
    let mut collect = |d: &mut Decoder| {
        while let Some(p) = d.get_picture().expect("pic") {
            pics.push(p);
        }
    };
    for &time in pts {
        let unit = units.next_temporal_unit().expect("framing").expect("tu");
        while dec
            .send_data(unit.bytes, DataProps::default().with_pts(time))
            .expect("tu")
            == SendStatus::Full
        {
            collect(&mut dec);
        }
        collect(&mut dec);
    }
    assert!(units.next_temporal_unit().expect("eof").is_none());
    dec.drain();
    collect(&mut dec);
    dec.flush();
    assert!(dec.get_picture().expect("flushed").is_none());
    pics
}

fn global_layout(picture: &Picture) -> &Arc<AtlasLayout> {
    picture
        .atlas_associations()
        .iter()
        .find(|a| a.scope.is_global())
        .and_then(|a| a.layout.as_ref())
        .expect("global layout")
}

#[test]
fn native_and_composite_output_match_independent_goldens() {
    use AtlasResamplingFilter as F;
    let filters = [F::NEAREST, F::BILINEAR, F::LANCZOS3];
    for (name, depth, shas) in [
        (
            "multistream-side-by-side",
            BitDepth::Eight,
            [
                "85b9b854163552e0c00ee6d0acc5b5ce36356da01f4e3b4d0357a303626cc249",
                "8a0fcddc45d99c75f499aecf642f62a01df700586ca73c0ae3a234362094dbc8",
                "8f5d89416113b2ed2c6c8a49422df93de291e53e38cfe164cec438d6e939cf5a",
            ],
        ),
        (
            "alpha-paired",
            BitDepth::Eight,
            [
                ALPHA_8_SHA256,
                "33f4ac6a9f939a6d70341eec9b644cdc953d8670c1f025c73e1392d593ce98ed",
                "9c166eadab967d6cf6d3c6b36560a713b9d6633f1fde53aaa0d83386379ec1a3",
            ],
        ),
        (
            "multistream-side-by-side",
            BitDepth::Ten,
            [
                "748bcce6e28d05c5bd9348e5dc37a159dd324eeeaca674c45f2d9d88a599c313",
                "0f29123dddbd8b260a8c217a4b664f8b0a012f199012d310b82ff050b22aa881",
                "08794513fc7bb033ab3b8fafe174121438a75bd4909e51384d1e283ae5ee8ea4",
            ],
        ),
        (
            "alpha-paired",
            BitDepth::Ten,
            [
                "2286b9dc5c613cf1da66d598a6a67bc2da6ad37095006fd3a19ce4124f49adb4",
                "51280edab797f00870ecb25f592b217103ad6cf8d75328d3ae27fc7c386461a0",
                "a455c0851f90701e8eb7f3efa86071f5c22114d20ae59eca1912eb4bfc73f7be",
            ],
        ),
    ] {
        let (bits, pts, native) = match depth {
            BitDepth::Eight => (8, &[0, 1, 2, 3][..], &NATIVE_8),
            BitDepth::Ten => (10, &[0, 3, 1, 2, 4, 5, 8, 6, 7, 9][..], &NATIVE_10),
        };
        let filename = format!("syn-atlas-{name}-{bits}bit.obu");
        let bytes = std::fs::read(
            super::repo_root()
                .join("tests/conformance/vectors/valid")
                .join(&filename),
        )
        .expect("atlas");
        for width in [1, 3, 12] {
            let threads = ThreadCount::from(width);
            let ctx = DecodeContext::new(DecodeRuntimeConfig::new(threads)).expect("ctx");
            let pictures = decode_timed(
                &bytes,
                pts,
                &DecoderSettings::default().with_threads(threads),
            );
            let mut at_time = BTreeMap::<i64, Vec<&Picture>>::new();
            for p in &pictures {
                at_time.entry(p.props().pts).or_default().push(p);
            }
            assert_eq!(at_time.len(), pts.len());
            for (filter, composite_sha256) in filters.into_iter().zip(shas) {
                let (mut output, mut comp) = (
                    Vec::new(),
                    AtlasCompositor::new(DecodeLimits::default()).with_resampling_filter(filter),
                );
                for (&time, group) in &at_time {
                    assert_eq!(group.len(), 2);
                    let rev = [group[1], group[0]];
                    let canvas = comp
                        .compose(global_layout(rev[0]), time, &rev)
                        .expect("compose");
                    assert!(
                        canvas.width() == 144
                            && canvas.height() == 64
                            && canvas.pts() == time
                            && canvas.bit_depth() == depth
                    );
                    let be = rev[0].simd_backend();
                    canvas.write_raw(be, &mut output).expect("write");
                }
                assert_eq!(
                    sha256_hex(&output),
                    composite_sha256,
                    "{filename}, {filter:?}, {width}t"
                );
            }
            for &(layer, native_sha256) in native {
                let (mut after, mut batch) = (Vec::new(), Vec::new());
                for p in pictures
                    .iter()
                    .filter(|p| p.extended_layer_id().get() == layer)
                {
                    append_raw(p, &mut after);
                }
                let opts = DecodeOptions::default().with_extended_layer_selection(
                    ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(layer)),
                );
                ctx.decode_raw_bytes(&bytes, opts, &mut batch)
                    .expect("batch");
                assert!(sha256_hex(&after) == native_sha256 && batch == after);
            }
        }
    }
}

#[test]
fn separate_decoders_and_typed_composition_errors() {
    let times = [0, 1, 2, 3];
    let [alpha, texture] = [3, 7].map(|id| {
        let s = DecoderSettings::default()
            .with_threads(ThreadCount::from(1usize))
            .with_extended_layer_selection(ExtendedLayerSelection::Target(
                ExtendedLayerId::from_bits(id),
            ));
        let pics = decode_timed(ALPHA_8_BYTES, &times, &s);
        assert!(
            pics.len() == times.len() && pics.iter().all(|p| p.extended_layer_id().get() == id)
        );
        pics
    });
    let (mut comp, mut out) = (AtlasCompositor::new(DecodeLimits::default()), Vec::new());
    for ((a, t), time) in alpha.iter().zip(&texture).zip(times) {
        let layout = global_layout(a);
        assert!(!Arc::ptr_eq(layout, global_layout(t)));
        comp.compose(layout, time, &[a, t])
            .expect("compose")
            .write_raw(a.simd_backend(), &mut out)
            .expect("write");
    }
    assert_eq!(sha256_hex(&out), ALPHA_8_SHA256);
    assert!(matches!(
        comp.compose(global_layout(&alpha[0]), 2, &[&alpha[2], &texture[2]]),
        Err(AtlasCompositionError::StaleLayout(3))
    ));

    let pics = decode_timed(
        ALPHA_8_BYTES,
        &times,
        &DecoderSettings::default().with_threads(ThreadCount::from(1usize)),
    );
    let first = global_layout(&pics[0]);
    assert!(matches!(
        comp.compose(first, 0, &[&pics[0]]),
        Err(AtlasCompositionError::MissingPicture(7))
    ));
    assert!(matches!(
        comp.compose(first, 0, &[&pics[0], &pics[0]]),
        Err(AtlasCompositionError::UnexpectedPicture(3))
    ));
    assert!(matches!(
        comp.compose(first, 0, &[&pics[0], &pics[3]]),
        Err(AtlasCompositionError::TimestampMismatch(7))
    ));
    assert!(matches!(
        comp.compose(first, 2, &[&pics[4], &pics[5]]),
        Err(AtlasCompositionError::StaleLayout(3))
    ));
    let mut lim = AtlasCompositor::new(
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(100)),
    );
    assert!(matches!(
        lim.compose(first, 0, &[&pics[0], &pics[1]]),
        Err(AtlasCompositionError::Limit(_))
    ));
    assert!(comp.compose(first, 0, &[&pics[0], &pics[1]]).is_ok());
}
