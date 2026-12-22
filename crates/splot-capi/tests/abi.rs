// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Drives the C ABI like a C host and checks parity against the Rust decoder.

#![allow(unsafe_code, reason = "the tests call the C ABI")]
#![expect(clippy::unwrap_used, clippy::panic, reason = "fails the test")]

mod common;
use common::{
    ATLAS, SIDECAR, append, batch_raw, collect_pictures, collect_units, default_settings, get_pic,
    open_with, send_null, units, unref, wait_pic, zero_pic,
};

use core::mem::{MaybeUninit, offset_of, zeroed};
use core::ptr;
use splot_capi::*;
use splot_decode::{
    DataProps, DecodeContext, DecodeOptions, DecodeRuntimeConfig, Decoder, DecoderSettings,
    EmbeddedLayerSelection, ExtendedLayerSelection, OperatingPointSelection, PictureSamples,
    PlaneId, SendStatus, TemporalLayerSelection, ThreadCount,
};

const FIXTURES: &[&[u8]] = &[
    include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-8frame-opfl-refine-all-64x64-q120.ivf"
    ),
    include_bytes!("../../../tests/conformance/vectors/valid/syn-frame-sef-families-64x64.ivf"),
    include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf"
    ),
    include_bytes!("../../../tests/conformance/vectors/valid/syn-crop-intra-64x64-q80.ivf"),
];
const FILM_GRAIN: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");

fn mk_op(scope: u8, xlayer_id: u8, ops_id: u8, index: u8) -> SplotOperatingPoint {
    SplotOperatingPoint {
        scope,
        xlayer_id,
        ops_id,
        index,
    }
}

fn pictures(stream: &[u8], threads: u32, skip_fg: u8) -> Vec<SplotPicture> {
    let mut s = MaybeUninit::<SplotSettings>::uninit();
    let mut dec = ptr::null_mut();
    unsafe {
        s.as_mut_ptr().write_bytes(1, 1);
        splot_default_settings(s.as_mut_ptr());
        let mut s = s.assume_init();
        (s.n_threads, s.skip_film_grain) = (threads, skip_fg);
        assert_eq!(splot_open(&raw mut dec, &raw const s), SPLOT_OK);
        let pics = collect_pictures(dec, stream);
        splot_flush(dec);
        splot_close(&raw mut dec);
        assert!(dec.is_null());
        pics
    }
}

fn release_checked(mut pic: SplotPicture, f: impl FnOnce(&SplotPicture)) {
    f(&pic);
    unref(&mut pic);
    assert!(pic.provenance == unsafe { zeroed() } && pic.internal.is_null());
    assert!(pic.planes[0].data.is_null() && pic.atlas_count == 0);
}

fn query_view<T>(call: impl FnOnce(*mut T) -> core::ffi::c_int) -> (core::ffi::c_int, T) {
    let mut out = MaybeUninit::<T>::uninit();
    unsafe {
        out.as_mut_ptr().write_bytes(0xAA, 1);
        (call(out.as_mut_ptr()), out.assume_init())
    }
}
fn q_info(p: *const SplotPicture, i: usize) -> (core::ffi::c_int, SplotAtlasInfo) {
    query_view(|o| unsafe { splot_picture_atlas_info(p, i, o) })
}
fn q_seg(p: *const SplotPicture, i: usize, seg: usize) -> (core::ffi::c_int, SplotAtlasSegment) {
    query_view(|o| unsafe { splot_picture_atlas_segment(p, i, seg, o) })
}
fn abyte(value: u8) -> SplotAtlasByte {
    SplotAtlasByte {
        present: true,
        value,
    }
}
fn atlas_info(p: &SplotPicture, i: usize) -> SplotAtlasInfo {
    let (rc, info) = q_info(p, i);
    assert_eq!(rc, SPLOT_OK);
    info
}
fn ref_pic(src: &SplotPicture) -> SplotPicture {
    let mut out = zero_pic();
    assert_eq!(unsafe { splot_picture_ref(&raw mut out, src) }, SPLOT_OK);
    out
}
fn grain_pic(src: &SplotPicture) -> SplotPicture {
    let mut out = zero_pic();
    assert_eq!(unsafe { splot_apply_grain(&raw mut out, src) }, SPLOT_OK);
    out
}
fn decode_layers(
    su: &[Vec<u8>],
    cfg: impl FnOnce(&mut SplotSettings),
    mut inspect: impl FnMut(&SplotPicture),
) {
    let mut dec = open_with(|s| {
        s.n_threads = 1;
        cfg(s);
    });
    for mut p in collect_units(dec, su, false) {
        inspect(&p);
        unref(&mut p);
    }
    unsafe { splot_close(&raw mut dec) };
}
fn ctx1() -> DecodeContext {
    DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap()
}

#[test]
fn pictures_and_film_grain_match_batch_decoder() {
    for fx in FIXTURES {
        let (expected, n) = (batch_raw(fx, false), units(fx).len() as u64);
        for threads in [1, 4] {
            let (mut raw, mut props) = (Vec::new(), Vec::new());
            for pic in pictures(fx, threads, 0) {
                append(&pic, &mut raw);
                props.push(pic.props);
                assert!(pic.film_grain_state == SplotFilmGrainState::None && pic.atlas_count == 0);
                release_checked(pic, |_| {});
            }
            assert!(raw == expected, "{threads}t C ABI diverged");
            assert!(props.iter().all(|p| p.user_data < n
                && p.pts == p.user_data as i64 * 100
                && p.duration == 100));
        }
    }
    let (grained, clean) = (batch_raw(FILM_GRAIN, false), batch_raw(FILM_GRAIN, true));
    assert!(clean != grained);
    for (skip, expected, state) in [
        (0, &grained, SplotFilmGrainState::Applied),
        (1, &clean, SplotFilmGrainState::Pending),
    ] {
        let (mut dec_raw, mut app_raw, mut reapp_raw) = (Vec::new(), Vec::new(), Vec::new());
        for mut pic in pictures(FILM_GRAIN, 1, skip) {
            assert_eq!(pic.film_grain_state, state);
            append(&pic, &mut dec_raw);
            assert_eq!(
                unsafe { splot_apply_grain(&raw mut pic, &raw const pic) },
                SPLOT_EINVAL
            );
            let mut g = grain_pic(&pic);
            assert!(
                pic.film_grain_state == state && g.film_grain_state == SplotFilmGrainState::Applied
            );
            assert_eq!(g.planes[0].data == pic.planes[0].data, skip == 0);
            assert_eq!(g.internal == pic.internal, skip == 0);
            let mut r = grain_pic(&g);
            assert!(r.internal == g.internal && r.film_grain_state == SplotFilmGrainState::Applied);
            assert_eq!(r.planes[0].data, g.planes[0].data);
            let prov = pic.provenance;
            unref(&mut pic);
            assert!(
                pic.provenance == unsafe { zeroed() }
                    && pic.film_grain_state == SplotFilmGrainState::None
            );
            assert!(pic.frame_type == SplotFrameType::None && g.provenance == prov);
            assert!(
                prov.coded.user_data == 0 && prov.coded.offset == 138 && prov.display == prov.coded
            );
            assert!(prov.sequence_header.user_data == 0 && prov.sequence_header.offset == 3);
            append(&g, &mut app_raw);
            append(&r, &mut reapp_raw);
            unref(&mut r);
            unref(&mut g);
        }
        assert!(&dec_raw == expected && app_raw == grained && reapp_raw == grained);
    }
    let mut saw_distinct = false;
    for pic in pictures(FIXTURES[1], 1, 0) {
        assert_eq!(pic.film_grain_state, SplotFilmGrainState::None);
        let mut copy = grain_pic(&pic);
        assert!(
            copy.film_grain_state == SplotFilmGrainState::None
                && copy.planes[0].data == pic.planes[0].data
        );
        unref(&mut copy);
        let p = pic.provenance;
        if p.display != p.coded {
            saw_distinct = true;
            assert!(p.sequence_header != p.coded && p.sequence_header != p.display);
        }
        release_checked(pic, |_| {});
    }
    assert!(saw_distinct);
}

