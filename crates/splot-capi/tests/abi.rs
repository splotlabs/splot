// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Drives the C ABI the way a C host does and checks the pictures against
//! the batch decoder's raw output.

#![allow(unsafe_code)]
#![expect(clippy::unwrap_used, clippy::panic)]

use core::ptr;

use splot_capi::*;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    DataProps, DecodeContext, DecodeOptions, DecodeRuntimeConfig, Decoder, DecoderSettings,
    OperatingPointSelection, Picture, PictureSamples, PlaneId, SendStatus, ThreadCount,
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

const ATLAS: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/needs-external-hls/syn-atlas-global-local-id-scope-8bit.obu"
);

const FILM_GRAIN: &[u8] =
    include_bytes!("../../../tests/conformance/vectors/valid/syn-filmgrain-intra-64x64.ivf");

fn units(stream: &[u8]) -> Vec<Vec<u8>> {
    let mut reader = TemporalUnitReader::new(stream);
    let mut units = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        units.push(unit.bytes.to_vec());
    }
    units
}

/// Appends the picture's visible rows in the raw output layout.
fn append(picture: &SplotPicture, out: &mut Vec<u8>) {
    let bytes = (picture.bit_depth as usize).div_ceil(8);
    for plane in &picture.planes {
        if plane.data.is_null() {
            assert_eq!((plane.stride, plane.width, plane.height), (0, 0, 0));
            continue;
        }
        assert_eq!(plane.data.addr() % bytes, 0);
        assert_eq!(plane.stride % 64, 0);
        let row_bytes = plane.width as usize * bytes;
        for row in 0..plane.height as usize {
            let row = unsafe {
                core::slice::from_raw_parts(
                    plane.data.cast::<u8>().offset(row as isize * plane.stride),
                    row_bytes,
                )
            };
            out.extend_from_slice(row);
        }
    }
}

/// Decode the stream through the C ABI. The pictures survive decoder flush and close.
fn pictures(stream: &[u8], threads: u32, skip_film_grain: u8) -> Vec<SplotPicture> {
    let mut settings = SplotSettings {
        n_threads: 0,
        max_frames_in_flight: 0,
        skip_film_grain: 1,
        temporal_output_mask: 1,
        embedded_output_mask: 1,
        reserved0: 1,
        extended_output_mask: 1,
        operating_point: SplotOperatingPoint {
            scope: 1,
            xlayer_id: 1,
            ops_id: 1,
            index: 1,
        },
        reserved: [1; 20],
    };
    let mut decoder = ptr::null_mut();
    unsafe {
        splot_default_settings(&raw mut settings);
        settings.n_threads = threads;
        settings.skip_film_grain = skip_film_grain;
        assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);
        let pictures = collect_pictures(decoder, stream);
        splot_flush(decoder);
        splot_close(&raw mut decoder);
        assert!(decoder.is_null());
        pictures
    }
}

fn collect_pictures(decoder: *mut SplotDecoder, stream: &[u8]) -> Vec<SplotPicture> {
    unsafe {
        let mut pictures = Vec::new();
        let mut take = |decoder| loop {
            let mut picture = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(decoder, &raw mut picture) {
                SPLOT_OK => pictures.push(picture),
                SPLOT_EAGAIN | SPLOT_EOF => break,
                error => panic!("splot_get_picture failed: {error}"),
            }
        };
        for (index, unit) in units(stream).iter().enumerate() {
            let props = SplotDataProps {
                pts: index as i64 * 100,
                duration: 100,
                user_data: index as u64,
            };
            loop {
                match splot_send_data(decoder, unit.as_ptr(), unit.len(), &raw const props) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => take(decoder),
                    error => panic!("splot_send_data failed: {error}"),
                }
            }
            take(decoder);
        }
        splot_drain(decoder);
        take(decoder);
        let mut eof = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_get_picture(decoder, &raw mut eof), SPLOT_EOF);
        pictures
    }
}

/// Decodes `ivf` through the C ABI, keeping every picture until the end.
fn decode(ivf: &[u8], threads: u32) -> (Vec<u8>, Vec<SplotDataProps>) {
    let mut raw = Vec::new();
    let mut props = Vec::new();
    for picture in pictures(ivf, threads, 0) {
        append(&picture, &mut raw);
        props.push(picture.props);
        assert_eq!(picture.film_grain_state, SplotFilmGrainState::None);
        assert_eq!(picture.atlas_count, 0);
        inspect_and_release(picture, |_| {});
    }
    (raw, props)
}

fn inspect_and_release(mut picture: SplotPicture, inspect: impl FnOnce(&SplotPicture)) {
    inspect(&picture);
    unsafe {
        splot_picture_unref(&raw mut picture);
        assert_eq!(picture.provenance, core::mem::zeroed());
    }
    assert!(picture.internal.is_null() && picture.planes[0].data.is_null());
    assert_eq!(picture.atlas_count, 0);
}

fn query_view<T>(call: impl FnOnce(*mut T) -> core::ffi::c_int) -> (core::ffi::c_int, T) {
    let mut out = core::mem::MaybeUninit::<T>::uninit();
    unsafe {
        out.as_mut_ptr().write_bytes(0xAA, 1);
        let rc = call(out.as_mut_ptr());
        (rc, out.assume_init())
    }
}

fn query_atlas_info(
    picture: *const SplotPicture,
    index: usize,
) -> (core::ffi::c_int, SplotAtlasInfo) {
    query_view(|out| unsafe { splot_picture_atlas_info(picture, index, out) })
}

fn query_atlas_segment(
    picture: *const SplotPicture,
    index: usize,
    segment_index: usize,
) -> (core::ffi::c_int, SplotAtlasSegment) {
    query_view(|out| unsafe { splot_picture_atlas_segment(picture, index, segment_index, out) })
}

fn atlas_byte(value: u8) -> SplotAtlasByte {
    SplotAtlasByte {
        present: true,
        value,
    }
}

fn atlas_info(picture: &SplotPicture, index: usize) -> SplotAtlasInfo {
    let (rc, info) = query_atlas_info(picture, index);
    assert_eq!(rc, SPLOT_OK);
    info
}

fn batch_raw(ivf: &[u8], skip_film_grain: bool) -> Vec<u8> {
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let options = DecodeOptions::default().with_skip_film_grain(skip_film_grain);
    let mut raw = Vec::new();
    context.decode_raw_bytes(ivf, options, &mut raw).unwrap();
    raw
}

#[test]
fn pictures_from_the_c_abi_match_the_batch_decoder() {
    for fixture in FIXTURES {
        let expected = batch_raw(fixture, false);
        let unit_count = units(fixture).len() as u64;
        for threads in [1, 4] {
            let (raw, props) = decode(fixture, threads);
            assert!(raw == expected, "{threads}-thread C ABI output diverged");
            assert!(props.iter().all(|props| props.user_data < unit_count
                && props.pts == props.user_data as i64 * 100
                && props.duration == 100));
        }
    }
}

#[test]
fn skipped_film_grain_is_left_out_and_applied_on_request() {
    let grained = batch_raw(FILM_GRAIN, false);
    let clean = batch_raw(FILM_GRAIN, true);
    assert!(clean != grained);
    let apply_grain = |src: &SplotPicture| -> SplotPicture {
        unsafe {
            let mut out = core::mem::zeroed::<SplotPicture>();
            assert_eq!(splot_apply_grain(&raw mut out, src), SPLOT_OK);
            out
        }
    };
    for (skip_film_grain, expected, expected_state) in [
        (0, &grained, SplotFilmGrainState::Applied),
        (1, &clean, SplotFilmGrainState::Pending),
    ] {
        let (mut decoded, mut applied, mut reapplied_raw) = (Vec::new(), Vec::new(), Vec::new());
        for mut picture in pictures(FILM_GRAIN, 1, skip_film_grain) {
            assert_eq!(picture.film_grain_state, expected_state);
            append(&picture, &mut decoded);
            unsafe {
                assert_eq!(
                    splot_apply_grain(&raw mut picture, &raw const picture),
                    SPLOT_EINVAL
                );
                let mut with_grain = apply_grain(&picture);
                assert_eq!(picture.film_grain_state, expected_state);
                assert_eq!(with_grain.film_grain_state, SplotFilmGrainState::Applied);
                assert_eq!(
                    with_grain.planes[0].data == picture.planes[0].data,
                    skip_film_grain == 0
                );
                let mut reapplied = apply_grain(&with_grain);
                assert_eq!(reapplied.film_grain_state, SplotFilmGrainState::Applied);
                assert_eq!(reapplied.planes[0].data, with_grain.planes[0].data);
                let provenance = picture.provenance;
                splot_picture_unref(&raw mut picture);
                assert_eq!(picture.provenance, core::mem::zeroed());
                assert_eq!(picture.film_grain_state, SplotFilmGrainState::None);
                assert_eq!(picture.frame_type, SplotFrameType::None);
                assert_eq!(with_grain.provenance, provenance);
                assert_eq!(
                    (provenance.coded.user_data, provenance.coded.offset),
                    (0, 138)
                );
                assert_eq!(provenance.display, provenance.coded);
                assert_eq!(
                    (
                        provenance.sequence_header.user_data,
                        provenance.sequence_header.offset
                    ),
                    (0, 3)
                );
                append(&with_grain, &mut applied);
                append(&reapplied, &mut reapplied_raw);
                splot_picture_unref(&raw mut reapplied);
                splot_picture_unref(&raw mut with_grain);
            }
        }
        assert!(&decoded == expected, "skip_film_grain={skip_film_grain}");
        assert!(applied == grained, "skip_film_grain={skip_film_grain}");
        assert!(
            reapplied_raw == grained,
            "skip_film_grain={skip_film_grain}"
        );
    }

    let mut saw_distinct_display = false;
    for pic in pictures(FIXTURES[1], 1, 0) {
        assert_eq!(pic.film_grain_state, SplotFilmGrainState::None);
        let mut copy = apply_grain(&pic);
        assert_eq!(copy.film_grain_state, SplotFilmGrainState::None);
        assert_eq!(copy.planes[0].data, pic.planes[0].data);
        unsafe { splot_picture_unref(&raw mut copy) };
        let prov = pic.provenance;
        if prov.display != prov.coded {
            saw_distinct_display = true;
            assert_ne!(prov.sequence_header, prov.coded);
            assert_ne!(prov.sequence_header, prov.display);
        }
        inspect_and_release(pic, |_| {});
    }
    assert!(saw_distinct_display);
}

