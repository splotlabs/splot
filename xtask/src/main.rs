// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Project automation for the splot workspace. Run via `cargo xtask <command>`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{Parser, Subcommand};

mod ai_slop;
mod bd_rate;
mod binary_size;
mod comment_density;
mod concurrency_policy;
mod conformance;
mod decoder_fixtures;
mod decoder_support;
mod diagnostic_registry;
mod doc_budget;
mod dupehound;
mod encode_perf;
mod explain_registry;
mod feature_status;
mod fixtures;
mod gen_tables;
mod perf;
mod release_inputs;
mod seed_fuzz_corpus;
mod simd_policy;
mod source_lines;
mod util;
mod zero_copy;

use util::{
    cargo_bin, collect_crate_manifest_info, collect_files, ensure_dir, fail_if_nonempty, has_word,
    load_toml, os_args, read_bytes, read_text, rel_slash_path, run_git, run_status, sha256_hex,
    target_profile_dir, tool_available, tool_ok,
};

const SPDX_LINE: &str = "// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0";
const SPDX_COPYRIGHT_PREFIX: &str = "// SPDX-FileCopyrightText: ";
const SPLOT_VALIDATE_COVERAGE_IGNORE_REGEX: &str =
    r"crates/splot-(core|parallel|recon|decode|encode|cli|capi)/|(^|/)xtask/|(^|/)fuzz/";
const SPEC_MIRRORS: &[(&str, &str, &str)] = &[(
    "docs/spec/av2/1.0.0",
    "e9916f091e4e83446aad6b4601641c5b292e569c144c4163b26a4497573b533f",
    "d56cf5c10d24c03c3de675ccc78c42e1d56482726631e7ade71e768638a57273",
)];
const SPEC_MIRROR_ATTACHMENTS: &[(&str, &str, &str)] = &[(
    "docs/spec/av2/1.0.0",
    "attachments/all_tables.h",
    "c3837e1c3b333e9ed51885c642562b519e3c3ed2ab385557d296c30a29c04ca1",
)];
const CONVENTIONAL_TYPES: &str = "build chore ci docs feat fix perf refactor revert style test";
const CONVENTIONAL_HINT: &str = "expected: <type>[optional scope][!]: <description>; allowed types: build chore ci docs feat fix perf refactor revert style test";
const INTERNAL_DEP_RULES: &[(&str, &str)] = &[
    ("splot-core", "splot-tables"),
    ("splot-parallel", ""),
    ("splot-tables", ""),
    ("splot-recon", "splot-core splot-tables"),
    ("splot-decode", "splot-core splot-recon splot-parallel"),
    ("splot-parser", "splot-core"),
    ("splot-validate", "splot-core splot-parser"),
    (
        "splot-encode",
        "splot-core splot-parallel splot-recon splot-decode",
    ),
    (
        "splot-cli",
        "splot-core splot-parser splot-decode splot-validate splot-encode splot-parallel",
    ),
    ("splot-capi", "splot-core splot-decode"),
    ("xtask", ""),
];

#[derive(Parser, Debug)]
#[command(name = "xtask", about = "splot project automation")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum CiGroup {
    Checks,
    Tests,
}

#[derive(clap::Args, Debug)]
struct CheckFlag {
    #[arg(long)]
    check: bool,
}

