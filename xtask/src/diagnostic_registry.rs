// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `check-diagnostic-registry`: enforce that diagnostic registry docs match emitted rule-id literals (`XTASK-DIAGNOSTIC-REGISTRY`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result, bail};

use crate::comment_density::is_generated_source;
use crate::feature_status::is_diagnostic_id;
use crate::util::{
    collect_files, display_path, extract_marker_region, extract_rust_strings, fail_if_nonempty,
    read_text,
};

const DIAGNOSTICS_DOC: &str = "docs/DIAGNOSTICS.md";

struct RegistryConfig {
    owner: &'static str,
    source_roots: &'static [&'static str],
    doc: &'static str,
    begin_marker: &'static str,
    end_marker: &'static str,
    required_prefix: Option<&'static str>,
    skip_standalone_tests: bool,
}

const VALIDATOR_REGISTRY: RegistryConfig = RegistryConfig {
    owner: "validator",
    source_roots: &["crates/splot-validate/src"],
    doc: DIAGNOSTICS_DOC,
    begin_marker: "<!-- validator-diagnostics-registry:begin -->",
    end_marker: "<!-- validator-diagnostics-registry:end -->",
    required_prefix: None,
    skip_standalone_tests: true,
};

const DECODER_REGISTRY: RegistryConfig = RegistryConfig {
    owner: "decoder",
    source_roots: &[
        "crates/splot-cli/src/commands/decode.rs",
        "crates/splot-decode/src",
    ],
    doc: DIAGNOSTICS_DOC,
    begin_marker: "<!-- decoder-diagnostics-registry:begin -->",
    end_marker: "<!-- decoder-diagnostics-registry:end -->",
    required_prefix: Some("decode/"),
    skip_standalone_tests: false,
};

const REGISTRIES: &[RegistryConfig] = &[VALIDATOR_REGISTRY, DECODER_REGISTRY];

/// Entry point for `cargo xtask check-diagnostic-registry`.
pub(crate) fn check_diagnostic_registry(root: &Path) -> Result<()> {
    let problems: Vec<String> = REGISTRIES
        .iter()
        .filter_map(|r| check_one_registry(root, r).err().map(|e| e.to_string()))
        .collect();
    fail_if_nonempty("", &problems, "diagnostic registry out of sync")
}

fn check_one_registry(root: &Path, registry: &RegistryConfig) -> Result<()> {
    let emitted = emitted_ids_for(root, registry)?;
    let documented = documented_ids_for(root, registry)?;
    let (undocumented, unemitted) = classify(&emitted, &documented);
    if undocumented.is_empty() && unemitted.is_empty() {
        eprintln!(
            "check-diagnostic-registry: {} ok ({} ids)",
            registry.owner,
            emitted.len()
        );
        return Ok(());
    }
    let sources = registry.source_roots.join(", ");
    for id in &undocumented {
        eprintln!(
            "diagnostic registry: {} rule id `{id}` is present in {sources} but not documented between the registry markers in {}",
            registry.owner, registry.doc
        );
    }
    for id in &unemitted {
        eprintln!(
            "diagnostic registry: {} rule id `{id}` is documented in {} but not present in {sources} source",
            registry.owner, registry.doc
        );
    }
    bail!(
        "{} diagnostic registry out of sync: {} undocumented, {} unemitted; update the registry tables in {} (between the markers) or the source",
        registry.owner,
        undocumented.len(),
        unemitted.len(),
        registry.doc
    )
}

fn classify(
    emitted: &BTreeSet<String>,
    documented: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    (
        emitted.difference(documented).cloned().collect(),
        documented.difference(emitted).cloned().collect(),
    )
}

fn emitted_ids_for(root: &Path, registry: &RegistryConfig) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for rel_root in registry.source_roots {
        let source_root = root.join(rel_root);
        if !source_root.exists() {
            bail!(
                "{} diagnostic source root does not exist: {}",
                registry.owner,
                display_path(root, &source_root)
            );
        }
        let files = if source_root.is_file() {
            vec![source_root.clone()]
        } else {
            collect_files(&source_root, &["rs"])?
        };
        for path in files {
            if registry.skip_standalone_tests
                && source_root.is_dir()
                && is_standalone_test_source(&source_root, &path)
            {
                continue;
            }
            let text = read_text(&path)?;
            if is_generated_source(&text) {
                continue;
            }
            let origin = format!("source {}", display_path(root, &path));
            for literal in extract_rust_strings(strip_test_modules(&text), true) {
                if accepts_registry_id(registry, &literal, &origin)? {
                    ids.insert(literal);
                }
            }
        }
    }
    Ok(ids)
}

fn is_standalone_test_source(src_root: &Path, path: &Path) -> bool {
    path.strip_prefix(src_root)
        .unwrap_or(path)
        .components()
        .any(|c| c.as_os_str().to_str() == Some("tests"))
}

