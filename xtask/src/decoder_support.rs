// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decoder/reconstruction support matrix automation (`decoder-support` / `check-decoder-support`).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;

use crate::util::{
    count_by, fail_if_nonempty, is_valid_feature_id, is_windows_absolute_path, load_toml,
    md_escape, md_list_cell as list_cell, write_report,
};

const MATRIX_PATH: &str = "docs/DECODER-SUPPORT-MATRIX.toml";
const STATUS_DOC_PATH: &str = "docs/DECODER-SUPPORT-STATUS.md";
const SUPPORTED_MATRIX_VERSION: u32 = 1;
const STATUSES: &[&str] = &[
    "todo",
    "partial",
    "supported",
    "unsupported-intentional",
    "blocked",
];
const EXTERNAL_DECODER_TOKENS: &[&str] = &[
    "aomdec",
    "aomenc",
    "avm",
    "avmdec",
    "avmenc",
    "dav1d",
    "dav2d",
    "decode_to_md5",
    "dump_obu",
    "ffmpeg",
    "ffprobe",
];

/// Output format for `decoder-support`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum DecoderSupportFormat {
    /// GitHub-flavored markdown status document.
    Markdown,
}

/// Implements `cargo xtask decoder-support`.
pub(crate) fn run_decoder_support(
    root: &Path,
    format: DecoderSupportFormat,
    output: Option<PathBuf>,
) -> Result<()> {
    let checked = validate_matrix(load_toml(&root.join(MATRIX_PATH))?)?;
    let rendered = match format {
        DecoderSupportFormat::Markdown => render_markdown(&checked),
    };
    write_report(
        &rendered,
        output,
        format_args!("decoder-support: wrote {} row(s) to", checked.rows.len()),
    )
}

/// Implements `cargo xtask check-decoder-support`.
pub(crate) fn run_check_decoder_support(root: &Path) -> Result<()> {
    let checked = validate_matrix(load_toml(&root.join(MATRIX_PATH))?)?;
    eprintln!(
        "check-decoder-support: ok ({} row(s); {STATUS_DOC_PATH} is generated on demand)",
        checked.rows.len()
    );
    Ok(())
}

#[derive(Deserialize)]
struct Matrix {
    #[serde(rename = "matrix_version")]
    version: Option<u32>,
    #[serde(default)]
    last_reviewed: Option<String>,
    #[serde(default)]
    row: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    id: Option<String>,
    name: Option<String>,
    feature_id: Option<String>,
    spec_sections: Option<Vec<String>>,
    parser_source: Option<String>,
    decode_module: Option<String>,
    tier: Option<String>,
    status: Option<String>,
    self_contained_tests: Option<Vec<String>>,
    #[serde(default)]
    fixtures: Vec<String>,
    diagnostics: Option<Vec<String>>,
    local_reference_evidence: Option<Vec<String>>,
    notes: Option<String>,
}

#[derive(Debug)]
struct CheckedMatrix {
    last_reviewed: Option<String>,
    rows: Vec<CheckedRow>,
}

#[derive(Debug)]
struct CheckedRow {
    id: String,
    name: String,
    feature_id: String,
    spec_sections: Vec<String>,
    decode_module: String,
    tier: String,
    status: String,
    tests: Vec<String>,
    fixtures: Vec<String>,
    diagnostics: Vec<String>,
    reference_evidence: Vec<String>,
}

