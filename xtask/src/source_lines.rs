// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-file size, base-revision line gate, structural anti-slop, and PR delta checks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};

use crate::util::{
    fail_if_nonempty, ident_at, is_ident_byte, read_text, rel_slash_path, report_policy_violations,
    run_git, strip_code_line, strip_vis, tracked_files, trailer_values,
};

const SOFT_LIMIT: usize = 1_000;
const HARD_LIMIT: usize = 2_500;
const ALLOWED_SINGLE_IMPL: &[&str] = &["LeafDecoder"];
const REC_PART_FILES: &[&str] = &[
    "crates/splot-decode/src/bitstream/tile_payload/partition_traversal/tree_walk.rs",
    "crates/splot-decode/src/bitstream/tile_payload/cdf/partition_read.rs",
];

/// Line counts at the merge base of HEAD and `--base`, `SPLOT_LOC_BASE`, or
/// `origin/main` are the ceilings. A `Loc-Accept: <unit> +N <reason>` trailer
/// on a commit after that base accepts growth of one unit.
#[derive(Debug)]
pub(crate) struct LineGate {
    pub(crate) base: String,
    accepted: BTreeMap<String, u64>,
}

impl LineGate {
    pub(crate) fn open(root: &Path, base_rev: Option<&str>) -> Result<Self> {
        let env = std::env::var("SPLOT_LOC_BASE").ok();
        let rev = base_rev
            .or(env.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or("origin/main");
        let base = run_git(root, &["merge-base", rev, "HEAD"]).with_context(|| {
            format!("line gates need base revision `{rev}`: fetch it, pass `--base <rev>`, or set SPLOT_LOC_BASE")
        })?;
        let base = base.trim().to_owned();
        let trailers = trailer_values(root, &format!("{base}..HEAD"), "Loc-Accept")?;
        Ok(Self {
            accepted: parse_accepts(&trailers)?,
            base,
        })
    }

    pub(crate) fn enforce(&self, check: &str, unit: &str, head: u64, base: u64) -> Result<()> {
        let accepted = self.accepted.get(unit).copied().unwrap_or(0);
        if head > base + accepted {
            bail!(
                "{check}: {unit} grew from {base} at base {} to {head} (accepted: +{accepted}); simplify first, and only for net-new capability add the commit trailer `Loc-Accept: {unit} +{} <reason>`; if that base is stale, fetch it or set SPLOT_LOC_BASE",
                &self.base[..self.base.len().min(12)],
                head - base
            );
        }
        Ok(())
    }
}

fn parse_accepts(values: &[String]) -> Result<BTreeMap<String, u64>> {
    let mut accepted = BTreeMap::new();
    for value in values {
        let mut words = value.split_whitespace();
        let unit = words.next();
        let lines = words
            .next()
            .and_then(|w| w.strip_prefix('+')?.parse::<u64>().ok());
        let (Some(unit), Some(lines), Some(_)) = (unit, lines, words.next()) else {
            bail!("malformed `Loc-Accept: {value}`; expected `<unit> +N <reason>`");
        };
        let most = accepted.entry(unit.to_owned()).or_default();
        *most = lines.max(*most);
    }
    Ok(accepted)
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
    let hard_msgs: Vec<String> = hard
        .iter()
        .map(|(p, n)| format!("{p} has {n} line(s), above {HARD_LIMIT}"))
        .collect();
    fail_if_nonempty(
        "source-line hard violation: ",
        &hard_msgs,
        format_args!("check-source-lines: {} hard violation(s)", hard.len()),
    )?;
    let scan = classify_repo(&files);
    let gate = LineGate::open(root, base_rev)?;
    let base = classify_repo(&base_files(root, &gate.base, "rs")?);
    let md = render_delta_markdown(&gate.base, &base, &scan);
    if base_rev.is_some() {
        println!("{md}");
    }
    if base.0 != scan.0
        && let Some(p) = std::env::var_os("GITHUB_STEP_SUMMARY")
    {
        writeln!(
            OpenOptions::new().create(true).append(true).open(p)?,
            "\n{md}"
        )?;
    }
    report_policy_violations("check-structural-policy", check_structural_policy(&scan.2))?;
    let over = loc_growth(&gate, &base, &scan);
    fail_if_nonempty(
        "error: ",
        &over,
        format_args!(
            "check-source-lines: {} LOC unit(s) grew past base {}",
            over.len(),
            gate.base
        ),
    )?;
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
            let mod_name = strip_vis(s)
                .strip_prefix("mod ")
                .and_then(|r| r.trim_start().strip_suffix(';'))
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.bytes().all(is_ident_byte));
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

fn loc_growth(gate: &LineGate, base: &RepoScan, head: &RepoScan) -> Vec<String> {
    let mut over = Vec::new();
    for (target, &(prod, test)) in head.0.iter().filter(|(t, _)| *t != "splot-encode") {
        let (base_prod, base_test) = base.0.get(target).copied().unwrap_or_default();
        for (kind, head, base) in [("prod", prod, base_prod), ("test", test, base_test)] {
            let unit = format!("{target}:{kind}");
            over.extend(
                gate.enforce("loc-gate", &unit, head, base)
                    .err()
                    .map(|e| e.to_string()),
            );
        }
    }
    over
}

fn is_word(s: &str, i: usize, len: usize) -> bool {
    (i == 0 || !is_ident_byte(s.as_bytes()[i - 1]))
        && (i + len >= s.len() || !is_ident_byte(s.as_bytes()[i + len]))
}
fn close_angle(b: &[u8], i: usize) -> bool {
    b[i] == b'>' && (i == 0 || !matches!(b[i - 1], b'-' | b'='))
}
fn bracket_delta(b: &[u8], i: usize) -> i32 {
    i32::from(matches!(b[i], b'<' | b'(' | b'['))
        - i32::from(matches!(b[i], b')' | b']') || close_angle(b, i))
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
                    if x < pb.len() {
                        pd += bracket_delta(pb, x);
                    }
                    if (x == pb.len() || pb[x] == b',') && pd == 0 {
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
                d = (d + bracket_delta(rb, k)).max(0);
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
            let s = strip_vis(line);
            let s = s.strip_prefix("unsafe ").map_or(s, str::trim_start);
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

/// Text of every `ext` file in the tree of `rev`, by repository path.
pub(crate) fn base_files(root: &Path, rev: &str, ext: &str) -> Result<BTreeMap<String, String>> {
    let tree = run_git(root, &["ls-tree", "-r", rev])?;
    let entries: Vec<(String, String)> = tree
        .lines()
        .filter_map(|l| {
            let (meta, p) = l.split_once('\t')?;
            let p = p.replace('\\', "/");
            let mut c = meta.split_whitespace();
            let (_, k, sha) = (c.next()?, c.next()?, c.next()?);
            (Path::new(&p)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
                && k == "blob")
                .then(|| (sha.to_owned(), p))
        })
        .collect();
    let mut files = BTreeMap::new();
    for chunk in entries.chunks(256) {
        let mut child = Command::new("git")
            .current_dir(root)
            .args(["cat-file", "--batch"])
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
    Ok(files)
}

fn render_delta_markdown(rev: &str, base: &RepoScan, head: &RepoScan) -> String {
    type DeltaRow<'a> = (&'a str, (u64, u64), (u64, u64));
    let short = &rev[..rev.len().min(12)];
    let mut out = format!(
        "### Rust LOC delta: head vs base `{short}`\n\n| Target | Base Prod | Head Prod | Δ Prod | Base Test | Head Test | Δ Test |\n|---|---:|---:|---:|---:|---:|---:|\n"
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
        .map(|&t| (t, get(&base.0, t), get(&head.0, t)))
        .collect();
    rows.push(("**NON-ENCODE TOTAL**", base.1, head.1));
    if tgts.contains("splot-encode") {
        rows.push((
            "splot-encode (WIP)",
            get(&base.0, "splot-encode"),
            get(&head.0, "splot-encode"),
        ));
    }
    for (name, (bp, bt), (hp, ht)) in rows {
        let (dp, dt) = (hp as i64 - bp as i64, ht as i64 - bt as i64);
        let _ = writeln!(
            out,
            "| {name} | {bp} | {hp} | {dp:+} | {bt} | {ht} | {dt:+} |"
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
    fn line_gate_accepts_only_growth_a_trailer_states() {
        let parse =
            |xs: &[&str]| parse_accepts(&xs.iter().map(|&x| x.to_owned()).collect::<Vec<_>>());
        let accepted = parse(&["a:prod +2 small table", "a:prod +5 new syntax element"]).unwrap();
        let gate = LineGate {
            base: "b".into(),
            accepted,
        };
        for (unit, head, ok) in [
            ("a:prod", 105, true),
            ("a:prod", 106, false),
            ("a:test", 99, true),
            ("a:test", 101, false),
        ] {
            let got = gate
                .enforce("c", unit, head, 100)
                .map_err(|e| e.to_string());
            let want = format!(
                "`Loc-Accept: {unit} +{} <reason>`",
                head.saturating_sub(100)
            );
            assert_eq!(got.is_ok(), ok, "{unit} {head}");
            assert!(
                got.is_ok() || got.is_err_and(|e| e.contains(&want) && e.contains("at base b to")),
                "{unit} {head}"
            );
        }
        for bad in ["a:prod 5 reason", "a:prod +5", "+5 reason"] {
            let err = parse(&[bad]).unwrap_err().to_string();
            assert!(err.contains("malformed `Loc-Accept"), "{bad}: {err}");
        }
        let scan = |targets: &[(&str, (u64, u64))]| -> RepoScan {
            let by_target = targets.iter().map(|&(t, n)| (t.to_owned(), n)).collect();
            (by_target, (0, 0), BTreeMap::new())
        };
        let base = scan(&[("a", (100, 100)), ("splot-encode", (1, 1))]);
        let head = scan(&[("a", (105, 101)), ("new", (3, 0)), ("splot-encode", (9, 9))]);
        let over = loc_growth(&gate, &base, &head);
        assert_eq!(over.len(), 2, "{over:?}");
        assert!(
            over[0].contains("a:test") && over[1].contains("new:prod"),
            "{over:?}"
        );
    }

    #[test]
    fn line_gates_compare_the_work_tree_with_the_base_commit() {
        let (lib, base_lib) = ("crates/a/src/lib.rs", "// note\nfn a() {}\n");
        let files = [
            (lib, base_lib),
            ("README.md", "one\n"),
            ("tools/docs/budget.toml", ""),
        ];
        let dir = crate::util::TestDir::new("xtask-line-gate", &files);
        let git = |args: &str| {
            let cmd = format!("-c user.name=t -c user.email=t@t -c commit.gpgsign=false {args}");
            run_git(&dir, &cmd.split(' ').collect::<Vec<_>>()).unwrap()
        };
        let base_ref = "update-ref refs/remotes/origin/main HEAD";
        for args in ["init -q", "add .", "commit -qm base", base_ref] {
            git(args);
        }
        let checks: [fn(&Path) -> Result<()>; 2] = [
            crate::comment_density::check_comment_density,
            crate::doc_budget::check_doc_budget,
        ];
        assert!(checks.iter().all(|check| check(&dir).is_ok()));
        dir.write(lib, "// note\n// more\nfn a() {}\n");
        dir.write("README.md", "one\ntwo\n");
        assert!(checks.iter().all(|check| check(&dir).is_err()));
        let trailers = "Loc-Accept: comments +1 reason\nLoc-Accept: docs:lines +1 reason\n";
        dir.write("msg", format!("grow\n\n{trailers}"));
        git("commit -qaF msg");
        assert!(checks.iter().all(|check| check(&dir).is_ok()));
        let gate = LineGate::open(&dir, None).unwrap();
        assert_eq!(gate.base, git("rev-parse HEAD~1").trim());
        assert_eq!(base_files(&dir, &gate.base, "rs").unwrap()[lib], base_lib);
        let missing = LineGate::open(&dir, Some("no-such-rev")).unwrap_err();
        assert!(missing.to_string().contains("--base <rev>"), "{missing}");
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
