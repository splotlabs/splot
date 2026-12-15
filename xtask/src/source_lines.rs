// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-file size, per-crate LOC budget, structural anti-slop, and PR delta checks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::util::{
    enforce_budget, load_toml, read_text, rel_slash_path, report_policy_violations, run_git,
    tracked_files,
};

const SOFT_LIMIT: usize = 1_000;
const HARD_LIMIT: usize = 2_500;
const LOC_BUDGET_PATH: &str = "tools/loc/budget.toml";
const ALLOWED_SINGLE_IMPL: &[&str] = &["LeafDecoder"];
const REC_PART_FILES: &[&str] = &[
    "crates/splot-decode/src/bitstream/tile_payload/partition_traversal/tree_walk.rs",
    "crates/splot-decode/src/bitstream/tile_payload/cdf/partition_read.rs",
];

#[derive(Deserialize)]
struct LocBudget {
    max_non_encode_prod_lines: u64,
    max_non_encode_test_lines: u64,
    crates: BTreeMap<String, CrateLocBudget>,
}
#[derive(Deserialize)]
struct CrateLocBudget {
    max_prod_lines: u64,
    max_test_lines: u64,
}

type FileCounts = Vec<(String, usize)>;
type ProdLines = BTreeMap<String, Vec<(usize, String, String)>>;
type RepoScan = (BTreeMap<String, (u64, u64)>, (u64, u64), ProdLines);

pub(crate) fn check_source_lines(root: &Path, base_rev: Option<&str>) -> Result<()> {
    let mut files = BTreeMap::new();
    let mut counts = Vec::new();
    for path in tracked_files(root, &["*.rs"], Some("rs"))? {
        let (rel, text) = (rel_slash_path(root, &path), read_text(&path)?);
        counts.push((rel.clone(), text.lines().count()));
        files.insert(rel, text);
    }
    let (soft, hard) = evaluate_source_lines(&counts);
    for (p, n) in &soft {
        eprintln!("source-line advisory: {p} has {n} line(s), above {SOFT_LIMIT}");
    }
    for (p, n) in &hard {
        eprintln!("source-line hard violation: {p} has {n} line(s), above {HARD_LIMIT}");
    }
    if !hard.is_empty() {
        bail!("check-source-lines: {} hard violation(s)", hard.len());
    }
    let scan = classify_repo(&files);
    let budget: LocBudget = load_toml(&root.join(LOC_BUDGET_PATH))?;
    let (over, ratchet) = check_loc_budgets(&scan, &budget);
    for l in &ratchet {
        eprintln!("check-source-lines: {l}");
    }
    let env_base = std::env::var("SPLOT_LOC_BASE_SHA")
        .ok()
        .filter(|s| !s.is_empty() && !s.bytes().all(|b| b == b'0'));
    if let Some(rev) = base_rev.or(env_base.as_deref())
        && (base_rev.is_some() || std::env::var_os("GITHUB_STEP_SUMMARY").is_some())
        && let Some(base_files) = load_git_rust_files(root, rev)?
    {
        let md = render_delta_markdown(rev, &classify_repo(&base_files), &scan, &budget);
        if base_rev.is_some() {
            println!("{md}");
        }
        if let Some(p) = std::env::var_os("GITHUB_STEP_SUMMARY") {
            writeln!(
                OpenOptions::new().create(true).append(true).open(p)?,
                "\n{md}"
            )?;
        }
    }
    report_policy_violations("check-structural-policy", check_structural_policy(&scan.2))?;
    if !over.is_empty() {
        for e in &over {
            eprintln!("error: {e}");
        }
        bail!(
            "check-source-lines: {} LOC budget violation(s) against {LOC_BUDGET_PATH}",
            over.len()
        );
    }
    eprintln!(
        "check-source-lines: ok ({} file(s), {} advisory warning(s), non-encode prod={}, test={})",
        counts.len(),
        soft.len(),
        scan.1.0,
        scan.1.1
    );
    Ok(())
}

fn evaluate_source_lines(files: &[(String, usize)]) -> (FileCounts, FileCounts) {
    let mut norm: FileCounts = files
        .iter()
        .map(|(p, n)| (p.replace('\\', "/"), *n))
        .collect();
    norm.sort_by(|a, b| a.0.cmp(&b.0));
    let soft = norm
        .iter()
        .filter(|(_, n)| *n > SOFT_LIMIT)
        .cloned()
        .collect();
    (
        soft,
        norm.into_iter().filter(|(_, n)| *n > HARD_LIMIT).collect(),
    )
}