#[test]
fn c_atlas_views_preserve_the_five_layouts_after_decoder_close() {
    use SplotAtlasMode::{Basic, Enhanced, Multistream, MultistreamAlpha, Single};
    use splot_core::headers::atlas_segment::{AtlasModeInfo, AtlasSegment, AtlasSegmentRegion};
    use splot_core::headers::layer_config_record::LayerConfigurationRecord;
    use splot_core::obu::{ParsedObu, PayloadStatus};
    use splot_core::write::{BitWriter, write_complete_obu};

    let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/valid");
    for mode in [Enhanced, Basic, Single, Multistream, MultistreamAlpha] {
        let stream =
            std::fs::read(folder.join(format!("syn-atlas-mode-{}.obu", mode as u8))).unwrap();
        let pics = pictures(&stream, 1, 0);
        assert_eq!(pics.len(), 2);
        for picture in pics {
            assert_eq!(picture.atlas_count, 1);
            inspect_and_release(picture, |picture| unsafe {
                let info = atlas_info(picture, 0);
                assert!(info.has_layout && info.has_lcr_offset);
                let layout = info.layout;
                assert_eq!(layout.mode, mode);
                assert!(layout.explicit_segment_ids);
                let ids = core::slice::from_raw_parts(layout.segment_ids, layout.segment_count);
                assert_eq!(ids, if mode == Single { &[41][..] } else { &[41, 77] });
                if mode != Enhanced {
                    assert_eq!(layout.enhanced, SplotAtlasEnhancedInfo::default());
                }
                match mode {
                    Enhanced => {
                        let enh = layout.enhanced;
                        assert!(enh.uniform_spacing && enh.single_region_per_segment);
                        assert_eq!((enh.region_columns, enh.region_rows), (2, 1));
                        assert_eq!(
                            (*enh.column_widths_minus_1, *enh.row_heights_minus_1),
                            (63, 63)
                        );
                        assert_eq!(
                            query_atlas_segment(picture, 0, 0),
                            (SPLOT_OK, SplotAtlasSegment::default())
                        );
                    }
                    Single => {
                        assert_eq!((layout.width, layout.height), (64, 64));
                        assert_eq!(
                            query_atlas_segment(picture, 0, 0),
                            (SPLOT_OK, SplotAtlasSegment::default())
                        );
                    }
                    Basic | Multistream | MultistreamAlpha => {
                        assert_eq!((layout.width, layout.height), (144, 64));
                        assert_eq!(layout.alpha_segments_present, mode == MultistreamAlpha);
                        for (i, expected_stream) in [3, 7].into_iter().enumerate() {
                            let expected = SplotAtlasSegment {
                                input_stream_id: atlas_byte(expected_stream),
                                x: if i == 1 && mode != MultistreamAlpha {
                                    64
                                } else {
                                    0
                                },
                                y: 0,
                                width: if i == 0 { 64 } else { 80 },
                                height: 64,
                                alpha: mode == MultistreamAlpha && i == 0,
                                ..SplotAtlasSegment::default()
                            };
                            assert_eq!(query_atlas_segment(picture, 0, i), (SPLOT_OK, expected));
                        }
                    }
                }
            });
        }
    }

    let mode0 = std::fs::read(folder.join("syn-atlas-mode-0.obu")).unwrap();
    let rewrite_mode0 = |patch_atlas: &dyn Fn(&mut AtlasSegment), lcr_seg_id: Option<u8>| {
        let mut out = Vec::new();
        let mut start = 0usize;
        for obu in splot_core::annexb::parse_annex_b_obus(&mode0).unwrap() {
            let end = obu.offset.get() as usize + obu.size as usize;
            let rewritten = match obu.payload_status().unwrap() {
                PayloadStatus::Parsed(ParsedObu::AtlasSegment(mut atlas)) => {
                    patch_atlas(&mut atlas);
                    Some(ParsedObu::AtlasSegment(atlas))
                }
                PayloadStatus::Parsed(ParsedObu::LayerConfigurationRecord(mut lcr))
                    if let Some(seg_id) = lcr_seg_id =>
                {
                    let xlayers = match &mut *lcr {
                        LayerConfigurationRecord::Global(g) => {
                            g.payloads.iter_mut().map(|p| &mut p.xlayer_info).collect()
                        }
                        LayerConfigurationRecord::Local(l) => vec![&mut l.xlayer_info],
                        _ => Vec::new(),
                    };
                    for x in xlayers {
                        if let Some(a) = &mut x.xlayer_atlas {
                            a.atlas_segment_id = seg_id;
                        }
                        if let Some(emb) = &mut x.embedded_layer_info {
                            for layer in &mut emb.layers {
                                if layer.atlas_segment_id.is_some() {
                                    layer.atlas_segment_id = Some(seg_id);
                                }
                            }
                        }
                    }
                    Some(ParsedObu::LayerConfigurationRecord(lcr))
                }
                _ => None,
            };
            if let Some(parsed) = rewritten {
                let mut complete = BitWriter::new();
                write_complete_obu(&mut complete, &obu.header, &parsed, &[]).unwrap();
                let bytes = complete.into_bytes();
                let mut len = BitWriter::new();
                len.write_leb128(bytes.len() as u32).unwrap();
                out.extend_from_slice(&len.into_bytes());
                out.extend_from_slice(&bytes);
            } else {
                out.extend_from_slice(&mode0[start..end]);
            }
            start = end;
        }
        out
    };

    let stream_256 = rewrite_mode0(
        &|atlas| {
            if let AtlasModeInfo::Enhanced(ref mut enh) = atlas.mode_info {
                enh.region.num_region_columns_minus_1 = 15;
                enh.region.num_region_rows_minus_1 = 15;
                enh.region.num_regions_in_atlas = 256;
                enh.mapping.single_region_per_atlas_segment = true;
                enh.mapping.num_atlas_segments_minus_1 = 255;
            }
            atlas.num_segments = 256;
            atlas.label.signaled_atlas_segment_ids = false;
            atlas.label.segment_ids = (0u8..=255).collect();
        },
        Some(255),
    );
    let pics_256 = pictures(&stream_256, 1, 0);
    assert!(!pics_256.is_empty());
    for picture in pics_256 {
        inspect_and_release(picture, |picture| unsafe {
            let info = atlas_info(picture, 0);
            assert!(info.has_layout && !info.layout.explicit_segment_ids);
            assert_eq!(info.layout.mode, Enhanced);
            assert_eq!(info.layout.segment_count, 256);
            assert_eq!(info.segment_id, atlas_byte(255));
            assert_eq!(info.segment_index, atlas_byte(255));
            let ids =
                core::slice::from_raw_parts(info.layout.segment_ids, info.layout.segment_count);
            assert!(ids.iter().copied().eq(0u8..=255));
            assert_eq!(
                query_atlas_segment(picture, 0, 255),
                (SPLOT_OK, SplotAtlasSegment::default())
            );
            assert_eq!(
                query_atlas_segment(picture, 0, 256),
                (SPLOT_EINVAL, SplotAtlasSegment::default())
            );
        });
    }

    let stream_explicit = rewrite_mode0(
        &|atlas| {
            if let AtlasModeInfo::Enhanced(ref mut enh) = atlas.mode_info {
                enh.region.num_region_columns_minus_1 = 1;
                enh.region.num_region_rows_minus_1 = 1;
                enh.region.num_regions_in_atlas = 4;
                enh.region.uniform_spacing = false;
                enh.region.region_width_minus_1 = None;
                enh.region.region_height_minus_1 = None;
                enh.region.column_widths_minus_1 = vec![31, 47];
                enh.region.row_heights_minus_1 = vec![15, 23];
                enh.mapping.single_region_per_atlas_segment = false;
                enh.mapping.num_atlas_segments_minus_1 = 1;
                enh.mapping.segments = vec![
                    AtlasSegmentRegion {
                        top_left_region_column: 0,
                        top_left_region_row: 0,
                        bottom_right_region_column_off: 1,
                        bottom_right_region_row_off: 0,
                    },
                    AtlasSegmentRegion {
                        top_left_region_column: 1,
                        top_left_region_row: 1,
                        bottom_right_region_column_off: 0,
                        bottom_right_region_row_off: 0,
                    },
                ];
            }
        },
        None,
    );
    let pics_explicit = pictures(&stream_explicit, 1, 0);
    assert!(!pics_explicit.is_empty());
    for picture in pics_explicit {
        inspect_and_release(picture, |picture| unsafe {
            let info = atlas_info(picture, 0);
            let enh = info.layout.enhanced;
            assert!(info.has_layout && info.layout.mode == Enhanced);
            assert!(!enh.uniform_spacing && !enh.single_region_per_segment);
            assert_eq!((enh.region_columns, enh.region_rows), (2, 2));
            assert_eq!(
                core::slice::from_raw_parts(enh.column_widths_minus_1, 2),
                &[31, 47]
            );
            assert_eq!(
                core::slice::from_raw_parts(enh.row_heights_minus_1, 2),
                &[15, 23]
            );
            assert_eq!(
                query_atlas_segment(picture, 0, 0),
                (
                    SPLOT_OK,
                    SplotAtlasSegment {
                        bottom_right_region_column_off: 1,
                        ..SplotAtlasSegment::default()
                    }
                )
            );
            assert_eq!(
                query_atlas_segment(picture, 0, 1),
                (
                    SPLOT_OK,
                    SplotAtlasSegment {
                        top_left_region_column: 1,
                        top_left_region_row: 1,
                        ..SplotAtlasSegment::default()
                    }
                )
            );
        });
    }
}

