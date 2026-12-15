// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The committed C header must match what cbindgen generates from the crate.

use std::io::Write as _;
use std::process::{Command, Stdio};

#[test]
fn the_committed_header_matches_the_rust_api() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let cfg = cbindgen::Config::from_file(format!("{dir}/cbindgen.toml")).unwrap();
    let mut generated = Vec::new();
    cbindgen::generate_with_config(dir, cfg)
        .unwrap()
        .write(&mut generated);
    let path = format!("{dir}/include/splot.h");
    if std::env::var_os("SPLOT_BLESS_HEADER").is_some() {
        std::fs::write(&path, &generated).unwrap();
    }
    assert_eq!(
        String::from_utf8(generated).unwrap(),
        std::fs::read_to_string(&path).unwrap_or_default(),
        "include/splot.h is stale; regenerate with SPLOT_BLESS_HEADER=1 cargo test -p splot-capi --test header"
    );
}

#[test]
fn the_header_compiles_for_c_and_cpp_operating_point_usage() {
    let include_dir = format!("{}/include", env!("CARGO_MANIFEST_DIR"));
    let body = r#"
#include "splot.h"
#ifdef __cplusplus
#define SA(expr) static_assert(expr)
#define ZERO {}
#define NULLPTR nullptr
#else
#define SA(expr) _Static_assert(expr, #expr)
#define ZERO {0}
#define NULLPTR NULL
#endif
SA(sizeof(SplotOperatingPoint) == 4);
SA(sizeof(SplotSettings) == 40);
SA(offsetof(SplotSettings, operating_point) == 16);
SA(offsetof(SplotSettings, reserved) == 20);
SA(SPLOT_ATLAS_MODE_ENHANCED == 0);
SA(SPLOT_ATLAS_MODE_BASIC == 1);
SA(SPLOT_ATLAS_MODE_SINGLE == 2);
SA(SPLOT_ATLAS_MODE_MULTISTREAM == 3);
SA(SPLOT_ATLAS_MODE_MULTISTREAM_ALPHA == 4);
SA(SPLOT_FILM_GRAIN_STATE_NONE == 0);
SA(SPLOT_FILM_GRAIN_STATE_PENDING == 1);
SA(SPLOT_FILM_GRAIN_STATE_APPLIED == 2);
SA(SPLOT_FRAME_TYPE_NONE == 0);
SA(SPLOT_FRAME_TYPE_KEY == 1);
SA(SPLOT_FRAME_TYPE_INTER == 2);
SA(SPLOT_FRAME_TYPE_INTRA_ONLY == 3);
SA(SPLOT_FRAME_TYPE_SWITCH == 4);
int configure(SplotDecoder **out) {
    SplotSettings zeroed = ZERO, settings = ZERO;
    splot_default_settings(&settings);
    if (zeroed.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_NONE) return SPLOT_EINVAL;
    settings.operating_point = splot_op_local(5, 0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_LOCAL) return SPLOT_EINVAL;
    settings.operating_point = splot_op_global(0, 2);
    if (settings.operating_point.scope != SPLOT_OPERATING_POINT_SCOPE_GLOBAL) return SPLOT_EINVAL;
    settings.max_frames_in_flight = 1;
    settings.operating_point = splot_op_none();
    int rc = splot_open(out, &settings);
    if (rc != SPLOT_OK) return rc;
    SplotPicture pic = ZERO, copy = ZERO;
    rc = splot_get_picture(*out, &pic);
    if (rc == SPLOT_OK) {
        SplotPlaneStorage st; SplotAtlasInfo ai; SplotAtlasSegment asg;
        (void)pic.film_grain_state; (void)pic.frame_type; (void)pic.planes[0].width;
        (void)pic.provenance.coded.offset; (void)pic.provenance.display.offset; (void)pic.provenance.sequence_header.offset;
        if (splot_picture_atlas_info(&pic, 0, &ai) == SPLOT_OK && ai.has_layout) {
            if (ai.layout.mode == SPLOT_ATLAS_MODE_ENHANCED) (void)ai.layout.enhanced.region_columns;
            (void)splot_picture_atlas_segment(&pic, 0, 0, &asg);
        }
        if ((rc = splot_picture_plane_storage(&pic, 0, &st)) == SPLOT_OK) rc = splot_picture_ref(&copy, &pic);
        splot_picture_unref(&copy); splot_picture_unref(&pic);
    }
    SplotDataProps props = ZERO;
    if ((rc = splot_send_data(*out, NULLPTR, 0, &props)) == SPLOT_OK && (rc = splot_wait_picture(*out, &pic)) == SPLOT_OK) splot_picture_unref(&pic);
    splot_drain(*out); (void)splot_strerror(rc); (void)splot_decoder_error(*out); splot_flush(*out); splot_close(out);
    return rc;
}
"#;
    for (env_var, def, std_flag, lang) in [
        ("CC", "cc", "-std=c11", "c"),
        ("CXX", "c++", "-std=c++17", "c++"),
    ] {
        let cc = std::env::var(env_var).unwrap_or_else(|_| def.to_owned());
        let mut child = Command::new(&cc)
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
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "`{cc}` ({std_flag}) rejected include/splot.h:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
