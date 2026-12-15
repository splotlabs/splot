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
const VERSION: u32 = 1;
const STATUSES: &str = "todo partial supported unsupported-intentional blocked";
const EXT_TOKENS: &str =
    "aomdec aomenc avm avmdec avmenc dav1d dav2d decode_to_md5 dump_obu ffmpeg ffprobe";

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum DecoderSupportFormat {
    Markdown,
}

pub(crate) fn run_decoder_support(
    root: &Path,
    format: DecoderSupportFormat,
    output: Option<PathBuf>,
) -> Result<()> {
    let m: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    validate_matrix(&m)?;
    let rendered = match format {
        DecoderSupportFormat::Markdown => render_markdown(&m),
    };
    write_report(
        &rendered,
        output,
        format_args!("decoder-support: wrote {} row(s) to", m.row.len()),
    )
}

pub(crate) fn run_check_decoder_support(root: &Path) -> Result<()> {
    let m: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    validate_matrix(&m)?;
    eprintln!(
        "check-decoder-support: ok ({} row(s); {STATUS_DOC_PATH} is generated on demand)",
        m.row.len()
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

fn validate_matrix(m: &Matrix) -> Result<()> {
    let mut probs = Vec::new();
    match m.version {
        Some(VERSION) => {}
        Some(v) => probs.push(format!(
            "unsupported matrix_version {v} (expected {VERSION})"
        )),
        None => probs.push("missing required field `matrix_version`".into()),
    }
    if m.row.is_empty() {
        probs.push("matrix has no [[row]] entries".into());
    }
    if let Some(p) = m.last_reviewed.as_deref().and_then(local_abs_path) {
        probs.push(format!(
            "matrix last_reviewed contains local absolute path `{p}`"
        ));
    }
    let mut seen = BTreeSet::new();
    for (idx, r) in m.row.iter().enumerate() {
        let lbl =
            r.id.as_deref()
                .filter(|s| !s.trim().is_empty())
                .map_or_else(|| format!("row {}", idx + 1), |s| format!("row `{s}`"));
        for (f, v, allow_empty) in [
            ("id", &r.id, false),
            ("name", &r.name, false),
            ("feature_id", &r.feature_id, true),
            ("parser_source", &r.parser_source, false),
            ("decode_module", &r.decode_module, false),
            ("tier", &r.tier, false),
            ("status", &r.status, false),
            ("notes", &r.notes, false),
        ] {
            match v.as_deref() {
                Some(s) if allow_empty || !s.trim().is_empty() => {}
                Some(_) => probs.push(format!("{lbl}: `{f}` must not be empty")),
                None => probs.push(format!("{lbl}: missing `{f}`")),
            }
        }
        if let Some(id) = r.id.as_deref().filter(|s| !s.trim().is_empty()) {
            if !seen.insert(id) {
                probs.push(format!("{lbl}: duplicate row id `{id}`"));
            }
            let lower_ok = id.split('-').all(|p| {
                !p.is_empty()
                    && p.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            });
            if !(is_valid_feature_id(id) || lower_ok) {
                probs.push(format!("{lbl}: invalid row id `{id}`"));
            }
        }
        if let Some(fid) = r.feature_id.as_deref().filter(|s| !s.is_empty())
            && !is_valid_feature_id(fid)
        {
            probs.push(format!("{lbl}: invalid feature_id `{fid}`"));
        }
        if let Some(st) = r.status.as_deref().filter(|s| !s.trim().is_empty()) {
            if !STATUSES.split(' ').any(|x| x == st) {
                probs.push(format!("{lbl}: invalid status `{st}`"));
            }
            if st == "supported"
                && r.self_contained_tests.as_deref().unwrap_or(&[]).is_empty()
                && r.fixtures.is_empty()
            {
                probs.push(format!(
                    "{lbl}: status `supported` requires a self-contained test or fixture"
                ));
            }
        }
        for (f, opt) in [
            ("spec_sections", &r.spec_sections),
            ("self_contained_tests", &r.self_contained_tests),
            ("diagnostics", &r.diagnostics),
            ("local_reference_evidence", &r.local_reference_evidence),
        ] {
            if opt.is_none() {
                probs.push(format!("{lbl}: missing `{f}`"));
            }
        }
        for (f, vals, chk_ext) in [
            (
                "tests",
                r.self_contained_tests.as_deref().unwrap_or(&[]),
                true,
            ),
            ("fixtures", r.fixtures.as_slice(), true),
            (
                "spec_sections",
                r.spec_sections.as_deref().unwrap_or(&[]),
                false,
            ),
            (
                "diagnostics",
                r.diagnostics.as_deref().unwrap_or(&[]),
                false,
            ),
            (
                "local_reference_evidence",
                r.local_reference_evidence.as_deref().unwrap_or(&[]),
                false,
            ),
        ] {
            for (i, val) in vals.iter().enumerate() {
                if val.trim().is_empty() {
                    probs.push(format!("{lbl}: `{f}` entry {} must not be empty", i + 1));
                }
                if let Some(p) = local_abs_path(val) {
                    probs.push(format!(
                        "{lbl}: {f} `{val}` contains local absolute path `{p}`"
                    ));
                }
                if chk_ext && mentions_ext(val) {
                    probs.push(format!(
                        "{lbl}: {f} `{val}` must not require an external decoder"
                    ));
                }
            }
        }
        for (f, opt) in [
            ("name", &r.name),
            ("parser_source", &r.parser_source),
            ("decode_module", &r.decode_module),
            ("tier", &r.tier),
            ("notes", &r.notes),
        ] {
            if let Some(val) = opt.as_deref() {
                if let Some(p) = local_abs_path(val) {
                    probs.push(format!("{lbl}: {f} contains local absolute path `{p}`"));
                }
                if let Some(p) = path_fragments(val).find(|x| looks_abs(x) && mentions_ext(x)) {
                    probs.push(format!("{lbl}: {f} mentions reference decoder path `{p}`"));
                }
            }
        }
    }
    fail_if_nonempty(
        "error: ",
        &probs,
        format_args!(
            "{} decoder support matrix problem(s); fix {MATRIX_PATH}",
            probs.len()
        ),
    )
}

fn render_markdown(m: &Matrix) -> String {
    let rev = m.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "# Decoder Support Status\n\nGenerated from `{MATRIX_PATH}` by `cargo xtask decoder-support --format markdown`. Do not edit by hand.\n\n\
         Matrix version {VERSION}. Last reviewed {rev}. {} row(s).\n\n## Status Counts\n\n| Status | Rows |\n|---|---:|\n",
        m.row.len()
    );
    let counts = count_by(&m.row, |r| r.status.as_deref().unwrap_or(""));
    for st in STATUSES.split(' ') {
        let _ = writeln!(out, "| `{st}` | {} |", counts.get(st).unwrap_or(&0));
    }
    out.push_str("\n## Tier Counts\n\n| Tier | Rows |\n|---|---:|\n");
    for (tier, count) in count_by(&m.row, |r| r.tier.as_deref().unwrap_or("")) {
        let _ = writeln!(out, "| `{}` | {count} |", md_escape(tier));
    }
    out.push_str("\n## Rows\n\n| ID | Name | Feature | Tier | Status | Spec Sections | Tests | Diagnostics | Local Evidence | Module |\n|---|---|---|---|---|---|---|---|---|---|\n");
    for r in &m.row {
        let tests: Vec<String> = r
            .self_contained_tests
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .cloned()
            .chain(r.fixtures.iter().map(|f| format!("fixture: {f}")))
            .collect();
        let fid = r.feature_id.as_deref().unwrap_or("");
        let feat = if fid.is_empty() {
            "none".into()
        } else {
            format!("`{}`", md_escape(fid))
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {feat} | `{}` | `{}` | {} | {} | {} | {} | `{}` |",
            md_escape(r.id.as_deref().unwrap_or("")),
            md_escape(r.name.as_deref().unwrap_or("")),
            md_escape(r.tier.as_deref().unwrap_or("")),
            r.status.as_deref().unwrap_or(""),
            list_cell(r.spec_sections.as_deref().unwrap_or(&[])),
            list_cell(&tests),
            list_cell(r.diagnostics.as_deref().unwrap_or(&[])),
            list_cell(r.local_reference_evidence.as_deref().unwrap_or(&[])),
            md_escape(r.decode_module.as_deref().unwrap_or(""))
        );
    }
    out
}

fn mentions_ext(v: &str) -> bool {
    let low = v.to_ascii_lowercase();
    EXT_TOKENS.split(' ').any(|t| low.contains(t))
}

fn local_abs_path(v: &str) -> Option<&str> {
    path_fragments(v).find(|f| f.starts_with("file://") || looks_abs(f))
}

fn path_fragments(v: &str) -> impl Iterator<Item = &str> {
    v.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '<' | '>'))
        .map(|t| t.trim_matches([',', ';', ':', '.']))
        .filter(|t| !t.is_empty())
        .flat_map(|t| std::iter::once(t).chain(t.split('=').skip(1).filter(|f| !f.is_empty())))
}