fn target_of(rel: &str) -> Option<&str> {
    let mut p = rel.split('/');
    match p.next()? {
        "crates" => p.next(),
        f @ ("xtask" | "fuzz" | "tests") => Some(f),
        _ => None,
    }
}

fn is_cfg_test(line: &str) -> bool {
    let code = line.split("//").next().unwrap_or(line);
    if !code.contains("cfg") || !code.contains("test") {
        return false;
    }
    let c: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    c.contains("#[cfg(test)]")
        || c.contains("#[cfg(all(test,")
        || c.contains("#[cfg(any(test,feature=\"test-oracle\"))]")
}

fn join_norm(base: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    for seg in rel.split('/') {
        if seg == ".." {
            parts.pop();
        } else if !matches!(seg, "" | ".") {
            parts.push(seg);
        }
    }
    parts.join("/")
}

fn discover_cfg_test_modules(files: &BTreeMap<String, String>) -> (BTreeSet<String>, Vec<String>) {
    let mut found = BTreeSet::new();
    for (rel, text) in files {
        let (parent, fname) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
        let base = if matches!(fname, "lib.rs" | "main.rs" | "mod.rs") {
            parent.to_owned()
        } else {
            join_norm(parent, fname.strip_suffix(".rs").unwrap_or(fname))
        };
        let (mut pend, mut pat) = (false, None::<&str>);
        for s in text.lines().map(str::trim) {
            pend |= is_cfg_test(s);
            if !pend {
                continue;
            }
            if s.starts_with('#') && s.contains("path") {
                pat = s
                    .split_once('"')
                    .and_then(|(_, a)| a.split_once('"'))
                    .map(|(p, _)| p)
                    .or(pat);
            }
            let m = s.strip_prefix("pub").map_or(s, |r| {
                let r = r.trim_start();
                r.strip_prefix('(')
                    .and_then(|x| x.split_once(')'))
                    .map_or(r, |(_, t)| t.trim_start())
            });
            let mod_name = m
                .strip_prefix("mod ")
                .and_then(|r| r.trim_start().strip_suffix(';'))
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.bytes().all(is_ident));
            if let Some(name) = mod_name {
                let cands = pat.map_or_else(
                    || {
                        [
                            join_norm(&base, &format!("{name}.rs")),
                            join_norm(&base, &format!("{name}/mod.rs")),
                        ]
                    },
                    |p| [join_norm(parent, p), join_norm(&base, p)],
                );
                found.extend(cands.into_iter().find(|c| files.contains_key(c)));
                (pend, pat) = (false, None);
            } else if s.contains('{') || (s.contains(';') && !s.starts_with('#')) {
                (pend, pat) = (false, None);
            }
        }
    }
    let dirs = found
        .iter()
        .filter_map(|t| t.strip_suffix("/mod.rs").or_else(|| t.strip_suffix(".rs")))
        .map(|d| format!("{d}/"))
        .collect();
    (found, dirs)
}

fn strip_code_line(line: &str, blk: &mut usize) -> String {
    let (b, mut i, mut out) = (line.as_bytes(), 0, String::with_capacity(line.len()));
    while i < b.len() {
        let next = b.get(i + 1).copied();
        if *blk > 0 {
            match (b[i], next) {
                (b'/', Some(b'*')) => (*blk, i) = (*blk + 1, i + 2),
                (b'*', Some(b'/')) => (*blk, i) = (*blk - 1, i + 2),
                _ => i += 1,
            }
            continue;
        }
        match (b[i], next) {
            (b'/', Some(b'/')) => break,
            (b'/', Some(b'*')) => (*blk, i) = (1, i + 2),
            (b'"', _) => {
                i += 1;
                while i < b.len() {
                    let esc = b[i] == b'\\';
                    i += usize::from(esc) + 1;
                    if !esc && b[i - 1] == b'"' {
                        break;
                    }
                }
            }
            (b'\'', _) if b.get(i + 2) == Some(&b'\'') => i += 3,
            (b'\'', Some(b'\\')) if b.get(i + 3) == Some(&b'\'') => i += 4,
            (c, _) => (out.push(c as char), i += 1).0,
        }
    }
    out
}

