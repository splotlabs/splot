// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Small helpers shared across `xtask` modules.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fmt::{Display, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

pub(crate) fn os_args(head: &[&str], tail: &[&OsStr]) -> Vec<OsString> {
    head.iter()
        .map(OsString::from)
        .chain(tail.iter().map(|s| s.to_os_string()))
        .collect()
}

pub(crate) fn run_cmd<I, S>(
    prog: impl AsRef<OsStr>,
    dir: Option<&Path>,
    envs: &[(&str, &str)],
    args: I,
) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(prog.as_ref());
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.envs(envs.iter().copied())
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn `{}`", prog.as_ref().to_string_lossy()))
}

pub(crate) fn run_checked<I, S>(
    prog: impl AsRef<OsStr>,
    dir: Option<&Path>,
    envs: &[(&str, &str)],
    args: I,
) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let p = prog.as_ref();
    let out = run_cmd(p, dir, envs, args)?;
    if !out.status.success() {
        let (se, so) = (
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout),
        );
        let msg = if se.trim().is_empty() {
            so.trim_end()
        } else {
            se.trim_end()
        };
        bail!(
            "`{}` failed with {}; {msg}",
            p.to_string_lossy(),
            out.status
        );
    }
    Ok(out)
}

pub(crate) fn run_status<I, S>(
    prog: impl AsRef<OsStr>,
    envs: &[(&str, &str)],
    args: I,
) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let p = prog.as_ref();
    let argv: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let mut disp = String::new();
    for (k, v) in envs {
        let _ = write!(disp, "{k}='{v}' ");
    }
    let _ = write!(disp, "{}", p.to_string_lossy());
    for a in &argv {
        let _ = write!(disp, " {}", a.to_string_lossy());
    }
    eprintln!("> {disp}");
    let status = Command::new(p)
        .args(&argv)
        .envs(envs.iter().copied())
        .status()
        .with_context(|| format!("failed to spawn `{disp}`"))?;
    if !status.success() {
        bail!("`{disp}` failed with {status}");
    }
    Ok(())
}

pub(crate) fn tool_ok(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Fails when a tool of `(program, install hint)` is missing, so a check that cannot run never passes.
pub(crate) fn require_tools(tools: &[(&str, &str)]) -> Result<()> {
    let missing: Vec<_> = tools
        .iter()
        .filter(|(bin, _)| !tool_ok(bin, &["--version"]))
        .map(|(bin, hint)| format!("\n     `{bin}`: {hint}"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    bail!("not installed, so no check ran:{}", missing.concat())
}

/// The entries of `paths` that name nothing in the repository.
pub(crate) fn missing_paths<'a>(
    root: &Path,
    paths: impl IntoIterator<Item = &'a str>,
) -> impl Iterator<Item = &'a str> {
    paths
        .into_iter()
        .filter(move |p| p.is_empty() || !root.join(p).exists())
}

pub(crate) fn ws_args(flags: &str, tail: &[&OsStr]) -> Vec<OsString> {
    flags
        .split_whitespace()
        .map(OsString::from)
        .chain(tail.iter().map(|s| (*s).to_os_string()))
        .collect()
}

pub(crate) fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let out = run_checked("git", Some(root), &[], args)?;
    String::from_utf8(out.stdout)
        .with_context(|| format!("`git {}` emitted non-UTF-8", args.join(" ")))
}

/// Values of the `key` commit trailers in `range`.
pub(crate) fn trailer_values(root: &Path, range: &str, key: &str) -> Result<Vec<String>> {
    let format = format!("--format=%(trailers:key={key},valueonly,unfold)");
    let log = run_git(root, &["log", &format, range])?;
    let values = log.lines().filter(|l| !l.trim().is_empty());
    Ok(values.map(str::to_owned).collect())
}

pub(crate) fn cargo_bin() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned())
}

