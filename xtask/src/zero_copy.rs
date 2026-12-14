// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Zero-copy media-buffer policy check (`INFRA-ZERO-COPY-MEDIA-POLICY`).

use std::path::Path;

use anyhow::Result;

use crate::concurrency_policy::{CrateManifestInfo, collect_crate_manifest_info};
use crate::util::{report_policy_violations, visit_crate_sources};

const BANNED_BYTE_CRATES: &[&str] = &[
    "zerocopy",
    "bytes",
    "bytemuck",
    "safe-transmute",
    "rkyv",
    "memmap2",
    "smallvec",
    "arrayvec",
];
const AUDITED_UNSAFE_MEDIA_MODULES: &[&str] = &[
    "crates/splot-recon/src/plane_buf.rs",
    "crates/splot-recon/src/gather.rs",
    "crates/splot-recon/src/subpel_mc/eight_bit/neon/dot.rs",
    "crates/splot-recon/src/warp_prediction/eight_bit.rs",
    "crates/splot-decode/src/pipeline/frame_progress.rs",
];
const MEDIA_TYPE_NAMES: &[&str] = &[
    "Plane",
    "FramePlanes",
    "DecodedFrame",
    "CurrentFrameWorkspace",
    "CurrentFramePlane",
    "ReferenceFrameStore",
    "SharedFrame",
    "Frame",
    "CurrentFrame",
    "ReferenceFrame",
    "FrameStore",
    "LookaheadFrame",
    "FrameBuffer",
    "SampleBuffer",
    "PixelBuffer",
    "Workspace",
    "Reconstruction",
];
const SUSPICIOUS_CLONE_BINDINGS: &[&str] = &[
    "frame",
    "ref_frame",
    "reference",
    "plane",
    "samples",
    "pixels",
    "buffer",
    "workspace",
    "lookahead",
    "current",
    "decoded",
    "recon",
];
const SAMPLE_COPY_NEEDLES: &[(&str, &str)] = &[
    (".to_vec(", ".to_vec()"),
    (".to_owned(", ".to_owned()"),
    (".into_vec(", ".into_vec()"),
    (".copy_within(", ".copy_within()"),
    ("Vec::from(&", "Vec::from(&…)"),
    ("extend_from_slice", "extend_from_slice"),
    ("copy_from_slice", "copy_from_slice"),
    ("clone_from_slice", "clone_from_slice"),
];
const VAGUE_MARKER_REASONS: &[&str] = &["temporary", "fix", "needed", "convenience", "todo"];
const MARKER_TOKEN: &str = "splot-copy-ok";
const RECON_SRC: &str = "crates/splot-recon/src/";

#[derive(Clone, Copy, Eq, PartialEq)]
enum MarkerStatus {
    Missing,
    Vague,
    Specific,
}

fn is_media_crate_src(path: &str) -> bool {
    path.starts_with(RECON_SRC)
        || path.starts_with("crates/splot-decode/src/")
        || path.starts_with("crates/splot-encode/src/")
}

fn marker_in_text(text: &str) -> Option<MarkerStatus> {
    let comment = &text[text.find("//")?..];
    let after = &comment[comment.find(MARKER_TOKEN)? + MARKER_TOKEN.len()..];
    match after.strip_prefix(':') {
        None => Some(MarkerStatus::Vague),
        Some(r) => {
            let low = r.trim().to_ascii_lowercase();
            Some(
                if low.is_empty()
                    || VAGUE_MARKER_REASONS.contains(&low.as_str())
                    || low.starts_with("todo")
                {
                    MarkerStatus::Vague
                } else {
                    MarkerStatus::Specific
                },
            )
        }
    }
}

fn check_marked_copy(
    sources: &[&str],
    i: usize,
    path: &str,
    what: &str,
    violations: &mut Vec<String>,
) {
    let mut best = MarkerStatus::Missing;
    for line in &sources[i.saturating_sub(2)..=i] {
        if let Some(s) = marker_in_text(line) {
            if s == MarkerStatus::Specific {
                return;
            }
            best = s;
        }
    }
    let loc = format!("{path}:{}", i + 1);
    violations.push(if best == MarkerStatus::Vague {
        format!("{loc}: vague `{MARKER_TOKEN}` marker for {what}; name the specific materialization boundary")
    } else {
        format!(
            "{loc}: {what}; add a specific `{MARKER_TOKEN}: <reason>` marker only if this is an \
             intentional materialization boundary"
        )
    });
}