#[test]
fn retained_atlas_metadata_survives_layout_replacement_flush_and_close() {
    let atlas_pictures = pictures(ATLAS, 3, 0);
    assert_eq!(atlas_pictures.len(), 8);
    for (n, mut picture) in atlas_pictures.into_iter().enumerate() {
        let xlayer = if n % 2 == 0 { 3 } else { 7 };
        let local = n >= 4 && xlayer == 3;
        assert_eq!(picture.extended_layer_id, xlayer);
        assert_eq!(picture.atlas_count, 1 + usize::from(local));
        if n == 0 {
            picture.atlas_count = 999;
            let saved_planes = picture.planes;
            let pic_mut = &raw mut picture;
            unsafe {
                assert_eq!(
                    splot_picture_atlas_info(pic_mut, 0, pic_mut.cast::<SplotAtlasInfo>()),
                    SPLOT_EINVAL
                );
                assert_eq!(
                    splot_picture_atlas_segment(pic_mut, 0, 0, pic_mut.cast::<SplotAtlasSegment>()),
                    SPLOT_EINVAL
                );
            }
            assert_eq!(picture.planes, saved_planes);
        } else if n == 1 {
            picture.atlas_count = 0;
        }
        inspect_and_release(picture, |picture| {
            let info = atlas_info(picture, 0);
            assert!(info.has_layout && !info.layout.external && info.layout.explicit_segment_ids);
            assert_eq!(
                (
                    info.scope_xlayer_id,
                    info.atlas_id,
                    info.layout.segment_count
                ),
                (31, 5, 2)
            );
            assert_eq!(info.layout.atlas_offset, if n < 4 { 37 } else { 1899 });
            assert_eq!(
                info.layout.mode,
                if n < 4 {
                    SplotAtlasMode::Multistream
                } else {
                    SplotAtlasMode::MultistreamAlpha
                }
            );
            assert_eq!(info.segment_index, atlas_byte(u8::from(xlayer == 7)));
            assert_eq!(
                info.segment_id,
                atlas_byte(if xlayer == 3 { 41 } else { 77 })
            );
            let (rc, segment) = query_atlas_segment(picture, 0, usize::from(xlayer == 7));
            assert_eq!(rc, SPLOT_OK);
            assert_eq!(segment.input_stream_id, atlas_byte(xlayer));
            assert_eq!(
                query_atlas_segment(picture, 0, 2),
                (SPLOT_EINVAL, SplotAtlasSegment::default())
            );
            if local {
                let local_info = atlas_info(picture, 1);
                assert!(local_info.has_layout);
                assert_eq!(
                    (
                        local_info.scope_xlayer_id,
                        local_info.atlas_id,
                        local_info.layout.mode
                    ),
                    (3, 5, SplotAtlasMode::Single)
                );
                assert_eq!(local_info.layout.atlas_offset, 1932);
                assert_eq!(local_info.segment_id, atlas_byte(41));
            } else {
                assert_eq!(
                    query_atlas_info(picture, 1),
                    (SPLOT_EINVAL, SplotAtlasInfo::default())
                );
            }
            assert_eq!(
                query_atlas_info(picture, 2),
                (SPLOT_EINVAL, SplotAtlasInfo::default())
            );
        });
    }

    let mut no_global = Vec::new();
    let mut start = 0usize;
    for obu in splot_core::annexb::parse_annex_b_obus(ATLAS).unwrap() {
        let end = obu.offset.get() as usize + obu.size as usize;
        if !(obu.header.obu_type == splot_core::types::ObuType::AtlasSegment
            && obu.header.extended_layer_id.is_global())
        {
            no_global.extend_from_slice(&ATLAS[start..end]);
        }
        start = end;
    }
    let no_global_pics = pictures(&no_global, 1, 0);
    assert!(!no_global_pics.is_empty());
    for picture in no_global_pics {
        assert!(picture.atlas_count >= 1);
        inspect_and_release(picture, |picture| {
            let info = atlas_info(picture, 0);
            assert_eq!((info.scope_xlayer_id, info.atlas_id), (31, 5));
            assert!(!info.has_layout);
            assert_eq!(info.layout, SplotAtlasLayoutInfo::default());
            assert_eq!(
                query_atlas_segment(picture, 0, 0),
                (SPLOT_EINVAL, SplotAtlasSegment::default())
            );
        });
    }

    unsafe {
        let empty = core::mem::zeroed::<SplotPicture>();
        let unaligned_pic_buf = [0u64; 64];
        let unaligned_pic = unaligned_pic_buf
            .as_ptr()
            .cast::<SplotPicture>()
            .wrapping_byte_add(1);
        for bad_pic in [ptr::null(), &raw const empty, unaligned_pic] {
            assert_eq!(
                query_atlas_info(bad_pic, 0),
                (SPLOT_EINVAL, SplotAtlasInfo::default())
            );
            assert_eq!(
                query_atlas_segment(bad_pic, 0, 0),
                (SPLOT_EINVAL, SplotAtlasSegment::default())
            );
        }
        let mut info = core::mem::MaybeUninit::<SplotAtlasInfo>::uninit();
        let mut segment = core::mem::MaybeUninit::<SplotAtlasSegment>::uninit();
        for (pic, bad_info, bad_seg) in [
            (ptr::null(), ptr::null_mut(), ptr::null_mut()),
            (
                &raw const empty,
                info.as_mut_ptr().wrapping_byte_add(1),
                segment.as_mut_ptr().wrapping_byte_add(1),
            ),
        ] {
            assert_eq!(splot_picture_atlas_info(pic, 0, bad_info), SPLOT_EINVAL);
            assert_eq!(
                splot_picture_atlas_segment(pic, 0, 0, bad_seg),
                SPLOT_EINVAL
            );
        }
    }
}

#[test]
fn external_atlas_input_is_copied_and_flush_restores_it() {
    const SIDECAR: &[u8] = include_bytes!(
        "../../../tests/conformance/vectors/needs-external-hls/syn-atlas-local-8bit.annexb"
    );
    let mut bytes = SIDECAR.to_vec();
    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    let local_start = 1931;
    let local_end = local_start + bytes.len();
    assert_eq!(&ATLAS[local_start..local_end], bytes);
    let suffix = [&ATLAS[1862..local_start], &ATLAS[local_end..]].concat();
    let mut retained = Vec::new();
    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        let mut settings = settings.assume_init();
        settings.n_threads = 1;
        let descriptor = |at| SplotAtlasInput {
            data: bytes.as_ptr(),
            size: bytes.len(),
            source_offset: at,
        };
        let entries = [descriptor(90), descriptor(700)];
        assert_eq!(
            splot_open_with_atlases(
                &raw mut decoder,
                &raw const settings,
                entries.as_ptr(),
                entries.len()
            ),
            SPLOT_OK
        );
        bytes.fill(0);
        drop(bytes);
        for stream in [ATLAS, suffix.as_slice()] {
            retained.push(collect_pictures(decoder, stream));
            splot_flush(decoder);
        }
        splot_close(&raw mut decoder);
    }
    assert_eq!(retained[0].len(), 8);
    assert_eq!(retained[1].len(), 4);
    for (pass, pictures) in retained.into_iter().enumerate() {
        for (n, picture) in pictures.into_iter().enumerate() {
            let has_local = picture.extended_layer_id == 3 && (pass == 1 || n >= 4);
            assert_eq!(picture.atlas_count, 1 + usize::from(has_local));
            inspect_and_release(picture, |picture| {
                if has_local {
                    let local = atlas_info(picture, 1);
                    assert_eq!(local.scope_xlayer_id, 3);
                    assert_eq!(local.layout.external, pass == 1);
                    assert_eq!(
                        local.layout.atlas_offset,
                        if pass == 0 { 1932 } else { 701 }
                    );
                }
            });
        }
    }
}

#[test]
fn invalid_external_atlas_arguments_leave_the_handle_empty() {
    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    let non_atlas = [1, 8];
    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        let settings = settings.assume_init();
        assert_eq!(
            splot_open_with_atlases(ptr::null_mut(), &raw const settings, ptr::null(), 0),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_open_with_atlases(&raw mut decoder, ptr::null(), ptr::null(), 0),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_open_with_atlases(&raw mut decoder, &raw const settings, ptr::null(), 1),
            SPLOT_EINVAL
        );
        for (data, size, count, expected) in [
            (ptr::null(), 1, 1, SPLOT_EINVAL),
            (non_atlas.as_ptr(), usize::MAX, 1, SPLOT_EINVAL),
            (non_atlas.as_ptr(), 1, usize::MAX, SPLOT_EINVAL),
            (ptr::null(), 0, 1, SPLOT_EDECODE),
            (non_atlas.as_ptr(), non_atlas.len(), 1, SPLOT_EDECODE),
        ] {
            let entry = SplotAtlasInput {
                data,
                size,
                source_offset: 0,
            };
            assert_eq!(
                splot_open_with_atlases(
                    &raw mut decoder,
                    &raw const settings,
                    &raw const entry,
                    count
                ),
                expected
            );
            assert!(decoder.is_null());
        }
        assert_eq!(
            splot_open_with_atlases(&raw mut decoder, &raw const settings, ptr::null(), 0),
            SPLOT_OK
        );
        splot_close(&raw mut decoder);
    }
}

/// Verifies the declared layouts of `SplotOperatingPoint`, `SplotSettings`, and `SplotPicture`.
#[test]
fn the_new_fields_keep_the_struct_layouts() {
    use core::mem::offset_of;
    assert_eq!(size_of::<SplotOperatingPoint>(), 4);
    assert_eq!(align_of::<SplotOperatingPoint>(), 1);
    assert_eq!(offset_of!(SplotOperatingPoint, scope), 0);
    assert_eq!(offset_of!(SplotOperatingPoint, xlayer_id), 1);
    assert_eq!(offset_of!(SplotOperatingPoint, ops_id), 2);
    assert_eq!(offset_of!(SplotOperatingPoint, index), 3);
    assert_eq!(size_of::<SplotSettings>(), 40);
    assert_eq!(offset_of!(SplotSettings, max_frames_in_flight), 4);
    assert_eq!(offset_of!(SplotSettings, skip_film_grain), 8);
    assert_eq!(offset_of!(SplotSettings, temporal_output_mask), 9);
    assert_eq!(offset_of!(SplotSettings, embedded_output_mask), 10);
    assert_eq!(offset_of!(SplotSettings, reserved0), 11);
    assert_eq!(offset_of!(SplotSettings, extended_output_mask), 12);
    assert_eq!(offset_of!(SplotSettings, operating_point), 16);
    assert_eq!(offset_of!(SplotSettings, reserved), 20);
    let fg = offset_of!(SplotPicture, film_grain_state);
    let ft = offset_of!(SplotPicture, frame_type);
    let tl = offset_of!(SplotPicture, temporal_layer_id);
    assert_eq!(ft, fg + size_of::<SplotFilmGrainState>());
    assert_eq!(tl, ft + size_of::<SplotFrameType>());
    assert_eq!(offset_of!(SplotPicture, embedded_layer_id), tl + 1);
    assert_eq!(offset_of!(SplotPicture, extended_layer_id), tl + 2);
    let ac = offset_of!(SplotPicture, atlas_count);
    let int = offset_of!(SplotPicture, internal);
    assert_eq!(
        ac,
        offset_of!(SplotPicture, provenance) + size_of::<SplotPictureProvenance>()
    );
    assert_eq!(int, ac + size_of::<usize>());
    assert_eq!(size_of::<SplotPicture>(), int + size_of::<usize>());
}

