// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `cargo xtask decoder-fixtures {verify,coverage}` — decoder-output oracle harness (`CONF-AVM-DECODE-ORACLE`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::util::{ensure_dir, is_sha256_hex, load_toml, sha256_hex, write_bytes};

const MANIFEST: &str = "tests/conformance/decoder-oracle.toml";
const TAXONOMY: &str = "tests/conformance/decoder-oracle-coverage.toml";
const COVERAGE_DOC: &str = "docs/decoder/DECODER-ORACLE-COVERAGE.md";

#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    vectors_dir: String,
    #[serde(default)]
    fixture: Vec<Fixture>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    id: String,
    #[serde(default)]
    features: Vec<String>,
    ivf_sha256: String,
    avm_raw_sha256: String,
}

#[derive(Deserialize)]
struct Taxonomy {
    #[serde(default)]
    capability: Vec<Capability>,
}

#[derive(Deserialize)]
struct Capability {
    id: String,
    name: String,
    category: String,
    fixtureable: bool,
    #[serde(default)]
    spec_sections: Vec<String>,
}

fn load_fixtures(root: &Path) -> Result<(Manifest, Taxonomy)> {
    let m: Manifest = load_toml(&root.join(MANIFEST))?;
    if m.schema_version != 2 {
        bail!(
            "{MANIFEST}: expected schema_version 2, got {}",
            m.schema_version
        );
    }
    Ok((m, load_toml(&root.join(TAXONOMY))?))
}

pub(crate) fn run_verify(root: &Path) -> Result<()> {
    let (m, tax) = load_fixtures(root)?;
    if m.fixture.is_empty() {
        bail!("{MANIFEST} has no fixtures");
    }
    let caps: BTreeSet<&str> = tax.capability.iter().map(|c| c.id.as_str()).collect();
    if caps.len() != tax.capability.len() {
        bail!("{TAXONOMY} has duplicate capability ids");
    }
    let (vectors, mut ids, mut by_bytes) =
        (root.join(&m.vectors_dir), BTreeSet::new(), BTreeMap::new());
    for fx in &m.fixture {
        if !ids.insert(fx.id.as_str()) {
            bail!("duplicate fixture id {}", fx.id);
        }
        let first = *by_bytes.entry(fx.ivf_sha256.as_str()).or_insert(fx);
        if first.features != fx.features
            && first.features.iter().collect::<BTreeSet<_>>() != fx.features.iter().collect()
        {
            bail!(
                "fixtures {} and {} are byte-identical but claim different features",
                first.id,
                fx.id
            );
        }
        for h in [&fx.ivf_sha256, &fx.avm_raw_sha256] {
            if !is_sha256_hex(h, false) {
                bail!("fixture {}: bad sha256 {h:?}", fx.id);
            }
        }
        for f in &fx.features {
            if !caps.contains(f.as_str()) {
                bail!("fixture {}: unknown feature {f:?}", fx.id);
            }
        }
        let bytes = std::fs::read(vectors.join(format!("{}.ivf", fx.id)))
            .with_context(|| format!("fixture {}: read .ivf", fx.id))?;
        if sha256_hex(&bytes) != fx.ivf_sha256 {
            bail!("fixture {}: ivf_sha256 mismatch", fx.id);
        }
    }
    let committed: Vec<String> = std::fs::read_dir(&vectors)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            (p.extension().and_then(|x| x.to_str()) == Some("ivf"))
                .then(|| {
                    p.file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| !ids.contains(*s))
                        .map(str::to_owned)
                })
                .flatten()
        })
        .collect();
    if !committed.is_empty() {
        bail!("valid .ivf missing from {MANIFEST}: {committed:?}");
    }
    eprintln!(
        "decoder-fixtures verify: ok ({} strict fixtures; {} capabilities)",
        m.fixture.len(),
        caps.len()
    );
    Ok(())
}

pub(crate) fn run_coverage(root: &Path) -> Result<()> {
    let (m, tax) = load_fixtures(root)?;
    let path = root.join(COVERAGE_DOC);
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let mut by_feat: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for fx in &m.fixture {
        for f in &fx.features {
            by_feat.entry(f).or_default().push(&fx.id);
        }
    }
    for v in by_feat.values_mut() {
        v.sort_unstable();
    }
    let mut out = format!(
        "<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->\n\
         <!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->\n\n\
         # Decoder-oracle coverage\n\nGenerated from `{MANIFEST}` + `{TAXONOMY}` by `cargo xtask decoder-fixtures coverage`. Do not edit by hand.\n\n\
         Corpus: {} strict fixtures. Taxonomy: {} capabilities.\n\n\
         ## Capability coverage\n\n| Category | Capability | Status | Spec | Fixtures |\n|---|---|---|---|---|\n",
        m.fixture.len(),
        tax.capability.len()
    );
    let mut counts: BTreeMap<&str, u32> = BTreeMap::new();
    for cap in &tax.capability {
        let fxs = by_feat.get(cap.id.as_str()).map_or(&[][..], Vec::as_slice);
        let state = if !cap.fixtureable {
            "not_fixtureable_with_avm_encoder"
        } else if !fxs.is_empty() {
            "covered"
        } else {
            "not covered"
        };
        *counts.entry(state).or_default() += 1;
        let cell = if fxs.is_empty() {
            "—".to_owned()
        } else {
            fxs.join("<br>")
        };
        let spec = if cap.spec_sections.is_empty() {
            "—".to_owned()
        } else {
            cap.spec_sections.join(", ")
        };
        let _ = writeln!(
            out,
            "| `{}` | {} | {state} | {spec} | {cell} |",
            cap.category, cap.name
        );
    }
    out.push_str("\n## Coverage counts\n\n| Status | Capabilities |\n|---|---:|\n");
    for (label, count) in &counts {
        let _ = writeln!(out, "| {label} | {count} |");
    }
    write_bytes(&path, out)?;
    eprintln!("decoder-fixtures coverage: wrote {COVERAGE_DOC}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_rejects_obsolete_fields() {
        let text = format!(
            "id=\"a\"\nfeatures=[]\nivf_sha256=\"0\"\navm_raw_sha256=\"1\"\n{} = \"old\"\n",
            concat!("sta", "tus")
        );
        assert!(
            toml::from_str::<Fixture>(&text)
                .err()
                .unwrap()
                .to_string()
                .contains("unknown field")
        );
    }
}