fn collapse_space_before_parens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '(' {
            while matches!(out.chars().last(), Some(' ' | '\t')) {
                out.pop();
            }
        }
        out.push(c);
    }
    out
}

fn derive_has(block: &str, traits: &[&str]) -> bool {
    let mut rest = block;
    while let Some(pos) = rest.find("derive(") {
        let after = &rest[pos + 7..];
        let (mut depth, mut end) = (1i32, after.len());
        for (k, c) in after.char_indices() {
            depth += i32::from(c == '(') - i32::from(c == ')');
            if depth == 0 {
                end = k;
                break;
            }
        }
        if after[..end]
            .split(|c: char| c == ',' || c.is_whitespace())
            .any(|t| traits.contains(&t.rsplit("::").next().unwrap_or(t)))
        {
            return true;
        }
        rest = after.get(end..).unwrap_or("");
    }
    false
}

fn ident_prefix(s: &str) -> Option<&str> {
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    (end > 0).then(|| &s[..end])
}

fn declared_type_name(text: &str) -> Option<&str> {
    let mut t = text.trim_start();
    for p in ["pub(crate) ", "pub(super) ", "pub ", "pub(in crate) "] {
        if let Some(rest) = t.strip_prefix(p) {
            t = rest.trim_start();
            break;
        }
    }
    ["struct ", "enum ", "union "]
        .into_iter()
        .find_map(|kw| t.strip_prefix(kw).and_then(ident_prefix))
}

fn check_dependencies(crates: &[CrateManifestInfo]) -> Vec<String> {
    crates
        .iter()
        .flat_map(|k| {
            k.direct_deps
                .iter()
                .filter(|d| BANNED_BYTE_CRATES.contains(&d.as_str()))
                .map(move |d| {
                    format!(
                        "{}: banned byte/transmute crate `{d}`; use splot views",
                        k.name
                    )
                })
        })
        .collect()
}

fn check_source(path: &str, sources: &[&str]) -> Vec<String> {
    let mut violations = Vec::new();
    let (media, recon) = (is_media_crate_src(path), path.starts_with(RECON_SRC));
    let audited = AUDITED_UNSAFE_MEDIA_MODULES.contains(&path);
    for (i, &text) in sources.iter().enumerate() {
        if text.trim_start().starts_with("//") {
            continue;
        }
        let n = i + 1;
        let scan = collapse_space_before_parens(text);
        if let Some(name) = declared_type_name(text)
            && MEDIA_TYPE_NAMES.contains(&name)
            && derive_has(&attribute_block_above(sources, i), &["Clone"])
        {
            violations.push(format!(
                "{path}:{n}: `Clone` derive on media-storage type `{name}`; remove it (borrow a view or share via `SharedFrame` instead)"
            ));
        }
        if let Some(name) = text
            .trim_start()
            .starts_with("impl")
            .then(|| {
                text.find("Clone for ")
                    .and_then(|p| ident_prefix(text[p + 10..].trim_start()))
            })
            .flatten()
            && MEDIA_TYPE_NAMES.contains(&name)
        {
            violations.push(format!(
                "{path}:{n}: `impl Clone for {name}` duplicates media storage; remove it (share via `SharedFrame` instead)"
            ));
        }
        for (pos, _) in scan.match_indices(".clone(") {
            let b = scan.as_bytes();
            let mut s = pos;
            while s > 0 && (b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_') {
                s -= 1;
            }
            let recv = &scan[s..pos];
            if SUSPICIOUS_CLONE_BINDINGS.contains(&recv) {
                check_marked_copy(
                    sources,
                    i,
                    path,
                    &format!("suspicious media copy: `{recv}.clone()`"),
                    &mut violations,
                );
            }
        }
        if text.contains("make_mut") {
            violations.push(format!(
                "{path}:{n}: `make_mut` copy-on-write on shared storage is banned; never mutate shared frame storage in place"
            ));
        }
        let audited_unsafe = audited
            && sources[i.saturating_sub(2)..(i + 3).min(sources.len())]
                .iter()
                .any(|l| {
                    l.find("//")
                        .or_else(|| l.find("/*"))
                        .is_some_and(|c| l[c..].to_ascii_lowercase().contains("safety:"))
                });
        if (text.contains("unsafe ") || text.contains("unsafe{") || text.trim() == "unsafe")
            && !audited_unsafe
        {
            violations.push(format!(
                "{path}:{n}: `unsafe` is banned (workspace `unsafe_code = \"forbid\"`); do not reinterpret bytes as samples"
            ));
        }
        if text.contains("transmute") {
            violations.push(format!(
                "{path}:{n}: `transmute` is banned; convert through a validated domain type"
            ));
        }
        if text.contains("from_raw_parts") && !audited_unsafe {
            violations.push(format!(
                "{path}:{n}: `from_raw_parts` is banned; build views from safe slices"
            ));
        }
        if recon {
            for (needle, shown) in SAMPLE_COPY_NEEDLES {
                if scan.contains(needle) {
                    check_marked_copy(
                        sources,
                        i,
                        path,
                        &format!("suspicious media copy: `{shown}`"),
                        &mut violations,
                    );
                }
            }
        }
        if media && scan.contains("include!(") {
            violations.push(format!("{path}:{n}: `include!` is banned in media crates (it can hide a copy from this scan)"));
        }
    }
    violations
}