fn validate_matrix(matrix: Matrix) -> Result<CheckedMatrix> {
    let mut problems = Vec::new();
    match matrix.version {
        Some(SUPPORTED_MATRIX_VERSION) => {}
        Some(v) => problems.push(format!(
            "unsupported matrix_version {v} (this tool supports {SUPPORTED_MATRIX_VERSION})"
        )),
        None => problems.push("missing required field `matrix_version`".to_owned()),
    }
    if matrix.row.is_empty() {
        problems.push("matrix has no [[row]] entries".to_owned());
    }
    if let Some(path) = matrix
        .last_reviewed
        .as_deref()
        .and_then(local_absolute_path)
    {
        problems.push(format!(
            "matrix last_reviewed contains local absolute path `{path}`"
        ));
    }
    let (mut seen, mut checked) = (BTreeSet::new(), Vec::new());
    for (idx, row) in matrix.row.into_iter().enumerate() {
        let label = row
            .id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map_or_else(|| format!("row {}", idx + 1), |id| format!("row `{id}`"));
        let id = req_str(&mut problems, &label, "id", row.id, false);
        if !id.is_empty() {
            if !seen.insert(id.clone()) {
                problems.push(format!("{label}: duplicate row id `{id}`"));
            }
            if !is_valid_row_id(&id) {
                problems.push(format!(
                    "{label}: row id `{id}` must be lowercase kebab-case or an uppercase Feature ID"
                ));
            }
        }
        let name = req_str(&mut problems, &label, "name", row.name, false);
        let feature_id = req_str(&mut problems, &label, "feature_id", row.feature_id, true);
        if !feature_id.is_empty() && !is_valid_feature_id(&feature_id) {
            problems.push(format!(
                "{label}: feature_id `{feature_id}` does not match ^[A-Z0-9]+(-[A-Z0-9.]+)+$"
            ));
        }
        let spec_sections = req_list(&mut problems, &label, "spec_sections", row.spec_sections);
        let parser_source = req_str(
            &mut problems,
            &label,
            "parser_source",
            row.parser_source,
            false,
        );
        let decode_module = req_str(
            &mut problems,
            &label,
            "decode_module",
            row.decode_module,
            false,
        );
        let tier = req_str(&mut problems, &label, "tier", row.tier, false);
        let status = req_str(&mut problems, &label, "status", row.status, false);
        if !status.is_empty() && !STATUSES.contains(&status.as_str()) {
            problems.push(format!(
                "{label}: status `{status}` is invalid (allowed: {})",
                STATUSES.join(", ")
            ));
        }
        let tests = req_list(
            &mut problems,
            &label,
            "self_contained_tests",
            row.self_contained_tests,
        );
        let fixtures = check_list(&mut problems, &label, "fixtures", row.fixtures);
        let diagnostics = req_list(&mut problems, &label, "diagnostics", row.diagnostics);
        let reference_evidence = req_list(
            &mut problems,
            &label,
            "local_reference_evidence",
            row.local_reference_evidence,
        );
        let notes = req_str(&mut problems, &label, "notes", row.notes, false);
        if status == "supported" && tests.is_empty() && fixtures.is_empty() {
            problems.push(format!(
                "{label}: status `supported` requires at least one self-contained test or fixture"
            ));
        }
        for (field, values, check_ext) in [
            ("tests", tests.as_slice(), true),
            ("fixtures", fixtures.as_slice(), true),
            ("spec_sections", spec_sections.as_slice(), false),
            ("diagnostics", diagnostics.as_slice(), false),
            (
                "local_reference_evidence",
                reference_evidence.as_slice(),
                false,
            ),
        ] {
            for val in values {
                if let Some(p) = local_absolute_path(val) {
                    problems.push(format!(
                        "{label}: {field} entry `{val}` contains local absolute path `{p}`"
                    ));
                }
                if check_ext && mentions_external_decoder(val) {
                    problems.push(format!("{label}: {field} entry `{val}` must be self-contained and not require an external decoder"));
                }
            }
        }
        for (field, val) in [
            ("name", name.as_str()),
            ("parser_source", parser_source.as_str()),
            ("decode_module", decode_module.as_str()),
            ("tier", tier.as_str()),
            ("notes", notes.as_str()),
        ] {
            if let Some(p) = local_absolute_path(val) {
                problems.push(format!(
                    "{label}: {field} contains local absolute path `{p}`"
                ));
            }
            if let Some(p) =
                path_fragments(val).find(|f| looks_abs(f) && mentions_external_decoder(f))
            {
                problems.push(format!(
                    "{label}: {field} mentions executable reference decoder path `{p}`"
                ));
            }
        }
        checked.push(CheckedRow {
            id,
            name,
            feature_id,
            spec_sections,
            decode_module,
            tier,
            status,
            tests,
            fixtures,
            diagnostics,
            reference_evidence,
        });
    }
    fail_if_nonempty(
        "error: ",
        &problems,
        format_args!(
            "{} decoder support matrix problem(s); fix {MATRIX_PATH}",
            problems.len()
        ),
    )?;
    Ok(CheckedMatrix {
        last_reviewed: matrix.last_reviewed,
        rows: checked,
    })
}

