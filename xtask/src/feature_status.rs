// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 feature-tracking matrix: load, render, and validate `docs/IMPLEMENTATION-MATRIX.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::util::{
    collect_files, count_by, display_path, extract_rust_strings, fail_if_nonempty, has_word,
    is_diagnostic_id, is_valid_feature_id, load_toml, md_count_table, md_escape, md_join_or,
    md_table_rows, missing_paths, read_text, write_report,
};

const MATRIX_PATH: &str = "docs/IMPLEMENTATION-MATRIX.toml";
const COVERAGE_DOC_PATH: &str = "docs/SPEC-COVERAGE.md";
const WRITER_COVERAGE_DOC_PATH: &str = "docs/spec-coverage-writer.md";
const MIRROR_INDEX_PATH: &str = "docs/spec/av2/1.0.0/index.md";
const SUPPORTED_MATRIX_VERSION: u32 = 1;

const CATEGORIES: &str = "normative encoder conformance cli docs automation infrastructure";
const KINDS: &str = "bitstream-syntax bitstream-semantics validator-check writer encoder-api encoder-tool cli conformance docs automation infrastructure";
const RISKS: &str = "low medium high unknown";
const CRATES: &str = "splot-core splot-parallel splot-tables splot-recon splot-decode splot-parser splot-validate splot-encode splot-cli splot-capi xtask fuzz docs";
const OWNERS: &str = "core decoder validator encoder conformance cli automation docs";
const STATUSES: &str = "todo partial done blocked not-applicable experimental pending";
const STAGE_NAMES: &str =
    "mapped types parse validate write encode decode_check tests avm_diff perf";
const TABLE_COLS: &str = "Mapped:mapped Types:types Parse:parse Validate:validate Write:write Encode:encode DecChk:decode_check Tests:tests AVM:avm_diff";
const COV_COLS: &str = "Mapped:mapped Parse:parse Validate:validate Tests:tests";
const FEATURE_PREFIXES: &str = "AV2 ENC CONF CLI XTASK DOC";
const ALLOWLISTED_TOKENS: &[&str] = &["AV2-SECTION-SLUG"];
const DIAG_PREFIXES: &str = "obu-header/ obu-reserved/ bitstream/ trailing-bits/ byte-alignment/ sequence-header/ sequence-state/ obu-order/ ivf/ hls/ cmvs/ celu/ msdo/ mfh/ content-interpretation/ frame-header/ frame-unit/ tile-group/ tile-payload/ tile-params/ lcr/ atlas/ ops/ brt/ qm/ film-grain/ padding/ metadata/ decoder-model/ annex-a/";

type MirrorEntries = BTreeMap<String, (String, String)>;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum StatusFormat {
    Table,
    Json,
    Markdown,
}
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum CoverageFormat {
    Text,
    Markdown,
}

