// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Streaming `Decoder` tests compare pictures with the raw batch output.

#![expect(clippy::unwrap_used, clippy::panic, reason = "fails the test")]

mod common;

use std::sync::{Arc, Mutex};

use common::{ChunkedReader, context, pictures_to_raw as raw_of, raw_with, temporal_units};
use splot_core::annexb::parse_annex_b_obus;
use splot_core::stream_reader::is_random_access_point as is_rap;
use splot_core::types::ObuType;
use splot_decode::{
    BaseQuantizerOrigin as QO, CodedFrameEvent as CfEv, DataProps as Props, DecodeError as E,
    DecodeOptions as Opt, Decoder, DecoderSettings as Set, DecoderStateError,
    EmbeddedLayerSelection as EmbSel, FilmGrainState as FgSt, FrameDelay, FrameType, Picture,
    PictureFrame, PictureSamples, PlaneId, ReferenceFrameEvent as RefEv,
    ReferenceMappingOrigin as RmOrig, ReferenceSlotState as RSlot, SendStatus, ThreadCount,
    Y4mFrameRate,
};
use splot_recon::{
    DecodedFrame, PlaneSize, ReconSample, Y4mError, Y4mFrameFormat, Y4mStreamHeader, Y4mWriter,
};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }
macro_rules! bru {
    ($n:literal, $f:expr, $p:expr, $fl:expr) => {
        (
            $n,
            include_bytes!(concat!(
                "../../../tests/conformance/vectors/valid/syn-bru-",
                $n,
                ".ivf"
            )) as &[u8],
            $f,
            $p,
            $fl,
        )
    };
}

const REC: u8 = 1;
const MAT: u8 = 2;
const MULTIREF: &[u8] = fx!("syn-3frame-multiref-64x64.ivf");
const EIGHT_FRAME: &[u8] = fx!("syn-8frame-opfl-refine-all-64x64-q120.ivf");
const SEF_FAMILIES: &[u8] = fx!("syn-frame-sef-families-64x64.ivf");
const TIP_FAMILIES: &[u8] = fx!("syn-frame-tip-families-64x64.ivf");
const BRIDGE: &[u8] = fx!("syn-bridge-celu-64x64.ivf");
const TEN_BIT_INTER: &[u8] = fx!("syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf");
const CROP: &[u8] = fx!("syn-crop-intra-64x64-q80.ivf");
const FILM_GRAIN: &[u8] = fx!("syn-filmgrain-intra-64x64.ivf");
const BRU_INACT_8: &[u8] = fx!("syn-bru-inactive-refresh-8bit.ivf");
const BRU_INACT_10: &[u8] = fx!("syn-bru-inactive-refresh-10bit.ivf");
const BRU_FG_8: &[u8] = fx!("syn-bru-inactive-filmgrain-8bit.ivf");

const CORE_FIXTURES: &[&[u8]] = &[
    MULTIREF,
    EIGHT_FRAME,
    SEF_FAMILIES,
    TIP_FAMILIES,
    BRIDGE,
    TEN_BIT_INTER,
    CROP,
    FILM_GRAIN,
    BRU_FG_8,
];
type BruCase = (
    &'static str,
    &'static [u8],
    usize,
    Option<(usize, usize)>,
    u8,
);
const BRU_CASES: &[BruCase] = &[
    bru!("inactive-frame-128x64-q220", 5, Some((2, 4)), MAT),
    bru!("inactive-refresh-8bit", 8, Some((3, 5)), MAT),
    bru!("inactive-refresh-10bit", 8, Some((3, 5)), MAT),
    bru!("inactive-block-use-8bit", 8, Some((3, 5)), 0),
    bru!("inactive-block-use-10bit", 8, Some((3, 5)), 0),
    bru!("inter-128x64-q220", 5, None, MAT),
    bru!("multitile-256x128-q220", 6, None, MAT),
    bru!("lr-stripe-wienerns-8bit", 6, None, REC | MAT),
    bru!("lr-stripe-wienerns-10bit", 6, None, MAT),
    bru!("lr-stripe-pcwiener-8bit", 6, None, REC | MAT),
    bru!("lr-stripe-pcwiener-10bit", 6, None, MAT),
    bru!("lr-multitile-cross-8bit", 6, None, MAT),
    bru!("lr-multitile-isolated-8bit", 6, None, MAT),
    bru!("gdf-block-8bit", 6, None, REC | MAT),
    bru!("gdf-block-10bit", 6, None, REC | MAT),
    bru!("gdf-frame-8bit", 6, None, 0),
    bru!("gdf-frame-10bit", 6, None, 0),
    bru!("gdf-lr-10bit", 6, None, 0),
    bru!("gdf-lr-8bit", 6, None, REC | MAT),
    bru!("gdf-multitile-8bit", 6, None, MAT),
    bru!("local-intrabc-8bit", 6, None, REC),
    bru!("local-intrabc-10bit", 6, None, REC),
    bru!("local-intrabc-multitile-8bit", 6, None, REC),
    bru!("local-intrabc-lr-8bit", 6, None, REC),
    bru!("local-intrabc-gdf-8bit", 6, None, REC),
];

