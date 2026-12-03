// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fingerprint release inputs outside the Cargo package source files.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;

use crate::{cargo, sha256_hex};

const CLI_PACKAGE: &str = "splot-cli";
const MANIFEST: &str = "release-inputs.sha256";
const TARGET: &str = "x86_64-unknown-linux-gnu";

pub(crate) fn run(root: &Path, check: bool) -> Result<()> {
    let path = root.join("crates/splot-cli").join(MANIFEST);
    let rendered = render(root)?;
    if check {
        ensure!(
            path.is_file() && fs::read(&path)? == rendered.as_bytes(),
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
        fs::write(&path, rendered).with_context(|| format!("Write {}", path.display()))?;
    }
    Ok(())
}

fn render(root: &Path) -> Result<String> {
    let mut manifest = String::new();
    let mut record = |name, bytes: &[u8]| writeln!(manifest, "{}  {name}", sha256_hex(bytes));

    let mut config = read_toml(root, ".cargo/config.toml")?;
    config.remove("alias");
    record(
        ".cargo/config.toml (build settings)",
        toml::to_string(&config)?.as_bytes(),
    )?;

    let workspace = read_toml(root, "Cargo.toml")?;
    let workspace_config = workspace
        .get("workspace")
        .context("Read workspace settings.")?;
    let package = workspace_config
        .get("package")
        .context("Read workspace package settings.")?;
    let compiler = [
        workspace_config.get("resolver"),
        package.get("edition"),
        package.get("rust-version"),
    ];
    record(
        "Cargo.toml (workspace compiler settings)",
        &serde_json::to_vec(&compiler)?,
    )?;
    let profile = workspace
        .get("profile")
        .and_then(|profiles| profiles.get("release"))
        .and_then(toml::Value::as_table)
        .context("Add the `[profile.release]` table to `Cargo.toml`.")?;
    record(
        "Cargo.toml (release profile)",
        toml::to_string(profile)?.as_bytes(),
    )?;

    let toolchain = read_toml(root, "rust-toolchain.toml")?;
    record(
        "rust-toolchain.toml",
        toml::to_string(&toolchain)?.as_bytes(),
    )?;

    let metadata = cargo_stdout(
        root,
        &[
            "metadata",
            "--locked",
            "--format-version",
            "1",
            "--filter-platform",
            TARGET,
        ],
    )?;
    let metadata: Metadata = serde_json::from_slice(&metadata)?;
    record(
        "Cargo.lock (product dependencies)",
        &serde_json::to_vec(&metadata.product_dependencies()?)?,
    )?;
    record(
        "Cargo (product dependency features)",
        &product_features(root)?,
    )?;

    for path in ["LICENSE.md", "docs/references/THIRD-PARTY-NOTICES.md"] {
        record(
            path,
            &fs::read(root.join(path)).with_context(|| format!("Read {path}"))?,
        )?;
    }
    Ok(manifest)
}

fn read_toml(root: &Path, name: &str) -> Result<toml::Table> {
    fs::read_to_string(root.join(name))?
        .parse()
        .with_context(|| format!("Read TOML in `{name}`."))
}

fn cargo_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(cargo())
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

fn product_features(root: &Path) -> Result<Vec<u8>> {
    let tree = cargo_stdout(
        root,
        &[
            "tree",
            "--locked",
            "--target",
            TARGET,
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
    let workspace_path = format!(" ({}", root.display());
    let features = str::from_utf8(&tree)?
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (package, features) = line.split_once('|').context("Read Cargo feature output.")?;
            let identity = if package.contains(&workspace_path) {
                package
                    .split_once(' ')
                    .context("Read workspace package name.")?
                    .0
            } else {
                package
            };
            Ok((identity, features))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    Ok(serde_json::to_vec(&features)?)
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
}

#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    pkg: String,
    dep_kinds: Vec<DependencyKind>,
}

#[derive(Deserialize)]
struct DependencyKind {
    kind: Option<String>,
}

impl Metadata {
    fn product_dependencies(&self) -> Result<BTreeSet<(&str, &str, &str)>> {
        let packages: HashMap<_, _> = self
            .packages
            .iter()
            .map(|pkg| (pkg.id.as_str(), pkg))
            .collect();
        let nodes: HashMap<_, _> = self
            .resolve
            .nodes
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect();
        let mut pending = Vec::new();
        for name in [CLI_PACKAGE, "splot-capi"] {
            let package = self
                .packages
                .iter()
                .find(|pkg| pkg.name == name && pkg.source.is_none())
                .with_context(|| format!("Find `{name}` in the Cargo workspace."))?;
            pending.push(package.id.as_str());
        }

        let mut visited = HashSet::new();
        let mut external = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let pkg = packages
                .get(id)
                .with_context(|| format!("Find `{id}` in the Cargo metadata."))?;
            if let Some(source) = pkg.source.as_deref() {
                external.insert((pkg.name.as_str(), pkg.version.as_str(), source));
            }
            let node = nodes
                .get(id)
                .with_context(|| format!("Find `{id}` in the Cargo dependency graph."))?;
            pending.extend(
                node.deps
                    .iter()
                    .filter(|dep| {
                        dep.dep_kinds
                            .iter()
                            .any(|kind| kind.kind.as_deref() != Some("dev"))
                    })
                    .map(|dep| dep.pkg.as_str()),
            );
        }
        Ok(external)
    }
}