pub(crate) fn target_profile_dir(root: &Path, profile: &str) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), PathBuf::from)
        .join(profile)
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(crate) fn is_sha256_hex(s: &str, lower: bool) -> bool {
    s.len() == 64
        && s.bytes().all(|b| {
            b.is_ascii_hexdigit() && (!lower || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(crate) fn read_text(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))
}
pub(crate) fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))
}
pub(crate) fn write_bytes(path: &Path, content: impl AsRef<[u8]>) -> Result<()> {
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}
pub(crate) fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))
}
pub(crate) fn load_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    toml::from_str(&read_text(path)?).with_context(|| format!("failed to parse {}", path.display()))
}

pub(crate) fn write_report(
    report: &str,
    output: Option<&Path>,
    message: impl Display,
) -> Result<()> {
    if let Some(path) = output {
        write_bytes(path, report)?;
        eprintln!("{message} {}", path.display());
    } else {
        print!("{report}");
        if !report.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

pub(crate) fn md_escape(cell: &str) -> String {
    cell.replace('|', "\\|")
}

pub(crate) fn md_join_or<S: AsRef<str>>(
    values: &[S],
    sep: &str,
    empty: &str,
    escape: bool,
) -> String {
    if values.is_empty() {
        return empty.to_owned();
    }
    let parts: Vec<String> = values
        .iter()
        .map(|v| {
            if escape {
                md_escape(v.as_ref())
            } else {
                v.as_ref().to_owned()
            }
        })
        .collect();
    parts.join(sep)
}

pub(crate) fn md_table_rows(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with('|'))
        .map(|l| {
            let mut cells: Vec<&str> = l.split('|').skip(1).collect();
            if cells.last().is_some_and(|c| c.trim().is_empty()) {
                cells.pop();
            }
            cells
        })
}

pub(crate) fn md_count_table<K: Display>(
    out: &mut String,
    header: &str,
    rows: impl IntoIterator<Item = (K, usize)>,
) {
    out.push_str(header);
    for (k, n) in rows {
        let _ = writeln!(out, "| {k} | {n} |");
    }
}

pub(crate) fn count_by<'a, T, K: Ord>(
    items: &'a [T],
    mut key: impl FnMut(&'a T) -> K,
) -> BTreeMap<K, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(key(item)).or_insert(0) += 1;
    }
    counts
}

pub(crate) fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

pub(crate) fn rel_slash_path(root: &Path, path: &Path) -> String {
    display_path(root, path).replace('\\', "/")
}

pub(crate) fn collect_files(dir: &Path, exts: &[&str]) -> Result<Vec<PathBuf>> {
    let (mut out, mut stack) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur).with_context(|| format!("read {}", cur.display()))? {
            let entry = entry.with_context(|| format!("entry in {}", cur.display()))?;
            let path = entry.path();
            if entry
                .file_type()
                .with_context(|| format!("stat {}", path.display()))?
                .is_dir()
            {
                if !matches!(
                    path.file_name().and_then(OsStr::to_str),
                    Some("target" | ".git" | "corpus")
                ) {
                    stack.push(path);
                }
            } else if exts.is_empty()
                || path
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|e| exts.contains(&e))
            {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn tracked_files(
    root: &Path,
    pathspecs: &[&str],
    ext: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let args = [
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ][..],
        pathspecs,
    ]
    .concat();
    let mut files: Vec<PathBuf> = run_git(root, &args)?
        .lines()
        .filter(|l| {
            ext.is_none_or(|w| {
                Path::new(l)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case(w))
            })
        })
        .map(|l| root.join(l))
        .filter(|p| p.exists())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

pub(crate) fn visit_crate_sources(
    root: &Path,
    include: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&str, &str),
) -> Result<()> {
    let crates = root.join("crates");
    if crates.is_dir() {
        for path in collect_files(&crates, &["rs"])? {
            let rel = rel_slash_path(root, &path);
            if include(&rel) {
                visit(&rel, &read_text(&path)?);
            }
        }
    }
    Ok(())
}