fn req_str(
    problems: &mut Vec<String>,
    label: &str,
    field: &str,
    val: Option<String>,
    allow_empty: bool,
) -> String {
    match val {
        Some(v) if allow_empty || !v.trim().is_empty() => v,
        Some(_) => {
            problems.push(format!(
                "{label}: required field `{field}` must not be empty"
            ));
            String::new()
        }
        None => {
            problems.push(format!("{label}: missing required field `{field}`"));
            String::new()
        }
    }
}

fn req_list(
    problems: &mut Vec<String>,
    label: &str,
    field: &str,
    val: Option<Vec<String>>,
) -> Vec<String> {
    if let Some(vs) = val {
        check_list(problems, label, field, vs)
    } else {
        problems.push(format!("{label}: missing required field `{field}`"));
        Vec::new()
    }
}

fn check_list(
    problems: &mut Vec<String>,
    label: &str,
    field: &str,
    vals: Vec<String>,
) -> Vec<String> {
    for (i, v) in vals.iter().enumerate() {
        if v.trim().is_empty() {
            problems.push(format!(
                "{label}: `{field}` entry {} must not be empty",
                i + 1
            ));
        }
    }
    vals
}

fn is_valid_row_id(s: &str) -> bool {
    is_valid_feature_id(s)
        || s.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn render_markdown(matrix: &CheckedMatrix) -> String {
    let reviewed = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "# Decoder Support Status\n\n\
         Generated from `{MATRIX_PATH}` by `cargo xtask decoder-support --format markdown`. Do not edit by hand.\n\n\
         Matrix version {SUPPORTED_MATRIX_VERSION}. Last reviewed {reviewed}. {} row(s).\n\n\
         ## Status Counts\n\n| Status | Rows |\n|---|---:|\n",
        matrix.rows.len()
    );
    let counts = count_by(&matrix.rows, |r| r.status.as_str());
    for status in STATUSES {
        let _ = writeln!(out, "| `{status}` | {} |", counts.get(status).unwrap_or(&0));
    }
    out.push_str("\n## Tier Counts\n\n| Tier | Rows |\n|---|---:|\n");
    for (tier, count) in count_by(&matrix.rows, |r| r.tier.as_str()) {
        let _ = writeln!(out, "| `{}` | {count} |", md_escape(tier));
    }
    out.push_str(
        "\n## Rows\n\n\
         | ID | Name | Feature | Tier | Status | Spec Sections | Tests | Diagnostics | Local Evidence | Module |\n\
         |---|---|---|---|---|---|---|---|---|---|\n",
    );
    for row in &matrix.rows {
        let tests: Vec<String> = row
            .tests
            .iter()
            .cloned()
            .chain(row.fixtures.iter().map(|f| format!("fixture: {f}")))
            .collect();
        let feature = if row.feature_id.is_empty() {
            "none".to_owned()
        } else {
            format!("`{}`", md_escape(&row.feature_id))
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {feature} | `{}` | `{}` | {} | {} | {} | {} | `{}` |",
            md_escape(&row.id),
            md_escape(&row.name),
            md_escape(&row.tier),
            row.status,
            list_cell(&row.spec_sections),
            list_cell(&tests),
            list_cell(&row.diagnostics),
            list_cell(&row.reference_evidence),
            md_escape(&row.decode_module),
        );
    }
    out
}

fn mentions_external_decoder(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    EXTERNAL_DECODER_TOKENS.iter().any(|t| lower.contains(t))
}

fn local_absolute_path(value: &str) -> Option<&str> {
    path_fragments(value).find(|f| f.starts_with("file://") || looks_abs(f))
}

fn path_fragments(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '<' | '>'))
        .map(|t| t.trim_matches([',', ';', ':', '.']))
        .filter(|t| !t.is_empty())
        .flat_map(|t| std::iter::once(t).chain(t.split('=').skip(1).filter(|f| !f.is_empty())))
}

