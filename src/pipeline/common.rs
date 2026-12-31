use super::validate::{
    recheck_prompt, recheck_terminal, validate_candidates, validator_prompt, validator_terminal,
};
use crate::config::{Config, Strategy};
use crate::diff::{DiffSet, parse_unified};
use crate::findings::{Finding, collapse};
use crate::followup::{LastReview, Recheck, Replies};
use crate::git;
use crate::pipeline::anchor::{Placement, anchor, is_publishable};
use crate::provider::LedgerHandle;
use crate::report::{
    InlineComment, PublicationPlan, RunReport, RunStats, RunStatus, Summary, finding_body,
    ledger_report, summary_markdown,
};
use crate::state::{FindingState, ReviewState, recheck_transition, review_key};
use crate::timing::Recorder;
use crate::tools::ToolBox;
use crate::vera::VeraClient;
use anyhow::{Result, bail};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub struct ReviewRequest {
    pub repo: PathBuf,
    pub base: String,
    pub head: Option<String>,
    pub title: Option<String>,
    pub body: String,
    pub strategy_override: Option<Strategy>,
    pub force: bool,
    /// Only trusted event metadata can establish public visibility. CLI is unknown.
    pub repository_public: bool,
    /// Replies under earlier findings; empty unless `review.replies` is on.
    pub replies: Replies,
}

/// Shared pre-review state: resolved refs, diff, index, prior-state rechecks.
pub struct Prepared {
    pub repo: PathBuf,
    pub base_sha: String,
    pub head_sha: String,
    pub strategy_name: String,
    pub diff: Arc<DiffSet>,
    pub patch_id: String,
    /// Identity of this review (base, head tree, config); stored in state.
    pub review_key: String,
    pub vera: Arc<VeraClient>,
    pub toolbox: Arc<ToolBox>,
    pub ledger: LedgerHandle,
    pub state: ReviewState,
    /// Prior open/uncertain findings after recheck verdicts were applied.
    pub rechecks: Vec<Finding>,
    /// Titles of prior findings resolved by this run's rechecks.
    pub resolved_titles: Vec<String>,
    /// Titles and reasons of prior findings a reply explained.
    pub withdrawn_titles: Vec<String>,
    /// Withdrawn findings whose code changed and that no verdict settled.
    pub unsettled: Vec<String>,
    pub recheck_notes: Vec<crate::report::RecheckNote>,
    /// The last complete review, when this one can be compared with it.
    pub last_review: Option<LastReview>,
    pub partial_reasons: Vec<String>,
    /// Why vera retrieval is unavailable (`None` when it works or is off).
    pub retrieval_unavailable: Option<String>,
    pub stats: RunStats,
    pub guidance: crate::guidance::Guidance,
    pub coverage: String,
    pub coverage_gaps: Vec<String>,
    /// Strategy-specific line appended to the summary (e.g. panel stats).
    pub report_note: Option<String>,
    /// wall-clock deadline for the whole run (start + run_max_seconds).
    pub deadline: Instant,
    /// Time held back from investigation so validation and the final
    /// report still fit before `deadline`.
    pub reserve: std::time::Duration,
    pub wall: Instant,
    pub timing: Recorder,
    /// PR title and description for the validator (may be empty).
    pub intent: String,
}

impl Prepared {
    pub fn investigation_deadline(&self) -> Instant {
        self.deadline
            .checked_sub(self.reserve)
            .unwrap_or(self.deadline)
    }

    /// AgentBudget for an investigation lane: capped by the per-agent
    /// limit and by the run deadline minus the validation reserve.
    pub fn budget(&self, max_tool_calls: u32, max_seconds: u64) -> crate::agent::AgentBudget {
        clamp_budget(max_tool_calls, max_seconds, self.investigation_deadline())
    }

    /// Findings still open after this run's rechecks. Forced re-reviews of
    /// the same head (mentions) otherwise rediscover them under a new
    /// defect_key, which is a new id and a second comment for one defect.
    pub fn tracked_block(&self, validate: bool) -> String {
        tracked_block(&self.state, validate)
    }
}

const MAX_TRACKED_LISTED: usize = 30;

fn tracked_block(state: &ReviewState, validate: bool) -> String {
    let mut open = state.open_findings();
    open.extend(state.findings.iter().filter(|f| f.withdrawn.is_some()));
    if !validate || open.is_empty() {
        return String::new();
    }
    let mut block = String::from(
        "\n\nAlready reported on this pull request and rechecked separately; do not submit these again, even reworded:\n",
    );
    for f in open.iter().take(MAX_TRACKED_LISTED) {
        let lines = match f.end_line {
            Some(end) if end > f.start_line => format!("{}-{end}", f.start_line),
            _ => f.start_line.to_string(),
        };
        let title: String = f.title.chars().take(160).collect();
        block.push_str(&format!(
            "- {}:{lines} `{}` {}\n",
            f.file,
            f.defect_key,
            crate::redact::text(&title)
        ));
    }
    block
}

pub fn clamp_budget(
    max_tool_calls: u32,
    max_seconds: u64,
    deadline: Instant,
) -> crate::agent::AgentBudget {
    let left = deadline.saturating_duration_since(Instant::now());
    crate::agent::AgentBudget {
        max_tool_calls,
        max_seconds: max_seconds.min(left.as_secs()),
    }
}

/// Share of the run budget held back for validation and finalization when
/// validation is enabled: a quarter of the run, at most two minutes.
pub fn validation_reserve(run_max_seconds: u64, validate: bool) -> std::time::Duration {
    if !validate {
        return std::time::Duration::ZERO;
    }
    std::time::Duration::from_secs((run_max_seconds / 4).min(120))
}

pub enum PrepareOut {
    Ready(Box<Prepared>),
    ShortCircuit(Box<RunReport>, ReviewState),
}

/// Tolerate model-side field-name drift when parsing finding objects.
fn normalize_finding_json(v: &serde_json::Value) -> serde_json::Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        if !o.contains_key("file")
            && let Some(p) = o
                .remove("path")
                .and_then(|p| p.as_str().map(str::to_string))
        {
            match p
                .rsplit_once(':')
                .and_then(|(f, l)| Some((f, l.parse::<u32>().ok()?)))
            {
                Some((f, line)) => {
                    o.insert("start_line".into(), json!(line));
                    o.insert("file".into(), json!(f));
                }
                None => {
                    o.insert("file".into(), json!(p));
                }
            }
        }
        if !o.contains_key("claim")
            && let Some(d) = o.remove("description")
        {
            o.insert("claim".into(), d);
        }
        // Some models drop `title` even when the schema requires it; a
        // finding with a claim is still reviewable, so derive one.
        let has_title = o
            .get("title")
            .and_then(|t| t.as_str())
            .is_some_and(|t| !t.trim().is_empty());
        if !has_title && let Some(title) = fallback_title(o) {
            o.insert("title".into(), json!(title));
        }
    }
    v
}

fn fallback_title(o: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let text = |key: &str| {
        o.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    if let Some(t) = ["summary", "headline", "name"].into_iter().find_map(text) {
        return Some(short_title(t));
    }
    if let Some(claim) = text("claim") {
        let first = claim
            .split_inclusive(". ")
            .next()
            .unwrap_or(claim)
            .trim()
            .trim_end_matches('.');
        let title = short_title(first);
        if !title.is_empty() {
            return Some(title);
        }
    }
    text("defect_key").map(|k| short_title(&k.replace('_', " ")))
}

/// At most 90 bytes, cut at a word boundary with an ellipsis.
fn short_title(s: &str) -> String {
    const MAX: usize = 90;
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.len() <= MAX {
        return s;
    }
    let cut = crate::text::excerpt_bytes(&s, MAX - 3);
    let cut = match cut.rfind(' ') {
        Some(i) if i >= MAX / 2 => &cut[..i],
        _ => cut.as_str(),
    };
    format!("{}...", cut.trim_end_matches([',', ';', ':']))
}

/// Result of parsing a terminal `findings` submission. A valid empty list
/// is `Ok` with no findings; a missing/non-array `findings` or malformed
/// items make the submission incomplete (`problem` is set) while any valid
/// items are still kept.
#[derive(Debug, Default)]
pub struct ParsedFindings {
    pub findings: Vec<Finding>,
    pub dropped: usize,
    pub problem: Option<String>,
}

/// Scope the submitting agent explicitly reports as not checked.
pub fn parse_not_checked(args: &serde_json::Value) -> Vec<String> {
    args["not_checked"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| crate::text::excerpt_bytes(s.trim(), 300))
                .filter(|s| !s.is_empty())
                .take(20)
                .collect()
        })
        .unwrap_or_default()
}

/// Model-supplied field names and serde messages can carry secrets.
pub fn malformed_finding_diagnostic(e: &serde_json::Error, v: &serde_json::Value) -> String {
    let keys = v
        .as_object()
        .map(|o| o.keys().map(String::as_str).collect::<Vec<_>>().join(","))
        .unwrap_or_default();
    crate::redact::diagnostic(&format!("dropping malformed finding: {e} (fields: {keys})"))
}

