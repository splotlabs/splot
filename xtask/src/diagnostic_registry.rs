// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `check-diagnostic-registry`: enforce that diagnostic registry docs match emitted rule-id literals (`XTASK-DIAGNOSTIC-REGISTRY`).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context as _, Result, bail};

use crate::comment_density::is_generated_source;
use crate::util::{
    collect_files, display_path, extract_marker_region, extract_rust_strings, fail_if_nonempty,
    is_scoped_diagnostic_id, read_text,
};

pub(crate) const DOC: &str = "docs/DIAGNOSTICS.md";
pub(crate) const VALIDATOR_BEGIN: &str = "<!-- validator-diagnostics-registry:begin -->";
pub(crate) const VALIDATOR_END: &str = "<!-- validator-diagnostics-registry:end -->";

type Reg = (
    &'static str,
    &'static [&'static str],
    &'static str,
    &'static str,
    Option<&'static str>,
    bool,
);
const REGISTRIES: &[Reg] = &[
    (
        "validator",
        &["crates/splot-validate/src"],
        VALIDATOR_BEGIN,
        VALIDATOR_END,
        None,
        true,
    ),
    (
        "decoder",
        &[
            "crates/splot-cli/src/commands/decode.rs",
            "crates/splot-decode/src",
        ],
        "<!-- decoder-diagnostics-registry:begin -->",
        "<!-- decoder-diagnostics-registry:end -->",
        Some("decode/"),
        false,
    ),
];

pub(crate) fn check_diagnostic_registry(root: &Path) -> Result<()> {
    let probs: Vec<String> = REGISTRIES
        .iter()
        .filter_map(|r| check_one(root, r).err().map(|e| e.to_string()))
        .collect();
    fail_if_nonempty("", &probs, "diagnostic registry out of sync")
}

fn check_one(root: &Path, r: &Reg) -> Result<()> {
    let (owner, roots, begin, end, _, _) = *r;
    let emitted = emitted_ids_for(root, r)?;
    let doc = read_text(&root.join(DOC))?;
    let region = extract_marker_region(&doc, begin, end).with_context(|| format!("in {DOC}"))?;
    let documented = backtick_ids_for(r, region)?;
    let undoc: Vec<_> = emitted.difference(&documented).cloned().collect();
    let unemit: Vec<_> = documented.difference(&emitted).cloned().collect();
    if undoc.is_empty() && unemit.is_empty() {
        eprintln!(
            "check-diagnostic-registry: {owner} ok ({} ids)",
            emitted.len()
        );
        return Ok(());
    }
    let srcs = roots.join(", ");
    for id in &undoc {
        eprintln!("diagnostic registry: {owner} `{id}` in {srcs} missing from {DOC}");
    }
    for id in &unemit {
        eprintln!("diagnostic registry: {owner} `{id}` in {DOC} missing from {srcs}");
    }
    bail!(
        "{owner} diagnostic registry out of sync: {} undocumented, {} unemitted; update {DOC}",
        undoc.len(),
        unemit.len()
    )
}

fn emitted_ids_for(root: &Path, r: &Reg) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for rel in r.1 {
        let src = root.join(rel);
        if !src.exists() {
            bail!("{} source root missing: {}", r.0, display_path(root, &src));
        }
        let files = if src.is_file() {
            vec![src.clone()]
        } else {
            collect_files(&src, &["rs"])?
        };
        for path in files {
            if r.5 && src.is_dir() && is_standalone_test(&src, &path) {
                continue;
            }
            let text = read_text(&path)?;
            if is_generated_source(&text) {
                continue;
            }
            let origin = format!("source {}", display_path(root, &path));
            for lit in extract_rust_strings(strip_test_modules(&text), true) {
                if accepts(r, &lit, &origin)? {
                    ids.insert(lit);
                }
            }
        }
    }
    Ok(ids)
}

fn is_standalone_test(src_root: &Path, path: &Path) -> bool {
    path.strip_prefix(src_root)
        .unwrap_or(path)
        .components()
        .any(|c| c.as_os_str() == "tests")
}

fn accepts(r: &Reg, s: &str, origin: &str) -> Result<bool> {
    if !is_scoped_diagnostic_id(s) {
        return Ok(false);
    }
    if let Some(p) = r.4
        && !s.starts_with(p)
    {
        bail!(
            "{} diagnostic registry: rule id `{s}` in {origin} must use `{p}` prefix",
            r.0
        );
    }
    Ok(true)
}