#[test]
fn c_atlas_views_preserve_the_five_layouts_after_decoder_close() {
    use SplotAtlasMode::{Basic, Enhanced, Multistream, MultistreamAlpha, Single};
    use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegment, AtlasSegmentRegion};
    use splot_core::headers::layer_config_record::LayerConfigurationRecord;
    use splot_core::obu::{ParsedObu, PayloadStatus};
    use splot_core::write::{BitWriter, write_annexb_obu};
    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/valid");
    let def_seg = SplotAtlasSegment::default();
    for mode in [Enhanced, Basic, Single, Multistream, MultistreamAlpha] {
        let stream =
            std::fs::read(folder.join(format!("syn-atlas-mode-{}.obu", mode as u8))).unwrap();
        let pics = pictures(&stream, 1, 0);
        assert_eq!(pics.len(), 2);
        for pic in pics {
            assert_eq!(pic.atlas_count, 1);
            release_checked(pic, |pic| unsafe {
                let info = atlas_info(pic, 0);
                let l = info.layout;
                assert!(
                    info.has_layout
                        && info.has_lcr_offset
                        && l.mode == mode
                        && l.explicit_segment_ids
                );
                let ids = core::slice::from_raw_parts(l.segment_ids, l.segment_count);
                assert_eq!(ids, if mode == Single { &[41][..] } else { &[41, 77] });
                assert!(mode == Enhanced || l.enhanced == SplotAtlasEnhancedInfo::default());
                match mode {
                    Enhanced => {
                        let e = l.enhanced;
                        assert!(
                            e.uniform_spacing
                                && e.single_region_per_segment
                                && e.region_columns == 2
                                && e.region_rows == 1
                        );
                        assert!(*e.column_widths_minus_1 == 63 && *e.row_heights_minus_1 == 63);
                        assert_eq!(q_seg(pic, 0, 0), (SPLOT_OK, def_seg));
                    }
                    Single => {
                        assert!(
                            l.width == 64
                                && l.height == 64
                                && q_seg(pic, 0, 0) == (SPLOT_OK, def_seg)
                        );
                    }
                    Basic | Multistream | MultistreamAlpha => {
                        assert!(
                            l.width == 144
                                && l.height == 64
                                && l.alpha_segments_present == (mode == MultistreamAlpha)
                        );
                        for (i, sid) in [3, 7].into_iter().enumerate() {
                            let x = if i == 1 && mode != MultistreamAlpha {
                                64
                            } else {
                                0
                            };
                            let w = if i == 0 { 64 } else { 80 };
                            let want = SplotAtlasSegment {
                                input_stream_id: abyte(sid),
                                x,
                                width: w,
                                height: 64,
                                alpha: mode == MultistreamAlpha && i == 0,
                                ..def_seg
                            };
                            assert_eq!(q_seg(pic, 0, i), (SPLOT_OK, want));
                        }
                    }
                }
            });
        }
    }
    let mode0 = std::fs::read(folder.join("syn-atlas-mode-0.obu")).unwrap();
    let rewrite = |patch: &dyn Fn(&mut AtlasSegment), lcr_seg: Option<u8>| {
        let (mut out, mut start) = (Vec::new(), 0usize);
        for obu in splot_core::annexb::parse_annex_b_obus(&mode0).unwrap() {
            let end = obu.offset.get() as usize + obu.size as usize;
            let repl = match obu.payload_status().unwrap() {
                PayloadStatus::Parsed(ParsedObu::AtlasSegment(mut a)) => {
                    patch(&mut a);
                    let AtlasModeInfo::Enhanced(e) = &a.mode_info else {
                        unreachable!()
                    };
                    let mut w = BitWriter::new();
                    w.write_bits_u8(a.atlas_segment_id, 3).unwrap();
                    for v in [
                        a.mode.idc(),
                        e.region.num_region_columns_minus_1,
                        e.region.num_region_rows_minus_1,
                    ] {
                        w.write_uvlc(v).unwrap();
                    }
                    w.write_flag(e.region.uniform_spacing).unwrap();
                    if e.region.uniform_spacing {
                        for v in [
                            e.region.region_width_minus_1.unwrap(),
                            e.region.region_height_minus_1.unwrap(),
                        ] {
                            w.write_uvlc(v).unwrap();
                        }
                    } else {
                        for &v in e
                            .region
                            .column_widths_minus_1
                            .iter()
                            .chain(&e.region.row_heights_minus_1)
                        {
                            w.write_uvlc(v).unwrap();
                        }
                    }
                    w.write_flag(e.mapping.single_region_per_atlas_segment)
                        .unwrap();
                    if !e.mapping.single_region_per_atlas_segment {
                        w.write_uvlc(e.mapping.num_atlas_segments_minus_1).unwrap();
                        for s in &e.mapping.segments {
                            for v in [
                                s.top_left_region_column,
                                s.top_left_region_row,
                                s.bottom_right_region_column_off,
                                s.bottom_right_region_row_off,
                            ] {
                                w.write_uvlc(v).unwrap();
                            }
                        }
                    }
                    w.write_flag(a.label.signaled_atlas_segment_ids).unwrap();
                    if a.label.signaled_atlas_segment_ids {
                        for &id in &a.label.segment_ids {
                            w.write_bits_u8(id, 8).unwrap();
                        }
                    }
                    if obu.header.obu_type.is_extensible_obu() {
                        w.write_bit(0).unwrap();
                    }
                    w.write_trailing_bits(8 - w.bit_len() % 8).unwrap();
                    Some(w.into_bytes())
                }
                PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(lcr))
                    if let Some(sid) = lcr_seg =>
                {
                    let mut old_ids = Vec::new();
                    let push_x = |x: &splot_core::headers::layer_config_record::LcrXlayerInfo,
                                  o: &mut Vec<u8>| {
                        if let Some(a) = &x.xlayer_atlas {
                            o.push(a.atlas_segment_id);
                        }
                        if let Some(emb) = &x.embedded_layer_info {
                            o.extend(emb.layers.iter().filter_map(|l| l.atlas_segment_id));
                        }
                    };
                    match lcr.as_ref() {
                        LayerConfigurationRecord::Global(g) => g
                            .payloads
                            .iter()
                            .for_each(|p| push_x(&p.xlayer_info, &mut old_ids)),
                        LayerConfigurationRecord::Local(l) => push_x(&l.xlayer_info, &mut old_ids),
                        _ => unreachable!(),
                    }
                    let mut p = obu.payload.to_vec();
                    for oid in old_ids {
                        if let Some(i) = p.iter().rposition(|&b| b == oid) {
                            p[i] = sid;
                        } else if let Some(i) = (0..p.len() - 1)
                            .rev()
                            .find(|&i| ((p[i] & 0x0F) << 4) | (p[i + 1] >> 4) == oid)
                        {
                            (p[i], p[i + 1]) =
                                ((p[i] & 0xF0) | (sid >> 4), (p[i + 1] & 0x0F) | (sid << 4));
                        } else {
                            panic!("missing atlas_segment_id {oid}");
                        }
                    }
                    Some(p)
                }
                _ => None,
            };
            if let Some(pl) = repl {
                let mut f = BitWriter::new();
                write_annexb_obu(&mut f, &obu.header, &pl).unwrap();
                out.extend_from_slice(&f.into_bytes());
            } else {
                out.extend_from_slice(&mode0[start..end]);
            }
            start = end;
        }
        out
    };
    let s256 = rewrite(
        &|a| {
            if let AtlasModeInfo::Enhanced(ref mut e) = a.mode_info {
                (
                    e.region.num_region_columns_minus_1,
                    e.region.num_region_rows_minus_1,
                    e.region.num_regions_in_atlas,
                ) = (15, 15, 256);
                (
                    e.mapping.single_region_per_atlas_segment,
                    e.mapping.num_atlas_segments_minus_1,
                ) = (true, 255);
            }
            (
                a.num_segments,
                a.label.signaled_atlas_segment_ids,
                a.label.segment_ids,
            ) = (256, false, (0u8..=255).collect());
        },
        Some(255),
    );
    let pics_256 = pictures(&s256, 1, 0);
    assert!(!pics_256.is_empty());
    for pic in pics_256 {
        release_checked(pic, |pic| unsafe {
            let info = atlas_info(pic, 0);
            assert!(
                info.has_layout
                    && !info.layout.explicit_segment_ids
                    && info.layout.mode == Enhanced
            );
            assert!(
                info.layout.segment_count == 256
                    && info.segment_id == abyte(255)
                    && info.segment_index == abyte(255)
            );
            assert!(
                core::slice::from_raw_parts(info.layout.segment_ids, 256)
                    .iter()
                    .copied()
                    .eq(0u8..=255)
            );
            assert!(
                q_seg(pic, 0, 255) == (SPLOT_OK, def_seg)
                    && q_seg(pic, 0, 256) == (SPLOT_EINVAL, def_seg)
            );
        });
    }
    let reg = |c, r, co, ro| AtlasSegmentRegion {
        top_left_region_column: c,
        top_left_region_row: r,
        bottom_right_region_column_off: co,
        bottom_right_region_row_off: ro,
    };
    let sexp = rewrite(
        &|a| {
            if let AtlasModeInfo::Enhanced(ref mut e) = a.mode_info {
                (
                    e.region.num_region_columns_minus_1,
                    e.region.num_region_rows_minus_1,
                    e.region.num_regions_in_atlas,
                ) = (1, 1, 4);
                (
                    e.region.uniform_spacing,
                    e.region.region_width_minus_1,
                    e.region.region_height_minus_1,
                ) = (false, None, None);
                (e.region.column_widths_minus_1, e.region.row_heights_minus_1) =
                    (vec![31, 47], vec![15, 23]);
                (
                    e.mapping.single_region_per_atlas_segment,
                    e.mapping.num_atlas_segments_minus_1,
                ) = (false, 1);
                e.mapping.segments = vec![reg(0, 0, 1, 0), reg(1, 1, 0, 0)];
            }
        },
        None,
    );
    let pics_exp = pictures(&sexp, 1, 0);
    assert!(!pics_exp.is_empty());
    for pic in pics_exp {
        release_checked(pic, |pic| unsafe {
            let info = atlas_info(pic, 0);
            let e = info.layout.enhanced;
            assert!(
                info.has_layout
                    && info.layout.mode == Enhanced
                    && !e.uniform_spacing
                    && !e.single_region_per_segment
            );
            assert!(e.region_columns == 2 && e.region_rows == 2);
            assert_eq!(
                core::slice::from_raw_parts(e.column_widths_minus_1, 2),
                [31, 47]
            );
            assert_eq!(
                core::slice::from_raw_parts(e.row_heights_minus_1, 2),
                [15, 23]
            );
            assert_eq!(
                q_seg(pic, 0, 0),
                (
                    SPLOT_OK,
                    SplotAtlasSegment {
                        bottom_right_region_column_off: 1,
                        ..def_seg
                    }
                )
            );
            assert_eq!(
                q_seg(pic, 0, 1),
                (
                    SPLOT_OK,
                    SplotAtlasSegment {
                        top_left_region_column: 1,
                        top_left_region_row: 1,
                        ..def_seg
                    }
                )
            );
        });
    }
}

