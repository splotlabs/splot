// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming `Decoder` tests compare pictures with the raw batch output.

#![expect(clippy::unwrap_used, clippy::panic)]

mod common;

use std::sync::{Arc, Mutex};

use common::{ChunkedReader, context, pictures_to_raw, temporal_units};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::stream_reader::is_random_access_point;
use splot_core::types::ObuType;
use splot_decode::{
    BaseQuantizerOrigin, CodedFrameEvent, DataProps, DecodeError, DecodeOptions, Decoder,
    DecoderSettings, DecoderStateError, EmbeddedLayerSelection, FilmGrainState, FrameDelay,
    FrameType, Picture, PictureFrame, PictureSamples, PlaneId, ReferenceFrameEvent,
    ReferenceMappingOrigin, ReferenceSlotState, SendStatus, ThreadCount, Y4mFrameRate,
};
use splot_recon::{
    DecodedFrame, PlaneSize, ReconSample, Y4mError, Y4mFrameFormat, Y4mStreamHeader, Y4mWriter,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $name))
    };
}

macro_rules! bru {
    ($name:literal, $kind:literal, $frames:expr, $pair:expr, $rec:expr, $mat:expr) => {
        BruCase {
            name: $name,
            kind: $kind,
            bytes: include_bytes!(concat!(
                "../../../tests/conformance/vectors/valid/",
                $name,
                ".ivf"
            )),
            frames: $frames,
            inactive_pair: $pair,
            recover: $rec,
            in_matrix: $mat,
        }
    };
}

const MULTIREF: &[u8] = fixture!("syn-3frame-multiref-64x64.ivf");
const EIGHT_FRAME: &[u8] = fixture!("syn-8frame-opfl-refine-all-64x64-q120.ivf");
const SEF_FAMILIES: &[u8] = fixture!("syn-frame-sef-families-64x64.ivf");
const TIP_FAMILIES: &[u8] = fixture!("syn-frame-tip-families-64x64.ivf");
const BRIDGE: &[u8] = fixture!("syn-bridge-celu-64x64.ivf");
const TEN_BIT_INTER: &[u8] = fixture!("syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf");
const CROP: &[u8] = fixture!("syn-crop-intra-64x64-q80.ivf");
const FILM_GRAIN: &[u8] = fixture!("syn-filmgrain-intra-64x64.ivf");
const BRU_INACTIVE_REFRESH_8BIT: &[u8] = fixture!("syn-bru-inactive-refresh-8bit.ivf");
const BRU_INACTIVE_REFRESH_10BIT: &[u8] = fixture!("syn-bru-inactive-refresh-10bit.ivf");
const BRU_INACTIVE_FILMGRAIN_8BIT: &[u8] = fixture!("syn-bru-inactive-filmgrain-8bit.ivf");

const CORE_FIXTURES: &[&[u8]] = &[
    MULTIREF,
    EIGHT_FRAME,
    SEF_FAMILIES,
    TIP_FAMILIES,
    BRIDGE,
    TEN_BIT_INTER,
    CROP,
    FILM_GRAIN,
    BRU_INACTIVE_FILMGRAIN_8BIT,
];

struct BruCase {
    name: &'static str,
    kind: &'static str,
    bytes: &'static [u8],
    frames: usize,
    inactive_pair: Option<(usize, usize)>,
    recover: bool,
    in_matrix: bool,
}

const BRU_CASES: &[BruCase] = &[
    bru!(
        "syn-bru-inactive-frame-128x64-q220",
        "BRU",
        5,
        Some((2, 4)),
        false,
        true
    ),
    bru!(
        "syn-bru-inactive-refresh-8bit",
        "BRU",
        8,
        Some((3, 5)),
        false,
        true
    ),
    bru!(
        "syn-bru-inactive-refresh-10bit",
        "BRU",
        8,
        Some((3, 5)),
        false,
        true
    ),
    bru!(
        "syn-bru-inactive-block-use-8bit",
        "BRU",
        8,
        Some((3, 5)),
        false,
        false
    ),
    bru!(
        "syn-bru-inactive-block-use-10bit",
        "BRU",
        8,
        Some((3, 5)),
        false,
        false
    ),
    bru!("syn-bru-inter-128x64-q220", "BRU", 5, None, false, true),
    bru!(
        "syn-bru-multitile-256x128-q220",
        "BRU",
        6,
        None,
        false,
        true
    ),
    bru!(
        "syn-bru-lr-stripe-wienerns-8bit",
        "BRU+LR",
        6,
        None,
        true,
        true
    ),
    bru!(
        "syn-bru-lr-stripe-wienerns-10bit",
        "BRU+LR",
        6,
        None,
        false,
        true
    ),
    bru!(
        "syn-bru-lr-stripe-pcwiener-8bit",
        "BRU+LR",
        6,
        None,
        true,
        true
    ),
    bru!(
        "syn-bru-lr-stripe-pcwiener-10bit",
        "BRU+LR",
        6,
        None,
        false,
        true
    ),
    bru!(
        "syn-bru-lr-multitile-cross-8bit",
        "BRU+LR",
        6,
        None,
        false,
        true
    ),
    bru!(
        "syn-bru-lr-multitile-isolated-8bit",
        "BRU+LR",
        6,
        None,
        false,
        true
    ),
    bru!("syn-bru-gdf-block-8bit", "BRU+GDF", 6, None, true, true),
    bru!("syn-bru-gdf-block-10bit", "BRU+GDF", 6, None, true, true),
    bru!("syn-bru-gdf-frame-8bit", "BRU+GDF", 6, None, false, false),
    bru!("syn-bru-gdf-frame-10bit", "BRU+GDF", 6, None, false, false),
    bru!("syn-bru-gdf-lr-10bit", "BRU+GDF", 6, None, false, false),
    bru!("syn-bru-gdf-lr-8bit", "BRU+GDF", 6, None, true, true),
    bru!(
        "syn-bru-gdf-multitile-8bit",
        "BRU+GDF",
        6,
        None,
        false,
        true
    ),
    bru!(
        "syn-bru-local-intrabc-8bit",
        "BRU+local-IntraBC",
        6,
        None,
        true,
        false
    ),
    bru!(
        "syn-bru-local-intrabc-10bit",
        "BRU+local-IntraBC",
        6,
        None,
        true,
        false
    ),
    bru!(
        "syn-bru-local-intrabc-multitile-8bit",
        "BRU+local-IntraBC",
        6,
        None,
        true,
        false
    ),
    bru!(
        "syn-bru-local-intrabc-lr-8bit",
        "BRU+local-IntraBC",
        6,
        None,
        true,
        false
    ),
    bru!(
        "syn-bru-local-intrabc-gdf-8bit",
        "BRU+local-IntraBC",
        6,
        None,
        true,
        false
    ),
];