fn classify_repo(files: &BTreeMap<String, String>) -> RepoScan {
    let (tmods, tdirs) = discover_cfg_test_modules(files);
    let (mut by_t, mut ne, mut prod_lines) = (
        BTreeMap::<String, (u64, u64)>::new(),
        (0, 0),
        BTreeMap::new(),
    );
    for (rel, text) in files {
        let Some(target) = target_of(rel) else {
            continue;
        };
        let whole = rel.split('/').any(|p| matches!(p, "tests" | "benches"))
            || rel.rsplit('/').next().is_some_and(|n| {
                n == "tests.rs" || n.ends_with("_tests.rs") || n.ends_with("_proptests.rs")
            })
            || tmods.contains(rel)
            || tdirs.iter().any(|d| rel.starts_with(d));
        let (mut pr, mut te) = (0u64, 0u64);
        if whole {
            te = text.lines().count() as u64;
        } else {
            let (mut blk, mut pend, mut td, mut d, mut kept) =
                (0, false, None::<i32>, 0i32, Vec::new());
            for (idx, raw) in text.lines().enumerate() {
                let in_blk = blk > 0;
                let code = strip_code_line(raw, &mut blk);
                let tr = code.trim();
                pend |= !in_blk && td.is_none() && is_cfg_test(raw);
                let opens = code.bytes().filter(|&b| b == b'{').count() as i32;
                let delta = opens - code.bytes().filter(|&b| b == b'}').count() as i32;
                if td.is_some() || pend {
                    te += 1;
                    let base = td.unwrap_or(d);
                    d += delta;
                    if td.is_some_and(|_| d <= base)
                        || (td.is_none()
                            && opens == 0
                            && code.contains(';')
                            && !tr.starts_with('#'))
                    {
                        (td, pend) = (None, false);
                    } else if td.is_none() && opens > 0 {
                        (td, pend) = if d > base {
                            (Some(base), true)
                        } else {
                            (None, false)
                        };
                    }
                } else {
                    pr += 1;
                    d += delta;
                    if !tr.is_empty() {
                        kept.push((
                            idx + 1,
                            raw.split("//").next().unwrap_or(raw).trim().to_owned(),
                            tr.to_owned(),
                        ));
                    }
                }
            }
            prod_lines.insert(rel.clone(), kept);
        }
        let s = by_t.entry(target.to_owned()).or_default();
        (s.0, s.1) = (s.0 + pr, s.1 + te);
        if target != "splot-encode" {
            (ne.0, ne.1) = (ne.0 + pr, ne.1 + te);
        }
    }
    (by_t, ne, prod_lines)
}

