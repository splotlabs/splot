// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Startup-only SIMD policy check.

use std::path::Path;

use anyhow::Result;

use crate::concurrency_policy::{SourceLine, scan_source_lines};
use crate::util::{report_policy_violations, visit_crate_sources};

const RUNTIME_PREFIXES: &[&str] = &[
    "crates/splot-core/",
    "crates/splot-decode/",
    "crates/splot-capi/",
    "crates/splot-cli/",
];
const PROBE_ALLOWLIST: &str = "crates/splot-core/src/simd.rs";
const BASELINE_ALLOWLIST: &str = "crates/splot-core/src/symbol.rs";
const PROBE_NEEDLES: &[&str] = &[
    "Level::new",
    "is_x86_feature_detected!",
    "is_aarch64_feature_detected!",
];
const DISPATCH_NEEDLES: &[&str] = &[
    "Level::baseline",
    "baseline_simd!",
    "fearless_simd::dispatch!",
    "use fearless_simd::dispatch",
];

pub(crate) fn evaluate_simd_policy(sources: &[SourceLine<'_>]) -> Vec<String> {
    let mut v = Vec::new();
    for l in sources.iter().filter(|l| !l.in_test) {
        let dec = RUNTIME_PREFIXES.iter().any(|p| l.path.starts_with(p));
        if !dec && !l.path.starts_with("crates/splot-recon/") {
            continue;
        }
        let code = l.text.split("//").next().unwrap_or(l.text);
        if l.path != PROBE_ALLOWLIST {
            for &n in PROBE_NEEDLES {
                if (dec || n == "Level::new") && code.contains(n) {
                    v.push(format!("{}:{}: `{n}` is banned here; probe CPU features only in {PROBE_ALLOWLIST} and propagate `SimdBackend` statically", l.path, l.line_no));
                }
            }
        }
        if dec {
            let floor = l.path == PROBE_ALLOWLIST
                && code.trim_start().starts_with("const STATIC_AVX2: bool =");
            for &n in DISPATCH_NEEDLES {
                if code.contains(n)
                    && !(n == "Level::baseline" && (l.path == BASELINE_ALLOWLIST || floor))
                {
                    v.push(format!("{}:{}: `{n}` is banned here; accept a generic `SimdBackend` or explicit token from startup instead of ambient/per-call dispatch", l.path, l.line_no));
                }
            }
        }
    }
    v.sort();
    v.dedup();
    v
}

pub(crate) fn check_simd_policy(root: &Path) -> Result<()> {
    let mut v = Vec::new();
    visit_crate_sources(
        root,
        |_| true,
        |p, t| v.extend(evaluate_simd_policy(&scan_source_lines(p, t))),
    )?;
    report_policy_violations("check-simd-policy", v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s<'a>(path: &'a str, line_no: usize, text: &'a str, in_test: bool) -> SourceLine<'a> {
        SourceLine {
            path,
            line_no,
            text,
            in_test,
        }
    }

    #[test]
    fn allows_clean_allowlisted_and_test_lines() {
        let gdf = "crates/splot-decode/src/filters/gdf_simd.rs";
        let cfl = "crates/splot-decode/src/prediction/chroma/cfl_luma.rs";
        assert!(evaluate_simd_policy(&[
            s(gdf, 10, "fn run(backend: SimdBackend) {}", false),
            s(PROBE_ALLOWLIST, 561, "*CACHED_LEVEL.get_or_init(Level::new)", false),
            s(BASELINE_ALLOWLIST, 222, "Level::baseline().as_avx2()", false),
            s(gdf, 1273, "baseline_simd!(simd => band_classes_with(simd))", true),
            s(cfl, 28, "fearless_simd::Level::baseline().as_avx2()", true),
            s(PROBE_ALLOWLIST, 1, "const STATIC_AVX2: bool = matches!(Level::baseline(), Level::Avx2(_) | Level::Avx512(_));", false),
        ]).is_empty());
        let v = evaluate_simd_policy(&[s(
            PROBE_ALLOWLIST,
            2,
            "let level = Level::baseline();",
            false,
        )]);
        assert!(v.len() == 1 && v[0].contains(":2:"));
    }

    #[test]
    fn flags_probes_and_ambient_dispatch_across_crates() {
        let (dec, rec, flt) = (
            "crates/splot-decode/src/example.rs",
            "crates/splot-recon/src/example.rs",
            "crates/splot-decode/src/filters/example.rs",
        );
        let imp = evaluate_simd_policy(&[
            s(
                dec,
                1,
                "use fearless_simd::dispatch as select_backend;",
                false,
            ),
            s(dec, 2, "dispatch!(stage, frame);", false),
            s(rec, 3, "let level = Level::new();", false),
            s(
                rec,
                4,
                "baseline_simd!(simd => encoder_kernel(simd));",
                false,
            ),
            s(
                BASELINE_ALLOWLIST,
                5,
                "fearless_simd::dispatch!(level, simd => read_symbol(simd));",
                false,
            ),
        ]);
        assert!(imp.len() == 3 && imp[0].contains("fearless_simd::dispatch!"));
        assert!(imp[1].contains("use fearless_simd::dispatch") && imp[2].contains("Level::new"));
        let all = evaluate_simd_policy(&[
            s(flt, 12, "let lvl = Level::new();", false),
            s(flt, 13, "let tok = Level::baseline().as_avx2();", false),
            s(flt, 14, "baseline_simd!(simd => run(simd));", false),
            s(
                flt,
                15,
                "fearless_simd::dispatch!(lvl, simd => run(simd));",
                false,
            ),
            s(
                flt,
                16,
                "let has = is_x86_feature_detected!(\"avx2\");",
                false,
            ),
            s(
                "crates/splot-capi/src/lib.rs",
                99,
                "let has = is_aarch64_feature_detected!(\"neon\");",
                false,
            ),
        ]);
        assert_eq!(all.len(), 6);
        for (loc, n) in [
            ("example.rs:12", "Level::new"),
            ("example.rs:13", "Level::baseline"),
            ("example.rs:14", "baseline_simd!"),
            ("example.rs:15", "fearless_simd::dispatch!"),
            ("example.rs:16", "is_x86_feature_detected!"),
            ("splot-capi/src/lib.rs:99", "is_aarch64_feature_detected!"),
        ] {
            assert!(
                all.iter().any(|x| x.contains(loc) && x.contains(n)),
                "{loc} {n}"
            );
        }
    }
}