fn looks_abs(t: &str) -> bool {
    !t.contains("://") && (t.starts_with('/') || t.starts_with("~/") || is_windows_absolute_path(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    const SAMPLE: &str = "matrix_version = 1\nlast_reviewed = \"2026-06-13\"\n[[row]]\n\
id = \"dec-b-row\"\nname = \"B row\"\nfeature_id = \"\"\nspec_sections = [\"7.1\"]\n\
parser_source = \"crates/splot-core/src/stream.rs\"\ndecode_module = \"crates/splot-decode/src/context.rs\"\n\
tier = \"tier-0\"\nstatus = \"todo\"\nself_contained_tests = []\ndiagnostics = [\"decode/unsupported\"]\n\
local_reference_evidence = [\"AVM commit f6f0b9c89 raw hash metadata\"]\nnotes = \"planned\"\n[[row]]\n\
id = \"dec-a-row\"\nname = \"A row\"\nfeature_id = \"DEC-A-ROW\"\nspec_sections = []\n\
parser_source = \"crates/splot-core/src/obu.rs\"\ndecode_module = \"crates/splot-decode/src/context.rs\"\n\
tier = \"tier-1\"\nstatus = \"supported\"\nself_contained_tests = [\"cargo test -p xtask decoder_support\"]\n\
fixtures = [\"tests/conformance/vectors/valid/syn-key-intra-64x64.ivf\"]\ndiagnostics = []\n\
local_reference_evidence = []\nnotes = \"done\"\n";

    #[test]
    fn valid_and_invalid_matrices() -> Result<()> {
        let m: Matrix = toml::from_str(SAMPLE)?;
        validate_matrix(&m)?;
        let md = render_markdown(&m);
        for n in [
            "| `todo` | 1 |",
            "| `supported` | 1 |",
            "| `tier-0` | 1 |",
            "fixture: tests/conformance/vectors/valid/syn-key-intra-64x64.ivf",
            "| `dec-b-row` | B row | none |",
        ] {
            assert!(md.contains(n), "missing {n}");
        }
        assert!(md.find("`dec-b-row`").unwrap() < md.find("`dec-a-row`").unwrap());
        let dir = TestDir::new("decoder-support-valid", &[(MATRIX_PATH, SAMPLE)]);
        run_check_decoder_support(&dir)?;
        let (t, f, ev, dm, lr) = (
            "\"cargo test -p xtask decoder_support\"",
            "\"tests/conformance/vectors/valid/syn-key-intra-64x64.ivf\"",
            "\"AVM commit f6f0b9c89 raw hash metadata\"",
            "\"crates/splot-decode/src/context.rs\"",
            "\"2026-06-13\"",
        );
        for reps in [
            vec![
                ("status = \"todo\"", "status = \"done\""),
                ("parser_source = \"crates/splot-core/src/stream.rs\"", ""),
            ],
            vec![(t, ""), (f, "")],
            vec![(t, "\"ffmpeg -i fixture.ivf -f md5 -\"")],
            vec![(ev, "\"/Users/me/Devel/avm/build/avmdec --rawvideo\"")],
            vec![(ev, "\"AVM=/Users/me/Devel/avm/build/avmdec\"")],
            vec![(ev, "\"--decoder=/home/me/dav2d/build/dav2d\"")],
            vec![(dm, "\"file:///Users/me/scratch/context.rs\"")],
            vec![(lr, "\"file:///Users/me/review.txt\"")],
        ] {
            let text = reps
                .iter()
                .fold(SAMPLE.to_owned(), |s, (a, b)| s.replace(a, b));
            assert!(
                validate_matrix(&toml::from_str(&text)?)
                    .unwrap_err()
                    .to_string()
                    .contains("decoder support matrix problem")
            );
        }
        Ok(())
    }
}
