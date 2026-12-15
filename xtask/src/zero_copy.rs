// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Zero-copy media-buffer policy check (`INFRA-ZERO-COPY-MEDIA-POLICY`).

use std::path::Path;

use anyhow::Result;

use crate::concurrency_policy::{CrateManifestInfo, collect_crate_manifest_info};
use crate::util::{report_policy_violations, visit_crate_sources};

const BANNED_CRATES: &str = "zerocopy bytes bytemuck safe-transmute rkyv memmap2 smallvec arrayvec";
const AUDITED_UNSAFE: &[&str] = &[
    "crates/splot-recon/src/plane_buf.rs",
    "crates/splot-recon/src/gather.rs",
    "crates/splot-recon/src/subpel_mc/eight_bit/neon/dot.rs",
    "crates/splot-recon/src/warp_prediction/eight_bit.rs",
    "crates/splot-decode/src/pipeline/frame_progress.rs",
];
const MEDIA_TYPES: &str = "Plane FramePlanes DecodedFrame CurrentFrameWorkspace CurrentFramePlane ReferenceFrameStore SharedFrame Frame CurrentFrame ReferenceFrame FrameStore LookaheadFrame FrameBuffer SampleBuffer PixelBuffer Workspace Reconstruction";
const SUSPICIOUS_CLONES: &str = "frame ref_frame reference plane samples pixels buffer workspace lookahead current decoded recon";
const COPY_NEEDLES: &[(&str, &str)] = &[
    (".to_vec(", ".to_vec()"),
    (".to_owned(", ".to_owned()"),
    (".into_vec(", ".into_vec()"),
    (".copy_within(", ".copy_within()"),
    ("Vec::from(&", "Vec::from(&…)"),
    ("extend_from_slice", "extend_from_slice"),
    ("copy_from_slice", "copy_from_slice"),
    ("clone_from_slice", "clone_from_slice"),
];
const VAGUE_REASONS: &str = "temporary fix needed convenience todo";
const MARKER: &str = "splot-copy-ok";
const RECON_SRC: &str = "crates/splot-recon/src/";

fn is_media_src(p: &str) -> bool {
    p.starts_with(RECON_SRC)
        || p.starts_with("crates/splot-decode/src/")
        || p.starts_with("crates/splot-encode/src/")
}

fn check_marked_copy(sources: &[&str], i: usize, path: &str, what: &str, out: &mut Vec<String>) {
    let mut vague = false;
    for line in &sources[i.saturating_sub(2)..=i] {
        if let Some(c) = line.find("//")
            && let Some(pos) = line[c..].find(MARKER)
        {
            if let Some(r) = line[c + pos + MARKER.len()..].strip_prefix(':') {
                let low = r.trim().to_ascii_lowercase();
                if !(low.is_empty()
                    || VAGUE_REASONS.split(' ').any(|x| x == low)
                    || low.starts_with("todo"))
                {
                    return;
                }
            }
            vague = true;
        }
    }
    let msg = if vague {
        format!("vague `{MARKER}` marker for {what}; name the specific materialization boundary")
    } else {
        format!("{what}; add a specific `{MARKER}: <reason>` marker only if intentional")
    };
    out.push(format!("{path}:{}: {msg}", i + 1));
}

