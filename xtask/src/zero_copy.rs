// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Zero-copy media-buffer policy check.
//!
//! `splot` defaults to borrowing decoded media (frames, planes, reference-frame storage, pixel/sample buffers) through view types and never duplicates that storage implicitly. This gate is line-based defense-in-depth that flags the patterns which silently copy a whole frame — a `Clone` derive on a media-storage type, an unmarked sample copy (`.to_vec()` / `copy_from_slice` / `extend_from_slice` / `clone_from_slice` / `Vec::from(&…)`), a `.clone()` on a media-named binding, `Arc/Rc::make_mut`, unaudited `unsafe` / `from_raw_parts`, `transmute`, an `include!` bypass — plus banned byte/transmute dependencies. A flagged copy passes only with a nearby specific `splot-copy-ok: <reason>` marker. The policy and the deliberate scope of this gate are documented in [`docs/ARCHITECTURE.md`](../../docs/ARCHITECTURE.md).
//!
//! Feature tracking: `INFRA-ZERO-COPY-MEDIA-POLICY`.

use std::path::Path;

use anyhow::Result;

use crate::concurrency_policy::{CrateManifestInfo, collect_crate_manifest_info};

/// Byte/transmute/zero-copy alternative crates that would bypass the splot view model. None may be added.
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

/// Modules allowed to own a reviewed `unsafe` implementation: the disjoint direct frame/filter leases. Every one still needs a safety rationale beside each use, and every other media module remains under the workspace-wide unsafe ban enforced below.
const AUDITED_UNSAFE_MEDIA_MODULES: &[&str] = &[
    "crates/splot-recon/src/plane_buf.rs",
    "crates/splot-recon/src/gather.rs",
    "crates/splot-recon/src/subpel_mc/eight_bit/neon/dot.rs",
    "crates/splot-recon/src/warp_prediction/eight_bit.rs",
    "crates/splot-decode/src/filters/source.rs",
    "crates/splot-decode/src/pipeline/frame_progress.rs",
];

/// Exact type names treated as large media storage: a `Clone` derive/impl on any of these duplicates frame/plane/reference/sample storage. Matched by exact identifier so small-metadata names (`PlaneSize`, `PlaneRect`, `PlaneId`, `DecodedFrameInfo`, `BitDepth`, `PixelFormat`, `ReferenceSlot`, `OutputIndex`) and borrow views (`PlaneRef`, `FrameRef`, …) are never caught.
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

/// Binding names whose `.clone()` is suspicious: cloning one of these likely duplicates a media buffer. Matched against the identifier immediately before `.clone()`, so `frame.rows.clone()` (a `rows` clone) is not flagged.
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

/// Bulk sample-copy needles flagged in `splot-recon/src` unless a nearby specific `splot-copy-ok:` marker names the materialization boundary. Each entry is `(needle, human-readable form)`.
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

/// Vague `splot-copy-ok:` reasons the gate rejects: a reviewer cannot tell which boundary forced the copy. Compared case-insensitively against the trimmed reason.
const VAGUE_MARKER_REASONS: &[&str] = &["temporary", "fix", "needed", "convenience", "todo"];

/// The `splot-copy-ok:` marker token.
const MARKER_TOKEN: &str = "splot-copy-ok";

/// Marker presence/quality for a copy site.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MarkerStatus {
    /// No `splot-copy-ok` marker on the line or the preceding two lines.
    Missing,
    /// A marker is present but its reason is empty or vague.
    Vague,
    /// A marker with a specific boundary reason is present.
    Specific,
}

const RECON_SRC: &str = "crates/splot-recon/src/";

fn is_media_crate_src(path: &str) -> bool {
    path.starts_with(RECON_SRC)
        || path.starts_with("crates/splot-decode/src/")
        || path.starts_with("crates/splot-encode/src/")
}

fn is_clone_scan_src(path: &str) -> bool {
    is_media_crate_src(path) || path.starts_with("crates/splot-core/src/")
}