#[derive(Subcommand, Debug)]
enum Task {
    /// Run the local acceptance pipeline (fmt, clippy, build, test, repo checks).
    Ci {
        #[arg(long)]
        fast: bool,
        #[arg(long, conflicts_with = "fast")]
        only: Option<CiGroup>,
        #[arg(long, value_name = "PACKAGE")]
        exclude_tests: Vec<String>,
    },
    /// Verify commit subjects follow Conventional Commits.
    CheckConventionalCommits {
        #[arg(value_name = "REV_RANGE")]
        rev_range: Option<String>,
    },
    /// Verify a PR title follows Conventional Commits.
    CheckConventionalTitle {
        #[arg(value_name = "TITLE")]
        title: String,
    },
    /// Generate the manifest of shipped build inputs.
    ReleaseInputs(CheckFlag),
    /// Verify every tracked `.rs` file starts with the SPDX license header.
    CheckLicenseHeaders,
    /// Verify Rust source files stay within file, per-crate LOC, and structural anti-slop budgets.
    CheckSourceLines {
        #[arg(long, value_name = "REV")]
        base: Option<String>,
    },
    /// Verify implementation comments stay within the repository comment budget.
    CheckCommentDensity,
    /// Verify tracked source comments carry no banned AI-slop phrase.
    CheckAiSlop,
    /// Verify member crates honor the one-way dependency direction.
    CheckDependencyDirection,
    /// Verify the workspace honors the concurrency policy.
    CheckConcurrencyPolicy,
    /// Verify the workspace honors the zero-copy media-buffer policy.
    CheckZeroCopyPolicy,
    /// Verify decoder crates perform SIMD runtime detection at startup only.
    CheckSimdPolicy,
    /// Verify the committed AV2 spec mirror matches its CHECKSUMS and provenance.
    CheckSpecMirror,
    /// Verify diagnostic registry docs list exactly the emitted diagnostic rule ids.
    CheckDiagnosticRegistry,
    /// Verify fuzz_targets/*.rs matches fuzz/Cargo.toml.
    CheckFuzzTargets,
    /// Seed `fuzz/corpus/<target>/` from fixtures and conformance vectors.
    SeedFuzzCorpus,
    /// Verify tests/fixtures hashes + metadata against MANIFEST.toml.
    CheckFixtures,
    /// Verify duplicate-code stays within tools/dupehound/budget.toml.
    CheckDuplication,
    /// Verify committed manual markdown stays within the documentation budget.
    CheckDocBudget,
    /// Render the implementation matrix (docs/IMPLEMENTATION-MATRIX.toml).
    FeatureStatus(feature_status::StatusOptions),
    /// Validate the implementation matrix and fail on drift.
    CheckFeatureStatus,
    /// Summarize implementation coverage from the matrix.
    SpecCoverage(feature_status::CoverageOptions),
    /// Render the writer coverage matrix.
    WriterCoverage(feature_status::CoverageOptions),
    /// Render the decoder support matrix.
    DecoderSupport(decoder_support::SupportOptions),
    /// Verify the generated decoder support status render is up to date.
    CheckDecoderSupport,
    /// Decoder-output oracle harness over the committed corpus.
    DecoderFixtures {
        #[command(subcommand)]
        cmd: DecoderFixturesCmd,
    },
    /// Generate AV2 § 9 tables into `crates/splot-core/src/tables/`.
    GenTables(CheckFlag),
    /// Generate `splot explain` diagnostic registry from docs/DIAGNOSTICS.md.
    GenExplain(CheckFlag),
    /// Validate the committed conformance corpus against its manifest.
    Conformance,
    /// Generate a local HTML coverage report (requires `cargo-llvm-cov`).
    Coverage,
    /// Decode instruction-count (DynamoRIO) gate.
    Perf(perf::PerfOptions),
    /// Encoder speed harness over synthetic clips.
    EncodePerf(encode_perf::EncodePerfOptions),
    /// Local luma BD-rate of release `splot` against `avmenc` or `--baseline`.
    BdRate(bd_rate::BdRateOptions),
    /// Run a short local fuzz smoke session against every fuzz target.
    Fuzz {
        #[arg(long, value_name = "SECS")]
        time: Option<u64>,
    },
    /// Run the networked cargo-deny advisory check.
    Audit,
    /// Build and check release binary sizes.
    CheckBinarySize {
        #[arg(long)]
        artifact: Option<binary_size::Artifact>,
    },
}

#[derive(Subcommand, Debug)]
enum DecoderFixturesCmd {
    Verify,
    Coverage,
}