#[derive(clap::Args, Debug)]
pub(crate) struct StatusOptions {
    #[arg(long, value_enum, default_value_t = StatusFormat::Table)]
    pub(crate) format: StatusFormat,
    #[arg(long)]
    pub(crate) category: Option<String>,
    #[arg(long)]
    pub(crate) kind: Option<String>,
    #[arg(long)]
    pub(crate) output: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct CoverageOptions {
    #[arg(long, value_enum, default_value_t = CoverageFormat::Text)]
    pub(crate) format: CoverageFormat,
    #[arg(long)]
    pub(crate) output: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Matrix {
    #[serde(rename = "matrix_version")]
    version: u32,
    #[serde(default)]
    last_reviewed: Option<String>,
    #[serde(default)]
    feature: Vec<Feature>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Feature {
    id: String,
    name: String,
    category: String,
    kind: String,
    spec_sections: Vec<String>,
    sources: Vec<String>,
    #[serde(rename = "crate")]
    krate: String,
    module: String,
    change_id: String,
    owner: String,
    risk: String,
    notes: String,
    #[serde(default)]
    replaces: Vec<String>,
    status: BTreeMap<String, String>,
    proof: Proof,
}

/// `tests` and `fixtures` are repository paths. The check fails when one does not exist.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Proof {
    tests: Vec<String>,
    fixtures: Vec<String>,
    diagnostics: Vec<String>,
}

impl Feature {
    fn stage(&self, s: &str) -> &str {
        self.status.get(s).map_or("?", String::as_str)
    }
    fn has_active_impl(&self) -> bool {
        STAGE_NAMES
            .split(' ')
            .skip(1)
            .any(|s| matches!(self.stage(s), "partial" | "done" | "experimental"))
    }
    fn proof_empty(&self) -> bool {
        self.proof.tests.is_empty()
            && self.proof.fixtures.is_empty()
            && self.proof.diagnostics.is_empty()
    }
}

fn col_pairs(spec: &str) -> impl Iterator<Item = (&str, &str)> {
    spec.split(' ').filter_map(|p| p.split_once(':'))
}

fn col_headers(spec: &str) -> String {
    col_pairs(spec).fold(String::new(), |mut acc, (l, _)| {
        let _ = write!(acc, " {l} |");
        acc
    })
}

pub(crate) fn run_feature_status(root: &Path, opts: &StatusOptions) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let features: Vec<&Feature> = matrix
        .feature
        .iter()
        .filter(|f| {
            opts.category.as_deref().is_none_or(|c| f.category == c)
                && opts.kind.as_deref().is_none_or(|k| f.kind == k)
        })
        .collect();
    let rendered = match opts.format {
        StatusFormat::Table => render_table(&features),
        StatusFormat::Json => {
            let val = serde_json::json!({ "matrix_version": matrix.version, "last_reviewed": matrix.last_reviewed, "count": features.len(), "feature": features });
            format!(
                "{}\n",
                serde_json::to_string_pretty(&val).context("serialize matrix JSON")?
            )
        }
        StatusFormat::Markdown => render_markdown(&matrix, &features),
    };
    write_report(
        &rendered,
        opts.output.as_deref(),
        format_args!("feature-status: wrote {} feature(s) to", features.len()),
    )
}

pub(crate) fn run_coverage(root: &Path, opts: &CoverageOptions, writer: bool) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let (label, report) = match (writer, opts.format) {
        (true, CoverageFormat::Text) => ("writer-coverage", writer_coverage_text(&matrix)),
        (true, CoverageFormat::Markdown) => ("writer-coverage", writer_coverage_markdown(&matrix)),
        (false, CoverageFormat::Text) => ("spec-coverage", coverage_text(&matrix)),
        (false, CoverageFormat::Markdown) => {
            let index = std::fs::read_to_string(root.join(MIRROR_INDEX_PATH))
                .map_or_else(|_| MirrorEntries::new(), |t| parse_mirror_index(&t));
            ("spec-coverage", coverage_markdown(&matrix, &index))
        }
    };
    write_report(
        &report,
        opts.output.as_deref(),
        format_args!("{label}: wrote"),
    )
}

fn abbrev(status: &str) -> &str {
    match status {
        "not-applicable" => "n/a",
        "experimental" => "exp",
        other => other,
    }
}

fn render_table(features: &[&Feature]) -> String {
    let mut header = vec!["ID", "Name", "Category", "Kind"];
    header.extend(col_pairs(TABLE_COLS).map(|(l, _)| l));
    header.push("Module");
    let mut rows = vec![header];
    for f in features {
        let mut row: Vec<&str> = vec![&f.id, &f.name, &f.category, &f.kind];
        row.extend(col_pairs(TABLE_COLS).map(|(_, s)| abbrev(f.stage(s))));
        row.push(&f.module);
        rows.push(row);
    }
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for (r, row) in rows.iter().enumerate() {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect();
        let _ = writeln!(out, "{}", line.join(" | ").trim_end());
        if r == 0 {
            let sep: Vec<String> = widths.iter().map(|&w| "-".repeat(w)).collect();
            let _ = writeln!(out, "{}", sep.join("-+-"));
        }
    }
    if features.is_empty() {
        out.push_str("(no matching features)\n");
    }
    out
}

fn render_markdown(matrix: &Matrix, features: &[&Feature]) -> String {
    let rev = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "# Feature status\n\nGenerated from `{MATRIX_PATH}` by `cargo xtask feature-status --format markdown`. Do not edit by hand.\n\n\
         Matrix version {}. Last reviewed {rev}. {} feature(s).\n\n\
         Status legend: `done` complete and proven, `partial` in progress, `todo` not started, `pending` waiting on external proof, `blocked` blocked, `exp` experimental, `n/a` not-applicable.\n\n\
         | ID | Name | Category | Kind |{} Module |\n|---|---|---|---|{}---|\n",
        matrix.version,
        features.len(),
        col_headers(TABLE_COLS),
        "---|".repeat(col_pairs(TABLE_COLS).count())
    );
    for f in features {
        let _ = write!(
            out,
            "| `{}` | {} | {} | {} |",
            f.id,
            md_escape(&f.name),
            f.category,
            f.kind
        );
        for (_, stage) in col_pairs(TABLE_COLS) {
            let _ = write!(out, " {} |", abbrev(f.stage(stage)));
        }
        let _ = writeln!(out, " `{}` |", f.module);
    }
    out
}