/// Classifies the `splot-copy-ok` marker (if any) in `text`. The marker is only honored inside a line comment, so a string literal or test-data line containing the token is not mistaken for a review-visible marker.
fn marker_in_text(text: &str) -> Option<MarkerStatus> {
    let comment = text.find("//")?;
    let comment_text = &text[comment..];
    let pos = comment_text.find(MARKER_TOKEN)?;
    let after = &comment_text[pos + MARKER_TOKEN.len()..];
    match after.strip_prefix(':') {
        None => Some(MarkerStatus::Vague), // `splot-copy-ok` with no reason
        Some(reason) => {
            let reason = reason.trim();
            let lower = reason.to_ascii_lowercase();
            if reason.is_empty()
                || VAGUE_MARKER_REASONS.contains(&lower.as_str())
                || lower.starts_with("todo")
            {
                Some(MarkerStatus::Vague)
            } else {
                Some(MarkerStatus::Specific)
            }
        }
    }
}

/// A specific reason on the copy line or either of the two preceding lines takes priority.
fn marker_status(sources: &[&str], i: usize) -> MarkerStatus {
    let mut best = MarkerStatus::Missing;
    for line in &sources[i.saturating_sub(2)..=i] {
        if let Some(status) = marker_in_text(line) {
            if status == MarkerStatus::Specific {
                return status;
            }
            best = status;
        }
    }
    best
}

fn check_marked_copy(
    sources: &[&str],
    i: usize,
    path: &str,
    what: &str,
    violations: &mut Vec<String>,
) {
    let where_at = format!("{path}:{}", i + 1);
    match marker_status(sources, i) {
        MarkerStatus::Specific => {}
        MarkerStatus::Vague => violations.push(format!(
            "{where_at}: vague `{MARKER_TOKEN}` marker for {what}; name the specific materialization boundary"
        )),
        MarkerStatus::Missing => violations.push(format!(
            "{where_at}: {what}; add a specific `{MARKER_TOKEN}: <reason>` marker only if this is an intentional materialization boundary"
        )),
    }
}

/// Removes whitespace immediately before each `(` so a call written with Rust-permitted spacing (`samples.to_vec ()`, `Vec::from (&x)`, `include! (…)`) still matches the call needles. rustfmt would remove these spaces, but the gate must not be evadable by formatting alone.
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

/// Returns whether `block` (joined attribute text) contains a `derive(...)` listing any of the requested traits.
fn derive_has(block: &str, traits: &[&str]) -> bool {
    let mut rest = block;
    while let Some(pos) = rest.find("derive(") {
        let after = &rest[pos + "derive(".len()..];
        let mut depth = 1i32;
        let mut end = after.len();
        for (k, c) in after.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = k;
                        break;
                    }
                }
                _ => {}
            }
        }
        let inner = &after[..end];
        let found = inner
            .split(|c: char| c == ',' || c.is_whitespace())
            .any(|token| {
                let token = token.rsplit("::").next().unwrap_or(token);
                traits.contains(&token)
            });
        if found {
            return true;
        }
        rest = after.get(end..).unwrap_or("");
    }
    false
}

/// If `text` declares a type, returns its identifier.
fn declared_type_name(text: &str) -> Option<&str> {
    let mut t = text.trim_start();
    for prefix in ["pub(crate) ", "pub(super) ", "pub ", "pub(in crate) "] {
        if let Some(rest) = t.strip_prefix(prefix) {
            t = rest.trim_start();
            break;
        }
    }
    for keyword in ["struct ", "enum ", "union "] {
        if let Some(rest) = t.strip_prefix(keyword) {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            if end > 0 {
                return Some(&rest[..end]);
            }
        }
    }
    None
}