/// Sends every unit and takes pictures with `splot_wait_picture` only, then
/// flushes and decodes the stream again across `max_frames_in_flight` values.
#[test]
fn wait_picture_needs_no_more_input_and_flush_starts_again() {
    let expected = batch_raw(FIXTURES[0], false);
    let units = units(FIXTURES[0]);
    for max_frames_in_flight in [0u32, 1, 4] {
        let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
        let mut decoder = ptr::null_mut();
        unsafe {
            splot_default_settings(settings.as_mut_ptr());
            let mut settings = settings.assume_init();
            settings.max_frames_in_flight = max_frames_in_flight;
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);
            for pass in 0..2 {
                let mut raw = Vec::new();
                let mut types = Vec::new();
                for unit in &units {
                    assert_eq!(
                        splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()),
                        SPLOT_OK
                    );
                    let mut picture = core::mem::zeroed::<SplotPicture>();
                    while splot_wait_picture(decoder, &raw mut picture) == SPLOT_OK {
                        append(&picture, &mut raw);
                        types.push(picture.frame_type);
                        splot_picture_unref(&raw mut picture);
                    }
                }
                assert!(
                    raw == expected,
                    "max_frames_in_flight={max_frames_in_flight} pass {pass}"
                );
                assert_eq!(types[0], SplotFrameType::Key);
                assert!(!types[1..].contains(&SplotFrameType::None));
                let mut idle = core::mem::zeroed::<SplotPicture>();
                assert_eq!(splot_wait_picture(decoder, &raw mut idle), SPLOT_EAGAIN);
                splot_drain(decoder);
                splot_flush(decoder);
            }
            splot_close(&raw mut decoder);
        }
    }
}

#[test]
fn null_and_bad_arguments_are_refused() {
    let mut decoder = ptr::null_mut();
    unsafe {
        assert_eq!(splot_open(&raw mut decoder, ptr::null()), SPLOT_EINVAL);
        for (
            skip_film_grain,
            temporal_output_mask,
            embedded_output_mask,
            reserved0,
            extended_output_mask,
            reserved,
        ) in [
            (0, 0, 0, 0, 0, [1; 20]),
            (0, 0, 0, 1, 0, [0; 20]),
            (0, 0, 0, 0, 1u32 << 31, [0; 20]),
            (2, 0, 0, 0, 0, [0; 20]),
            (0, 0x10, 0, 0, 0, [0; 20]),
        ] {
            let settings = SplotSettings {
                n_threads: 1,
                max_frames_in_flight: 1,
                skip_film_grain,
                temporal_output_mask,
                embedded_output_mask,
                reserved0,
                extended_output_mask,
                operating_point: splot_op_none(),
                reserved,
            };
            assert_eq!(
                splot_open(&raw mut decoder, &raw const settings),
                SPLOT_EINVAL
            );
            assert!(decoder.is_null());
        }
        let mut picture = core::mem::zeroed::<SplotPicture>();
        let released = core::mem::zeroed::<SplotPicture>();
        assert_eq!(
            splot_apply_grain(&raw mut picture, &raw const released),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_apply_grain(ptr::null_mut(), &raw const released),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_apply_grain(&raw mut picture, ptr::null()),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_send_data(ptr::null_mut(), ptr::null(), 0, ptr::null()),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_get_picture(ptr::null_mut(), ptr::null_mut()),
            SPLOT_EINVAL
        );
        assert_eq!(
            splot_wait_picture(ptr::null_mut(), ptr::null_mut()),
            SPLOT_EINVAL
        );
        splot_flush(ptr::null_mut());
        splot_drain(ptr::null_mut());
        splot_picture_unref(ptr::null_mut());
        splot_close(ptr::null_mut());
        splot_close(&raw mut decoder);
    }
}

#[test]
fn a_decode_error_ends_the_session() {
    let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    let mut decoder = ptr::null_mut();
    unsafe {
        splot_default_settings(settings.as_mut_ptr());
        assert_eq!(splot_open(&raw mut decoder, settings.as_ptr()), SPLOT_OK);
        let garbage = [0x01, 0x08, 0x05, 0x10];
        assert_eq!(
            splot_send_data(decoder, garbage.as_ptr(), garbage.len(), ptr::null()),
            SPLOT_OK
        );
        splot_drain(decoder);
        let mut picture = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_get_picture(decoder, &raw mut picture), SPLOT_EDECODE);
        assert_eq!(splot_get_picture(decoder, &raw mut picture), SPLOT_ESTATE);
        splot_close(&raw mut decoder);
    }
}

#[test]
fn temporal_layer_and_output_mask_match_batch_decoder_and_report_layer_ids() {
    const DEP_8BIT: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-tlayer2-dependent-8bit.ivf");
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();

    for (configure, selection, expected_tlayers) in [
        (
            (|settings: &mut SplotSettings| {
                settings.temporal_output_mask = 1;
            }) as fn(&mut SplotSettings),
            splot_decode::TemporalLayerSelection::BASE_ONLY,
            [0u8, 0u8],
        ),
        (
            (|settings: &mut SplotSettings| {
                settings.temporal_output_mask = 2;
            }) as fn(&mut SplotSettings),
            splot_decode::TemporalLayerSelection::OutputMask(2),
            [1u8, 1u8],
        ),
    ] {
        let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
        let mut decoder = ptr::null_mut();
        let mut raw = Vec::new();
        let mut seen_tlayers = Vec::new();
        unsafe {
            splot_default_settings(settings.as_mut_ptr());
            let mut settings = settings.assume_init();
            settings.n_threads = 1;
            configure(&mut settings);
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);

            let mut take = |decoder: *mut SplotDecoder| loop {
                let mut picture = core::mem::zeroed::<SplotPicture>();
                match splot_get_picture(decoder, &raw mut picture) {
                    SPLOT_OK => {
                        append(&picture, &mut raw);
                        seen_tlayers.push(picture.temporal_layer_id);
                        splot_picture_unref(&raw mut picture);
                    }
                    SPLOT_EAGAIN | SPLOT_EOF => break,
                    error => panic!("splot_get_picture failed: {error}"),
                }
            };

            for unit in units(DEP_8BIT) {
                loop {
                    match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                        SPLOT_OK => break,
                        SPLOT_EAGAIN => take(decoder),
                        error => panic!("splot_send_data failed: {error}"),
                    }
                }
                take(decoder);
            }
            splot_drain(decoder);
            take(decoder);
            splot_close(&raw mut decoder);
        }

        assert_eq!(seen_tlayers, expected_tlayers);
        let mut expected = Vec::new();
        context
            .decode_raw_bytes(
                DEP_8BIT,
                DecodeOptions::default().with_temporal_layer_selection(selection),
                &mut expected,
            )
            .unwrap();
        assert_eq!(raw, expected);
    }
}

#[test]
fn embedded_output_mask_matches_batch_decoder_and_reports_embedded_layer_ids() {
    const MLAYER_8BIT: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-mlayer2-crossref-8bit.obu");
    check_embedded_output_masks(
        MLAYER_8BIT,
        &[
            (0, &[0, 1, 0, 1, 0, 1]),
            (1, &[0, 0, 0]),
            (2, &[1, 1, 1]),
            (3, &[0, 1, 0, 1, 0, 1]),
        ],
    );
}

#[test]
fn derived_sef_reports_the_reference_layers_to_the_c_host() {
    const DERIVED_SEF: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-mlayer2-derived-sef-8bit.obu");
    check_embedded_output_masks(
        DERIVED_SEF,
        &[
            (0, &[0, 1, 0, 0]),
            (1, &[0, 0]),
            (2, &[1]),
            (3, &[0, 1, 0, 0]),
        ],
    );
}

fn check_embedded_output_masks(fixture: &[u8], cases: &[(u8, &[u8])]) {
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut reader = TemporalUnitReader::new(fixture);
    let mut stream_units = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        stream_units.push(unit.bytes.to_vec());
    }

    for &(mask, expected_mlayers) in cases {
        let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
        let mut decoder = ptr::null_mut();
        let mut raw = Vec::new();
        let mut seen_mlayers = Vec::new();
        unsafe {
            splot_default_settings(settings.as_mut_ptr());
            let mut settings = settings.assume_init();
            settings.n_threads = 1;
            settings.embedded_output_mask = mask;
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);

            let mut take = |decoder: *mut SplotDecoder| loop {
                let mut picture = core::mem::zeroed::<SplotPicture>();
                match splot_get_picture(decoder, &raw mut picture) {
                    SPLOT_OK => {
                        append(&picture, &mut raw);
                        seen_mlayers.push(picture.embedded_layer_id);
                        assert_eq!(picture.temporal_layer_id, 0);
                        splot_picture_unref(&raw mut picture);
                    }
                    SPLOT_EAGAIN | SPLOT_EOF => break,
                    error => panic!("splot_get_picture failed: {error}"),
                }
            };

            for unit in &stream_units {
                loop {
                    match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                        SPLOT_OK => break,
                        SPLOT_EAGAIN => take(decoder),
                        error => panic!("splot_send_data failed: {error}"),
                    }
                }
                take(decoder);
            }
            splot_drain(decoder);
            take(decoder);
            splot_close(&raw mut decoder);
        }

        assert_eq!(seen_mlayers, expected_mlayers);
        let selection = if mask == 0 {
            splot_decode::EmbeddedLayerSelection::All
        } else {
            splot_decode::EmbeddedLayerSelection::OutputMask(mask)
        };
        let mut expected = Vec::new();
        context
            .decode_raw_bytes(
                fixture,
                DecodeOptions::default().with_embedded_layer_selection(selection),
                &mut expected,
            )
            .unwrap();
        assert_eq!(raw, expected);
    }
}