fn writer_rows(matrix: &Matrix) -> Vec<&Feature> {
    let mut rows: Vec<&Feature> = matrix
        .feature
        .iter()
        .filter(|f| {
            f.krate == "splot-core"
                && ((f.kind == "bitstream-syntax" && f.stage("write") != "not-applicable")
                    || matches!(f.stage("write"), "done" | "partial"))
        })
        .collect();
    rows.sort_by_cached_key(|&f| {
        let sec = f.spec_sections.first().map_or("", String::as_str);
        let nums: Vec<u32> = sec
            .split('.')
            .map(|p| p.parse().unwrap_or(u32::MAX))
            .collect();
        (nums, sec, &f.id)
    });
    rows
}

fn writer_coverage_text(matrix: &Matrix) -> String {
    let rows = writer_rows(matrix);
    let mut out = format!("writer coverage: {} writable feature(s)\n", rows.len());
    for (status, n) in count_by(&rows, |f| f.stage("write")) {
        let _ = writeln!(out, "  {status}: {n}");
    }
    out
}

fn writer_coverage_markdown(matrix: &Matrix) -> String {
    let rows = writer_rows(matrix);
    let rev = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "# Writer coverage\n\nGenerated from `{MATRIX_PATH}` by `cargo xtask writer-coverage --format markdown --output {WRITER_COVERAGE_DOC_PATH}`. Do not edit by hand.\n\n\
         The AV2 bitstream **writer** (`splot-core::write`) surface: one row per writable `splot-core` syntax feature, plus every other `splot-core` feature with a landed writer, with its `write` maturity. The canonical status source is [IMPLEMENTATION-MATRIX.toml](./IMPLEMENTATION-MATRIX.toml).\n\n\
         Matrix version {}. Last reviewed {rev}. {} writable feature(s).\n\n\
         `write` legend: `done` written and round-trip-proven, `partial` in progress, `todo` not written yet, `pending` waiting on external proof, `blocked` blocked, `exp` experimental.\n\n",
        matrix.version,
        rows.len()
    );
    let wcounts = count_by(&rows, |f| f.stage("write"))
        .into_iter()
        .map(|(s, n)| (format!("`{}`", abbrev(s)), n));
    md_count_table(
        &mut out,
        "| Write status | Features |\n|---|---:|\n",
        wcounts,
    );
    out.push_str("\n| Section | Feature | Name | Write | Module |\n|---|---|---|:-:|---|\n");
    for f in &rows {
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | `{}` |",
            md_join_or(&f.spec_sections, ", ", "—", false),
            f.id,
            md_escape(&f.name),
            abbrev(f.stage("write")),
            f.module
        );
    }
    out
}