helpers! {
    fn units(s: &[u8]) -> Vec<Vec<u8>> { temporal_units(s).into_iter().filter(|u| !u.is_empty()).collect() }
    fn set_td(t: usize, d: usize) -> Set { Set::default().with_threads(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(d)) }
    fn dec_td(t: usize, d: usize) -> Decoder { Decoder::new(set_td(t, d)).unwrap() }
    fn grain_dec(t: usize, skip: bool) -> Decoder { Decoder::new(Set::default().with_threads(ThreadCount::from(t)).with_skip_film_grain(skip)).unwrap() }
    fn dp_ud(u: u64) -> Props { Props::default().with_user_data(u) }
    fn decode(dec: &mut Decoder, u: &[Vec<u8>], props: impl Fn(usize) -> Props) -> Vec<Picture> {
        let mut pics = Vec::new();
        for (i, unit) in u.iter().enumerate() {
            while dec.send_data(unit, props(i)).unwrap() == SendStatus::Full { pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap())); }
            pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
        }
        dec.drain();
        pics.extend(core::iter::from_fn(|| dec.get_picture().unwrap()));
        pics
    }
    fn dec_def(dec: &mut Decoder, u: &[Vec<u8>]) -> Vec<Picture> { decode(dec, u, |_| Props::default()) }
    fn dec_idx(dec: &mut Decoder, u: &[Vec<u8>]) -> Vec<Picture> { decode(dec, u, |i| dp_ud(i as u64)) }
    fn batch_raw(b: &[u8]) -> Vec<u8> { raw_with(1, 1, b, &Opt::default()).unwrap() }
    fn batch_raw_opt(b: &[u8], o: &Opt) -> Vec<u8> { raw_with(1, 1, b, o).unwrap() }
    fn luma_storage(pic: &Picture) -> usize {
        match pic.plane(PlaneId::Y) {
            Some(PictureSamples::Eight(y)) => y.samples().as_ptr() as usize,
            Some(PictureSamples::Ten(y)) => y.samples().as_ptr() as usize,
            None => panic!("a luma plane"),
        }
    }
    fn with_fg(pics: &[Picture]) -> Vec<Picture> { pics.iter().map(|p| p.apply_film_grain().unwrap()).collect() }
    fn dec_wait(dec: &mut Decoder, u: &[Vec<u8>]) -> (Vec<Picture>, Vec<usize>) {
        let (mut pics, mut counts) = (Vec::new(), Vec::new());
        for unit in u {
            while dec.send_data(unit, Props::default()).unwrap() == SendStatus::Full { pics.extend(dec.wait_picture().unwrap()); }
            pics.extend(core::iter::from_fn(|| dec.wait_picture().unwrap()));
            counts.push(pics.len());
        }
        dec.drain();
        pics.extend(core::iter::from_fn(|| dec.wait_picture().unwrap()));
        (pics, counts)
    }
    fn stream_until_err(dec: &mut Decoder, u: &[Vec<u8>]) -> bool {
        for (i, unit) in u.iter().enumerate() {
            let p = Props::default().with_pts(i as i64);
            loop {
                match dec.send_data(unit, p) {
                    Ok(SendStatus::Full) => while let Ok(Some(_)) = dec.get_picture() {},
                    Ok(SendStatus::Accepted) => break,
                    Err(_) => return true,
                }
                if dec.get_picture().is_err() { return true; }
            }
        }
        dec.drain();
        loop { match dec.get_picture() { Ok(Some(_)) => {} Ok(None) => return false, Err(_) => return true } }
    }
    fn coded_obs(s: &Set) -> (Decoder, Arc<Mutex<Vec<CfEv>>>) {
        let evs = Arc::new(Mutex::new(Vec::new()));
        let obs = Arc::clone(&evs);
        (Decoder::new_with_coded_frame_observer(*s, move |e| obs.lock().unwrap().push(e)).unwrap(), evs)
    }
    fn ref_obs(t: usize) -> (Decoder, Arc<Mutex<Vec<RefEv>>>) {
        let evs = Arc::new(Mutex::new(Vec::new()));
        let obs = Arc::clone(&evs);
        let s = Set::default().with_threads(ThreadCount::from(t));
        (Decoder::new_with_reference_observer(s, move |e| obs.lock().unwrap().push(e)).unwrap(), evs)
    }
    fn take<T>(evs: &Arc<Mutex<Vec<T>>>) -> Vec<T> { core::mem::take(&mut *evs.lock().unwrap()) }
}