#[test]
fn extended_output_mask_matches_batch_decoder_and_reports_extended_layer_ids() {
    const XLAYER_ISO: &[u8] = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-xlayer3-7-global-lcr-isolation.obu"
    );
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut reader = TemporalUnitReader::new(XLAYER_ISO);
    let mut stream_units = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        stream_units.push(unit.bytes.to_vec());
    }

    let mut invalid_settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
    unsafe {
        splot_default_settings(invalid_settings.as_mut_ptr());
        let mut invalid = invalid_settings.assume_init();
        invalid.extended_output_mask = 1u32 << 31;
        let mut bad_decoder = ptr::null_mut();
        assert_eq!(
            splot_open(&raw mut bad_decoder, &raw const invalid),
            SPLOT_EINVAL
        );
    }

    for (mask, expected_xlayers) in [
        (0u32, vec![3u8, 7, 3, 7, 3, 7, 3, 7]),
        (1u32 << 3, vec![3u8, 3, 3, 3]),
        (1u32 << 7, vec![7u8, 7, 7, 7]),
        ((1u32 << 3) | (1u32 << 7), vec![3u8, 7, 3, 7, 3, 7, 3, 7]),
    ] {
        let mut settings = core::mem::MaybeUninit::<SplotSettings>::uninit();
        let mut decoder = ptr::null_mut();
        let mut raw_x3 = Vec::new();
        let mut raw_x7 = Vec::new();
        let mut seen_xlayers = Vec::new();
        unsafe {
            splot_default_settings(settings.as_mut_ptr());
            let mut settings = settings.assume_init();
            settings.n_threads = 1;
            settings.extended_output_mask = mask;
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);

            let mut take = |decoder: *mut SplotDecoder| loop {
                let mut picture = core::mem::zeroed::<SplotPicture>();
                match splot_get_picture(decoder, &raw mut picture) {
                    SPLOT_OK => {
                        match picture.extended_layer_id {
                            3 => append(&picture, &mut raw_x3),
                            7 => append(&picture, &mut raw_x7),
                            other => panic!("unexpected extended_layer_id {other}"),
                        }
                        seen_xlayers.push(picture.extended_layer_id);
                        splot_picture_unref(&raw mut picture);
                    }
                    SPLOT_EAGAIN | SPLOT_EOF => break,
                    error => panic!("splot_get_picture failed: {error}"),
                }
            };

            for unit in &stream_units {
                loop {
                    match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                        SPLOT_OK => break,
                        SPLOT_EAGAIN => take(decoder),
                        error => panic!("splot_send_data failed: {error}"),
                    }
                }
                take(decoder);
            }
            splot_drain(decoder);
            take(decoder);
            splot_close(&raw mut decoder);
        }

        assert_eq!(seen_xlayers, expected_xlayers);
        if expected_xlayers.contains(&3) {
            let mut expected = Vec::new();
            context
                .decode_raw_bytes(
                    XLAYER_ISO,
                    DecodeOptions::default().with_extended_layer_selection(
                        splot_decode::ExtendedLayerSelection::OutputMask(1 << 3),
                    ),
                    &mut expected,
                )
                .unwrap();
            assert_eq!(raw_x3, expected);
        } else {
            assert!(raw_x3.is_empty());
        }
        if expected_xlayers.contains(&7) {
            let mut expected = Vec::new();
            context
                .decode_raw_bytes(
                    XLAYER_ISO,
                    DecodeOptions::default().with_extended_layer_selection(
                        splot_decode::ExtendedLayerSelection::OutputMask(1 << 7),
                    ),
                    &mut expected,
                )
                .unwrap();
            assert_eq!(raw_x7, expected);
        } else {
            assert!(raw_x7.is_empty());
        }
    }
}

fn append_rust_picture(picture: &Picture, out: &mut Vec<u8>) {
    for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        match picture.plane(plane) {
            Some(PictureSamples::Eight(plane)) => {
                let rect = plane.visible_rect();
                let stride = plane.stride_samples();
                let samples = plane.samples();
                for row in 0..rect.height() {
                    let start = (rect.y() + row) * stride + rect.x();
                    out.extend_from_slice(&samples[start..start + rect.width()]);
                }
            }
            Some(PictureSamples::Ten(plane)) => {
                let rect = plane.visible_rect();
                let stride = plane.stride_samples();
                let samples = plane.samples();
                for row in 0..rect.height() {
                    let start = (rect.y() + row) * stride + rect.x();
                    for &sample in &samples[start..start + rect.width()] {
                        out.extend_from_slice(&sample.to_le_bytes());
                    }
                }
            }
            None => {}
        }
    }
}

fn rust_streaming_outputs(
    stream_units: &[Vec<u8>],
    selection: OperatingPointSelection,
) -> Vec<(u8, u8, u8, Vec<u8>)> {
    let settings = DecoderSettings::default()
        .with_threads(ThreadCount::from(1usize))
        .with_operating_point_selection(selection);
    let mut decoder = Decoder::new(settings).unwrap();
    let mut frames = Vec::new();
    let mut take = |decoder: &mut Decoder| {
        while let Some(picture) = decoder.get_picture().unwrap() {
            let mut raw = Vec::new();
            append_rust_picture(&picture, &mut raw);
            frames.push((
                picture.extended_layer_id().get(),
                picture.embedded_layer_id().get(),
                picture.temporal_layer_id().get(),
                raw,
            ));
        }
    };
    for unit in stream_units {
        loop {
            match decoder.send_data(unit, DataProps::default()).unwrap() {
                SendStatus::Accepted => break,
                SendStatus::Full => take(&mut decoder),
            }
        }
        take(&mut decoder);
    }
    decoder.drain();
    take(&mut decoder);
    frames
}

