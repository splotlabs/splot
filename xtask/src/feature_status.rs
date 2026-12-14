// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 feature-tracking matrix: load, render, and validate `docs/IMPLEMENTATION-MATRIX.toml`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::util::{
    collect_files, count_by, display_path, extract_rust_strings, fail_if_nonempty,
    is_valid_feature_id, load_toml, md_escape, read_text, write_report,
};

const MATRIX_PATH: &str = "docs/IMPLEMENTATION-MATRIX.toml";
const COVERAGE_DOC_PATH: &str = "docs/SPEC-COVERAGE.md";
const WRITER_COVERAGE_DOC_PATH: &str = "docs/spec-coverage-writer.md";
const MIRROR_INDEX_PATH: &str = "docs/spec/av2/1.0.0/index.md";
const SUPPORTED_MATRIX_VERSION: u32 = 1;

const CATEGORIES: &[&str] = &[
    "normative",
    "encoder",
    "conformance",
    "cli",
    "docs",
    "automation",
    "infrastructure",
];
const KINDS: &[&str] = &[
    "bitstream-syntax",
    "bitstream-semantics",
    "validator-check",
    "writer",
    "encoder-api",
    "encoder-tool",
    "cli",
    "conformance",
    "docs",
    "automation",
    "infrastructure",
];
const RISKS: &[&str] = &["low", "medium", "high", "unknown"];
const CRATES: &[&str] = &[
    "splot-core",
    "splot-parallel",
    "splot-tables",
    "splot-recon",
    "splot-decode",
    "splot-validate",
    "splot-encode",
    "splot-cli",
    "splot-capi",
    "xtask",
    "fuzz",
    "docs",
];
const OWNERS: &[&str] = &[
    "core",
    "decoder",
    "validator",
    "encoder",
    "conformance",
    "cli",
    "automation",
    "docs",
];
const STATUSES: &[&str] = &[
    "todo",
    "partial",
    "done",
    "blocked",
    "not-applicable",
    "experimental",
    "pending",
];
const STAGE_NAMES: &[&str] = &[
    "mapped",
    "types",
    "parse",
    "validate",
    "write",
    "encode",
    "decode_check",
    "tests",
    "avm_diff",
    "perf",
];
const TABLE_COLUMNS: &[(&str, &str)] = &[
    ("Mapped", "mapped"),
    ("Types", "types"),
    ("Parse", "parse"),
    ("Validate", "validate"),
    ("Write", "write"),
    ("Encode", "encode"),
    ("DecChk", "decode_check"),
    ("Tests", "tests"),
    ("AVM", "avm_diff"),
];
const COVERAGE_COLUMNS: &[(&str, &str)] = &[
    ("Mapped", "mapped"),
    ("Parse", "parse"),
    ("Validate", "validate"),
    ("Tests", "tests"),
];
const FEATURE_ID_PREFIXES: &[&str] = &["AV2", "ENC", "CONF", "CLI", "XTASK", "DOC"];
const ALLOWLISTED_TOKENS: &[&str] = &["AV2-SECTION-SLUG"];
const DIAGNOSTIC_PREFIXES: &[&str] = &[
    "obu-header/",
    "obu-reserved/",
    "bitstream/",
    "trailing-bits/",
    "byte-alignment/",
    "sequence-header/",
    "sequence-state/",
    "obu-order/",
    "ivf/",
    "hls/",
    "cmvs/",
    "celu/",
    "msdo/",
    "mfh/",
    "content-interpretation/",
    "frame-header/",
    "frame-unit/",
    "tile-group/",
    "tile-payload/",
    "tile-params/",
    "lcr/",
    "atlas/",
    "ops/",
    "brt/",
    "qm/",
    "film-grain/",
    "padding/",
    "metadata/",
    "decoder-model/",
    "annex-a/",
];
const CHAPTER_TITLES: &[(&str, &str)] = &[
    ("2", "Terms and definitions"),
    ("3", "Symbols and abbreviated terms"),
    ("4", "Conventions"),
    ("5", "Syntax structures"),
    ("6", "Syntax structures semantics"),
    ("7", "Decoding process"),
    ("8", "Parsing process"),
    ("9", "Additional tables"),
];