fn matrix_fixtures() -> impl Iterator<Item = &'static [u8]> {
    CORE_FIXTURES
        .iter()
        .copied()
        .chain(BRU_CASES.iter().filter(|c| c.in_matrix).map(|c| c.bytes))
}

fn units(stream: &[u8]) -> Vec<Vec<u8>> {
    temporal_units(stream)
        .into_iter()
        .filter(|u| !u.is_empty())
        .collect()
}

fn decoder(threads: usize, frame_delay: usize) -> Decoder {
    Decoder::new(
        DecoderSettings::default()
            .with_threads(ThreadCount::from(threads))
            .with_frame_delay(FrameDelay::from(frame_delay)),
    )
    .unwrap()
}

fn grain_decoder(threads: usize, skip: bool) -> Decoder {
    Decoder::new(
        DecoderSettings::default()
            .with_threads(ThreadCount::from(threads))
            .with_skip_film_grain(skip),
    )
    .unwrap()
}

fn decode(dec: &mut Decoder, u: &[Vec<u8>], props: impl Fn(usize) -> DataProps) -> Vec<Picture> {
    let mut pics = Vec::new();
    for (idx, unit) in u.iter().enumerate() {
        while dec.send_data(unit, props(idx)).unwrap() == SendStatus::Full {
            pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
        }
        pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
    }
    dec.drain();
    pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
    pics
}

fn decode_default(dec: &mut Decoder, u: &[Vec<u8>]) -> Vec<Picture> {
    decode(dec, u, |_| DataProps::default())
}

fn decode_indexed(dec: &mut Decoder, u: &[Vec<u8>]) -> Vec<Picture> {
    decode(dec, u, |i| DataProps::default().with_user_data(i as u64))
}

fn batch_raw(bytes: &[u8]) -> Vec<u8> {
    batch_raw_with(bytes, &DecodeOptions::default())
}

fn batch_raw_with(bytes: &[u8], options: &DecodeOptions) -> Vec<u8> {
    let mut out = Vec::new();
    context(1, 1)
        .decode_raw_bytes(bytes, *options, &mut out)
        .unwrap();
    out
}

fn luma_storage(picture: &Picture) -> usize {
    match picture.plane(PlaneId::Y) {
        Some(PictureSamples::Eight(luma)) => luma.samples().as_ptr() as usize,
        Some(PictureSamples::Ten(luma)) => luma.samples().as_ptr() as usize,
        None => panic!("a luma plane"),
    }
}

fn with_film_grain(pictures: &[Picture]) -> Vec<Picture> {
    pictures
        .iter()
        .map(|p| p.apply_film_grain().unwrap())
        .collect()
}

fn decode_waiting(dec: &mut Decoder, u: &[Vec<u8>]) -> (Vec<Picture>, Vec<usize>) {
    let (mut pics, mut counts) = (Vec::new(), Vec::new());
    for unit in u {
        while dec.send_data(unit, DataProps::default()).unwrap() == SendStatus::Full {
            pics.extend(dec.wait_picture().unwrap());
        }
        pics.extend(core::iter::from_fn(|| dec.wait_picture().unwrap()));
        counts.push(pics.len());
    }
    dec.drain();
    pics.extend(core::iter::from_fn(|| dec.wait_picture().unwrap()));
    (pics, counts)
}