#[test]
fn retained_and_external_atlas_metadata_and_validation() {
    let (def_info, def_seg) = (SplotAtlasInfo::default(), SplotAtlasSegment::default());
    let pics = pictures(ATLAS, 3, 0);
    assert_eq!(pics.len(), 8);
    for (n, mut pic) in pics.into_iter().enumerate() {
        let (xlayer, local) = (if n % 2 == 0 { 3 } else { 7 }, n >= 4 && n % 2 == 0);
        assert!(pic.extended_layer_id == xlayer && pic.atlas_count == 1 + usize::from(local));
        if n == 0 {
            pic.atlas_count = 999;
            let (saved, p) = (pic.planes, &raw mut pic);
            unsafe {
                assert_eq!(splot_picture_atlas_info(p, 0, p.cast()), SPLOT_EINVAL);
                assert_eq!(splot_picture_atlas_segment(p, 0, 0, p.cast()), SPLOT_EINVAL);
            }
            assert_eq!(pic.planes, saved);
        } else if n == 1 {
            pic.atlas_count = 0;
        }
        release_checked(pic, |pic| {
            let i = atlas_info(pic, 0);
            assert!(i.has_layout && !i.layout.external && i.layout.explicit_segment_ids);
            assert!(i.scope_xlayer_id == 31 && i.atlas_id == 5 && i.layout.segment_count == 2);
            assert_eq!(i.layout.atlas_offset, if n < 4 { 37 } else { 1899 });
            let want_mode = if n < 4 {
                SplotAtlasMode::Multistream
            } else {
                SplotAtlasMode::MultistreamAlpha
            };
            assert!(i.layout.mode == want_mode && i.segment_index == abyte(u8::from(xlayer == 7)));
            assert_eq!(i.segment_id, abyte(if xlayer == 3 { 41 } else { 77 }));
            let (rc, seg) = q_seg(pic, 0, usize::from(xlayer == 7));
            assert!(rc == SPLOT_OK && seg.input_stream_id == abyte(xlayer));
            assert_eq!(q_seg(pic, 0, 2), (SPLOT_EINVAL, def_seg));
            if local {
                let l = atlas_info(pic, 1);
                assert!(l.has_layout && l.scope_xlayer_id == 3 && l.atlas_id == 5);
                assert!(
                    l.layout.mode == SplotAtlasMode::Single
                        && l.layout.atlas_offset == 1932
                        && l.segment_id == abyte(41)
                );
            } else {
                assert_eq!(q_info(pic, 1), (SPLOT_EINVAL, def_info));
            }
            assert_eq!(q_info(pic, 2), (SPLOT_EINVAL, def_info));
        });
    }
    let (mut no_global, mut start) = (Vec::new(), 0usize);
    for obu in splot_core::annexb::parse_annex_b_obus(ATLAS).unwrap() {
        let end = obu.offset.get() as usize + obu.size as usize;
        if !(obu.header.obu_type == splot_core::types::ObuType::AtlasSegment
            && obu.header.extended_layer_id.is_global())
        {
            no_global.extend_from_slice(&ATLAS[start..end]);
        }
        start = end;
    }
    let ng_pics = pictures(&no_global, 1, 0);
    assert!(!ng_pics.is_empty());
    for pic in ng_pics {
        assert!(pic.atlas_count >= 1);
        release_checked(pic, |pic| {
            let i = atlas_info(pic, 0);
            assert!(i.scope_xlayer_id == 31 && i.atlas_id == 5 && !i.has_layout);
            assert!(
                i.layout == SplotAtlasLayoutInfo::default()
                    && q_seg(pic, 0, 0) == (SPLOT_EINVAL, def_seg)
            );
        });
    }
    unsafe {
        let (empty, buf) = (zero_pic(), [0u64; 64]);
        let unaligned = buf.as_ptr().cast::<SplotPicture>().wrapping_byte_add(1);
        for bad in [ptr::null(), &raw const empty, unaligned] {
            assert!(
                q_info(bad, 0) == (SPLOT_EINVAL, def_info)
                    && q_seg(bad, 0, 0) == (SPLOT_EINVAL, def_seg)
            );
        }
        let (mut info, mut seg) = (
            MaybeUninit::<SplotAtlasInfo>::uninit(),
            MaybeUninit::<SplotAtlasSegment>::uninit(),
        );
        for (p, bi, bs) in [
            (ptr::null(), ptr::null_mut(), ptr::null_mut()),
            (
                &raw const empty,
                info.as_mut_ptr().wrapping_byte_add(1),
                seg.as_mut_ptr().wrapping_byte_add(1),
            ),
        ] {
            assert!(
                splot_picture_atlas_info(p, 0, bi) == SPLOT_EINVAL
                    && splot_picture_atlas_segment(p, 0, 0, bs) == SPLOT_EINVAL
            );
        }
    }
    let (mut bytes, mut dec) = (SIDECAR.to_vec(), ptr::null_mut());
    let local_end = 1931 + bytes.len();
    assert_eq!(&ATLAS[1931..local_end], bytes);
    let suffix = [&ATLAS[1862..1931], &ATLAS[local_end..]].concat();
    let mut retained = Vec::new();
    unsafe {
        let mut s = default_settings();
        s.n_threads = 1;
        let entries = [90, 700].map(|source_offset| SplotAtlasInput {
            data: bytes.as_ptr(),
            size: bytes.len(),
            source_offset,
        });
        assert_eq!(
            splot_open_with_atlases(&raw mut dec, &raw const s, entries.as_ptr(), entries.len()),
            SPLOT_OK
        );
        bytes.fill(0);
        drop(bytes);
        for stream in [ATLAS, suffix.as_slice()] {
            retained.push(collect_pictures(dec, stream));
            splot_flush(dec);
        }
        splot_close(&raw mut dec);
        let na = [1u8, 8];
        for (d, sp, ep, n) in [
            (ptr::null_mut(), &raw const s, ptr::null(), 0),
            (&raw mut dec, ptr::null(), ptr::null(), 0),
            (&raw mut dec, &raw const s, ptr::null(), 1),
        ] {
            assert_eq!(splot_open_with_atlases(d, sp, ep, n), SPLOT_EINVAL);
        }
        for (data, size, count, want) in [
            (ptr::null(), 1, 1, SPLOT_EINVAL),
            (na.as_ptr(), usize::MAX, 1, SPLOT_EINVAL),
            (na.as_ptr(), 1, usize::MAX, SPLOT_EINVAL),
            (ptr::null(), 0, 1, SPLOT_EDECODE),
            (na.as_ptr(), na.len(), 1, SPLOT_EDECODE),
        ] {
            let e = SplotAtlasInput {
                data,
                size,
                source_offset: 0,
            };
            assert!(
                splot_open_with_atlases(&raw mut dec, &raw const s, &raw const e, count) == want
                    && dec.is_null()
            );
        }
        assert_eq!(
            splot_open_with_atlases(&raw mut dec, &raw const s, ptr::null(), 0),
            SPLOT_OK
        );
        splot_close(&raw mut dec);
    }
    assert!(retained[0].len() == 8 && retained[1].len() == 4);
    for (pass, pics) in retained.into_iter().enumerate() {
        for (n, pic) in pics.into_iter().enumerate() {
            let has_local = pic.extended_layer_id == 3 && (pass == 1 || n >= 4);
            assert_eq!(pic.atlas_count, 1 + usize::from(has_local));
            release_checked(pic, |pic| {
                if has_local {
                    let l = atlas_info(pic, 1);
                    assert!(l.scope_xlayer_id == 3 && l.layout.external == (pass == 1));
                    assert_eq!(l.layout.atlas_offset, if pass == 0 { 1932 } else { 701 });
                }
            });
        }
    }
}

