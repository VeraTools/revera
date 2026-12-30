use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Low,
    Medium,
    High,
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Severity::High => "high",
            Severity::Medium => "medium",
            Severity::Low => "low",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ValidationStatus {
    Accepted,
    Rejected,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    pub path: String,
    #[serde(default)]
    pub start_line: u32,
    #[serde(default)]
    pub end_line: u32,
    #[serde(default)]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub defect_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_of: Option<String>,
    pub severity: Severity,
    pub file: String,
    pub start_line: u32,
    #[serde(default)]
    pub end_line: Option<u32>,
    pub title: String,
    pub claim: String,
    #[serde(default)]
    pub trigger: String,
    #[serde(default)]
    pub impact: String,
    #[serde(default)]
    pub introduced_by_change: bool,
    #[serde(default)]
    pub supporting_evidence: Vec<Evidence>,
    #[serde(default, deserialize_with = "lenient_string_vec")]
    pub counterevidence_checked: Vec<String>,
    #[serde(default)]
    pub validation_status: Option<ValidationStatus>,
    /// The investigator's proposal. Never published: only `validated_fix`
    /// is rendered.
    #[serde(default)]
    pub suggested_fix: Option<String>,
    /// Remedy text the fresh validator approved or wrote in this run.
    #[serde(
        default,
        deserialize_with = "lenient_fix",
        skip_serializing_if = "Option::is_none"
    )]
    pub validated_fix: Option<String>,
    /// Exact replacement checked against the immutable reviewed head by Rust.
    #[serde(
        default,
        deserialize_with = "lenient_suggestion",
        skip_serializing_if = "Option::is_none"
    )]
    pub suggestion: Option<Suggestion>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub rationale: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
}

impl Finding {
    /// Controller-created repair context from an explicitly carried report entry.
    /// This is not a validator verdict and does not make a finding publishable.
    pub fn is_carried(&self) -> bool {
        self.source == "carried" && self.validation_status.is_none()
    }

    /// Use the same identity as the redacted report and persisted review state.
    pub fn id(&self) -> String {
        finding_id(
            &crate::redact::text(&self.file),
            &crate::redact::text(&self.defect_key),
        )
    }
}

pub fn finding_id(file: &str, defect_key: &str) -> String {
    let mut h = Sha256::new();
    h.update(file.as_bytes());
    h.update([0u8]);
    h.update(defect_key.as_bytes());
    hex::encode(h.finalize())[..12].to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    pub validation_status: ValidationStatus,
    #[serde(default, deserialize_with = "lenient_string_vec")]
    pub counterevidence_checked: Vec<String>,
    #[serde(default)]
    pub severity: Option<Severity>,
    #[serde(default)]
    pub start_line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
    #[serde(default)]
    pub rationale: String,
    /// Approved or replacement remedy. Anything but a non-blank string is
    /// treated as absent so a malformed optional field cannot discard the
    /// verdict itself.
    #[serde(default, deserialize_with = "lenient_fix")]
    pub fix: Option<String>,
    #[serde(default, deserialize_with = "lenient_suggestion")]
    pub suggestion: Option<Suggestion>,
    /// Recheck only: the source confirms what a reply explained.
    #[serde(default, deserialize_with = "lenient_flag")]
    pub explained_by_reply: bool,
    /// The code that confirms the reply; checked against the head by Rust.
    #[serde(default, deserialize_with = "lenient_quotes")]
    pub confirming_code: Vec<Quote>,
}

/// Lines a verdict quotes from a file at the reviewed head.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quote {
    pub path: String,
    pub quote: String,
}

/// A malformed list counts as no proof, not as a verdict error.
fn lenient_quotes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Quote>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suggestion {
    pub start_line: u32,
    pub end_line: u32,
    /// Exact bytes of the original range, including its final newline if present.
    pub original: String,
    pub replacement: String,
}

fn lenient_suggestion<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Suggestion>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedCounts {
    pub total: u64,
    pub high: u64,
    pub medium: u64,
    pub low: u64,
}

fn count_severities<'a>(severities: impl Iterator<Item = &'a str>) -> AcceptedCounts {
    let mut counts = AcceptedCounts::default();
    for severity in severities {
        counts.total += 1;
        match severity {
            "high" => counts.high += 1,
            "medium" => counts.medium += 1,
            "low" => counts.low += 1,
            _ => {}
        }
    }
    counts
}

pub fn accepted_counts(findings: &[Finding]) -> AcceptedCounts {
    count_severities(
        findings
            .iter()
            .filter(|f| f.validation_status == Some(ValidationStatus::Accepted))
            .filter(|f| f.duplicate_of.is_none())
            .map(|f| match f.severity {
                Severity::High => "high",
                Severity::Medium => "medium",
                Severity::Low => "low",
            }),
    )
}

pub fn accepted_values(report: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    report["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["validation_status"].as_str() == Some("accepted"))
        .filter(|f| f["duplicate_of"].is_null())
}

pub fn accepted_counts_json(report: &serde_json::Value) -> AcceptedCounts {
    count_severities(accepted_values(report).map(|f| f["severity"].as_str().unwrap_or("")))
}

fn has_unsafe_suggestion_char(s: &str) -> bool {
    s.chars().any(|c| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(
                c,
                '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{2060}'..='\u{2064}'
                    | '\u{061C}'
                    | '\u{FEFF}'
                    | '\u{E0000}'..='\u{E007F}'
            )
    })
}