fn stream_decode_until_error(dec: &mut Decoder, u: &[Vec<u8>]) -> bool {
    for (idx, unit) in u.iter().enumerate() {
        let props = DataProps::default().with_pts(i64::try_from(idx).unwrap_or_default());
        loop {
            match dec.send_data(unit, props) {
                Ok(SendStatus::Full) => while let Ok(Some(_)) = dec.get_picture() {},
                Ok(SendStatus::Accepted) => break,
                Err(_) => return true,
            }
            if dec.get_picture().is_err() {
                return true;
            }
        }
    }
    dec.drain();
    loop {
        match dec.get_picture() {
            Ok(Some(_)) => {}
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

type QuantCase<'a> = (&'a [u8], &'a [(u16, BaseQuantizerOrigin)]);

#[expect(
    clippy::large_types_passed_by_value,
    reason = "matches Decoder::new_with_coded_frame_observer signature"
)]
fn coded_observer_decoder(
    settings: DecoderSettings,
) -> (Decoder, Arc<Mutex<Vec<CodedFrameEvent>>>) {
    let evs = Arc::new(Mutex::new(Vec::new()));
    let obs = Arc::clone(&evs);
    let dec = Decoder::new_with_coded_frame_observer(settings, move |ev| {
        obs.lock().unwrap().push(ev);
    })
    .unwrap();
    (dec, evs)
}

fn ref_observer_decoder(threads: usize) -> (Decoder, Arc<Mutex<Vec<ReferenceFrameEvent>>>) {
    let evs = Arc::new(Mutex::new(Vec::new()));
    let obs = Arc::clone(&evs);
    let dec = Decoder::new_with_reference_observer(
        DecoderSettings::default().with_threads(ThreadCount::from(threads)),
        move |ev| obs.lock().unwrap().push(ev),
    )
    .unwrap();
    (dec, evs)
}

fn take_events<T>(evs: &Arc<Mutex<Vec<T>>>) -> Vec<T> {
    core::mem::take(&mut *evs.lock().unwrap())
}

#[test]
fn borrowed_frames_and_film_grain_api() {
    fn write_frame<T: ReconSample>(
        frame: &DecodedFrame<T>,
        raw: &mut Vec<u8>,
        y4m: &mut Y4mWriter<Vec<u8>>,
    ) -> String {
        let start = raw.len();
        frame.write_raw(raw).unwrap();
        y4m.write_frame(frame).unwrap();
        common::sha256_hex(&raw[start..])
    }
    let ps = |w, h| PlaneSize::new(w, h).unwrap();
    let ctx = context(1, 1);
    let rate = Y4mFrameRate::new(24_000, 1001).unwrap();
    for (fixture, skip_grain) in [
        (CROP, true),
        (TEN_BIT_INTER, true),
        (SEF_FAMILIES, true),
        (FILM_GRAIN, true),
        (FILM_GRAIN, false),
    ] {
        let opts = DecodeOptions::default()
            .with_skip_film_grain(skip_grain)
            .with_y4m_frame_rate_override(Some(rate));
        let pics = decode_default(&mut grain_decoder(1, skip_grain), &units(fixture));
        let f0 = &pics[0];
        let fmt = Y4mFrameFormat::new(
            ps(f0.width(), f0.height()),
            f0.bit_depth(),
            f0.pixel_format(),
        );
        let mut y4m = Y4mWriter::new(Vec::new(), Y4mStreamHeader::new(fmt, rate)).unwrap();
        let mut raw = Vec::new();
        let hashes: Vec<_> = pics
            .iter()
            .map(|p| match p.decoded_frame().unwrap() {
                PictureFrame::Eight(f) => write_frame(f, &mut raw, &mut y4m),
                PictureFrame::Ten(f) => write_frame(f, &mut raw, &mut y4m),
            })
            .collect();
        assert_eq!(raw, batch_raw_with(fixture, &opts));
        let mut exp_y4m = Vec::new();
        ctx.decode_y4m_bytes(fixture, opts, &mut exp_y4m).unwrap();
        assert_eq!(y4m.into_inner(), exp_y4m);
        if skip_grain {
            let rep = ctx
                .decode_frame_report_bytes(fixture, opts, common::picture_digest)
                .unwrap();
            let exp: Vec<_> = rep.frames.iter().map(|e| e.value.as_str()).collect();
            assert_eq!(hashes, exp);
        }
    }

    let pics = decode_default(&mut decoder(1, 1), &units(CROP));
    let PictureFrame::Eight(f8) = pics[0].decoded_frame().unwrap() else {
        panic!("an eight-bit frame");
    };
    let vis = f8.visible_luma_rect();
    assert_eq!(
        (vis.x(), vis.y(), vis.size(), f8.coded_luma_size()),
        (2, 2, ps(60, 60), ps(64, 64))
    );
    assert_eq!(f8.y().samples().as_ptr() as usize, luma_storage(&pics[0]));

    let padded = fixture!("syn-mrl-padded-422-68x68-10bit-q120.ivf");
    let pics = decode_default(&mut decoder(1, 1), &units(padded));
    let PictureFrame::Ten(f10) = pics[0].decoded_frame().unwrap() else {
        panic!("a ten-bit frame");
    };
    assert_eq!(
        (f10.coded_luma_size(), f10.info().storage_luma_size()),
        (ps(68, 68), ps(72, 72))
    );
    assert_eq!(f10.y().samples().as_ptr() as usize, luma_storage(&pics[0]));
    let mut buf = [0; 64];
    let mut y4m =
        Y4mWriter::from_frame(buf.as_mut_slice(), f10, Y4mFrameRate::new(30, 1).unwrap()).unwrap();
    assert!(matches!(
        y4m.write_frame(f10),
        Err(Y4mError::Io { source }) if source.kind() == std::io::ErrorKind::WriteZero
    ));
    assert_eq!(y4m.frames_written(), 0);

    let (fg_units, grained) = (units(FILM_GRAIN), batch_raw(FILM_GRAIN));
    let clean = batch_raw_with(
        FILM_GRAIN,
        &DecodeOptions::default().with_skip_film_grain(true),
    );
    assert!(clean != grained, "the fixture's grain changes no sample");
    for threads in [1, 4] {
        let mut dec = grain_decoder(threads, true);
        let pics = decode_default(&mut dec, &fg_units);
        drop(dec);
        assert!(
            pics.iter()
                .all(|p| p.has_film_grain() && p.film_grain_state() == FilmGrainState::Pending)
        );
        assert!(pictures_to_raw(&pics) == clean);
        let (pics, applied) = std::thread::spawn(move || {
            let applied = with_film_grain(&pics);
            for (orig, app) in pics.iter().zip(&applied) {
                assert_eq!(orig.provenance(), app.provenance());
            }
            (pics, applied)
        })
        .join()
        .unwrap();
        assert!(
            applied
                .iter()
                .all(|p| p.has_film_grain() && p.film_grain_state() == FilmGrainState::Applied)
        );
        assert!(pictures_to_raw(&applied) == grained);
        assert!(pictures_to_raw(&pics) == clean, "grain changed its source");
        let reapplied = with_film_grain(&applied);
        assert!(
            reapplied
                .iter()
                .all(|p| p.film_grain_state() == FilmGrainState::Applied)
        );
        assert!(pictures_to_raw(&reapplied) == grained);
    }

    for (fixture, has_grain, state) in [
        (FILM_GRAIN, true, FilmGrainState::Applied),
        (MULTIREF, false, FilmGrainState::None),
    ] {
        let pics = decode_default(&mut decoder(1, 1), &units(fixture));
        assert!(!pics.is_empty());
        for (pic, app) in pics.iter().zip(with_film_grain(&pics)) {
            assert_eq!(
                (pic.has_film_grain(), app.has_film_grain()),
                (has_grain, has_grain)
            );
            assert_eq!(
                (pic.film_grain_state(), app.film_grain_state()),
                (state, state)
            );
            assert_eq!(luma_storage(pic), luma_storage(&app));
        }
    }
}

#[test]
fn coded_frame_observer_quantizer_and_provenance() {
    use BaseQuantizerOrigin::{Derived as D, Inherited as I, Signaled as S};
    let (mut dec, events) = coded_observer_decoder(
        DecoderSettings::default()
            .with_threads(ThreadCount::from(4))
            .with_frame_delay(FrameDelay::from(4)),
    );
    let pics = decode(&mut dec, &units(BRIDGE), |_| {
        DataProps::default().with_user_data(17)
    });
    assert_eq!(pics.len(), 2);
    assert!(pictures_to_raw(&pics) == batch_raw(BRIDGE));
    let frames: Vec<_> = take_events(&events)
        .iter()
        .map(|ev| match ev {
            CodedFrameEvent::Frame {
                coded,
                sequence_header: sh,
                ..
            } => {
                assert_eq!(
                    (coded.user_data, sh.user_data, sh.offset.get()),
                    (17, 17, 3)
                );
                coded.offset.get()
            }
            _ => panic!("Expected a coded frame."),
        })
        .collect();
    assert_eq!(frames, [27, 41, 46]);
    assert!(
        pics.iter()
            .all(|p| frames.contains(&p.provenance().coded.offset.get()))
    );
    dec.flush();

    let multi_tg = fixture!("syn-multi-tile-group-intra-256x128.ivf");
    let pics = decode(&mut dec, &units(multi_tg), |idx| {
        DataProps::default().with_user_data(23 + idx as u64)
    });
    let actual = take_events(&events);
    assert_eq!((pics.len(), actual.len()), (3, 6));
    assert!(pictures_to_raw(&pics) == batch_raw(multi_tg));
    for (idx, (pair, pic)) in actual.chunks_exact(2).zip(&pics).enumerate() {
        let prov = pic.provenance();
        assert!(matches!(
            pair,
            [
                CodedFrameEvent::Frame { coded, sequence_header, .. },
                CodedFrameEvent::Continuation { coded: owner, obu, .. },
            ] if *coded == prov.coded
                && *sequence_header == prov.sequence_header
                && owner == coded
                && coded.user_data == 23 + idx as u64
                && coded.offset.get() == 25
                && obu.user_data == coded.user_data
                && obu.offset.get() == [189, 200, 190][idx]
        ));
    }

    let (mut q_dec, q_events) = coded_observer_decoder(DecoderSettings::default());
    let q_cases: [QuantCase<'_>; 4] = [
        (BRIDGE, &[(21, S), (21, I), (57, S)]),
        (
            TIP_FAMILIES,
            &[
                (166, S),
                (118, S),
                (164, S),
                (187, S),
                (210, S),
                (176, D),
                (170, D),
                (141, D),
                (153, D),
                (130, D),
                (124, D),
                (185, S),
                (152, D),
            ],
        ),
        (
            BRU_INACTIVE_REFRESH_10BIT,
            &[
                (234, S),
                (268, S),
                (268, S),
                (268, S),
                (268, S),
                (268, I),
                (268, S),
                (268, S),
            ],
        ),
        (
            fixture!("syn-luma-palette2-row-mono-16x16-q0.ivf"),
            &[(0, S)],
        ),
    ];
    for (fixture, expected) in q_cases {
        q_dec.flush();
        decode_default(&mut q_dec, &units(fixture));
        let got: Vec<_> = take_events(&q_events)
            .into_iter()
            .filter_map(|ev| match ev {
                CodedFrameEvent::Frame { base_quantizer, .. } => {
                    Some(base_quantizer.map(|q| (q.index, q.origin)))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            got,
            expected
                .iter()
                .map(|&(i, o)| Some((u32::from(i), o)))
                .collect::<Vec<_>>()
        );
    }

    let derived_units = units(fixture!("syn-mlayer2-derived-sef-8bit.obu"));
    for sel in [
        EmbeddedLayerSelection::All,
        EmbeddedLayerSelection::BASE_ONLY,
    ] {
        let (mut d, evs) =
            coded_observer_decoder(DecoderSettings::default().with_embedded_layer_selection(sel));
        let pics = decode_indexed(&mut d, &derived_units);
        let frames: Vec<_> = take_events(&evs)
            .into_iter()
            .filter_map(|ev| match ev {
                CodedFrameEvent::Frame {
                    coded,
                    embedded_layer_id,
                    ..
                } => Some((coded, embedded_layer_id)),
                _ => None,
            })
            .collect();
        assert!(!frames.is_empty());
        if sel == EmbeddedLayerSelection::All {
            let locs: Vec<_> = frames
                .iter()
                .map(|(c, _)| (c.user_data, c.offset.get()))
                .collect();
            assert_eq!(
                (locs.as_slice(), pics.len()),
                (&[(0, 44), (0, 769), (1, 4)][..], 4)
            );
        } else {
            assert!(frames.iter().all(|(_, layer)| layer.get() == 0));
        }
    }

    for (threads, delay) in [(1, 1), (4, 4)] {
        let mut d = decoder(threads, delay);
        for token in [17, u64::MAX - 1] {
            let pics = decode(&mut d, &derived_units, |i| {
                DataProps::default().with_user_data(token + i as u64)
            });
            let expected = [
                ((token, 44), (token, 44)),
                ((token, 769), (token, 769)),
                ((token, 44), (token + 1, 541)),
                ((token + 1, 4), (token + 1, 545)),
            ];
            assert_eq!(pics.len(), expected.len());
            d.flush();
            for (pic, (coded, display)) in pics.iter().zip(expected) {
                let p = pic.provenance();
                assert_eq!((p.coded.user_data, p.coded.offset.get()), coded);
                assert_eq!(
                    (
                        p.display.user_data,
                        p.display.offset.get(),
                        pic.props().user_data
                    ),
                    (display.0, display.1, display.0)
                );
                assert_eq!(
                    (p.sequence_header.user_data, p.sequence_header.offset.get()),
                    (token, 18)
                );
            }
        }
    }

    let four_units = units(fixture!("syn-msdo-four-streams-obu-order.obu"));
    let seqs = parse_annex_b_obus(&four_units[0]).unwrap();
    let pics = decode_indexed(&mut decoder(4, 4), &four_units);
    assert_eq!(pics.len(), 12);
    for pic in pics {
        let prov = pic.provenance();
        assert_eq!(prov.coded, prov.display);
        let seq = seqs
            .iter()
            .find(|o| {
                o.header.obu_type == ObuType::SequenceHeader
                    && o.header.extended_layer_id == pic.extended_layer_id()
            })
            .unwrap();
        assert_eq!(
            (prov.sequence_header.user_data, prov.sequence_header.offset),
            (0, seq.offset)
        );
    }

    for fixture in [MULTIREF, EIGHT_FRAME, SEF_FAMILIES] {
        let u = units(fixture);
        let props = |i: usize| {
            DataProps::default()
                .with_pts(i as i64 * 1000)
                .with_duration(1000)
                .with_user_data(i as u64)
        };
        let pics = decode(&mut decoder(4, 4), &u, props);
        assert!(!pics.is_empty());
        for pic in &pics {
            let idx = usize::try_from(pic.props().user_data).unwrap();
            assert!(idx < u.len() && pic.props() == props(idx));
        }
    }
}

#[test]
fn pictures_match_the_batch_raw_output_at_every_width_and_depth() {
    for fixture in matrix_fixtures() {
        let (expected, u) = (batch_raw(fixture), units(fixture));
        for (threads, delay) in [(1, 1), (2, 2), (4, 1), (4, 4), (8, 8)] {
            let pics = decode_default(&mut decoder(threads, delay), &u);
            assert!(
                pictures_to_raw(&pics) == expected,
                "{threads}t d={delay} diverged"
            );
        }
    }
}

#[test]
fn held_pictures_neither_stall_the_decoder_nor_change_its_output() {
    let sequence = units(EIGHT_FRAME);
    let all_units: Vec<_> = sequence
        .iter()
        .cycle()
        .take(8 * sequence.len())
        .cloned()
        .collect();
    let expected = pictures_to_raw(&decode_default(&mut decoder(1, 1), &all_units));
    for (threads, frame_delay) in [(1, 1), (4, 4)] {
        let held = decode_indexed(&mut decoder(threads, frame_delay), &all_units);
        assert!(held.len() > 2 * 16 + frame_delay + 1);
        for picture in &held {
            let prov = picture.provenance();
            let unit = prov.coded.user_data;
            let seq_len = sequence.len() as u64;
            assert_eq!(prov.sequence_header.user_data, unit - unit % seq_len);
            assert_eq!(prov.sequence_header.offset.get(), 3);
        }
        assert!(
            pictures_to_raw(&held) == expected,
            "held pictures changed the output"
        );
    }
}

#[test]
fn a_dropped_picture_gives_its_storage_back_to_the_decoder() {
    let pooled = fixture!("syn-4frame-inter-skip-chroma-256x128.ivf");
    let all_units: Vec<Vec<u8>> = (0..8).flat_map(|_| units(pooled)).collect();
    let mut dec = decoder(1, 1);
    let (mut seen, mut reused) = (Vec::new(), false);
    for unit in &all_units {
        assert_eq!(
            dec.send_data(unit, DataProps::default()).unwrap(),
            SendStatus::Accepted
        );
        while let Some(picture) = dec.get_picture().unwrap() {
            let Some(PictureSamples::Eight(luma)) = picture.plane(PlaneId::Y) else {
                panic!("an eight-bit luma plane");
            };
            let address = luma.samples().as_ptr() as usize;
            reused |= seen.contains(&address);
            seen.push(address);
        }
    }
    assert!(
        reused,
        "no decoded picture reused a dropped picture's storage"
    );
}

#[test]
fn decoder_lifecycle_errors_flush_frame_types_and_simd_policy() {
    let dp = DataProps::default();
    assert!(matches!(
        Decoder::new(
            DecoderSettings::default().with_frame_delay(FrameDelay::from_count_or_auto(usize::MAX))
        ),
        Err(DecodeError::QueueReservation { .. })
    ));

    let (eight_units, eight_raw) = (units(EIGHT_FRAME), batch_raw(EIGHT_FRAME));
    let mut dec = decoder(1, 1);
    let (mut full, mut count) = (0, 0);
    for unit in &eight_units {
        while dec.send_data(unit, dp).unwrap() == SendStatus::Full {
            full += 1;
            count += usize::from(dec.get_picture().unwrap().is_some());
        }
    }
    dec.drain();
    while dec.get_picture().unwrap().is_some() {
        count += 1;
    }
    assert!(full > 0 && count == eight_raw.len() / (64 * 64 * 3 / 2));

    let mut dec = decoder(2, 2);
    for data in [&units(FILM_GRAIN)[0][..], &[0x01, 0x08, 0x05, 0x10]] {
        assert_eq!(dec.send_data(data, dp).unwrap(), SendStatus::Accepted);
    }
    dec.drain();
    assert_eq!(
        pictures_to_raw(&[dec.get_picture().unwrap().unwrap()]),
        batch_raw(FILM_GRAIN)
    );
    assert!(!matches!(
        dec.get_picture().unwrap_err(),
        DecodeError::State { .. }
    ));

    let mut dec = decoder(2, 2);
    assert_eq!(
        dec.send_data(&[0x01, 0x08, 0x05, 0x10], dp).unwrap(),
        SendStatus::Accepted
    );
    dec.drain();
    assert!(!matches!(
        dec.get_picture().unwrap_err(),
        DecodeError::State { .. }
    ));
    assert!(matches!(
        dec.get_picture(),
        Err(DecodeError::State {
            source: DecoderStateError::Failed
        })
    ));
    assert!(matches!(
        dec.send_data(&[0x01, 0x08], dp),
        Err(DecodeError::State { .. })
    ));

    for threads in [1, 4] {
        let mut d = decoder(threads, 4);
        for unit in eight_units.iter().take(3) {
            let _ = d.send_data(unit, dp).unwrap();
        }
        drop(d);
    }

    for (threads, delay) in [(1, 1), (4, 4)] {
        let mut d = decoder(threads, delay);
        for unit in &eight_units[..4] {
            while d.send_data(unit, dp).unwrap() == SendStatus::Full {
                d.get_picture().unwrap();
            }
        }
        d.flush();
        assert!(d.wait_picture().unwrap().is_none());
        assert_eq!(
            pictures_to_raw(&decode_default(&mut d, &eight_units)),
            eight_raw
        );
        d.flush();
        let _ = d.send_data(&eight_units[1], dp).unwrap();
        assert!(d.wait_picture().is_err());
        d.flush();
        assert_eq!(
            pictures_to_raw(&decode_default(&mut d, &eight_units)),
            eight_raw
        );
    }

    let multiref_units = units(MULTIREF);
    let types: Vec<_> = decode_default(&mut decoder(1, 1), &multiref_units)
        .iter()
        .map(Picture::frame_type)
        .collect();
    assert_eq!(types[0], Some(FrameType::Key));
    assert!(types[1..].iter().all(|&k| k == Some(FrameType::Inter)));

    #[cfg(target_arch = "x86_64")]
    {
        use splot_decode::SimdPolicy;
        for policy in [
            Some(SimdPolicy::Neon),
            (!splot_core::simd::detect_capabilities().has_avx512()).then_some(SimdPolicy::Avx512),
        ]
        .into_iter()
        .flatten()
        {
            let err =
                Decoder::new(DecoderSettings::default().with_simd_policy(policy)).unwrap_err();
            assert!(
                matches!(err, DecodeError::UnsupportedBackend { .. }),
                "{err}"
            );
        }
    }
    let multiref_raw = batch_raw(MULTIREF);
    let mut dec = Decoder::new(DecoderSettings::default()).unwrap();
    let initial = dec.selected_backend();
    #[cfg(target_arch = "x86_64")]
    assert_eq!(
        initial,
        if splot_core::simd::detect_capabilities().has_avx512() {
            splot_decode::SelectedBackend::Avx512
        } else if splot_core::simd::detect_capabilities().has_avx2() {
            splot_decode::SelectedBackend::Avx2
        } else {
            splot_decode::SelectedBackend::Sse2
        }
    );
    #[cfg(target_arch = "aarch64")]
    assert_eq!(initial, splot_decode::SelectedBackend::Neon);
    for _ in 0..2 {
        let pics = decode_default(&mut dec, &multiref_units);
        assert_eq!(pictures_to_raw(&with_film_grain(&pics)), multiref_raw);
        assert_eq!(dec.selected_backend(), initial);
        dec.flush();
        assert_eq!(dec.selected_backend(), initial);
    }
}

#[test]
fn wait_picture_and_random_access_points() {
    for fixture in matrix_fixtures() {
        let (expected, u) = (batch_raw(fixture), units(fixture));
        let (_, serial) = decode_waiting(&mut decoder(1, 1), &u);
        assert!(serial[0] >= 1, "the key frame is out at once");
        for (threads, delay) in [(2, 2), (4, 1), (4, 4), (8, 8)] {
            let (pics, counts) = decode_waiting(&mut decoder(threads, delay), &u);
            assert_eq!(pictures_to_raw(&with_film_grain(&pics)), expected);
            assert_eq!(counts, serial, "threads={threads} frame_delay={delay}");
        }
        assert!(is_random_access_point(&u[0]));
        for unit in &u {
            let mut d = decoder(1, 1);
            let _ = d.send_data(unit, DataProps::default()).unwrap();
            assert_eq!(d.wait_picture().is_ok(), is_random_access_point(unit));
        }
    }
    assert!(!is_random_access_point(&[]) && !is_random_access_point(&[0xFF; 8]));
}

#[test]
fn bru_vectors_batch_streaming_grain_and_flush_recovery() {
    assert_ne!(
        batch_raw(BRU_CASES[11].bytes),
        batch_raw(BRU_CASES[12].bytes),
        "multitile cross-tile and isolated BRU+LR streams must produce distinct pixels"
    );
    for case in BRU_CASES {
        let (expected, stream_units) = (batch_raw(case.bytes), units(case.bytes));
        if let Some((src_idx, inactive_idx)) = case.inactive_pair {
            let fb = expected.len() / case.frames;
            assert_eq!(fb * case.frames, expected.len(), "{}", case.name);
            let src = &expected[src_idx * fb..(src_idx + 1) * fb];
            let inactive = &expected[inactive_idx * fb..(inactive_idx + 1) * fb];
            assert_eq!(
                inactive, src,
                "{}: inactive {inactive_idx} != {src_idx}",
                case.name
            );
            if case.frames > inactive_idx + 1 {
                assert_ne!(
                    &expected[(inactive_idx + 1) * fb..(inactive_idx + 2) * fb],
                    inactive,
                    "{}: next frame must differ",
                    case.name
                );
            }
        }
        for threads in [1, 3, 12] {
            let ctx = context(threads, threads.min(4));
            let (mut batch_out, mut chunked_out) = (Vec::new(), Vec::new());
            ctx.decode_raw_bytes(case.bytes, DecodeOptions::default(), &mut batch_out)
                .unwrap();
            assert_eq!(batch_out, expected, "{} batch {threads}t", case.name);
            ctx.decode_raw_reader(
                ChunkedReader::new(case.bytes, &[1, 3, 7, 13, 2]),
                DecodeOptions::default(),
                &mut chunked_out,
            )
            .unwrap();
            assert_eq!(chunked_out, expected, "{} chunked {threads}t", case.name);
            let mut dec = decoder(threads, threads.min(4));
            let pics = decode_default(&mut dec, &stream_units);
            assert_eq!(pics.len(), case.frames, "{}", case.name);
            assert_eq!(
                pictures_to_raw(&pics),
                expected,
                "{} stream {threads}t",
                case.name
            );
            dec.flush();
            dec.drain();
            assert!(dec.get_picture().unwrap().is_none());
            dec.flush();
            assert_eq!(
                pictures_to_raw(&decode_default(&mut dec, &stream_units)),
                expected,
                "{} ({}) repeated flush/drain {threads}t",
                case.name,
                case.kind
            );
        }
        if case.recover {
            let mut corrupted = stream_units.clone();
            let cut = corrupted[3].len() / 2;
            corrupted[3].truncate(cut.max(4));
            for threads in [1, 3] {
                let mut dec = decoder(threads, threads.min(4));
                assert!(
                    stream_decode_until_error(&mut dec, &corrupted),
                    "{}: truncated {} must error {threads}t",
                    case.name,
                    case.kind
                );
                dec.flush();
                dec.drain();
                while matches!(dec.get_picture(), Ok(Some(_)) | Err(_)) {}
                dec.flush();
                assert_eq!(
                    pictures_to_raw(&decode_default(&mut dec, &stream_units)),
                    expected,
                    "{}: flush recovery failed {threads}t",
                    case.name
                );
            }
        }
    }

    let (pre_grain, grained) = (
        batch_raw(BRU_INACTIVE_REFRESH_8BIT),
        batch_raw(BRU_INACTIVE_FILMGRAIN_8BIT),
    );
    let skipped = batch_raw_with(
        BRU_INACTIVE_FILMGRAIN_8BIT,
        &DecodeOptions::default().with_skip_film_grain(true),
    );
    assert_eq!(skipped, pre_grain);
    assert_ne!(grained, skipped);
    let fb = skipped.len() / 8;
    assert_eq!(fb * 8, skipped.len());
    assert_eq!(&skipped[5 * fb..6 * fb], &skipped[3 * fb..4 * fb]);
    assert_ne!(&grained[5 * fb..6 * fb], &skipped[5 * fb..6 * fb]);
    let fg_units = units(BRU_INACTIVE_FILMGRAIN_8BIT);
    for threads in [1, 3, 12] {
        let clean_pics = decode_default(&mut grain_decoder(threads, true), &fg_units);
        assert_eq!(pictures_to_raw(&clean_pics), skipped);
        assert!(clean_pics.iter().all(Picture::has_film_grain));
        let applied = with_film_grain(&clean_pics);
        assert_eq!(pictures_to_raw(&applied), grained);
        assert_eq!(pictures_to_raw(&clean_pics), skipped);
        assert_eq!(pictures_to_raw(&with_film_grain(&applied)), grained);
        assert_eq!(
            pictures_to_raw(&decode_default(
                &mut decoder(threads, threads.min(4)),
                &fg_units
            )),
            grained
        );
    }
}

#[test]
fn reference_observer_reports_slots_scaling_long_term_switch_and_bridge() {
    let retained = |state: ReferenceSlotState| match state {
        ReferenceSlotState::Retained(pic) => pic.provenance.coded,
        other => panic!("expected a retained reference, got {other:?}"),
    };
    let (mut dec, events) = ref_observer_decoder(4);
    let mut u = units(MULTIREF);
    u.push(u[0].clone());
    let pics = decode_indexed(&mut dec, &u);
    let evs = take_events(&events);
    let [key, inter, multi, reset] = evs.as_slice() else {
        panic!("expected four coded frames");
    };
    assert!(key.resets_sequence && key.mapping.is_none());
    assert!(
        key.before
            .slots
            .iter()
            .all(|s| *s == ReferenceSlotState::Empty)
    );
    assert_eq!(retained(key.after.slots[0]), key.frame.coded);
    assert!(
        key.after.slots[1..]
            .iter()
            .all(|s| *s == ReferenceSlotState::Invalid)
    );
    assert_eq!(
        (&inter.before.slots, inter.refresh_frame_flags),
        (&key.after.slots, 1 << 1)
    );
    assert_eq!(retained(inter.after.slots[1]), inter.frame.coded);
    let map = multi.mapping.as_ref().unwrap();
    assert_eq!(
        (map.origin, map.slots.as_slice(), multi.scaled_slots),
        (ReferenceMappingOrigin::Derived, &[0, 1][..], 0)
    );
    assert_eq!(
        (
            retained(multi.before.slots[0]),
            retained(multi.before.slots[1])
        ),
        (key.frame.coded, inter.frame.coded)
    );
    assert!(reset.resets_sequence && reset.before.slots == multi.after.slots);
    assert_eq!(retained(reset.after.slots[0]), reset.frame.coded);
    assert_ne!(reset.frame.sequence_header, key.frame.sequence_header);
    assert_eq!(pics.len(), evs.len());
    for (ev, pic) in evs.iter().zip(pics) {
        assert_eq!(ev.frame, pic.provenance());
    }

    let (mut dec, events) = ref_observer_decoder(1);
    let pics = decode_indexed(
        &mut dec,
        &units(fixture!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf")),
    );
    assert_eq!(pics.len(), 2);
    let evs = take_events(&events);
    let [key, scaled] = evs.as_slice() else {
        panic!("expected key and scaled frames");
    };
    assert_eq!((key.frame_size.width, key.frame_size.height), (64, 64));
    assert_eq!(
        (
            scaled.frame_size.width,
            scaled.frame_size.height,
            scaled.scaled_slots
        ),
        (51, 51, 1)
    );
    dec.flush();

    let pics = decode(
        &mut dec,
        &units(fixture!("syn-hidden-clk-ras-initial-tu-64x64.ivf")),
        |_| DataProps::default().with_user_data(2),
    );
    let evs = take_events(&events);
    let [hidden, ras] = evs.as_slice() else {
        panic!("expected hidden key and RAS frame");
    };
    assert_eq!(
        (
            pics.len(),
            pics[0].provenance(),
            ras.required_long_term_ids.as_slice()
        ),
        (1, ras.frame, &[0][..])
    );
    let ReferenceSlotState::Retained(reference) = ras.before.slots[0] else {
        panic!("expected in-band long-term reference in slot zero");
    };
    assert_eq!(
        (reference.long_term_id, reference.provenance),
        (Some(0), hidden.frame)
    );
    dec.flush();

    let switch_units = units(fixture!("syn-frame-switch-64x64.ivf"));
    let _ = decode_indexed(&mut dec, &switch_units);
    let evs = take_events(&events);
    let ev = evs.last().unwrap();
    assert_eq!(
        (ev.obu_type, ev.mapping.as_ref().unwrap().origin),
        (ObuType::Switch, ReferenceMappingOrigin::Signaled)
    );
    assert_eq!(
        ev.after
            .slots
            .iter()
            .filter(|s| matches!(s, ReferenceSlotState::Retained(_)))
            .count(),
        1
    );
    dec.flush();
    let _ = dec
        .send_data(&switch_units[1], DataProps::default())
        .unwrap();
    assert!(dec.wait_picture().is_err() && take_events(&events).is_empty());
    dec.flush();

    let pics = decode_indexed(&mut dec, &units(SEF_FAMILIES));
    let evs = take_events(&events);
    let sef = pics
        .iter()
        .find(|p| p.provenance().display != p.provenance().coded)
        .unwrap()
        .provenance();
    assert!(evs.iter().any(|e| e.frame.coded == sef.coded));
    assert!(evs.iter().all(|e| e.frame.coded != sef.display));
    dec.flush();

    let pics = decode_indexed(
        &mut dec,
        &units(fixture!("syn-bridge-single-picture-32x32.ivf")),
    );
    let evs = take_events(&events);
    let [key, bridge_ev] = evs.as_slice() else {
        panic!("expected key and single-picture bridge");
    };
    assert_eq!(pics.len(), 2);
    assert_eq!(
        (bridge_ev.obu_type, bridge_ev.bridge_slot),
        (ObuType::BridgeFrame, Some(0))
    );
    assert!(bridge_ev.mapping.is_none());
    let ReferenceSlotState::Retained(source) = bridge_ev.before.slots[0] else {
        panic!("expected an available bridge source");
    };
    assert_eq!(source.provenance, key.frame);
}