fn coverage_text(matrix: &Matrix) -> String {
    let rev = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "splot implementation coverage (matrix_version {}, last reviewed {rev})\n{} feature(s) total.\n",
        matrix.version,
        matrix.feature.len()
    );
    let mut write_counts = |title: &str, w: usize, items: Vec<(&str, usize)>| {
        let _ = writeln!(out, "\n{title}:");
        for (k, n) in items {
            let _ = writeln!(out, "  {k:<w$} {n}");
        }
    };
    write_counts(
        "By category",
        14,
        count_by(&matrix.feature, |f| f.category.as_str())
            .into_iter()
            .collect(),
    );
    write_counts(
        "By kind",
        20,
        count_by(&matrix.feature, |f| f.kind.as_str())
            .into_iter()
            .collect(),
    );
    write_counts(
        "Stage completion (rows with stage = done)",
        14,
        STAGE_NAMES
            .split(' ')
            .map(|st| {
                (
                    st,
                    matrix
                        .feature
                        .iter()
                        .filter(|f| f.stage(st) == "done")
                        .count(),
                )
            })
            .collect(),
    );
    let mut by_sec: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for f in matrix.feature.iter().filter(|f| f.category == "normative") {
        for s in &f.spec_sections {
            by_sec.entry(s).or_default().push(&f.id);
        }
    }
    out.push_str("\nNormative features by spec section:\n");
    for (s, ids) in by_sec {
        let _ = writeln!(out, "  {s:<10} {}", ids.join(", "));
    }
    let bp: Vec<_> = matrix
        .feature
        .iter()
        .flat_map(|f| {
            STAGE_NAMES.split(' ').filter_map(move |st| {
                let v = f.stage(st);
                matches!(v, "blocked" | "pending").then(|| format!("{}: {st} {v}", f.id))
            })
        })
        .collect();
    let mp: Vec<_> = matrix
        .feature
        .iter()
        .filter(|f| f.proof_empty() && f.has_active_impl())
        .map(|f| f.id.clone())
        .collect();
    for (heading, items) in [
        ("Blocked / pending", &bp),
        ("Rows that progressed but record no proof", &mp),
    ] {
        let _ = writeln!(out, "\n{heading} ({}):", items.len());
        for item in items {
            let _ = writeln!(out, "  - {item}");
        }
    }
    out
}

fn parse_mirror_index(text: &str) -> MirrorEntries {
    let mut entries = MirrorEntries::new();
    for cells in md_table_rows(text) {
        if cells.len() >= 3
            && let Some(b) = cells[2].find("](")
            && let Some(e) = cells[2].rfind(')')
            && b + 2 <= e
        {
            let lbl = cells[0].trim().trim_matches('`').trim();
            let sec = lbl.strip_prefix('§').map_or(lbl, str::trim);
            let target = &cells[2][b + 2..e];
            if !sec.is_empty() && !target.is_empty() {
                entries.insert(
                    sec.to_owned(),
                    (cells[1].trim().to_owned(), target.to_owned()),
                );
            }
        }
    }
    entries
}

fn section_sort_key(section: &str) -> (u8, String, Vec<u64>) {
    let nums = |s: &str| s.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    if let Some(rest) = section.strip_prefix("Annex ") {
        let (letter, tail) = rest.split_once('.').unwrap_or((rest, ""));
        (
            1,
            letter.to_owned(),
            if tail.is_empty() { vec![] } else { nums(tail) },
        )
    } else {
        (0, String::new(), nums(section))
    }
}

fn chapter_heading(section: &str) -> String {
    if section.starts_with("Annex") {
        return "Annexes".to_owned();
    }
    let lead = section.split('.').next().unwrap_or(section);
    match lead {
        "2" => "Chapter 2 — Terms and definitions".into(),
        "3" => "Chapter 3 — Symbols and abbreviated terms".into(),
        "4" => "Chapter 4 — Conventions".into(),
        "5" => "Chapter 5 — Syntax structures".into(),
        "6" => "Chapter 6 — Syntax structures semantics".into(),
        "7" => "Chapter 7 — Decoding process".into(),
        "8" => "Chapter 8 — Parsing process".into(),
        "9" => "Chapter 9 — Additional tables".into(),
        _ => format!("Chapter {lead}"),
    }
}

fn coverage_glyph(status: &str) -> &str {
    match status {
        "done" => "✅",
        "partial" => "🟡",
        "pending" => "⏳",
        "blocked" => "⛔",
        "experimental" => "🧪",
        "not-applicable" => "—",
        "todo" => "",
        _ => "?",
    }
}

