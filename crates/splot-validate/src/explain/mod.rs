// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The diagnostic registry backing `splot explain <rule-id>`.

use serde::Serialize;

mod generated;

/// Catalog entry describing one validator diagnostic rule id.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct DiagnosticInfo {
    /// The stable rule id (e.g. `"obu-header/global-xlayer-required"`).
    pub rule_id: &'static str,
    /// Severity recorded in the registry.
    pub severity: &'static str,
    /// Spec section verbatim, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<&'static str>,
    /// A one-line description of the condition the rule flags.
    pub summary: &'static str,
}

/// Every catalogued diagnostic, sorted by rule id.
#[must_use]
pub fn all() -> &'static [DiagnosticInfo] {
    generated::REGISTRY
}

/// Looks up a diagnostic by its exact rule id, or `None` if unknown.
#[must_use]
pub fn explain(rule_id: &str) -> Option<&'static DiagnosticInfo> {
    generated::REGISTRY
        .binary_search_by(|info| info.rule_id.cmp(rule_id))
        .ok()
        .map(|i| &generated::REGISTRY[i])
}

/// Returns up to eight nearby catalogued rule ids for an unknown-id hint.
#[must_use]
pub fn did_you_mean(rule_id: &str) -> Vec<&'static str> {
    let pick = |f: &dyn Fn(&str) -> bool| -> Vec<&'static str> {
        generated::REGISTRY
            .iter()
            .map(|i| i.rule_id)
            .filter(|id| f(id))
            .take(8)
            .collect()
    };
    let ns = rule_id.split('/').next().unwrap_or(rule_id);
    let hits = pick(&|id| id.split('/').next() == Some(ns));
    if !hits.is_empty() {
        return hits;
    }
    let lead = rule_id.chars().next();
    pick(&|id| id.chars().next() == lead)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_explain_and_hints() {
        let ids: Vec<&str> = all().iter().map(|i| i.rule_id).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted);
        sorted.dedup();
        assert_eq!(ids.len(), sorted.len());
        assert!(all().len() >= 200);
        let info = explain("bitstream/parse-error").unwrap();
        assert!(info.rule_id == "bitstream/parse-error" && !info.summary.is_empty());
        assert!(explain("obu-header/this-id-does-not-exist").is_none());
        let hits = did_you_mean("obu-header/does-not-exist");
        assert!(
            !hits.is_empty()
                && hits.len() <= 8
                && hits.iter().all(|id| id.starts_with("obu-header/"))
        );
        assert!(
            did_you_mean(&format!("{}-{}/x", "zzz", "unknown")).is_empty()
                && !did_you_mean(&format!("{}-{}/x", "b", "unknown")).is_empty()
                && did_you_mean(&format!("{}-{}/x", "b", "unknown")).len() <= 8
        );
    }
}