fn check_loc_budgets(scan: &RepoScan, b: &LocBudget) -> (Vec<String>, Vec<String>) {
    let (mut over, mut ratchet) = (Vec::new(), Vec::new());
    let mut pairs = vec![
        (
            "non-encode prod lines".into(),
            scan.1.0,
            b.max_non_encode_prod_lines,
        ),
        (
            "non-encode test lines".into(),
            scan.1.1,
            b.max_non_encode_test_lines,
        ),
    ];
    for (t, &(pr, te)) in scan.0.iter().filter(|(t, _)| *t != "splot-encode") {
        if let Some(cb) = b.crates.get(t) {
            pairs.extend([
                (format!("{t} prod lines"), pr, cb.max_prod_lines),
                (format!("{t} test lines"), te, cb.max_test_lines),
            ]);
        } else {
            over.push(format!("missing [crates.{t}] entry in {LOC_BUDGET_PATH}"));
        }
    }
    let oh = format!(
        "; simplify the touched crate first — never raise {LOC_BUDGET_PATH} for refactors or scaffolding (explain genuine net-new feature deltas in the PR body)"
    );
    for (lbl, act, ceil) in pairs {
        let uh = format!("; ratchet {lbl} in {LOC_BUDGET_PATH} down to {act}");
        match enforce_budget("loc-budget", &lbl, act, ceil, &oh, &uh) {
            Ok(m) if act < ceil => ratchet.push(m),
            Ok(_) => {}
            Err(e) => over.push(e.to_string()),
        }
    }
    (over, ratchet)
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn ident_at(s: &str) -> Option<&str> {
    let n = s.bytes().take_while(|&b| is_ident(b)).count();
    (n > 0).then(|| &s[..n])
}
fn is_word(s: &str, i: usize, len: usize) -> bool {
    (i == 0 || !is_ident(s.as_bytes()[i - 1]))
        && (i + len >= s.len() || !is_ident(s.as_bytes()[i + len]))
}
fn close_angle(b: &[u8], i: usize) -> bool {
    b[i] == b'>' && (i == 0 || !matches!(b[i - 1], b'-' | b'='))
}

fn parse_impl_and_dyn_stats(prod: &ProdLines) -> (HashMap<String, (usize, bool)>, HashSet<String>) {
    let (mut stats, mut dyn_t) = (HashMap::<String, (usize, bool)>::new(), HashSet::new());
    for lines in prod.values() {
        let j = lines
            .iter()
            .map(|(_, _, l)| l.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for (i, _) in j.match_indices("dyn ").filter(|&(i, _)| is_word(&j, i, 3)) {
            let mut r = j[i + 4..].trim_start();
            while let Some(seg) = ident_at(r) {
                if let Some(tail) = r[seg.len()..].strip_prefix("::") {
                    r = tail;
                } else {
                    if seg.as_bytes()[0].is_ascii_uppercase() {
                        dyn_t.insert(seg.to_owned());
                    }
                    break;
                }
            }
        }
        for (i, _) in j.match_indices("impl").filter(|&(i, _)| is_word(&j, i, 4)) {
            let after = j[i + 4..].trim_start();
            let (params, rest) = if let Some(g) = after.strip_prefix('<') {
                let (gb, mut d) = (g.as_bytes(), 1i32);
                let Some(k) = (0..gb.len()).find(|&k| {
                    d += i32::from(gb[k] == b'<') - i32::from(close_angle(gb, k));
                    d == 0
                }) else {
                    continue;
                };
                let (pb, mut ps, mut pd, mut st) = (&gb[..k], Vec::new(), 0i32, 0usize);
                for x in 0..=pb.len() {
                    let ch = pb.get(x).copied().unwrap_or(b',');
                    pd += i32::from(matches!(ch, b'<' | b'(' | b'['))
                        - i32::from(
                            matches!(ch, b')' | b']') || (x < pb.len() && close_angle(pb, x)),
                        );
                    if ch == b',' && pd == 0 {
                        let s = g[st..x].trim();
                        if !s.starts_with('\'') && !s.starts_with("const ") {
                            ps.extend(ident_at(s));
                        }
                        st = x + 1;
                    }
                }
                (ps, g[k + 1..].trim_start())
            } else {
                (Vec::new(), after)
            };
            let (rb, mut d, mut end, mut fat) = (rest.as_bytes(), 0i32, rest.len(), None);
            for k in 0..rb.len() {
                d = (d + i32::from(matches!(rb[k], b'<' | b'(' | b'['))
                    - i32::from(matches!(rb[k], b')' | b']') || close_angle(rb, k)))
                .max(0);
                if d == 0 && matches!(rb[k], b'{' | b';') {
                    end = k;
                    break;
                }
                if d == 0 && fat.is_none() && rest[k..].starts_with(" for ") {
                    fat = Some(k);
                }
            }
            let Some(at) = fat.filter(|&a| a < end) else {
                continue;
            };
            let name = rest[..at]
                .trim()
                .trim_start_matches('!')
                .split('<')
                .next()
                .unwrap_or("")
                .rsplit("::")
                .next()
                .unwrap_or("")
                .trim();
            if !name.as_bytes().first().is_some_and(u8::is_ascii_uppercase) {
                continue;
            }
            let tgt = rest[at + 5..end]
                .split(" where ")
                .next()
                .unwrap_or("")
                .trim()
                .trim_start_matches('&')
                .trim_start_matches("mut ")
                .trim();
            let e = stats.entry(name.to_owned()).or_default();
            if tgt.starts_with('$') || (ident_at(tgt) == Some(tgt) && params.contains(&tgt)) {
                e.1 = true;
            } else {
                e.0 += 1;
            }
        }
    }
    (stats, dyn_t)
}

fn check_structural_policy(prod: &ProdLines) -> Vec<String> {
    let (stats, dyn_t) = parse_impl_and_dyn_stats(prod);
    let mut v = Vec::new();
    for (rel, lines) in prod
        .iter()
        .filter(|(r, _)| target_of(r) != Some("splot-encode"))
    {
        let rec = REC_PART_FILES.contains(&rel.as_str());
        let (mut abuf, mut adepth, mut iln) = (String::new(), 0i32, None::<usize>);
        for (ln, raw_nc, line) in lines {
            let mut s = line.as_str();
            for p in [
                "pub(crate) ",
                "pub(super) ",
                "pub(in crate) ",
                "pub ",
                "unsafe ",
            ] {
                while let Some(r) = s.strip_prefix(p) {
                    s = r.trim_start();
                }
            }
            if let Some(name) = s
                .strip_prefix("trait ")
                .and_then(|r| ident_at(r.trim_start()))
                .filter(|n| n.as_bytes()[0].is_ascii_uppercase())
            {
                if name.ends_with("View") {
                    v.push(format!("{rel}:{ln}: projection trait `{name}` is banned; pass concrete structs or slices directly"));
                } else if !ALLOWED_SINGLE_IMPL.contains(&name) && !dyn_t.contains(name) {
                    let (n, poly) = stats.get(name).copied().unwrap_or((0, false));
                    if !poly && n < 2 {
                        v.push(format!("{rel}:{ln}: single-implementer trait `{name}` ({n} prod impl(s)); use concrete types directly"));
                    }
                }
            }
            if adepth > 0 || line.starts_with("#[") {
                abuf.push(' ');
                abuf.push_str(raw_nc);
                if line.contains("inline(always)") {
                    iln = Some(*ln);
                }
                adepth += line.bytes().filter(|&b| b == b'[').count() as i32
                    - line.bytes().filter(|&b| b == b']').count() as i32;
            } else {
                if let Some(il) = iln {
                    if abuf.contains("#[cold]") && !abuf.contains("SIMD scope") {
                        v.push(format!("{rel}:{il}: `#[inline(always)]` combined with `#[cold]` is contradictory and bloats callers"));
                    }
                    if rec
                        && abuf.contains("inline_always")
                        && !abuf.contains("not(debug_assertions)")
                        && !abuf.contains("\"measured:")
                    {
                        v.push(format!("{rel}:{il}: clippy::inline_always waiver in recursive partition traversal risks opt-level=0 stack overflow; gate with `not(debug_assertions)` or a `\"measured: ...\"` reason"));
                    }
                }
                abuf.clear();
                iln = None;
            }
        }
    }
    v
}

fn load_git_rust_files(root: &Path, rev: &str) -> Result<Option<BTreeMap<String, String>>> {
    let Ok(tree) = run_git(root, &["ls-tree", "-r", rev]) else {
        return Ok(None);
    };
    let entries: Vec<(String, String)> = tree
        .lines()
        .filter_map(|l| {
            let (meta, p) = l.split_once('\t')?;
            let p = p.replace('\\', "/");
            let mut c = meta.split_whitespace();
            let (_, k, sha) = (c.next()?, c.next()?, c.next()?);
            (Path::new(&p)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
                && k == "blob")
                .then(|| (sha.to_owned(), p))
        })
        .collect();
    let mut files = BTreeMap::new();
    for chunk in entries.chunks(256) {
        let mut child = Command::new("git")
            .args(["-C", &root.to_string_lossy(), "cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn git cat-file")?;
        if let Some(mut stdin) = child.stdin.take() {
            for (sha, _) in chunk {
                writeln!(stdin, "{sha}")?;
            }
        }
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!(
                "git cat-file failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let mut cur = 0usize;
        for (_, path) in chunk {
            let nl = out.stdout[cur..]
                .iter()
                .position(|&b| b == b'\n')
                .context("cat-file header")?;
            let sz: usize = std::str::from_utf8(&out.stdout[cur..cur + nl])?
                .split_whitespace()
                .nth(2)
                .context("blob size")?
                .parse()?;
            cur += nl + 1;
            files.insert(
                path.clone(),
                std::str::from_utf8(&out.stdout[cur..cur + sz])?.to_owned(),
            );
            cur += sz + 1;
        }
    }
    Ok(Some(files))
}

fn render_delta_markdown(rev: &str, base: &RepoScan, head: &RepoScan, b: &LocBudget) -> String {
    type DeltaRow<'a> = (&'a str, (u64, u64), (u64, u64), Option<(u64, u64)>);
    let short = &rev[..rev.len().min(12)];
    let mut out = format!(
        "### Rust LOC delta: head vs base `{short}`\n\n| Target | Base Prod | Head Prod | Δ Prod | Budget Prod | Base Test | Head Test | Δ Test | Budget Test |\n|---|---:|---:|---:|---:|---:|---:|---:|---:|\n"
    );
    let tgts: BTreeSet<&str> = base
        .0
        .keys()
        .chain(head.0.keys())
        .map(String::as_str)
        .collect();
    let get = |m: &BTreeMap<String, (u64, u64)>, k: &str| m.get(k).copied().unwrap_or_default();
    let mut rows: Vec<DeltaRow<'_>> = tgts
        .iter()
        .filter(|&&t| t != "splot-encode")
        .map(|&t| {
            (
                t,
                get(&base.0, t),
                get(&head.0, t),
                b.crates
                    .get(t)
                    .map(|c| (c.max_prod_lines, c.max_test_lines)),
            )
        })
        .collect();
    rows.push((
        "**NON-ENCODE TOTAL**",
        base.1,
        head.1,
        Some((b.max_non_encode_prod_lines, b.max_non_encode_test_lines)),
    ));
    if tgts.contains("splot-encode") {
        rows.push((
            "splot-encode (WIP)",
            get(&base.0, "splot-encode"),
            get(&head.0, "splot-encode"),
            None,
        ));
    }
    let f = |v: Option<u64>| v.map_or_else(|| "—".to_owned(), |n| n.to_string());
    for (name, (bp, bt), (hp, ht), lim) in rows {
        let (dp, dt) = (hp as i64 - bp as i64, ht as i64 - bt as i64);
        let _ = writeln!(
            out,
            "| {name} | {bp} | {hp} | {dp:+} | {} | {bt} | {ht} | {dt:+} | {} |",
            f(lim.map(|x| x.0)),
            f(lim.map(|x| x.1))
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_inclusive_soft_and_hard_limits_with_normalized_paths() {
        let (s, h) = evaluate_source_lines(&[("src/lib.rs".into(), SOFT_LIMIT + 1)]);
        assert!(s == [("src/lib.rs".into(), 1_001)] && h.is_empty());
        assert_eq!(
            evaluate_source_lines(&[("src/lib.rs".into(), HARD_LIMIT + 1)]).1,
            [("src/lib.rs".into(), 2_501)]
        );
        let (s, h) = evaluate_source_lines(&[
            ("src/soft.rs".into(), SOFT_LIMIT),
            (r"src\hard.rs".into(), HARD_LIMIT),
        ]);
        assert!(s == [("src/hard.rs".into(), HARD_LIMIT)] && h.is_empty());
    }

    #[test]
    fn classifies_prod_test_loc_and_structural_violations() {
        let files = BTreeMap::from([
            (
                "crates/splot-core/src/lib.rs".into(),
                "pub trait BadView { fn x(&self); }\npub trait OneImpl { fn y(&self); }\nimpl OneImpl for u8 { fn y(&self) {} }\npub trait TwoImpl { fn z(&self); }\nimpl TwoImpl for u8 { fn z(&self) {} }\nimpl TwoImpl for u16 { fn z(&self) {} }\npub trait Blanket { fn b(&self); }\nimpl<T: Fn() -> u8> Blanket for T { fn b(&self) {} }\n#[cold]\n#[inline(always)]\nfn bad_cold() {}\n#[cfg(test)]\nmod ext_tests;\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n".into(),
            ),
            ("crates/splot-core/src/ext_tests.rs".into(), "fn helper() {}\nfn check() {}\n".into()),
            (
                REC_PART_FILES[1].into(),
                "#[expect(clippy::inline_always, reason = \"fast\")]\n#[inline(always)]\nfn bad_rec() {}\n#[expect(clippy::inline_always, reason = \"measured: ok\")]\n#[inline(always)]\nfn ok_meas() {}\n#[cfg_attr(not(debug_assertions), expect(clippy::inline_always), inline(always))]\nfn ok_rel() {}\n".into(),
            ),
        ]);
        let scan = classify_repo(&files);
        assert_eq!(scan.0["splot-core"], (11, 8));
        let v = check_structural_policy(&scan.2);
        assert_eq!(v.len(), 4, "{v:?}");
        for needle in [
            "BadView",
            "OneImpl",
            "#[cold]",
            "recursive partition traversal",
        ] {
            assert!(
                v.iter().any(|m| m.contains(needle)),
                "{needle} missing in {v:?}"
            );
        }
    }
}