fn main() -> Result<()> {
    let task = Cli::parse().command;
    match task {
        Task::Ci {
            fast,
            only,
            exclude_tests,
        } => return run_ci(fast, only, &exclude_tests),
        Task::CheckConventionalTitle { title } => return check_conventional_title(&title),
        Task::Coverage => return run_coverage(),
        Task::Fuzz { time } => return run_fuzz(time),
        Task::Audit => {
            return run_if_present(
                "cargo-deny",
                "--all-features check advisories",
                "`brew install cargo-deny` or `cargo install cargo-deny`",
            );
        }
        _ => {}
    }
    let root = workspace_root()?;
    match task {
        Task::CheckConventionalCommits { rev_range } => {
            check_conventional_commits(&root, rev_range.as_deref())
        }
        Task::ReleaseInputs(f) => release_inputs::run(&root, f.check),
        Task::CheckLicenseHeaders => check_license_headers(&root),
        Task::CheckSourceLines { base } => source_lines::check_source_lines(&root, base.as_deref()),
        Task::CheckCommentDensity => comment_density::check_comment_density(&root),
        Task::CheckAiSlop => ai_slop::check_ai_slop(&root),
        Task::CheckDependencyDirection => check_dependency_direction(&root),
        Task::CheckConcurrencyPolicy => concurrency_policy::check_concurrency_policy(&root),
        Task::CheckZeroCopyPolicy => zero_copy::check_zero_copy_policy(&root),
        Task::CheckSimdPolicy => simd_policy::check_simd_policy(&root),
        Task::CheckSpecMirror => check_spec_mirror(&root),
        Task::CheckDiagnosticRegistry => diagnostic_registry::check_diagnostic_registry(&root),
        Task::CheckFuzzTargets => check_fuzz_targets(&root),
        Task::SeedFuzzCorpus => seed_fuzz_corpus::run_seed_fuzz_corpus(&root),
        Task::CheckFixtures => fixtures::check_fixtures(&root),
        Task::CheckDuplication => dupehound::check_duplication(&root),
        Task::CheckDocBudget => doc_budget::check_doc_budget(&root),
        Task::FeatureStatus(opts) => feature_status::run_feature_status(&root, &opts),
        Task::CheckFeatureStatus => feature_status::run_check_feature_status(&root),
        Task::SpecCoverage(opts) => feature_status::run_coverage(&root, &opts, false),
        Task::WriterCoverage(opts) => feature_status::run_coverage(&root, &opts, true),
        Task::DecoderSupport(opts) => decoder_support::run_decoder_support(&root, &opts),
        Task::CheckDecoderSupport => decoder_support::run_check_decoder_support(&root),
        Task::DecoderFixtures { cmd } => match cmd {
            DecoderFixturesCmd::Verify => decoder_fixtures::run_verify(&root),
            DecoderFixturesCmd::Coverage => decoder_fixtures::run_coverage(&root),
        },
        Task::GenTables(f) => gen_tables::run_gen_tables(&root, f.check),
        Task::GenExplain(f) => explain_registry::run_gen_explain(&root, f.check),
        Task::Conformance => conformance::run_conformance(&root),
        Task::Perf(opts) => perf::run_perf(&root, &opts),
        Task::EncodePerf(opts) => encode_perf::run_encode_perf(&root, &opts),
        Task::BdRate(opts) => bd_rate::run_bd_rate(&root, &opts),
        Task::CheckBinarySize { artifact } => binary_size::check_binary_size(&root, artifact),
        Task::Ci { .. }
        | Task::CheckConventionalTitle { .. }
        | Task::Coverage
        | Task::Fuzz { .. }
        | Task::Audit => Ok(()),
    }
}

fn run_ci(fast: bool, only: Option<CiGroup>, exclude_tests: &[String]) -> Result<()> {
    if only != Some(CiGroup::Tests) {
        run_checks(fast, exclude_tests)?;
    }
    if !fast && only != Some(CiGroup::Checks) {
        let ex: Vec<_> = exclude_tests
            .iter()
            .flat_map(|p| ["--exclude", p.as_str()])
            .collect();
        run_cargo(
            &[
                &["test", "--workspace", "--all-targets", "--locked"][..],
                &ex,
            ]
            .concat(),
        )?;
        run_cargo(&[&["test", "--doc", "--workspace", "--locked"][..], &ex].concat())?;
        check_capi_example(&workspace_root()?, &ex)?;
    }
    eprintln!("ci: selected checks passed");
    Ok(())
}