pub fn parse_findings_checked(args: &serde_json::Value) -> ParsedFindings {
    let Some(arr) = args["findings"].as_array() else {
        return ParsedFindings {
            problem: Some(if args.get("findings").is_none() {
                "submission has no `findings` array".into()
            } else {
                "`findings` is not an array".into()
            }),
            ..Default::default()
        };
    };
    let mut out = ParsedFindings::default();
    let mut errors: Vec<String> = vec![];
    for v in arr {
        match serde_json::from_value::<Finding>(normalize_finding_json(v)) {
            Ok(mut f) => {
                // verdict fields are owned by the validator, never the finder
                f.validation_status = None;
                f.rationale = None;
                f.counterevidence_checked.clear();
                f.validated_fix = None;
                f.suggestion = None;
                f.duplicate_of = None;
                out.findings.push(f)
            }
            Err(e) => {
                tracing::warn!("{}", malformed_finding_diagnostic(&e, v));
                out.dropped += 1;
                if errors.len() < 3 {
                    errors.push(e.to_string());
                }
            }
        }
    }
    if out.dropped > 0 {
        out.problem = Some(format!(
            "{} of {} finding(s) malformed and dropped ({})",
            out.dropped,
            arr.len(),
            errors.join("; ")
        ));
    }
    out
}

/// Terminal check for `submit_findings`: rejects submissions that would
/// parse incompletely so the agent gets one repair round.
pub fn findings_terminal_check(args: &serde_json::Value) -> Result<(), String> {
    match parse_findings_checked(args).problem {
        Some(p) => Err(p),
        None => Ok(()),
    }
}

pub fn parse_findings(args: &serde_json::Value) -> Vec<Finding> {
    parse_findings_checked(args).findings
}

/// Parse a worker's `candidate_findings` array (same schema).
pub fn parse_candidate_findings(v: &serde_json::Value) -> Vec<Finding> {
    parse_findings(&json!({"findings": v}))
}