#[test]
fn operating_point_selection_matches_batch_decoder_and_rejects_invalid() {
    const MSDO_OPS: &[u8] =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-msdo-ops-random-access.obu");
    let context = DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).unwrap();
    let mut reader = TemporalUnitReader::new(MSDO_OPS);
    let mut stream_units = Vec::new();
    while let Some(unit) = reader.next_temporal_unit().unwrap() {
        stream_units.push(unit.bytes.to_vec());
    }

    let canonical_none = SplotOperatingPoint {
        scope: SplotOperatingPointScope::None as u8,
        xlayer_id: 0,
        ops_id: 0,
        index: 0,
    };
    let canonical_invalid = SplotOperatingPoint {
        scope: u8::MAX,
        xlayer_id: 0,
        ops_id: 0,
        index: 0,
    };
    assert_eq!(splot_op_none(), canonical_none);
    assert_eq!(SplotOperatingPoint::default(), canonical_none);

    let invalid_constructed = [
        splot_op_global(16, 0),
        splot_op_global(0, 7),
        splot_op_global(256, 0),
        splot_op_global(0, 256),
        splot_op_global(u32::MAX, u32::MAX),
        splot_op_local(31, 0, 0),
        splot_op_local(0, 16, 0),
        splot_op_local(0, 0, 7),
        splot_op_local(256, 0, 0),
        splot_op_local(0, 256, 0),
        splot_op_local(0, 0, 256),
        splot_op_local(u32::MAX, 0, 0),
    ];
    for invalid in invalid_constructed {
        assert_eq!(invalid, canonical_invalid);
        assert_ne!(invalid, canonical_none);
    }

    let mut invalid_cases: Vec<(SplotOperatingPoint, u8, u8, u32)> = vec![
        (
            SplotOperatingPoint {
                scope: 0,
                xlayer_id: 1,
                ops_id: 0,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 0,
                xlayer_id: 0,
                ops_id: 1,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 0,
                xlayer_id: 0,
                ops_id: 0,
                index: 1,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 3,
                xlayer_id: 0,
                ops_id: 0,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: u8::MAX,
                xlayer_id: 0,
                ops_id: 0,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 1,
                xlayer_id: 1,
                ops_id: 0,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 1,
                xlayer_id: 0,
                ops_id: 16,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 1,
                xlayer_id: 0,
                ops_id: 0,
                index: 7,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 2,
                xlayer_id: 31,
                ops_id: 0,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 2,
                xlayer_id: 0,
                ops_id: 16,
                index: 0,
            },
            0,
            0,
            0,
        ),
        (
            SplotOperatingPoint {
                scope: 2,
                xlayer_id: 0,
                ops_id: 0,
                index: 7,
            },
            0,
            0,
            0,
        ),
        (splot_op_global(0, 1), 1, 0, 0),
        (splot_op_global(0, 1), 0, 1, 0),
        (splot_op_global(0, 1), 0, 0, 1u32 << 3),
        (splot_op_local(3, 2, 0), 1, 0, 0),
        (splot_op_local(3, 2, 0), 0, 1, 0),
        (splot_op_local(3, 2, 0), 0, 0, 1u32 << 3),
    ];
    for invalid in invalid_constructed {
        invalid_cases.push((invalid, 0, 0, 0));
    }

    unsafe {
        let zeroed_op = core::mem::zeroed::<SplotOperatingPoint>();
        assert_eq!(zeroed_op, canonical_none);
        let zeroed_settings = core::mem::zeroed::<SplotSettings>();
        assert_eq!(zeroed_settings.operating_point, canonical_none);

        let mut settings_uninit = core::mem::MaybeUninit::<SplotSettings>::uninit();
        splot_default_settings(settings_uninit.as_mut_ptr());
        let mut settings = settings_uninit.assume_init();
        settings.n_threads = 1;
        assert_eq!(settings.operating_point, canonical_none);

        for (op, expected) in [
            (
                splot_op_local(30, 15, 6),
                SplotOperatingPoint {
                    scope: SplotOperatingPointScope::Local as u8,
                    xlayer_id: 30,
                    ops_id: 15,
                    index: 6,
                },
            ),
            (
                splot_op_global(15, 6),
                SplotOperatingPoint {
                    scope: SplotOperatingPointScope::Global as u8,
                    xlayer_id: 0,
                    ops_id: 15,
                    index: 6,
                },
            ),
            (splot_op_none(), canonical_none),
            (
                splot_op_global(0, 0),
                SplotOperatingPoint {
                    scope: SplotOperatingPointScope::Global as u8,
                    xlayer_id: 0,
                    ops_id: 0,
                    index: 0,
                },
            ),
            (
                splot_op_local(0, 0, 0),
                SplotOperatingPoint {
                    scope: SplotOperatingPointScope::Local as u8,
                    xlayer_id: 0,
                    ops_id: 0,
                    index: 0,
                },
            ),
        ] {
            settings.operating_point = op;
            assert_eq!(settings.operating_point, expected);
            let mut decoder = ptr::null_mut();
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);
            splot_close(&raw mut decoder);
        }

        for (op, temporal_mask, embedded_mask, extended_mask) in invalid_cases {
            let mut s_uninit = core::mem::MaybeUninit::<SplotSettings>::uninit();
            splot_default_settings(s_uninit.as_mut_ptr());
            let mut s = s_uninit.assume_init();
            s.operating_point = op;
            s.temporal_output_mask = temporal_mask;
            s.embedded_output_mask = embedded_mask;
            s.extended_output_mask = extended_mask;
            let mut bad_decoder = ptr::null_mut();
            assert_eq!(splot_open(&raw mut bad_decoder, &raw const s), SPLOT_EINVAL);
            assert!(bad_decoder.is_null());
            assert_eq!(
                splot_open_with_atlases(&raw mut bad_decoder, &raw const s, ptr::null(), 0),
                SPLOT_EINVAL
            );
            assert!(bad_decoder.is_null());
        }

        let mut absent_uninit = core::mem::MaybeUninit::<SplotSettings>::uninit();
        splot_default_settings(absent_uninit.as_mut_ptr());
        let mut absent_settings = absent_uninit.assume_init();
        absent_settings.n_threads = 1;
        absent_settings.operating_point = splot_op_global(15, 6);
        let mut absent_decoder = ptr::null_mut();
        assert_eq!(
            splot_open(&raw mut absent_decoder, &raw const absent_settings),
            SPLOT_OK
        );
        let mut decode_failed = false;
        for unit in &stream_units {
            match splot_send_data(absent_decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                SPLOT_OK => {}
                SPLOT_EDECODE => {
                    decode_failed = true;
                    break;
                }
                error => panic!("unexpected send status for absent OPS: {error}"),
            }
            let mut picture = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(absent_decoder, &raw mut picture) {
                SPLOT_EAGAIN => {}
                SPLOT_EDECODE => {
                    decode_failed = true;
                    break;
                }
                status => panic!("unexpected get status for absent OPS: {status}"),
            }
        }
        if !decode_failed {
            splot_drain(absent_decoder);
            let mut picture = core::mem::zeroed::<SplotPicture>();
            assert_eq!(
                splot_get_picture(absent_decoder, &raw mut picture),
                SPLOT_EDECODE
            );
        }
        splot_close(&raw mut absent_decoder);
    }

    for (operating_point, selection, expected_xlayers) in [
        (splot_op_none(), OperatingPointSelection::None, None),
        (
            splot_op_global(0, 1),
            OperatingPointSelection::Global {
                ops_id: 0,
                op_index: 1,
            },
            Some(vec![3u8, 3, 3, 3, 3, 3]),
        ),
        (
            splot_op_global(1, 0),
            OperatingPointSelection::Global {
                ops_id: 1,
                op_index: 0,
            },
            Some(vec![3u8, 7, 3, 3, 7, 3, 3, 7, 3]),
        ),
        (
            splot_op_local(3, 2, 0),
            OperatingPointSelection::Local {
                xlayer_id: splot_core::types::ExtendedLayerId::from_bits(3),
                ops_id: 2,
                op_index: 0,
            },
            Some(vec![3u8, 7, 7, 3, 7, 7, 3, 7, 7]),
        ),
    ] {
        let mut s_uninit = core::mem::MaybeUninit::<SplotSettings>::uninit();
        let mut decoder = ptr::null_mut();
        let mut raw_x3 = Vec::new();
        let mut raw_x7 = Vec::new();
        let mut seen_xlayers = Vec::new();
        let mut c_frames = Vec::new();
        unsafe {
            splot_default_settings(s_uninit.as_mut_ptr());
            let mut settings = s_uninit.assume_init();
            settings.n_threads = 1;
            settings.operating_point = operating_point;
            assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);

            let mut take = |decoder: *mut SplotDecoder| loop {
                let mut picture = core::mem::zeroed::<SplotPicture>();
                match splot_get_picture(decoder, &raw mut picture) {
                    SPLOT_OK => {
                        let mut frame_raw = Vec::new();
                        append(&picture, &mut frame_raw);
                        match picture.extended_layer_id {
                            3 => raw_x3.extend_from_slice(&frame_raw),
                            7 => raw_x7.extend_from_slice(&frame_raw),
                            other => panic!("unexpected extended_layer_id {other}"),
                        }
                        seen_xlayers.push(picture.extended_layer_id);
                        c_frames.push((
                            picture.extended_layer_id,
                            picture.embedded_layer_id,
                            picture.temporal_layer_id,
                            frame_raw,
                        ));
                        splot_picture_unref(&raw mut picture);
                    }
                    SPLOT_EAGAIN | SPLOT_EOF => break,
                    error => panic!("splot_get_picture failed: {error}"),
                }
            };

            for unit in &stream_units {
                loop {
                    match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                        SPLOT_OK => break,
                        SPLOT_EAGAIN => take(decoder),
                        error => panic!("splot_send_data failed: {error}"),
                    }
                }
                take(decoder);
            }
            splot_drain(decoder);
            take(decoder);
            splot_close(&raw mut decoder);
        }

        if let Some(expected_xlayers) = expected_xlayers {
            assert_eq!(seen_xlayers, expected_xlayers);
        } else {
            assert!(seen_xlayers.contains(&3) && seen_xlayers.contains(&7));
        }
        assert_eq!(c_frames, rust_streaming_outputs(&stream_units, selection));
        let report = context
            .decode_hash_report_bytes(
                MSDO_OPS,
                DecodeOptions::default().with_operating_point_selection(selection),
            )
            .unwrap();
        assert_eq!(report.frames.len(), seen_xlayers.len());
        if !raw_x7.is_empty() {
            let x7_frames = seen_xlayers
                .iter()
                .fold(0usize, |acc, &x| acc + usize::from(x == 7));
            assert_eq!(raw_x7.len(), x7_frames * 80 * 64 * 3 / 2);
        }
        let x3_frames = seen_xlayers
            .iter()
            .fold(0usize, |acc, &x| acc + usize::from(x == 3));
        assert_eq!(raw_x3.len(), x3_frames * 64 * 64 * 3 / 2);
    }
}