fn run_checks(fast: bool, exclude_tests: &[String]) -> Result<()> {
    for args in [
        "fmt --all -- --check",
        "clippy --workspace --all-targets --all-features --locked -- -D warnings",
        "clippy --locked -p splot-decode --all-targets -- -D warnings",
    ] {
        run_cargo_str(args)?;
    }
    if !fast {
        if !exclude_tests.iter().any(|p| p == "splot-decode") {
            let args: Vec<String> = "test --locked -p splot-decode --features block-evidence --test block_evidence --test block_chroma_prediction_evidence --test block_transform_evidence"
                .split_whitespace()
                .map(str::to_owned)
                .chain(["splot-core", "splot-parallel", "splot-recon", "splot-decode"].into_iter().flat_map(|pkg| {
                    ["--config".to_owned(), format!("profile.dev.package.{pkg}.opt-level=0")]
                }))
                .collect();
            run_status(cargo_bin(), &[], &args)?;
        }
        run_status(
            cargo_bin(),
            &[("RUSTDOCFLAGS", "-D warnings")],
            ["doc", "--workspace", "--no-deps", "--locked"],
        )?;
        for (bin, args, hint) in [
            (
                "typos",
                "",
                "`brew install typos-cli` or `cargo install typos-cli`",
            ),
            (
                "cargo-machete",
                "--with-metadata",
                "`cargo install cargo-machete`",
            ),
            (
                "cargo-deny",
                "--all-features check bans licenses sources",
                "`brew install cargo-deny` or `cargo install cargo-deny`",
            ),
        ] {
            run_if_present(bin, args, hint)?;
        }
    }
    let root = workspace_root()?;
    let checks: &[fn(&Path) -> Result<()>] = &[
        |r| release_inputs::run(r, true),
        check_license_headers,
        |r| source_lines::check_source_lines(r, None),
        comment_density::check_comment_density,
        ai_slop::check_ai_slop,
        check_dependency_direction,
        concurrency_policy::check_concurrency_policy,
        zero_copy::check_zero_copy_policy,
        simd_policy::check_simd_policy,
        check_spec_mirror,
        check_fuzz_targets,
        |r| gen_tables::run_gen_tables(r, true),
        |r| explain_registry::run_gen_explain(r, true),
        feature_status::run_check_feature_status,
        decoder_support::run_check_decoder_support,
        decoder_fixtures::run_verify,
        diagnostic_registry::check_diagnostic_registry,
        fixtures::check_fixtures,
        dupehound::check_duplication,
        doc_budget::check_doc_budget,
    ];
    for check in checks {
        check(&root)?;
    }
    Ok(())
}

fn check_capi_example(root: &Path, exclude: &[&str]) -> Result<()> {
    run_cargo(
        &[
            &["build", "--workspace", "--lib", "--tests", "--locked"][..],
            exclude,
        ]
        .concat(),
    )?;
    let scratch = std::env::temp_dir().join(format!("splot-capi-{}", std::process::id()));
    ensure_dir(&scratch)?;
    let (prog, out) = (scratch.join("decode"), scratch.join("decoded.raw"));
    let (cd, vec) = (
        root.join("crates/splot-capi"),
        root.join("tests/conformance/vectors/valid/syn-flat-intra-64x64-minimal"),
    );
    let tgt = target_profile_dir(root, "debug");
    let rpath = format!("-Wl,-rpath,{}", tgt.display());
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    run_status(
        cc,
        &[],
        os_args(
            &["-std=c11", "-Wall", "-Wextra", "-Werror"],
            &[
                cd.join("examples/decode.c").as_os_str(),
                OsStr::new("-I"),
                cd.join("include").as_os_str(),
                OsStr::new("-L"),
                tgt.as_os_str(),
                OsStr::new("-lsplot_capi"),
                OsStr::new(&rpath),
                OsStr::new("-o"),
                prog.as_os_str(),
            ],
        ),
    )?;
    run_status(&prog, &[], &[vec.with_extension("ivf"), out.clone()])?;
    let ok = read_bytes(&out)? == read_bytes(&vec.with_extension("raw"))?;
    std::fs::remove_dir_all(&scratch)?;
    if !ok {
        bail!("check-capi-example: the C example's output differs from the AVM raw output");
    }
    eprintln!("check-capi-example: ok");
    Ok(())
}

fn run_cargo(args: &[&str]) -> Result<()> {
    run_status(cargo_bin(), &[], args)
}
fn run_cargo_str(args: &str) -> Result<()> {
    run_cargo(&args.split_whitespace().collect::<Vec<_>>())
}
fn run_if_present(bin: &str, args: &str, hint: &str) -> Result<()> {
    if tool_available(bin) {
        return run_status(bin, &[], args.split_whitespace());
    }
    eprintln!("ci: `{bin}` not installed; skipping `{bin} {args}`.\n     install: {hint}");
    Ok(())
}