/// Resolve refs, build the diff, load prior state, handle the unchanged
/// short-circuit, ensure the Vera index, and recheck prior open findings.
pub async fn prepare(cfg: &Config, req: &ReviewRequest, strategy_name: &str) -> Result<PrepareOut> {
    // Custom classes are only known after the trusted operator playbook loads.
    // Validate before state reuse, retrieval, rechecks or any model calls.
    if strategy_name == "panel" {
        super::panel::validate_focuses(&cfg.panel.focuses, &cfg.playbook)?;
        cfg.check_panel_lanes()?;
    }
    let wall = Instant::now();
    let timing = Recorder::default();
    let deadline = wall + std::time::Duration::from_secs(cfg.budget.run_max_seconds);
    let reserve = validation_reserve(cfg.budget.run_max_seconds, cfg.review.validate);
    let repo = git::repo_root(&req.repo);
    if !git::is_repo(&repo).await {
        bail!("{} is not a git repository", repo.display());
    }
    let base_sha = git::rev_parse(&repo, &req.base).await?;
    let head_rev = req.head.as_deref().unwrap_or("HEAD");
    let head_sha = git::rev_parse(&repo, head_rev).await?;
    let current_head = git::current_head(&repo).await?;
    if head_sha != current_head {
        bail!(
            "head {head_sha} is not the checked-out tree (HEAD is {current_head}); reviewer tools read the working tree, so check out the PR head first (GitHub Actions: actions/checkout with ref: ${{{{ github.event.pull_request.head.sha }}}})"
        );
    }
    if git::tracked_dirty(&repo).await? {
        bail!(
            "working tree has uncommitted changes to tracked files; commit or stash them so the reviewed tree matches {head_sha} (HEAD is {current_head})"
        );
    }
    let raw_diff = git::diff(&repo, &base_sha, &head_sha).await?;
    let mut parsed = parse_unified(&raw_diff);
    // credential-bearing files never reach a model, even as diff text
    let mut policy_gaps = vec![];
    parsed.files.retain(|f| {
        let hit = crate::tools::is_sensitive_path(&f.new_path)
            || crate::tools::is_sensitive_path(&f.old_path);
        if hit {
            policy_gaps.push(format!(
                "{} excluded by the content policy",
                crate::report::public_code_span(&f.new_path)
            ));
        }
        !hit
    });
    let diff: Arc<DiffSet> = Arc::new(parsed);
    let patch_id = git::patch_id_of_diff(&repo, &raw_diff)
        .await
        .unwrap_or_default();
    let head_tree = git::tree_id(&repo, &head_sha).await?;
    let intent = super::validate::pr_intent(req.title.as_deref(), &req.body);
    let intent_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(intent.as_bytes()))
    };
    let mut identity = json!({
        "config": cfg.review_fingerprint(strategy_name),
        "repository_public": req.repository_public,
        "intent": intent_hash,
    });
    if !req.replies.is_empty() {
        identity["replies"] = req.replies.digest().into();
    }
    let key = review_key(&base_sha, &head_tree, &patch_id, &identity);
    let ledger = LedgerHandle::new();

    let mut state = ReviewState::load(&repo)?.unwrap_or_default();

    // short-circuit: a *completed* review of exactly this content and
    // configuration — but not while any accepted finding is still unposted
    // (it must publish on this run). Partial runs, legacy state and any
    // identity drift fall through to a fresh review.
    let unposted = blocks_reuse(&state, cfg.review.inline_min_severity);
    if !req.force && !unposted && state.can_reuse(&key) {
        state.reviewed_head = head_sha.clone();
        state.save(&repo)?;
        let plan_state = state.public_projection(cfg.review.publish_uncertain);
        let reason = "reused completed review of identical content";
        // lower-severity findings live only in the summary, so the reused
        // summary must list them again or they vanish from the pull request
        let mut reused_summary_findings = summary_only_open(
            &state,
            cfg.review.min_severity,
            cfg.review.inline_min_severity,
        );
        let lower_len = reused_summary_findings.len();
        if cfg.review.publish_uncertain {
            reused_summary_findings.extend(summary_uncertain_open(&state, cfg.review.min_severity));
        }
        // Keep posted lower-severity findings in `report.carried` so handoffs
        // and fix requests still see them; count only inline-eligible carried
        // findings in the summary headline to avoid double-counting.
        let carried = crate::report::carried_findings(&state, &[]);
        let carried_open = carried
            .iter()
            .filter(|c| c.severity >= cfg.review.inline_min_severity)
            .count();
        let lower: Vec<&Finding> = reused_summary_findings[..lower_len].iter().collect();
        let mut coverage_gaps = policy_gaps;
        coverage_gaps.extend(diff.opaque_changes());
        let summary = summary_markdown(&Summary {
            // counted in the headline; listed once, under their own heading
            findings: &reused_summary_findings,
            lower_severity: &lower,
            coverage: "",
            status: Some(RunStatus::Complete),
            strategy: strategy_name,
            publish_uncertain: cfg.review.publish_uncertain,
            reused: true,
            carried_open,
            coverage_gaps: &coverage_gaps,
            ..Default::default()
        });
        let rep = RunReport {
            status: RunStatus::Complete,
            reason: Some(reason.into()),
            base: base_sha,
            head: head_sha,
            strategy: strategy_name.into(),
            findings: vec![],
            carried,
            rechecks: vec![],
            plan: PublicationPlan {
                inline: vec![],
                summary_markdown: summary,
                state: plan_state,
                publish_uncertain: cfg.review.publish_uncertain,
            },
            ledger: ledger_report(&ledger.0.lock().unwrap(), wall.elapsed().as_millis() as u64),
            publication: Default::default(),
            coverage_gaps,
            timing: timing.finish(wall),
            stats: RunStats {
                reused: true,
                validation: "reused".into(),
                retrieval: "not needed".into(),
                ..Default::default()
            },
        };
        return Ok(PrepareOut::ShortCircuit(Box::new(rep), state));
    }
    // nothing reviewable: an empty diff introduces nothing, so prior open
    // findings no longer apply; a diff made only of excluded files is
    // unchecked scope and stays partial with its findings untouched
    if diff.files.is_empty() {
        let excluded = !policy_gaps.is_empty();
        let mut resolved = vec![];
        // evaluation-only runs never change stored tracking
        if !excluded && cfg.review.validate {
            let open: Vec<(String, String)> = state
                .open_findings()
                .iter()
                .map(|f| (f.id.clone(), f.title.clone()))
                .collect();
            for (id, title) in open {
                state.mark(&id, FindingState::Resolved);
                resolved.push(title);
            }
        }
        let (status, reason, coverage) = if excluded {
            (
                RunStatus::Partial,
                "every changed file is excluded by the content policy",
                "nothing; every changed file is excluded by the content policy",
            )
        } else {
            (
                RunStatus::Complete,
                "no changes between base and head",
                "no changes between base and head",
            )
        };
        if cfg.review.validate {
            state.pin_lines(&head_sha, &Default::default());
            state.record_outcome(&base_sha, &head_sha, &patch_id, &key, status);
            state.save(&repo)?;
        }
        let plan_state = state.public_projection(cfg.review.publish_uncertain);
        let carried = crate::report::carried_findings(&state, &[]);
        let summary = summary_markdown(&Summary {
            coverage,
            coverage_gaps: &policy_gaps,
            status: Some(status),
            reason: excluded.then_some(reason),
            strategy: strategy_name,
            publish_uncertain: cfg.review.publish_uncertain,
            carried_open: carried.len(),
            resolved: &resolved,
            ..Default::default()
        });
        let rep = RunReport {
            status,
            reason: Some(reason.into()),
            base: base_sha,
            head: head_sha,
            strategy: strategy_name.into(),
            findings: vec![],
            carried,
            rechecks: vec![],
            plan: PublicationPlan {
                inline: vec![],
                summary_markdown: summary,
                state: plan_state,
                publish_uncertain: cfg.review.publish_uncertain,
            },
            ledger: ledger_report(&ledger.0.lock().unwrap(), wall.elapsed().as_millis() as u64),
            publication: Default::default(),
            coverage_gaps: policy_gaps,
            timing: timing.finish(wall),
            stats: RunStats {
                resolved: resolved.len(),
                validation: "not needed".into(),
                retrieval: "not needed".into(),
                ..Default::default()
            },
        };
        return Ok(PrepareOut::ShortCircuit(Box::new(rep), state));
    }
    if state.version != 0 && state.version != crate::state::STATE_VERSION {
        tracing::warn!(
            "state version {} differs from {}; re-reviewing (publication ids retained)",
            state.version,
            crate::state::STATE_VERSION
        );
    }

    let mut partial_reasons: Vec<String> = Vec::new();
    cfg.check_trust(false)?;
    let web = crate::web::WebResearch::from_config(
        &cfg.web_search,
        req.repository_public,
        cfg.review.validate,
        deadline,
    )?;
    let vera = Arc::new(VeraClient::from_config(&cfg.vera, &repo)?.with_deadline(deadline));
    let mut rerank = crate::vera::RerankState::Off;
    let vera_err = if !cfg.vera.enabled {
        tracing::info!("vera disabled by config; no index, no retrieval tools");
        timing.record("vera_index", "", Instant::now(), wall, "skipped");
        None
    } else {
        let t0 = Instant::now();
        // Bound both `configure()` and `ensure_index()` inside half of the
        // investigation window so a stalled `vera` binary cannot starve lanes.
        let window = deadline
            .checked_sub(reserve)
            .unwrap_or(deadline)
            .saturating_duration_since(t0);
        let index_deadline = deadline.min(t0 + window / 2);
        let vera_index = vera.as_ref().clone().with_deadline(index_deadline);
        let configured = match vera_index.configure().await {
            Ok(r) => Ok(r),
            Err(e) => {
                // the persistent Vera home may still carry another run's
                // reranker settings: do not search through it
                tracing::warn!("vera configuration failed: {e:#}");
                Err(e.context("vera configuration failed"))
            }
        };
        if let Ok(r) = &configured {
            rerank = *r;
            if *r == crate::vera::RerankState::Degraded {
                partial_reasons.push("vera reranker configured but not activated".into());
            }
        }
        let indexed = match configured {
            // a slow first build may use half of the investigation window,
            // so the lanes still run; the next review resumes the build
            Ok(_) => vera_index.ensure_index().await,
            Err(e) => Err(e),
        };
        match indexed {
            Ok(_) => {
                timing.record("vera_index", "", t0, wall, "ok");
                None
            }
            Err(e) => {
                let full = format!("{e:#}");
                timing.record(
                    "vera_index",
                    "",
                    t0,
                    wall,
                    &format!("error:{}", crate::text::excerpt_bytes(&full, 60)),
                );
                tracing::warn!("vera index failed (continuing without retrieval): {full}");
                partial_reasons.push("semantic retrieval unavailable".into());
                Some(crate::text::excerpt_bytes(&full, 200))
            }
        }
    };
    let changed: Vec<String> = diff.files.iter().map(|f| f.new_path.clone()).collect();
    let guidance = crate::guidance::load(
        &repo,
        &base_sha,
        &changed,
        cfg.review.guidance,
        cfg.review.guidance_max_bytes,
    )
    .await?
    .with_notes(&cfg.review.notes);
    let mut tb = ToolBox::new(
        repo.clone(),
        diff.clone(),
        vera.clone(),
        cfg.review.max_tool_output_bytes,
    )
    .with_head(&head_sha)
    .with_guidance(&guidance)
    .with_web(web);
    // a failed index leaves no usable vera_* tools; hiding them keeps the
    // tool note honest about lexical-only coverage
    if !cfg.vera.enabled || vera_err.is_some() {
        tb.hide_vera_tools();
    }
    let toolbox = Arc::new(tb);
    let retrieval_unavailable = vera_err.clone();
    if let Some(r) = vera_err {
        toolbox.disable_vera(r);
    }
    let retrieval = if !cfg.vera.enabled {
        "lexical-only".to_string()
    } else if let Some(r) = &retrieval_unavailable {
        format!("unavailable: {r}")
    } else {
        match rerank {
            crate::vera::RerankState::Enabled => "vera+rerank".to_string(),
            crate::vera::RerankState::Degraded => "vera (rerank degraded)".to_string(),
            crate::vera::RerankState::Off => "vera".to_string(),
        }
    };

    let last_review = LastReview::load(&repo, &state, &head_sha).await;
    // code elsewhere can undo an explanation, so these are rechecked too
    let withdrawn: Vec<(String, Finding)> = state
        .findings
        .iter()
        .filter(|f| f.withdrawn.is_some())
        .map(|f| (f.id.clone(), f.to_finding()))
        .collect();
    crate::followup::expire_withdrawals(&mut state, &repo, &head_sha).await;

    // ---- recheck prior open findings ----
    // validation-disabled runs are evaluation-only: no validator sessions,
    // and no prior finding may be re-accepted into this run's output
    let mut kept_withdrawn = 0;
    let (prior_recheck_ids, mut rechecks) = if cfg.review.validate {
        let mut ids: Vec<String> = state.open_findings().iter().map(|f| f.id.clone()).collect();
        let mut candidates = recheck_candidates(&state);
        let (mut kept, unproven): (Vec<_>, Vec<_>) =
            withdrawn.iter().partition(|(id, _)| state.is_withdrawn(id));
        kept_withdrawn = kept.len();
        // not all of them may fit, so each head starts with different ones
        kept.sort_by_cached_key(|(id, _)| crate::findings::finding_id(&head_sha, id));
        for (id, f) in unproven.into_iter().chain(kept) {
            ids.push(id.clone());
            candidates.push(f.clone());
        }
        (ids, candidates)
    } else {
        (vec![], vec![])
    };
    let mut resolved_titles = vec![];
    let mut withdrawn_titles = vec![];
    let mut unsettled = vec![];
    let mut recheck_notes = vec![];
    let mut coverage_gaps = policy_gaps;
    if !rechecks.is_empty() {
        // verdicts correct line numbers; the stored ones fit the last review
        let stored = rechecks.clone();
        let mut rejected = std::collections::HashMap::new();
        let due = rechecks.len() - kept_withdrawn;
        for kept in [false, true] {
            let batch = if kept {
                &mut rechecks[due..]
            } else {
                &mut rechecks[..due]
            };
            if batch.is_empty() {
                continue;
            }
            // findings whose withdrawal still holds get a share of what is
            // left, so that new code is reviewed too
            let mut limits = std::borrow::Cow::Borrowed(cfg);
            let mut until = deadline;
            if kept {
                let used = ledger.request_count();
                let left = cfg.budget.run_max_requests.saturating_sub(used);
                limits.to_mut().budget.run_max_requests = used + left / WITHDRAWN_SHARE;
                let now = Instant::now();
                let window = deadline
                    .checked_sub(reserve)
                    .unwrap_or(deadline)
                    .saturating_duration_since(now);
                until = now + window / WITHDRAWN_SHARE;
            }
            let mut recheck = Recheck {
                replies: Some(&req.replies),
                unproven: withdrawn
                    .iter()
                    .map(|(id, _)| id.clone())
                    .filter(|id| !state.is_withdrawn(id))
                    .collect(),
                ..Default::default()
            };
            let clean = validate_candidates(
                &limits,
                ledger.clone(),
                &toolbox,
                &diff,
                &intent,
                batch,
                &recheck_prompt(cfg.review.replies),
                &recheck_terminal(cfg.review.replies),
                "validator",
                Some(&mut recheck),
                until,
                &timing,
                wall,
                strategy_name,
                "recheck",
            )
            .await;
            let share_used = kept
                && (ledger.request_count() >= limits.budget.run_max_requests
                    || Instant::now() >= until);
            if share_used {
                let unsettled = batch.iter().filter(|f| f.validation_status.is_none());
                let skipped = unsettled.count() - recheck.failed;
                if skipped > 0 {
                    let s = if skipped == 1 { "" } else { "s" };
                    coverage_gaps.push(format!(
                        "{skipped} withdrawn finding{s} not rechecked (their share of the budget is used up)"
                    ));
                }
            }
            if let Some(r) = clean.filter(|_| !share_used || recheck.failed > 0) {
                partial_reasons.push(r.replace("validations", "rechecks"));
            }
            let offset = if kept { due } else { 0 };
            rejected.extend(recheck.rejected.into_iter().map(|(i, r)| (i + offset, r)));
        }
        for (i, (prior_id, rc)) in prior_recheck_ids.iter().zip(&mut rechecks).enumerate() {
            let st = rc.validation_status.map(recheck_transition);
            let old = &stored[i];
            if st == Some(FindingState::Open)
                && (rc.start_line, rc.end_line) == (old.start_line, old.end_line)
            {
                // confirmed, but not said where: the code may have moved
                let read = state.read_at(prior_id);
                if crate::followup::follow_lines(&repo, &read.lines, &head_sha, rc).await {
                    state.confirm_lines(prior_id, &head_sha);
                }
            }
            if let Some(verdict) = rc.validation_status {
                let rationale = rc.rationale.as_deref().unwrap_or_default();
                recheck_notes.push(crate::report::RecheckNote {
                    id: prior_id.clone(),
                    verdict,
                    rationale: crate::redact::text(rationale).into_owned(),
                });
            }
            let was_withdrawn = withdrawn.iter().any(|(id, _)| id == prior_id);
            if was_withdrawn && st == Some(FindingState::Open) {
                state.apply_recheck_by_id(prior_id, rc, FindingState::Open, &head_sha);
                state.reinstate(prior_id);
                continue;
            }
            if state.is_withdrawn(prior_id) {
                // its code is intact and nothing speaks against it: as it was
                rc.validation_status = None;
                continue;
            }
            if let Some(rejection) = rejected.get(&i) {
                let read = state.read_at(prior_id);
                let proof =
                    crate::followup::proven(&repo, &read.lines, &head_sha, old, &rejection.quotes)
                        .await;
                // an incomplete review may not have seen what changed before it
                let comparable = state.last_status == Some(RunStatus::Complete);
                let changed = !comparable
                    || crate::followup::cited_changed(&repo, &read, &head_sha, old).await;
                let quotes_old_code = proof.as_ref().is_some_and(|p| !p.is_new);
                // quoting only the edited flagged lines shows a fix, and code
                // that was there before cannot be one
                let explained = (rejection.explained && proof.as_ref().is_none_or(|p| p.explains))
                    || (comparable && read.lines == head_sha)
                    || (quotes_old_code && !changed);
                if let Some(proof) = proof
                    .as_ref()
                    .filter(|_| explained && req.replies.has(prior_id))
                {
                    let reason = rc.rationale.as_deref().unwrap_or_default();
                    let mut code = crate::followup::cited_refs(&repo, &read, &head_sha, old).await;
                    code.extend(proof.code.iter().cloned());
                    state.withdraw(prior_id, reason, code);
                    withdrawn_titles.push(format!("{} ({reason})", rc.title));
                    continue;
                }
                // a withdrawal that lost its proof needs a new one
                let fixed = !explained && (proof.is_some() || !was_withdrawn && changed);
                if !fixed {
                    tracing::info!("finding {prior_id} stays open: rejected without proof");
                    rc.validation_status = None;
                    if was_withdrawn {
                        unsettled.push(prior_id.clone());
                    }
                    continue;
                }
            }
            match st {
                // already closed and listed as such; the proof was checked above
                Some(FindingState::Resolved) if was_withdrawn && rejected.contains_key(&i) => {
                    rc.validation_status = None;
                }
                _ if was_withdrawn => {
                    rc.validation_status = None;
                    unsettled.push(prior_id.clone());
                }
                Some(st) => {
                    if st == FindingState::Resolved {
                        resolved_titles.push(rc.title.clone());
                    }
                    state.apply_recheck_by_id(prior_id, rc, st, &head_sha);
                }
                None => {}
            }
        }
    }

    // listed without making the run partial, like policy exclusions
    coverage_gaps.extend(diff.opaque_changes());
    // the investigator never sees diffs omitted by max_diff_bytes: that is
    // unchecked scope, not a clean result
    let omitted = diff.omitted_files(cfg.review.max_diff_bytes);
    if !omitted.is_empty() {
        partial_reasons.push(format!(
            "{} omitted from the reviewed diff (max_diff_bytes={})",
            if omitted.len() == 1 {
                "1 file".to_string()
            } else {
                format!("{} files", omitted.len())
            },
            cfg.review.max_diff_bytes
        ));
        for f in &omitted {
            coverage_gaps.push(format!(
                "{} diff omitted (exceeds max_diff_bytes)",
                crate::report::public_code_span(f)
            ));
        }
    }
    let stats = RunStats {
        guidance: (cfg.review.guidance != crate::config::GuidanceMode::Off || guidance.notes)
            .then(|| guidance.clone()),
        retrieval,
        resolved: resolved_titles.len(),
        ..Default::default()
    };
    let mut prep = Box::new(Prepared {
        repo,
        base_sha,
        head_sha,
        strategy_name: strategy_name.into(),
        diff,
        patch_id,
        review_key: key,
        vera,
        toolbox,
        ledger,
        state,
        rechecks,
        resolved_titles,
        withdrawn_titles,
        unsettled,
        recheck_notes,
        last_review,
        partial_reasons,
        retrieval_unavailable,
        stats,
        guidance,
        coverage: String::new(),
        coverage_gaps,
        report_note: None,
        deadline,
        reserve,
        wall,
        timing,
        intent,
    });
    // A subsecond window still admits queued lanes (which are hard-bounded by
    // `timeout_at(investigation_deadline)`), while marking the run partial.
    let budget = prep.budget(
        cfg.budget.agent_max_tool_calls,
        cfg.budget.agent_max_seconds,
    );
    if budget.max_seconds == 0 {
        prep.partial_reasons
            .push("no investigation time left after preparation and rechecks".into());
        if Instant::now() >= prep.investigation_deadline() {
            let (report, state) = finish(cfg, prep, vec![], &[]).await?;
            return Ok(PrepareOut::ShortCircuit(Box::new(report), state));
        }
    }
    Ok(PrepareOut::Ready(prep))
}

