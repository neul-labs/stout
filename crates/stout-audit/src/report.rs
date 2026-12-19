//! Audit report types

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Severity level of a vulnerability
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn parse_severity(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" | "moderate" => Some(Self::Medium),
            "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    pub fn color(&self) -> &'static str {
        match self {
            Self::Low => "blue",
            Self::Medium => "yellow",
            Self::High => "red",
            Self::Critical => "magenta",
        }
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A single vulnerability finding
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    /// Vulnerability ID (CVE-xxx or GHSA-xxx)
    pub id: String,

    /// Formula name
    pub formula: String,

    /// Installed version
    pub installed_version: String,

    /// Summary of the vulnerability
    pub summary: Option<String>,

    /// Severity level
    pub severity: Option<Severity>,

    /// Fixed version (if known)
    pub fixed_version: Option<String>,

    /// Affected version range
    pub affected_versions: Option<String>,

    /// Reference URLs
    pub references: Vec<String>,
}

impl Finding {
    /// Get a display-friendly severity string
    pub fn severity_display(&self) -> &str {
        self.severity.map(|s| s.as_str()).unwrap_or("unknown")
    }
}

/// Audit report containing all findings
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AuditReport {
    /// Findings grouped by formula.
    ///
    /// A `BTreeMap` keeps the JSON output (and therefore golden files and CI
    /// diffs) in a stable order; a `HashMap` serialised in random order.
    pub findings: BTreeMap<String, Vec<Finding>>,

    /// Count of each severity level
    pub severity_counts: SeverityCounts,

    /// Formulas that were scanned
    pub scanned_formulas: Vec<String>,

    /// Formulas without vulnerability data
    pub unmapped_formulas: Vec<String>,
}

/// Counts of vulnerabilities by severity
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SeverityCounts {
    pub critical: usize,
    pub high: usize,
    pub medium: usize,
    pub low: usize,
    pub unknown: usize,
}

impl SeverityCounts {
    pub fn total(&self) -> usize {
        self.critical + self.high + self.medium + self.low + self.unknown
    }

    pub fn increment(&mut self, severity: Option<Severity>) {
        match severity {
            Some(Severity::Critical) => self.critical += 1,
            Some(Severity::High) => self.high += 1,
            Some(Severity::Medium) => self.medium += 1,
            Some(Severity::Low) => self.low += 1,
            None => self.unknown += 1,
        }
    }
}

impl AuditReport {
    /// Create a new empty report
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a finding to the report
    pub fn add_finding(&mut self, finding: Finding) {
        self.severity_counts.increment(finding.severity);
        self.findings
            .entry(finding.formula.clone())
            .or_default()
            .push(finding);
    }

    /// Check if there are any findings
    pub fn has_findings(&self) -> bool {
        !self.findings.is_empty()
    }

    /// Total number of findings
    pub fn total_findings(&self) -> usize {
        self.severity_counts.total()
    }

    /// Check if any findings exceed the given severity threshold
    pub fn exceeds_threshold(&self, threshold: Severity) -> bool {
        match threshold {
            Severity::Low => self.severity_counts.total() > 0,
            Severity::Medium => {
                self.severity_counts.medium > 0
                    || self.severity_counts.high > 0
                    || self.severity_counts.critical > 0
            }
            Severity::High => self.severity_counts.high > 0 || self.severity_counts.critical > 0,
            Severity::Critical => self.severity_counts.critical > 0,
        }
    }

