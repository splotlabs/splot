// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fingerprint release inputs outside the Cargo package source files.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::util::{cargo_bin, load_toml, read_bytes, sha256_hex, write_bytes};

const CLI_PACKAGE: &str = "splot-cli";
const MANIFEST: &str = "release-inputs.sha256";
const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

/// Generates or checks `crates/splot-cli/release-inputs.sha256`.
pub(crate) fn run(root: &Path, check: bool) -> Result<()> {
    let path = root.join("crates/splot-cli").join(MANIFEST);
    let rendered = render(root)?;
    if check {
        ensure!(
            path.is_file() && std::fs::read(&path)? == rendered.as_bytes(),
            "The release input manifest is stale or missing. Run `cargo xtask release-inputs`."
        );
        let files = cargo_stdout(
            root,
            &[
                "package",
                "--list",
                "--locked",
                "--allow-dirty",
                "-p",
                CLI_PACKAGE,
            ],
        )?;
        ensure!(
            str::from_utf8(&files)?.lines().any(|file| file == MANIFEST),
            "Include `{MANIFEST}` in the `{CLI_PACKAGE}` Cargo package."
        );
    } else {
        write_bytes(&path, rendered)?;
    }
    Ok(())
}

fn render(root: &Path) -> Result<String> {
    let mut manifest = String::new();
    let mut record = |name: &str, bytes: &[u8]| writeln!(manifest, "{}  {name}", sha256_hex(bytes));
    let mut config: toml::Table = load_toml(&root.join(".cargo/config.toml"))?;
    config.remove("alias");
    if let Some(env) = config.get_mut("env").and_then(toml::Value::as_table_mut) {
        env.remove("RUST_MIN_STACK");
        if env.is_empty() {
            config.remove("env");
        }
    }
    record(
        ".cargo/config.toml (build settings)",
        toml::to_string(&config)?.as_bytes(),
    )?;
    let workspace: toml::Table = load_toml(&root.join("Cargo.toml"))?;
    let ws_cfg = workspace
        .get("workspace")
        .context("Read workspace settings.")?;
    let pkg = ws_cfg
        .get("package")
        .context("Read workspace package settings.")?;
    let compiler = [
        ws_cfg.get("resolver"),
        pkg.get("edition"),
        pkg.get("rust-version"),
    ];
    record(
        "Cargo.toml (workspace compiler settings)",
        &serde_json::to_vec(&compiler)?,
    )?;
    let profile = workspace
        .get("profile")
        .and_then(|p| p.get("release"))
        .and_then(toml::Value::as_table)
        .context("Add the `[profile.release]` table to `Cargo.toml`.")?;
    record(
        "Cargo.toml (release profile)",
        toml::to_string(profile)?.as_bytes(),
    )?;
    let toolchain: toml::Table = load_toml(&root.join("rust-toolchain.toml"))?;
    let channel = toolchain
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(toml::Value::as_str)
        .context("Read the Rust toolchain channel.")?;
    record("rust-toolchain.toml (channel)", channel.as_bytes())?;
    let lockfile: Lockfile = load_toml(&root.join("Cargo.lock"))?;
    for target in TARGETS {
        record(
            &format!("Cargo (locked product dependencies and features for {target})"),
            &product_dependencies(root, &lockfile, target)?,
        )?;
    }
    for path in [
        "LICENSE.md",
        "docs/references/THIRD-PARTY-NOTICES.md",
        "scripts/release/bundle.py",
    ] {
        record(path, &read_bytes(&root.join(path))?)?;
    }
    Ok(manifest)
}

fn cargo_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(cargo_bin())
        .current_dir(root)
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "`cargo {}` failed.\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

