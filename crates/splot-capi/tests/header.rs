// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The committed C header must match what cbindgen generates from the crate.

use std::io::Write as _;
use std::process::{Command, Stdio};

#[test]
fn the_committed_header_matches_the_rust_api() {
    let crate_dir = env!("CARGO_MANIFEST_DIR");
    let config = cbindgen::Config::from_file(format!("{crate_dir}/cbindgen.toml")).unwrap();
    let mut generated = Vec::new();
    cbindgen::generate_with_config(crate_dir, config)
        .unwrap()
        .write(&mut generated);
    let path = format!("{crate_dir}/include/splot.h");
    if std::env::var_os("SPLOT_BLESS_HEADER").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    assert_eq!(
        String::from_utf8(generated).unwrap(),
        std::fs::read_to_string(&path).unwrap_or_default(),
        "include/splot.h is stale; regenerate it with SPLOT_BLESS_HEADER=1 cargo test -p splot-capi --test header"
    );
}

#[test]
fn the_header_compiles_for_c_and_cpp_operating_point_usage() {
    let include_dir = format!("{}/include", env!("CARGO_MANIFEST_DIR"));
    let c_source = r#"
#include "splot.h"

_Static_assert(sizeof(SplotOperatingPoint) == 4, "SplotOperatingPoint size");
_Static_assert(sizeof(SplotSettings) == 40, "SplotSettings size");
_Static_assert(offsetof(SplotSettings, operating_point) == 16, "operating_point offset");
_Static_assert(offsetof(SplotSettings, reserved) == 20, "reserved offset");
_Static_assert(SPLOT_ATLAS_MODE_ENHANCED == 0, "Enhanced mode");
_Static_assert(SPLOT_ATLAS_MODE_BASIC == 1, "Basic mode");
_Static_assert(SPLOT_ATLAS_MODE_SINGLE == 2, "Single mode");
_Static_assert(SPLOT_ATLAS_MODE_MULTISTREAM == 3, "Multistream mode");
_Static_assert(SPLOT_ATLAS_MODE_MULTISTREAM_ALPHA == 4, "MultistreamAlpha mode");
_Static_assert(SPLOT_FILM_GRAIN_STATE_NONE == 0, "Grain none");
_Static_assert(SPLOT_FILM_GRAIN_STATE_PENDING == 1, "Grain pending");
_Static_assert(SPLOT_FILM_GRAIN_STATE_APPLIED == 2, "Grain applied");
_Static_assert(SPLOT_FRAME_TYPE_NONE == 0, "Frame type none");
_Static_assert(SPLOT_FRAME_TYPE_KEY == 1, "Frame type key");
_Static_assert(SPLOT_FRAME_TYPE_INTER == 2, "Frame type inter");
_Static_assert(SPLOT_FRAME_TYPE_INTRA_ONLY == 3, "Frame type intra-only");
_Static_assert(SPLOT_FRAME_TYPE_SWITCH == 4, "Frame type switch");

int configure_c(SplotDecoder **out) {
    SplotSettings zeroed = {0};
    SplotSettings settings;
    splot_default_settings(&settings);
    if (zeroed.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_NONE) {
        return SPLOT_EINVAL;
    }
    settings.operating_point = splot_op_local(5, 0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_LOCAL) {
        return SPLOT_EINVAL;
    }
    settings.operating_point = splot_op_global(0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_GLOBAL) {
        return SPLOT_EINVAL;
    }
    settings.max_frames_in_flight = 1;
    settings.operating_point = splot_op_none();
    int rc = splot_open(out, &settings);
    if (rc != SPLOT_OK) {
        return rc;
    }
    SplotPicture pic = {0};
    SplotPicture copy = {0};
    rc = splot_get_picture(*out, &pic);
    if (rc == SPLOT_OK) {
        SplotPlaneStorage storage;
        SplotAtlasInfo atlas_info;
        SplotAtlasSegment atlas_segment;
        SplotFilmGrainState grain = pic.film_grain_state;
        SplotFrameType frame_type = pic.frame_type;
        (void)grain;
        (void)frame_type;
        (void)pic.planes[0].width;
        (void)pic.provenance.coded.offset;
        (void)pic.provenance.display.offset;
        (void)pic.provenance.sequence_header.offset;
        if (splot_picture_atlas_info(&pic, 0, &atlas_info) == SPLOT_OK && atlas_info.has_layout) {
            if (atlas_info.layout.mode == SPLOT_ATLAS_MODE_ENHANCED) {
                (void)atlas_info.layout.enhanced.region_columns;
            }
            (void)splot_picture_atlas_segment(&pic, 0, 0, &atlas_segment);
        }
        rc = splot_picture_plane_storage(&pic, 0, &storage);
        if (rc == SPLOT_OK) {
            rc = splot_picture_ref(&copy, &pic);
        }
        splot_picture_unref(&copy);
        splot_picture_unref(&pic);
    }
    SplotDataProps props = {0};
    rc = splot_send_data(*out, NULL, 0, &props);
    if (rc == SPLOT_OK) {
        rc = splot_wait_picture(*out, &pic);
        if (rc == SPLOT_OK) {
            splot_picture_unref(&pic);
        }
    }
    splot_drain(*out);
    (void)splot_strerror(rc);
    (void)splot_decoder_error(*out);
    splot_flush(*out);
    splot_close(out);
    return rc;
}
"#;
    let cpp_source = r#"
#include "splot.h"

static_assert(sizeof(SplotOperatingPoint) == 4);
static_assert(sizeof(SplotSettings) == 40);
static_assert(offsetof(SplotSettings, operating_point) == 16);
static_assert(offsetof(SplotSettings, reserved) == 20);
static_assert(SPLOT_ATLAS_MODE_ENHANCED == 0);
static_assert(SPLOT_ATLAS_MODE_BASIC == 1);
static_assert(SPLOT_ATLAS_MODE_SINGLE == 2);
static_assert(SPLOT_ATLAS_MODE_MULTISTREAM == 3);
static_assert(SPLOT_ATLAS_MODE_MULTISTREAM_ALPHA == 4);
static_assert(SPLOT_FILM_GRAIN_STATE_NONE == 0);
static_assert(SPLOT_FILM_GRAIN_STATE_PENDING == 1);
static_assert(SPLOT_FILM_GRAIN_STATE_APPLIED == 2);
static_assert(SPLOT_FRAME_TYPE_NONE == 0);
static_assert(SPLOT_FRAME_TYPE_KEY == 1);
static_assert(SPLOT_FRAME_TYPE_INTER == 2);
static_assert(SPLOT_FRAME_TYPE_INTRA_ONLY == 3);
static_assert(SPLOT_FRAME_TYPE_SWITCH == 4);

int configure_cpp(SplotDecoder **out) {
    SplotSettings zeroed{};
    SplotSettings settings{};
    splot_default_settings(&settings);
    if (zeroed.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_NONE) {
        return SPLOT_EINVAL;
    }
    settings.operating_point = splot_op_local(5, 0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_LOCAL) {
        return SPLOT_EINVAL;
    }
    settings.operating_point = splot_op_global(0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_GLOBAL) {
        return SPLOT_EINVAL;
    }
    settings.max_frames_in_flight = 1;
    settings.operating_point = splot_op_none();
    int rc = splot_open(out, &settings);
    if (rc != SPLOT_OK) {
        return rc;
    }
    SplotPicture pic{};
    SplotPicture copy{};
    rc = splot_get_picture(*out, &pic);
    if (rc == SPLOT_OK) {
        SplotPlaneStorage storage;
        SplotAtlasInfo atlas_info;
        SplotAtlasSegment atlas_segment;
        SplotFilmGrainState grain = pic.film_grain_state;
        SplotFrameType frame_type = pic.frame_type;
        (void)grain;
        (void)frame_type;
        (void)pic.planes[0].width;
        (void)pic.provenance.coded.offset;
        (void)pic.provenance.display.offset;
        (void)pic.provenance.sequence_header.offset;
        if (splot_picture_atlas_info(&pic, 0, &atlas_info) == SPLOT_OK && atlas_info.has_layout) {
            if (atlas_info.layout.mode == SPLOT_ATLAS_MODE_ENHANCED) {
                (void)atlas_info.layout.enhanced.region_columns;
            }
            (void)splot_picture_atlas_segment(&pic, 0, 0, &atlas_segment);
        }
        rc = splot_picture_plane_storage(&pic, 0, &storage);
        if (rc == SPLOT_OK) {
            rc = splot_picture_ref(&copy, &pic);
        }
        splot_picture_unref(&copy);
        splot_picture_unref(&pic);
    }
    SplotDataProps props{};
    rc = splot_send_data(*out, nullptr, 0, &props);
    if (rc == SPLOT_OK) {
        rc = splot_wait_picture(*out, &pic);
        if (rc == SPLOT_OK) {
            splot_picture_unref(&pic);
        }
    }
    splot_drain(*out);
    (void)splot_strerror(rc);
    (void)splot_decoder_error(*out);
    splot_flush(*out);
    splot_close(out);
    return rc;
}
"#;

    for (env_var, default_cc, std_flag, lang, source) in [
        ("CC", "cc", "-std=c11", "c", c_source),
        ("CXX", "c++", "-std=c++17", "c++", cpp_source),
    ] {
        let compiler = std::env::var(env_var).unwrap_or_else(|_| default_cc.to_owned());
        let mut child = Command::new(&compiler)
            .args([
                std_flag,
                "-Wall",
                "-Wextra",
                "-Wpedantic",
                "-Werror",
                "-fsyntax-only",
                "-I",
                &include_dir,
                "-x",
                lang,
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|err| panic!("failed to invoke `{compiler}` for {lang}: {err}"));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "`{compiler}` ({std_flag}) rejected include/splot.h:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