fn run_coverage() -> Result<()> {
    if !tool_ok("cargo-llvm-cov", &["llvm-cov", "--version"]) {
        eprintln!("coverage: `cargo-llvm-cov` not installed; skipping.");
        return Ok(());
    }
    run_cargo_str("llvm-cov --workspace --exclude splot-encode --all-features --locked --html")?;
    run_cargo(&[
        "llvm-cov",
        "report",
        "--fail-under-lines",
        "90",
        "--ignore-filename-regex",
        SPLOT_VALIDATE_COVERAGE_IGNORE_REGEX,
    ])
}

fn run_fuzz(time: Option<u64>) -> Result<()> {
    if !tool_available("cargo-fuzz")
        || !tool_ok("rustup", &["run", "nightly", "rustc", "--version"])
    {
        eprintln!("fuzz: requires a nightly toolchain and cargo-fuzz; skipping.");
        return Ok(());
    }
    let targets = fuzz_targets(&workspace_root()?)?;
    if targets.is_empty() {
        bail!("fuzz: no targets found under fuzz/fuzz_targets/");
    }
    let max_time = format!("-max_total_time={}", time.unwrap_or(30));
    for target in &targets {
        run_status(
            "cargo",
            &[],
            [
                "+nightly",
                "fuzz",
                "run",
                target,
                "--",
                &max_time,
                "-timeout=10",
                "-rss_limit_mb=2048",
            ],
        )?;
    }
    Ok(())
}

pub(crate) fn fuzz_targets(root: &Path) -> Result<Vec<String>> {
    let dir = root.join("fuzz/fuzz_targets");
    let mut targets: Vec<String> = std::fs::read_dir(&dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?
        .into_iter()
        .filter_map(|e| {
            let p = e.path();
            (p.extension().and_then(OsStr::to_str) == Some("rs"))
                .then(|| p.file_stem()?.to_str().map(str::to_owned))
                .flatten()
        })
        .collect();
    targets.sort();
    let manifest: toml::Value = load_toml(&root.join("fuzz/Cargo.toml"))?;
    let mut registered: Vec<String> = manifest
        .get("bin")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|b| {
            b.get("name")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    registered.sort();
    if targets != registered {
        bail!(
            "fuzz target drift: fuzz/fuzz_targets/*.rs has [{}] but fuzz/Cargo.toml [[bin]] entries are [{}]",
            targets.join(", "),
            registered.join(", ")
        );
    }
    Ok(targets)
}

fn check_fuzz_targets(root: &Path) -> Result<()> {
    eprintln!(
        "check-fuzz-targets: ok ({} target(s))",
        fuzz_targets(root)?.len()
    );
    Ok(())
}

fn check_conventional_commits(root: &Path, rev_range: Option<&str>) -> Result<()> {
    let (commits, raw_count) = git_commit_subjects(root, rev_range)?;
    if raw_count == 0 {
        bail!(
            "check-conventional-commits: no commits found for `{}`",
            rev_range.unwrap_or("HEAD")
        );
    }
    if commits.is_empty() {
        eprintln!("check-conventional-commits: ok (only merge commit(s) in range)");
        return Ok(());
    }
    let bad: Vec<_> = commits
        .iter()
        .filter(|(_, s)| !is_conventional_commit_subject(s))
        .collect();
    if bad.is_empty() {
        eprintln!(
            "check-conventional-commits: ok ({} commit(s))",
            commits.len()
        );
        return Ok(());
    }
    for (sha, subj) in &bad {
        eprintln!(
            "non-conventional commit {}: {subj}",
            sha.get(..7).unwrap_or(sha)
        );
    }
    eprintln!("{CONVENTIONAL_HINT}");
    bail!("{} commit(s) do not use Conventional Commits", bad.len())
}

fn check_conventional_title(title: &str) -> Result<()> {
    if is_conventional_commit_subject(title) {
        eprintln!("check-conventional-title: ok");
        return Ok(());
    }
    eprintln!("non-conventional PR title: {title}\n{CONVENTIONAL_HINT}");
    bail!("PR title does not use Conventional Commits")
}

fn git_commit_subjects(
    root: &Path,
    rev_range: Option<&str>,
) -> Result<(Vec<(String, String)>, usize)> {
    if let Some(range) = rev_range {
        if range.trim().is_empty() {
            bail!("revision range must not be empty");
        }
        if range.starts_with('-') {
            bail!("revision range must not start with `-`");
        }
    }
    let args = rev_range.map_or_else(
        || vec!["log", "-1", "--format=%H%x09%P%x09%s"],
        |range| vec!["log", "--format=%H%x09%P%x09%s", range],
    );
    parse_commit_subjects(&run_git(root, &args)?)
}

fn parse_commit_subjects(output: &str) -> Result<(Vec<(String, String)>, usize)> {
    let (mut commits, mut raw_count) = (Vec::new(), 0);
    for line in output.lines().filter(|l| !l.is_empty()) {
        let (sha, rest) = line
            .split_once('\t')
            .with_context(|| format!("git log missing tab: {line}"))?;
        let (parents, subject) = rest
            .split_once('\t')
            .with_context(|| format!("git log missing parents: {line}"))?;
        raw_count += 1;
        if !(parents.split_whitespace().count() >= 2 && subject.starts_with("Merge ")) {
            commits.push((sha.to_owned(), subject.to_owned()));
        }
    }
    Ok((commits, raw_count))
}

fn is_conventional_commit_subject(subject: &str) -> bool {
    let Some((prefix, desc)) = subject.split_once(": ") else {
        return false;
    };
    if desc.trim().is_empty() {
        return false;
    }
    let ts = prefix.strip_suffix('!').unwrap_or(prefix);
    let (ty, scope) = match ts.split_once('(') {
        Some((t, r)) => match r.strip_suffix(')') {
            Some(sc) if !t.is_empty() && !sc.is_empty() && !sc.contains(['(', ')']) => {
                (t, Some(sc))
            }
            _ => return false,
        },
        None if !ts.is_empty() && !ts.contains(')') => (ts, None),
        None => return false,
    };
    has_word(CONVENTIONAL_TYPES, ty)
        && scope.is_none_or(|s| {
            s.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '/' | '.')
            })
        })
}