pub(crate) fn fail_if_nonempty<V: Display>(
    prefix: &str,
    items: &[V],
    summary: impl Display,
) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    for item in items {
        eprintln!("{prefix}{item}");
    }
    bail!("{summary}")
}

pub(crate) fn report_policy_violations<V: Display + Ord>(
    gate: &str,
    mut violations: Vec<V>,
) -> Result<()> {
    violations.sort();
    violations.dedup();
    fail_if_nonempty(
        "",
        &violations,
        format_args!("{gate}: {} violation(s)", violations.len()),
    )?;
    eprintln!("{gate}: ok");
    Ok(())
}

pub(crate) fn extract_marker_region<'a>(text: &'a str, begin: &str, end: &str) -> Result<&'a str> {
    for (label, m) in [("begin", begin), ("end", end)] {
        let n = text.matches(m).count();
        if n != 1 {
            bail!("expected exactly one `{m}` {label} marker, found {n}");
        }
    }
    let after = text
        .find(begin)
        .ok_or_else(|| anyhow!("missing `{begin}`"))?
        + begin.len();
    let end_rel = text[after..]
        .find(end)
        .ok_or_else(|| anyhow!("`{end}` precedes begin"))?;
    Ok(&text[after..after + end_rel])
}

pub(crate) fn has_word(words: &str, target: &str) -> bool {
    words.split_ascii_whitespace().any(|w| w == target)
}
pub(crate) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
pub(crate) fn ident_at(s: &str) -> Option<&str> {
    let n = s.bytes().take_while(|&b| is_ident_byte(b)).count();
    (n > 0).then(|| &s[..n])
}
pub(crate) fn strip_vis(s: &str) -> &str {
    let t = s.trim_start();
    t.strip_prefix("pub(")
        .and_then(|r| r.split_once(')').map(|(_, tail)| tail.trim_start()))
        .or_else(|| t.strip_prefix("pub ").map(str::trim_start))
        .unwrap_or(t)
}

pub(crate) fn strip_code_line(line: &str, blk: &mut usize) -> String {
    let (b, mut i, mut out) = (line.as_bytes(), 0, String::with_capacity(line.len()));
    while i < b.len() {
        let next = b.get(i + 1).copied();
        if *blk > 0 {
            match (b[i], next) {
                (b'/', Some(b'*')) => (*blk, i) = (*blk + 1, i + 2),
                (b'*', Some(b'/')) => {
                    (*blk, i) = (*blk - 1, i + 2);
                    if *blk == 0 {
                        out.push(' ');
                    }
                }
                _ => i += 1,
            }
            continue;
        }
        match (b[i], next) {
            (b'/', Some(b'/')) => break,
            (b'/', Some(b'*')) => (*blk, i) = (1, i + 2),
            (b'"', _) => {
                i += 1;
                while i < b.len() {
                    let esc = b[i] == b'\\';
                    i += usize::from(esc) + 1;
                    if !esc && b[i - 1] == b'"' {
                        break;
                    }
                }
            }
            (b'\'', _) if b.get(i + 2) == Some(&b'\'') => i += 3,
            (b'\'', Some(b'\\')) if b.get(i + 3) == Some(&b'\'') => i += 4,
            (c, _) => (out.push(c as char), i += 1).0,
        }
    }
    out
}