/// Rechecks of findings whose withdrawal still holds get one part in this many
/// of the requests and investigation time left.
const WITHDRAWN_SHARE: u32 = 4;

/// Prior open/uncertain findings -> recheck validator verdicts.
fn recheck_candidates(state: &ReviewState) -> Vec<Finding> {
    state
        .open_findings()
        .iter()
        .map(|f| f.to_finding())
        .collect()
}

/// A rediscovery and an unposted recheck may describe the same stable id.
/// Keep its first position and first accepted fresh verdict (including a
/// recheck), without heuristically merging distinct ids after validation.
fn canonicalize_findings(findings: Vec<Finding>) -> Vec<Finding> {
    let mut positions = std::collections::HashMap::<String, usize>::new();
    let mut out: Vec<Finding> = Vec::new();
    for mut finding in findings {
        if let Some(&index) = positions.get(&finding.id()) {
            let kept = &mut out[index];
            if !is_publishable(kept) && is_publishable(&finding) {
                std::mem::swap(kept, &mut finding);
            }
            if kept.category.is_empty() {
                kept.category = finding.category;
            }
            // line numbers of a rebuilt finding may belong to an older commit
            let same_commit =
                (kept.source == crate::state::PRIOR) == (finding.source == crate::state::PRIOR);
            for evidence in finding
                .supporting_evidence
                .into_iter()
                .filter(|_| same_commit)
            {
                if !kept.supporting_evidence.iter().any(|e| {
                    e.path == evidence.path
                        && e.start_line == evidence.start_line
                        && e.end_line == evidence.end_line
                        && e.note == evidence.note
                }) {
                    kept.supporting_evidence.push(evidence);
                }
            }
            for source in finding.sources {
                if !kept.sources.contains(&source) {
                    kept.sources.push(source);
                }
            }
        } else {
            positions.insert(finding.id(), out.len());
            out.push(finding);
        }
    }
    out
}