fn documented_ids_for(root: &Path, registry: &RegistryConfig) -> Result<BTreeSet<String>> {
    let text = read_text(&root.join(registry.doc))?;
    let region = extract_marker_region(&text, registry.begin_marker, registry.end_marker)
        .with_context(|| format!("in {}", registry.doc))?;
    backtick_ids_for(registry, region)
}

fn is_registry_id(s: &str) -> bool {
    is_diagnostic_id(s) && s.matches('/').count() == 1
}

fn accepts_registry_id(registry: &RegistryConfig, s: &str, origin: &str) -> Result<bool> {
    if !is_registry_id(s) {
        return Ok(false);
    }
    if let Some(prefix) = registry.required_prefix
        && !s.starts_with(prefix)
    {
        bail!(
            "{} diagnostic registry: rule id `{s}` in {origin} must use `{prefix}` prefix",
            registry.owner
        );
    }
    Ok(true)
}

/// Returns the slice of `text` before the first inline top-level `#[cfg(test)]` module.
pub(crate) fn strip_test_modules(text: &str) -> &str {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        lines.push((start, line));
        start += line.len();
    }
    for (i, &(offset, line)) in lines.iter().enumerate() {
        if line.trim() != "#[cfg(test)]" {
            continue;
        }
        for &(_, next) in &lines[i + 1..] {
            let trimmed = next.trim();
            if trimmed.is_empty() || trimmed.starts_with("#[") {
                continue;
            }
            if (trimmed.starts_with("mod ") || trimmed.starts_with("pub mod "))
                && !trimmed.ends_with(';')
            {
                return &text[..offset];
            }
            break;
        }
    }
    text
}