pub(crate) fn workspace_root() -> Result<PathBuf> {
    let dir = std::env::var("CARGO_MANIFEST_DIR").context("CARGO_MANIFEST_DIR is not set")?;
    Path::new(&dir)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("xtask manifest has no parent"))
}

fn check_license_headers(root: &Path) -> Result<()> {
    let mut offenders = Vec::new();
    for path in collect_files(root, &["rs"])? {
        let text = read_text(&path)?;
        let mut lines = text.lines().map(str::trim_end);
        if lines.next() != Some(SPDX_LINE)
            || !lines
                .next()
                .is_some_and(|l| l.starts_with(SPDX_COPYRIGHT_PREFIX))
        {
            offenders.push(path.display().to_string());
        }
    }
    fail_if_nonempty(
        "missing SPDX header: ",
        &offenders,
        format_args!("{} file(s) missing SPDX header", offenders.len()),
    )?;
    eprintln!("check-license-headers: ok");
    Ok(())
}

fn check_spec_mirror(root: &Path) -> Result<()> {
    for &(rel, pdf_sha, sum_sha) in SPEC_MIRRORS {
        verify_spec_mirror_dir(&root.join(rel), rel, pdf_sha, sum_sha)?;
    }
    for &(rel, att, sha) in SPEC_MIRROR_ATTACHMENTS {
        verify_spec_mirror_attachment(&root.join(rel), rel, att, sha)?;
    }
    eprintln!("check-spec-mirror: ok");
    Ok(())
}

fn verify_spec_mirror_attachment(
    dir: &Path,
    rel_dir: &str,
    rel_att: &str,
    pinned: &str,
) -> Result<()> {
    let mut problems = Vec::new();
    let got = sha256_hex(&read_bytes(&dir.join(rel_att))?);
    if got != pinned {
        problems.push(format!(
            "attachment {rel_att} sha256 {got:?} != pinned {pinned:?}"
        ));
    }
    let table: toml::Table = load_toml(&dir.join("provenance.toml"))?;
    let recorded = table
        .get("attachments")
        .and_then(toml::Value::as_table)
        .and_then(|atts| {
            atts.values().find_map(|e| {
                let e = e.as_table()?;
                (e.get("path").and_then(toml::Value::as_str) == Some(rel_att))
                    .then(|| e.get("sha256").and_then(toml::Value::as_str))
                    .flatten()
            })
        });
    match recorded {
        None => problems.push(format!(
            "provenance.toml missing [attachments] path = \"{rel_att}\""
        )),
        Some(sha) if sha != pinned => problems.push(format!(
            "provenance.toml sha256 {sha:?} != pinned {pinned:?}"
        )),
        Some(_) => {}
    }
    fail_if_nonempty(
        &format!("spec mirror {rel_dir}: "),
        &problems,
        format_args!(
            "spec mirror {rel_dir} attachment {rel_att} failed ({} problem(s))",
            problems.len()
        ),
    )
}

