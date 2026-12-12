// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Small helpers shared across `xtask` modules.

use std::collections::BTreeMap;
use std::fmt::{Display, Write as _};
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

/// Runs `git -C <root> <args...>` and returns stdout as UTF-8.
pub(crate) fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let display = format!("git -C {} {}", root.display(), args.join(" "));
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("failed to spawn `{display}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`{display}` failed with {}; stderr:\n{}",
            output.status,
            stderr.trim_end()
        );
    }
    String::from_utf8(output.stdout).with_context(|| format!("`{display}` emitted non-UTF-8"))
}

/// Lowercase hex SHA-256 of `bytes` (via the `sha2` crate), as used in the spec-mirror `CHECKSUMS` manifest.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Reads and parses a TOML file at `path` into `T`, with read/parse context.
pub(crate) fn load_toml<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

pub(crate) fn write_report(
    report: &str,
    output: Option<std::path::PathBuf>,
    message: impl Display,
) -> Result<()> {
    if let Some(path) = output {
        std::fs::write(&path, report)
            .with_context(|| format!("failed to write {}", path.display()))?;
        eprintln!("{message} {}", path.display());
    } else {
        print!("{report}");
        if !report.ends_with('\n') {
            println!();
        }
    }
    Ok(())
}

/// Escapes pipe delimiters for a Markdown table cell.
pub(crate) fn md_escape(cell: &str) -> String {
    cell.replace('|', "\\|")
}

/// Formats a Markdown table cell containing `<br>`-separated values, or `none`.
pub(crate) fn md_list_cell<S: AsRef<str>>(values: &[S]) -> String {
    if values.is_empty() {
        return "none".to_owned();
    }
    values
        .iter()
        .map(|value| md_escape(value.as_ref()))
        .collect::<Vec<_>>()
        .join("<br>")
}

/// Counts `items` grouped by a derived key in sorted order.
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

/// Read each selected source file once. The visitor borrows the text for this file only.
pub(crate) fn visit_crate_sources(
    root: &Path,
    include: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&str, &str),
) -> Result<()> {
    let crates = root.join("crates");
    if !crates.is_dir() {
        return Ok(());
    }
    for path in crate::feature_status::collect_files(&crates, &["rs"])? {
        let display = crate::feature_status::display_path(root, &path).replace('\\', "/");
        if include(&display) {
            let contents = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            visit(&display, &contents);
        }
    }
    Ok(())
}

pub(crate) fn report_policy_violations<V: Display + Ord>(
    gate: &str,
    mut violations: Vec<V>,
) -> Result<()> {
    violations.sort();
    violations.dedup();
    if violations.is_empty() {
        eprintln!("{gate}: ok");
        Ok(())
    } else {
        for violation in &violations {
            eprintln!("{violation}");
        }
        bail!("{gate}: {} violation(s)", violations.len())
    }
}

/// Returns `true` if `s` matches `^[A-Z0-9]+(-[A-Z0-9.]+)+$`.
pub(crate) fn is_valid_feature_id(s: &str) -> bool {
    let mut parts = s.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty()
        || !first
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    let mut count = 0usize;
    for part in parts {
        count += 1;
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'.')
        {
            return false;
        }
    }
    count >= 1
}

/// Returns `true` if `token` looks like a Windows drive-letter absolute path (for example `C:\` or `C:/`).
pub(crate) fn is_windows_absolute_path(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Creates a fresh, uniquely named scratch directory under the system temp directory for tests, removing any stale directory with the same name first.
#[cfg(test)]
pub(crate) fn temp_root(name: &str) -> anyhow::Result<std::path::PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time is after Unix epoch")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("{name}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}