    /// Get all findings sorted by severity (critical first)
    pub fn sorted_findings(&self) -> Vec<&Finding> {
        let mut findings: Vec<_> = self.findings.values().flatten().collect();
        findings.sort_by(|a, b| {
            let sev_a = a.severity.unwrap_or(Severity::Low);
            let sev_b = b.severity.unwrap_or(Severity::Low);
            // Findings live in a HashMap, so equal severities would otherwise
            // come out in randomised order. Break ties on the formula and
            // advisory id to keep CLI output and golden files stable.
            sev_b
                .cmp(&sev_a) // Descending order (critical first)
                .then_with(|| a.formula.cmp(&b.formula))
                .then_with(|| a.id.cmp(&b.id))
        });
        findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(id: &str, formula: &str, severity: Option<Severity>) -> Finding {
        Finding {
            id: id.to_string(),
            formula: formula.to_string(),
            installed_version: "1.0.0".to_string(),
            summary: None,
            severity,
            fixed_version: None,
            affected_versions: None,
            references: Vec::new(),
        }
    }

    /// A report with one finding of each severity, including unknown.
    fn report_with_every_severity() -> AuditReport {
        let mut report = AuditReport::new();
        report.add_finding(finding("LOW-1", "pkg", Some(Severity::Low)));
        report.add_finding(finding("MED-1", "pkg", Some(Severity::Medium)));
        report.add_finding(finding("HIGH-1", "pkg", Some(Severity::High)));
        report.add_finding(finding("CRIT-1", "pkg", Some(Severity::Critical)));
        report.add_finding(finding("UNK-1", "pkg", None));
        report
    }

    #[test]
    fn parse_severity_accepts_each_level() {
        assert_eq!(Severity::parse_severity("low"), Some(Severity::Low));
        assert_eq!(Severity::parse_severity("medium"), Some(Severity::Medium));
        assert_eq!(Severity::parse_severity("high"), Some(Severity::High));
        assert_eq!(
            Severity::parse_severity("critical"),
            Some(Severity::Critical)
        );
    }

    #[test]
    fn parse_severity_accepts_moderate_as_medium() {
        assert_eq!(Severity::parse_severity("moderate"), Some(Severity::Medium));
    }

    #[test]
    fn parse_severity_is_case_insensitive() {
        assert_eq!(Severity::parse_severity("HIGH"), Some(Severity::High));
        assert_eq!(Severity::parse_severity("Moderate"), Some(Severity::Medium));
        assert_eq!(
            Severity::parse_severity("cRiTiCaL"),
            Some(Severity::Critical)
        );
    }

    #[test]
    fn parse_severity_rejects_unknown_strings() {
        assert_eq!(Severity::parse_severity("severe"), None);
        assert_eq!(Severity::parse_severity(""), None);
    }

    #[test]
    fn empty_report_exceeds_no_threshold() {
        let report = AuditReport::new();
        for threshold in [
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            assert!(!report.exceeds_threshold(threshold), "{threshold}");
        }
    }

    #[test]
    fn report_with_every_severity_exceeds_every_threshold() {
        let report = report_with_every_severity();
        for threshold in [
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ] {
            assert!(report.exceeds_threshold(threshold), "{threshold}");
        }
    }

    #[test]
    fn single_finding_exceeds_thresholds_at_or_below_its_severity() {
        let levels = [
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ];
        for found in levels {
            let mut report = AuditReport::new();
            report.add_finding(finding("ID", "pkg", Some(found)));
            for threshold in levels {
                assert_eq!(
                    report.exceeds_threshold(threshold),
                    found >= threshold,
                    "finding {found}, threshold {threshold}"
                );
            }
        }
    }

    #[test]
    fn unknown_severity_only_exceeds_the_low_threshold() {
        let mut report = AuditReport::new();
        report.add_finding(finding("UNK-1", "pkg", None));

        assert!(report.exceeds_threshold(Severity::Low));
        assert!(!report.exceeds_threshold(Severity::Medium));
        assert!(!report.exceeds_threshold(Severity::High));
        assert!(!report.exceeds_threshold(Severity::Critical));
    }

    #[test]
    fn sorted_findings_puts_critical_first_and_unknown_with_low() {
        let report = report_with_every_severity();

        let sorted = report.sorted_findings();
        let severities: Vec<Severity> = sorted
            .iter()
            .map(|f| f.severity.unwrap_or(Severity::Low))
            .collect();

        assert_eq!(sorted.len(), 5);
        assert_eq!(sorted[0].id, "CRIT-1");
        assert_eq!(sorted[1].id, "HIGH-1");
        assert_eq!(sorted[2].id, "MED-1");
        // The last two are the low and the unknown finding, in either order.
        let mut tail: Vec<&str> = sorted[3..].iter().map(|f| f.id.as_str()).collect();
        tail.sort_unstable();
        assert_eq!(tail, ["LOW-1", "UNK-1"]);
        assert!(severities.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn counts_and_total_across_two_formulas() {
        let mut report = AuditReport::new();
        report.add_finding(finding("A-1", "openssl", Some(Severity::Critical)));
        report.add_finding(finding("A-2", "openssl", Some(Severity::High)));
        report.add_finding(finding("B-1", "curl", Some(Severity::High)));
        report.add_finding(finding("B-2", "curl", None));

        let counts = &report.severity_counts;
        assert_eq!(counts.critical, 1);
        assert_eq!(counts.high, 2);
        assert_eq!(counts.medium, 0);
        assert_eq!(counts.low, 0);
        assert_eq!(counts.unknown, 1);
        assert_eq!(counts.total(), 4);
        assert_eq!(report.total_findings(), 4);
        assert!(report.has_findings());
        assert_eq!(report.findings["openssl"].len(), 2);
        assert_eq!(report.findings["curl"].len(), 2);
    }
    #[test]
    fn sorted_findings_is_deterministic() {
        let mut report = AuditReport::new();
        report.add_finding(finding("CVE-2024-0002", "zlib", Some(Severity::High)));
        report.add_finding(finding("CVE-2024-0001", "openssl", Some(Severity::High)));
        report.add_finding(finding(
            "CVE-2024-0003",
            "openssl",
            Some(Severity::Critical),
        ));
        report.add_finding(finding("CVE-2024-0000", "curl", Some(Severity::Low)));

        let got: Vec<(&str, &str)> = report
            .sorted_findings()
            .iter()
            .map(|f| (f.formula.as_str(), f.id.as_str()))
            .collect();

        assert_eq!(
            got,
            vec![
                ("openssl", "CVE-2024-0003"),
                ("openssl", "CVE-2024-0001"),
                ("zlib", "CVE-2024-0002"),
                ("curl", "CVE-2024-0000"),
            ]
        );
    }
}