fn verify_spec_mirror_dir(
    dir: &Path,
    rel_dir: &str,
    pinned_pdf: &str,
    pinned_sum: &str,
) -> Result<()> {
    if !dir.is_dir() {
        bail!(
            "spec mirror {rel_dir} is missing (expected {})",
            dir.display()
        );
    }
    let sum_path = dir.join("CHECKSUMS");
    let manifest = read_text(&sum_path)?;
    let mut expected = HashMap::new();
    for (i, line) in manifest
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let Some((h, r)) = line.split_once("  ").map(|(a, b)| (a.trim(), b.trim())) else {
            bail!("{}: malformed line {}", sum_path.display(), i + 1);
        };
        if h.len() != 64 || r.is_empty() {
            bail!("{}: malformed line {}", sum_path.display(), i + 1);
        }
        expected.insert(r.to_owned(), h.to_owned());
    }
    let (mut problems, mut seen) = (Vec::new(), HashSet::new());
    for path in collect_files(dir, &[])? {
        let rel = rel_slash_path(dir, &path);
        if rel == "CHECKSUMS" {
            continue;
        }
        seen.insert(rel.clone());
        let got = sha256_hex(&read_bytes(&path)?);
        match expected.get(&rel) {
            None => problems.push(format!("not listed in CHECKSUMS: {rel}")),
            Some(want) if *want != got => problems.push(format!("checksum mismatch: {rel}")),
            Some(_) => {}
        }
    }
    for rel in expected.keys().filter(|r| !seen.contains(*r)) {
        problems.push(format!("listed in CHECKSUMS but missing on disk: {rel}"));
    }
    let m_sha = sha256_hex(manifest.as_bytes());
    if m_sha != pinned_sum {
        problems.push(format!(
            "CHECKSUMS sha256 {m_sha:?} != pinned {pinned_sum:?}"
        ));
    }
    let table: toml::Table = load_toml(&dir.join("provenance.toml"))?;
    let pdf_sha = table
        .get("pdf_sha256")
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    if pdf_sha != pinned_pdf {
        problems.push(format!(
            "provenance.toml pdf_sha256 {pdf_sha:?} != pinned {pinned_pdf:?}"
        ));
    }
    fail_if_nonempty(
        &format!("spec mirror {rel_dir}: "),
        &problems,
        format_args!(
            "spec mirror {rel_dir} failed ({} problem(s)); regenerate via scripts/spec/regenerate-av2-spec.sh",
            problems.len()
        ),
    )
}

fn check_dependency_direction(root: &Path) -> Result<()> {
    let mut violations = Vec::new();
    for krate in collect_crate_manifest_info(root)? {
        let permitted = allowed_internal_deps(&krate.name).unwrap_or("");
        for dep in krate.direct_deps {
            if allowed_internal_deps(&dep).is_some() && !has_word(permitted, &dep) {
                violations.push(format!(
                    "{} must not depend on internal crate {dep}",
                    krate.name
                ));
            }
        }
    }
    fail_if_nonempty(
        "",
        &violations,
        format_args!("{} dependency-direction violation(s)", violations.len()),
    )?;
    eprintln!("check-dependency-direction: ok");
    Ok(())
}