/// Shared tail: collapse -> min_severity -> dedupe vs prior -> validate ->
/// anchor -> state -> report. `lane_labels` are informational (unused today:
/// model attribution comes from the ledger).
pub async fn finish(
    cfg: &Config,
    mut prep: Box<Prepared>,
    candidates: Vec<Finding>,
    _lane_labels: &[String],
) -> Result<(RunReport, ReviewState)> {
    // ---- collapse + severity gate ----
    let mut collapsed = collapse(candidates);
    for f in &mut collapsed {
        f.category = cfg.playbook.normalize_category(&f.category);
    }
    collapsed.retain(|f| f.severity >= cfg.review.min_severity);
    // accepted rechecks that were never posted re-enter the final set so
    // they anchor and publish on this run
    let reenter: Vec<Finding> = prep
        .rechecks
        .iter()
        .filter(|r| {
            r.validation_status == Some(crate::findings::ValidationStatus::Accepted)
                && !prep.state.has_posted(&r.id())
        })
        .cloned()
        .collect();
    let reenter_ids: std::collections::HashSet<String> = reenter.iter().map(|f| f.id()).collect();
    // Unposted rechecks that fell below `min_severity` will not survive the
    // severity gate, so let an above-threshold rediscovery reach validation.
    let below_threshold_unposted_recheck_ids: std::collections::HashSet<String> = reenter
        .iter()
        .filter(|f| f.severity < cfg.review.min_severity)
        .map(Finding::id)
        .collect();
    // dedupe against findings still tracked as open/uncertain (posted or
    // awaiting recheck) as well as unposted rechecks already validated in this
    // run. Resolved/rejected ids are *not* filtered: the same defect coming
    // back is a reintroduction and must be validated again.
    // Validation-disabled runs skip this so every candidate is scored.
    collapsed.retain(|f| {
        let id = f.id();
        // the code a reply explained has not changed: do not reopen the question
        if cfg.review.validate && prep.state.is_withdrawn(&id) {
            return false;
        }
        !(cfg.review.validate
            && !below_threshold_unposted_recheck_ids.contains(&id)
            && (prep.state.is_tracked_open(&id) || reenter_ids.contains(&id)))
    });
    prep.stats.candidates = collapsed.len();

    // ---- validate ----
    // Publishability is Rust-owned: only a fresh validator verdict from this
    // run (or a recheck verdict below) can mark a candidate accepted.
    let validation_disabled = !cfg.review.validate;
    if validation_disabled {
        tracing::warn!(
            "review.validate=false: candidates reported unvalidated (evaluation-only, never published or stored)"
        );
        for c in &mut collapsed {
            c.validation_status = None;
            c.rationale = Some("not validated (review.validate=false, evaluation-only)".into());
        }
    } else if !collapsed.is_empty() {
        let clean = validate_candidates(
            cfg,
            prep.ledger.clone(),
            &prep.toolbox,
            &prep.diff,
            &prep.intent,
            &mut collapsed,
            validator_prompt(),
            &validator_terminal(),
            "validator",
            None,
            prep.deadline,
            &prep.timing,
            prep.wall,
            &prep.strategy_name,
            "validate",
        )
        .await;
        if let Some(r) = clean {
            prep.partial_reasons.push(r);
        }
    }

    collapsed.extend(reenter);
    let mut collapsed = canonicalize_findings(collapsed);
    // the validator may lower severity: the threshold applies to the
    // corrected finding, not the investigator's claim
    let before = collapsed.len();
    // Closed (resolved/rejected) findings stay closed; only still-open ones
    // are moved out of the carried set.
    let still_open = |id: &str| {
        prep.state
            .find(id)
            .is_some_and(|f| matches!(f.status, FindingState::Open | FindingState::Uncertain))
    };
    let mut below_threshold_prior: std::collections::BTreeMap<String, Finding> =
        std::collections::BTreeMap::new();
    collapsed.retain(|f| {
        let keep = f.severity >= cfg.review.min_severity;
        if !keep && still_open(&f.id()) {
            below_threshold_prior.insert(f.id(), f.clone());
        }
        keep
    });
    let surviving_ids: std::collections::HashSet<String> =
        collapsed.iter().map(Finding::id).collect();
    // Posted rechecks bypass `reenter`, but must obey the same threshold.
    let mut rechecks_below = 0usize;
    for f in prep.rechecks.iter().filter(|f| {
        f.validation_status == Some(crate::findings::ValidationStatus::Accepted)
            && f.severity < cfg.review.min_severity
    }) {
        let id = f.id();
        if surviving_ids.contains(&id) {
            continue;
        }
        if !reenter_ids.contains(&id) {
            rechecks_below += 1;
        }
        below_threshold_prior.entry(id).or_insert_with(|| f.clone());
    }
    prep.stats.below_threshold_after_validation = before - collapsed.len() + rechecks_below;

    // Apply corrected recheck metadata and below-threshold demotions to
    // `prep.state` *before* `dedup::run` so suppressed prior findings never
    // swallow valid new findings, and posted rechecks carry updated severity/lines.
    if !validation_disabled {
        for rc in &prep.rechecks {
            if let Some(vs) = rc.validation_status
                && !below_threshold_prior.contains_key(&rc.id())
            {
                prep.state
                    .apply_recheck(rc, recheck_transition(vs), &prep.head_sha);
            }
        }
        for (id, f) in &below_threshold_prior {
            if prep.state.find(id).is_some() {
                // Preserve identity and posting history for later rechecks, but
                // exclude this finding from carried repair context and dedup.
                prep.state.upsert(f, FindingState::Uncertain);
            }
        }
    }

    // Optional removal-only judgment; errors preserve every validated finding.
    if !validation_disabled {
        prep.stats.duplicates = super::dedup::run(cfg, &prep, &mut collapsed).await;
    }

    // ---- anchor + plan ----
    // only publishable findings compete for inline slots; everything else
    // stays in the report (and state) without a placement
    let (publishable, unpublished): (Vec<Finding>, Vec<Finding>) =
        collapsed.into_iter().partition(is_publishable);
    // A medium finding the last complete review could have raised, on code
    // nobody touched since, is listed instead of posted inline. High severity
    // and reopened findings are always worth the interruption, and posting low
    // ones inline is an explicit choice.
    let (unchanged, publishable): (Vec<Finding>, Vec<Finding>) =
        publishable.into_iter().partition(|f| {
            f.severity == crate::findings::Severity::Medium
                && f.severity >= cfg.review.inline_min_severity
                && prep
                    .state
                    .find(&f.id())
                    .is_none_or(|p| p.status != FindingState::Resolved && !p.reopened)
                && prep.last_review.as_ref().is_some_and(|r| r.covered(f))
        });
    // no inline slots: this only cleans the line ranges
    let unchanged: Vec<Finding> = anchor(&prep.diff, unchanged, 0, cfg.review.inline_min_severity)
        .into_iter()
        .map(|a| a.finding)
        .collect();
    let anchored = anchor(
        &prep.diff,
        publishable,
        cfg.review.max_findings,
        cfg.review.inline_min_severity,
    );
    let mut inline: Vec<InlineComment> = vec![];
    let mut outside: Vec<&Finding> = vec![];
    let mut lower: Vec<&Finding> = vec![];
    let mut final_findings: Vec<Finding> = vec![];
    for a in &anchored {
        let f = &a.finding;
        if a.quiet {
            lower.push(f);
            final_findings.push(f.clone());
            continue;
        }
        match a.placement {
            Placement::Inline => inline.push(InlineComment {
                file: f.file.clone(),
                line: f.start_line,
                end_line: f.end_line,
                body: finding_body(f),
            }),
            Placement::Summary => outside.push(f),
        }
        final_findings.push(f.clone());
    }
    final_findings.extend(unchanged.iter().cloned());
    final_findings.extend(unpublished);
    let unchanged_code: Vec<&Finding> = unchanged.iter().collect();

    // ---- state update ----
    let mut state = prep.state.clone();
    let duplicate_ids: std::collections::HashSet<_> = final_findings
        .iter()
        .filter(|f| f.duplicate_of.is_some())
        .map(Finding::id)
        .collect();
    state.findings.retain(|f| !duplicate_ids.contains(&f.id));
    let mut reopened_titles: Vec<String> = vec![];
    for f in final_findings
        .iter()
        .filter(|f| !validation_disabled && f.duplicate_of.is_none())
    {
        // `posted` is only ever set by the publisher via mark_posted().
        let st = match f.validation_status {
            Some(crate::findings::ValidationStatus::Accepted) => FindingState::Open,
            Some(crate::findings::ValidationStatus::Rejected) => FindingState::Rejected,
            _ => FindingState::Uncertain,
        };
        let returned = prep
            .state
            .find(&f.id())
            .is_some_and(|p| p.reopened && !p.posted);
        if (state.upsert(f, st) || returned) && st == FindingState::Open {
            reopened_titles.push(format!(
                "{}:{} — {}",
                crate::report::public_code_span(&f.file),
                f.start_line,
                f.title
            ));
        }
    }
    for id in &prep.unsettled {
        // the investigator may have raised it again meanwhile
        if state
            .find(id)
            .is_some_and(|f| f.status == FindingState::Resolved)
        {
            state.reinstate(id);
        }
    }
    // A bad key, wrong endpoint or outage answers no call: nothing was
    // reviewed. A reply the adapter could not use, such as a truncated one,
    // counts as answered. Runs that made no call at all are not failures.
    let no_call_succeeded = {
        let ledger = prep.ledger.0.lock().unwrap();
        !ledger.entries.is_empty()
            && ledger.entries.iter().all(|e| {
                e.error.is_some()
                    && !e.unusable_reply
                    && e.prompt_tokens == 0
                    && e.completion_tokens == 0
            })
    };
    if no_call_succeeded {
        prep.partial_reasons
            .insert(0, "no model call succeeded".into());
    }
    let status = if no_call_succeeded {
        RunStatus::Failed
    } else if prep.partial_reasons.is_empty() {
        RunStatus::Complete
    } else {
        RunStatus::Partial
    };
    if !validation_disabled {
        // everything raised in this run was read at this head
        let new = final_findings
            .iter()
            .chain(below_threshold_prior.values())
            .filter(|f| f.source != crate::state::PRIOR)
            .map(Finding::id)
            .collect();
        state.pin_lines(&prep.head_sha, &new);
        state.record_outcome(
            &prep.base_sha,
            &prep.head_sha,
            &prep.patch_id,
            &prep.review_key,
            status,
        );
        state.save(&prep.repo)?;
    }

    let reason = if prep.partial_reasons.is_empty() {
        None
    } else {
        Some(prep.partial_reasons.join("; "))
    };
    let timing = prep.timing.finish(prep.wall);
    let carried = crate::report::carried_findings(&state, &final_findings);
    let mut stats = prep.stats.clone();
    if let Some(guidance) = &mut stats.guidance {
        guidance.skills_read = prep.toolbox.skills_read();
    }
    stats.reopened = reopened_titles.len();
    stats.accepted = final_findings.iter().filter(|f| is_publishable(f)).count();
    stats.rejected = final_findings
        .iter()
        .filter(|f| f.validation_status == Some(crate::findings::ValidationStatus::Rejected))
        .count();
    stats.uncertain = final_findings
        .iter()
        .filter(|f| f.validation_status == Some(crate::findings::ValidationStatus::Uncertain))
        .count();
    stats.unvalidated = final_findings
        .iter()
        .filter(|f| f.validation_status.is_none())
        .count();
    stats.validation = if validation_disabled {
        "disabled".into()
    } else {
        "fresh".into()
    };
    stats.files_read = prep.toolbox.files_read();
    stats.tools = prep.toolbox.tool_stats();
    let load = |n: &std::sync::atomic::AtomicUsize| n.load(std::sync::atomic::Ordering::Relaxed);
    let mut fallbacks = vec![];
    match load(&prep.vera.semantic_fallbacks) {
        0 => {}
        n => fallbacks.push(format!("keyword-only on {n} searches")),
    }
    match load(&prep.vera.rerank_fallbacks) {
        0 => {}
        n => fallbacks.push(format!("rerank fell back on {n} searches")),
    }
    if !fallbacks.is_empty() {
        stats.retrieval = format!("{} ({})", stats.retrieval, fallbacks.join("; "));
    }
    let routes = crate::report::footer_routes(&prep.ledger.0.lock().unwrap());
    let coverage = if prep.coverage.is_empty() {
        "(none reported)".to_string()
    } else {
        prep.coverage.clone()
    };
    let summary = summary_markdown(&Summary {
        findings: &final_findings,
        outside_diff: &outside,
        lower_severity: &lower,
        unchanged_code: &unchanged_code,
        coverage: &coverage,
        coverage_gaps: &prep.coverage_gaps,
        status: Some(status),
        reason: reason.as_deref(),
        strategy: &prep.strategy_name,
        routes: &routes,
        publish_uncertain: cfg.review.publish_uncertain,
        note: prep.report_note.as_deref(),
        timing: Some(&timing),
        reused: false,
        carried_open: carried.len(),
        retrieval_unavailable: prep.retrieval_unavailable.as_deref(),
        resolved: &prep.resolved_titles,
        withdrawn: &prep.withdrawn_titles,
        reopened: &reopened_titles,
        unvalidated: stats.unvalidated,
    });
    let public_state = state.public_projection(cfg.review.publish_uncertain);
    let rep = RunReport {
        status,
        reason,
        base: prep.base_sha.clone(),
        head: prep.head_sha.clone(),
        strategy: prep.strategy_name.clone(),
        findings: final_findings,
        carried,
        rechecks: std::mem::take(&mut prep.recheck_notes),
        plan: PublicationPlan {
            inline,
            summary_markdown: summary,
            state: public_state,
            publish_uncertain: cfg.review.publish_uncertain,
        },
        ledger: ledger_report(
            &prep.ledger.0.lock().unwrap(),
            prep.wall.elapsed().as_millis() as u64,
        ),
        publication: Default::default(),
        coverage_gaps: prep.coverage_gaps.clone(),
        timing,
        stats,
    };
    Ok((rep, state))
}