fn attribute_block_above(sources: &[&str], i: usize) -> String {
    let (mut lines, mut depth) = (Vec::new(), 0i32);
    for &text in sources[..i].iter().rev() {
        let t = text.trim_start();
        let closers = (text.matches(']').count() + text.matches(')').count()) as i32;
        let openers = (text.matches('[').count() + text.matches('(').count()) as i32;
        let is_attr = depth > 0 || t.starts_with("#[") || closers > openers;
        let is_comment = t.starts_with("//");
        if !(is_attr || is_comment || t.is_empty()) {
            break;
        }
        if is_attr && !is_comment {
            lines.push(text);
        }
        depth = (depth + closers - openers).max(0);
    }
    lines.reverse();
    lines.join("\n")
}

/// Checks the workspace against the zero-copy media-buffer policy.
pub(crate) fn check_zero_copy_policy(root: &Path) -> Result<()> {
    let mut violations = check_dependencies(&collect_crate_manifest_info(root)?);
    visit_crate_sources(
        root,
        |p| is_media_crate_src(p) || p.starts_with("crates/splot-core/src/"),
        |path, text| violations.extend(check_source(path, &text.lines().collect::<Vec<_>>())),
    )?;
    report_policy_violations("check-zero-copy-policy", violations)
}

#[cfg(test)]
mod tests {
    use super::*;
    const RECON: &str = "crates/splot-recon/src/x.rs";
    const CORE: &str = "crates/splot-core/src/x.rs";
    const DECODE: &str = "crates/splot-decode/src/x.rs";