type MirrorEntries = BTreeMap<String, (String, String)>;

/// Output format for `feature-status`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum StatusFormat {
    /// Aligned plain-text table (default).
    Table,
    /// JSON for tooling.
    Json,
    /// GitHub-flavored markdown table.
    Markdown,
}

/// Output format for `spec-coverage`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum CoverageFormat {
    /// Plain-text summary (default).
    Text,
    /// The generated per-spec-section coverage document.
    Markdown,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Matrix {
    #[serde(rename = "matrix_version")]
    version: u32,
    #[serde(default)]
    last_reviewed: Option<String>,
    #[serde(default)]
    feature: Vec<Feature>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Feature {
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
    status: Status,
    proof: Proof,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Status {
    mapped: String,
    types: String,
    parse: String,
    validate: String,
    write: String,
    encode: String,
    decode_check: String,
    tests: String,
    avm_diff: String,
    perf: String,
}

impl Status {
    fn values(&self) -> [&str; 10] {
        [
            &self.mapped,
            &self.types,
            &self.parse,
            &self.validate,
            &self.write,
            &self.encode,
            &self.decode_check,
            &self.tests,
            &self.avm_diff,
            &self.perf,
        ]
    }

    fn get(&self, stage: &str) -> &str {
        STAGE_NAMES
            .iter()
            .position(|&s| s == stage)
            .map_or("?", |i| self.values()[i])
    }

    fn has_active_impl(&self) -> bool {
        self.values()[1..]
            .iter()
            .any(|s| matches!(*s, "partial" | "done" | "experimental"))
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Proof {
    tests: Vec<String>,
    commands: Vec<String>,
    fixtures: Vec<String>,
    diagnostics: Vec<String>,
}

impl Proof {
    fn is_empty(&self) -> bool {
        self.tests.is_empty()
            && self.commands.is_empty()
            && self.fixtures.is_empty()
            && self.diagnostics.is_empty()
    }
}

/// Implements `cargo xtask feature-status`.
pub(crate) fn run_feature_status(
    root: &Path,
    format: StatusFormat,
    category: Option<&str>,
    kind: Option<&str>,
    output: Option<PathBuf>,
) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let features: Vec<&Feature> = matrix
        .feature
        .iter()
        .filter(|f| category.is_none_or(|c| f.category == c) && kind.is_none_or(|k| f.kind == k))
        .collect();
    let rendered = match format {
        StatusFormat::Table => render_table(&features),
        StatusFormat::Json => {
            #[derive(Serialize)]
            struct JsonOut<'a> {
                matrix_version: u32,
                last_reviewed: &'a Option<String>,
                count: usize,
                feature: &'a [&'a Feature],
            }
            let out = JsonOut {
                matrix_version: matrix.version,
                last_reviewed: &matrix.last_reviewed,
                count: features.len(),
                feature: &features,
            };
            format!(
                "{}\n",
                serde_json::to_string_pretty(&out).context("failed to serialize matrix JSON")?
            )
        }
        StatusFormat::Markdown => render_markdown(&matrix, &features),
    };
    write_report(
        &rendered,
        output,
        format_args!("feature-status: wrote {} feature(s) to", features.len()),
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
    header.extend(TABLE_COLUMNS.iter().map(|(l, _)| *l));
    header.push("Module");
    let mut rows = vec![header];
    for f in features {
        let mut row: Vec<&str> = vec![&f.id, &f.name, &f.category, &f.kind];
        row.extend(TABLE_COLUMNS.iter().map(|(_, s)| abbrev(f.status.get(s))));
        row.push(&f.module);
        rows.push(row);
    }
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|i| rows.iter().map(|r| r[i].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for (r, row) in rows.iter().enumerate() {
        let line: String = row
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c:<w$}", w = widths[i]))
            .collect::<Vec<_>>()
            .join(" | ");
        let _ = writeln!(out, "{}", line.trim_end());
        if r == 0 {
            let sep: String = widths
                .iter()
                .map(|&w| "-".repeat(w))
                .collect::<Vec<_>>()
                .join("-+-");
            let _ = writeln!(out, "{sep}");
        }
    }
    if features.is_empty() {
        out.push_str("(no matching features)\n");
    }
    out
}

fn render_markdown(matrix: &Matrix, features: &[&Feature]) -> String {
    let reviewed = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut cols = String::new();
    for (l, _) in TABLE_COLUMNS {
        let _ = write!(cols, " {l} |");
    }
    let mut out = format!(
        "# Feature status\n\n\
         Generated from `docs/IMPLEMENTATION-MATRIX.toml` by `cargo xtask feature-status \
         --format markdown`. Do not edit by hand.\n\n\
         Matrix version {}. Last reviewed {reviewed}. {} feature(s).\n\n\
         Status legend: `done` complete and proven, `partial` in progress, `todo` not started, \
         `pending` waiting on external proof, `blocked` blocked, `exp` experimental, \
         `n/a` not-applicable.\n\n\
         | ID | Name | Category | Kind |{cols} Module |\n\
         |---|---|---|---|{}---|\n",
        matrix.version,
        features.len(),
        "---|".repeat(TABLE_COLUMNS.len())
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
        for (_, stage) in TABLE_COLUMNS {
            let _ = write!(out, " {} |", abbrev(f.status.get(stage)));
        }
        let _ = writeln!(out, " `{}` |", f.module);
    }
    out
}

/// Implements `cargo xtask spec-coverage`.
pub(crate) fn run_spec_coverage(
    root: &Path,
    format: CoverageFormat,
    output: Option<PathBuf>,
) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let report = match format {
        CoverageFormat::Text => coverage_text(&matrix),
        CoverageFormat::Markdown => {
            let idx = std::fs::read_to_string(root.join(MIRROR_INDEX_PATH))
                .map_or_else(|_| MirrorEntries::new(), |t| parse_mirror_index(&t));
            coverage_markdown(&matrix, &idx)
        }
    };
    write_report(&report, output, "spec-coverage: wrote")
}

/// Implements `cargo xtask writer-coverage`.
pub(crate) fn run_writer_coverage(
    root: &Path,
    format: CoverageFormat,
    output: Option<PathBuf>,
) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let report = match format {
        CoverageFormat::Text => writer_coverage_text(&matrix),
        CoverageFormat::Markdown => writer_coverage_markdown(&matrix),
    };
    write_report(&report, output, "writer-coverage: wrote")
}