#[test]
fn decode_example_preserves_failures_and_cleans_up_resources() {
    use std::process::Command;

    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let scratch =
        std::env::temp_dir().join(format!("splot-capi-decode-example-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    let harness = r#"
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "splot.h"

static int g_mode;
static int g_open_count;
static int g_close_count;
static int g_open_files;
static int g_live_pictures;
static int g_send_calls;
static int g_drain_calls;
static FILE *g_out_stream;
static unsigned char g_pixel[16];
static int g_dummy_decoder;

void splot_default_settings(SplotSettings *settings) {
    memset(settings, 0, sizeof *settings);
}

int splot_open(SplotDecoder **out, const SplotSettings *settings) {
    (void)settings;
    g_open_count++;
    *out = (SplotDecoder *)&g_dummy_decoder;
    return SPLOT_OK;
}

int splot_send_data(
    SplotDecoder *decoder, const uint8_t *data, size_t size, const SplotDataProps *props) {
    (void)decoder;
    (void)data;
    (void)size;
    (void)props;
    g_send_calls++;
    if ((g_mode == 1 || g_mode == 2) && g_send_calls == 1)
        return SPLOT_EAGAIN;
    if (g_mode == 2 && g_send_calls > 1)
        return SPLOT_ESTATE;
    return SPLOT_OK;
}

int splot_get_picture(SplotDecoder *decoder, SplotPicture *out) {
    (void)decoder;
    memset(out, 0, sizeof *out);
    if (g_mode == 2)
        return SPLOT_EDECODE;
    if (g_mode == 1 && g_live_pictures == 0) {
        out->planes[0].data = g_pixel;
        out->planes[0].stride = 4;
        out->planes[0].width = 4;
        out->planes[0].height = 1;
        out->width = 4;
        out->height = 1;
        out->bit_depth = 8;
        out->layout = SPLOT_PIXEL_LAYOUT_I400;
        out->internal = &g_dummy_decoder;
        g_live_pictures++;
        return SPLOT_OK;
    }
    return g_drain_calls ? SPLOT_EOF : SPLOT_EAGAIN;
}

void splot_picture_unref(SplotPicture *picture) {
    if (picture && picture->internal)
        g_live_pictures--;
    if (picture)
        memset(picture, 0, sizeof *picture);
}

void splot_drain(SplotDecoder *decoder) {
    (void)decoder;
    g_drain_calls++;
}

void splot_close(SplotDecoder **decoder) {
    if (decoder && *decoder) {
        g_close_count++;
        *decoder = NULL;
    }
}

const char *splot_version(void) {
    return "test";
}

static FILE *stub_fopen(const char *path, const char *mode) {
    FILE *stream = fopen(path, mode);
    if (stream) {
        g_open_files++;
        if (mode[0] == 'w')
            g_out_stream = stream;
    }
    return stream;
}

static int stub_fclose(FILE *stream) {
    assert(g_open_files > 0);
    g_open_files--;
    int fail = (g_mode == 4 && stream == g_out_stream);
    int rc = fclose(stream);
    return fail ? EOF : rc;
}

static size_t stub_fwrite(const void *ptr, size_t size, size_t nmemb, FILE *stream) {
    if (g_mode == 1)
        return 0;
    return fwrite(ptr, size, nmemb, stream);
}

static size_t stub_fread(void *ptr, size_t size, size_t nmemb, FILE *stream) {
    if (g_mode == 3 && size == 1 && nmemb == 12)
        return 0;
    return fread(ptr, size, nmemb, stream);
}

static int stub_ferror(FILE *stream) {
    if (g_mode == 3)
        return 1;
    return ferror(stream);
}

#undef fopen
#undef fclose
#undef fwrite
#undef fread
#undef ferror
#define fopen stub_fopen
#define fclose stub_fclose
#define fwrite stub_fwrite
#define fread stub_fread
#define ferror stub_ferror
#define main example_main
#include "decode.c"
#undef main
#undef ferror
#undef fread
#undef fwrite
#undef fclose
#undef fopen

int main(int argc, char **argv) {
    assert(argc == 4);
    g_mode = atoi(argv[1]);
    char *args[3] = { argv[0], argv[2], argv[3] };
    int rc = example_main(3, args);
    assert(g_open_count == g_close_count);
    assert(g_open_files == 0);
    assert(g_live_pictures == 0);
    if (g_mode == 1 || g_mode == 2)
        assert(g_send_calls == 1);
    assert(g_drain_calls == (rc == 0 || g_mode == 4));
    return rc;
}
"#;

    let src = scratch.join("harness.c");
    let bin = scratch.join("decode_harness");
    std::fs::write(&src, harness).unwrap();
    let compiler = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let compiled = Command::new(&compiler)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Wpedantic",
            "-Werror",
            "-I",
        ])
        .arg(crate_dir.join("include"))
        .arg("-I")
        .arg(crate_dir.join("examples"))
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "failed to compile decode.c harness:\n{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let mut ivf_one_frame = vec![0u8; 32];
    ivf_one_frame[..4].copy_from_slice(b"DKIF");
    ivf_one_frame[6] = 32;
    ivf_one_frame.extend_from_slice(&4u32.to_le_bytes());
    ivf_one_frame.extend_from_slice(&0u64.to_le_bytes());
    ivf_one_frame.extend_from_slice(&[1, 2, 3, 4]);

    let mut partial_header = ivf_one_frame.clone();
    partial_header.extend_from_slice(&[0u8; 5]);

    let truncated_payload = ivf_one_frame[..ivf_one_frame.len() - 2].to_vec();

    let mut truncated_ext_header = vec![0u8; 32];
    truncated_ext_header[..4].copy_from_slice(b"DKIF");
    truncated_ext_header[6] = 64;

    let input = scratch.join("input.ivf");
    let output = scratch.join("output.raw");
    let cases = [
        ("clean EOF", "0", ivf_one_frame.as_slice(), 0, None, None),
        (
            "write error during EAGAIN",
            "1",
            ivf_one_frame.as_slice(),
            1,
            Some("output write failed"),
            Some("-1"),
        ),
        (
            "decode error during EAGAIN",
            "2",
            ivf_one_frame.as_slice(),
            1,
            Some("-4"),
            Some("-5"),
        ),
        (
            "input read error",
            "3",
            ivf_one_frame.as_slice(),
            1,
            Some("input read failed"),
            None,
        ),
        (
            "output close error",
            "4",
            ivf_one_frame.as_slice(),
            1,
            Some("output write failed"),
            None,
        ),
        (
            "partial record header",
            "0",
            partial_header.as_slice(),
            1,
            Some("truncated IVF record header"),
            None,
        ),
        (
            "truncated payload",
            "0",
            truncated_payload.as_slice(),
            1,
            Some("truncated IVF frame"),
            None,
        ),
        (
            "truncated extended IVF header",
            "0",
            truncated_ext_header.as_slice(),
            1,
            Some("invalid IVF header"),
            None,
        ),
    ];

    for (label, mode, bytes, expected_code, must_contain, must_not_contain) in cases {
        std::fs::write(&input, bytes).unwrap();
        let out = Command::new(&bin)
            .arg(mode)
            .arg(&input)
            .arg(&output)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(expected_code), "{label}: {stderr}");
        if let Some(needle) = must_contain {
            assert!(stderr.contains(needle), "{label}: {stderr}");
        }
        if let Some(forbidden) = must_not_contain {
            assert!(!stderr.contains(forbidden), "{label}: {stderr}");
        }
    }

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn owning_outputs_reject_occupied_slots_and_picture_ref_shares_ownership() {
    struct SendPic(SplotPicture);
    unsafe impl Send for SendPic {}

    let expected = batch_raw(FIXTURES[0], false);
    let stream_units = units(FIXTURES[0]);
    let mut settings_uninit = core::mem::MaybeUninit::<SplotSettings>::uninit();
    unsafe {
        splot_default_settings(settings_uninit.as_mut_ptr());
        let mut settings = settings_uninit.assume_init();
        settings.n_threads = 1;

        let mut decoder = ptr::null_mut();
        assert_eq!(splot_open(&raw mut decoder, &raw const settings), SPLOT_OK);
        let original_decoder = decoder;
        assert_eq!(
            splot_open(&raw mut decoder, &raw const settings),
            SPLOT_EINVAL
        );
        assert_eq!(decoder, original_decoder);
        assert_eq!(
            splot_open_with_atlases(&raw mut decoder, &raw const settings, ptr::null(), 0),
            SPLOT_EINVAL
        );
        assert_eq!(decoder, original_decoder);

        for unit in &stream_units {
            assert_eq!(
                splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()),
                SPLOT_OK
            );
            let mut pic = core::mem::zeroed::<SplotPicture>();
            match splot_wait_picture(decoder, &raw mut pic) {
                SPLOT_OK => {
                    let saved_internal = pic.internal;
                    let saved_y = pic.planes[0].data;

                    assert_eq!(splot_get_picture(decoder, &raw mut pic), SPLOT_EINVAL);
                    assert_eq!(pic.internal, saved_internal);
                    assert_eq!(pic.planes[0].data, saved_y);

                    assert_eq!(
                        splot_get_picture(ptr::null_mut(), &raw mut pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(pic.internal, saved_internal);

                    assert_eq!(splot_wait_picture(decoder, &raw mut pic), SPLOT_EINVAL);
                    assert_eq!(pic.internal, saved_internal);
                    assert_eq!(pic.planes[0].data, saved_y);

                    assert_eq!(
                        splot_picture_ref(&raw mut pic, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(pic.internal, saved_internal);

                    assert_eq!(splot_picture_ref(&raw mut pic, ptr::null()), SPLOT_EINVAL);
                    assert_eq!(pic.internal, saved_internal);

                    assert_eq!(
                        splot_apply_grain(&raw mut pic, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(pic.internal, saved_internal);

                    assert_eq!(splot_apply_grain(&raw mut pic, ptr::null()), SPLOT_EINVAL);
                    assert_eq!(pic.internal, saved_internal);

                    let mut other = core::mem::zeroed::<SplotPicture>();
                    assert_eq!(splot_picture_ref(&raw mut other, &raw const pic), SPLOT_OK);
                    assert_eq!(
                        splot_picture_ref(&raw mut other, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(
                        splot_apply_grain(&raw mut other, &raw const pic),
                        SPLOT_EINVAL
                    );
                    assert_eq!(other.planes, pic.planes);
                    assert_eq!(other.internal, pic.internal);

                    splot_picture_unref(&raw mut other);
                    assert!(other.internal.is_null());
                    splot_picture_unref(&raw mut pic);
                    assert!(pic.internal.is_null());
                    break;
                }
                SPLOT_EAGAIN => {}
                status => panic!("unexpected wait_picture status: {status}"),
            }
        }

        splot_flush(decoder);
        let mut raw = Vec::new();
        for unit in &stream_units {
            loop {
                match splot_send_data(decoder, unit.as_ptr(), unit.len(), ptr::null()) {
                    SPLOT_OK => break,
                    SPLOT_EAGAIN => {
                        let mut early = core::mem::zeroed::<SplotPicture>();
                        if splot_get_picture(decoder, &raw mut early) == SPLOT_OK {
                            append(&early, &mut raw);
                            splot_picture_unref(&raw mut early);
                        }
                    }
                    status => panic!("unexpected send_data status: {status}"),
                }
            }
        }
        splot_drain(decoder);

        let mut holder = core::mem::zeroed::<SplotPicture>();
        assert_eq!(splot_get_picture(decoder, &raw mut holder), SPLOT_OK);
        let holder_internal = holder.internal;
        let holder_y = holder.planes[0].data;

        assert_eq!(splot_get_picture(decoder, &raw mut holder), SPLOT_EINVAL);
        assert_eq!(splot_wait_picture(decoder, &raw mut holder), SPLOT_EINVAL);
        assert_eq!(holder.internal, holder_internal);
        assert_eq!(holder.planes[0].data, holder_y);

        append(&holder, &mut raw);
        let mut ref_a = core::mem::zeroed::<SplotPicture>();
        let mut ref_b = core::mem::zeroed::<SplotPicture>();
        assert_eq!(
            splot_picture_ref(&raw mut ref_a, &raw const holder),
            SPLOT_OK
        );
        assert_eq!(
            splot_picture_ref(&raw mut ref_b, &raw const ref_a),
            SPLOT_OK
        );
        assert_eq!(ref_a.planes, holder.planes);
        assert_eq!(ref_b.planes, holder.planes);
        assert_eq!(ref_a.provenance, holder.provenance);
        assert_eq!(ref_a.film_grain_state, SplotFilmGrainState::None);

        let mut rest = Vec::new();
        loop {
            let mut next = core::mem::zeroed::<SplotPicture>();
            match splot_get_picture(decoder, &raw mut next) {
                SPLOT_OK => rest.push(next),
                SPLOT_EOF => break,
                status => panic!("unexpected drain status: {status}"),
            }
        }
        splot_close(&raw mut decoder);
        assert!(decoder.is_null());

        for mut pic in rest {
            append(&pic, &mut raw);
            splot_picture_unref(&raw mut pic);
        }
        assert!(raw == expected);

        splot_picture_unref(&raw mut holder);
        assert!(holder.internal.is_null());
        let mut ref_a_raw = Vec::new();
        append(&ref_a, &mut ref_a_raw);
        let mut ref_b_raw = Vec::new();
        append(&ref_b, &mut ref_b_raw);
        assert_eq!(ref_a_raw, ref_b_raw);

        let moved = SendPic(ref_b);
        std::thread::spawn(move || {
            let mut moved = moved;
            splot_picture_unref(&raw mut moved.0);
            assert!(moved.0.internal.is_null());
        })
        .join()
        .unwrap();
        splot_picture_unref(&raw mut ref_a);
        assert!(ref_a.internal.is_null());

        let mut dirty_empty = core::mem::zeroed::<SplotPicture>();
        dirty_empty.width = 999;
        let empty = core::mem::zeroed::<SplotPicture>();
        assert_eq!(
            splot_picture_ref(&raw mut dirty_empty, &raw const empty),
            SPLOT_EINVAL
        );
        assert_eq!(dirty_empty.width, 0);
        assert!(dirty_empty.internal.is_null());
        assert_eq!(
            splot_picture_ref(&raw mut dirty_empty, ptr::null()),
            SPLOT_EINVAL
        );
        dirty_empty.width = 555;
        assert_eq!(
            splot_picture_ref(&raw mut dirty_empty, &raw const dirty_empty),
            SPLOT_EINVAL
        );
        assert_eq!(dirty_empty.width, 555);
        assert_eq!(
            splot_picture_ref(ptr::null_mut(), &raw const empty),
            SPLOT_EINVAL
        );
        dirty_empty.width = 777;
        assert_eq!(
            splot_get_picture(ptr::null_mut(), &raw mut dirty_empty),
            SPLOT_EINVAL
        );
        assert_eq!(dirty_empty.width, 0);

        let unaligned_pic = (&raw mut dirty_empty).wrapping_byte_add(1);
        assert_eq!(
            splot_picture_ref(unaligned_pic, &raw const empty),
            SPLOT_EINVAL
        );
        let unaligned_dec = (&raw mut decoder).wrapping_byte_add(1);
        assert_eq!(splot_open(unaligned_dec, &raw const settings), SPLOT_EINVAL);
        let mut aligned_buf = [0usize; 8];
        let buf_ptr = aligned_buf.as_mut_ptr();
        let overlap_settings = buf_ptr.cast::<SplotSettings>();
        splot_default_settings(overlap_settings);
        let overlap_dec = buf_ptr.cast::<*mut SplotDecoder>();
        assert_eq!(splot_open(overlap_dec, overlap_settings), SPLOT_EINVAL);
    }
}

#[test]
fn picture_ref_preserves_pending_grain_and_atlas_metadata_in_either_release_order() {
    let clean = batch_raw(FILM_GRAIN, true);
    let grained = batch_raw(FILM_GRAIN, false);
    assert!(clean != grained);

    for release_source_first in [false, true] {
        let mut orig_raw = Vec::new();
        let mut ref_raw = Vec::new();
        let mut post_unref_raw = Vec::new();
        let mut grained_raw = Vec::new();
        for mut source in pictures(FILM_GRAIN, 1, 1) {
            unsafe {
                let mut retained = core::mem::zeroed::<SplotPicture>();
                assert_eq!(
                    splot_picture_ref(&raw mut retained, &raw const source),
                    SPLOT_OK
                );
                assert_eq!(retained.planes, source.planes);
                assert_eq!(retained.film_grain_state, SplotFilmGrainState::Pending);

                let mut applied = core::mem::zeroed::<SplotPicture>();
                assert_eq!(
                    splot_apply_grain(&raw mut applied, &raw const retained),
                    SPLOT_OK
                );
                assert_eq!(applied.film_grain_state, SplotFilmGrainState::Applied);
                let mut applied_ref = core::mem::zeroed::<SplotPicture>();
                assert_eq!(
                    splot_picture_ref(&raw mut applied_ref, &raw const applied),
                    SPLOT_OK
                );
                assert_eq!(applied_ref.film_grain_state, SplotFilmGrainState::Applied);
                splot_picture_unref(&raw mut applied_ref);
                assert_ne!(applied.planes[0].data, retained.planes[0].data);
                assert_eq!(applied.provenance, source.provenance);

                append(&source, &mut orig_raw);
                append(&retained, &mut ref_raw);
                append(&applied, &mut grained_raw);

                let (first, second) = if release_source_first {
                    (&mut source, &mut retained)
                } else {
                    (&mut retained, &mut source)
                };
                splot_picture_unref(first);
                append(second, &mut post_unref_raw);
                splot_picture_unref(second);
                splot_picture_unref(&raw mut applied);
            }
        }
        assert!(orig_raw == clean);
        assert!(ref_raw == clean);
        assert!(post_unref_raw == clean);
        assert!(grained_raw == grained);
    }

    let atlas_pics = pictures(ATLAS, 1, 0);
    assert!(!atlas_pics.is_empty());
    for mut source in atlas_pics {
        unsafe {
            let mut retained = core::mem::zeroed::<SplotPicture>();
            assert_eq!(
                splot_picture_ref(&raw mut retained, &raw const source),
                SPLOT_OK
            );
            let mut grained = core::mem::zeroed::<SplotPicture>();
            assert_eq!(
                splot_apply_grain(&raw mut grained, &raw const source),
                SPLOT_OK
            );
            assert_eq!(retained.atlas_count, source.atlas_count);
            assert_eq!(grained.atlas_count, source.atlas_count);
            assert_eq!(retained.provenance, source.provenance);
            assert_eq!(grained.provenance, source.provenance);
            splot_picture_unref(&raw mut source);
            let ref_info = atlas_info(&retained, 0);
            let grain_info = atlas_info(&grained, 0);
            assert_eq!(
                (
                    ref_info.scope_xlayer_id,
                    ref_info.atlas_id,
                    ref_info.layout.atlas_offset
                ),
                (
                    grain_info.scope_xlayer_id,
                    grain_info.atlas_id,
                    grain_info.layout.atlas_offset
                )
            );
            splot_picture_unref(&raw mut retained);
            splot_picture_unref(&raw mut grained);
        }
    }
}

#[test]
fn plane_views_and_aligned_storage_cover_crops_layouts_and_grain() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/valid");
    let cases = [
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
    ];

    let zero_storage = unsafe { core::mem::zeroed::<SplotPlaneStorage>() };
    let query_storage = |pic: *const SplotPicture, plane: u32| {
        query_view(|out| unsafe { splot_picture_plane_storage(pic, plane, out) })
    };

    for (name, expect_nonzero_crop, expect_mono) in cases {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let expected = batch_raw(&bytes, false);
        let mut from_visible = Vec::new();
        let mut from_storage = Vec::new();
        let mut saw_crop = false;

        for mut pic in pictures(&bytes, 1, 0) {
            append(&pic, &mut from_visible);
            let sample_bytes = (pic.bit_depth as usize).div_ceil(8);
            assert_eq!(pic.layout == SplotPixelLayout::I400, expect_mono);

            for plane in 0u32..3 {
                let (rc, storage) = query_storage(&raw const pic, plane);
                assert_eq!(rc, SPLOT_OK, "{name} plane {plane}");
                let view = pic.planes[plane as usize];

                if expect_mono && plane > 0 {
                    assert!(view.data.is_null());
                    assert_eq!(storage, zero_storage);
                    continue;
                }

                assert!(!storage.data.is_null());
                assert_eq!(storage.data.addr() % 64, 0, "{name} plane {plane} align");
                assert!(storage.stride > 0 && storage.stride % 64 == 0);
                assert_eq!(view.stride, storage.stride);
                assert_eq!(view.width, storage.visible_width);
                assert_eq!(view.height, storage.visible_height);
                assert!(storage.visible_x + storage.visible_width <= storage.storage_width);
                assert!(storage.visible_y + storage.visible_height <= storage.storage_height);
                assert!(storage.storage_width as usize * sample_bytes <= storage.stride as usize);

                if storage.visible_x > 0 || storage.visible_y > 0 {
                    saw_crop = true;
                }
                let expected_ptr = unsafe {
                    storage
                        .data
                        .cast::<u8>()
                        .offset(storage.visible_y as isize * storage.stride)
                        .add(storage.visible_x as usize * sample_bytes)
                };
                assert_eq!(view.data.cast::<u8>(), expected_ptr, "{name} plane {plane}");

                let span_bytes = storage.stride as usize * storage.storage_height as usize;
                let backing =
                    unsafe { core::slice::from_raw_parts(storage.data.cast::<u8>(), span_bytes) };
                for row in 0..storage.visible_height as usize {
                    let start = (storage.visible_y as usize + row) * storage.stride as usize
                        + storage.visible_x as usize * sample_bytes;
                    let len = storage.visible_width as usize * sample_bytes;
                    from_storage.extend_from_slice(&backing[start..start + len]);
                }
            }

            unsafe {
                let mut retained = core::mem::zeroed::<SplotPicture>();
                assert_eq!(
                    splot_picture_ref(&raw mut retained, &raw const pic),
                    SPLOT_OK
                );
                assert_eq!(
                    query_storage(&raw const retained, 0),
                    query_storage(&raw const pic, 0)
                );
                splot_picture_unref(&raw mut retained);
                splot_picture_unref(&raw mut pic);
            }
        }

        assert!(from_visible == expected, "{name} visible parity");
        assert!(from_storage == expected, "{name} storage parity");
        if expect_nonzero_crop {
            assert!(saw_crop, "{name} expected nonzero crop");
        }
    }

    for mut source in pictures(FILM_GRAIN, 1, 1) {
        unsafe {
            let mut grained = core::mem::zeroed::<SplotPicture>();
            assert_eq!(
                splot_apply_grain(&raw mut grained, &raw const source),
                SPLOT_OK
            );
            for plane in 0u32..3 {
                let (src_rc, src_s) = query_storage(&raw const source, plane);
                let (grn_rc, grn_s) = query_storage(&raw const grained, plane);
                assert_eq!((src_rc, grn_rc), (SPLOT_OK, SPLOT_OK));
                assert_ne!(src_s.data, grn_s.data);
                assert_eq!(grn_s.data.addr() % 64, 0);
                assert_eq!((grn_s.visible_x, grn_s.visible_y), (0, 0));
                assert_eq!(grained.planes[plane as usize].data, grn_s.data);
                assert_eq!(grained.planes[plane as usize].width, grn_s.visible_width);
                assert_eq!(grained.planes[plane as usize].height, grn_s.visible_height);
            }

            let empty = core::mem::zeroed::<SplotPicture>();
            let unaligned_pic = (&raw const source).wrapping_byte_add(1);
            for (pic_ptr, plane) in [
                (&raw const source, 3),
                (&raw const empty, 0),
                (ptr::null(), 0),
                (unaligned_pic, 0),
            ] {
                assert_eq!(query_storage(pic_ptr, plane), (SPLOT_EINVAL, zero_storage));
            }

            let saved_planes = source.planes;
            let mut out = core::mem::MaybeUninit::<SplotPlaneStorage>::uninit();
            for bad_out in [
                ptr::null_mut(),
                out.as_mut_ptr().wrapping_byte_add(1),
                (&raw mut source).cast::<SplotPlaneStorage>(),
            ] {
                assert_eq!(
                    splot_picture_plane_storage(&raw const source, 0, bad_out),
                    SPLOT_EINVAL
                );
            }
            assert_eq!(source.planes, saved_planes);

            splot_picture_unref(&raw mut grained);
            splot_picture_unref(&raw mut source);
        }
    }
}