    #[test]
    fn zero_copy_policy_rules_and_real_repo() {
        for dep in ["bytemuck", "bytes", "rkyv", "smallvec", "zerocopy"] {
            let v = check_dependencies(&[CrateManifestInfo {
                name: "splot-core".to_owned(),
                direct_deps: vec![dep.to_owned()],
            }]);
            assert!(v.iter().any(|m| m.contains(dep)), "{dep}: {v:?}");
        }
        for (lines, needle) in [
            (
                &["#[derive(Clone, Debug)]", "pub struct DecodedFrame<T> {"][..],
                "DecodedFrame",
            ),
            (
                &[
                    "#[derive(",
                    "    Clone, Copy,",
                    ")]",
                    "pub struct DecodedFrame<T> {",
                ][..],
                "DecodedFrame",
            ),
            (
                &["#[derive(Clone, Debug)]", "pub struct SharedFrame<T> {"][..],
                "SharedFrame",
            ),
            (
                &["impl<T> Clone for Plane<T> {"][..],
                "impl Clone for Plane",
            ),
            (&["    let copy = frame.clone();"][..], "frame.clone()"),
            (&["    Arc::make_mut(&mut frame_arc);"][..], "make_mut"),
            (&["include!(\"x_tests.rs\");"][..], "include!"),
            (
                &[
                    "    // splot-copy-ok: convenience",
                    "    let v = samples.to_vec();",
                ][..],
                "vague",
            ),
            (
                &["    let v = samples.to_vec(); // splot-copy-ok"][..],
                "vague",
            ),
            (
                &[
                    "    // splot-copy-ok: ok",
                    "    let _a = 0;",
                    "    let _b = 0;",
                    "    let v = samples.to_vec();",
                ][..],
                "splot-copy-ok",
            ),
            (
                &[
                    "    let s = \"splot-copy-ok: fake\";",
                    "    let v = samples.to_vec();",
                ][..],
                "splot-copy-ok",
            ),
        ] {
            let v = check_source(RECON, lines);
            assert!(v.iter().any(|m| m.contains(needle)), "{needle}: {v:?}");
        }
        for (path, lines) in [
            (
                RECON,
                &["#[derive(Debug)]", "pub struct SharedFrame<T> {"][..],
            ),
            (
                RECON,
                &[
                    "/// No `Clone`.",
                    "#[derive(Debug)]",
                    "pub struct Plane<T> {",
                ][..],
            ),
            (
                RECON,
                &["#[derive(Clone, Copy)]", "pub struct DecodedFrameInfo {"][..],
            ),
            (
                RECON,
                &["#[derive(Clone, Copy)]", "pub struct PlaneRef<'a, T> {"][..],
            ),
            (
                CORE,
                &[
                    "    let a = frame.rows.clone();",
                    "    let b = digest.clone();",
                ][..],
            ),
            (CORE, &["include!(\"x_tests.rs\");"][..]),
            (
                RECON,
                &["    // samples.to_vec() or frame.clone() in comment"][..],
            ),
            (
                CORE,
                &[
                    "    let b = payload.to_vec();",
                    "    a.extend_from_slice(&b);",
                ][..],
            ),
            (
                DECODE,
                &[
                    "    let b = payload.to_vec();",
                    "    a.extend_from_slice(&b);",
                ][..],
            ),
            (
                RECON,
                &[
                    "    // splot-copy-ok: materialize encoder input",
                    "    let r = frame.clone();",
                ][..],
            ),
            (
                RECON,
                &["    out.extend_from_slice(&row); // splot-copy-ok: serialize output"][..],
            ),
            (
                RECON,
                &[
                    "    // splot-copy-ok: serialize decoded output",
                    "    let v = samples.to_vec();",
                ][..],
            ),
            (
                AUDITED_UNSAFE_MEDIA_MODULES[0],
                &[
                    "    // SAFETY: disjoint.",
                    "    unsafe { do_it(); }",
                    "    let s = slice::from_raw_parts(p, n);",
                ][..],
            ),
        ] {
            assert!(check_source(path, lines).is_empty(), "{path}: {lines:?}");
        }
        for code in [
            "samples.to_vec();",
            "samples.to_owned();",
            "dst.copy_from_slice(&src);",
            "out.extend_from_slice(&row);",
            "out.clone_from_slice(&row);",
            "Vec::from(&s[..]);",
            "samples.to_vec ();",
            "samples.to_owned ();",
            "Vec::from (&s[..]);",
            "unsafe { do_it(); }",
            "core::mem::transmute(y);",
            "slice::from_raw_parts(p, n);",
        ] {
            assert!(!check_source(RECON, &[code]).is_empty(), "{code}");
        }
        assert!(
            !check_source(AUDITED_UNSAFE_MEDIA_MODULES[0], &["unsafe { do_it(); }"]).is_empty()
        );
        assert!(
            !check_source(
                "crates/splot-decode/src/filters/cdef.rs",
                &["unsafe { do_it(); }"]
            )
            .is_empty()
        );
        check_zero_copy_policy(&crate::workspace_root().unwrap()).unwrap();
    }
}