fn writer_rows(matrix: &Matrix) -> Vec<&Feature> {
    let mut rows: Vec<&Feature> = matrix
        .feature
        .iter()
        .filter(|f| {
            f.krate == "splot-core"
                && ((f.kind == "bitstream-syntax" && f.status.write != "not-applicable")
                    || matches!(f.status.write.as_str(), "done" | "partial"))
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
    for (status, n) in count_by(&rows, |f| f.status.write.as_str()) {
        let _ = writeln!(out, "  {status}: {n}");
    }
    out
}

fn writer_coverage_markdown(matrix: &Matrix) -> String {
    let rows = writer_rows(matrix);
    let reviewed = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "# Writer coverage\n\n\
         Generated from `docs/IMPLEMENTATION-MATRIX.toml` by `cargo xtask writer-coverage \
         --format markdown --output {WRITER_COVERAGE_DOC_PATH}`. Do not edit by hand.\n\n\
         The AV2 bitstream **writer** (`splot-core::write`) surface: one row per writable \
         `splot-core` syntax feature, plus every other `splot-core` feature with a landed writer, \
         with its `write` maturity (writers in other crates, e.g. the `splot-recon` Y4M output, \
         are out of scope). The writer is the inverse of the parser — \
         `parse(write(parse(x))) == parse(x)` — byte-exact on the canonical subset and semantic \
         (round-trip on the parsed model) for the canonicalizing writers (e.g. film grain and \
         quantizer matrix, whose model is lossy versus the wire). The canonical status source is \
         [IMPLEMENTATION-MATRIX.toml](./IMPLEMENTATION-MATRIX.toml); each row's per-writer \
         round-trip details live in its matrix notes. The full per-feature ledger is generated on \
         demand with `cargo xtask feature-status --format markdown --output docs/FEATURE-STATUS.md`.\n\n\
         Matrix version {}. Last reviewed {reviewed}. {} writable feature(s).\n\n\
         `write` legend: `done` written and round-trip-proven, `partial` in progress, `todo` not \
         written yet, `pending` waiting on external proof, `blocked` blocked, `exp` experimental.\n\n\
         | Write status | Features |\n|---|---:|\n",
        matrix.version,
        rows.len()
    );
    for (status, n) in count_by(&rows, |f| f.status.write.as_str()) {
        let _ = writeln!(out, "| `{}` | {n} |", abbrev(status));
    }
    out.push_str("\n| Section | Feature | Name | Write | Module |\n|---|---|---|:-:|---|\n");
    for f in &rows {
        let section = if f.spec_sections.is_empty() {
            "—".to_owned()
        } else {
            f.spec_sections.join(", ")
        };
        let _ = writeln!(
            out,
            "| {section} | `{}` | {} | {} | `{}` |",
            f.id,
            md_escape(&f.name),
            abbrev(&f.status.write),
            f.module
        );
    }
    out
}

fn coverage_text(matrix: &Matrix) -> String {
    let reviewed = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut out = format!(
        "splot implementation coverage (matrix_version {}, last reviewed {reviewed})\n\
         {} feature(s) total.\n\nBy category:\n",
        matrix.version,
        matrix.feature.len()
    );
    for (k, n) in count_by(&matrix.feature, |f| f.category.as_str()) {
        let _ = writeln!(out, "  {k:<14} {n}");
    }
    out.push_str("\nBy kind:\n");
    for (k, n) in count_by(&matrix.feature, |f| f.kind.as_str()) {
        let _ = writeln!(out, "  {k:<20} {n}");
    }
    out.push_str("\nStage completion (rows with stage = done):\n");
    for stage in STAGE_NAMES {
        let n = matrix
            .feature
            .iter()
            .filter(|f| f.status.get(stage) == "done")
            .count();
        let _ = writeln!(out, "  {stage:<14} {n}");
    }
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
    let bp: Vec<(&str, &str, &str)> = matrix
        .feature
        .iter()
        .flat_map(|f| {
            STAGE_NAMES.iter().filter_map(move |&st| {
                let v = f.status.get(st);
                matches!(v, "blocked" | "pending").then_some((f.id.as_str(), st, v))
            })
        })
        .collect();
    let _ = writeln!(out, "\nBlocked / pending ({}):", bp.len());
    for (id, stage, status) in bp {
        let _ = writeln!(out, "  - {id}: {stage} {status}");
    }
    let mp: Vec<&str> = matrix
        .feature
        .iter()
        .filter(|f| f.proof.is_empty() && f.status.has_active_impl())
        .map(|f| f.id.as_str())
        .collect();
    let _ = writeln!(
        out,
        "\nRows that progressed but record no proof ({}):",
        mp.len()
    );
    for id in mp {
        let _ = writeln!(out, "  - {id}");
    }
    out
}

fn parse_mirror_index(text: &str) -> MirrorEntries {
    let mut entries = MirrorEntries::new();
    for line in text.lines().map(str::trim).filter(|l| l.starts_with('|')) {
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() >= 3
            && let Some(bracket) = cells[2].find("](")
            && let Some(end) = cells[2].rfind(')')
            && bracket + 2 <= end
        {
            let label = cells[0].trim_matches('`').trim();
            let section = label.strip_prefix('§').map_or(label, str::trim);
            let target = &cells[2][bracket + 2..end];
            if !section.is_empty() && !target.is_empty() {
                entries.insert(section.to_owned(), (cells[1].to_owned(), target.to_owned()));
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
    match CHAPTER_TITLES.iter().find(|(k, _)| *k == lead) {
        Some((_, title)) => format!("Chapter {lead} — {title}"),
        None => format!("Chapter {lead}"),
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
    let (mut rows, mut without_section) = (Vec::new(), Vec::new());
    for f in &matrix.feature {
        if f.spec_sections.is_empty() {
            without_section.push(f);
        }
        rows.extend(f.spec_sections.iter().map(|s| (s.as_str(), f)));
    }
    rows.sort_by(|a, b| {
        section_sort_key(a.0)
            .cmp(&section_sort_key(b.0))
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    without_section.sort_by(|a, b| a.id.cmp(&b.id));
    let reviewed = matrix.last_reviewed.as_deref().unwrap_or("unknown");
    let mut cols = String::new();
    for (l, _) in COVERAGE_COLUMNS {
        let _ = write!(cols, " {l} |");
    }
    let sep = format!("|---|---|---|{}:-:|", ":-:|".repeat(COVERAGE_COLUMNS.len()));
    let mut out = format!(
        "# Spec coverage\n\n\
         Generated from `docs/IMPLEMENTATION-MATRIX.toml` by `cargo xtask spec-coverage \
         --format markdown --output {COVERAGE_DOC_PATH}`. Do not edit by hand.\n\n\
         Matrix version {}. Last reviewed {reviewed}. {} feature(s); {} cite a spec section.\n\n\
         One row per (spec section, feature) pair, in spec order; a feature citing both a syntax \
         and a semantics section appears under both. The canonical status source is \
         [IMPLEMENTATION-MATRIX.toml](./IMPLEMENTATION-MATRIX.toml). The full per-feature ledger \
         is generated on demand with `cargo xtask feature-status --format markdown --output \
         docs/FEATURE-STATUS.md`.\n\n\
         Legend: ✅ done · 🟡 partial · ⏳ pending external proof · ⛔ blocked · 🧪 experimental \
         · — not applicable · (blank) todo. Diagnostics counts the rule IDs recorded in the \
         feature's proof; emitted validator and decoder IDs are registered in \
         [DIAGNOSTICS.md](./DIAGNOSTICS.md).\n",
        matrix.version,
        matrix.feature.len(),
        matrix.feature.len() - without_section.len()
    );
    let mut current_chapter = String::new();
    for (section, f) in rows {
        let chapter = chapter_heading(section);
        if chapter != current_chapter {
            let _ = writeln!(
                out,
                "\n## {chapter}\n\n| Section | Spec item | Feature |{cols} Diagnostics |\n{sep}"
            );
            current_chapter = chapter;
        }
        let label = if section.starts_with("Annex") {
            section.to_owned()
        } else {
            format!("§ {section}")
        };
        let sec_cell = match index.get(section) {
            Some((_, target)) => format!("[{label}](./spec/av2/1.0.0/{target})"),
            None => label,
        };
        let item = index
            .get(section)
            .map_or(f.name.as_str(), |(t, _)| t.as_str());
        let _ = write!(out, "| {sec_cell} | {} | `{}` |", md_escape(item), f.id);
        for (_, stage) in COVERAGE_COLUMNS {
            let _ = write!(out, " {} |", coverage_glyph(f.status.get(stage)));
        }
        if f.proof.diagnostics.is_empty() {
            out.push_str(" — |\n");
        } else {
            let _ = writeln!(out, " {} |", f.proof.diagnostics.len());
        }
    }
    let _ = writeln!(
        out,
        "\n## Features without a spec section\n\n\
         {} feature(s) track conformance, encoder, CLI, automation, or documentation work with \
         no single spec section; generate the full ledger with \
         `cargo xtask feature-status --format markdown --output docs/FEATURE-STATUS.md`:\n",
        without_section.len()
    );
    for f in without_section {
        let _ = writeln!(out, "- `{}` — {}", f.id, md_escape(&f.name));
    }
    out
}

/// Implements `cargo xtask check-feature-status`.
pub(crate) fn run_check_feature_status(root: &Path) -> Result<()> {
    let matrix: Matrix = load_toml(&root.join(MATRIX_PATH))?;
    let mut checker = Checker::new(root, &matrix);
    checker.intrinsic(&matrix);
    checker.scan_repo(&matrix)?;
    fail_if_nonempty(
        "error: ",
        &checker.problems,
        format_args!(
            "{} feature-status problem(s); see docs/IMPLEMENTATION-MATRIX.toml",
            checker.problems.len()
        ),
    )?;
    eprintln!(
        "check-feature-status: ok ({} feature(s))",
        matrix.feature.len()
    );
    Ok(())
}

struct Checker {
    root: PathBuf,
    known: BTreeSet<String>,
    replaced: BTreeSet<String>,
    problems: Vec<String>,
}

impl Checker {
    fn new(root: &Path, matrix: &Matrix) -> Self {
        let known = matrix.feature.iter().map(|f| f.id.clone()).collect();
        let replaced = matrix
            .feature
            .iter()
            .flat_map(|f| f.replaces.iter().cloned())
            .collect();
        Self {
            root: root.to_path_buf(),
            known,
            replaced,
            problems: Vec::new(),
        }
    }

    fn token_ok(&self, token: &str) -> bool {
        self.known.contains(token)
            || self.replaced.contains(token)
            || ALLOWLISTED_TOKENS.contains(&token)
            || self.known.iter().any(|id| is_suffixed(token, id))
    }

    fn intrinsic(&mut self, matrix: &Matrix) {
        if matrix.version != SUPPORTED_MATRIX_VERSION {
            self.problems.push(format!(
                "unsupported matrix_version {} (this tool supports {SUPPORTED_MATRIX_VERSION})",
                matrix.version
            ));
        }
        let mut seen = BTreeSet::new();
        for f in &matrix.feature {
            if !seen.insert(f.id.as_str()) {
                self.problems
                    .push(format!("duplicate feature id `{}`", f.id));
            }
            if !is_valid_feature_id(&f.id) {
                self.problems.push(format!(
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
                if !allowed.contains(&val) {
                    self.problems
                        .push(format!("{}: unknown {field} `{val}`", f.id));
                }
            }
            for (stage, val) in STAGE_NAMES.iter().zip(f.status.values()) {
                if !STATUSES.contains(&val) {
                    self.problems.push(format!(
                        "{}: stage `{stage}` has invalid status `{val}`",
                        f.id
                    ));
                }
            }
            if f.status.values()[2..].contains(&"done") && f.proof.is_empty() {
                self.problems.push(format!(
                    "{}: a code stage is `done` but [feature.proof] is empty \
                     (record a test/command/fixture/diagnostic)",
                    f.id
                ));
            }
        }
    }

    fn scan_repo(&mut self, matrix: &Matrix) -> Result<()> {
        for f in &matrix.feature {
            if f.status.has_active_impl() && !self.root.join(&f.module).exists() {
                self.problems.push(format!(
                    "{}: module `{}` does not exist but an implementation stage is active",
                    f.id, f.module
                ));
            }
        }
        let needle = ["TODO", "(spec"].concat();
        for path in collect_files(&self.root, &["rs", "md", "toml", "yml", "yaml"])? {
            let text = read_text(&path)?;
            let disp = display_path(&self.root, &path);
            let mut reported = BTreeSet::new();
            for token in extract_candidate_tokens(&text) {
                if !self.token_ok(&token) && reported.insert(token.clone()) {
                    self.problems.push(format!(
                        "{disp}: unknown feature-id token `{token}`; add a row to {MATRIX_PATH}, \
                         fix the id, or allowlist it in xtask"
                    ));
                }
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let mut from = 0;
            while let Some(rel) = text[from..].find(&needle) {
                let (marker, after) = (from + rel, from + rel + needle.len());
                let line = text[..marker].bytes().filter(|&b| b == b'\n').count() + 1;
                let rest = text[after..].lines().next().unwrap_or("");
                if let Some(rem) = rest.strip_prefix(':') {
                    let id: String = rem
                        .trim_start()
                        .chars()
                        .take_while(|c| u8::try_from(*c).is_ok_and(is_token_byte))
                        .collect();
                    if id.is_empty() {
                        self.problems.push(format!(
                            "{disp}:{line}: spec TODO has no feature id (use the matrix id)"
                        ));
                    } else if !self.token_ok(&id) {
                        self.problems.push(format!(
                            "{disp}:{line}: unknown feature id `{id}` in spec TODO; add a row to \
                             {MATRIX_PATH} or fix the id"
                        ));
                    }
                } else {
                    self.problems.push(format!(
                        "{disp}:{line}: bare spec TODO without a feature id (use the matrix id)"
                    ));
                }
                from = after;
            }
        }
        let val_dir = self.root.join("crates/splot-validate/src");
        if val_dir.exists() {
            for path in collect_files(&val_dir, &["rs"])? {
                let disp = display_path(&self.root, &path);
                for lit in extract_rust_strings(&read_text(&path)?, false) {
                    if is_diagnostic_id(&lit)
                        && !DIAGNOSTIC_PREFIXES.iter().any(|p| lit.starts_with(p))
                        && !self.known.contains(&lit)
                    {
                        self.problems.push(format!(
                            "{disp}: diagnostic rule id `{lit}` uses an undocumented prefix (allowed: {})",
                            DIAGNOSTIC_PREFIXES.join(", ")
                        ));
                    }
                }
            }
        }
        Ok(())
    }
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
        let trimmed = text[start..i].trim_matches(['.', '-']);
        if trimmed.contains('-')
            && trimmed
                .split('-')
                .next()
                .is_some_and(|p| FEATURE_ID_PREFIXES.contains(&p))
            && is_valid_feature_id(trimmed)
        {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Returns `true` if `s` looks like a validator diagnostic rule id (`kebab/kebab` or `kebab-id`).
pub(crate) fn is_diagnostic_id(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'/')
        && (s.contains('-') || s.contains('/'))
        && !s.starts_with(['-', '/'])
        && !s.ends_with(['-', '/'])
        && !s.split(['/', '-']).any(str::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
matrix_version = 1
last_reviewed = "2026-06-06"
[[feature]]
id = "AV2-5.2.2-OBU-HEADER"
name = "OBU header syntax"
category = "normative"
kind = "bitstream-syntax"
spec_sections = ["5.2.2"]
sources = []
crate = "splot-core"
module = "crates/splot-core/src/obu.rs"
change_id = ""
owner = "core"
risk = "high"
notes = "ok"
[feature.status]
mapped = "done"
types = "done"
parse = "done"
validate = "partial"
write = "todo"
encode = "not-applicable"
decode_check = "done"
tests = "done"
avm_diff = "pending"
perf = "not-applicable"
[feature.proof]
tests = ["crates/splot-core/src/obu.rs::tests"]
commands = ["cargo test -p splot-core obu"]
fixtures = []
diagnostics = []
"#;
    const SAMPLE_INDEX: &str = "\
| Section | Title | File | Page |
|---|---|---|---|
| `§ 5.2.2` | OBU header syntax | [05-syntax-structures.md](05-syntax-structures.md#s-5-2-2) | 53 |
| `Annex B` | Length delimited bitstream format | [annex-b.md](annex-b.md#s-annex-b) | 1112 |
";

    fn intrinsic_problems(text: &str) -> Vec<String> {
        let matrix: Matrix = toml::from_str(text).expect("sample parses");
        let mut checker = Checker::new(Path::new("."), &matrix);
        checker.intrinsic(&matrix);
        checker.problems
    }

    #[test]
    fn intrinsic_validation_and_ids() {
        assert!(intrinsic_problems(SAMPLE).is_empty());
        let dup = format!("{SAMPLE}{}", SAMPLE.trim_start_matches(|c| c != '['));
        assert!(
            intrinsic_problems(&dup)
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
        ] {
            let probs = intrinsic_problems(&SAMPLE.replace(old, new));
            assert!(probs.iter().any(|p| p.contains(needle)), "{probs:?}");
        }
        let no_proof = SAMPLE
            .replace(
                r#"tests = ["crates/splot-core/src/obu.rs::tests"]"#,
                "tests = []",
            )
            .replace(
                r#"commands = ["cargo test -p splot-core obu"]"#,
                "commands = []",
            );
        assert!(
            intrinsic_problems(&no_proof)
                .iter()
                .any(|p| p.contains("[feature.proof] is empty"))
        );
        for id in [
            "AV2-5.2.2-OBU-HEADER",
            "AV2-B-ANNEXB-OBU-ENVELOPE",
            "ENC-Y4M-INPUT",
            "XTASK-FEATURE-STATUS",
        ] {
            assert!(is_valid_feature_id(id));
        }
        for bad in ["AV2", "AV2-", "av2-lower", "4.11.6"] {
            assert!(!is_valid_feature_id(bad));
        }
        let text = "See AV2-5.2.2-OBU-HEADER. AV2-specific and AV2-permitted. AV2-5.2.2-OBU-HEADER.MISSING-BYTE.";
        let tokens = extract_candidate_tokens(text);
        assert!(tokens.contains(&"AV2-5.2.2-OBU-HEADER".to_owned()));
        assert!(tokens.contains(&"AV2-5.2.2-OBU-HEADER.MISSING-BYTE".to_owned()));
        assert!(
            !tokens
                .iter()
                .any(|t| t.contains("specific") || t.contains("permitted"))
        );
        assert!(is_suffixed(
            "AV2-5.2.2-OBU-HEADER.MISSING-BYTE",
            "AV2-5.2.2-OBU-HEADER"
        ));
        assert!(!is_suffixed(
            &format!("{}-X", "AV2-5.2.2-OBU-HEADER"),
            "AV2-5.2.2-OBU-HEADER"
        ));
        assert!(!is_suffixed("AV2-5.2.2-OBU-HEADER", "AV2-5.2.2-OBU-HEADER"));
        for ok in [
            "obu-header/global-xlayer-required",
            "bitstream/parse-error",
            "parse-error",
        ] {
            assert!(is_diagnostic_id(ok));
        }
        for bad in [
            "6.2.2",
            "a message with spaces",
            "NoSlashHere",
            "plain",
            "-leading",
        ] {
            assert!(!is_diagnostic_id(bad));
        }
        let literals = extract_rust_strings(
            r#"let a = "obu-header/ok"; let b = "say \"hi\" then frame/sneaky";"#,
            false,
        );
        assert!(literals.iter().any(|s| s == "obu-header/ok"));
        assert_eq!(literals.iter().filter(|s| s.contains("say")).count(), 1);
        assert!(!literals.iter().any(|s| s == "frame/sneaky"));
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
        assert!(STATUSES.iter().all(|s| coverage_glyph(s) != "?") && coverage_glyph("x") == "?");
        let index = parse_mirror_index(SAMPLE_INDEX);
        assert_eq!(index.len(), 2);
        assert_eq!(index["5.2.2"].1, "05-syntax-structures.md#s-5-2-2");
        assert_eq!(index["Annex B"].1, "annex-b.md#s-annex-b");
        let malformed = "| `§ 1.1` | bad | )text( | 1 |\n| `§ 1.2` | bad | [x](no-close | 1 |\n\
                         | `§ 1.3` | bad | ) [x]( | 1 |\n| `§ 1.4` | ok (really) | [a (b).md](a-b.md#s-1-4) | 1 |\n";
        let m_idx = parse_mirror_index(malformed);
        assert_eq!(m_idx.len(), 1);
        assert_eq!(
            m_idx["1.4"],
            ("ok (really)".to_owned(), "a-b.md#s-1-4".to_owned())
        );

        let matrix: Matrix = toml::from_str(SAMPLE).unwrap();
        let all: Vec<&Feature> = matrix.feature.iter().collect();
        let md = render_markdown(&matrix, &all);
        assert!(md.contains("| ID | Name | Category | Kind | Mapped | Types | Parse | Validate | Write | Encode | DecChk | Tests | AVM | Module |"));
        assert!(md.contains("`AV2-5.2.2-OBU-HEADER`") && md.contains(" done "));
        assert_eq!(md, render_markdown(&matrix, &all));
        let w = writer_coverage_markdown(&matrix);
        assert!(w.contains("# Writer coverage") && w.contains("Do not edit by hand"));
        assert!(w.contains("| 5.2.2 | `AV2-5.2.2-OBU-HEADER` | OBU header syntax | todo | `crates/splot-core/src/obu.rs` |"));
        assert!(w.contains("| Write status | Features |") && w.contains("| `todo` | 1 |"));
        assert_eq!(w, writer_coverage_markdown(&matrix));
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
        assert!(cov.contains("## Chapter 5 — Syntax structures"));
        assert!(cov.contains("| [§ 5.2.2](./spec/av2/1.0.0/05-syntax-structures.md#s-5-2-2) | OBU header syntax | `AV2-5.2.2-OBU-HEADER` | ✅ | ✅ | 🟡 | ✅ | — |"));
        assert!(
            cov.contains("## Features without a spec section")
                && cov.contains("- `CONF-FUZZ-NO-PANIC`")
        );
        assert_eq!(cov, coverage_markdown(&both, &index));
        assert!(
            coverage_markdown(&matrix, &MirrorEntries::new())
                .contains("| § 5.2.2 | OBU header syntax |")
        );
    }
}