/// An accepted finding that has not been posted yet must publish on this run,
/// so it blocks reuse. Findings below `inline_min_severity` never post inline
/// (they live only in the summary), so they do not.
fn blocks_reuse(state: &ReviewState, inline_min: crate::findings::Severity) -> bool {
    state
        .findings
        .iter()
        .any(|f| f.status == FindingState::Open && !f.posted && f.severity >= inline_min)
}

/// Open findings that only ever appear in the summary's lower-severity
/// section, rebuilt from state for a reused review.
fn summary_only_open(
    state: &ReviewState,
    min_severity: crate::findings::Severity,
    inline_min: crate::findings::Severity,
) -> Vec<Finding> {
    state
        .findings
        .iter()
        .filter(|f| {
            f.status == FindingState::Open && f.severity >= min_severity && f.severity < inline_min
        })
        .map(|f| Finding {
            // stored open means it was accepted when it was found
            validation_status: Some(crate::findings::ValidationStatus::Accepted),
            ..crate::report::CarriedFinding::from_state(f).to_finding()
        })
        .collect()
}

/// Stored uncertain findings preserved in reused summaries when
/// `review.publish_uncertain` is enabled.
fn summary_uncertain_open(
    state: &ReviewState,
    min_severity: crate::findings::Severity,
) -> Vec<Finding> {
    state
        .findings
        .iter()
        .filter(|f| f.status == FindingState::Uncertain && f.severity >= min_severity)
        .map(|f| Finding {
            validation_status: Some(crate::findings::ValidationStatus::Uncertain),
            ..crate::report::CarriedFinding::from_state(f).to_finding()
        })
        .collect()
}

/// Render the standard investigator-style user message.
pub fn investigator_user(req: &ReviewRequest, diff: &DiffSet, max_diff_bytes: usize) -> String {
    let changed: Vec<String> = diff
        .files
        .iter()
        .map(|f| format!("{:?} {}", f.status, f.new_path))
        .collect();
    format!(
        "PR title: {}\n\nPR body:\n{}\n\nChanged files:\n{}\n\nDiff:\n{}",
        req.title.as_deref().unwrap_or("(untitled)"),
        req.body,
        changed.join("\n"),
        diff.render_truncated(max_diff_bytes),
    )
}

#[cfg(test)]
mod tests {
    use super::clamp_budget;
    use super::*;
    use std::time::{Duration, Instant};

    fn carried_fixture() -> (tempfile::TempDir, Config, ReviewRequest) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(dir.path())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        std::fs::write(dir.path().join("bug.rs"), "bug\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(dir.path().join("bug.rs"), "still a bug\n").unwrap();
        git(&["commit", "-qam", "head"]);
        let cfg = Config::parse("vera: {enabled: false}\nmodels: {investigator: {protocol: openai-chat, base_url: 'https://api.example.com/v1', api_key_env: CARRIED_TEST_KEY, model: fixture}}", "test").unwrap();
        let req = ReviewRequest {
            repo: dir.path().into(),
            base: "HEAD~1".into(),
            head: None,
            title: None,
            body: String::new(),
            strategy_override: None,
            force: false,
            repository_public: false,
            replies: Default::default(),
        };
        (dir, cfg, req)
    }

    fn carried_state() -> ReviewState {
        let mut state = ReviewState::default();
        for (key, status, posted) in [
            ("open", FindingState::Open, true),
            ("unposted", FindingState::Open, false),
            ("uncertain", FindingState::Uncertain, true),
            ("resolved", FindingState::Resolved, true),
            ("rejected", FindingState::Rejected, true),
        ] {
            let f: Finding = serde_json::from_value(json!({
                "defect_key":key,"severity":"high","file":"bug.rs","start_line":1,
                "title":key,"claim":"Bug remains","trigger":"Input","impact":"Wrong result",
                "supporting_evidence":[{"path":"bug.rs","start_line":1,"end_line":1,"note":"Evidence"}]
            })).unwrap();
            state.upsert(&f, status);
            if posted {
                state.mark_posted(&[f.id()]);
            }
        }
        state
    }