fn coverage_markdown(matrix: &Matrix, index: &MirrorEntries) -> String {
    let (mut rows, mut without_sec) = (Vec::new(), Vec::new());
    for f in &matrix.feature {
        if f.spec_sections.is_empty() {
            without_sec.push(f);
        }
        rows.extend(f.spec_sections.iter().map(|s| (s.as_str(), f)));
    }
    rows.sort_by(|a, b| {
        section_sort_key(a.0)
            .cmp(&section_sort_key(b.0))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    without_sec.sort_by(|a, b| a.id.cmp(&b.id));
    let rev = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let (cols, sep) = (
        col_headers(COV_COLS),
        format!(
            "|---|---|---|{}:-:|",
            ":-:|".repeat(col_pairs(COV_COLS).count())
        ),
    );
    let mut out = format!(
        "# Spec coverage\n\nGenerated from `{MATRIX_PATH}` by `cargo xtask spec-coverage --format markdown --output {COVERAGE_DOC_PATH}`. Do not edit by hand.\n\n\
         Matrix version {}. Last reviewed {rev}. {} feature(s); {} cite a spec section.\n\n\
         Legend: ✅ done · 🟡 partial · ⏳ pending external proof · ⛔ blocked · 🧪 experimental · — not applicable · (blank) todo.\n",
        matrix.version,
        matrix.feature.len(),
        matrix.feature.len() - without_sec.len()
    );
    let mut cur_ch = String::new();
    for (sec, f) in rows {
        let ch = chapter_heading(sec);
        if ch != cur_ch {
            let _ = writeln!(
                out,
                "\n## {ch}\n\n| Section | Spec item | Feature |{cols} Diagnostics |\n{sep}"
            );
            cur_ch = ch;
        }
        let lbl = if sec.starts_with("Annex") {
            sec.to_owned()
        } else {
            format!("§ {sec}")
        };
        let sec_cell = index.get(sec).map_or(lbl.clone(), |(_, t)| {
            format!("[{lbl}](./spec/av2/1.0.0/{t})")
        });
        let item = index.get(sec).map_or(f.name.as_str(), |(t, _)| t.as_str());
        let _ = write!(out, "| {sec_cell} | {} | `{}` |", md_escape(item), f.id);
        for (_, stage) in col_pairs(COV_COLS) {
            let _ = write!(out, " {} |", coverage_glyph(f.stage(stage)));
        }
        let d = f.proof.diagnostics.len();
        let _ = if d == 0 {
            writeln!(out, " — |")
        } else {
            writeln!(out, " {d} |")
        };
    }
    let _ = writeln!(
        out,
        "\n## Features without a spec section\n\n{} feature(s):\n",
        without_sec.len()
    );
    for f in without_sec {
        let _ = writeln!(out, "- `{}` — {}", f.id, md_escape(&f.name));
    }
    out
}

pub(crate) fn run_check_feature_status(root: &Path) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let known: BTreeSet<String> = matrix.feature.iter().map(|f| f.id.clone()).collect();
    let replaced: BTreeSet<String> = matrix
        .feature
        .iter()
        .flat_map(|f| f.replaces.iter().cloned())
        .collect();
    let mut problems = check_intrinsic(root, &matrix);
    let token_ok = |t: &str| {
        known.contains(t)
            || replaced.contains(t)
            || ALLOWLISTED_TOKENS.contains(&t)
            || known.iter().any(|id| is_suffixed(t, id))
    };
    let needle = ["TODO", "(spec"].concat();
    for path in collect_files(root, &["rs", "md", "toml", "yml", "yaml"])? {
        let (text, disp) = (read_text(&path)?, display_path(root, &path));
        let mut reported = BTreeSet::new();
        for token in extract_candidate_tokens(&text) {
            if !token_ok(&token) && reported.insert(token.clone()) {
                problems.push(format!(
                    "{disp}: unknown feature-id token `{token}`; add to {MATRIX_PATH} or allowlist"
                ));
            }
        }
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        for (marker, _) in text.match_indices(&needle) {
            let line = text[..marker].bytes().filter(|&b| b == b'\n').count() + 1;
            let rest = text[marker + needle.len()..].lines().next().unwrap_or("");
            let Some(rem) = rest.strip_prefix(':') else {
                problems.push(format!(
                    "{disp}:{line}: bare spec TODO without a feature id"
                ));
                continue;
            };
            let id: String = rem
                .trim_start()
                .chars()
                .take_while(|c| u8::try_from(*c).is_ok_and(is_token_byte))
                .collect();
            if id.is_empty() {
                problems.push(format!("{disp}:{line}: spec TODO has no feature id"));
            } else if !token_ok(&id) {
                problems.push(format!(
                    "{disp}:{line}: unknown feature id `{id}` in spec TODO"
                ));
            }
        }
    }
    let val_dir = root.join("crates/splot-validate/src");
    if val_dir.exists() {
        for path in collect_files(&val_dir, &["rs"])? {
            let disp = display_path(root, &path);
            for lit in extract_rust_strings(&read_text(&path)?, false) {
                if is_diagnostic_id(&lit)
                    && !DIAG_PREFIXES.split(' ').any(|p| lit.starts_with(p))
                    && !known.contains(&lit)
                {
                    problems.push(format!(
                        "{disp}: diagnostic rule id `{lit}` uses an undocumented prefix"
                    ));
                }
            }
        }
    }
    fail_if_nonempty(
        "error: ",
        &problems,
        format_args!(
            "{} feature-status problem(s); see {MATRIX_PATH}",
            problems.len()
        ),
    )?;
    eprintln!(
        "check-feature-status: ok ({} feature(s))",
        matrix.feature.len()
    );
    Ok(())
}

fn check_intrinsic(root: &Path, matrix: &Matrix) -> Vec<String> {
    let mut problems = Vec::new();
    if matrix.version != SUPPORTED_MATRIX_VERSION {
        problems.push(format!(
            "unsupported matrix_version {} (expected {SUPPORTED_MATRIX_VERSION})",
            matrix.version
        ));
    }
    let mut seen = BTreeSet::new();
    for f in &matrix.feature {
        if !seen.insert(f.id.as_str()) {
            problems.push(format!("duplicate feature id `{}`", f.id));
        }
        if !is_valid_feature_id(&f.id) {
            problems.push(format!(
                "feature id `{}` does not match the id regex ^[A-Z0-9]+(-[A-Z0-9.]+)+$",
                f.id
            ));
        }
        for (field, val, allowed) in [
            ("category", f.category.as_str(), CATEGORIES),
            ("kind", f.kind.as_str(), KINDS),
            ("risk", f.risk.as_str(), RISKS),
            ("crate", f.krate.as_str(), CRATES),
            ("owner", f.owner.as_str(), OWNERS),
        ] {
            if !has_word(allowed, val) {
                problems.push(format!("{}: unknown {field} `{val}`", f.id));
            }
        }
        for stage in STAGE_NAMES.split(' ') {
            let val = f.stage(stage);
            if !has_word(STATUSES, val) {
                problems.push(format!(
                    "{}: stage `{stage}` has invalid status `{val}`",
                    f.id
                ));
            }
        }
        for k in f.status.keys().filter(|k| !has_word(STAGE_NAMES, k)) {
            problems.push(format!("{}: unknown status stage `{k}`", f.id));
        }
        if STAGE_NAMES.split(' ').skip(2).any(|s| f.stage(s) == "done") && f.proof_empty() {
            problems.push(format!(
                "{}: a code stage is `done` but [feature.proof] is empty",
                f.id
            ));
        }
        let module = f.has_active_impl().then_some(&f.module);
        let proof = f.proof.tests.iter().chain(&f.proof.fixtures);
        for path in missing_paths(root, proof.chain(module).map(String::as_str)) {
            problems.push(format!("{}: path `{path}` does not exist", f.id));
        }
    }
    problems
}

fn is_suffixed(token: &str, id: &str) -> bool {
    token.len() > id.len() + 1
        && token.starts_with(id)
        && token.as_bytes().get(id.len()) == Some(&b'.')
}
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.' || b == b'-'
}
fn extract_candidate_tokens(text: &str) -> Vec<String> {
    let (bytes, mut i, mut out) = (text.as_bytes(), 0, Vec::new());
    while i < bytes.len() {
        if !is_token_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_token_byte(bytes[i]) {
            i += 1;
        }
        let t = text[start..i].trim_matches(['.', '-']);
        if let Some((pfx, _)) = t.split_once('-')
            && has_word(FEATURE_PREFIXES, pfx)
            && is_valid_feature_id(t)
        {
            out.push(t.to_owned());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
matrix_version = 1\nlast_reviewed = \"2026-06-06\"\n[[feature]]\nid = \"AV2-5.2.2-OBU-HEADER\"\n\
name = \"OBU header syntax\"\ncategory = \"normative\"\nkind = \"bitstream-syntax\"\nspec_sections = [\"5.2.2\"]\n\
sources = []\ncrate = \"splot-core\"\nmodule = \"crates/splot-core/src/obu.rs\"\nchange_id = \"\"\n\
owner = \"core\"\nrisk = \"high\"\nnotes = \"ok\"\n[feature.status]\nmapped = \"done\"\ntypes = \"done\"\n\
parse = \"done\"\nvalidate = \"partial\"\nwrite = \"todo\"\nencode = \"not-applicable\"\ndecode_check = \"done\"\n\
tests = \"done\"\navm_diff = \"pending\"\nperf = \"not-applicable\"\n[feature.proof]\n\
tests = [\"crates/splot-core/src/obu.rs\"]\nfixtures = []\ndiagnostics = []\n";
    const SAMPLE_INDEX: &str = "| Section | Title | File | Page |\n|---|---|---|---|\n\
| `§ 5.2.2` | OBU header syntax | [05-syntax-structures.md](05-syntax-structures.md#s-5-2-2) | 53 |\n\
| `Annex B` | Length delimited bitstream format | [annex-b.md](annex-b.md#s-annex-b) | 1112 |\n";

    fn intrinsic(text: &str) -> Vec<String> {
        let root = crate::workspace_root().expect("xtask runs from the workspace");
        check_intrinsic(&root, &toml::from_str(text).expect("sample parses"))
    }

    #[test]
    fn intrinsic_validation_and_ids() {
        assert!(intrinsic(SAMPLE).is_empty());
        let dup = format!("{SAMPLE}{}", SAMPLE.trim_start_matches(|c| c != '['));
        assert!(
            intrinsic(&dup)
                .iter()
                .any(|p| p.contains("duplicate feature id"))
        );
        for (old, new, needle) in [
            (
                r#"parse = "done""#,
                r#"parse = "almost""#,
                "invalid status `almost`",
            ),
            (
                r#"category = "normative""#,
                r#"category = "made-up""#,
                "unknown category",
            ),
            (
                r#"crate = "splot-core""#,
                r#"crate = "splot-bogus""#,
                "unknown crate",
            ),
            (r#"owner = "core""#, r#"owner = "codec""#, "unknown owner"),
            ("AV2-5.2.2-OBU-HEADER", "av2-bad", "id regex"),
            (
                r#"tests = ["crates/splot-core/src/obu.rs"]"#,
                r#"tests = ["crates/splot-core/src/obu.rs::tests"]"#,
                "path `crates/splot-core/src/obu.rs::tests` does not exist",
            ),
            (
                "fixtures = []",
                r#"fixtures = ["tests/fixtures/gone.obu"]"#,
                "path `tests/fixtures/gone.obu` does not exist",
            ),
            (
                r#"module = "crates/splot-core/src/obu.rs""#,
                r#"module = "crates/splot-core/src/gone.rs""#,
                "path `crates/splot-core/src/gone.rs` does not exist",
            ),
        ] {
            assert!(
                intrinsic(&SAMPLE.replace(old, new))
                    .iter()
                    .any(|p| p.contains(needle))
            );
        }
        let no_proof = SAMPLE.replace(r#"tests = ["crates/splot-core/src/obu.rs"]"#, "tests = []");
        assert!(
            intrinsic(&no_proof)
                .iter()
                .any(|p| p.contains("[feature.proof] is empty"))
        );
        assert!(
            [
                "AV2-5.2.2-OBU-HEADER",
                "AV2-B-ANNEXB-OBU-ENVELOPE",
                "ENC-Y4M-INPUT",
                "XTASK-FEATURE-STATUS"
            ]
            .into_iter()
            .all(is_valid_feature_id)
        );
        assert!(
            ["AV2", "AV2-", "av2-lower", "4.11.6"]
                .into_iter()
                .all(|s| !is_valid_feature_id(s))
        );
        let tokens = extract_candidate_tokens(
            "See AV2-5.2.2-OBU-HEADER. AV2-specific and AV2-permitted. AV2-5.2.2-OBU-HEADER.MISSING-BYTE.",
        );
        assert!(
            tokens.contains(&"AV2-5.2.2-OBU-HEADER".into())
                && tokens.contains(&"AV2-5.2.2-OBU-HEADER.MISSING-BYTE".into())
                && !tokens
                    .iter()
                    .any(|t| t.contains("specific") || t.contains("permitted"))
        );
        assert!(
            is_suffixed("AV2-5.2.2-OBU-HEADER.MISSING-BYTE", "AV2-5.2.2-OBU-HEADER")
                && !is_suffixed(
                    concat!("A", "V2-5.2.2-OBU-HEADER-X"),
                    "AV2-5.2.2-OBU-HEADER"
                )
                && !is_suffixed("AV2-5.2.2-OBU-HEADER", "AV2-5.2.2-OBU-HEADER")
        );
        assert!(
            [
                "obu-header/global-xlayer-required",
                "bitstream/parse-error",
                "parse-error"
            ]
            .into_iter()
            .all(is_diagnostic_id)
        );
        assert!(
            [
                "6.2.2",
                "a message with spaces",
                "NoSlashHere",
                "plain",
                "-leading"
            ]
            .into_iter()
            .all(|s| !is_diagnostic_id(s))
        );
        let literals = extract_rust_strings(
            r#"let a = "obu-header/ok"; let b = "say \"hi\" then frame/sneaky";"#,
            false,
        );
        assert!(
            literals.iter().any(|s| s == "obu-header/ok")
                && !literals.iter().any(|s| s == "frame/sneaky")
                && literals.iter().filter(|s| s.contains("say")).count() == 1
        );
    }

    #[test]
    fn sorting_mirror_index_and_renders() {
        let mut secs = vec![
            "5.10",
            "5.2",
            "Annex B",
            "4.11.6",
            "Annex A.2",
            "9",
            "5.4.4",
        ];
        secs.sort_by_key(|s| section_sort_key(s));
        assert_eq!(
            secs,
            [
                "4.11.6",
                "5.2",
                "5.4.4",
                "5.10",
                "9",
                "Annex A.2",
                "Annex B"
            ]
        );
        assert!(
            STATUSES.split(' ').all(|s| coverage_glyph(s) != "?") && coverage_glyph("x") == "?"
        );
        let index = parse_mirror_index(SAMPLE_INDEX);
        assert!(
            index.len() == 2
                && index["5.2.2"].1 == "05-syntax-structures.md#s-5-2-2"
                && index["Annex B"].1 == "annex-b.md#s-annex-b"
        );
        let m_idx = parse_mirror_index(
            "| `§ 1.1` | bad | )text( | 1 |\n| `§ 1.2` | bad | [x](no-close | 1 |\n| `§ 1.3` | bad | ) [x]( | 1 |\n| `§ 1.4` | ok (really) | [a (b).md](a-b.md#s-1-4) | 1 |\n",
        );
        assert!(m_idx.len() == 1 && m_idx["1.4"] == ("ok (really)".into(), "a-b.md#s-1-4".into()));
        let matrix: Matrix = toml::from_str(SAMPLE).unwrap();
        let all: Vec<&Feature> = matrix.feature.iter().collect();
        let md = render_markdown(&matrix, &all);
        assert!(md.contains("| ID | Name | Category | Kind | Mapped | Types | Parse | Validate | Write | Encode | DecChk | Tests | AVM | Module |") && md.contains("`AV2-5.2.2-OBU-HEADER`") && md.contains(" done ") && md == render_markdown(&matrix, &all));
        let w = writer_coverage_markdown(&matrix);
        assert!(w.contains("# Writer coverage") && w.contains("Do not edit by hand") && w.contains("| `todo` | 1 |") && w == writer_coverage_markdown(&matrix) && w.contains("| 5.2.2 | `AV2-5.2.2-OBU-HEADER` | OBU header syntax | todo | `crates/splot-core/src/obu.rs` |"));
        let both: Matrix = toml::from_str(&format!(
            "{SAMPLE}\n{}",
            SAMPLE
                .trim_start_matches(|c| c != '[')
                .replace("AV2-5.2.2-OBU-HEADER", "CONF-FUZZ-NO-PANIC")
                .replace("spec_sections = [\"5.2.2\"]", "spec_sections = []")
                .replace("category = \"normative\"", "category = \"conformance\"")
                .replace("kind = \"bitstream-syntax\"", "kind = \"conformance\"")
        ))
        .unwrap();
        let cov = coverage_markdown(&both, &index);
        assert!(
            cov.contains("## Chapter 5 — Syntax structures")
                && cov.contains("## Features without a spec section")
                && cov.contains("- `CONF-FUZZ-NO-PANIC`")
                && cov == coverage_markdown(&both, &index)
        );
        assert!(cov.contains("| [§ 5.2.2](./spec/av2/1.0.0/05-syntax-structures.md#s-5-2-2) | OBU header syntax | `AV2-5.2.2-OBU-HEADER` | ✅ | ✅ | 🟡 | ✅ | — |") && coverage_markdown(&matrix, &MirrorEntries::new()).contains("| § 5.2.2 | OBU header syntax |"));
    }
}