pub(crate) fn extract_rust_strings(code: &str, skip_comments: bool) -> Vec<String> {
    let (b, n, mut i, mut out) = (code.as_bytes(), code.len(), 0, Vec::new());
    while i < n {
        match (skip_comments, b[i], b.get(i + 1).copied()) {
            (true, b'/', Some(b'/')) => {
                i = b[i..].iter().position(|&x| x == b'\n').map_or(n, |p| i + p);
            }
            (true, b'/', Some(b'*')) => {
                let mut d = 1u32;
                i += 2;
                while i < n && d > 0 {
                    match (b[i], b.get(i + 1)) {
                        (b'/', Some(b'*')) => (d, i) = (d + 1, i + 2),
                        (b'*', Some(b'/')) => (d, i) = (d - 1, i + 2),
                        _ => i += 1,
                    }
                }
            }
            (true, b'\'', Some(b'\\')) => {
                i = b[i + 2..]
                    .iter()
                    .position(|&x| x == b'\'')
                    .map_or(n, |p| i + 3 + p);
            }
            (true, b'\'', _) => {
                let len = code[i + 1..].chars().next().map_or(0, char::len_utf8);
                i += if len > 0 && b.get(i + 1 + len) == Some(&b'\'') {
                    2 + len
                } else {
                    1
                };
            }
            (_, b'"', _) => {
                i += 1;
                let (mut s, mut seg) = (String::new(), i);
                while i < n {
                    if b[i] == b'\\' {
                        s.push_str(&code[seg..i]);
                        i = (i + 1 + code[i + 1..].chars().next().map_or(0, char::len_utf8)).min(n);
                        seg = i;
                    } else if b[i] == b'"' {
                        s.push_str(&code[seg..i]);
                        i += 1;
                        seg = i;
                        break;
                    } else {
                        i += 1;
                    }
                }
                s.push_str(&code[seg..i]);
                out.push(s);
            }
            _ => i += 1,
        }
    }
    out
}

pub(crate) fn is_valid_feature_id(s: &str) -> bool {
    let Some((first, rest)) = s.split_once('-') else {
        return false;
    };
    !first.is_empty()
        && first
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        && rest.split('-').all(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.')
        })
}

pub(crate) fn is_diagnostic_id(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'/'))
        && (s.contains('-') || s.contains('/'))
        && !s.starts_with(['-', '/'])
        && !s.ends_with(['-', '/'])
        && !s.split(['/', '-']).any(str::is_empty)
}

pub(crate) fn is_scoped_diagnostic_id(s: &str) -> bool {
    is_diagnostic_id(s) && s.matches('/').count() == 1
}

pub(crate) fn local_abs_path(v: &str) -> Option<&str> {
    path_fragments(v).find(|f| f.starts_with("file://") || looks_abs(f))
}

pub(crate) fn path_fragments(v: &str) -> impl Iterator<Item = &str> {
    v.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '<' | '>'))
        .map(|t| t.trim_matches([',', ';', ':', '.']))
        .filter(|t| !t.is_empty())
        .flat_map(|t| std::iter::once(t).chain(t.split('=').skip(1).filter(|f| !f.is_empty())))
}

pub(crate) fn looks_abs(t: &str) -> bool {
    let b = t.as_bytes();
    let win =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    !t.contains("://") && (t.starts_with('/') || t.starts_with("~/") || win)
}

pub(crate) struct CrateManifestInfo {
    pub name: String,
    pub direct_deps: Vec<String>,
}

pub(crate) fn collect_crate_manifest_info(root: &Path) -> Result<Vec<CrateManifestInfo>> {
    let root_m: toml::Table = load_toml(&root.join("Cargo.toml"))?;
    let ws = root_m
        .get("workspace")
        .context("workspace manifest has no [workspace]")?;
    let ws_deps: HashMap<String, String> = ws
        .get("dependencies")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .map(|(a, v)| {
            let real = v
                .as_table()
                .and_then(|t| t.get("package"))
                .and_then(toml::Value::as_str);
            (a.clone(), real.map_or_else(|| a.clone(), str::to_owned))
        })
        .collect();
    ws.get("members")
        .and_then(toml::Value::as_array)
        .context("workspace manifest has no members array")?
        .iter()
        .map(|val| {
            let mp = root
                .join(val.as_str().context("workspace member is not a string")?)
                .join("Cargo.toml");
            let m: toml::Table = load_toml(&mp)?;
            let name = m
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("{} has no [package].name", mp.display()))?;
            Ok(CrateManifestInfo {
                name,
                direct_deps: direct_dependency_names(&m, &ws_deps),
            })
        })
        .collect()
}