#[test]
fn struct_layouts_wait_flush_errors_and_bad_args() {
    assert!(size_of::<SplotOperatingPoint>() == 4 && align_of::<SplotOperatingPoint>() == 1);
    assert_eq!(
        [
            offset_of!(SplotOperatingPoint, scope),
            offset_of!(SplotOperatingPoint, xlayer_id),
            offset_of!(SplotOperatingPoint, ops_id),
            offset_of!(SplotOperatingPoint, index)
        ],
        [0, 1, 2, 3]
    );
    assert_eq!(size_of::<SplotSettings>(), 40);
    assert_eq!(
        [
            offset_of!(SplotSettings, max_frames_in_flight),
            offset_of!(SplotSettings, skip_film_grain),
            offset_of!(SplotSettings, temporal_output_mask),
            offset_of!(SplotSettings, embedded_output_mask),
            offset_of!(SplotSettings, reserved0),
            offset_of!(SplotSettings, extended_output_mask),
            offset_of!(SplotSettings, operating_point),
            offset_of!(SplotSettings, reserved),
        ],
        [4, 8, 9, 10, 11, 12, 16, 20]
    );
    let (fg, ft, tl) = (
        offset_of!(SplotPicture, film_grain_state),
        offset_of!(SplotPicture, frame_type),
        offset_of!(SplotPicture, temporal_layer_id),
    );
    assert!(ft == fg + size_of::<SplotFilmGrainState>() && tl == ft + size_of::<SplotFrameType>());
    assert!(
        offset_of!(SplotPicture, embedded_layer_id) == tl + 1
            && offset_of!(SplotPicture, extended_layer_id) == tl + 2
    );
    let (ac, int) = (
        offset_of!(SplotPicture, atlas_count),
        offset_of!(SplotPicture, internal),
    );
    assert_eq!(
        ac,
        offset_of!(SplotPicture, provenance) + size_of::<SplotPictureProvenance>()
    );
    assert!(
        int == ac + size_of::<usize>() && size_of::<SplotPicture>() == int + size_of::<usize>()
    );

    let (expected, u) = (batch_raw(FIXTURES[0], false), units(FIXTURES[0]));
    for mf in [0u32, 1, 4] {
        let mut dec = open_with(|s| s.max_frames_in_flight = mf);
        for _ in 0..2 {
            let (mut raw, mut types) = (Vec::new(), Vec::new());
            for unit in &u {
                assert_eq!(send_null(dec, unit), SPLOT_OK);
                while let (SPLOT_OK, mut pic) = wait_pic(dec) {
                    append(&pic, &mut raw);
                    types.push(pic.frame_type);
                    unref(&mut pic);
                }
            }
            assert!(
                raw == expected
                    && types[0] == SplotFrameType::Key
                    && !types[1..].contains(&SplotFrameType::None)
            );
            assert_eq!(wait_pic(dec).0, SPLOT_EAGAIN);
            unsafe {
                splot_drain(dec);
                splot_flush(dec);
            }
        }
        unsafe { splot_close(&raw mut dec) };
    }

    let (mut dec, mut err_dec) = (ptr::null_mut(), open_with(|_| {}));
    unsafe {
        assert_eq!(splot_open(&raw mut dec, ptr::null()), SPLOT_EINVAL);
        for (fg, tm, r0, xm, res) in [
            (0, 0, 0, 0, [1; 20]),
            (0, 0, 1, 0, [0; 20]),
            (0, 0, 0, 1u32 << 31, [0; 20]),
            (2, 0, 0, 0, [0; 20]),
            (0, 0x10, 0, 0, [0; 20]),
        ] {
            let mut s = default_settings();
            (
                s.n_threads,
                s.max_frames_in_flight,
                s.skip_film_grain,
                s.temporal_output_mask,
                s.reserved0,
                s.extended_output_mask,
                s.reserved,
            ) = (1, 1, fg, tm, r0, xm, res);
            assert!(splot_open(&raw mut dec, &raw const s) == SPLOT_EINVAL && dec.is_null());
        }
        let (mut pic, rel) = (zero_pic(), zero_pic());
        for rc in [
            splot_apply_grain(&raw mut pic, &raw const rel),
            splot_apply_grain(ptr::null_mut(), &raw const rel),
            splot_apply_grain(&raw mut pic, ptr::null()),
            splot_send_data(ptr::null_mut(), ptr::null(), 0, ptr::null()),
            splot_get_picture(ptr::null_mut(), ptr::null_mut()),
            splot_wait_picture(ptr::null_mut(), ptr::null_mut()),
        ] {
            assert_eq!(rc, SPLOT_EINVAL);
        }
        splot_flush(ptr::null_mut());
        splot_drain(ptr::null_mut());
        splot_picture_unref(ptr::null_mut());
        splot_close(ptr::null_mut());
        splot_close(&raw mut dec);
        let (unaligned, props) = (err_dec.wrapping_byte_add(1), [SplotDataProps::default(); 2]);
        for (decoder, props) in [
            (unaligned, ptr::null()),
            (err_dec, props.as_ptr().wrapping_byte_add(1)),
        ] {
            assert_eq!(
                splot_send_data(decoder, ptr::null(), 0, props),
                SPLOT_EINVAL
            );
        }
        assert_eq!(splot_wait_picture(unaligned, &raw mut pic), SPLOT_EINVAL);
        splot_drain(unaligned);
        splot_flush(unaligned);
        splot_close((&raw mut err_dec).wrapping_byte_add(1));
    }
    assert_eq!(send_null(err_dec, &[0x01, 0x08, 0x05, 0x10]), SPLOT_OK);
    unsafe { splot_drain(err_dec) };
    assert!(get_pic(err_dec).0 == SPLOT_EDECODE && get_pic(err_dec).0 == SPLOT_ESTATE);
    unsafe { splot_close(&raw mut err_dec) };
}