/// Fail closed unless this is an exact, small replacement of added RIGHT-side lines.
pub fn checked_suggestion(
    f: &Finding,
    suggestion: &Suggestion,
    diff: &crate::diff::DiffSet,
    head: &str,
) -> Option<Suggestion> {
    use crate::diff::DiffLineKind;
    let s = suggestion;
    if f.validation_status != Some(ValidationStatus::Accepted)
        || s.start_line == 0
        || s.end_line < s.start_line
        || s.end_line - s.start_line >= 10
        || s.start_line != f.start_line
        || s.end_line != f.end_line.unwrap_or(f.start_line)
        || s.replacement.is_empty()
        || s.replacement.len() > 2000
        || s.replacement.lines().count() > 20
        || [&s.original, &s.replacement].iter().any(|v| {
            has_unsafe_suggestion_char(v)
                || v.contains("<!--")
                || crate::redact::text(v).as_ref() != v.as_str()
        })
        || crate::tools::is_sensitive_path(&f.file)
    {
        return None;
    }
    let file = diff.file(&f.file)?;
    if file.new_path != f.file
        || !file.hunks.iter().any(|h| {
            (s.start_line..=s.end_line).all(|n| {
                h.lines
                    .iter()
                    .any(|l| l.new_no == Some(n) && l.kind == DiffLineKind::Add)
            })
        })
    {
        return None;
    }
    let lines: Vec<_> = head.split_inclusive('\n').collect();
    let range = lines.get(s.start_line as usize - 1..s.end_line as usize)?;
    (range.concat() == s.original).then(|| s.clone())
}

fn lenient_fix<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    })
}

/// Only a literal `true` counts; a malformed optional flag is not a verdict error.
fn lenient_flag<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(d)? == serde_json::Value::Bool(true))
}

fn lenient_string_vec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    let strings_only = |items: Vec<serde_json::Value>| -> Result<Vec<String>, D::Error> {
        items
            .into_iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s),
                _ => Err(serde::de::Error::custom(
                    "counterevidence_checked items must be strings",
                )),
            })
            .collect()
    };
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => Ok(vec![]),
        serde_json::Value::Array(items) => strings_only(items),
        serde_json::Value::String(s) => match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(serde_json::Value::Array(items)) => strings_only(items),
            _ if !s.trim().is_empty() => Ok(vec![s]),
            _ => Ok(vec![]),
        },
        _ => Err(serde::de::Error::custom(
            "counterevidence_checked must be an array of strings or a string",
        )),
    }
}

fn lines_overlap(a: &Finding, b: &Finding) -> bool {
    let a_end = a.end_line.unwrap_or(a.start_line);
    let b_end = b.end_line.unwrap_or(b.start_line);
    a.start_line <= b_end && b.start_line <= a_end
}

fn titles_similar(a: &str, b: &str) -> bool {
    // Repeated words must not give one scout extra votes or make the
    // decision depend on which scout finished first.
    fn words(title: &str) -> impl Iterator<Item = &str> {
        title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
    }
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let total = words(&a).count().max(words(&b).count());
    let a: std::collections::HashSet<_> = words(&a).collect();
    let b: std::collections::HashSet<_> = words(&b).collect();
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || a.intersection(&b).count() * 5 >= total * 3
}

/// Merge candidates: same file and (same defect_key OR overlapping line ranges
/// with >=60% shared normalized title tokens). Keep highest severity, union
/// evidence, record all sources.
pub fn collapse(candidates: Vec<Finding>) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    for mut c in candidates {
        c.sources = {
            let mut s = c.sources.clone();
            if !c.source.is_empty() && !s.contains(&c.source) {
                s.push(c.source.clone());
            }
            s
        };
        let dup = out.iter().position(|o| {
            o.file == c.file
                && (o.defect_key == c.defect_key
                    || (lines_overlap(o, &c) && titles_similar(&o.title, &c.title)))
        });
        match dup {
            Some(i) => {
                let o = &mut out[i];
                if o.category.is_empty() && !c.category.is_empty() {
                    o.category.clone_from(&c.category);
                }
                if c.severity > o.severity {
                    o.severity = c.severity;
                }
                for e in c.supporting_evidence {
                    if !o.supporting_evidence.iter().any(|x| {
                        x.path == e.path && x.start_line == e.start_line && x.note == e.note
                    }) {
                        o.supporting_evidence.push(e);
                    }
                }
                for s in c.sources {
                    if !o.sources.contains(&s) {
                        o.sources.push(s);
                    }
                }
                // Keep the more detailed claim for the validator.
                if c.claim.len() > o.claim.len() {
                    o.claim = c.claim;
                }
                if c.suggested_fix.is_some() && o.suggested_fix.is_none() {
                    o.suggested_fix = c.suggested_fix;
                }
            }
            None => out.push(c),
        }
    }
    out
}
