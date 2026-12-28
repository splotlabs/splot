// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! End-to-end `splot decode` CLI contract tests.

#![expect(clippy::unwrap_used, clippy::expect_used, reason = "fails the test")]

use std::path::{Path, PathBuf};
use std::process::Output;

mod common;
use common::{
    PLANABLE_CLOSED_LOOP_KEY, Tmp, assert_contains_all, check_json_subset as chk,
    conformance_vector, decoded_fixture, empty_avmenc_ivf, read_dir_names, run_flags, splot,
    temp_path,
};
use serde_json::Value;

const INVALID_MSDO_LAYER_SCOPE: &[u8] = &[0x02, 0xD0, 0x03];
const MALFORMED_ANNEX_B: &[u8] = &[0x05, 0x10];

fn splot_in(args: &[&str], cwd: &Path) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_splot"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run splot")
}
fn dec(path: &Path, flags: &str) -> Output {
    let mut args = vec!["decode"];
    args.extend(flags.split_whitespace());
    args.push(path.to_str().unwrap());
    splot(&args)
}
fn decode_hash_json(path: &Path, threads: &str, fd: &str) -> Value {
    let out = dec(
        path,
        &format!("--output-format hash --json --threads {threads} --frame-delay {fd}"),
    );
    assert!(
        out.status.code() == Some(0) && out.stderr.is_empty(),
        "threads={threads} fd={fd} err={}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}
fn check_decode_policy(flag: &str, value: &str, code: i32) {
    let inp = Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let out = dec(&inp, &format!("{flag} {value} --output-format hash"));
    assert_eq!(out.status.code(), Some(code));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).contains("decode/unsupported-feature"),
        code == 1
    );
}
fn assert_inter_luma_diff(fixture: &str, total: usize, y_bytes: usize) {
    let d = decoded_fixture(fixture, "raw", &[]);
    let (f0, f1) = d.split_at(total / 2);
    assert!(d.len() == total && f0[..y_bytes] != f1[..y_bytes] && f0[y_bytes..] == f1[y_bytes..]);
}