#[test]
fn layer_masks_and_operating_points_match_batch_decoder() {
    const DEP_8BIT: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-tlayer2-dependent-8bit.ivf");
    const MLAYER_8BIT: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-mlayer2-crossref-8bit.obu");
    const DERIVED_SEF: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-mlayer2-derived-sef-8bit.obu");
    const XLAYER_ISO: &[u8] = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-xlayer3-7-global-lcr-isolation.obu"
    );
    const MSDO_OPS: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-msdo-ops-random-access.obu");
    let ctx = ctx1();
    let su = units(DEP_8BIT);
    for (mask, sel, want) in [
        (1, TemporalLayerSelection::BASE_ONLY, [0, 0]),
        (2, TemporalLayerSelection::OutputMask(2), [1, 1]),
    ] {
        let (mut raw, mut seen, mut expected) = (Vec::new(), Vec::new(), Vec::new());
        decode_layers(
            &su,
            |s| s.temporal_output_mask = mask,
            |p| {
                append(p, &mut raw);
                seen.push(p.temporal_layer_id);
            },
        );
        ctx.decode_raw_bytes(
            DEP_8BIT,
            DecodeOptions::default().with_temporal_layer_selection(sel),
            &mut expected,
        )
        .unwrap();
        assert!(seen == want && raw == expected);
    }
    for (fixture, cases) in [
        (
            MLAYER_8BIT,
            &[
                (0u8, &[0u8, 1, 0, 1, 0, 1][..]),
                (1, &[0, 0, 0]),
                (2, &[1, 1, 1]),
                (3, &[0, 1, 0, 1, 0, 1]),
            ][..],
        ),
        (
            DERIVED_SEF,
            &[
                (0, &[0, 1, 0, 0]),
                (1, &[0, 0]),
                (2, &[1]),
                (3, &[0, 1, 0, 0]),
            ],
        ),
    ] {
        let su = units(fixture);
        for &(mask, want) in cases {
            let (mut raw, mut seen, mut expected) = (Vec::new(), Vec::new(), Vec::new());
            decode_layers(
                &su,
                |s| s.embedded_output_mask = mask,
                |p| {
                    append(p, &mut raw);
                    seen.push(p.embedded_layer_id);
                    assert_eq!(p.temporal_layer_id, 0);
                },
            );
            let sel = if mask == 0 {
                EmbeddedLayerSelection::All
            } else {
                EmbeddedLayerSelection::OutputMask(mask)
            };
            ctx.decode_raw_bytes(
                fixture,
                DecodeOptions::default().with_embedded_layer_selection(sel),
                &mut expected,
            )
            .unwrap();
            assert!(seen == want && raw == expected);
        }
    }
    let su = units(XLAYER_ISO);
    let (mut bad, mut bd) = (default_settings(), ptr::null_mut());
    bad.extended_output_mask = 1u32 << 31;
    assert_eq!(
        unsafe { splot_open(&raw mut bd, &raw const bad) },
        SPLOT_EINVAL
    );
    for (mask, want) in [
        (0u32, &[3u8, 7, 3, 7, 3, 7, 3, 7][..]),
        (1 << 3, &[3, 3, 3, 3]),
        (1 << 7, &[7, 7, 7, 7]),
        ((1 << 3) | (1 << 7), &[3, 7, 3, 7, 3, 7, 3, 7]),
    ] {
        let (mut r3, mut r7, mut seen) = (Vec::new(), Vec::new(), Vec::new());
        decode_layers(
            &su,
            |s| s.extended_output_mask = mask,
            |p| {
                match p.extended_layer_id {
                    3 => append(p, &mut r3),
                    7 => append(p, &mut r7),
                    x => panic!("unexpected {x}"),
                }
                seen.push(p.extended_layer_id);
            },
        );
        assert_eq!(seen, want);
        for (layer, raw) in [(3, r3), (7, r7)] {
            if want.contains(&layer) {
                let mut exp = Vec::new();
                ctx.decode_raw_bytes(
                    XLAYER_ISO,
                    DecodeOptions::default().with_extended_layer_selection(
                        ExtendedLayerSelection::OutputMask(1 << layer),
                    ),
                    &mut exp,
                )
                .unwrap();
                assert_eq!(raw, exp);
            } else {
                assert!(raw.is_empty());
            }
        }
    }

    let su = units(MSDO_OPS);
    let (none, inv) = (
        mk_op(SplotOperatingPointScope::None as u8, 0, 0, 0),
        mk_op(u8::MAX, 0, 0, 0),
    );
    assert!(splot_op_none() == none && SplotOperatingPoint::default() == none);
    let (g, l) = (splot_op_global, splot_op_local);
    let bad_ctor = [
        g(16, 0),
        g(0, 7),
        g(256, 0),
        g(0, 256),
        g(u32::MAX, u32::MAX),
        l(31, 0, 0),
        l(0, 16, 0),
        l(0, 0, 7),
        l(256, 0, 0),
        l(0, 256, 0),
        l(0, 0, 256),
        l(u32::MAX, 0, 0),
    ];
    assert!(bad_ctor.iter().all(|&b| b == inv && b != none));
    let bad_fields = [
        mk_op(0, 1, 0, 0),
        mk_op(0, 0, 1, 0),
        mk_op(0, 0, 0, 1),
        mk_op(3, 0, 0, 0),
        inv,
        mk_op(1, 1, 0, 0),
        mk_op(1, 0, 16, 0),
        mk_op(1, 0, 0, 7),
        mk_op(2, 31, 0, 0),
        mk_op(2, 0, 16, 0),
        mk_op(2, 0, 0, 7),
    ];
    unsafe {
        assert!(
            zeroed::<SplotOperatingPoint>() == none
                && zeroed::<SplotSettings>().operating_point == none
        );
        let mut s = default_settings();
        s.n_threads = 1;
        assert_eq!(s.operating_point, none);
        for (op, want) in [
            (l(30, 15, 6), mk_op(2, 30, 15, 6)),
            (g(15, 6), mk_op(1, 0, 15, 6)),
            (splot_op_none(), none),
            (g(0, 0), mk_op(1, 0, 0, 0)),
            (l(0, 0, 0), mk_op(2, 0, 0, 0)),
        ] {
            s.operating_point = op;
            assert_eq!(s.operating_point, want);
            let mut dec = ptr::null_mut();
            assert_eq!(splot_open(&raw mut dec, &raw const s), SPLOT_OK);
            splot_close(&raw mut dec);
        }
        let invalid = bad_fields
            .into_iter()
            .chain(bad_ctor)
            .map(|op| (op, 0, 0, 0))
            .chain(
                [g(0, 1), l(3, 2, 0)]
                    .into_iter()
                    .flat_map(|op| [(op, 1, 0, 0), (op, 0, 1, 0), (op, 0, 0, 1u32 << 3)]),
            );
        for (op, tm, em, xm) in invalid {
            let (mut bs, mut bd) = (default_settings(), ptr::null_mut());
            (
                bs.operating_point,
                bs.temporal_output_mask,
                bs.embedded_output_mask,
                bs.extended_output_mask,
            ) = (op, tm, em, xm);
            assert!(splot_open(&raw mut bd, &raw const bs) == SPLOT_EINVAL && bd.is_null());
            assert_eq!(
                splot_open_with_atlases(&raw mut bd, &raw const bs, ptr::null(), 0),
                SPLOT_EINVAL
            );
        }
        let mut absent = open_with(|s| {
            s.n_threads = 1;
            s.operating_point = g(15, 6);
        });
        let mut failed = false;
        for u in &su {
            match send_null(absent, u) {
                SPLOT_OK => {}
                SPLOT_EDECODE => {
                    failed = true;
                    break;
                }
                e => panic!("send {e}"),
            }
            match get_pic(absent).0 {
                SPLOT_EAGAIN => {}
                SPLOT_EDECODE => {
                    failed = true;
                    break;
                }
                e => panic!("get {e}"),
            }
        }
        if !failed {
            splot_drain(absent);
            assert_eq!(get_pic(absent).0, SPLOT_EDECODE);
        }
        splot_close(&raw mut absent);
    }
    let op_g = |ops_id, op_index| OperatingPointSelection::Global { ops_id, op_index };
    let op_l = |xl, ops_id, op_index| OperatingPointSelection::Local {
        xlayer_id: splot_core::types::ExtendedLayerId::from_bits(xl),
        ops_id,
        op_index,
    };
    for (op, sel, want_x) in [
        (splot_op_none(), OperatingPointSelection::None, None),
        (g(0, 1), op_g(0, 1), Some(&[3u8, 3, 3, 3, 3, 3][..])),
        (
            g(1, 0),
            op_g(1, 0),
            Some(&[3u8, 7, 3, 3, 7, 3, 3, 7, 3][..]),
        ),
        (
            l(3, 2, 0),
            op_l(3, 2, 0),
            Some(&[3u8, 7, 7, 3, 7, 7, 3, 7, 7][..]),
        ),
    ] {
        let (mut b3, mut b7, mut seen, mut c_frames) = (0usize, 0usize, Vec::new(), Vec::new());
        decode_layers(
            &su,
            |s| s.operating_point = op,
            |p| {
                let mut raw = Vec::new();
                append(p, &mut raw);
                match p.extended_layer_id {
                    3 => b3 += raw.len(),
                    7 => b7 += raw.len(),
                    x => panic!("unexpected {x}"),
                }
                seen.push(p.extended_layer_id);
                c_frames.push((
                    p.extended_layer_id,
                    p.embedded_layer_id,
                    p.temporal_layer_id,
                    raw,
                ));
            },
        );
        if let Some(wx) = want_x {
            assert_eq!(seen, wx);
        } else {
            assert!(seen.contains(&3) && seen.contains(&7));
        }
        assert_eq!(c_frames, rust_streaming_outputs(&su, sel));
        let rep = ctx
            .decode_frame_report_bytes(
                MSDO_OPS,
                DecodeOptions::default().with_operating_point_selection(sel),
                |_| (),
            )
            .unwrap();
        assert_eq!(
            rep.frames
                .iter()
                .map(|f| f.extended_layer_id.get())
                .collect::<Vec<_>>(),
            seen
        );
        for (layer, bytes, w) in [(3, b3, 64), (7, b7, 80)] {
            assert_eq!(
                bytes,
                seen.iter()
                    .map(|&id| usize::from(id == layer))
                    .sum::<usize>()
                    * w
                    * 64
                    * 3
                    / 2
            );
        }
    }
}

