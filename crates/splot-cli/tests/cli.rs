// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end CLI tests against the committed fixtures.

#![expect(clippy::expect_used, reason = "fails the test")]

mod common;
use common::{
    Tmp, assert_contains_all, check_json_subset as chk, fixture, run_flags, splot, validate,
};
use serde_json::Value;
use std::path::Path;

fn inspect_json(path: &Path) -> Value {
    let out = splot(&["inspect", "--json", path.to_str().expect("utf8")]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON")
}
fn ivf_stream(payloads: &[&[u8]]) -> Vec<u8> {
    let mut data = Vec::new();
    let hdr = splot_core::ivf::IvfHeader::new(*b"AV02", 16, 16, 24, 1, payloads.len() as u32);
    splot_core::ivf::write_ivf_header(&mut data, &hdr).expect("hdr");
    for (pts, pl) in payloads.iter().enumerate() {
        splot_core::ivf::write_ivf_frame(&mut data, pts as u64, pl).expect("frame");
    }
    data
}
fn ivf_with_partial_tail() -> Vec<u8> {
    let mut d = ivf_stream(&[&[0x01, 0x08]]);
    d.extend_from_slice(&1148u32.to_le_bytes());
    d.extend_from_slice(&6480u64.to_le_bytes()[..6]);
    d
}
fn find_rec(fix: &str, key: &str, syntax: &str) -> Value {
    let j = inspect_json(&fixture(fix));
    let r = j
        .as_array()
        .expect("arr")
        .iter()
        .find(|r| r.get(key).is_some())
        .expect("rec");
    chk(
        &r["payload_status"],
        &format!(r#"{{"status":"parsed","syntax":"{syntax}"}}"#),
    );
    r[key].clone()
}
fn val_out(name: &str, flags: &[&str], code: i32, needles: &[&str]) {
    let out = validate(name, flags);
    let s = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(code), "{name}: {s}");
    assert_contains_all(&s, needles);
}

#[test]
fn validate_cli_fixtures_ivf_stdin_and_flags() {
    val_out(
        "conformant.av2",
        &[],
        1,
        &["celu/missing-output-frame-unit"],
    );
    val_out(
        "bad-global-xlayer.av2",
        &[],
        1,
        &["obu-header/global-xlayer-required", "NOT conformant"],
    );
    val_out(
        "bad-global-xlayer.av2",
        &["--json"],
        1,
        &["\"rule_id\": \"obu-header/global-xlayer-required\""],
    );
    val_out(
        "bad-global-xlayer.av2",
        &["--max-diagnostics", "1"],
        1,
        &[
            "... 1 more diagnostic(s) not shown (--max-diagnostics 1)",
            "2 error(s), 0 warning(s), 0 info",
        ],
    );
    val_out("frame-header-core.av2", &[], 0, &[]);
    val_out(
        "frame-header-core.av2",
        &["--summary-only"],
        0,
        &["conformant"],
    );
    val_out("frame-header-core-mfh.av2", &[], 0, &["conformant"]);
    val_out("frame-header-prefix.av2", &[], 0, &["conformant"]);
    val_out(
        "quantizer-matrix.av2",
        &[],
        1,
        &["celu/missing-output-frame-unit"],
    );
    val_out(
        "film-grain.av2",
        &[],
        1,
        &["celu/missing-output-frame-unit"],
    );
    for name in ["operating-point-set.av2", "buffer-removal-timing.av2"] {
        val_out(
            name,
            &[],
            1,
            &["obu-order/temporal-unit-without-coded-layer", "1 error(s)"],
        );
    }
    assert_eq!(validate("truncated.av2", &[]).status.code(), Some(1));
    assert_eq!(validate("does-not-exist.av2", &[]).status.code(), Some(2));
    assert_eq!(
        validate(
            "bad-global-xlayer.av2",
            &["--max-diagnostics", "notanumber"]
        )
        .status
        .code(),
        Some(2)
    );
    let bad = validate("bad-global-xlayer.av2", &["--summary-only"]);
    let bs = String::from_utf8_lossy(&bad.stdout);
    assert!(
        bad.status.code() == Some(1)
            && !bs.contains("obu-header/global-xlayer-required")
            && bs.contains("2 error(s)")
    );

    let out = splot(&[
        "validate",
        Tmp::input("ivf", &ivf_stream(&[&[0x01, 0x08]])).s(),
    ]);
    assert!(
        out.status.code() == Some(1)
            && String::from_utf8_lossy(&out.stdout)
                .contains("obu-order/temporal-unit-without-coded-layer")
    );

    let data = ivf_stream(&[&[0x02, 0x88, 0x05]]);
    let file_out = splot(&["validate", Tmp::input("ivf", &data).s()]);
    let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .args(["validate", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut c.stdin.take().unwrap(), &data).unwrap();
    let si = c.wait_with_output().unwrap();
    assert!(file_out.status.code() == si.status.code() && file_out.stdout == si.stdout);

    let s = String::from_utf8_lossy(
        &splot(&["validate", Tmp::input("ivf", &ivf_with_partial_tail()).s()]).stdout,
    )
    .into_owned();
    assert!(
        s.contains("[WARNING] ivf/trailing-partial-frame-header")
            && s.contains("1 error(s), 1 warning(s)")
    );

    let valid = "../../tests/conformance/vectors/valid/syn-2frame-global-affine-64x64-q80.ivf";
    let valid = Path::new(env!("CARGO_MANIFEST_DIR")).join(valid);
    let mut with_partial_header = std::fs::read(valid).expect("vector");
    with_partial_header.extend([0; 2]);
    let warning = Tmp::input("ivf", &with_partial_header);
    for (flags, code) in [(&[][..], 0), (&["--strict"], 1)] {
        let out = splot(&[&["validate", warning.s()], flags].concat());
        assert_eq!(out.status.code(), Some(code));
        assert!(String::from_utf8_lossy(&out.stdout).contains("0 error(s), 1 warning(s)"));
    }

    let mut d = ivf_stream(&[&[0x01, 0x08]]);
    d.extend_from_slice(&5u32.to_le_bytes());
    d.extend_from_slice(&1u64.to_le_bytes());
    d.extend_from_slice(&[0x01, 0x08]);
    let out = splot(&["validate", "--json", Tmp::input("ivf", &d).s()]);
    assert!(
        out.status.code() == Some(1)
            && String::from_utf8_lossy(&out.stdout)
                .contains("\"rule_id\": \"ivf/truncated-frame-payload\"")
    );
}

#[test]
fn inspect_cli_headers_ivf_and_obus() {
    let out = splot(&[
        "inspect",
        "--headers",
        fixture("conformant.av2").to_str().unwrap(),
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.code() == Some(0)
            && stdout.contains("OBU_TEMPORAL_DELIMITER")
            && stdout.contains("OBU_SEQUENCE_HEADER")
    );
    let pre = splot(&[
        "inspect",
        "--headers",
        fixture("prefix-then-truncated.av2").to_str().unwrap(),
    ]);
    assert!(
        pre.status.code() == Some(1)
            && String::from_utf8_lossy(&pre.stdout).contains("OBU_TEMPORAL_DELIMITER")
    );

    let j = inspect_json(&Tmp::input("ivf", &ivf_stream(&[&[0x01, 0x08]])));
    assert_eq!(j.as_array().unwrap().len(), 1);
    chk(
        &j[0],
        r#"{"byte_offset":45,"ivf_header":{"fourcc":"AV02","width":16},"ivf_frame":{"index":0,"payload_offset":44}}"#,
    );

    let pt = Tmp::input("ivf", &ivf_with_partial_tail());
    let t_out = splot(&["inspect", pt.s()]);
    assert!(
        t_out.status.code() == Some(0)
            && String::from_utf8_lossy(&t_out.stdout).contains("1 OBU(s)")
    );
    assert!(
        String::from_utf8_lossy(&t_out.stderr)
            .contains("warning: ivf/trailing-partial-frame-header")
    );
    let j_out = splot(&["inspect", "--json", pt.s()]);
    let jj: Value = serde_json::from_slice(&j_out.stdout).unwrap();
    assert!(j_out.status.code() == Some(0) && jj.as_array().unwrap().len() == 1);
    assert!(
        String::from_utf8_lossy(&j_out.stderr)
            .contains("warning: ivf/trailing-partial-frame-header")
    );

    let st = inspect_json(&fixture("seq-header-tile-params.av2"));
    assert!(st[1]["sequence_header"].get("unimplemented_at").is_none());
    chk(
        &st[1],
        r#"{"payload_status":{"status":"parsed","feature":"AV2-5.4-SEQUENCE-HEADER"},"sequence_header":{"fully_parsed":true,"children":{"tile":true,"film_grain_params_present":true}}}"#,
    );

    let mut b = std::fs::read(fixture("frame-header-core-mfh.av2")).unwrap();
    b[21] |= 1;
    b[24] |= 1;
    let r = inspect_json(&Tmp::input("av2", &b));
    chk(
        &r[1],
        r#"{"payload_status":{"status":"invalid"},"sequence_header":{"fully_parsed":true}}"#,
    );
    chk(&r[2], r#"{"payload_status":{"status":"invalid"}}"#);
    chk(
        &r[3],
        r#"{"frame_header_core":{"status":"intra_header_complete"}}"#,
    );

    let inter = [
        0x01, 0x08, 0x13, 0x04, 0x80, 0x0c, 0x01, 0x77, 0x0f, 0x0f, 0x00, 0x00, 0x00, 0x07, 0x70,
        0x00, 0x00, 0x06, 0x00, 0x10, 0x00, 0x02, 0x05, 0x1c, 0xf8, 0x00, 0x48, 0x08,
    ];
    chk(
        &inspect_json(&Tmp::input("av2", &inter))[2]["frame_header_core"],
        r#"{"frame_type":"inter","frame_is_intra":false,"inter":{"stop":"reached_shared_tail","disable_cdf_update":false}}"#,
    );

    for mode in 0..=4 {
        let j = inspect_json(&common::conformance_vector(&format!(
            "syn-atlas-mode-{mode}.obu"
        )));
        let a = j
            .as_array()
            .unwrap()
            .iter()
            .find_map(|r| r.get("atlas_segment"))
            .unwrap();
        let labels = if mode == 2 { "[41]" } else { "[41,77]" };
        chk(
            a,
            &format!(
                r#"{{"mode":{mode},"atlas_id":5,"explicit_segment_ids":true,"segment_ids":{labels}}}"#
            ),
        );
    }
    for (fix, key, syn, sub) in [
        (
            "operating-point-set.av2",
            "operating_point_set",
            "operating_point_set_obu",
            r#"{"is_global":true,"reset_flag":false,"ops_id":0,"ops_cnt":1,"payload_count":1}"#,
        ),
        (
            "buffer-removal-timing.av2",
            "buffer_removal_timing",
            "buffer_removal_timing_obu",
            r#"{"ops_dependent":true,"br_ops_id":0,"br_ops_cnt":1,"op_count":1}"#,
        ),
        (
            "quantizer-matrix.av2",
            "quantizer_matrix",
            "quantizer_matrix_obu",
            r#"{"qm_bit_map":1,"num_planes":1,"is_reset":false,"levels":[{"level":0,"is_default":true}]}"#,
        ),
        (
            "padding.av2",
            "padding",
            "padding_obu",
            r#"{"padding_len":1,"trailing_len":1}"#,
        ),
        (
            "metadata-short.av2",
            "metadata_short",
            "metadata_short_obu",
            r#"{"is_suffix":false,"cancel":false,"metadata_type":1,"metadata_type_name":"METADATA_TYPE_HDR_CLL","unit":{"payload_size":4}}"#,
        ),
        (
            "metadata-group.av2",
            "metadata_group",
            "metadata_group_obu",
            r#"{"is_suffix":false,"unit_count":1,"units":[{"metadata_type":1,"cancel":false,"payload_size":4}]}"#,
        ),
        (
            "film-grain.av2",
            "film_grain",
            "film_grain_obu",
            r#"{"fgm_update_flags":1,"fgm_chroma_idc":0,"monochrome":false,"updated_slots":[0],"models":[{"slot":0}]}"#,
        ),
    ] {
        chk(&find_rec(fix, key, syn), sub);
    }
}

#[test]
fn inspect_continues_after_a_malformed_ivf_record_and_keeps_the_positions() {
    let unit = std::fs::read(fixture("conformant.av2")).expect("fixture");
    let two = [&unit[..], &unit].concat();
    let cut = &unit[..unit.len() - 1];
    let file = Tmp::input("ivf", &ivf_stream(&[&two, cut, &unit]));
    let json = splot(&["inspect", "--json", file.s()]);
    let records: Value = serde_json::from_slice(&json.stdout).expect("valid JSON");
    let positions: Vec<_> = records
        .as_array()
        .expect("array")
        .iter()
        .map(|r| {
            let number = |path: &str| r.pointer(path).and_then(Value::as_u64);
            let frame = number("/ivf_frame/index").expect("frame");
            (frame, number("/ivf_frame/pts"), number("/byte_offset"))
        })
        .collect();
    let at = |record: u64, offset: u64| (record, Some(record), Some(offset));
    assert_eq!(
        positions,
        [
            at(0, 45),
            at(0, 47),
            at(0, 59),
            at(0, 61),
            at(1, 85),
            at(2, 110),
            at(2, 112)
        ]
    );
    let text = splot(&["inspect", file.s()]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("\n7 OBU(s)\n"));
    for out in [json, text] {
        assert_eq!(out.status.code(), Some(1));
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.starts_with("error: failed to parse IVF frame 1 payload: "),
            "{error}"
        );
    }
}

#[test]
fn inspect_does_not_report_a_closed_output_as_an_input_error() {
    let input = Tmp::input("obu", &[0x01, 0x08].repeat(2000));
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .args(["inspect", "--json", input.s()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("splot");
    drop(child.stdout.take());
    let out = child.wait_with_output().expect("splot");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("failed to serialize inspection"),
        "{stderr}"
    );
    assert!(!stderr.contains("failed to read input file"), "{stderr}");
}

#[test]
fn inspect_shows_complete_headers_of_inter_frames() {
    let vector = common::conformance_vector("syn-frame-olk-leading-64x64.ivf");
    let records = inspect_json(&vector);
    let headers = records.as_array().expect("array").iter();
    let status = headers.filter_map(|r| r.pointer("/frame_header_core/status"));
    let status: Vec<_> = status.filter_map(Value::as_str).collect();
    assert!(status.contains(&"inter_header_complete"));
    assert!(
        status.iter().all(|s| s.ends_with("_header_complete")),
        "{status:?}"
    );
}

#[test]
fn inspect_json_includes_payload_status_without_dropping_header_fields() {
    let j = inspect_json(&fixture("conformant.av2"));
    let r = j.as_array().unwrap();
    assert!(
        r.len() >= 2
            && r[0].get("header").is_some()
            && r[0].get("payload_len").is_some()
            && r[1].get("header").is_some()
    );
    chk(
        &r[0]["payload_status"],
        r#"{"status":"parsed","feature":"AV2-5.5-TEMPORAL-DELIMITER"}"#,
    );
    chk(
        &r[1],
        r#"{"payload_status":{"status":"parsed","feature":"AV2-5.4-SEQUENCE-HEADER"},"sequence_header":{"fully_parsed":true,"single_picture_header_flag":true,"children":{"partition":true,"tile":true,"film_grain_params_present":true}}}"#,
    );
}

#[test]
fn inspect_json_exposes_frame_header_prefix() {
    chk(
        &inspect_json(&fixture("frame-header-prefix.av2"))[2],
        r#"{"frame_header_prefix":{"payload_kind":"frame_header_prefix","prefix_status":"activation_fields_only","cur_mfh_id":0,"seq_header_id_in_frame_header":0,"referenced_sequence_header_id":0,"is_key_frame":true},"payload_status":{"status":"prefix_parsed_awaiting_state","syntax":"tile_group_prefix","feature":"AV2-5.19-TILE-GROUP","blocked_on":"active sequence header state"}}"#,
    );
}

#[test]
fn inspect_json_exposes_frame_header_core() {
    let j = inspect_json(&fixture("frame-header-core.av2"));
    let (c, s) = (&j[2]["frame_header_core"], &j[2]["tile_group_structure"]);
    assert!(
        c["tile_layout"].get("tile_size_bytes").is_none()
            && c["ccso"].get("ccso_frame_flag").is_none()
    );
    chk(
        c,
        r#"{"payload_kind":"frame_header_core","status":"intra_header_complete","frame_type":"key","frame_is_intra":true,"show_existing_frame":false,"frame_size":{"width":16,"height":16},"tile_layout":{"reuse_tile_info":false,"tile_cols":1,"tile_rows":1,"tile_cols_log2":0,"tile_rows_log2":0,"context_update_tile_id":0},"quantization":{"base_q_idx":100,"delta_q_y_dc":0,"diff_uv_delta":false},"segmentation":{"segmentation_enabled":false,"enabled_features":[]},"qm_params":{"using_qmatrix":false,"levels":[]},"delta_q":{"delta_q_present":false,"delta_q_res":0},"lossless":{"coded_lossless":false,"has_lossless_segment":false,"allow_tcq":false,"allow_parity_hiding":false},"deblocking":{"apply_deblocking_filter":[false,false,false,false]},"gdf":{"gdf_frame_enable":false},"cdef":{"cdef_frame_enable":false},"lr":{"uses_lr":false,"loop_restoration_size":[64,32,32]},"intra_tail":{"tx_mode":"tx_mode_largest","reference_select":false,"skip_mode_present":false,"allow_bawp":false,"use_global_motion":false},"film_grain":{"apply_grain":false}}"#,
    );
    chk(
        s,
        r#"{"payload_kind":"tile_group_structure","num_tiles":1,"tile_start_and_end_present_flag":false,"tg_start":0,"tg_end":0,"status":"complete"}"#,
    );
    let fr = s["tile_framing"].as_array().unwrap();
    assert!(s["header_bytes"].is_u64() && s["payload_size"].is_u64() && fr.len() == 1);
    assert!(
        fr[0]["tile_num"] == 0
            && fr[0].get("size_field_offset").is_none()
            && fr[0]["tile_data_offset"] == 0
    );
    assert!(fr[0]["tile_size"] == s["payload_size"] && s.get("tile_framing_defect").is_none());
}

#[test]
fn inspect_json_surfaces_frame_header_copy_on_non_first_tile_group() {
    let j = inspect_json(&Tmp::input("av2", &[1u8, 0x12, 2, 0x10, 0b0110_1010]));
    assert!(j[0].get("frame_header_copy").is_none());
    chk(
        &j[1]["frame_header_copy"],
        r#"{"payload_kind":"frame_header_copy","compared":false,"copy_region_start_byte":4,"copy_region_start_bit":2}"#,
    );
}

#[test]
fn inspect_json_exposes_mfh_backed_frame_header_core() {
    let j = inspect_json(&fixture("frame-header-core-mfh.av2"));
    let c = &j[3]["frame_header_core"];
    assert!(
        j[2]["header"]["obu_type"] == "MultiFrameHeader"
            && c["ccso"].get("ccso_frame_flag").is_none()
    );
    chk(
        c,
        r#"{"payload_kind":"frame_header_core","status":"intra_header_complete","cur_mfh_id":1,"frame_type":"key","frame_is_intra":true,"frame_size":{"width":16,"height":16},"tile_layout":{"tile_cols":1,"tile_rows":1},"quantization":{"base_q_idx":100},"segmentation":{"segmentation_enabled":false},"deblocking":{"apply_deblocking_filter":[false,false,false,false]},"gdf":{"gdf_frame_enable":false},"cdef":{"cdef_frame_enable":false},"lr":{"uses_lr":false},"intra_tail":{"tx_mode":"tx_mode_largest","reduced_tx_set":2},"film_grain":{"apply_grain":false}}"#,
    );
}

#[test]
fn encode_rejects_conflicting_rate_control_flags() {
    let out = run_flags(&["encode", "-", "-o", "-"], "--bitrate 200 --two-pass");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("seekable input file"));
    let inp = Tmp::input("y4m", b"YUV4MPEG2 W16 H16 F30:1\n");
    for (flags, expected) in [
        ("--qp 10 --crf 20", "cannot be used with"),
        ("--lossless --crf 20", "cannot be used with"),
        ("--lossless --bitrate 100", "cannot be used with"),
        ("--lossless --qp 10", "cannot be used with"),
        ("--lossless --tune psnr", "cannot be used with"),
        ("--tune ssim", "[possible values: xpsnr, psnr]"),
        ("--lossless --film-grain", "cannot be used with"),
        ("--qp 0", "0 is not in 1..=303"),
        ("--no-scene-cut --min-keyint 8", "cannot be used with"),
        ("--crf 20 --bitrate 100", "cannot be used with"),
        ("--crf 30 --rc cbr", "cannot be used with"),
        ("--qp 80 --rc cbr", "cannot be used with"),
        ("--lossless --rc cbr", "cannot be used with"),
        ("--max-bitrate 100 --rc cbr", "cannot be used with"),
        ("--crf 30 --two-pass", "cannot be used with"),
        ("--qp 80 --two-pass", "cannot be used with"),
        ("--lossless --two-pass", "cannot be used with"),
        ("--max-bitrate 100 --two-pass", "cannot be used with"),
        ("--rc cbr", "--bitrate <KBPS>"),
        ("--two-pass", "--bitrate <KBPS>"),
        (
            "--bitrate 100 --cbr-padding",
            "--cbr-padding needs --rc cbr",
        ),
        ("--bru", "--low-delay"),
        (
            "--preset-set foo=1",
            "`splot encode presets` lists the fields",
        ),
        ("--stats", "cannot both write to standard output"),
        ("--bitrate 100 --rc cbr --two-pass", "--two-pass needs VBR"),
        ("--buffer 500", "--rc <MODE>"),
        (
            "--bitrate 100 --rc vbr --buffer 2000",
            "--buffer and --initial-buffer need --rc cbr or --max-bitrate",
        ),
        (
            "--bitrate 100 --rc cbr --buffer 500 --initial-buffer 600",
            "initial buffer 600 ms is above the buffer of 500 ms",
        ),
        ("--crf 64", "64 is not in 1..=63"),
        ("--bitrate 100 --max-bitrate 100", "cannot be used with"),
        ("--qp 80 --max-bitrate 100", "cannot be used with"),
        (
            "--crf 30 --max-bitrate abc",
            "invalid value 'abc' for '--max-bitrate <KBPS>'",
        ),
        ("--crf 30 --max-bitrate 0", "0 is not in 1..=1000000"),
        (
            "--crf 30 --max-bitrate 100 --initial-buffer 2000",
            "initial buffer 2000 ms is above the buffer of 1000 ms",
        ),
        ("--crf 30 --buffer 500", "--rc <MODE>|--max-bitrate <KBPS>"),
    ] {
        let out = run_flags(&["encode", inp.s(), "-o", "-"], flags);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.code() == Some(2) && stderr.contains(expected),
            "{flags}: {stderr}"
        );
    }
}

#[test]
fn encode_presets_does_not_hide_the_errors_of_encode() {
    for (args, expected) in [
        (&["in.y4m", "out.ivf"][..], "unexpected argument 'out.ivf'"),
        (&["in.y4m"], "--output <FILE>"),
        (&["in.y4m", "-o", "x", "presets"], "takes no encode options"),
        (&["in.y4m", "presets"], "output"),
    ] {
        let out = splot(&[&["encode"], args].concat());
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {error}");
        assert!(error.contains(expected), "{args:?}: {error}");
    }
}

#[test]
fn encode_presets_lists_values_that_preset_set_accepts() {
    use splot_encode::preset::{CoeffLevel, PRESETS, PresetContext, PresetParams, ResolutionClass};
    for (index, preset) in PRESETS.iter().enumerate() {
        let out = splot(&["encode", "presets", &index.to_string()]);
        let text = String::from_utf8_lossy(&out.stdout);
        let mut listed = *preset;
        let (mut names, mut marked) = (Vec::new(), Vec::new());
        for line in text.lines().filter(|line| line.contains("..")) {
            marked.push(line.as_bytes()[28] == b'*');
            let line = line.replace('*', " ");
            let mut words = line.split_whitespace();
            let (name, value) = (words.next().unwrap(), words.next().unwrap());
            listed.set(name, value).unwrap();
            names.push(name.to_owned());
        }
        assert_eq!(names, PresetParams::FIELDS);
        for (field, marked) in PresetParams::FIELD_DESCRIPTORS.iter().zip(marked) {
            let mut varies = false;
            for context in PresetContext::ALL {
                let shown = field.value(&listed, context) == field.value(preset, context);
                let listed_here =
                    context.resolution == ResolutionClass::Hd && context.coeff == CoeffLevel::High;
                assert!(
                    shown || !listed_here,
                    "preset {index} {} {context:?}",
                    field.name
                );
                varies |= !shown;
            }
            assert_eq!(marked, varies, "preset {index} {}", field.name);
        }
    }
}

#[test]
fn encode_rejects_malformed_and_unsupported_y4m_without_writing_output() {
    for (data, expected) in [
        (&b"YUV4MPEG2 W16 F30:1\n"[..], "no H tag"),
        (b"YUV4MPEG2 W16 H16 Ip C420\n", "no F tag"),
        (
            b"YUV4MPEG2 W16 H16 Ip C420 F0:0\n",
            "tag F has invalid value",
        ),
        (b"YUV4MPEG2 W16 H16 F30:1 C420p12\n", "12-bit input"),
    ] {
        let (inp, out_p) = (Tmp::input("y4m", data), Tmp::out("ivf"));
        let out = splot(&["encode", inp.s(), "-o", out_p.s()]);
        assert!(out.status.code() == Some(2) && !out_p.exists());
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
}

#[test]
fn encode_stats_csv_and_rate_control_contracts_hold_across_modes() {
    let mut y4m = b"YUV4MPEG2 W32 H32 F30:1 Ip A1:1 C420jpeg\n".to_vec();
    for frame in 0..3u8 {
        y4m.extend_from_slice(b"FRAME\n");
        y4m.extend(std::iter::repeat_n(40 + frame * 20, 32 * 32));
        y4m.extend(std::iter::repeat_n(128u8, 2 * 16 * 16));
    }
    let inp = Tmp::input("y4m", &y4m);
    for flags in [
        "",
        "--crf 22 --max-bitrate 120 --buffer 500",
        "--bitrate 120",
        "--bitrate 120 --two-pass",
        "--bitrate 120 --rc cbr --cbr-padding",
        "--qp 90",
        "--lossless",
    ] {
        let out_ivf = Tmp::out("ivf");
        let full = format!("{flags} --preset 10 --stats --progress off");
        let out = run_flags(&["encode", inp.s(), "-o", out_ivf.s()], &full);
        assert_eq!(out.status.code(), Some(0), "{flags}: {:?}", out.stderr);
        let csv = String::from_utf8(out.stdout).expect("utf8 csv");
        let mut lines = csv.lines();
        assert_eq!(
            lines.next(),
            Some("frame,pts,qp,bits,psnr_y,psnr_u,psnr_v,xpsnr_y,xpsnr_u,xpsnr_v"),
            "{flags}"
        );
        let rows: Vec<_> = lines.collect();
        assert_eq!(rows.len(), 3, "{flags}: {csv}");
        for row in rows {
            let cols: Vec<_> = row.split(',').collect();
            assert_eq!(cols.len(), 10, "{flags}: {row}");
            for col in cols {
                assert!(col.parse::<f64>().is_ok(), "{flags}: {col}");
            }
        }
    }

    for (flags, expected) in [
        ("--crf 20 --cbr-padding", "--cbr-padding needs --rc cbr"),
        (
            "--crf 20 --max-bitrate 120 --cbr-padding",
            "--cbr-padding needs --rc cbr",
        ),
        ("--qp 80 --cbr-padding", "--cbr-padding needs --rc cbr"),
        ("--lossless --cbr-padding", "--cbr-padding needs --rc cbr"),
        (
            "--bitrate 120 --two-pass --sequence-change 1:32x32",
            "cannot be used with",
        ),
    ] {
        let out = run_flags(&["encode", inp.s(), "-o", Tmp::out("ivf").s()], flags);
        assert!(
            out.status.code() == Some(2) && String::from_utf8_lossy(&out.stderr).contains(expected),
            "{flags}"
        );
    }
}
