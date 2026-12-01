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

struct ShortReads<'a>(&'a [u8]);

impl Read for ShortReads<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = buf.len().min(1 + self.0.len() % 11);
        self.0.read(&mut buf[..len])
    }
}

fn decode_timed(bytes: &[u8], pts: &[i64], settings: &DecoderSettings) -> Vec<Picture> {
    let mut decoder = Decoder::new(*settings).expect("decoder");
    let mut units = TemporalUnitReader::new(ShortReads(bytes));
    let mut pictures = Vec::new();
    for &time in pts {
        let unit = units
            .next_temporal_unit()
            .expect("framing")
            .expect("temporal unit");
        let props = DataProps::default().with_pts(time);
        while decoder.send_data(unit.bytes, props).expect("accepted TU") == SendStatus::Full {
            while let Some(picture) = decoder.get_picture().expect("picture") {
                pictures.push(picture);
            }
        }
        while let Some(picture) = decoder.get_picture().expect("picture") {
            pictures.push(picture);
        }
    }
    assert!(units.next_temporal_unit().expect("EOF").is_none());
    decoder.drain();
    while let Some(picture) = decoder.get_picture().expect("drain") {
        pictures.push(picture);
    }
    decoder.flush();
    assert!(decoder.get_picture().expect("flushed output").is_none());
    pictures
}

fn global_layout(picture: &Picture) -> &Arc<AtlasLayout> {
    picture
        .atlas_associations()
        .iter()
        .find(|association| association.scope.is_global())
        .and_then(|association| association.layout.as_ref())
        .expect("global layout")
}

#[test]
fn native_and_composite_output_match_independent_goldens() {
    let vectors = [
        (
            "multistream-side-by-side",
            BitDepth::Eight,
            [
                (
                    AtlasResamplingFilter::Nearest,
                    "85b9b854163552e0c00ee6d0acc5b5ce36356da01f4e3b4d0357a303626cc249",
                ),
                (
                    AtlasResamplingFilter::Bilinear,
                    "8a0fcddc45d99c75f499aecf642f62a01df700586ca73c0ae3a234362094dbc8",
                ),
                (
                    AtlasResamplingFilter::Lanczos3,
                    "8f5d89416113b2ed2c6c8a49422df93de291e53e38cfe164cec438d6e939cf5a",
                ),
            ],
        ),
        (
            "alpha-paired",
            BitDepth::Eight,
            [
                (AtlasResamplingFilter::Nearest, ALPHA_8_SHA256),
                (
                    AtlasResamplingFilter::Bilinear,
                    "33f4ac6a9f939a6d70341eec9b644cdc953d8670c1f025c73e1392d593ce98ed",
                ),
                (
                    AtlasResamplingFilter::Lanczos3,
                    "6ce0a46ac9a9f131890f16130d0c757605e324c1cb56f0fc8cb9b692430312ea",
                ),
            ],
        ),
        (
            "multistream-side-by-side",
            BitDepth::Ten,
            [
                (
                    AtlasResamplingFilter::Nearest,
                    "748bcce6e28d05c5bd9348e5dc37a159dd324eeeaca674c45f2d9d88a599c313",
                ),
                (
                    AtlasResamplingFilter::Bilinear,
                    "0f29123dddbd8b260a8c217a4b664f8b0a012f199012d310b82ff050b22aa881",
                ),
                (
                    AtlasResamplingFilter::Lanczos3,
                    "08794513fc7bb033ab3b8fafe174121438a75bd4909e51384d1e283ae5ee8ea4",
                ),
            ],
        ),
        (
            "alpha-paired",
            BitDepth::Ten,
            [
                (
                    AtlasResamplingFilter::Nearest,
                    "2286b9dc5c613cf1da66d598a6a67bc2da6ad37095006fd3a19ce4124f49adb4",
                ),
                (
                    AtlasResamplingFilter::Bilinear,
                    "51280edab797f00870ecb25f592b217103ad6cf8d75328d3ae27fc7c386461a0",
                ),
                (
                    AtlasResamplingFilter::Lanczos3,
                    "a455c0851f90701e8eb7f3efa86071f5c22114d20ae59eca1912eb4bfc73f7be",
                ),
            ],
        ),
    ];
    for (name, depth, filters) in vectors {
        let (bits, pts, native) = match depth {
            BitDepth::Eight => (8, &[0, 1, 2, 3][..], &NATIVE_8),
            BitDepth::Ten => (10, &[0, 3, 1, 2, 4, 5, 8, 6, 7, 9][..], &NATIVE_10),
        };
        let filename = format!("syn-atlas-{name}-{bits}bit.obu");
        let path = super::repo_root()
            .join("tests/conformance/vectors/valid")
            .join(&filename);
        let bytes = std::fs::read(path).expect("atlas stream");
        for width in [1, 3, 12] {
            let threads = ThreadCount::from(width);
            let context =
                DecodeContext::new(DecodeRuntimeConfig::new(threads)).expect("decode context");
            let pictures = decode_timed(
                &bytes,
                pts,
                &DecoderSettings::default().with_threads(threads),
            );
            let mut at_time = BTreeMap::<i64, Vec<&Picture>>::new();
            for picture in &pictures {
                at_time
                    .entry(picture.props().pts)
                    .or_default()
                    .push(picture);
            }
            assert_eq!(at_time.len(), pts.len());
            for (filter, composite_sha256) in filters {
                let mut output = Vec::new();
                let mut compositor =
                    AtlasCompositor::new(DecodeLimits::default()).with_resampling_filter(filter);
                for (&time, group) in &at_time {
                    assert_eq!(group.len(), 2);
                    let reversed = [group[1], group[0]];
                    let canvas = compositor
                        .compose(global_layout(reversed[0]), time, &reversed)
                        .expect("compose");
                    assert_eq!((canvas.width(), canvas.height()), (144, 64));
                    assert_eq!(canvas.pts(), time);
                    assert_eq!(canvas.bit_depth(), depth);
                    canvas.write_raw(&mut output).expect("write composite");
                }
                assert_eq!(
                    sha256_hex(&output),
                    composite_sha256,
                    "{filename}, {filter:?}, {width} threads"
                );
            }
            for &(layer, native_sha256) in native {
                let mut after_compose = Vec::new();
                for picture in pictures
                    .iter()
                    .filter(|p| p.extended_layer_id().get() == layer)
                {
                    append_raw(picture, &mut after_compose);
                }
                assert_eq!(sha256_hex(&after_compose), native_sha256);
                let options = DecodeOptions::default().with_extended_layer_selection(
                    ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(layer)),
                );
                let mut batch = Vec::new();
                context
                    .decode_raw_bytes(&bytes, options, &mut batch)
                    .expect("batch decode");
                assert_eq!(batch, after_compose);
            }
        }
    }
}

