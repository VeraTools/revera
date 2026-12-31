use crate::findings::{Finding, ValidationStatus};
use crate::report::RunStatus;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bump when the meaning of stored fields changes. Older blobs are still
/// read (findings and publication ids are kept) but never trusted as a
/// completed review of the current content.
pub const STATE_VERSION: u32 = 3;
/// Upper bound on findings retained in state (resolved/rejected are dropped
/// first) so the embedded blob stays small.
pub const MAX_STATE_FINDINGS: usize = 200;
const MAX_TEXT: usize = 400;
const MAX_EVIDENCE: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingState {
    Open,
    Uncertain,
    Resolved,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateFinding {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    pub status: FindingState,
    pub file: String,
    pub start_line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<u32>,
    pub title: String,
    #[serde(default)]
    pub posted: bool,
    /// True when reopened from `Resolved` and awaiting re-posting.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reopened: bool,
    /// defect_key retained so recheck prompts can name the defect.
    #[serde(default)]
    pub defect_key: String,
    #[serde(default)]
    pub severity: crate::findings::Severity,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub claim: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trigger: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub impact: String,
    /// Compact `path:line note` or `path:first-last note` references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<String>,
    /// Set on a `Resolved` finding that a reply explained. It is not raised
    /// again while the cited and quoted code is unchanged. Older versions ignore this and
    /// see an ordinary resolved finding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<Withdrawal>,
    /// The commit the flagged line numbers were read at, when it is not
    /// `reviewed_head`: no later verdict confirmed or moved them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_at: Option<String>,
    /// The same for the evidence, which a recheck never moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_at: Option<String>,
}

/// The commits a finding's line numbers belong to.
#[derive(Debug, Clone)]
pub struct ReadAt {
    pub lines: String,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Withdrawal {
    /// The validator's reason.
    pub reason: String,
    pub code: Vec<CodeRef>,
}

/// Content of a cited range, independent of its line numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeRef {
    pub path: String,
    /// 0 for the whole file: `hash` is then its blob id, empty while the file is absent.
    pub lines: u32,
    pub hash: String,
    /// Sum of the line hashes, to find the range without hashing every window.
    pub sum: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReviewState {
    #[serde(default)]
    pub version: u32,
    pub reviewed_head: String,
    pub reviewed_base: String,
    /// `git patch-id --stable` of base...head. Informational: identical
    /// patch-ids do not prove identical code (whitespace/string changes).
    #[serde(default)]
    pub patch_id: String,
    /// Identity of the last review (base, exact head tree, review-affecting
    /// config). Reuse requires an exact match *and* `last_status == Complete`.
    #[serde(default)]
    pub review_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<RunStatus>,
    /// Id of the managed summary comment, when one was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_comment_id: Option<u64>,
    #[serde(default)]
    pub findings: Vec<StateFinding>,
}

/// `Finding::source` of a finding rebuilt from this state.
pub const PRIOR: &str = "prior";

fn clip(s: &str) -> String {
    crate::text::truncate_bytes(s, MAX_TEXT)
}

fn redact_and_clip(s: &str) -> String {
    clip(&crate::redact::text(s))
}

impl StateFinding {
    fn from_finding(f: &Finding, status: FindingState) -> Self {
        Self {
            id: f.id(),
            category: crate::redact::text(&f.category).into_owned(),
            status,
            file: f.file.clone(),
            start_line: f.start_line,
            end_line: f.end_line,
            title: crate::redact::text(&f.title).into_owned(),
            posted: false,
            reopened: false,
            defect_key: f.defect_key.clone(),
            severity: f.severity,
            claim: redact_and_clip(&f.claim),
            trigger: redact_and_clip(&f.trigger),
            impact: redact_and_clip(&f.impact),
            evidence: f
                .supporting_evidence
                .iter()
                .take(MAX_EVIDENCE)
                .map(|e| {
                    let mut s = format!("{}:{}", crate::redact::text(&e.path), e.start_line);
                    if e.end_line > e.start_line {
                        s.push_str(&format!("-{}", e.end_line));
                    }
                    if !e.note.is_empty() {
                        s.push_str(&format!(" {}", redact_and_clip(&e.note)));
                    }
                    s
                })
                .collect(),
            withdrawn: None,
            lines_at: None,
            evidence_at: None,
        }
    }

    fn redacted(&self) -> Self {
        let file = crate::redact::text(&self.file).into_owned();
        let defect_key = crate::redact::text(&self.defect_key).into_owned();
        let id = if file != self.file || defect_key != self.defect_key {
            crate::findings::finding_id(&file, &defect_key)
        } else {
            self.id.clone()
        };
        Self {
            id,
            category: crate::redact::text(&self.category).into_owned(),
            status: self.status,
            file,
            start_line: self.start_line,
            end_line: self.end_line,
            title: crate::redact::text(&self.title).into_owned(),
            posted: self.posted,
            reopened: self.reopened,
            defect_key,
            severity: self.severity,
            claim: redact_and_clip(&self.claim),
            trigger: redact_and_clip(&self.trigger),
            impact: redact_and_clip(&self.impact),
            evidence: self
                .evidence
                .iter()
                .map(|e| crate::redact::text(e).into_owned())
                .collect(),
            withdrawn: self.withdrawn.as_ref().map(|w| Withdrawal {
                reason: redact_and_clip(&w.reason),
                code: w.code.clone(),
            }),
            lines_at: self.lines_at.clone(),
            evidence_at: self.evidence_at.clone(),
        }
    }

    /// Rebuild a `Finding` for rechecking, from the retained detail.
    pub fn to_finding(&self) -> Finding {
        Finding {
            category: self.category.clone(),
            duplicate_of: None,
            suggestion: None,
            defect_key: self.defect_key.clone(),
            severity: self.severity,
            file: self.file.clone(),
            start_line: self.start_line,
            end_line: self.end_line,
            title: self.title.clone(),
            claim: self.claim.clone(),
            trigger: self.trigger.clone(),
            impact: self.impact.clone(),
            introduced_by_change: true,
            supporting_evidence: self
                .evidence
                .iter()
                .map(|e| {
                    let (path, line, end, note) = e
                        .match_indices(':')
                        .find_map(|(index, _)| {
                            let tail = &e[index + 1..];
                            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
                            let (line, mut rest) = tail.split_at(digits);
                            let mut end = line;
                            if let Some(range) = rest.strip_prefix('-') {
                                let digits = range.bytes().take_while(u8::is_ascii_digit).count();
                                if digits > 0 {
                                    (end, rest) = range.split_at(digits);
                                }
                            }
                            if digits == 0 || (!rest.is_empty() && !rest.starts_with(' ')) {
                                return None;
                            }
                            Some((&e[..index], line, end, rest.strip_prefix(' ').unwrap_or("")))
                        })
                        .unwrap_or_else(|| {
                            let (loc, note) = e.split_once(' ').unwrap_or((e.as_str(), ""));
                            let (path, line) = loc.rsplit_once(':').unwrap_or((loc, "0"));
                            (path, line, line, note)
                        });
                    let start_line = line.parse().unwrap_or(0);
                    crate::findings::Evidence {
                        path: path.to_string(),
                        start_line,
                        end_line: end.parse().unwrap_or(start_line),
                        note: note.to_string(),
                    }
                })
                .collect(),
            counterevidence_checked: vec![],
            validation_status: None,
            suggested_fix: None,
            validated_fix: None,
            source: PRIOR.into(),
            rationale: None,
            sources: vec![PRIOR.into()],
        }
    }
}

impl ReviewState {
    pub fn path(repo_root: &Path) -> PathBuf {
        repo_root.join(".revera/state.json")
    }

    /// Loads local state. A corrupt file is set aside
    /// (`state.json.corrupt`, then `state.json.corrupt-<n>`; an earlier
    /// quarantine is never overwritten) and
    /// treated as absent, so a bad blob cannot wedge every later run. A
    /// symlinked `.revera` directory or state file is refused.
    pub fn load(repo_root: &Path) -> Result<Option<Self>> {
        let dir = repo_root.join(".revera");
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            anyhow::bail!(
                "{} is a symlink; refusing to use it for state",
                dir.display()
            );
        }
        let p = Self::path(repo_root);
        crate::fsutil::check_regular_target(&p)?;
        if !p.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&p)?;
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(st) => Ok(Some(st)),
            Err(e) => {
                tracing::warn!("ignoring corrupt state {}: {e}", p.display());
                let quarantine = std::iter::once(p.with_extension("json.corrupt"))
                    .chain((1..1000).map(|i| dir.join(format!("state.json.corrupt-{i}"))))
                    .find(|q| std::fs::symlink_metadata(q).is_err());
                match quarantine {
                    Some(q) => {
                        let _ = std::fs::rename(&p, q);
                    }
                    None => {
                        let _ = std::fs::remove_file(&p);
                    }
                }
                Ok(None)
            }
        }
    }

    /// Return a redacted copy of this state. Any finding whose `file` or
    /// `defect_key` changes under redaction has its `id` updated to match
    /// `to_finding().id()` so reload + recheck reconciliation stays consistent.
    pub fn redacted(&self) -> Self {
        Self {
            version: self.version,
            reviewed_head: crate::redact::text(&self.reviewed_head).into_owned(),
            reviewed_base: crate::redact::text(&self.reviewed_base).into_owned(),
            patch_id: crate::redact::text(&self.patch_id).into_owned(),
            review_key: crate::redact::text(&self.review_key).into_owned(),
            last_status: self.last_status,
            summary_comment_id: self.summary_comment_id,
            findings: self.findings.iter().map(StateFinding::redacted).collect(),
        }
    }

    /// Atomic replacement: readers see either the old or the new file.
    pub fn save(&self, repo_root: &Path) -> Result<()> {
        let mut value = serde_json::to_value(self.redacted())?;
        crate::redact::json(&mut value);
        crate::fsutil::write_repo_file(
            repo_root,
            Path::new(".revera/state.json"),
            serde_json::to_string_pretty(&value)?.as_bytes(),
        )
    }

    /// The state that may leave the machine (embedded in the PR summary
    /// comment and the report plan). Rejected candidates and unpublished
    /// uncertain candidates are dropped entirely; resolved findings keep
    /// only their identity and location, unless a reply withdrew them, because
    /// those are rechecked. Publishable (open) findings keep
    /// the detail needed for rechecks; uncertain ones only when uncertain
    /// findings are published.
    pub fn public_projection(&self, publish_uncertain: bool) -> Self {
        let findings = self
            .findings
            .iter()
            .filter_map(|f| match f.status {
                FindingState::Open => Some(f.clone()),
                FindingState::Resolved if f.withdrawn.is_some() => Some(f.clone()),
                FindingState::Uncertain if f.posted || publish_uncertain => Some(f.clone()),
                FindingState::Uncertain | FindingState::Rejected => None,
                FindingState::Resolved if f.posted => Some(StateFinding {
                    claim: String::new(),
                    trigger: String::new(),
                    impact: String::new(),
                    evidence: vec![],
                    ..f.clone()
                }),
                FindingState::Resolved => None,
            })
            .collect();
        Self {
            findings,
            ..self.clone()
        }
    }

    /// True when a rerun would review the same content with the same
    /// configuration and the previous run completed. Legacy (unversioned)
    /// state, partial runs, and any identity drift force a fresh review.
    pub fn can_reuse(&self, review_key: &str) -> bool {
        self.version == STATE_VERSION
            && !self.review_key.is_empty()
            && self.review_key == review_key
            && self.last_status == Some(RunStatus::Complete)
    }

    /// Before `reviewed_head` moves to `head`: findings other than the `new`
    /// ones keep the commits their line numbers were read at.
    pub fn pin_lines(&mut self, head: &str, new: &std::collections::HashSet<String>) {
        for f in &mut self.findings {
            let is_new = new.contains(&f.id);
            for pin in [&mut f.lines_at, &mut f.evidence_at] {
                if is_new || pin.as_deref() == Some(head) {
                    *pin = None;
                } else if pin.is_none() && self.reviewed_head != head {
                    *pin = Some(self.reviewed_head.clone());
                }
            }
        }
    }

    /// The stored line numbers of this finding also fit `head`.
    pub fn confirm_lines(&mut self, id: &str, head: &str) {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            f.lines_at = Some(head.to_string());
        }
    }

    pub fn read_at(&self, id: &str) -> ReadAt {
        let f = self.find(id);
        let or_head = |pin: Option<&String>| pin.unwrap_or(&self.reviewed_head).clone();
        ReadAt {
            lines: or_head(f.and_then(|f| f.lines_at.as_ref())),
            evidence: or_head(f.and_then(|f| f.evidence_at.as_ref())),
        }
    }

    /// Record the outcome of this run.
    pub fn record_outcome(
        &mut self,
        base: &str,
        head: &str,
        patch_id: &str,
        review_key: &str,
        status: RunStatus,
    ) {
        self.version = STATE_VERSION;
        self.reviewed_base = base.to_string();
        self.reviewed_head = head.to_string();
        self.patch_id = patch_id.to_string();
        self.review_key = review_key.to_string();
        self.last_status = Some(status);
        self.prune();
    }

    /// Downgrade the recorded outcome when publication did not finish:
    /// the review may have completed, but the PR does not carry it, so the
    /// next run must redo (not reuse) it.
    pub fn mark_publication_incomplete(&mut self) {
        if self.last_status == Some(RunStatus::Complete) {
            self.last_status = Some(RunStatus::Partial);
        }
    }

    fn prune(&mut self) {
        let closed =
            |f: &StateFinding| matches!(f.status, FindingState::Resolved | FindingState::Rejected);
        while self.findings.len() > MAX_STATE_FINDINGS {
            // withdrawn findings are still rechecked, so they go after the other closed ones
            let oldest = self
                .findings
                .iter()
                .position(|f| closed(f) && f.withdrawn.is_none())
                .or_else(|| self.findings.iter().position(closed))
                .unwrap_or(0);
            self.findings.remove(oldest);
        }
    }

    pub fn open_findings(&self) -> Vec<&StateFinding> {
        self.findings
            .iter()
            .filter(|f| matches!(f.status, FindingState::Open | FindingState::Uncertain))
            .collect()
    }

    pub fn find(&self, id: &str) -> Option<&StateFinding> {
        self.findings.iter().find(|f| f.id == id)
    }

    /// Posted *and still open/uncertain*: a resolved or rejected finding that
    /// reappears is a reintroduction and must surface again.
    pub fn has_posted(&self, id: &str) -> bool {
        self.findings.iter().any(|f| {
            f.id == id
                && f.posted
                && matches!(f.status, FindingState::Open | FindingState::Uncertain)
        })
    }

    /// Currently tracked as open/uncertain (posted or not).
    pub fn is_tracked_open(&self, id: &str) -> bool {
        self.findings
            .iter()
            .any(|f| f.id == id && matches!(f.status, FindingState::Open | FindingState::Uncertain))
    }

    pub fn mark(&mut self, id: &str, status: FindingState) {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            f.status = status;
        }
    }

    /// Close a finding that a reply explained.
    pub fn withdraw(&mut self, id: &str, reason: &str, code: Vec<CodeRef>) {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            f.status = FindingState::Resolved;
            f.withdrawn = Some(Withdrawal {
                reason: redact_and_clip(reason),
                code,
            });
        }
    }

    /// Open a finding again whose withdrawal no longer holds. It is posted
    /// again once a verdict confirms it.
    pub fn reinstate(&mut self, id: &str) {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            f.status = FindingState::Open;
            f.withdrawn = None;
            f.posted = false;
            f.reopened = true;
        }
    }

    pub fn is_withdrawn(&self, id: &str) -> bool {
        self.find(id).is_some_and(|f| f.withdrawn.is_some())
    }

    /// Apply a recheck verdict, reached at `head`, to an existing tracked
    /// finding, updating status and any validator-corrected severity or line
    /// bounds while preserving its posting history.
    pub fn apply_recheck(&mut self, rc: &Finding, status: FindingState, head: &str) {
        self.apply_recheck_by_id(&rc.id(), rc, status, head);
    }

    pub fn apply_recheck_by_id(
        &mut self,
        id: &str,
        rc: &Finding,
        status: FindingState,
        head: &str,
    ) {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            let moved = (f.start_line, f.end_line) != (rc.start_line, rc.end_line);
            if moved {
                f.lines_at = Some(head.to_string());
            }
            f.status = status;
            f.severity = rc.severity;
            f.start_line = rc.start_line;
            f.end_line = rc.end_line;
        }
    }

    /// Upsert a finding into state. An existing `posted` flag is preserved
    /// while the finding stays open; a resolved/rejected finding that comes
    /// back open resets `posted` so it publishes again. Returns true only when
    /// a previously `Resolved` finding was reopened (never for a previously
    /// `Rejected` candidate that was never surfaced).
    pub fn upsert(&mut self, f: &Finding, status: FindingState) -> bool {
        if f.duplicate_of.is_some() {
            self.findings.retain(|old| old.id != f.id());
            return false;
        }
        let id = f.id();
        if let Some(e) = self.findings.iter_mut().find(|x| x.id == id) {
            let was_closed = matches!(e.status, FindingState::Resolved | FindingState::Rejected)
                && matches!(status, FindingState::Open | FindingState::Uncertain);
            let reopened = e.status == FindingState::Resolved
                && matches!(status, FindingState::Open | FindingState::Uncertain);
            let posted = e.posted && !was_closed;
            // a recheck keeps the evidence, and so where it was read
            let recheck = f.source == PRIOR;
            *e = StateFinding {
                lines_at: e.lines_at.take().filter(|_| recheck),
                evidence_at: e.evidence_at.take().filter(|_| recheck),
                posted,
                reopened: reopened || (e.reopened && !posted),
                ..StateFinding::from_finding(f, status)
            };
            return reopened;
        }
        self.findings.push(StateFinding::from_finding(f, status));
        false
    }

    /// Called by the publisher after a successful post; marks ids as posted.
    pub fn mark_posted(&mut self, ids: &[String]) {
        for f in self.findings.iter_mut() {
            if ids.contains(&f.id) {
                f.posted = true;
                f.reopened = false;
            }
        }
    }
}

/// Map a validation verdict onto a prior-state status transition.
pub fn recheck_transition(v: ValidationStatus) -> FindingState {
    match v {
        ValidationStatus::Accepted => FindingState::Open,
        ValidationStatus::Rejected => FindingState::Resolved,
        ValidationStatus::Uncertain => FindingState::Uncertain,
    }
}

/// sha256 over the review identity: base, exact head tree, patch-id and the
/// review-affecting configuration. Never includes secrets.
pub fn review_key(
    base_sha: &str,
    head_tree: &str,
    patch_id: &str,
    cfg: &serde_json::Value,
) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for part in [base_sha, head_tree, patch_id] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    h.update(cfg.to_string().as_bytes());
    hex::encode(h.finalize())[..24].to_string()
}