fn backtick_ids_for(registry: &RegistryConfig, region: &str) -> Result<BTreeSet<String>> {
    let (mut ids, mut rest) = (BTreeSet::new(), region);
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        let token = &after[..close];
        if accepts_registry_id(registry, token, registry.doc)? {
            ids.insert(token.to_owned());
        }
        rest = &after[close + 1..];
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::temp_root;

    fn ids(code: &str) -> Vec<String> {
        extract_rust_strings(code, true)
    }

    fn write_decoder_fixture(root: &Path, source: &str, rows: &str) {
        let src = root.join(DECODER_REGISTRY.source_roots[0]);
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(src, source).unwrap();
        for dir in &DECODER_REGISTRY.source_roots[1..] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let doc = root.join(DIAGNOSTICS_DOC);
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        std::fs::write(
            doc,
            format!(
                "{}\n{rows}\n{}\n",
                DECODER_REGISTRY.begin_marker, DECODER_REGISTRY.end_marker
            ),
        )
        .unwrap();
    }

    #[test]
    fn scanner_and_strip_test_modules() {
        for (code, expected) in [
            (r#"d("ops/foo"); d("brt/bar");"#, vec!["ops/foo", "brt/bar"]),
            ("// \"ops/foo\"\nd(\"brt/bar\");", vec!["brt/bar"]),
            ("/// see \"ops/foo\"\nd(\"brt/bar\");", vec!["brt/bar"]),
            (
                "/* a \"ops/foo\" /* b \"brt/bar\" */ c */ d(\"qm/baz\");",
                vec!["qm/baz"],
            ),
            (r#"d("http://x"); d("a/*b");"#, vec!["http://x", "a/*b"]),
            (
                r#"match c { '"' => d("ops/foo"), _ => () }"#,
                vec!["ops/foo"],
            ),
            (r#"if c == '/' { d("ops/foo"); }"#, vec!["ops/foo"]),
        ] {
            assert_eq!(ids(code), expected, "{code}");
        }
        let esc = ids(r#"d("a\"b"); d("ops/foo");"#);
        assert!(esc.len() == 2 && esc.contains(&"ops/foo".to_owned()));
        for src in [
            "fn real() { d(\"ops/foo\"); }\n#[cfg(test)]\nmod tests {\n  fn t() { d(\"ops/test\"); }\n}\n",
            "fn real() { d(\"ops/foo\"); }\n#[cfg(test)]\n#[allow(clippy::unwrap_used)]\nmod tests {\n  fn t() { d(\"ops/test\"); }\n}\n",
            "#[cfg(test)]\nfn helper() {}\nfn real() { d(\"ops/foo\"); }\n",
            "#[cfg(test)]\nmod tests;\nfn real() { d(\"ops/foo\"); }\n",
        ] {
            assert_eq!(ids(strip_test_modules(src)), ["ops/foo"], "{src}");
        }
    }

    #[test]
    fn grammar_regions_generated_and_classify() {
        for good in [
            "ops/inherited-op-index-out-of-range",
            "bitstream/parse-error",
        ] {
            assert!(is_registry_id(good));
        }
        for bad in [
            "sequence-header/timing-",
            "parse-error",
            "a/b/c",
            "Ops/Foo",
            "ops//foo",
        ] {
            assert!(!is_registry_id(bad));
        }
        let (b, e) = (
            VALIDATOR_REGISTRY.begin_marker,
            VALIDATOR_REGISTRY.end_marker,
        );
        let doc = format!("x `ops/before`\n{b}\n`ops/foo` `brt/bar`\n{e}\ny `ops/after`\n");
        let found = backtick_ids_for(
            &VALIDATOR_REGISTRY,
            extract_marker_region(&doc, b, e).unwrap(),
        )
        .unwrap();
        assert_eq!(
            found,
            BTreeSet::from(["brt/bar".to_owned(), "ops/foo".to_owned()])
        );
        let row_doc = format!("{b}\n| `ops/foo` | error | 6.10.2 | syntax thing |\n{e}\n");
        assert_eq!(
            backtick_ids_for(
                &VALIDATOR_REGISTRY,
                extract_marker_region(&row_doc, b, e).unwrap()
            )
            .unwrap(),
            BTreeSet::from(["ops/foo".to_owned()])
        );
        for bad in [
            "no markers",
            &format!("{b}\nonly begin"),
            &format!("{b}\n`a/x`\n{e}\n{b}\n"),
        ] {
            assert!(extract_marker_region(bad, b, e).is_err());
        }
        assert!(is_generated_source(
            "// SPDX-License-Identifier: x\n//! @generated by `cargo xtask gen-explain`\n"
        ));
        assert!(!is_generated_source("fn f() { d(\"ops/foo\"); }\n"));
        let a = BTreeSet::from(["a/x".to_owned(), "a/y".to_owned()]);
        let c = BTreeSet::from(["a/y".to_owned(), "a/z".to_owned()]);
        assert_eq!(
            classify(&a, &c),
            (vec!["a/x".to_owned()], vec!["a/z".to_owned()])
        );
        let (undoc, unemit) = classify(&a, &a);
        assert!(undoc.is_empty() && unemit.is_empty());
    }

    #[test]
    fn decoder_registry_and_real_validate_source() {
        let root = temp_root("decoder-reg").unwrap();
        write_decoder_fixture(
            &root,
            r#"const R: &str = "decode/unsupported-feature";"#,
            "`decode/unsupported-feature`",
        );
        check_one_registry(&root, &DECODER_REGISTRY).unwrap();
        for (src, rows, needles) in [
            (
                r#"const R: &str = "decode/resource-limit";"#,
                "`decode/unsupported-feature`",
                &["1 undocumented", "1 unemitted"][..],
            ),
            (
                r#"const R: &str = "decode/unsupported-feature";"#,
                "`decode/unsupported-feature` `decode/resource-limit`",
                &["0 undocumented", "1 unemitted"][..],
            ),
            (
                r#"const R: &str = "validator/not-decoder";"#,
                "",
                &["validator/not-decoder", "must use `decode/` prefix"][..],
            ),
            (
                r#"const R: &str = "decode/unsupported-feature";"#,
                "`decode/unsupported-feature` `validator/not-decoder`",
                &["validator/not-decoder", "must use `decode/` prefix"][..],
            ),
        ] {
            write_decoder_fixture(&root, src, rows);
            let msg = check_one_registry(&root, &DECODER_REGISTRY)
                .unwrap_err()
                .to_string();
            for n in needles {
                assert!(msg.contains(n), "expected `{n}` in `{msg}`");
            }
        }
        std::fs::remove_dir_all(&root).unwrap();

        let split = temp_root("split-tests").unwrap();
        let src = split.join(VALIDATOR_REGISTRY.source_roots[0]);
        std::fs::create_dir_all(src.join("validator/tests")).unwrap();
        std::fs::write(src.join("real.rs"), r#"fn real() { d("ops/real"); }"#).unwrap();
        std::fs::write(
            src.join("validator/tests/fake.rs"),
            r#"fn t() { d("ops/test-only"); }"#,
        )
        .unwrap();
        assert_eq!(
            emitted_ids_for(&split, &VALIDATOR_REGISTRY).unwrap(),
            BTreeSet::from(["ops/real".to_owned()])
        );
        std::fs::remove_dir_all(&split).unwrap();

        let p = Path::new("crates/splot-validate/src");
        assert!(is_standalone_test_source(
            p,
            &p.join("validator/tests/fake.rs")
        ));
        assert!(!is_standalone_test_source(p, &p.join("contest/fake.rs")));

        let emitted =
            emitted_ids_for(&crate::workspace_root().unwrap(), &VALIDATOR_REGISTRY).unwrap();
        assert!(emitted.contains("bitstream/parse-error"));
        assert!(emitted.contains("ops/inherited-op-index-out-of-range"));
        assert!(emitted.len() >= 120);
        assert!(!emitted.contains("obu-header/x") && !emitted.contains("sequence-header/timing-"));
    }
}