#[test]
fn decode_atlas_pipe_frame_delay_and_malformed_json() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/conformance/vectors/needs-external-hls");
    let atlas_path = folder.join("syn-atlas-global-local-id-scope-8bit.obu");
    let rep = decode_hash_json(&atlas_path, "3", "auto");
    let frames = rep["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 8);
    for (n, f) in frames.iter().enumerate() {
        let (a, x) = (&f["atlas"], if n % 2 == 0 { 3 } else { 7 });
        chk(
            a,
            &format!(r#"{{"extended_layer_id":{x},"embedded_layer_id":0}}"#),
        );
        let assocs = a["associations"].as_array().unwrap();
        assert_eq!(assocs.len(), if n >= 4 && x == 3 { 2 } else { 1 });
        let (si, sid, off, mode) = (
            usize::from(x == 7),
            if x == 3 { 41 } else { 77 },
            if n < 4 { 37 } else { 1899 },
            if n < 4 { 3 } else { 4 },
        );
        chk(
            &assocs[0],
            &format!(
                r#"{{"scope_xlayer_id":31,"segment_index":{si},"atlas_id":5,"segment_id":{sid},"layout":{{"segment_ids":[41,77],"byte_offset":{off},"mode":{mode}}}}}"#
            ),
        );
        if let Some(l) = assocs.get(1) {
            chk(
                l,
                r#"{"scope_xlayer_id":3,"atlas_id":5,"layout":{"byte_offset":1932}}"#,
            );
        }
    }
    #[cfg(unix)]
    {
        let stream = std::fs::read(&atlas_path).unwrap();
        let sidecar_path = folder.join("syn-atlas-local-8bit.annexb");
        let sidecar = std::fs::read(&sidecar_path).unwrap();
        let local_end = 1931 + sidecar.len();
        assert_eq!(&stream[1931..local_end], sidecar);
        let inp = Tmp::input("obu", &[&stream[1862..1931], &stream[local_end..]].concat());
        let base = ["decode", "--json", "--output-format", "hash", inp.s()];
        assert_eq!(splot(&base).status.code(), Some(1));
        let out = splot(
            &[
                &base[..],
                &["--external-atlas", sidecar_path.to_str().unwrap()],
            ]
            .concat(),
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
        let frames = rep["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 4);
        for f in [&frames[0], &frames[2]] {
            chk(
                &f["atlas"]["associations"][1],
                r#"{"scope_xlayer_id":3,"layout":{"external":true,"byte_offset":1}}"#,
            );
        }
    }
    {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let inp = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
        let mut child = Command::new(env!("CARGO_BIN_EXE_splot"))
            .args(["decode", "--output-format", "hash", "/dev/stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&std::fs::read(&inp).unwrap())
            .unwrap();
        let (piped, from_file) = (
            child.wait_with_output().unwrap(),
            dec(&inp, "--output-format hash"),
        );
        assert!(
            piped.status.code() == Some(0)
                && piped.stdout == from_file.stdout
                && !piped.stdout.is_empty()
        );
    }
    assert_eq!(
        decoded_fixture("syn-grid-inter-128x128-q80.ivf", "raw", &[]).len(),
        49_152
    );
    let out = dec(
        &Tmp::input("av2", MALFORMED_ANNEX_B),
        "--json --output-format hash",
    );
    assert!(out.status.code() == Some(1) && out.stderr.is_empty());
    let j: Value = serde_json::from_slice(&out.stdout).unwrap();
    chk(
        &j,
        r#"{"rule_id":"decode/malformed-source","severity":"Error","spec_section":"","detail_kind":"malformed_source","source_issue_kind":"annex_b_parse_error","output_format":"hash"}"#,
    );
    assert!(j["byte_offset"].is_u64() && j["parser_message"].is_string());
    for (v, code) in [("2", 1), ("auto", 1), ("bogus", 2)] {
        check_decode_policy("--frame-delay", v, code);
    }
}

#[test]
fn decode_missing_input_is_operational_error_and_does_not_touch_files() {
    let (inp, out_p) = (temp_path("missing-input", "av2"), Tmp::out("y4m"));
    let out = splot(&["decode", inp.to_str().unwrap(), "-o", out_p.s()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.code() == Some(2) && out.stdout.is_empty() && !inp.exists() && !out_p.exists()
    );
    assert!(err.contains("failed to read input file") && !err.contains("decode/"));
}
#[test]
fn decode_hash_output_format_emits_unsupported_text_without_output_path() {
    let out = dec(
        &Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        "--output-format hash",
    );
    assert!(out.status.code() == Some(1) && out.stdout.is_empty());
    assert_contains_all(
        &String::from_utf8_lossy(&out.stderr),
        &[
            "rule_id: decode/unsupported-feature",
            "severity: Error",
            "spec_section: 7.1",
            "detail_kind: unsupported_feature",
            "unsupported_reason: unexpected_obu_order",
            "output_format: hash",
        ],
    );
}
#[test]
fn decode_hash_empty_ivf_emits_success_report_without_frames() {
    let out = dec(
        &Tmp::input("ivf", &empty_avmenc_ivf()),
        "--json --output-format hash",
    );
    assert!(out.status.code() == Some(0) && out.stderr.is_empty());
    chk(
        &serde_json::from_slice(&out.stdout).unwrap(),
        r#"{"contract_id":"splot.decode.hash_report","selected_output_variants":["raw_intermediate_output"],"frames":[]}"#,
    );
}
#[test]
fn decode_null_output_format_discards_supported_frame() {
    let out = dec(
        &conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        "--output-format null",
    );
    assert!(out.status.code() == Some(0) && out.stdout.is_empty() && out.stderr.is_empty());
}
#[test]
fn decode_hash_and_null_reject_an_output_path() {
    let v = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let out_p = Tmp::input("output", b"output sentinel");
    for flags in ["--output-format hash", "--output-format null"] {
        for output in [out_p.s(), "-"] {
            let out = run_flags(&["decode", v.to_str().unwrap(), "-o", output], flags);
            assert!(out.status.code() == Some(2) && out.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&out.stderr)
                    .contains("-o cannot be used with hash or null")
            );
        }
    }
    assert_eq!(out_p.read(), b"output sentinel");
}
#[test]
fn decode_does_not_replace_its_input() {
    let stream = std::fs::read(conformance_vector("syn-flat-intra-64x64-minimal.ivf")).unwrap();
    let input = Tmp::input("ivf", &stream);
    let out = splot(&["decode", input.s(), "-o", input.s()]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("input and output are the same file"));
    assert_eq!(input.read(), stream);
}
#[cfg(unix)]
#[test]
fn decode_writes_through_a_symlink_and_keeps_the_file_mode() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let (dir, other) = (Tmp::dir("symlink"), Tmp::dir("symlink-target"));
    let v = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let (link, target) = (dir.join("out.raw"), other.join("target.raw"));
    std::fs::write(&target, b"old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&target, &link).unwrap();
    let decode = || {
        run_flags(
            &["decode", v.to_str().unwrap(), "-o", link.to_str().unwrap()],
            "--output-format raw",
        )
    };
    assert_eq!(decode().status.code(), Some(0));
    let mode = std::fs::metadata(&target).unwrap().permissions().mode();
    assert!(link.is_symlink() && mode & 0o7777 == 0o640);
    assert_eq!(std::fs::read(&target).unwrap().len(), 64 * 64 * 3 / 2);
    assert!(read_dir_names(&dir).len() == 1 && read_dir_names(&other).len() == 1);
    std::fs::remove_file(&target).unwrap();
    assert_eq!(decode().status.code(), Some(1));
    assert!(link.is_symlink() && read_dir_names(&other).is_empty());
}
#[test]
fn decode_null_output_format_reports_its_diagnostic_mode() {
    let out = dec(
        &Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        "--output-format null",
    );
    assert!(out.status.code() == Some(1) && out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("output_format: null"));
}
#[test]
fn decode_hash_output_format_missing_input_is_operational_error() {
    let (inp, cwd) = (temp_path("missing-input", "av2"), Tmp::dir("hash-cwd"));
    let out = splot_in(
        &["decode", "--output-format", "hash", inp.to_str().unwrap()],
        &cwd,
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.code() == Some(2)
            && out.stdout.is_empty()
            && !inp.exists()
            && read_dir_names(&cwd).is_empty()
    );
    assert!(err.contains("failed to read input file") && !err.contains("decode/"));
}
#[test]
fn decode_hash_output_format_json_emits_same_diagnostic() {
    let out = dec(
        &Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        "--json --output-format hash",
    );
    assert!(out.status.code() == Some(1) && out.stderr.is_empty());
    chk(
        &serde_json::from_slice(&out.stdout).unwrap(),
        r#"{"rule_id":"decode/unsupported-feature","severity":"Error","spec_section":"7.1","detail_kind":"unsupported_feature","unsupported_reason":"unexpected_obu_order","output_format":"hash"}"#,
    );
}
#[test]
fn decode_hash_json_success_for_minimal_fixture() {
    let out = dec(
        &conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
        "--json --output-format hash",
    );
    assert!(out.status.code() == Some(0) && out.stderr.is_empty());
    chk(
        &serde_json::from_slice(&out.stdout).unwrap(),
        r#"{"contract_id":"splot.decode.hash_report","contract_version":1,"selected_output_variants":["raw_intermediate_output"],"frames":[{"output_index":0,"visible_luma_width":64,"visible_luma_height":64,"chroma_width":32,"chroma_height":32,"bit_depth":8,"pixel_format":"yuv420","hashes":[{"variant":"raw_intermediate_output","algorithm_id":"splot-dfh-sha256-v1","byte_stream_id":"av2-output-samples-v1","digest_hex":"92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af"}]}]}"#,
    );
}
#[test]
fn hash_reports_identify_the_format_and_match_visible_samples_before_grain() {
    for (name, fmt) in [
        ("syn-mono-intra-64x64.ivf", "monochrome"),
        ("syn-filmgrain-intra-64x64.ivf", "yuv420"),
        ("syn-crop-intra-64x64-q80.ivf", "yuv420"),
        ("syn-flat-intra-64x64-10bit-q80.ivf", "yuv420"),
        ("syn-422-intra-64x64.ivf", "yuv422"),
        ("syn-444-intra-64x64.ivf", "yuv444"),
        ("syn-mrl-padded-444-67x67-10bit-q120.ivf", "yuv444"),
        ("syn-level31-wide-intra-8320x64-q200.ivf", "yuv420"),
    ] {
        let rep = decode_hash_json(&conformance_vector(name), "1", "1");
        let hex = common::sha256_hex(&decoded_fixture(name, "raw", &["--skip-film-grain"]));
        chk(
            &rep["frames"][0],
            &format!(r#"{{"pixel_format":"{fmt}","hashes":[{{"digest_hex":"{hex}"}}]}}"#),
        );
    }
}
#[test]
fn general_intra_fixtures_decode_to_distinct_pinned_hashes() {
    for (name, want) in [
        (
            "syn-flat-intra-64x64-minimal.ivf",
            "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af",
        ),
        (
            "syn-flat-intra-64x64-q80.ivf",
            "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
        ),
    ] {
        assert_eq!(
            decode_hash_json(&conformance_vector(name), "1", "auto")["frames"][0]["hashes"][0]["digest_hex"],
            want,
            "{name}"
        );
    }
}

#[test]
fn decode_two_frame_inter_fixture_decodes_both_frames_bit_exact() {
    let d = decoded_fixture("syn-2frame-inter-64x64.ivf", "raw", &[]);
    let (f0, f1) = d.split_at(6_144);
    assert!(d.len() == 12_288 && f0 == f1 && f0[..4096].iter().all(|&s| s == 100));
    assert!(f0[4096..5120].iter().all(|&s| s == 120) && f0[5120..].iter().all(|&s| s == 130));
}
#[test]
fn decode_two_frame_inter_residual_fixture_decodes_bit_exact() {
    let d = decoded_fixture("syn-2frame-inter-residual-64x64.ivf", "raw", &[]);
    let (f0, f1) = d.split_at(6_144);
    assert!(d.len() == 12_288 && f0[..4096].iter().all(|&s| s == 100) && f0[..4096] != f1[..4096]);
    assert!(
        f0[4096..] == f1[4096..]
            && f1[4096..5120].iter().all(|&s| s == 120)
            && f1[5120..].iter().all(|&s| s == 130)
    );
}
#[test]
fn decode_two_frame_inter_mvstack_fixture_decodes_bit_exact() {
    assert_inter_luma_diff("syn-2frame-inter-mvstack-64x64.ivf", 12_288, 4096);
}
#[test]
fn decode_multi_sb_inter_fixture_decodes_bit_exact() {
    assert_inter_luma_diff("syn-2sb-inter-128x64-q80.ivf", 24_576, 8192);
}
#[test]
fn decode_distinct_mv_inter_fixture_decodes_bit_exact() {
    assert_inter_luma_diff("syn-2frame-inter-mvorder-64x64.ivf", 12_288, 4096);
}
#[test]
fn decode_multiref_three_frame_fixture_is_bit_exact() {
    let d = decoded_fixture("syn-3frame-multiref-64x64.ivf", "raw", &[]);
    let (f0, f1, f2) = (&d[..6144], &d[6144..12_288], &d[12_288..]);
    assert!(
        d.len() == 18_432
            && f0[..4096].iter().all(|&s| s == 100)
            && f1[..4096].iter().all(|&s| s == 160)
    );
    assert!(f2 == f1 && f2 != f0);
}
#[test]
fn decode_compound_average_three_frame_fixture_is_bit_exact() {
    let d = decoded_fixture("syn-3frame-compound-average-64x64.ivf", "raw", &[]);
    let (f0, f1, f2) = (&d[..6144], &d[6144..12_288], &d[12_288..]);
    assert!(d.len() == 18_432 && f2 != f0 && f2 != f1);
    assert!(
        f0.iter()
            .zip(f1)
            .zip(f2)
            .all(|((&a, &b), &c)| c == ((u16::from(a) + u16::from(b) + 1) >> 1) as u8)
    );
}

#[test]
fn decode_hash_json_success_creates_no_implicit_output_file() {
    let (cwd, v) = (
        Tmp::dir("minimal-hash-cwd"),
        conformance_vector("syn-flat-intra-64x64-minimal.ivf"),
    );
    let out = splot_in(
        &[
            "decode",
            "--json",
            "--output-format",
            "hash",
            v.to_str().unwrap(),
        ],
        &cwd,
    );
    assert!(out.status.code() == Some(0) && read_dir_names(&cwd).is_empty());
}
#[test]
fn decode_hash_json_success_hashes_are_thread_deterministic() {
    let inp = conformance_vector("syn-flat-intra-64x64-minimal.ivf");
    let [one, auto, fixed] = ["1", "auto", "2"].map(|t| decode_hash_json(&inp, t, "auto"));
    assert!(one["frames"] == auto["frames"] && one["frames"] == fixed["frames"]);
    assert!(
        one["selected_output_variants"] == auto["selected_output_variants"]
            && one["selected_output_variants"] == fixed["selected_output_variants"]
    );
    assert!(one["selected_thread_policy"] == "1" && fixed["selected_thread_policy"] == "2");
    assert!(
        auto["selected_thread_policy"]
            .as_str()
            .unwrap()
            .parse::<usize>()
            .unwrap()
            >= 1
    );
}
#[test]
fn decode_hash_json_success_hashes_are_frame_delay_deterministic() {
    let inp = conformance_vector("syn-3frame-multiref-64x64.ivf");
    let serial = decode_hash_json(&inp, "4", "1");
    for fd in ["2", "auto"] {
        let a = decode_hash_json(&inp, "4", fd);
        assert!(
            a["frames"] == serial["frames"]
                && a["selected_output_variants"] == serial["selected_output_variants"]
        );
    }
}

#[test]
fn decode_malformed_source_text_mode_emits_structured_diagnostic() {
    let (inp, out_p) = (
        Tmp::input("av2", MALFORMED_ANNEX_B),
        Tmp::input("y4m", b"malformed output sentinel"),
    );
    let out = splot(&["decode", inp.s(), "-o", out_p.s()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.code() == Some(1)
            && out.stdout.is_empty()
            && out_p.read() == b"malformed output sentinel"
    );
    assert!(err.lines().any(|l| l == "spec_section: ") && !err.contains("spec_section: 5.2.1"));
    assert_contains_all(
        &err,
        &[
            "rule_id: decode/malformed-source",
            "severity: Error",
            "detail_kind: malformed_source",
            "source_issue_kind: annex_b_parse_error",
            "output_format: y4m",
        ],
    );
}
#[test]
fn decode_unsupported_structure_json_mode_uses_planner_metadata() {
    let (inp, out_p) = (
        Tmp::input("av2", INVALID_MSDO_LAYER_SCOPE),
        Tmp::input("y4m", b"unsupported output sentinel"),
    );
    let out = splot(&["decode", "--json", inp.s(), "-o", out_p.s()]);
    assert!(
        out.status.code() == Some(1)
            && out.stderr.is_empty()
            && out_p.read() == b"unsupported output sentinel"
    );
    chk(
        &serde_json::from_slice(&out.stdout).unwrap(),
        r#"{"rule_id":"decode/unsupported-feature","spec_section":"6.2.2","detail_kind":"unsupported_structure","unsupported_reason":"invalid_layer_scope","obu_type":"OBU_MSDO","byte_offset":1}"#,
    );
}
#[test]
fn decode_invalid_output_format_is_usage_error() {
    let out = dec(
        &Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY),
        "--output-format frames",
    );
    assert!(
        out.status.code() == Some(2)
            && out.stdout.is_empty()
            && !String::from_utf8_lossy(&out.stderr).contains("decode/unsupported-feature")
    );
}
#[test]
fn decode_without_output_selection_is_usage_error() {
    let out = dec(&Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY), "");
    assert!(
        out.status.code() == Some(2)
            && out.stdout.is_empty()
            && !String::from_utf8_lossy(&out.stderr).contains("decode/unsupported-feature")
    );
}
#[test]
fn decode_threads_fixed_is_accepted_emits_unsupported() {
    check_decode_policy("--threads", "8", 1);
}
#[test]
fn decode_threads_auto_is_accepted() {
    check_decode_policy("--threads", "auto", 1);
}
#[test]
fn decode_threads_invalid_is_usage_error() {
    check_decode_policy("--threads", "nope", 2);
}
#[test]
fn decode_thread_policies_emit_same_json_diagnostic() {
    let inp = Tmp::input("av2", PLANABLE_CLOSED_LOOP_KEY);
    let outs: Vec<_> = ["auto", "1", "4"]
        .into_iter()
        .map(|t| {
            let o = dec(&inp, &format!("--json --threads {t} --output-format hash"));
            assert!(o.status.code() == Some(1) && o.stderr.is_empty());
            o.stdout
        })
        .collect();
    assert!(outs[0] == outs[1] && outs[1] == outs[2]);
}

#[test]
#[ignore = "local mission harness; needs SPLOT_LOCAL_DECODER_MISSION_IVF and SPLOT_AVM_DECODER"]
fn local_decoder_mission_full_stream_avm_compare() {
    use std::io::Read as _;
    let env_or_home = |var: &str, rel: &str| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rel)))
            .expect(var)
    };
    let (inp, avmdec) = (
        env_or_home(
            "SPLOT_LOCAL_DECODER_MISSION_IVF",
            "Documents/SplotLabs/local-decoder-mission.ivf",
        ),
        env_or_home("SPLOT_AVM_DECODER", "Devel/avm/build_inspect/avmdec"),
    );
    if !inp.is_file() || !avmdec.is_file() {
        return;
    }
    let mut hdr = [0u8; 32];
    std::fs::File::open(&inp)
        .unwrap()
        .read_exact(&mut hdr)
        .unwrap();
    let frame_bytes = usize::from(u16::from_le_bytes([hdr[12], hdr[13]]))
        * usize::from(u16::from_le_bytes([hdr[14], hdr[15]]))
        * 3;
    let work = std::env::var_os("SPLOT_LOCAL_DECODER_MISSION_WORK")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("splot-local-decoder-mission-fullstream");
    std::fs::create_dir_all(&work).unwrap();
    let limit = std::env::var("SPLOT_LOCAL_DECODER_MISSION_LIMIT").ok();
    let tag = limit.as_deref().unwrap_or("full");
    let (avm_out, splot_out) = (
        work.join(format!("avm-{tag}.yuv")),
        work.join(format!("splot-{tag}.yuv")),
    );
    if !avm_out.is_file() {
        let mut cmd = std::process::Command::new(&avmdec);
        cmd.arg(&inp)
            .args(["--i420", "--rawvideo", "-o"])
            .arg(&avm_out);
        if let Some(l) = limit.as_deref() {
            cmd.arg(format!("--limit={l}"));
        }
        assert!(
            cmd.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
    let lim_flag = limit
        .as_deref()
        .map_or(String::new(), |l| format!("--limit={l}"));
    let out = run_flags(
        &[
            "decode",
            "--output-format",
            "raw",
            "-o",
            splot_out.to_str().unwrap(),
            inp.to_str().unwrap(),
        ],
        &lim_flag,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (mut af, mut sf) = (
        std::fs::File::open(&avm_out).unwrap(),
        std::fs::File::open(&splot_out).unwrap(),
    );
    let (mut ab, mut sb) = (vec![0u8; frame_bytes], vec![0u8; frame_bytes]);
    let (mut ad, mut sd, mut frame, mut mm) = (String::new(), String::new(), 0usize, None);
    let read_frame = |f: &mut std::fs::File, buf: &mut [u8]| {
        let mut n = 0;
        while n < buf.len() {
            let k = f.read(&mut buf[n..]).unwrap();
            if k == 0 {
                break;
            }
            n += k;
        }
        n
    };
    loop {
        let (ar, sr) = (read_frame(&mut af, &mut ab), read_frame(&mut sf, &mut sb));
        assert!(ar % frame_bytes == 0 && sr % frame_bytes == 0);
        if ar == 0 || sr == 0 {
            assert_eq!(ar, sr, "frame-count divergence at {frame} ({mm:?})");
            break;
        }
        let _ = std::fmt::Write::write_fmt(
            &mut ad,
            format_args!("{frame:06} {}\n", common::sha256_hex(&ab)),
        );
        let _ = std::fmt::Write::write_fmt(
            &mut sd,
            format_args!("{frame:06} {}\n", common::sha256_hex(&sb)),
        );
        if mm.is_none()
            && let Some(off) = ab.iter().zip(&sb).position(|(a, b)| a != b)
        {
            mm = Some((frame, off));
        }
        frame += 1;
    }
    std::fs::write(work.join(format!("avm-{tag}.frames.sha256")), &ad).unwrap();
    std::fs::write(work.join(format!("splot-{tag}.frames.sha256")), &sd).unwrap();
    assert!(
        mm.is_none(),
        "first mismatch: {mm:?} (digests under {})",
        work.display()
    );
}