/// Returns the identifier immediately preceding the `.clone(` at byte `dot_pos`.
fn clone_receiver(text: &str, dot_pos: usize) -> &str {
    let bytes = text.as_bytes();
    let mut start = dot_pos;
    while start > 0 {
        let c = bytes[start - 1];
        if c.is_ascii_alphanumeric() || c == b'_' {
            start -= 1;
        } else {
            break;
        }
    }
    &text[start..dot_pos]
}

/// Returns whether `text` (a non-comment code line) uses the `unsafe` keyword.
fn uses_unsafe_keyword(text: &str) -> bool {
    text.contains("unsafe ") || text.contains("unsafe{") || text.trim() == "unsafe"
}

fn has_safety_rationale(sources: &[&str], i: usize) -> bool {
    let start = i.saturating_sub(2);
    let end = (i + 3).min(sources.len());
    sources[start..end].iter().any(|line| {
        line.find("//")
            .or_else(|| line.find("/*"))
            .is_some_and(|comment| line[comment..].to_ascii_lowercase().contains("safety:"))
    })
}

fn check_dependencies(crates: &[CrateManifestInfo]) -> Vec<String> {
    let mut violations = Vec::new();
    for krate in crates {
        for dep in &krate.direct_deps {
            if BANNED_BYTE_CRATES.contains(&dep.as_str()) {
                violations.push(format!(
                    "{}: banned byte/transmute crate `{dep}`; use splot views",
                    krate.name
                ));
            }
        }
    }
    violations
}

