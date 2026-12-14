// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Startup-only SIMD policy check.

use std::fmt;
use std::path::Path;

use anyhow::Result;

use crate::concurrency_policy::{SourceLine, scan_source_lines};
use crate::util::{report_policy_violations, visit_crate_sources};

const DECODER_RUNTIME_CRATE_PREFIXES: &[&str] = &[
    "crates/splot-core/",
    "crates/splot-decode/",
    "crates/splot-capi/",
    "crates/splot-cli/",
];
const RUNTIME_PROBE_ALLOWLIST: &str = "crates/splot-core/src/simd.rs";
const BASELINE_DISPATCH_ALLOWLIST: &str = "crates/splot-core/src/symbol.rs";
const RUNTIME_PROBE_NEEDLES: &[&str] = &[
    "Level::new",
    "is_x86_feature_detected!",
    "is_aarch64_feature_detected!",
];
const AMBIENT_DISPATCH_NEEDLES: &[&str] = &[
    "Level::baseline",
    "baseline_simd!",
    "fearless_simd::dispatch!",
    "use fearless_simd::dispatch",
];

/// A single policy violation reported by [`evaluate_simd_policy`].
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct SimdViolation {
    /// Workspace-relative file path where the violation occurred.
    pub path: String,
    /// 1-based line number of the offending code.
    pub line_no: usize,
    /// Banned token matched on the line.
    pub needle: &'static str,
    /// Actionable remediation guidance.
    pub message: &'static str,
}

impl fmt::Display for SimdViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: `{}` is banned here; {}",
            self.path, self.line_no, self.needle, self.message
        )
    }
}