fn derive_has_clone(mut rest: &str) -> bool {
    while let Some(pos) = rest.find("derive(") {
        let after = &rest[pos + 7..];
        let (mut d, mut end) = (1i32, after.len());
        for (k, c) in after.char_indices() {
            d += i32::from(c == '(') - i32::from(c == ')');
            if d == 0 {
                end = k;
                break;
            }
        }
        if after[..end]
            .split(|c: char| c == ',' || c.is_whitespace())
            .any(|t| t.rsplit("::").next() == Some("Clone"))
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
                .filter(|d| BANNED_CRATES.split(' ').any(|x| x == d.as_str()))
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
    let (mut v, media, recon, audited) = (
        Vec::new(),
        is_media_src(path),
        path.starts_with(RECON_SRC),
        AUDITED_UNSAFE.contains(&path),
    );
    for (i, &text) in sources.iter().enumerate() {
        if text.trim_start().starts_with("//") {
            continue;
        }
        let n = i + 1;
        let mut scan = String::with_capacity(text.len());
        for c in text.chars() {
            if c == '(' {
                while scan.ends_with([' ', '\t']) {
                    scan.pop();
                }
            }
            scan.push(c);
        }
        if let Some(name) = declared_type_name(text)
            && MEDIA_TYPES.split(' ').any(|x| x == name)
            && derive_has_clone(&attribute_block_above(sources, i))
        {
            v.push(format!(
                "{path}:{n}: `Clone` derive on media-storage type `{name}`"
            ));
        }
        if text.trim_start().starts_with("impl")
            && let Some(name) = text
                .find("Clone for ")
                .and_then(|p| ident_prefix(text[p + 10..].trim_start()))
            && MEDIA_TYPES.split(' ').any(|x| x == name)
        {
            v.push(format!(
                "{path}:{n}: `impl Clone for {name}` duplicates media storage"
            ));
        }
        for (pos, _) in scan.match_indices(".clone(") {
            let b = scan.as_bytes();
            let mut s = pos;
            while s > 0 && (b[s - 1].is_ascii_alphanumeric() || b[s - 1] == b'_') {
                s -= 1;
            }
            let recv = &scan[s..pos];
            if SUSPICIOUS_CLONES.split(' ').any(|x| x == recv) {
                check_marked_copy(
                    sources,
                    i,
                    path,
                    &format!("suspicious media copy: `{recv}.clone()`"),
                    &mut v,
                );
            }
        }
        if text.contains("make_mut") {
            v.push(format!(
                "{path}:{n}: `make_mut` copy-on-write on shared storage is banned"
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
            v.push(format!("{path}:{n}: `unsafe` is banned"));
        }
        if text.contains("transmute") {
            v.push(format!("{path}:{n}: `transmute` is banned"));
        }
        if text.contains("from_raw_parts") && !audited_unsafe {
            v.push(format!("{path}:{n}: `from_raw_parts` is banned"));
        }
        if recon {
            for (needle, shown) in COPY_NEEDLES {
                if scan.contains(needle) {
                    check_marked_copy(
                        sources,
                        i,
                        path,
                        &format!("suspicious media copy: `{shown}`"),
                        &mut v,
                    );
                }
            }
        }
        if media && scan.contains("include!(") {
            v.push(format!("{path}:{n}: `include!` is banned in media crates"));
        }
    }
    v
}

fn attribute_block_above(sources: &[&str], i: usize) -> String {
    let (mut lines, mut d) = (Vec::new(), 0i32);
    for &text in sources[..i].iter().rev() {
        let t = text.trim_start();
        let cl = (text.matches(']').count() + text.matches(')').count()) as i32;
        let op = (text.matches('[').count() + text.matches('(').count()) as i32;
        let (is_attr, is_cmt) = (d > 0 || t.starts_with("#[") || cl > op, t.starts_with("//"));
        if !(is_attr || is_cmt || t.is_empty()) {
            break;
        }
        if is_attr && !is_cmt {
            lines.push(text);
        }
        d = (d + cl - op).max(0);
    }
    lines.reverse();
    lines.join("\n")
}

pub(crate) fn check_zero_copy_policy(root: &Path) -> Result<()> {
    let mut violations = check_dependencies(&collect_crate_manifest_info(root)?);
    visit_crate_sources(
        root,
        |p| is_media_src(p) || p.starts_with("crates/splot-core/src/"),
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
    fn chk(p: &str, s: &str) -> Vec<String> {
        check_source(p, &s.lines().collect::<Vec<_>>())
    }

    #[test]
    fn zero_copy_policy_rules_and_real_repo() {
        for d in ["bytemuck", "bytes", "rkyv", "smallvec", "zerocopy"] {
            let k = CrateManifestInfo {
                name: "splot-core".into(),
                direct_deps: vec![d.into()],
            };
            assert!(check_dependencies(&[k]).iter().any(|m| m.contains(d)));
        }
        for (src, n) in [
            (
                "#[derive(Clone, Debug)]\npub struct DecodedFrame<T> {",
                "DecodedFrame",
            ),
            (
                "#[derive(\n    Clone, Copy,\n)]\npub struct DecodedFrame<T> {",
                "DecodedFrame",
            ),
            (
                "#[derive(Clone, Debug)]\npub struct SharedFrame<T> {",
                "SharedFrame",
            ),
            ("impl<T> Clone for Plane<T> {", "impl Clone for Plane"),
            ("let copy = frame.clone();", "frame.clone()"),
            ("Arc::make_mut(&mut frame_arc);", "make_mut"),
            ("include!(\"x_tests.rs\");", "include!"),
            (
                "// splot-copy-ok: convenience\nlet v = samples.to_vec();",
                "vague",
            ),
            ("let v = samples.to_vec(); // splot-copy-ok", "vague"),
            (
                "// splot-copy-ok: ok\nlet _a = 0;\nlet _b = 0;\nlet v = samples.to_vec();",
                "splot-copy-ok",
            ),
            (
                "let s = \"splot-copy-ok: fake\";\nlet v = samples.to_vec();",
                "splot-copy-ok",
            ),
        ] {
            assert!(chk(RECON, src).iter().any(|m| m.contains(n)), "{n}");
        }
        for (p, s) in [
            (RECON, "#[derive(Debug)]\npub struct SharedFrame<T> {"),
            (
                RECON,
                "/// No `Clone`.\n#[derive(Debug)]\npub struct Plane<T> {",
            ),
            (
                RECON,
                "#[derive(Clone, Copy)]\npub struct DecodedFrameInfo {",
            ),
            (
                RECON,
                "#[derive(Clone, Copy)]\npub struct PlaneRef<'a, T> {",
            ),
            (CORE, "let a = frame.rows.clone();\nlet b = digest.clone();"),
            (CORE, "include!(\"x_tests.rs\");"),
            (RECON, "// samples.to_vec() or frame.clone() in comment"),
            (CORE, "let b = payload.to_vec();\na.extend_from_slice(&b);"),
            (
                DECODE,
                "let b = payload.to_vec();\na.extend_from_slice(&b);",
            ),
            (
                RECON,
                "// splot-copy-ok: materialize encoder input\nlet r = frame.clone();",
            ),
            (
                RECON,
                "out.extend_from_slice(&row); // splot-copy-ok: serialize output",
            ),
            (
                RECON,
                "// splot-copy-ok: serialize decoded output\nlet v = samples.to_vec();",
            ),
            (
                AUDITED_UNSAFE[0],
                "// SAFETY: disjoint.\nunsafe { do_it(); }\nlet s = slice::from_raw_parts(p, n);",
            ),
        ] {
            assert!(chk(p, s).is_empty(), "{p}: {s}");
        }
        for c in [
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
            assert!(!chk(RECON, c).is_empty(), "{c}");
        }
        assert!(!chk(AUDITED_UNSAFE[0], "unsafe { do_it(); }").is_empty());
        assert!(
            !chk(
                "crates/splot-decode/src/filters/cdef.rs",
                "unsafe { do_it(); }"
            )
            .is_empty()
        );
        check_zero_copy_policy(&crate::workspace_root().unwrap()).unwrap();
    }
}