test_fns! {
    fn borrowed_frames_and_film_grain_api() {
        fn wr<T: ReconSample>(be: splot_decode::SimdBackend, fr: &DecodedFrame<T>, raw: &mut Vec<u8>, y4m: &mut Y4mWriter<Vec<u8>>) -> String {
            let start = raw.len();
            fr.write_raw(be, raw).unwrap();
            y4m.write_frame(be, fr).unwrap();
            common::sha256_hex(&raw[start..])
        }
        let ps = |w, h| PlaneSize::new(w, h).unwrap();
        let (ctx, rate) = (context(1, 1), Y4mFrameRate::new(24_000, 1001).unwrap());
        for (fx, skip) in [(CROP, true), (TEN_BIT_INTER, true), (SEF_FAMILIES, true), (FILM_GRAIN, true), (FILM_GRAIN, false)] {
            let opts = Opt::default().with_skip_film_grain(skip).with_y4m_frame_rate_override(Some(rate));
            let pics = dec_def(&mut grain_dec(1, skip), &units(fx));
            let fmt = Y4mFrameFormat::new(ps(pics[0].width(), pics[0].height()), pics[0].bit_depth(), pics[0].pixel_format());
            let mut y4m = Y4mWriter::new(Vec::new(), Y4mStreamHeader::new(fmt, rate)).unwrap();
            let mut raw = Vec::new();
            let hashes: Vec<_> = pics.iter().map(|p| match p.decoded_frame().unwrap() {
                PictureFrame::Eight(f) => wr(p.simd_backend(), f, &mut raw, &mut y4m),
                PictureFrame::Ten(f) => wr(p.simd_backend(), f, &mut raw, &mut y4m),
            }).collect();
            assert_eq!(raw, batch_raw_opt(fx, &opts));
            let mut exp_y4m = Vec::new();
            ctx.decode_y4m_bytes(fx, opts, &mut exp_y4m).unwrap();
            assert_eq!(y4m.into_inner(), exp_y4m);
            if skip {
                let rep = ctx.decode_frame_report_bytes(fx, opts, common::picture_digest).unwrap();
                assert_eq!(hashes, rep.frames.iter().map(|e| e.value.as_str()).collect::<Vec<_>>());
            }
        }

        let pics = dec_def(&mut dec_td(1, 1), &units(CROP));
        let PictureFrame::Eight(f8) = pics[0].decoded_frame().unwrap() else { unreachable!() };
        let v = f8.visible_luma_rect();
        assert_eq!((v.x(), v.y(), v.size(), f8.coded_luma_size()), (2, 2, ps(60, 60), ps(64, 64)));
        assert_eq!(f8.y().samples().as_ptr() as usize, luma_storage(&pics[0]));

        let pics = dec_def(&mut dec_td(1, 1), &units(fx!("syn-mrl-padded-422-68x68-10bit-q120.ivf")));
        let PictureFrame::Ten(f10) = pics[0].decoded_frame().unwrap() else { unreachable!() };
        assert_eq!((f10.coded_luma_size(), f10.info().storage_luma_size()), (ps(68, 68), ps(72, 72)));
        assert_eq!(f10.y().samples().as_ptr() as usize, luma_storage(&pics[0]));
        let mut buf = [0; 64];
        let mut y4m = Y4mWriter::from_frame(buf.as_mut_slice(), f10, Y4mFrameRate::new(30, 1).unwrap()).unwrap();
        assert!(matches!(y4m.write_frame(pics[0].simd_backend(), f10), Err(Y4mError::Io { source }) if source.kind() == std::io::ErrorKind::WriteZero));
        assert_eq!(y4m.frames_written(), 0);

        let (fg_u, grained) = (units(FILM_GRAIN), batch_raw(FILM_GRAIN));
        let clean = batch_raw_opt(FILM_GRAIN, &Opt::default().with_skip_film_grain(true));
        assert_ne!(clean, grained);
        for t in [1, 4] {
            let mut dec = grain_dec(t, true);
            let pics = dec_def(&mut dec, &fg_u);
            drop(dec);
            assert!(pics.iter().all(|p| p.has_film_grain() && p.film_grain_state() == FgSt::Pending) && raw_of(&pics) == clean);
            let (pics, app) = std::thread::spawn(move || {
                let app = with_fg(&pics);
                assert!(pics.iter().zip(&app).all(|(o, a)| o.provenance() == a.provenance()));
                (pics, app)
            }).join().unwrap();
            assert!(app.iter().all(|p| p.has_film_grain() && p.film_grain_state() == FgSt::Applied));
            assert_eq!((raw_of(&app), raw_of(&pics)), (grained.clone(), clean.clone()));
            let re = with_fg(&app);
            assert!(re.iter().all(|p| p.film_grain_state() == FgSt::Applied) && raw_of(&re) == grained);
        }
        for (fx, has_g, st) in [(FILM_GRAIN, true, FgSt::Applied), (MULTIREF, false, FgSt::None)] {
            let pics = dec_def(&mut dec_td(1, 1), &units(fx));
            assert!(!pics.is_empty());
            for (p, a) in pics.iter().zip(with_fg(&pics)) {
                assert_eq!((p.has_film_grain(), a.has_film_grain(), p.film_grain_state(), a.film_grain_state()), (has_g, has_g, st, st));
                assert_eq!(luma_storage(p), luma_storage(&a));
            }
        }
    }

    fn coded_frame_observer_quantizer_and_provenance() {
        let (mut dec, evs) = coded_obs(&set_td(4, 4));
        let pics = decode(&mut dec, &units(BRIDGE), |_| dp_ud(17));
        assert_eq!((pics.len(), raw_of(&pics)), (2, batch_raw(BRIDGE)));
        let frames: Vec<_> = take(&evs).iter().map(|ev| match ev {
            CfEv::Frame { coded: c, sequence_header: s, .. } => { assert_eq!((c.user_data, s.user_data, s.offset.get()), (17, 17, 3)); c.offset.get() }
            _ => unreachable!(),
        }).collect();
        assert_eq!(frames, [27, 41, 46]);
        assert!(pics.iter().all(|p| frames.contains(&p.provenance().coded.offset.get())));
        dec.flush();

        let mtg = fx!("syn-multi-tile-group-intra-256x128.ivf");
        let pics = decode(&mut dec, &units(mtg), |i| dp_ud(23 + i as u64));
        let actual = take(&evs);
        assert_eq!((pics.len(), actual.len(), raw_of(&pics)), (3, 6, batch_raw(mtg)));
        for (idx, (pair, pic)) in actual.chunks_exact(2).zip(&pics).enumerate() {
            let pr = pic.provenance();
            assert!(matches!(
                pair,
                [CfEv::Frame { coded: c, sequence_header: s, .. }, CfEv::Continuation { coded: o, obu, .. }]
                if *c == pr.coded && *s == pr.sequence_header && o == c && c.user_data == 23 + idx as u64
                    && c.offset.get() == 25 && obu.user_data == c.user_data && obu.offset.get() == [189, 200, 190][idx]
            ));
        }

        let (mut qd, qe) = coded_obs(&Set::default());
        let q_cases: [(&[u8], &str, &[u32]); 4] = [
            (BRIDGE, "SIS", &[21, 21, 57]),
            (TIP_FAMILIES, "SSSSSDDDDDDSD", &[166, 118, 164, 187, 210, 176, 170, 141, 153, 130, 124, 185, 152]),
            (BRU_INACT_10, "SSSSSISS", &[234, 268, 268, 268, 268, 268, 268, 268]),
            (fx!("syn-luma-palette2-row-mono-16x16-q0.ivf"), "S", &[0]),
        ];
        for (fx, origs, idxs) in q_cases {
            qd.flush();
            dec_def(&mut qd, &units(fx));
            let got: Vec<_> = take(&qe).into_iter().filter_map(|e| match e { CfEv::Frame { base_quantizer: q, .. } => Some(q.map(|b| (b.index, b.origin))), _ => None }).collect();
            let exp: Vec<_> = idxs.iter().zip(origs.bytes()).map(|(&i, b)| Some((i, match b { b'S' => QO::Signaled, b'I' => QO::Inherited, _ => QO::Derived }))).collect();
            assert_eq!(got, exp);
        }

        let der_u = units(fx!("syn-mlayer2-derived-sef-8bit.obu"));
        for sel in [EmbSel::All, EmbSel::BASE_ONLY] {
            let (mut d, ev) = coded_obs(&Set::default().with_embedded_layer_selection(sel));
            let pics = dec_idx(&mut d, &der_u);
            let frs: Vec<_> = take(&ev).into_iter().filter_map(|e| match e { CfEv::Frame { coded, embedded_layer_id, .. } => Some((coded, embedded_layer_id)), _ => None }).collect();
            assert!(!frs.is_empty());
            if sel == EmbSel::All {
                assert_eq!(frs.iter().map(|(c, _)| (c.user_data, c.offset.get())).collect::<Vec<_>>(), [(0, 44), (0, 769), (1, 4)]);
                assert_eq!(pics.len(), 4);
            } else { assert!(frs.iter().all(|(_, l)| l.get() == 0)); }
        }

        for (t, dl) in [(1, 1), (4, 4)] {
            let mut d = dec_td(t, dl);
            for tok in [17, u64::MAX - 1] {
                let pics = decode(&mut d, &der_u, |i| dp_ud(tok + i as u64));
                let exp = [((tok, 44), (tok, 44)), ((tok, 769), (tok, 769)), ((tok, 44), (tok + 1, 541)), ((tok + 1, 4), (tok + 1, 545))];
                assert_eq!(pics.len(), exp.len());
                d.flush();
                for (pic, (c, disp)) in pics.iter().zip(exp) {
                    let p = pic.provenance();
                    assert_eq!(((p.coded.user_data, p.coded.offset.get()), (p.display.user_data, p.display.offset.get()), pic.props().user_data), (c, disp, disp.0));
                    assert_eq!((p.sequence_header.user_data, p.sequence_header.offset.get()), (tok, 18));
                }
            }
        }

        let four_u = units(fx!("syn-msdo-four-streams-obu-order.obu"));
        let seqs = parse_annex_b_obus(&four_u[0]).unwrap();
        let pics = dec_idx(&mut dec_td(4, 4), &four_u);
        assert_eq!(pics.len(), 12);
        for pic in pics {
            let pr = pic.provenance();
            assert_eq!(pr.coded, pr.display);
            let seq = seqs.iter().find(|o| o.header.obu_type == ObuType::SequenceHeader && o.header.extended_layer_id == pic.extended_layer_id()).unwrap();
            assert_eq!((pr.sequence_header.user_data, pr.sequence_header.offset), (0, seq.offset));
        }

        for fx in [MULTIREF, EIGHT_FRAME, SEF_FAMILIES] {
            let u = units(fx);
            let props = |i: usize| Props::default().with_pts(i as i64 * 1000).with_duration(1000).with_user_data(i as u64);
            let pics = decode(&mut dec_td(4, 4), &u, props);
            assert!(!pics.is_empty() && pics.iter().all(|p| { let i = usize::try_from(p.props().user_data).unwrap(); i < u.len() && p.props() == props(i) }));
        }
    }

    fn pictures_match_batch_raw_wait_picture_and_random_access_points() {
        for fx in CORE_FIXTURES.iter().copied().chain(BRU_CASES.iter().filter(|c| c.4 & MAT != 0).map(|c| c.1)) {
            let (exp, u) = (batch_raw(fx), units(fx));
            for (t, d) in [(1, 1), (2, 2), (4, 1), (4, 4), (8, 8)] { assert_eq!(raw_of(&dec_def(&mut dec_td(t, d), &u)), exp, "{t}t d={d}"); }
            let (_, serial) = dec_wait(&mut dec_td(1, 1), &u);
            assert!(serial[0] >= 1);
            for (t, d) in [(2, 2), (4, 1), (4, 4), (8, 8)] {
                let (pics, counts) = dec_wait(&mut dec_td(t, d), &u);
                assert_eq!(raw_of(&with_fg(&pics)), exp);
                assert_eq!(counts, serial, "{t}t d={d}");
            }
            assert!(is_rap(&u[0]));
            for unit in &u {
                let mut d = dec_td(1, 1);
                let _ = d.send_data(unit, Props::default()).unwrap();
                assert_eq!(d.wait_picture().is_ok(), is_rap(unit));
            }
        }
        assert!(!is_rap(&[]) && !is_rap(&[0xFF; 8]));
    }

    fn held_pictures_neither_stall_the_decoder_nor_change_its_output() {
        let seq = units(EIGHT_FRAME);
        let all: Vec<_> = seq.iter().cycle().take(8 * seq.len()).cloned().collect();
        let (exp, n) = (raw_of(&dec_def(&mut dec_td(1, 1), &all)), seq.len() as u64);
        for (t, fd) in [(1, 1), (4, 4)] {
            let held = dec_idx(&mut dec_td(t, fd), &all);
            assert!(held.len() > 2 * 16 + fd + 1);
            for pic in &held {
                let (sh, u) = (pic.provenance().sequence_header, pic.provenance().coded.user_data);
                assert_eq!((sh.user_data, sh.offset.get()), (u - u % n, 3));
            }
            assert_eq!(raw_of(&held), exp);
        }
    }

    fn a_dropped_picture_gives_its_storage_back_to_the_decoder() {
        let all: Vec<Vec<u8>> = (0..8).flat_map(|_| units(fx!("syn-4frame-inter-skip-chroma-256x128.ivf"))).collect();
        let (mut dec, mut seen, mut reused) = (dec_td(1, 1), Vec::new(), false);
        for unit in &all {
            assert_eq!(dec.send_data(unit, Props::default()).unwrap(), SendStatus::Accepted);
            while let Some(pic) = dec.get_picture().unwrap() {
                let addr = luma_storage(&pic);
                reused |= seen.contains(&addr);
                seen.push(addr);
            }
        }
        assert!(reused, "no decoded picture reused a dropped picture's storage");
    }

    fn decoder_lifecycle_errors_flush_frame_types_and_simd_policy() {
        let dp = Props::default();
        assert!(matches!(Decoder::new(Set::default().with_frame_delay(FrameDelay::from_count_or_auto(usize::MAX))), Err(E::QueueReservation { .. })));

        let (u8, r8) = (units(EIGHT_FRAME), batch_raw(EIGHT_FRAME));
        let (mut dec, mut full, mut cnt) = (dec_td(1, 1), 0, 0);
        for unit in &u8 { while dec.send_data(unit, dp).unwrap() == SendStatus::Full { full += 1; cnt += usize::from(dec.get_picture().unwrap().is_some()); } }
        dec.drain();
        while dec.get_picture().unwrap().is_some() { cnt += 1; }
        assert!(full > 0 && cnt == r8.len() / (64 * 64 * 3 / 2));

        let bad = [0x01, 0x08, 0x05, 0x10];
        let mut dec = dec_td(2, 2);
        for data in [&units(FILM_GRAIN)[0][..], &bad] { assert_eq!(dec.send_data(data, dp).unwrap(), SendStatus::Accepted); }
        dec.drain();
        assert_eq!(raw_of(&[dec.get_picture().unwrap().unwrap()]), batch_raw(FILM_GRAIN));
        assert!(!matches!(dec.get_picture().unwrap_err(), E::State { .. }));

        let mut dec = dec_td(2, 2);
        assert_eq!(dec.send_data(&bad, dp).unwrap(), SendStatus::Accepted);
        dec.drain();
        assert!(!matches!(dec.get_picture().unwrap_err(), E::State { .. }));
        assert!(matches!(dec.get_picture(), Err(E::State { source: DecoderStateError::Failed })));
        assert!(matches!(dec.send_data(&[0x01, 0x08], dp), Err(E::State { .. })));

        for t in [1, 4] { let mut d = dec_td(t, 4); for unit in u8.iter().take(3) { let _ = d.send_data(unit, dp).unwrap(); } }
        for (t, dl) in [(1, 1), (4, 4)] {
            let mut d = dec_td(t, dl);
            for unit in &u8[..4] { while d.send_data(unit, dp).unwrap() == SendStatus::Full { d.get_picture().unwrap(); } }
            d.flush();
            assert!(d.wait_picture().unwrap().is_none() && raw_of(&dec_def(&mut d, &u8)) == r8);
            d.flush();
            let _ = d.send_data(&u8[1], dp).unwrap();
            assert!(d.wait_picture().is_err());
            d.flush();
            assert_eq!(raw_of(&dec_def(&mut d, &u8)), r8);
        }

        let mr_u = units(MULTIREF);
        let types: Vec<_> = dec_def(&mut dec_td(1, 1), &mr_u).iter().map(Picture::frame_type).collect();
        assert!(types[0] == Some(FrameType::Key) && types[1..].iter().all(|&k| k == Some(FrameType::Inter)));

        #[cfg(target_arch = "x86_64")]
        {
            use splot_decode::SimdPolicy;
            let has512 = splot_core::simd::detect_capabilities().has_avx512();
            for pol in [Some(SimdPolicy::Neon), (!has512).then_some(SimdPolicy::Avx512)].into_iter().flatten() {
                let err = Decoder::new(Set::default().with_simd_policy(pol)).unwrap_err();
                assert!(matches!(err, E::UnsupportedBackend { .. }), "{err}");
            }
        }
        let mr_raw = batch_raw(MULTIREF);
        let mut dec = Decoder::new(Set::default()).unwrap();
        let initial = dec.selected_backend();
        #[cfg(target_arch = "x86_64")]
        assert_eq!(initial, if splot_core::simd::detect_capabilities().has_avx512() { splot_decode::SelectedBackend::Avx512 } else if splot_core::simd::detect_capabilities().has_avx2() { splot_decode::SelectedBackend::Avx2 } else { splot_decode::SelectedBackend::Sse2 });
        #[cfg(target_arch = "aarch64")]
        assert_eq!(initial, splot_decode::SelectedBackend::Neon);
        for _ in 0..2 {
            assert_eq!(raw_of(&with_fg(&dec_def(&mut dec, &mr_u))), mr_raw);
            assert_eq!(dec.selected_backend(), initial);
            dec.flush();
            assert_eq!(dec.selected_backend(), initial);
        }
    }

    fn bru_vectors_batch_streaming_grain_and_flush_recovery() {
        assert_ne!(batch_raw(BRU_CASES[11].1), batch_raw(BRU_CASES[12].1));
        for &(name, bytes, frames, pair, flags) in BRU_CASES {
            let (exp, su) = (batch_raw(bytes), units(bytes));
            if let Some((si, ii)) = pair {
                let fb = exp.len() / frames;
                assert_eq!(fb * frames, exp.len(), "{name}");
                let (src, inact) = (&exp[si * fb..(si + 1) * fb], &exp[ii * fb..(ii + 1) * fb]);
                assert_eq!(inact, src, "{name}");
                if frames > ii + 1 { assert_ne!(&exp[(ii + 1) * fb..(ii + 2) * fb], inact, "{name}"); }
            }
            for t in [1, 3, 12] {
                let ctx = context(t, t.min(4));
                let (mut bo, mut co) = (Vec::new(), Vec::new());
                ctx.decode_raw_bytes(bytes, Opt::default(), &mut bo).unwrap();
                ctx.decode_raw_reader(ChunkedReader::new(bytes, &[1, 3, 7, 13, 2]), Opt::default(), &mut co).unwrap();
                assert_eq!((bo, co), (exp.clone(), exp.clone()), "{name} {t}t");
                let mut dec = dec_td(t, t.min(4));
                let pics = dec_def(&mut dec, &su);
                assert_eq!((pics.len(), raw_of(&pics)), (frames, exp.clone()), "{name} {t}t");
                dec.flush();
                dec.drain();
                assert!(dec.get_picture().unwrap().is_none());
                dec.flush();
                assert_eq!(raw_of(&dec_def(&mut dec, &su)), exp, "{name} {t}t");
            }
            if flags & REC != 0 {
                let mut bad = su.clone();
                let cut = bad[3].len() / 2;
                bad[3].truncate(cut.max(4));
                for t in [1, 3] {
                    let mut dec = dec_td(t, t.min(4));
                    assert!(stream_until_err(&mut dec, &bad), "{name} {t}t");
                    dec.flush();
                    dec.drain();
                    while matches!(dec.get_picture(), Ok(Some(_)) | Err(_)) {}
                    dec.flush();
                    assert_eq!(raw_of(&dec_def(&mut dec, &su)), exp, "{name} {t}t");
                }
            }
        }

        let (pre, grained) = (batch_raw(BRU_INACT_8), batch_raw(BRU_FG_8));
        let skipped = batch_raw_opt(BRU_FG_8, &Opt::default().with_skip_film_grain(true));
        assert!(skipped == pre && grained != skipped);
        let fb = skipped.len() / 8;
        assert_eq!((fb * 8, &skipped[5 * fb..6 * fb]), (skipped.len(), &skipped[3 * fb..4 * fb]));
        assert_ne!(&grained[5 * fb..6 * fb], &skipped[5 * fb..6 * fb]);
        let fgu = units(BRU_FG_8);
        for t in [1, 3, 12] {
            let clean = dec_def(&mut grain_dec(t, true), &fgu);
            assert!(clean.iter().all(Picture::has_film_grain) && raw_of(&clean) == skipped);
            let app = with_fg(&clean);
            assert_eq!((raw_of(&app), raw_of(&clean), raw_of(&with_fg(&app))), (grained.clone(), skipped.clone(), grained.clone()));
            assert_eq!(raw_of(&dec_def(&mut dec_td(t, t.min(4)), &fgu)), grained);
        }
    }

    fn inter_output_needs_both_references_and_inherits_timing_after_a_reset() {
        use splot_core::ivf::write_ivf_frame;
        use splot_decode::{extraction::{inspect_output, ExtractionError}, DecodeLimits};
        let ci = &fx!("syn-output-ci-2frame-64x64.ivf")[70..82];
        for (src, offsets, digest) in [
            (fx!("syn-3frame-compound-average-64x64.ivf").as_slice(), [82, 220, 356], "c00f8963a73155a6c970e8a025332b0865a728c2b5915ab1ad75051f47a35d9e"),
            (TEN_BIT_INTER, [83, 568, 737], "168b08202651f98ff9ef1095ad1dce5b160edf6ae271f46b8e619bdbb7c067d6"),
        ] {
            let inspect = |bytes: &[u8], offset| inspect_output(bytes, offset, DecodeLimits::DEFAULT, &|| false).inspect(|result| {
                assert_eq!(common::picture_digest(result.target.decoded_frame().unwrap()), digest, "AVM a1ec4594d9 I420 without grain");
            });
            let mut u = units(src);
            u[0].splice(25..25, ci.iter().copied());
            let mut ivf = src[..32].to_vec();
            for generation in 0..2 {
                let base = ivf.len() as u64 - 32;
                ivf[24] = 3 * (generation + 1);
                for (i, unit) in u.iter().enumerate() {
                    write_ivf_frame(&mut ivf, 3 * u64::from(generation) + i as u64, unit).unwrap();
                }
                let result = inspect(&ivf, base + offsets[2]).unwrap();
                let start = 3 * usize::from(generation);
                assert_eq!(result.verified_start, start);
                let verified = &result.units[result.verified_start..];
                assert_eq!(verified.iter().map(|u| u.index).collect::<Vec<_>>(), [start, start + 1, start + 2]);
                assert_eq!(verified.iter().map(|u| u.coded).collect::<Vec<_>>(), offsets.map(|byte| base + byte));
                let pic = result.target;
                let target = result.units.last().unwrap();
                assert_eq!((target.pts, pic.props().pts), (Some(target.index as u64), i64::try_from(target.index).unwrap()));
                assert_eq!((target.coded, target.display), (base + offsets[2], base + offsets[2]));
                assert_eq!((target.sequence, target.content_interpretation), (base + 47, Some(base + 70)));
                let timing = pic.content_interpretation().unwrap().timing_info.unwrap();
                assert_eq!((timing.time_scale, timing.num_units_in_display_tick), (30, 1));
                let mut refs = target.candidates.clone();
                refs.sort_unstable();
                assert_eq!(refs, [base + offsets[0], base + offsets[1]], "AVM inspection found reference order hints 0 and 1");
            }
            let raw = u.concat();
            let reset = inspect(&raw.repeat(2), raw.len() as u64 + offsets[2] - 68).unwrap();
            assert_eq!((reset.verified_start, reset.units[3].payload.start), (3, raw.len() as u64));
            let direct = inspect(&raw, offsets[2] - 68).unwrap();
            assert!(direct.ivf.is_none() && direct.units.iter().all(|u| u.pts.is_none()));
            let original = inspect(src, offsets[2] - ci.len() as u64).unwrap();
            assert!(original.target.content_interpretation().is_none());
            ivf.truncate(src.len() + ci.len());
            for (i, unit) in units(src).iter().enumerate() {
                write_ivf_frame(&mut ivf, 3 + i as u64, unit).unwrap();
            }
            let reset = inspect(&ivf, src.len() as u64 - 32 + offsets[2]).unwrap();
            assert_eq!((reset.verified_start, reset.units[5].pts), (3, Some(5)));
            assert!(reset.units[3..].iter().all(|u| u.content_interpretation.is_none()));
            assert!(reset.target.content_interpretation().is_none());
            assert!(matches!(inspect(&raw, u64::MAX), Err(ExtractionError::Target)));
            let missing = [u[0].as_slice(), u[2].as_slice()].concat();
            assert!(inspect(&missing, u[0].len() as u64 + 3).is_err());
            u[2].truncate(4);
            assert!(inspect(&u.concat(), offsets[2] - 68).is_err());
        }
    }

    fn extraction_rejects_ambiguous_frames_and_bounds_replay() {
        use splot_decode::{extraction::{inspect_output, ExtractionError as X, MAX_UNITS}, DecodeLimits};
        let inspect = |src: &[u8], offset| inspect_output(src, offset, DecodeLimits::DEFAULT, &|| false);
        let external = include_bytes!("../../../tests/conformance/vectors/needs-external-hls/syn-lcr-64x64.ivf");
        assert!(matches!(inspect(external, 47), Err(X::Configuration)));
        assert!(matches!(inspect(fx!("syn-xlayer3-7-global-lcr-10bit.obu"), 40), Err(X::Configuration)));
        assert!(matches!(inspect(fx!("syn-ops-64x64.ivf"), 80), Err(X::Layers)));
        assert!(matches!(inspect(fx!("syn-hidden-clk-ras-initial-tu-64x64.ivf"), 95), Err(X::Unsupported(ObuType::RasFrame, 95))));
        assert!(matches!(inspect(BRIDGE, 90), Err(X::Boundary(44))));
        assert!(matches!(inspect(&BRIDGE[44..], 46), Err(X::Unsupported(ObuType::BridgeFrame, 41))));
        let mut bad = TEN_BIT_INTER.to_vec();
        bad[8..12].copy_from_slice(b"AV01");
        assert!(matches!(inspect(&bad, 71), Err(X::Codec(code)) if code == *b"AV01"));
        bad[8..12].copy_from_slice(b"AV02");
        bad[16..20].fill(0);
        assert!(matches!(inspect(&bad, 71), Err(X::Container)));
        let limits = DecodeLimits::DEFAULT.with_max_input_bytes(splot_decode::DecodeLimitThreshold::max(1));
        assert!(matches!(inspect_output(TEN_BIT_INTER, 71, limits, &|| false), Err(X::Limit)));
        let records = |max| DecodeLimits::DEFAULT.with_max_ivf_frame_records(splot_decode::DecodeLimitThreshold::max(max));
        assert!(matches!(inspect_output(TEN_BIT_INTER, 725, records(2), &|| false), Err(X::Limit)));
        assert!(inspect_output(TEN_BIT_INTER, 725, records(3), &|| false).is_ok());
        let raw = units(TEN_BIT_INTER);
        assert_eq!(inspect_output(&raw.concat(), 725 - 68, records(2), &|| false).unwrap().target.props().pts, 0);
        let chain = raw[0].repeat(MAX_UNITS + 1);
        let last = (chain.len() - raw[0].len() + 27) as u64;
        let polls = std::cell::Cell::new(0);
        assert!(matches!(inspect_output(&chain, last, DecodeLimits::DEFAULT, &|| {
            polls.set(polls.get() + 1);
            polls.get() > 5
        }), Err(X::Cancelled)));
        assert!(matches!(inspect(&chain, last), Err(X::Limit)));
    }

    fn reference_observer_reports_slots_scaling_long_term_switch_and_bridge() {
        let ret = |st: RSlot| match st { RSlot::Retained(pic) => pic, other => unreachable!("expected retained, got {other:?}") };
        let (mut dec, evs) = ref_obs(4);
        let mut u = units(MULTIREF);
        u.push(u[0].clone());
        let pics = dec_idx(&mut dec, &u);
        let ev = take(&evs);
        let [key, inter, multi, reset] = ev.as_slice() else { unreachable!() };
        assert!(key.resets_sequence && key.mapping.is_none() && key.before.slots.iter().all(|s| *s == RSlot::Empty));
        assert_eq!(ret(key.after.slots[0]).provenance.coded, key.frame.coded);
        assert!(key.after.slots[1..].iter().all(|s| *s == RSlot::Invalid));
        assert_eq!((&inter.before.slots, inter.refresh_frame_flags, ret(inter.after.slots[1]).provenance.coded), (&key.after.slots, 1 << 1, inter.frame.coded));
        let map = multi.mapping.as_ref().unwrap();
        assert_eq!((map.origin, map.slots.as_slice(), multi.scaled_slots), (RmOrig::Derived, &[0, 1][..], 0));
        assert_eq!((ret(multi.before.slots[0]).provenance.coded, ret(multi.before.slots[1]).provenance.coded), (key.frame.coded, inter.frame.coded));
        assert!(reset.resets_sequence && reset.before.slots == multi.after.slots && ret(reset.after.slots[0]).provenance.coded == reset.frame.coded);
        assert!(reset.frame.sequence_header != key.frame.sequence_header && pics.len() == ev.len() && ev.iter().zip(pics).all(|(e, p)| e.frame == p.provenance()));

        let (mut dec, evs) = ref_obs(1);
        assert_eq!(dec_idx(&mut dec, &units(fx!("syn-2frame-refscale-inter-64x64-51x51-q80.ivf"))).len(), 2);
        let ev = take(&evs);
        let [key, sc] = ev.as_slice() else { unreachable!() };
        assert_eq!((key.frame_size.width, key.frame_size.height, sc.frame_size.width, sc.frame_size.height, sc.scaled_slots), (64, 64, 51, 51, 1));
        dec.flush();

        let pics = decode(&mut dec, &units(fx!("syn-hidden-clk-ras-initial-tu-64x64.ivf")), |_| dp_ud(2));
        let ev = take(&evs);
        let [hidden, ras] = ev.as_slice() else { unreachable!() };
        assert_eq!((pics.len(), pics[0].provenance(), ras.required_long_term_ids.as_slice()), (1, ras.frame, &[0][..]));
        let r = ret(ras.before.slots[0]);
        assert_eq!((r.long_term_id, r.provenance), (Some(0), hidden.frame));
        dec.flush();

        let sw_u = units(fx!("syn-frame-switch-64x64.ivf"));
        let _ = dec_idx(&mut dec, &sw_u);
        let ev = take(&evs);
        let last = ev.last().unwrap();
        assert_eq!((last.obu_type, last.mapping.as_ref().unwrap().origin), (ObuType::Switch, RmOrig::Signaled));
        assert_eq!(last.after.slots.iter().filter(|s| matches!(s, RSlot::Retained(_))).count(), 1);
        dec.flush();
        let _ = dec.send_data(&sw_u[1], Props::default()).unwrap();
        assert!(dec.wait_picture().is_err() && take(&evs).is_empty());
        dec.flush();

        let pics = dec_idx(&mut dec, &units(SEF_FAMILIES));
        let ev = take(&evs);
        let sef = pics.iter().find(|p| p.provenance().display != p.provenance().coded).unwrap().provenance();
        assert!(ev.iter().any(|e| e.frame.coded == sef.coded) && ev.iter().all(|e| e.frame.coded != sef.display));
        dec.flush();

        let pics = dec_idx(&mut dec, &units(fx!("syn-bridge-single-picture-32x32.ivf")));
        let ev = take(&evs);
        let [key, br] = ev.as_slice() else { unreachable!() };
        assert_eq!((pics.len(), br.obu_type, br.bridge_slot), (2, ObuType::BridgeFrame, Some(0)));
        assert!(br.mapping.is_none() && ret(br.before.slots[0]).provenance == key.frame);
    }
}