    #[test]
    fn canonicalization_keeps_fresh_accepted_recheck_and_distinct_ids() {
        use crate::findings::ValidationStatus;
        let state = carried_state();
        let mut accepted = state.findings[0].to_finding();
        accepted.validation_status = Some(ValidationStatus::Accepted);
        accepted.rationale = Some("fresh recheck".into());
        accepted.category = "logic".into();
        accepted.sources = vec!["recheck".into()];
        for status in [ValidationStatus::Rejected, ValidationStatus::Uncertain] {
            let mut rediscovered = accepted.clone();
            rediscovered.validation_status = Some(status);
            rediscovered.rationale = Some("rediscovery".into());
            rediscovered.category.clear();
            rediscovered.sources = vec!["investigator".into()];
            let mut distinct = accepted.clone();
            distinct.defect_key = "distinct defect".into();
            let findings = canonicalize_findings(vec![rediscovered, distinct, accepted.clone()]);
            assert_eq!(findings.len(), 2);
            assert_eq!(findings[0].id(), accepted.id());
            assert!(is_publishable(&findings[0]));
            assert_eq!(findings[0].rationale.as_deref(), Some("fresh recheck"));
            assert_eq!(findings[0].category, "logic");
            assert_eq!(findings[0].sources, ["recheck", "investigator"]);
            assert_eq!(findings[0].supporting_evidence.len(), 1);
            assert_ne!(findings[1].id(), accepted.id());
        }
    }

    fn assert_carried_report(report: &RunReport) {
        assert!(report.findings.is_empty());
        assert!(report.plan.inline.is_empty());
        assert_eq!(report.stats.accepted, 0);
        assert_eq!(report.carried.len(), 1);
        let f = &report.carried[0];
        assert_eq!(f.title, "open");
        assert_eq!(f.claim, "Bug remains");
        assert_eq!(f.trigger, "Input");
        assert_eq!(f.impact, "Wrong result");
        assert_eq!(f.evidence, ["bug.rs:1 Evidence"]);
        assert_eq!(f.to_finding().id(), f.id);
        assert!(!is_publishable(&f.to_finding()));
    }

    #[tokio::test]
    async fn empty_diff_finishes_without_models_and_resolves_open_findings() {
        let (dir, cfg, mut req) = carried_fixture();
        req.base = "HEAD".into();
        carried_state().save(dir.path()).unwrap();
        let PrepareOut::ShortCircuit(report, state) =
            prepare(&cfg, &req, "baseline").await.unwrap()
        else {
            panic!("an empty diff must not reach the models")
        };
        assert_eq!(report.status, RunStatus::Complete);
        assert_eq!(report.ledger.requests, 0);
        assert!(report.carried.is_empty());
        assert!(state.open_findings().is_empty());
        let md = &report.plan.summary_markdown;
        assert!(md.contains("Resolved since last review"), "{md}");
        assert!(md.contains("no changes between base and head"), "{md}");
    }