pub(crate) fn direct_dependency_names(
    manifest: &toml::Table,
    ws_deps: &HashMap<String, String>,
) -> Vec<String> {
    let mut names = Vec::new();
    let mut collect = |parent: &toml::Table| {
        for sec in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(t) = parent.get(sec).and_then(toml::Value::as_table) {
                names.extend(t.iter().map(|(k, v)| {
                    let tb = v.as_table();
                    tb.and_then(|t| t.get("package").and_then(toml::Value::as_str))
                        .map(str::to_owned)
                        .or_else(|| {
                            tb.filter(|t| {
                                t.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                            })
                            .and_then(|_| ws_deps.get(k).cloned())
                        })
                        .unwrap_or_else(|| k.clone())
                }));
            }
        }
    };
    collect(manifest);
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        targets
            .values()
            .filter_map(toml::Value::as_table)
            .for_each(collect);
    }
    names.sort();
    names.dedup();
    names
}

pub(crate) struct SourceLine<'a> {
    pub path: &'a str,
    pub line_no: usize,
    pub text: &'a str,
    pub in_test: bool,
}

pub(crate) fn scan_source_lines<'a>(path: &'a str, contents: &'a str) -> Vec<SourceLine<'a>> {
    let test_file =
        path.contains("/tests/") || path.ends_with("/tests.rs") || path.ends_with("_tests.rs");
    let (mut out, mut pending, mut depth) = (Vec::new(), false, 0i32);
    for (idx, text) in contents.lines().enumerate() {
        let trimmed = text.trim();
        let delta = text.matches('{').count() as i32 - text.matches('}').count() as i32;
        let mut in_test = test_file || depth > 0;
        if depth > 0 {
            depth += delta;
        } else {
            let item = if trimmed.starts_with("#[cfg(test)]")
                || (trimmed.starts_with("#[cfg(all(test,") && trimmed.contains("))]"))
            {
                pending = true;
                trimmed
                    .split_once(']')
                    .map_or(trimmed, |(_, r)| r.trim_start())
            } else {
                trimmed
            };
            if pending && item.contains('{') {
                (pending, depth, in_test) = (false, delta, true);
            } else if item.ends_with(';') {
                pending = false;
            }
        }
        if !trimmed.starts_with("//") {
            out.push(SourceLine {
                path,
                line_no: idx + 1,
                text,
                in_test,
            });
        }
    }
    out
}

pub(crate) fn enforce_budget(
    check: &str,
    unit: &str,
    actual: u64,
    ceiling: u64,
    over_hint: &str,
    under_hint: &str,
) -> Result<String> {
    match actual.cmp(&ceiling) {
        std::cmp::Ordering::Greater => bail!(
            "{check}: {actual} {unit} exceed the budget of {ceiling} (+{} over){over_hint}",
            actual - ceiling
        ),
        std::cmp::Ordering::Less => Ok(format!(
            "{check}: ok ({actual} {unit}, {} under the {ceiling} budget){under_hint}",
            ceiling - actual
        )),
        std::cmp::Ordering::Equal => Ok(format!("{check}: ok ({actual} {unit}, at budget)")),
    }
}

#[cfg(test)]
pub(crate) struct TestDir(pub(crate) PathBuf);
#[cfg(test)]
impl TestDir {
    pub(crate) fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("{name}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        ensure_dir(&root).expect("mkdir");
        let dir = Self(root);
        for &(rel, body) in files {
            dir.write(rel, body);
        }
        dir
    }
    pub(crate) fn write(&self, rel: &str, body: impl AsRef<[u8]>) {
        let p = self.0.join(rel);
        if let Some(parent) = p.parent() {
            ensure_dir(parent).expect("mkdir");
        }
        write_bytes(&p, body).expect("write");
    }
}
#[cfg(test)]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[cfg(test)]
impl std::ops::Deref for TestDir {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
