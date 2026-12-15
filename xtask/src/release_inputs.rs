// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fingerprint release inputs outside the Cargo package source files.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::util::{cargo_bin, load_toml, read_bytes, run_cmd, sha256_hex, write_bytes};

const CLI_PACKAGE: &str = "splot-cli";
const MANIFEST: &str = "release-inputs.sha256";
const TARGETS: [&str; 3] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
];
const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";

pub(crate) fn run(root: &Path, check: bool) -> Result<()> {
    let (path, rendered) = (root.join("crates/splot-cli").join(MANIFEST), render(root)?);
    if check {
        ensure!(
            path.is_file() && std::fs::read(&path)? == rendered.as_bytes(),
            "The release input manifest is stale or missing. Run `cargo xtask release-inputs`."
        );
        let files = cargo_out(root, "package --list --locked --allow-dirty -p splot-cli")?;
        ensure!(
            str::from_utf8(&files)?.lines().any(|f| f == MANIFEST),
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
    let ws: toml::Table = load_toml(&root.join("Cargo.toml"))?;
    let ws_cfg = ws.get("workspace").context("Read workspace settings.")?;
    let pkg = ws_cfg
        .get("package")
        .context("Read workspace package settings.")?;
    record(
        "Cargo.toml (workspace compiler settings)",
        &serde_json::to_vec(&[
            ws_cfg.get("resolver"),
            pkg.get("edition"),
            pkg.get("rust-version"),
        ])?,
    )?;
    let profile = ws
        .get("profile")
        .and_then(|p| p.get("release"))
        .and_then(toml::Value::as_table)
        .context("Add `[profile.release]` to `Cargo.toml`.")?;
    record(
        "Cargo.toml (release profile)",
        toml::to_string(profile)?.as_bytes(),
    )?;
    let tc: toml::Table = load_toml(&root.join("rust-toolchain.toml"))?;
    let ch = tc
        .get("toolchain")
        .and_then(|t| t.get("channel"))
        .and_then(toml::Value::as_str)
        .context("Read Rust toolchain channel.")?;
    record("rust-toolchain.toml (channel)", ch.as_bytes())?;
    let lockfile: Lockfile = load_toml(&root.join("Cargo.lock"))?;
    for target in TARGETS {
        let tree = cargo_out(
            root,
            &format!(
                "tree --locked --target {target} -p {CLI_PACKAGE} -p splot-capi --edges normal,build --prefix none --no-dedupe --format {{p}}|{{f}} --color never"
            ),
        )?;
        let pkgs = str::from_utf8(&tree)?
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| product_dependency(root, &lockfile, l))
            .collect::<Result<BTreeSet<_>>>()?;
        record(
            &format!("Cargo (locked product dependencies and features for {target})"),
            &serde_json::to_vec(&pkgs)?,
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

fn cargo_out(root: &Path, args: &str) -> Result<Vec<u8>> {
    let argv: Vec<&str> = args.split_whitespace().collect();
    let out = run_cmd(&cargo_bin(), Some(root), &[], &argv)?;
    ensure!(
        out.status.success(),
        "`cargo {args}` failed.\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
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
    let (pkg, features) = line.rsplit_once('|').context("Read Cargo tree output.")?;
    let (name, ver_src) = pkg
        .split_once(" v")
        .context("Read Cargo package name and version.")?;
    let (version, src) = ver_src.split_once(' ').unwrap_or((ver_src, ""));
    let src = src.strip_prefix("(proc-macro)").unwrap_or(src).trim_start();
    let loc = src.strip_prefix('(').and_then(|s| s.strip_suffix(')'));
    if loc.is_some_and(|l| Path::new(l).starts_with(root)) {
        return Ok((name, None, features));
    }
    let mut matches: Vec<_> = lockfile
        .package
        .iter()
        .filter(|p| p.name == name && p.version == version && p.source.is_some())
        .collect();
    if matches.len() > 1 {
        matches.retain(|p| match (loc, p.source.as_deref()) {
            (None, Some(s)) => s == CRATES_IO,
            (Some(l), Some(s)) => s
                .strip_prefix("git+")
                .is_some_and(|s| s.starts_with(l) && l.contains('#')),
            _ => false,
        });
    }
    let [p] = matches.as_slice() else {
        bail!("Find one locked source for `{name}` version `{version}` ({loc:?}).");
    };
    Ok((name, Some(p), features))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_dependencies_resolve_external_and_ignore_local() {
        let lock: Lockfile = toml::from_str(
            "[[package]]\nname = \"codec\"\nversion = \"0.1.0\"\nsource = \"git+https://example.com/codec#12345678abcdef\"\n\
             [[package]]\nname = \"codec\"\nversion = \"0.1.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"registry-checksum\"\n",
        ).unwrap();
        let root = Path::new("/repo");
        let (_, git, feat) = product_dependency(
            root,
            &lock,
            "codec v0.1.0 (proc-macro) (https://example.com/codec#12345678)|simd",
        )
        .unwrap();
        assert_eq!(
            (feat, git.unwrap().source.as_deref()),
            ("simd", Some("git+https://example.com/codec#12345678abcdef"))
        );
        let reg = product_dependency(root, &lock, "codec v0.1.0 (proc-macro)|")
            .unwrap()
            .1
            .unwrap();
        assert_eq!(reg.checksum.as_deref(), Some("registry-checksum"));
        assert!(
            product_dependency(
                root,
                &lock,
                "codec v0.1.0 (https://example.com/codec#99999999)|"
            )
            .is_err()
        );
        let empty = Lockfile {
            package: Vec::new(),
        };
        let a = product_dependency(
            root,
            &empty,
            "splot-cli v0.0.0 (/repo/crates/splot-cli)|default",
        )
        .unwrap();
        let b = product_dependency(
            Path::new("/repo | clone"),
            &empty,
            "splot-cli v0.1.0 (proc-macro) (/repo | clone/crates/splot-cli)|default",
        )
        .unwrap();
        assert_eq!(a, b);
    }
}