    #[tokio::test]
    async fn empty_diff_without_validation_leaves_stored_state_alone() {
        let (dir, mut cfg, mut req) = carried_fixture();
        cfg.review.validate = false;
        req.base = "HEAD".into();
        carried_state().save(dir.path()).unwrap();
        let before = std::fs::read(ReviewState::path(dir.path())).unwrap();
        let PrepareOut::ShortCircuit(report, _) = prepare(&cfg, &req, "baseline").await.unwrap()
        else {
            panic!("an empty diff must not reach the models")
        };
        assert_eq!(report.stats.resolved, 0);
        assert_eq!(
            std::fs::read(ReviewState::path(dir.path())).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn policy_excluded_diff_is_partial_and_keeps_findings() {
        let (dir, cfg, mut req) = carried_fixture();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        };
        std::fs::write(dir.path().join(".env"), "TOKEN=x\n").unwrap();
        git(&["add", "-f", ".env"]);
        git(&["commit", "-qm", "env only"]);
        req.base = "HEAD~1".into();
        carried_state().save(dir.path()).unwrap();
        let PrepareOut::ShortCircuit(report, state) =
            prepare(&cfg, &req, "baseline").await.unwrap()
        else {
            panic!("a fully excluded diff must not reach the models")
        };
        assert_eq!(report.status, RunStatus::Partial);
        assert_eq!(report.coverage_gaps.len(), 1);
        assert!(!state.open_findings().is_empty());
    }

    #[tokio::test]
    async fn binary_and_mode_only_changes_are_listed_and_stay_complete() {
        let (dir, cfg, mut req) = carried_fixture();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok);
        };
        std::fs::write(dir.path().join("my lib.jar"), b"\0\x01").unwrap();
        git(&["add", "."]);
        git(&["update-index", "--chmod=+x", "bug.rs"]);
        git(&["commit", "-qm", "binary and mode"]);
        git(&["checkout", "-q", "--", "."]);
        req.base = "HEAD~1".into();
        let PrepareOut::Ready(prep) = prepare(&cfg, &req, "baseline").await.unwrap() else {
            panic!()
        };
        let (report, _) = finish(&cfg, prep, vec![], &[]).await.unwrap();
        assert_eq!(report.status, RunStatus::Complete);
        assert_eq!(
            report.coverage_gaps,
            ["`bug.rs` file mode change", "`my lib.jar` binary change"]
        );
        let md = &report.plan.summary_markdown;
        assert!(
            md.contains("- not checked: `my lib.jar` binary change"),
            "{md}"
        );
    }

    #[tokio::test]
    async fn fresh_report_carries_only_posted_open_findings() {
        let (_dir, cfg, req) = carried_fixture();
        let PrepareOut::Ready(mut prep) = prepare(&cfg, &req, "baseline").await.unwrap() else {
            panic!()
        };
        prep.state = carried_state();
        let (report, state) = finish(&cfg, prep, vec![], &[]).await.unwrap();
        assert_carried_report(&report);
        assert!(
            report
                .plan
                .summary_markdown
                .contains("1 still open from earlier runs")
        );
        // Even a current diagnostic with the same ID must suppress carrying.
        let current = state.findings[0].to_finding();
        assert!(crate::report::carried_findings(&state, &[current]).is_empty());
    }

    #[tokio::test]
    async fn reused_report_carries_only_posted_open_findings() {
        let (dir, cfg, req) = carried_fixture();
        let PrepareOut::Ready(prep) = prepare(&cfg, &req, "baseline").await.unwrap() else {
            panic!()
        };
        let mut state = carried_state();
        // An unposted open finding intentionally prevents the reuse path.
        state.findings.retain(|f| f.posted);
        state.record_outcome(
            &prep.base_sha,
            &prep.head_sha,
            &prep.patch_id,
            &prep.review_key,
            RunStatus::Complete,
        );
        state.save(dir.path()).unwrap();
        let PrepareOut::ShortCircuit(report, _) = prepare(&cfg, &req, "baseline").await.unwrap()
        else {
            panic!()
        };
        assert!(report.stats.reused);
        assert_carried_report(&report);
        assert!(
            report
                .plan
                .summary_markdown
                .contains("1 open finding carried forward")
        );
        assert!(!report.plan.summary_markdown.contains("2 open findings"));
    }

    #[tokio::test]
    async fn below_threshold_rechecks_become_uncertain_without_carrying_or_reposting() {
        for posted in [true, false] {
            let (dir, mut cfg, req) = carried_fixture();
            cfg.review.min_severity = crate::findings::Severity::Medium;
            let PrepareOut::Ready(mut prep) = prepare(&cfg, &req, "baseline").await.unwrap() else {
                panic!()
            };
            let PrepareOut::Ready(mut later_prep) = prepare(&cfg, &req, "baseline").await.unwrap()
            else {
                panic!()
            };
            let prior = carried_state().findings[0].to_finding();
            let mut corrected = prior.clone();
            corrected.severity = crate::findings::Severity::Low;
            corrected.validation_status = Some(crate::findings::ValidationStatus::Accepted);
            prep.state.upsert(&prior, FindingState::Open);
            if posted {
                prep.state.mark_posted(&[prior.id()]);
            }
            prep.rechecks = vec![corrected];
            let (report, state) = finish(&cfg, prep, vec![], &[]).await.unwrap();
            assert!(report.carried.is_empty());
            assert!(report.findings.is_empty());
            assert!(report.plan.inline.is_empty());
            let tracked = state.find(&prior.id()).unwrap();
            assert_eq!(tracked.status, FindingState::Uncertain);
            assert_eq!(tracked.severity, crate::findings::Severity::Low);
            assert_eq!(tracked.posted, posted);
            assert_eq!(report.stats.accepted, 0);
            assert_eq!(report.stats.uncertain, 0);
            assert_eq!(report.stats.below_threshold_after_validation, 1);
            assert!(
                report
                    .plan
                    .summary_markdown
                    .contains("no accepted findings")
            );
            assert!(
                !report
                    .plan
                    .summary_markdown
                    .contains("still open from earlier runs")
            );
            assert!(
                !report
                    .plan
                    .summary_markdown
                    .contains("Resolved since last review")
            );
            let saved = ReviewState::load(dir.path()).unwrap().unwrap();
            assert_eq!(
                saved.find(&prior.id()).unwrap().status,
                FindingState::Uncertain
            );
            assert_eq!(recheck_candidates(&saved).len(), 1);
            assert!(crate::report::carried_findings(&saved, &[]).is_empty());
            let PrepareOut::ShortCircuit(reused, _) =
                prepare(&cfg, &req, "baseline").await.unwrap()
            else {
                panic!()
            };
            assert!(reused.carried.is_empty());
            assert_eq!(reused.stats.accepted, 0);

            // A later above-threshold recheck reopens it without re-posting
            // an already published finding.
            later_prep.state = saved;
            later_prep.state.mark(
                &prior.id(),
                recheck_transition(crate::findings::ValidationStatus::Accepted),
            );
            later_prep.rechecks = vec![Finding {
                severity: crate::findings::Severity::High,
                validation_status: Some(crate::findings::ValidationStatus::Accepted),
                ..prior.clone()
            }];
            let (report, state) = finish(&cfg, later_prep, vec![], &[]).await.unwrap();
            assert_eq!(state.find(&prior.id()).unwrap().status, FindingState::Open);
            if posted {
                assert!(report.plan.inline.is_empty());
                assert!(report.findings.is_empty());
                assert_eq!(report.carried.len(), 1);
            } else {
                assert_eq!(report.findings.len(), 1);
                assert!(report.carried.is_empty());
            }
        }
    }

    #[test]
    fn summary_only_findings_do_not_block_reuse_and_are_listed_again() {
        use crate::findings::Severity;
        use crate::state::{FindingState, ReviewState, StateFinding};
        let finding = |id: &str, severity, posted| StateFinding {
            id: id.into(),
            category: String::new(),
            status: FindingState::Open,
            file: "src/a.rs".into(),
            start_line: 10,
            end_line: None,
            title: format!("title {id}"),
            posted,
            reopened: false,
            defect_key: format!("key_{id}"),
            severity,
            claim: String::new(),
            trigger: String::new(),
            impact: String::new(),
            evidence: vec![],
            withdrawn: None,
            lines_at: None,
            evidence_at: None,
        };
        let mut state = ReviewState {
            findings: vec![
                finding("inline", Severity::High, true),
                finding("low", Severity::Low, false),
            ],
            ..Default::default()
        };
        assert!(!super::blocks_reuse(&state, Severity::Medium));
        let lower = super::summary_only_open(&state, Severity::Low, Severity::Medium);
        assert_eq!(lower.len(), 1);
        assert_eq!(lower[0].title, "title low");
        // Below-threshold uncertain findings must not resurface on reuse.
        let mut uncertain_low = finding("u_low", Severity::Low, false);
        uncertain_low.status = FindingState::Uncertain;
        state.findings.push(uncertain_low);
        assert!(super::summary_uncertain_open(&state, Severity::Medium).is_empty());
        assert_eq!(
            super::summary_uncertain_open(&state, Severity::Low).len(),
            1
        );
        state.findings.pop();
        // the reused summary counts them in its headline and lists them once
        let refs: Vec<&crate::findings::Finding> = lower.iter().collect();
        let md = crate::report::summary_markdown(&crate::report::Summary {
            findings: &lower,
            lower_severity: &refs,
            coverage: "",
            strategy: "baseline",
            reused: true,
            ..Default::default()
        });
        assert!(!md.contains("no accepted findings"), "{md}");
        assert!(md.contains("Lower-severity findings"), "{md}");
        assert_eq!(md.matches("title low").count(), 1, "{md}");
        // an unposted finding that should go inline still forces a fresh run
        state
            .findings
            .push(finding("pending", Severity::Medium, false));
        assert!(super::blocks_reuse(&state, Severity::Medium));
        // with every finding eligible inline, the low one blocks again
        state.findings.pop();
        assert!(super::blocks_reuse(&state, Severity::Low));
        assert!(super::summary_only_open(&state, Severity::Low, Severity::Low).is_empty());
    }

    #[test]
    fn tracked_block_lists_only_open_findings_when_validating() {
        use crate::state::{FindingState, ReviewState, StateFinding};
        let finding = |id: &str, status, end_line| StateFinding {
            category: String::new(),
            id: id.into(),
            status,
            file: "src/a.rs".into(),
            start_line: 10,
            end_line,
            title: format!("title {id}"),
            posted: true,
            reopened: false,
            defect_key: format!("key_{id}"),
            severity: Default::default(),
            claim: String::new(),
            trigger: String::new(),
            impact: String::new(),
            evidence: vec![],
            withdrawn: None,
            lines_at: None,
            evidence_at: None,
        };
        let mut state = ReviewState::default();
        assert_eq!(super::tracked_block(&state, true), "");
        state.findings = vec![
            finding("open", FindingState::Open, Some(12)),
            finding("unsure", FindingState::Uncertain, None),
            finding("fixed", FindingState::Resolved, None),
        ];
        let block = super::tracked_block(&state, true);
        assert!(
            block.contains("- src/a.rs:10-12 `key_open` title open\n"),
            "{block}"
        );
        assert!(
            block.contains("- src/a.rs:10 `key_unsure` title unsure\n"),
            "{block}"
        );
        assert!(!block.contains("key_fixed"), "{block}");
        assert_eq!(super::tracked_block(&state, false), "");
    }

    #[test]
    fn clamp_budget_uses_remaining_deadline() {
        let budget = clamp_budget(7, 100, Instant::now() + Duration::from_secs(5));
        assert!(budget.max_seconds <= 5);

        let expired = clamp_budget(7, 100, Instant::now() - Duration::from_secs(1));
        assert_eq!(expired.max_seconds, 0);
    }

    #[test]
    fn rejected_then_accepted_is_not_reported_as_reopened_and_non_utf8_state_quarantines() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = ReviewState::default();
        let f = carried_state().findings[0].to_finding();
        assert!(!s.upsert(&f, FindingState::Rejected));
        // Previously rejected candidate accepted later is not a reopened resolved bug.
        assert!(!s.upsert(&f, FindingState::Open));
        assert!(!s.has_posted(&f.id()));

        // Non-UTF-8 corrupt state.json must quarantine rather than error.
        let revera_dir = dir.path().join(".revera");
        std::fs::create_dir_all(&revera_dir).unwrap();
        std::fs::write(revera_dir.join("state.json"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
        assert!(ReviewState::load(dir.path()).unwrap().is_none());
        assert!(revera_dir.join("state.json.corrupt").exists());
    }

    #[test]
    fn handoff_excludes_duplicates_and_checked_suggestion_rejects_bidi_controls() {
        let mut a = carried_state().findings[0].to_finding();
        a.validation_status = Some(crate::findings::ValidationStatus::Accepted);
        let mut dup = a.clone();
        dup.defect_key = "dup_key".into();
        dup.title = "duplicate finding".into();
        dup.duplicate_of = Some(a.id());
        let ctx = crate::handoff::Context {
            repo: "o/r",
            pr_url: "https://github.com/o/r/pull/1",
            base: "b",
            head: "h",
            review_url: None,
            stale: None,
        };
        let doc = crate::handoff::build(&ctx, &[a.clone(), dup], None);
        assert!(doc.contains(&a.title));
        assert!(!doc.contains("duplicate finding"));

        let diff = crate::diff::parse_unified(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n",
        );
        let mut f = a;
        f.file = "src/a.rs".into();
        f.start_line = 1;
        f.end_line = None;
        let bad = crate::findings::Suggestion {
            start_line: 1,
            end_line: 1,
            original: "new\n".into(),
            replacement: "ok\u{202E}bad\n".into(),
        };
        assert!(crate::findings::checked_suggestion(&f, &bad, &diff, "new\n").is_none());
        let ansi = crate::findings::Suggestion {
            start_line: 1,
            end_line: 1,
            original: "new\n".into(),
            replacement: "ok\x1b[31m\n".into(),
        };
        assert!(crate::findings::checked_suggestion(&f, &ansi, &diff, "new\n").is_none());
        for hidden in ["ok\u{200B}bad\n", "ok\u{FEFF}bad\n", "ok\u{E0001}bad\n"] {
            let s = crate::findings::Suggestion {
                start_line: 1,
                end_line: 1,
                original: "new\n".into(),
                replacement: hidden.into(),
            };
            assert!(crate::findings::checked_suggestion(&f, &s, &diff, "new\n").is_none());
        }
    }
}