fn rust_streaming_outputs(
    su: &[Vec<u8>],
    sel: OperatingPointSelection,
) -> Vec<(u8, u8, u8, Vec<u8>)> {
    let mut dec = Decoder::new(
        DecoderSettings::default()
            .with_threads(ThreadCount::from(1usize))
            .with_operating_point_selection(sel),
    )
    .unwrap();
    let mut frames = Vec::new();
    let mut take = |d: &mut Decoder| {
        while let Some(p) = d.get_picture().unwrap() {
            let mut raw = Vec::new();
            for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                match p.plane(id) {
                    Some(PictureSamples::Eight(pl)) => {
                        pl.visible_rows().for_each(|r| raw.extend_from_slice(r));
                    }
                    Some(PictureSamples::Ten(pl)) => pl
                        .visible_rows()
                        .flatten()
                        .for_each(|s| raw.extend_from_slice(&s.to_le_bytes())),
                    None => {}
                }
            }
            frames.push((
                p.extended_layer_id().get(),
                p.embedded_layer_id().get(),
                p.temporal_layer_id().get(),
                raw,
            ));
        }
    };
    for u in su {
        while matches!(
            dec.send_data(u, DataProps::default()).unwrap(),
            SendStatus::Full
        ) {
            take(&mut dec);
        }
        take(&mut dec);
    }
    dec.drain();
    take(&mut dec);
    frames
}