fn product_dependencies(root: &Path, lockfile: &Lockfile, target: &str) -> Result<Vec<u8>> {
    let tree = cargo_stdout(
        root,
        &[
            "tree",
            "--locked",
            "--target",
            target,
            "-p",
            CLI_PACKAGE,
            "-p",
            "splot-capi",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
            "--no-dedupe",
            "--format",
            "{p}|{f}",
            "--color",
            "never",
        ],
    )?;
    let packages = str::from_utf8(&tree)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| product_dependency(root, lockfile, line))
        .collect::<Result<BTreeSet<_>>>()?;
    Ok(serde_json::to_vec(&packages)?)
}

#[derive(Deserialize)]
struct Lockfile {
    package: Vec<LockedPackage>,
}

#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct LockedPackage {
    name: String,
    version: String,
    source: Option<String>,
    checksum: Option<String>,
}

fn product_dependency<'a>(
    root: &Path,
    lockfile: &'a Lockfile,
    line: &'a str,
) -> Result<(&'a str, Option<&'a LockedPackage>, &'a str)> {
    let (package, features) = line.rsplit_once('|').context("Read Cargo tree output.")?;
    let (name, ver_src) = package
        .split_once(" v")
        .context("Read the Cargo package name and version.")?;
    let (version, source) = ver_src.split_once(' ').unwrap_or((ver_src, ""));
    let source = source
        .strip_prefix("(proc-macro)")
        .unwrap_or(source)
        .trim_start();
    let location = source.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    if location.is_some_and(|loc| Path::new(loc).starts_with(root)) {
        return Ok((name, None, features));
    }
    Ok((
        name,
        Some(lockfile.find(name, version, location)?),
        features,
    ))
}

impl Lockfile {
    fn find(&self, name: &str, version: &str, location: Option<&str>) -> Result<&LockedPackage> {
        let mut matches: Vec<_> = self
            .package
            .iter()
            .filter(|p| p.name == name && p.version == version && p.source.is_some())
            .collect();
        if matches.len() > 1 {
            matches.retain(|p| match (location, p.source.as_deref()) {
                (None, Some(src)) => src == CRATES_IO,
                (Some(loc), Some(src)) => src
                    .strip_prefix("git+")
                    .is_some_and(|s| s.starts_with(loc) && loc.contains('#')),
                _ => false,
            });
        }
        let [package] = matches.as_slice() else {
            bail!("Find one locked source for `{name}` version `{version}` ({location:?}).");
        };
        Ok(package)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_dependencies_resolve_external_and_ignore_local() {
        let lockfile: Lockfile = toml::from_str(concat!(
            "[[package]]\nname = \"codec\"\nversion = \"0.1.0\"\n",
            "source = \"git+https://example.com/codec#12345678abcdef\"\n",
            "[[package]]\nname = \"codec\"\nversion = \"0.1.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"registry-checksum\"\n",
        ))
        .unwrap();
        let root = Path::new("/repo");
        let (_, git, features) = product_dependency(
            root,
            &lockfile,
            "codec v0.1.0 (proc-macro) (https://example.com/codec#12345678)|simd",
        )
        .unwrap();
        assert_eq!(features, "simd");
        assert_eq!(
            git.unwrap().source.as_deref(),
            Some("git+https://example.com/codec#12345678abcdef")
        );
        let (_, reg, _) =
            product_dependency(root, &lockfile, "codec v0.1.0 (proc-macro)|").unwrap();
        assert_eq!(reg.unwrap().checksum.as_deref(), Some("registry-checksum"));
        assert!(
            product_dependency(
                root,
                &lockfile,
                "codec v0.1.0 (https://example.com/codec#99999999)|"
            )
            .is_err()
        );

        let empty = Lockfile {
            package: Vec::new(),
        };
        assert_eq!(
            product_dependency(
                Path::new("/repo"),
                &empty,
                "splot-cli v0.0.0 (/repo/crates/splot-cli)|default"
            )
            .unwrap(),
            product_dependency(
                Path::new("/repo | clone"),
                &empty,
                "splot-cli v0.1.0 (proc-macro) (/repo | clone/crates/splot-cli)|default"
            )
            .unwrap(),
        );
    }
}