fn looks_abs(token: &str) -> bool {
    !token.contains("://")
        && (token.starts_with('/') || token.starts_with("~/") || is_windows_absolute_path(token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::temp_root;

    const SAMPLE: &str = "\
matrix_version = 1
last_reviewed = \"2026-06-13\"
[[row]]
id = \"dec-b-row\"
name = \"B row\"
feature_id = \"\"
spec_sections = [\"7.1\"]
parser_source = \"crates/splot-core/src/stream.rs\"
decode_module = \"crates/splot-decode/src/context.rs\"
tier = \"tier-0\"
status = \"todo\"
self_contained_tests = []
diagnostics = [\"decode/unsupported\"]
local_reference_evidence = [\"AVM commit f6f0b9c89 raw hash metadata\"]
notes = \"planned\"
[[row]]
id = \"dec-a-row\"
name = \"A row\"
feature_id = \"DEC-A-ROW\"
spec_sections = []
parser_source = \"crates/splot-core/src/obu.rs\"
decode_module = \"crates/splot-decode/src/context.rs\"
tier = \"tier-1\"
status = \"supported\"
self_contained_tests = [\"cargo test -p xtask decoder_support\"]
fixtures = [\"tests/conformance/vectors/valid/syn-key-intra-64x64.ivf\"]
diagnostics = []
local_reference_evidence = []
notes = \"done\"
";

    #[test]
    fn valid_and_invalid_matrices() -> Result<()> {
        let matrix = validate_matrix(toml::from_str(SAMPLE)?)?;
        let rendered = render_markdown(&matrix);
        for needle in [
            "| `todo` | 1 |",
            "| `supported` | 1 |",
            "| `tier-0` | 1 |",
            "fixture: tests/conformance/vectors/valid/syn-key-intra-64x64.ivf",
            "| `dec-b-row` | B row | none |",
        ] {
            assert!(rendered.contains(needle), "missing {needle}");
        }
        assert!(rendered.find("`dec-b-row`").unwrap() < rendered.find("`dec-a-row`").unwrap());
        let root = temp_root("decoder-support-valid")?;
        std::fs::create_dir_all(root.join("docs"))?;
        std::fs::write(root.join(MATRIX_PATH), SAMPLE)?;
        run_check_decoder_support(&root)?;
        let _ = std::fs::remove_dir_all(&root);

        let cases: &[&[(&str, &str)]] = &[
            &[
                (r#"status = "todo""#, r#"status = "done""#),
                (r#"parser_source = "crates/splot-core/src/stream.rs""#, ""),
            ],
            &[
                (
                    r#"self_contained_tests = ["cargo test -p xtask decoder_support"]"#,
                    "self_contained_tests = []",
                ),
                (
                    r#"fixtures = ["tests/conformance/vectors/valid/syn-key-intra-64x64.ivf"]"#,
                    "fixtures = []",
                ),
            ],
            &[(
                r#"self_contained_tests = ["cargo test -p xtask decoder_support"]"#,
                r#"self_contained_tests = ["ffmpeg -i fixture.ivf -f md5 -"]"#,
            )],
            &[(
                r#"local_reference_evidence = ["AVM commit f6f0b9c89 raw hash metadata"]"#,
                r#"local_reference_evidence = ["/Users/me/Devel/avm/build/avmdec --rawvideo"]"#,
            )],
            &[(
                r#"local_reference_evidence = ["AVM commit f6f0b9c89 raw hash metadata"]"#,
                r#"local_reference_evidence = ["AVM=/Users/me/Devel/avm/build/avmdec"]"#,
            )],
            &[(
                r#"local_reference_evidence = ["AVM commit f6f0b9c89 raw hash metadata"]"#,
                r#"local_reference_evidence = ["--decoder=/home/me/dav2d/build/dav2d"]"#,
            )],
            &[(
                r#"decode_module = "crates/splot-decode/src/context.rs""#,
                r#"decode_module = "file:///Users/me/scratch/context.rs""#,
            )],
            &[(
                r#"last_reviewed = "2026-06-13""#,
                r#"last_reviewed = "file:///Users/me/review.txt""#,
            )],
        ];
        for reps in cases {
            let text = reps
                .iter()
                .fold(SAMPLE.to_owned(), |s, (a, b)| s.replace(a, b));
            assert!(
                validate_matrix(toml::from_str(&text)?)
                    .unwrap_err()
                    .to_string()
                    .contains("decoder support matrix problem")
            );
        }
        Ok(())
    }
}