/// Evaluates startup-only SIMD rules against pre-collected source lines.
pub(crate) fn evaluate_simd_policy(sources: &[SourceLine<'_>]) -> Vec<SimdViolation> {
    let mut violations = Vec::new();
    for line in sources.iter().filter(|l| !l.in_test) {
        let decoder_runtime = DECODER_RUNTIME_CRATE_PREFIXES
            .iter()
            .any(|p| line.path.starts_with(p));
        let shared_recon = line.path.starts_with("crates/splot-recon/");
        if !decoder_runtime && !shared_recon {
            continue;
        }
        let code = line.text.split("//").next().unwrap_or(line.text);
        if line.path != RUNTIME_PROBE_ALLOWLIST {
            for &needle in RUNTIME_PROBE_NEEDLES {
                if (decoder_runtime || needle == "Level::new") && code.contains(needle) {
                    violations.push(SimdViolation {
                        path: line.path.to_owned(),
                        line_no: line.line_no,
                        needle,
                        message: "probe CPU features only in crates/splot-core/src/simd.rs and propagate `SimdBackend` statically",
                    });
                }
            }
        }
        if decoder_runtime {
            let build_floor = line.path == RUNTIME_PROBE_ALLOWLIST
                && code.trim_start().starts_with("const STATIC_AVX2: bool =");
            for &needle in AMBIENT_DISPATCH_NEEDLES {
                let allowed = needle == "Level::baseline"
                    && (line.path == BASELINE_DISPATCH_ALLOWLIST || build_floor);
                if code.contains(needle) && !allowed {
                    violations.push(SimdViolation {
                        path: line.path.to_owned(),
                        line_no: line.line_no,
                        needle,
                        message: "accept a generic `SimdBackend` or explicit token from startup instead of ambient/per-call dispatch",
                    });
                }
            }
        }
    }
    violations.sort();
    violations.dedup();
    violations
}

/// Verifies decoder crates perform SIMD probing and dispatch only at startup boundaries.
pub(crate) fn check_simd_policy(root: &Path) -> Result<()> {
    let mut violations = Vec::new();
    visit_crate_sources(
        root,
        |_| true,
        |path, text| {
            violations.extend(evaluate_simd_policy(&scan_source_lines(path, text)));
        },
    )?;
    report_policy_violations("check-simd-policy", violations)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src<'a>(path: &'a str, line_no: usize, text: &'a str, in_test: bool) -> SourceLine<'a> {
        SourceLine {
            path,
            line_no,
            text,
            in_test,
        }
    }

    #[test]
    fn allows_clean_allowlisted_and_test_lines() {
        let lines = [
            src(
                "crates/splot-decode/src/filters/gdf_simd.rs",
                10,
                "fn run(backend: SimdBackend) {}",
                false,
            ),
            src(
                RUNTIME_PROBE_ALLOWLIST,
                561,
                "*CACHED_LEVEL.get_or_init(Level::new)",
                false,
            ),
            src(
                BASELINE_DISPATCH_ALLOWLIST,
                222,
                "Level::baseline().as_avx2()",
                false,
            ),
            src(
                "crates/splot-decode/src/filters/gdf_simd.rs",
                1273,
                "baseline_simd!(simd => band_classes_with(simd))",
                true,
            ),
            src(
                "crates/splot-decode/src/prediction/chroma/cfl_luma.rs",
                28,
                "fearless_simd::Level::baseline().as_avx2()",
                true,
            ),
            src(
                RUNTIME_PROBE_ALLOWLIST,
                1,
                "const STATIC_AVX2: bool = matches!(Level::baseline(), Level::Avx2(_) | Level::Avx512(_));",
                false,
            ),
        ];
        assert!(evaluate_simd_policy(&lines).is_empty());
        let v = evaluate_simd_policy(&[src(
            RUNTIME_PROBE_ALLOWLIST,
            2,
            "let level = Level::baseline();",
            false,
        )]);
        assert_eq!((v.len(), v[0].line_no), (1, 2));
    }

    #[test]
    fn flags_probes_and_ambient_dispatch_across_crates() {
        let imported = evaluate_simd_policy(&[
            src(
                "crates/splot-decode/src/example.rs",
                1,
                "use fearless_simd::dispatch as select_backend;",
                false,
            ),
            src(
                "crates/splot-decode/src/example.rs",
                2,
                "dispatch!(stage, frame);",
                false,
            ),
            src(
                "crates/splot-recon/src/example.rs",
                3,
                "let level = Level::new();",
                false,
            ),
            src(
                "crates/splot-recon/src/example.rs",
                4,
                "baseline_simd!(simd => encoder_kernel(simd));",
                false,
            ),
            src(
                BASELINE_DISPATCH_ALLOWLIST,
                5,
                "fearless_simd::dispatch!(level, simd => read_symbol(simd));",
                false,
            ),
        ]);
        assert_eq!(
            imported.iter().map(|v| v.needle).collect::<Vec<_>>(),
            [
                "fearless_simd::dispatch!",
                "use fearless_simd::dispatch",
                "Level::new"
            ]
        );

        let all = evaluate_simd_policy(&[
            src(
                "crates/splot-decode/src/filters/example.rs",
                12,
                "let lvl = Level::new();",
                false,
            ),
            src(
                "crates/splot-decode/src/filters/example.rs",
                13,
                "let tok = Level::baseline().as_avx2();",
                false,
            ),
            src(
                "crates/splot-decode/src/filters/example.rs",
                14,
                "baseline_simd!(simd => run(simd));",
                false,
            ),
            src(
                "crates/splot-decode/src/filters/example.rs",
                15,
                "fearless_simd::dispatch!(lvl, simd => run(simd));",
                false,
            ),
            src(
                "crates/splot-decode/src/filters/example.rs",
                16,
                "let has = is_x86_feature_detected!(\"avx2\");",
                false,
            ),
            src(
                "crates/splot-capi/src/lib.rs",
                99,
                "let has = is_aarch64_feature_detected!(\"neon\");",
                false,
            ),
        ]);
        let rendered: Vec<String> = all.iter().map(ToString::to_string).collect();
        assert_eq!(rendered.len(), 6);
        for (loc, needle) in [
            ("example.rs:12", "Level::new"),
            ("example.rs:13", "Level::baseline"),
            ("example.rs:14", "baseline_simd!"),
            ("example.rs:15", "fearless_simd::dispatch!"),
            ("example.rs:16", "is_x86_feature_detected!"),
            ("splot-capi/src/lib.rs:99", "is_aarch64_feature_detected!"),
        ] {
            assert!(
                rendered
                    .iter()
                    .any(|s| s.contains(loc) && s.contains(needle)),
                "{loc} {needle}"
            );
        }
    }
}