fn allowed_internal_deps(name: &str) -> Option<&'static str> {
    INTERNAL_DEP_RULES
        .iter()
        .find(|(k, _)| *k == name)
        .map(|(_, d)| *d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conventional_commits_titles_and_deps() -> Result<()> {
        for ok in [
            "feat: add Annex B parser",
            "fix(parser): reject truncated OBU headers",
            "ci(github-actions): check commit subjects",
            "docs!: rewrite contribution rules",
            "refactor(core)!: split OBU types",
        ] {
            assert!(is_conventional_commit_subject(ok), "{ok}");
        }
        for bad in [
            "add Annex B parser",
            "Feat: uppercase type",
            "feat: ",
            "feat(scope):",
            "feat(): empty scope",
            "feat(scope space): invalid scope",
            "feat(SCOPE): uppercase",
            "merge pull request #1",
            "wip: unsupported type",
        ] {
            assert!(!is_conventional_commit_subject(bad), "{bad}");
        }
        assert!(
            check_conventional_title("ci: enforce conventional commits").is_ok()
                && check_conventional_title("Enforce Conventional Commits in CI").is_err()
        );
        let (commits, raw) = parse_commit_subjects(
            "aaa\tp1\tfeat: real change\nbbb\tp1 p2\tMerge branch 'main'\nccc\tp1\tchore: follow-up\n",
        )?;
        assert!(
            raw == 3
                && commits.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>()
                    == ["feat: real change", "chore: follow-up"]
        );
        assert!(
            parse_commit_subjects("ddd\tp1 p2\tsync with main\n")?.0[0].1 == "sync with main"
                && parse_commit_subjects("bbb\tp1 p2\tMerge remote 'origin/main'\n")?
                    .0
                    .is_empty()
        );
        assert!(
            git_commit_subjects(Path::new("."), Some("--format=%s"))
                .unwrap_err()
                .to_string()
                .contains("must not start with `-`")
        );
        assert!(
            allowed_internal_deps("splot-encode")
                == Some("splot-core splot-parallel splot-recon splot-decode")
                && allowed_internal_deps("splot-recon") == Some("splot-core splot-tables")
        );
        Ok(())
    }

    #[test]
    fn spec_mirror_and_attachment_gates() -> Result<()> {
        let base = util::TestDir::new("xtask-spec-mirror", &[]);
        let (rel, prov) = ("docs/spec/av2/1.0.0", "pdf_sha256 = \"PIN\"\n");
        let dir = base.join(rel);
        let write_mirror = |body: &str| -> String {
            base.write("docs/spec/av2/1.0.0/01.md", body);
            base.write("docs/spec/av2/1.0.0/provenance.toml", prov);
            let m = format!(
                "{}  01.md\n{}  provenance.toml\n",
                sha256_hex(body.as_bytes()),
                sha256_hex(prov.as_bytes())
            );
            base.write("docs/spec/av2/1.0.0/CHECKSUMS", &m);
            sha256_hex(m.as_bytes())
        };
        let sha = write_mirror("hello\n");
        verify_spec_mirror_dir(&dir, rel, "PIN", &sha)?;
        base.write("docs/spec/av2/1.0.0/01.md", "tampered\n");
        assert!(verify_spec_mirror_dir(&dir, rel, "PIN", &sha).is_err());
        assert!(
            write_mirror("tampered\n") != sha
                && verify_spec_mirror_dir(&dir, rel, "PIN", &sha).is_err()
        );
        let sha = write_mirror("hello\n");
        assert!(verify_spec_mirror_dir(&dir, rel, "DIFFERENT", &sha).is_err());
        base.write("docs/spec/av2/1.0.0/sub/extra.md", "x");
        assert!(verify_spec_mirror_dir(&dir, rel, "PIN", &sha).is_err());
        let (att_rel, body) = ("attachments/all_tables.h", b"Foo[1] = { 0 }\n");
        let att_sha = sha256_hex(body);
        base.write("docs/spec/av2/1.0.0/attachments/all_tables.h", body);
        let write_prov = |rec: &str| {
            base.write(
                "docs/spec/av2/1.0.0/provenance.toml",
                format!("{prov}\n[attachments.a]\npath = \"{att_rel}\"\nsha256 = \"{rec}\"\n"),
            );
        };
        write_prov(&att_sha);
        verify_spec_mirror_attachment(&dir, rel, att_rel, &att_sha)?;
        write_prov("0000");
        assert!(verify_spec_mirror_attachment(&dir, rel, att_rel, &att_sha).is_err());
        base.write("docs/spec/av2/1.0.0/provenance.toml", prov);
        assert!(verify_spec_mirror_attachment(&dir, rel, att_rel, &att_sha).is_err());
        write_prov(&att_sha);
        base.write(
            "docs/spec/av2/1.0.0/attachments/all_tables.h",
            b"tampered\n",
        );
        assert!(verify_spec_mirror_attachment(&dir, rel, att_rel, &att_sha).is_err());
        Ok(())
    }
}