fn strip_test_modules(text: &str) -> &str {
    let (mut off, mut pending) = (0usize, None::<usize>);
    for line in text.split_inclusive('\n') {
        let t = line.trim();
        if let Some(start) = pending {
            if !t.is_empty() && !t.starts_with("#[") {
                if (t.starts_with("mod ") || t.starts_with("pub mod ")) && !t.ends_with(';') {
                    return &text[..start];
                }
                pending = None;
            }
        } else if t == "#[cfg(test)]" {
            pending = Some(off);
        }
        off += line.len();
    }
    text
}

fn backtick_ids_for(r: &Reg, mut rest: &str) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    while let Some((_, after)) = rest.split_once('`') {
        let Some((id, tail)) = after.split_once('`') else {
            break;
        };
        if accepts(r, id, DOC)? {
            ids.insert(id.to_owned());
        }
        rest = tail;
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TestDir;

    fn ids(code: &str) -> Vec<String> {
        extract_rust_strings(code, true)
    }

    #[test]
    fn scanner_and_strip_test_modules() {
        for (c, exp) in [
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
            assert_eq!(ids(c), exp, "{c}");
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
        let val = &REGISTRIES[0];
        for g in [
            "ops/inherited-op-index-out-of-range",
            "bitstream/parse-error",
        ] {
            assert!(accepts(val, g, "t").unwrap());
        }
        for b in [
            "sequence-header/timing-",
            "parse-error",
            "a/b/c",
            "Ops/Foo",
            "ops//foo",
        ] {
            assert!(!accepts(val, b, "t").unwrap());
        }
        let (b, e) = (val.2, val.3);
        let doc = format!("x `ops/before`\n{b}\n`ops/foo` `brt/bar`\n{e}\ny `ops/after`\n");
        let got = backtick_ids_for(val, extract_marker_region(&doc, b, e).unwrap()).unwrap();
        assert_eq!(got, BTreeSet::from(["brt/bar".into(), "ops/foo".into()]));
        let row = format!("{b}\n| `ops/foo` | error | 6.10.2 | syntax |\n{e}\n");
        let got = backtick_ids_for(val, extract_marker_region(&row, b, e).unwrap()).unwrap();
        assert_eq!(got, BTreeSet::from(["ops/foo".into()]));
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
    }

    #[test]
    fn decoder_registry_and_real_validate_source() {
        let (val, dec) = (&REGISTRIES[0], &REGISTRIES[1]);
        let dir = TestDir::new("decoder-reg", &[("crates/splot-decode/src/.keep", "")]);
        let w = |src: &str, rows: &str| {
            dir.write(dec.1[0], src);
            dir.write(DOC, format!("{}\n{rows}\n{}\n", dec.2, dec.3));
        };
        w(
            r#"const R: &str = "decode/unsupported-feature";"#,
            "`decode/unsupported-feature`",
        );
        check_one(&dir, dec).unwrap();
        for (src, rows, ns) in [
            (
                r#"const R: &str = "decode/resource-limit";"#,
                "`decode/unsupported-feature`",
                &["1 undocumented", "1 unemitted"][..],
            ),
            (
                r#"const R: &str = "decode/unsupported-feature";"#,
                "`decode/unsupported-feature` `decode/resource-limit`",
                &["0 undocumented", "1 unemitted"],
            ),
            (
                r#"const R: &str = "validator/not-decoder";"#,
                "",
                &["validator/not-decoder", "must use `decode/` prefix"],
            ),
            (
                r#"const R: &str = "decode/unsupported-feature";"#,
                "`decode/unsupported-feature` `validator/not-decoder`",
                &["validator/not-decoder", "must use `decode/` prefix"],
            ),
        ] {
            w(src, rows);
            let msg = check_one(&dir, dec).unwrap_err().to_string();
            for n in ns {
                assert!(msg.contains(n), "expected `{n}` in `{msg}`");
            }
        }
        let split = TestDir::new(
            "split-tests",
            &[
                (
                    "crates/splot-validate/src/real.rs",
                    r#"fn real() { d("ops/real"); }"#,
                ),
                (
                    "crates/splot-validate/src/validator/tests/fake.rs",
                    r#"fn t() { d("ops/test-only"); }"#,
                ),
            ],
        );
        assert_eq!(
            emitted_ids_for(&split, val).unwrap(),
            BTreeSet::from(["ops/real".into()])
        );
        let p = Path::new("crates/splot-validate/src");
        assert!(is_standalone_test(p, &p.join("validator/tests/fake.rs")));
        assert!(!is_standalone_test(p, &p.join("contest/fake.rs")));
        let emitted = emitted_ids_for(&crate::workspace_root().unwrap(), val).unwrap();
        assert!(emitted.contains("bitstream/parse-error") && emitted.len() >= 120);
        assert!(emitted.contains("ops/inherited-op-index-out-of-range"));
        assert!(!emitted.contains("obu-header/x") && !emitted.contains("sequence-header/timing-"));
    }
}