fn check_source(path: &str, sources: &[&str]) -> Vec<String> {
    let mut violations = Vec::new();
    let media = is_media_crate_src(path);
    let recon = path.starts_with(RECON_SRC);
    let audited = AUDITED_UNSAFE_MEDIA_MODULES.contains(&path);
    for (i, &text) in sources.iter().enumerate() {
        if text.trim_start().starts_with("//") {
            continue;
        }
        let number = i + 1;
        let scan = collapse_space_before_parens(text);
        if let Some(name) = declared_type_name(text)
            && MEDIA_TYPE_NAMES.contains(&name)
            && derive_has(&attribute_block_above(sources, i), &["Clone"])
        {
            violations.push(format!(
                "{path}:{number}: `Clone` derive on media-storage type `{name}`; remove it (borrow a view or share via `SharedFrame` instead)"
            ));
        }
        if let Some(name) = clone_impl_target(text)
            && MEDIA_TYPE_NAMES.contains(&name)
        {
            violations.push(format!(
                "{path}:{number}: `impl Clone for {name}` duplicates media storage; remove it (share via `SharedFrame` instead)"
            ));
        }
        for (pos, _) in scan.match_indices(".clone(") {
            let receiver = clone_receiver(&scan, pos);
            if SUSPICIOUS_CLONE_BINDINGS.contains(&receiver) {
                check_marked_copy(
                    sources,
                    i,
                    path,
                    &format!("suspicious media copy: `{receiver}.clone()`"),
                    &mut violations,
                );
            }
        }
        if text.contains("make_mut") {
            violations.push(format!(
                "{path}:{number}: `make_mut` copy-on-write on shared storage is banned; never mutate shared frame storage in place"
            ));
        }
        let audited_unsafe = audited && has_safety_rationale(sources, i);
        if uses_unsafe_keyword(text) && !audited_unsafe {
            violations.push(format!(
                "{path}:{number}: `unsafe` is banned (workspace `unsafe_code = \"forbid\"`); do not reinterpret bytes as samples"
            ));
        }
        if text.contains("transmute") {
            violations.push(format!(
                "{path}:{number}: `transmute` is banned; convert through a validated domain type"
            ));
        }
        if text.contains("from_raw_parts") && !audited_unsafe {
            violations.push(format!(
                "{path}:{number}: `from_raw_parts` is banned; build views from safe slices"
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
            violations.push(format!(
                "{path}:{number}: `include!` is banned in media crates (it can hide a copy from this scan)"
            ));
        }
    }
    violations
}

/// Bracket depth keeps multi-line derives together. Skip comments that can mention `Clone`.
fn attribute_block_above(sources: &[&str], i: usize) -> String {
    let mut lines = Vec::new();
    let mut depth: i32 = 0;
    for &text in sources[..i].iter().rev() {
        let trimmed = text.trim_start();
        let closers = (text.matches(']').count() + text.matches(')').count()) as i32;
        let openers = (text.matches('[').count() + text.matches('(').count()) as i32;
        let inside_attr = depth > 0;
        let is_attr = inside_attr || trimmed.starts_with("#[") || closers > openers;
        let is_comment = trimmed.starts_with("//");
        let is_blank = trimmed.is_empty();
        if !(is_attr || is_comment || is_blank) {
            break;
        }
        if is_attr && !is_comment {
            lines.push(text);
        }
        depth += closers - openers;
        if depth < 0 {
            depth = 0;
        }
    }
    lines.reverse();
    lines.join("\n")
}

/// If `text` is an `impl Clone for <Type>` line, returns the target type name.
fn clone_impl_target(text: &str) -> Option<&str> {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("impl") {
        return None;
    }
    let pos = text.find("Clone for ")?;
    let rest = text[pos + "Clone for ".len()..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (end > 0).then(|| &rest[..end])
}

pub(crate) fn check_zero_copy_policy(root: &Path) -> Result<()> {
    let mut violations = check_dependencies(&collect_crate_manifest_info(root)?);
    crate::util::visit_crate_sources(root, is_clone_scan_src, |path, text| {
        violations.extend(check_source(path, &text.lines().collect::<Vec<_>>()));
    })?;
    crate::util::report_policy_violations("check-zero-copy-policy", violations)
}

#[cfg(test)]
mod tests {

    use super::*;
    const RECON: &str = "crates/splot-recon/src/x.rs";
    const CORE: &str = "crates/splot-core/src/x.rs";
    const DECODE: &str = "crates/splot-decode/src/x.rs";
    #[test]
    fn banned_byte_crate_is_a_violation() {
        for dep in ["bytemuck", "bytes", "rkyv", "smallvec", "zerocopy"] {
            let v = check_dependencies(&[CrateManifestInfo {
                name: "splot-core".to_owned(),
                direct_deps: vec![dep.to_owned()],
            }]);
            assert!(
                v.iter().any(|m| m.contains(dep)),
                "expected `{dep}` flagged, got {v:?}"
            );
        }
    }
    #[test]
    fn media_clone_derive_is_a_violation() {
        let v = check_source(
            RECON,
            &[
                "#[derive(Clone, Debug, Eq, PartialEq)]",
                "pub struct DecodedFrame<T> {",
            ],
        );
        assert!(
            v.iter()
                .any(|m| m.contains("Clone` derive on media-storage type `DecodedFrame")),
            "got {v:?}"
        );
    }
    #[test]
    fn multiline_media_clone_derive_is_a_violation() {
        let v = check_source(
            RECON,
            &[
                "#[derive(",
                "    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd,",
                ")]",
                "pub struct DecodedFrame<T> {",
            ],
        );
        assert!(
            v.iter()
                .any(|m| m.contains("Clone` derive on media-storage type `DecodedFrame")),
            "multi-line Clone derive must be flagged, got {v:?}"
        );
    }
    #[test]
    fn shared_frame_clone_derive_is_a_violation() {
        let v = check_source(
            RECON,
            &["#[derive(Clone, Debug)]", "pub struct SharedFrame<T> {"],
        );
        assert!(
            v.iter().any(|m| m.contains("SharedFrame")),
            "Clone on SharedFrame must be flagged, got {v:?}"
        );
        let ok = check_source(RECON, &["#[derive(Debug)]", "pub struct SharedFrame<T> {"]);
        assert!(ok.is_empty(), "Debug-only SharedFrame must not be flagged");
    }
    #[test]
    fn doc_comment_naming_clone_above_a_media_type_is_not_flagged() {
        let violations = check_source(
            RECON,
            &[
                "/// Does not implement `Clone`: it owns the sample buffer.",
                "#[derive(Debug, Eq, PartialEq)]",
                "pub struct Plane<T> {",
            ],
        );
        assert!(
            violations.is_empty(),
            "doc comment mentioning Clone must not be flagged"
        );
    }
    #[test]
    fn to_owned_in_recon_is_a_violation() {
        let v = check_source(RECON, &["    let owned = samples.to_owned();"]);
        assert!(
            !v.is_empty(),
            "`.to_owned()` bulk copy in recon must be flagged"
        );
    }
    #[test]
    fn small_metadata_clone_derive_is_ok() {
        let violations = check_source(
            RECON,
            &[
                "#[derive(Clone, Copy, Debug)]",
                "pub struct DecodedFrameInfo {",
            ],
        );
        assert!(
            violations.is_empty(),
            "DecodedFrameInfo must not be flagged"
        );
    }
    #[test]
    fn view_type_clone_derive_is_ok() {
        let violations = check_source(
            RECON,
            &[
                "#[derive(Clone, Copy, Debug)]",
                "pub struct PlaneRef<'a, T> {",
            ],
        );
        assert!(violations.is_empty(), "PlaneRef must not be flagged");
    }
    #[test]
    fn impl_clone_for_media_type_is_a_violation() {
        let v = check_source(RECON, &["impl<T> Clone for Plane<T> {"]);
        assert!(
            v.iter().any(|m| m.contains("impl Clone for Plane")),
            "got {v:?}"
        );
    }
    #[test]
    fn suspicious_clone_on_media_binding_is_a_violation() {
        let v = check_source(RECON, &["    let copy = frame.clone();"]);
        assert!(v.iter().any(|m| m.contains("frame.clone()")), "got {v:?}");
    }
    #[test]
    fn clone_on_non_media_binding_is_ok() {
        let violations = check_source(
            CORE,
            &[
                "    let a = frame.rows.clone();",
                "    let b = digest.clone();",
            ],
        );
        assert!(
            violations.is_empty(),
            "non-media clones must not be flagged"
        );
    }
    #[test]
    fn marked_clone_is_ok_with_specific_reason() {
        let violations = check_source(
            RECON,
            &[
                "    // splot-copy-ok: materialize external encoder input; lookahead retains it",
                "    let retained = frame.clone();",
            ],
        );
        assert!(
            violations.is_empty(),
            "a specifically-marked clone must pass"
        );
    }
    #[test]
    fn vague_marker_is_a_violation() {
        let v = check_source(
            RECON,
            &[
                "    // splot-copy-ok: convenience",
                "    let v = samples.to_vec();",
            ],
        );
        assert!(v.iter().any(|m| m.contains("vague")), "got {v:?}");
    }
    #[test]
    fn bare_marker_without_reason_is_vague() {
        let v = check_source(RECON, &["    let v = samples.to_vec(); // splot-copy-ok"]);
        assert!(v.iter().any(|m| m.contains("vague")), "got {v:?}");
    }
    #[test]
    fn unmarked_sample_copy_in_recon_is_a_violation() {
        for code in [
            "    let v = samples.to_vec();",
            "    dst.copy_from_slice(&src);",
            "    out.extend_from_slice(&row);",
            "    out.clone_from_slice(&row);",
            "    let v = Vec::from(&samples[..]);",
        ] {
            let v = check_source(RECON, &[code]);
            assert!(!v.is_empty(), "expected `{code}` flagged in recon");
        }
    }
    #[test]
    fn sample_copy_outside_recon_is_not_flagged() {
        for path in [CORE, DECODE] {
            let violations = check_source(
                path,
                &[
                    "    let bytes = payload.to_vec();",
                    "    a.extend_from_slice(&b);",
                ],
            );
            assert!(
                violations.is_empty(),
                "{path} bulk copies must not be flagged"
            );
        }
    }
    #[test]
    fn marker_on_same_line_suppresses() {
        let violations = check_source(
            RECON,
            &["    out.extend_from_slice(&row); // splot-copy-ok: serialize output bytes"],
        );
        assert!(violations.is_empty());
    }
    #[test]
    fn marker_three_lines_away_does_not_suppress() {
        let v = check_source(
            RECON,
            &[
                "    // splot-copy-ok: serialize output",
                "    let _pad = 0;",
                "    let _pad2 = 0;",
                "    let v = samples.to_vec();",
            ],
        );
        assert!(!v.is_empty(), "a marker 3 lines above must not suppress");
    }
    #[test]
    fn make_mut_is_always_a_violation() {
        let v = check_source(RECON, &["    Arc::make_mut(&mut frame_arc);"]);
        assert!(v.iter().any(|m| m.contains("make_mut")), "got {v:?}");
    }
    #[test]
    fn unsafe_transmute_and_from_raw_parts_are_violations() {
        assert!(!check_source(RECON, &["    unsafe { do_it(); }"]).is_empty());
        assert!(!check_source(RECON, &["    let x = core::mem::transmute(y);"]).is_empty());
        assert!(!check_source(RECON, &["    let s = slice::from_raw_parts(p, n);"]).is_empty());
    }
    #[test]
    fn reviewed_direct_lease_modules_are_the_only_unsafe_exception() {
        let reviewed = check_source(
            "crates/splot-decode/src/filters/source.rs",
            &[
                "    // SAFETY: the lease owns this disjoint sample range.",
                "    unsafe { do_it(); }",
                "    let s = slice::from_raw_parts(p, n);",
            ],
        );
        assert!(reviewed.is_empty());
        let unreviewed = check_source(
            "crates/splot-decode/src/filters/source.rs",
            &["    unsafe { do_it(); }"],
        );
        assert!(!unreviewed.is_empty());
        let adjacent = check_source(
            "crates/splot-decode/src/filters/cdef.rs",
            &["    unsafe { do_it(); }"],
        );
        assert!(!adjacent.is_empty());
    }
    #[test]
    fn include_in_media_crate_is_a_violation_but_core_is_ok() {
        let recon = check_source(RECON, &["include!(\"x_tests.rs\");"]);
        assert!(
            recon.iter().any(|m| m.contains("include!")),
            "got {recon:?}"
        );
        let core = check_source(CORE, &["include!(\"x_tests.rs\");"]);
        assert!(core.is_empty(), "core include! must not be flagged");
    }
    #[test]
    fn comment_prose_naming_a_pattern_is_not_flagged() {
        let violations = check_source(
            RECON,
            &["    // never call samples.to_vec() or frame.clone() on media buffers"],
        );
        assert!(violations.is_empty(), "comment prose must not be flagged");
    }
    #[test]
    fn marker_in_string_literal_does_not_suppress() {
        let violations = check_source(
            RECON,
            &[
                "    let label = \"splot-copy-ok: not a real marker\";",
                "    let v = samples.to_vec();",
            ],
        );
        assert!(
            !violations.is_empty(),
            "a string-literal token must not suppress a copy"
        );
        let ok = check_source(
            RECON,
            &[
                "    // splot-copy-ok: serialize decoded output bytes",
                "    let v = samples.to_vec();",
            ],
        );
        assert!(ok.is_empty(), "a real comment marker must suppress");
    }
    #[test]
    fn whitespace_before_paren_does_not_evade_needles() {
        for code in [
            "    let v = samples.to_vec ();",
            "    let v = samples.to_owned ();",
            "    let v = Vec::from (&samples[..]);",
        ] {
            assert!(
                !check_source(RECON, &[code]).is_empty(),
                "`{code}` must be flagged despite the space before `(`"
            );
        }
    }
    #[test]
    fn real_repo_passes_zero_copy_policy() {
        let root = crate::workspace_root().unwrap();
        check_zero_copy_policy(&root).expect("the current repo must satisfy the zero-copy policy");
    }
}