#[test]
fn owning_outputs_picture_ref_and_aligned_plane_storage() {
    struct SendPic(SplotPicture);
    unsafe impl Send for SendPic {}
    let (expected, su) = (batch_raw(FIXTURES[0], false), units(FIXTURES[0]));
    let mut s = default_settings();
    s.n_threads = 1;
    let mut dec = open_with(|cfg| cfg.n_threads = 1);
    unsafe {
        let orig = dec;
        assert!(splot_open(&raw mut dec, &raw const s) == SPLOT_EINVAL && dec == orig);
        assert_eq!(
            splot_open_with_atlases(&raw mut dec, &raw const s, ptr::null(), 0),
            SPLOT_EINVAL
        );
        for u in &su {
            assert_eq!(send_null(dec, u), SPLOT_OK);
            match wait_pic(dec) {
                (SPLOT_OK, mut pic) => {
                    let (si, sy) = (pic.internal, pic.planes[0].data);
                    for rc in [
                        splot_get_picture(dec, &raw mut pic),
                        splot_get_picture(ptr::null_mut(), &raw mut pic),
                        splot_wait_picture(dec, &raw mut pic),
                        splot_picture_ref(&raw mut pic, &raw const pic),
                        splot_picture_ref(&raw mut pic, ptr::null()),
                        splot_apply_grain(&raw mut pic, &raw const pic),
                        splot_apply_grain(&raw mut pic, ptr::null()),
                    ] {
                        assert!(
                            rc == SPLOT_EINVAL && pic.internal == si && pic.planes[0].data == sy
                        );
                    }
                    let mut other = ref_pic(&pic);
                    assert_eq!(
                        splot_picture_ref(&raw mut other, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(
                        splot_apply_grain(&raw mut other, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert!(other.planes == pic.planes && other.internal == pic.internal);
                    unref(&mut other);
                    unref(&mut pic);
                    assert!(other.internal.is_null() && pic.internal.is_null());
                    break;
                }
                (SPLOT_EAGAIN, _) => {}
                (e, _) => panic!("wait {e}"),
            }
        }
        splot_flush(dec);
        let mut raw = Vec::new();
        for u in &su {
            loop {
                match send_null(dec, u) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => {
                        if let (SPLOT_OK, mut p) = get_pic(dec) {
                            append(&p, &mut raw);
                            unref(&mut p);
                        }
                    }
                    e => panic!("send {e}"),
                }
            }
        }
        splot_drain(dec);
        let (rc, mut holder) = get_pic(dec);
        assert_eq!(rc, SPLOT_OK);
        let (hi, hy) = (holder.internal, holder.planes[0].data);
        assert!(
            splot_get_picture(dec, &raw mut holder) == SPLOT_EINVAL
                && splot_wait_picture(dec, &raw mut holder) == SPLOT_EINVAL
        );
        assert!(holder.internal == hi && holder.planes[0].data == hy);
        append(&holder, &mut raw);
        let (mut ra, rb) = (ref_pic(&holder), ref_pic(&holder));
        assert!(ra.planes == holder.planes && rb.planes == holder.planes);
        assert!(
            ra.provenance == holder.provenance && ra.film_grain_state == SplotFilmGrainState::None
        );
        let mut rest = Vec::new();
        while let (SPLOT_OK, next) = get_pic(dec) {
            rest.push(next);
        }
        splot_close(&raw mut dec);
        assert!(dec.is_null());
        for mut p in rest {
            append(&p, &mut raw);
            unref(&mut p);
        }
        assert!(raw == expected);
        unref(&mut holder);
        let (mut raw_a, mut raw_b) = (Vec::new(), Vec::new());
        append(&ra, &mut raw_a);
        append(&rb, &mut raw_b);
        assert_eq!(raw_a, raw_b);
        let moved = SendPic(rb);
        std::thread::spawn(move || {
            let mut m = moved;
            unref(&mut m.0);
            assert!(m.0.internal.is_null());
        })
        .join()
        .unwrap();
        unref(&mut ra);
        assert!(holder.internal.is_null() && ra.internal.is_null());
        let (mut dirty, empty) = (zero_pic(), zero_pic());
        dirty.width = 999;
        assert!(
            splot_picture_ref(&raw mut dirty, &raw const empty) == SPLOT_EINVAL
                && dirty.width == 0
                && dirty.internal.is_null()
        );
        assert_eq!(splot_picture_ref(&raw mut dirty, ptr::null()), SPLOT_EINVAL);
        dirty.width = 555;
        assert!(
            splot_picture_ref(&raw mut dirty, &raw const dirty) == SPLOT_EINVAL
                && dirty.width == 555
        );
        assert_eq!(
            splot_picture_ref(ptr::null_mut(), &raw const empty),
            SPLOT_EINVAL
        );
        dirty.width = 777;
        assert!(
            splot_get_picture(ptr::null_mut(), &raw mut dirty) == SPLOT_EINVAL && dirty.width == 0
        );
        assert_eq!(
            splot_picture_ref((&raw mut dirty).wrapping_byte_add(1), &raw const empty),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_open((&raw mut dec).wrapping_byte_add(1), &raw const s),
            SPLOT_EINVAL
        );
        let mut buf = [0usize; 8];
        let bp = buf.as_mut_ptr();
        splot_default_settings(bp.cast());
        assert_eq!(splot_open(bp.cast(), bp.cast()), SPLOT_EINVAL);
    }

    let (clean, grained) = (batch_raw(FILM_GRAIN, true), batch_raw(FILM_GRAIN, false));
    assert!(clean != grained);
    for release_src_first in [false, true] {
        let (mut o_raw, mut r_raw, mut p_raw, mut g_raw) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for mut src in pictures(FILM_GRAIN, 1, 1) {
            let mut ret = ref_pic(&src);
            assert!(
                ret.planes == src.planes && ret.film_grain_state == SplotFilmGrainState::Pending
            );
            let mut app = grain_pic(&ret);
            let mut app_ref = ref_pic(&app);
            assert!(
                app.film_grain_state == SplotFilmGrainState::Applied
                    && app_ref.film_grain_state == SplotFilmGrainState::Applied
            );
            assert!(app.provenance == src.provenance && app.planes[0].data != ret.planes[0].data);
            unref(&mut app_ref);
            append(&src, &mut o_raw);
            append(&ret, &mut r_raw);
            append(&app, &mut g_raw);
            let (a, b) = if release_src_first {
                (&mut src, &mut ret)
            } else {
                (&mut ret, &mut src)
            };
            unref(a);
            append(b, &mut p_raw);
            unref(b);
            unref(&mut app);
        }
        assert!(o_raw == clean && r_raw == clean && p_raw == clean && g_raw == grained);
    }
    let apics = pictures(ATLAS, 1, 0);
    assert!(!apics.is_empty());
    for mut src in apics {
        let (mut ret, mut g) = (ref_pic(&src), grain_pic(&src));
        assert!(ret.atlas_count == src.atlas_count && g.atlas_count == src.atlas_count);
        assert!(ret.provenance == src.provenance && g.provenance == src.provenance);
        unref(&mut src);
        let (ri, gi) = (atlas_info(&ret, 0), atlas_info(&g, 0));
        assert!(
            ri.scope_xlayer_id == gi.scope_xlayer_id
                && ri.atlas_id == gi.atlas_id
                && ri.layout.atlas_offset == gi.layout.atlas_offset
        );
        unref(&mut ret);
        unref(&mut g);
    }

    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/valid");
    let zero_st = unsafe { zeroed::<SplotPlaneStorage>() };
    let qst = |p: *const SplotPicture, pl: u32| {
        query_view(|o| unsafe { splot_picture_plane_storage(p, pl, o) })
    };
    for (name, expect_crop, expect_mono) in [
        ("syn-crop-intra-64x64-q80.ivf", true, false),
        (
            "syn-2frame-refscale-inter-64x64-51x51-q80.ivf",
            false,
            false,
        ),
        ("syn-2frame-intra-only-mono-16x16-q255.ivf", false, true),
        ("syn-422-intra-64x64.ivf", false, false),
        ("syn-444-intra-64x64.ivf", false, false),
        (
            "syn-3frame-padded-filters-420-134x70-10bit-q150.ivf",
            false,
            false,
        ),
        (
            "syn-3frame-padded-filters-422-134x69-10bit-q150.ivf",
            false,
            false,
        ),
        (
            "syn-3frame-padded-cctx-444-131x67-10bit-q180.ivf",
            false,
            false,
        ),
    ] {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let expected = batch_raw(&bytes, false);
        let (mut from_vis, mut from_st, mut saw_crop) = (Vec::new(), Vec::new(), false);
        for mut pic in pictures(&bytes, 1, 0) {
            append(&pic, &mut from_vis);
            let bps = (pic.bit_depth as usize).div_ceil(8);
            assert_eq!(pic.layout == SplotPixelLayout::I400, expect_mono);
            for pl in 0u32..3 {
                let (rc, st) = qst(&raw const pic, pl);
                assert_eq!(rc, SPLOT_OK);
                let v = pic.planes[pl as usize];
                if expect_mono && pl > 0 {
                    assert!(v.data.is_null() && st == zero_st);
                    continue;
                }
                assert!(
                    !st.data.is_null()
                        && st.data.addr() % 64 == 0
                        && st.stride > 0
                        && st.stride % 64 == 0
                );
                assert!(
                    v.stride == st.stride
                        && v.width == st.visible_width
                        && v.height == st.visible_height
                );
                assert!(
                    st.visible_x + st.visible_width <= st.storage_width
                        && st.visible_y + st.visible_height <= st.storage_height
                );
                assert!(st.storage_width as usize * bps <= st.stride as usize);
                saw_crop |= st.visible_x > 0 || st.visible_y > 0;
                unsafe {
                    assert_eq!(
                        v.data.cast::<u8>(),
                        st.data
                            .cast::<u8>()
                            .offset(st.visible_y as isize * st.stride)
                            .add(st.visible_x as usize * bps)
                    );
                    let backing = core::slice::from_raw_parts(
                        st.data.cast::<u8>(),
                        st.stride as usize * st.storage_height as usize,
                    );
                    for r in 0..st.visible_height as usize {
                        let off = (st.visible_y as usize + r) * st.stride as usize
                            + st.visible_x as usize * bps;
                        from_st.extend_from_slice(
                            &backing[off..off + st.visible_width as usize * bps],
                        );
                    }
                }
            }
            let mut ret = ref_pic(&pic);
            assert_eq!(qst(&raw const ret, 0), qst(&raw const pic, 0));
            unref(&mut ret);
            unref(&mut pic);
        }
        assert!(
            from_vis == expected && from_st == expected && (!expect_crop || saw_crop),
            "{name}"
        );
    }
    for mut src in pictures(FILM_GRAIN, 1, 1) {
        let mut g = grain_pic(&src);
        for pl in 0u32..3 {
            let ((src_rc, ss), (grn_rc, gs)) = (qst(&raw const src, pl), qst(&raw const g, pl));
            let vp = g.planes[pl as usize];
            assert!(
                src_rc == SPLOT_OK && grn_rc == SPLOT_OK && gs.visible_x == 0 && gs.visible_y == 0
            );
            assert!(ss.data != gs.data && gs.data.addr() % 64 == 0 && vp.data == gs.data);
            assert!(vp.width == gs.visible_width && vp.height == gs.visible_height);
        }
        let empty = zero_pic();
        for (p, pl) in [
            (&raw const src, 3),
            (&raw const empty, 0),
            (ptr::null(), 0),
            ((&raw const src).wrapping_byte_add(1), 0),
        ] {
            assert_eq!(qst(p, pl), (SPLOT_EINVAL, zero_st));
        }
        let (saved, mut out) = (src.planes, MaybeUninit::<SplotPlaneStorage>::uninit());
        for bad in [
            ptr::null_mut(),
            out.as_mut_ptr().wrapping_byte_add(1),
            (&raw mut src).cast(),
        ] {
            assert_eq!(
                unsafe { splot_picture_plane_storage(&raw const src, 0, bad) },
                SPLOT_EINVAL
            );
        }
        assert_eq!(src.planes, saved);
        unref(&mut g);
        unref(&mut src);
    }
}