#[test]
fn separate_target_decoders_compose_matching_atlas_snapshots() {
    let bytes = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
    );
    let times = [0, 1, 2, 3];
    let [alpha, texture] = [3, 7].map(|id| {
        let settings = DecoderSettings::default()
            .with_threads(ThreadCount::from(1usize))
            .with_extended_layer_selection(ExtendedLayerSelection::Target(
                ExtendedLayerId::from_bits(id),
            ));
        let pictures = decode_timed(bytes, &times, &settings);
        assert_eq!(pictures.len(), times.len());
        assert!(pictures.iter().all(|p| p.extended_layer_id().get() == id));
        pictures
    });
    let mut compositor = AtlasCompositor::new(DecodeLimits::default());
    let mut output = Vec::new();
    for ((alpha, texture), time) in alpha.iter().zip(&texture).zip(times) {
        let layout = global_layout(alpha);
        assert!(!Arc::ptr_eq(layout, global_layout(texture)));
        compositor
            .compose(layout, time, &[alpha, texture])
            .expect("compose independently decoded layers")
            .write_raw(&mut output)
            .expect("write composite");
    }
    assert_eq!(sha256_hex(&output), ALPHA_8_SHA256);
    assert!(matches!(
        compositor.compose(global_layout(&alpha[0]), 2, &[&alpha[2], &texture[2]]),
        Err(AtlasCompositionError::StaleLayout(3))
    ));
}

#[test]
fn missing_duplicate_stale_and_oversized_groups_return_typed_errors() {
    let bytes = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
    );
    let settings = DecoderSettings::default().with_threads(ThreadCount::from(1usize));
    let pics = decode_timed(bytes, &[0, 1, 2, 3], &settings);
    let first = global_layout(&pics[0]);
    let mut compositor = AtlasCompositor::new(DecodeLimits::default());
    assert!(matches!(
        compositor.compose(first, 0, &[&pics[0]]),
        Err(AtlasCompositionError::MissingPicture(7))
    ));
    assert!(matches!(
        compositor.compose(first, 0, &[&pics[0], &pics[0]]),
        Err(AtlasCompositionError::UnexpectedPicture(3))
    ));
    assert!(matches!(
        compositor.compose(first, 0, &[&pics[0], &pics[3]]),
        Err(AtlasCompositionError::TimestampMismatch(7))
    ));
    assert!(matches!(
        compositor.compose(first, 2, &[&pics[4], &pics[5]]),
        Err(AtlasCompositionError::StaleLayout(3))
    ));
    let mut limited = AtlasCompositor::new(
        DecodeLimits::default().with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(100)),
    );
    assert!(matches!(
        limited.compose(first, 0, &[&pics[0], &pics[1]]),
        Err(AtlasCompositionError::Limit(_))
    ));
    assert!(compositor.compose(first, 0, &[&pics[0], &pics[1]]).is_ok());
}
