use super::api::{GhComment, GitHubApi, GitHubHttpError, ReviewComment, is_ambiguous};
use super::event::PrEvent;
use crate::report::{Publication, RunReport, surfaced_ids};
use crate::state::{FindingState, ReviewState};
use anyhow::Result;
use base64::Engine;

const STATE_PREFIX: &str = "<!-- revera-state:";
const STATE_SUFFIX: &str = " -->";

/// `<!-- revera-state:<base64(json)> -->`
pub fn encode_state(s: &ReviewState) -> String {
    let json = serde_json::to_string(&s.redacted()).unwrap_or_default();
    let json = crate::redact::text(&json);
    format!(
        "{}{}{}",
        STATE_PREFIX,
        base64::engine::general_purpose::STANDARD.encode(json.as_bytes()),
        STATE_SUFFIX
    )
}

/// Extract the state blob from a managed summary comment body.
/// Uses the trailing state marker so earlier text cannot spoof it.
pub fn decode_state(body: &str) -> Option<ReviewState> {
    let start = body.rfind(STATE_PREFIX)? + STATE_PREFIX.len();
    let end = body[start..].find(STATE_SUFFIX)? + start;
    let b64 = body[start..end].trim();
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Who Revera is on GitHub: the authenticated login when `/user` answers
/// (a PAT), otherwise the configured bot login the token posts as
/// (`github-actions[bot]` for the Actions installation token).
#[derive(Debug, Clone)]
pub struct Identity {
    pub viewer: Option<String>,
    pub bot_login: String,
}

impl Identity {
    pub async fn resolve(api: &GitHubApi, bot_login: &str) -> Self {
        Self {
            viewer: api.viewer_login().await,
            bot_login: bot_login.to_string(),
        }
    }

    /// A comment is ours only when its author is our identity (ASCII case-insensitive).
    /// Missing author information is never evidence of ownership.
    pub fn owns(&self, c: &GhComment) -> bool {
        match (&c.author, &self.viewer) {
            (None, _) => false,
            (Some(a), Some(v)) => a.eq_ignore_ascii_case(v),
            (Some(a), None) => a.eq_ignore_ascii_case(&self.bot_login),
        }
    }
}

/// Pick the reviewer-owned managed summary comment.
///
/// A candidate must *start* with the marker and carry a decodable state
/// blob — a quoted or copied marker inside someone else's comment does
/// not qualify, and the author must be [`Identity::owns`]. Among owned
/// candidates the comment id recorded in prior state wins.
pub fn find_managed<'a>(
    comments: &'a [GhComment],
    marker: &str,
    expected_id: Option<u64>,
    me: &Identity,
) -> Option<&'a GhComment> {
    let mut cands = comments.iter().filter(|c| {
        c.body.trim_start().starts_with(marker) && decode_state(&c.body).is_some() && me.owns(c)
    });
    if let Some(id) = expected_id
        && let Some(c) = cands.clone().find(|c| c.id == id)
    {
        return Some(c);
    }
    cands.next()
}

/// Revera ids already present as inline review comments *we* posted on the
/// PR: the durable record of what was published, independent of the
/// summary blob. Markers in other authors' comments are ignored so nobody
/// can suppress a finding by posting its id first.
pub fn posted_revera_ids(review_comments: &[GhComment], me: &Identity) -> Vec<String> {
    review_comments
        .iter()
        .filter(|c| me.owns(c))
        .filter_map(|c| revera_id(&c.body))
        .collect()
}

/// Only the trailing marker Rust appends identifies a comment; earlier text
/// (for example a suggested-change block) cannot spoof it.
fn revera_id(body: &str) -> Option<String> {
    let line = body.trim_end().lines().next_back()?;
    let id = line
        .strip_prefix("<!-- revera-id:")?
        .strip_suffix("-->")?
        .trim();
    (id.len() == 12 && id.bytes().all(|c| c.is_ascii_hexdigit())).then(|| id.to_string())
}

/// All currently open findings (incl. previously posted).
fn open_section(state: &ReviewState) -> String {
    let open: Vec<_> = state
        .findings
        .iter()
        .filter(|f| f.status == FindingState::Open)
        .collect();
    let mut s = String::new();
    if !open.is_empty() {
        s.push_str("\n### Open findings\n\n");
        for f in &open {
            s.push_str(&format!(
                "- {}:{} — {}{}\n",
                crate::report::public_code_span(&f.file),
                f.start_line,
                crate::report::public_line(&f.title),
                if f.posted { " (posted)" } else { "" }
            ));
        }
    }
    s
}

/// Run the comment-mode publisher against the GitHub API.
///
/// Steps: (1) re-check head sha, (2) post review with unposted inline
/// comments, (3) upsert the managed summary comment carrying the state blob,
/// (4) mark posted ids in `state`.
pub async fn publish(
    api: &GitHubApi,
    ev: &PrEvent,
    report: &mut RunReport,
    state: &mut ReviewState,
    max_findings: usize,
    summary_marker: &str,
    bot_login: &str,
) -> Result<Publication> {
    let (owner, repo) = ev.owner_repo();
    let publish_uncertain = report.plan.publish_uncertain;
    let mut pubn = Publication {
        mode: "comment".into(),
        ..Default::default()
    };

    // (1) Freshness check: a retarget changes the diff even with the same head.
    // The reviewed base ref comes from the event, already parsed before the
    // CLI's base-commit configuration/trust checks. Base SHA drift is harmless.
    let (live_head, live_base) = api.get_pull_target(owner, repo, ev.number).await?;
    let moved = if live_head != report.head {
        Some(format!("head moved {} -> {}", report.head, live_head))
    } else if live_base != ev.base_ref {
        Some(format!("base changed {} -> {}", ev.base_ref, live_base))
    } else {
        None
    };
    if let Some(reason) = moved {
        pubn.skipped_reason = Some(reason.clone());
        report.status = crate::report::RunStatus::Partial;
        crate::report::mark_incomplete_summary(report);
        state.mark_publication_incomplete();
        report.reason = Some(match report.reason.take() {
            Some(r) => format!("{r}; {reason}"),
            None => reason,
        });
        report.publication = pubn;
        report
            .timing
            .append_publish(report.timing.total_ms, 0, "skipped");
        report.plan.summary_markdown =
            crate::report::refresh_timing_line(&report.plan.summary_markdown, &report.timing);
        return Ok(report.publication.clone());
    }

    // (2) review with inline comments for accepted+Inline, not yet posted.
    // Inline comments already on the PR count as posted even when a prior
    // summary upsert failed before it could record them — except for findings
    // explicitly reopened since an earlier commit, which must be re-posted.
    let me = Identity::resolve(api, bot_login).await;
    let existing_review_comments = if report.plan.inline.is_empty() {
        Vec::new()
    } else {
        // fail closed: without the durable record we cannot tell what is
        // already posted, and guessing "nothing" duplicates comments
        api.list_review_comments(owner, repo, ev.number).await?
    };
    let review_watermark = existing_review_comments
        .iter()
        .map(|c| c.id)
        .max()
        .unwrap_or(0);
    let already: Vec<String> = existing_review_comments
        .iter()
        .filter(|c| me.owns(c))
        .filter_map(|c| {
            let id = revera_id(&c.body)?;
            let is_reopened = state
                .findings
                .iter()
                .any(|f| f.id == id && f.reopened && !f.posted);
            // A reopened finding is only considered already-posted if a review
            // comment was originally created on this exact head commit.
            let posted_commit = c.original_commit_id.as_deref().or(c.commit_id.as_deref());
            if is_reopened && posted_commit != Some(report.head.as_str()) {
                return None;
            }
            Some(id)
        })
        .collect();
    if !already.is_empty() {
        state.mark_posted(&already);
    }
    let mut posted_ids: Vec<String> = Vec::new();
    let mut inline_rejected_bodies: Vec<(Option<String>, String)> = Vec::new();
    let comments: Vec<ReviewComment> = report
        .plan
        .inline
        .iter()
        .filter(|c| {
            revera_id(&c.body)
                .map(|id| !state.has_posted(&id))
                .unwrap_or(false)
        })
        .take(max_findings)
        .map(|c| ReviewComment {
            path: c.file.clone(),
            line: c.line,
            end_line: c.end_line,
            body: c.body.clone(),
        })
        .collect();
    // the publish phase measures the inline review publication only; the
    // summary upsert below is excluded by design (it cannot time itself)
    let review_start = std::time::Instant::now();
    let mut review_outcome = "skipped";
    if !comments.is_empty() {
        for c in &comments {
            if let Some(id) = revera_id(&c.body) {
                posted_ids.push(id);
            }
        }
        let review_result = api
            .create_review(
                owner,
                repo,
                ev.number,
                &report.head,
                "Revera inline review findings",
                &comments,
            )
            .await;
        match review_result {
            Ok(review_id) => {
                pubn.review_id = Some(review_id);
                review_outcome = "ok";
                // (4) mark posted ids only after a successful post, so the state blob
                // embedded below carries them
                state.mark_posted(&posted_ids);
            }
            Err(err)
                if err
                    .downcast_ref::<GitHubHttpError>()
                    .is_some_and(|e| e.is_placement_rejection()) =>
            {
                tracing::warn!("GitHub rejected inline placement (422); continuing with summary");
                pubn.skipped_reason = Some(
                    "inline review rejected by GitHub (422); findings listed in summary only"
                        .into(),
                );
                for c in &comments {
                    let id = revera_id(&c.body);
                    let loc = crate::report::public_code_span(&match c.end_line {
                        Some(end) if end > c.line => format!("{}:{}-{}", c.path, c.line, end),
                        _ => format!("{}:{}", c.path, c.line),
                    });
                    let detail = c
                        .body
                        .rsplit_once("\n<!-- revera-id:")
                        .map_or(c.body.as_str(), |(head, _)| head)
                        .replace("<!--", "<!\u{200b}--");
                    inline_rejected_bodies.push((id, format!("#### {loc}\n\n{detail}\n")));
                }
                review_outcome = "ok:inline-rejected";
            }
            Err(err)
                if is_ambiguous(&err)
                    && reconcile_review(api, ev, &me, &posted_ids, review_watermark).await =>
            {
                tracing::warn!(
                    "inline review POST failed ambiguously ({}) but its comments are on the PR",
                    crate::redact::diagnostic(&format!("{err:#}"))
                );
                review_outcome = "ok:reconciled";
                state.mark_posted(&posted_ids);
            }
            Err(err) => {
                let safe_err = crate::redact::diagnostic(&format!("{err:#}"));
                report.timing.append_publish(
                    report.timing.total_ms,
                    review_start.elapsed().as_millis() as u64,
                    &format!("error:{}", crate::text::excerpt_bytes(&safe_err, 60)),
                );
                return Err(err);
            }
        }
    }
    report.timing.append_publish(
        report.timing.total_ms,
        if review_outcome == "skipped" {
            0
        } else {
            review_start.elapsed().as_millis() as u64
        },
        review_outcome,
    );
    // refresh the timing line so the summary comment and the JSON report
    // tell the same story
    report.plan.summary_markdown =
        crate::report::refresh_timing_line(&report.plan.summary_markdown, &report.timing);

    // (3) upsert the managed summary comment within GitHub's 65,536-char limit
    let rejected_id_set: std::collections::HashSet<String> = inline_rejected_bodies
        .iter()
        .filter_map(|(id, _)| id.clone())
        .collect();
    let non_rejected_surfaced: Vec<String> = surfaced_ids(report)
        .into_iter()
        .filter(|id| !rejected_id_set.contains(id))
        .collect();
    let mut base_staged = state.clone();
    base_staged.mark_posted(&non_rejected_surfaced);
    let summary_part = report.plan.summary_markdown.clone();
    let build_summary = |summary_id: Option<u64>, fix_block: Option<&str>| {
        let mut candidate_rejected = inline_rejected_bodies.clone();
        loop {
            let mut staged = base_staged.clone();
            staged.summary_comment_id = summary_id;
            let candidate_ids: Vec<String> = candidate_rejected
                .iter()
                .filter_map(|(id, _)| id.clone())
                .collect();
            staged.mark_posted(&candidate_ids);
            let open_part = open_section(&staged);
            let (body, included_count) = fit_summary_with_rejected(
                summary_marker,
                &summary_part,
                &candidate_rejected,
                &open_part,
                fix_block,
                &staged.public_projection(publish_uncertain),
            );
            if included_count == candidate_rejected.len() {
                return (staged, body);
            }
            candidate_rejected.truncate(included_count);
        }
    };
    let comments = api.list_issue_comments(owner, repo, ev.number).await?;
    let managed_comment = find_managed(&comments, summary_marker, state.summary_comment_id, &me);
    let fix_block = managed_comment.and_then(|c| fix_status_block(&c.body));
    let managed = managed_comment.map(|c| c.id);
    // the state blob records which comment is ours so the next run can
    // find it even if someone copies the marker
    let (staged, comment) = match managed {
        Some(id) => {
            let (staged, body) = build_summary(Some(id), fix_block);
            let updated = api.update_issue_comment(owner, repo, id, &body).await?;
            (staged, updated)
        }
        None => {
            let (_, body) = build_summary(None, fix_block);
            let (created, adopted) = match api
                .create_issue_comment(owner, repo, ev.number, &body)
                .await
            {
                Ok(c) => (c, false),
                Err(err) if is_ambiguous(&err) => {
                    // the create may have landed: adopt our comment if it
                    // is there now, never post a second one blindly
                    let now = api.list_issue_comments(owner, repo, ev.number).await?;
                    match find_managed(&now, summary_marker, None, &me) {
                        Some(c) => (c.clone(), true),
                        None => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            };
            let (staged, b2) = build_summary(Some(created.id), fix_status_block(&created.body));
            let patch_res = api.update_issue_comment(owner, repo, created.id, &b2).await;
            if let Err(e) = patch_res {
                if adopted && created.body != body {
                    return Err(e);
                }
                tracing::warn!(
                    "could not record summary comment id: {}",
                    crate::redact::diagnostic(&format!("{e:#}"))
                );
            }
            (staged, created)
        }
    };
    pubn.summary_comment_id = Some(comment.id);
    *state = staged;

    report.publication = pubn.clone();
    Ok(pubn)
}

/// Server-owned block: preserve verbatim immediately before the state blob.
pub fn fix_status_block(body: &str) -> Option<&str> {
    const START: &str = "<!-- revera:fix-status -->";
    const END: &str = "<!-- /revera:fix-status -->";
    let start = body.find(START)?;
    let end = start + START.len() + body[start + START.len()..].find(END)? + END.len();
    Some(&body[start..end])
}

/// GitHub issue comments are capped at 65,536 characters; keep a safety margin.
const MAX_SUMMARY_COMMENT_CHARS: usize = 65_000;

/// Assemble the managed summary comment within GitHub's 65,536-character cap.
/// Progressively compacts secondary state prose/evidence and visible sections
/// while preserving open findings, resolved-finding tombstones, and an intact
/// state blob.
pub fn fit_summary_comment(
    marker: &str,
    summary: &str,
    open: &str,
    fix_block: Option<&str>,
    state: &ReviewState,
) -> String {
    fit_summary_with_rejected(marker, summary, &[], open, fix_block, state).0
}

fn format_suffix(fix_block: Option<&str>, state: &ReviewState) -> String {
    let mut suffix = String::new();
    if let Some(block) = fix_block {
        suffix.push('\n');
        suffix.push_str(block);
        suffix.push('\n');
    }
    suffix.push('\n');
    suffix.push_str(&encode_state(state));
    suffix
}

/// Compact `state` (and, if necessary, drop `fix_block` or oldest entries) until
/// `prefix_chars + suffix_chars <= MAX_SUMMARY_COMMENT_CHARS`.
fn fit_suffix(prefix_chars: usize, fix_block: Option<&str>, compact: &mut ReviewState) -> String {
    let mut suffix = format_suffix(fix_block, compact);
    if prefix_chars + suffix.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return suffix;
    }
    // Strip non-identity metadata on closed tombstones first so reopen tracking stays intact.
    for f in &mut compact.findings {
        if f.status != FindingState::Open {
            f.title.clear();
            f.category.clear();
            f.defect_key.clear();
        }
    }
    suffix = format_suffix(fix_block, compact);
    if prefix_chars + suffix.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return suffix;
    }
    // Strip verbose fields on open findings while keeping id/status/location/posted.
    for f in &mut compact.findings {
        f.title.clear();
        f.category.clear();
        f.defect_key.clear();
    }
    suffix = format_suffix(fix_block, compact);
    if prefix_chars + suffix.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return suffix;
    }
    // Drop fix_block if it alone pushes the suffix over GitHub's cap.
    if fix_block.is_some() {
        suffix = format_suffix(None, compact);
        if prefix_chars + suffix.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
            return suffix;
        }
    }
    // Drop oldest non-open tombstones one by one only when state alone exceeds the cap.
    while prefix_chars + suffix.chars().count() > MAX_SUMMARY_COMMENT_CHARS {
        if let Some(idx) = compact
            .findings
            .iter()
            .position(|f| f.status != FindingState::Open)
        {
            compact.findings.remove(idx);
            suffix = format_suffix(None, compact);
        } else {
            break;
        }
    }
    // Last resort: drop oldest open findings until the encoded state fits.
    while prefix_chars + suffix.chars().count() > MAX_SUMMARY_COMMENT_CHARS
        && !compact.findings.is_empty()
    {
        compact.findings.remove(0);
        suffix = format_suffix(None, compact);
    }
    suffix
}

fn fit_summary_with_rejected(
    marker: &str,
    summary: &str,
    rejected: &[(Option<String>, String)],
    open: &str,
    fix_block: Option<&str>,
    state: &ReviewState,
) -> (String, usize) {
    const REJECTED_HEADER: &str = "\n### Findings (inline placement rejected — full details)\n\n";
    let rejected_full = if rejected.is_empty() {
        String::new()
    } else {
        let mut s = String::from(REJECTED_HEADER);
        for (_, block) in rejected {
            s.push_str(block);
            s.push('\n');
        }
        s
    };
    let assemble = |sum: &str, rej: &str, op: &str, st: &ReviewState| {
        let suffix = format_suffix(fix_block, st);
        format!("{marker}\n{sum}{rej}{op}{suffix}")
    };
    let full = assemble(summary, &rejected_full, open, state);
    if full.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return (full, rejected.len());
    }
    let mut compact = state.clone();
    // Step 1: drop non-essential evidence notes from state findings.
    for f in &mut compact.findings {
        f.evidence.clear();
    }
    let attempt = assemble(summary, &rejected_full, open, &compact);
    if attempt.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return (attempt, rejected.len());
    }
    // Step 2: clip verbose prose fields in state findings while preserving IDs/locations.
    for f in &mut compact.findings {
        f.claim = crate::text::excerpt_bytes(&f.claim, 120);
        f.trigger.clear();
        f.impact.clear();
        f.title = crate::text::excerpt_bytes(&f.title, 120);
    }
    let attempt = assemble(summary, &rejected_full, open, &compact);
    if attempt.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return (attempt, rejected.len());
    }
    // Step 3: clear remaining claim prose while preserving open entries and
    // posted-resolved tombstones, then fit suffix and budget visible text.
    for f in &mut compact.findings {
        f.claim.clear();
    }
    let attempt = assemble(summary, &rejected_full, open, &compact);
    if attempt.chars().count() <= MAX_SUMMARY_COMMENT_CHARS {
        return (attempt, rejected.len());
    }

    let prefix = format!("{marker}\n");
    let prefix_chars = prefix.chars().count();
    let suffix = fit_suffix(prefix_chars, fix_block, &mut compact);
    let visible_budget =
        MAX_SUMMARY_COMMENT_CHARS.saturating_sub(prefix_chars + suffix.chars().count());
    let note = "\n\n_[summary truncated to fit GitHub's comment size limit]_\n";
    let note_chars = note.chars().count();

    if rejected.is_empty() {
        let mut visible = format!("{summary}{open}");
        if visible.chars().count() > visible_budget {
            if visible_budget >= note_chars {
                visible = visible.chars().take(visible_budget - note_chars).collect();
                visible.push_str(note);
            } else {
                visible = visible.chars().take(visible_budget).collect();
            }
        }
        return (format!("{prefix}{visible}{suffix}"), 0);
    }

    // Reserve space for rejected-inline detail blocks before ordinary summary prose
    // and the open-findings index so 422 fallback details are not silently clipped.
    let usable = if visible_budget >= note_chars {
        visible_budget - note_chars
    } else {
        visible_budget
    };
    let append_note = visible_budget >= note_chars;
    let header_chars = REJECTED_HEADER.chars().count();
    let mut kept_rejected = String::new();
    let mut included = 0usize;
    let mut rejected_chars = 0usize;
    // Keep up to a short summary lead when room allows, prioritizing rejected blocks.
    let lead_reserve = summary.chars().count().min(200).min(usable / 4);
    let rej_cap = usable.saturating_sub(lead_reserve);
    for (_, block) in rejected {
        let add_chars = (if included == 0 { header_chars } else { 0 }) + block.chars().count() + 1;
        if rejected_chars + add_chars <= rej_cap {
            if included == 0 {
                kept_rejected.push_str(REJECTED_HEADER);
            }
            kept_rejected.push_str(block);
            kept_rejected.push('\n');
            rejected_chars += add_chars;
            included += 1;
        } else {
            break;
        }
    }
    let summary_cap = usable.saturating_sub(rejected_chars);
    let summary_trimmed: String = summary.chars().take(summary_cap).collect();
    let mut visible = format!("{summary_trimmed}{kept_rejected}");
    if append_note {
        visible.push_str(note);
    }
    (format!("{prefix}{visible}{suffix}"), included)
}

/// After an ambiguous review POST: true when every comment we tried to post
/// is now present as one of our own review comments created after `watermark`.
async fn reconcile_review(
    api: &GitHubApi,
    ev: &PrEvent,
    me: &Identity,
    ids: &[String],
    watermark: u64,
) -> bool {
    if ids.is_empty() {
        return false;
    }
    let (owner, repo) = ev.owner_repo();
    match api.list_review_comments(owner, repo, ev.number).await {
        Ok(c) => {
            let newer: Vec<GhComment> = c.into_iter().filter(|cm| cm.id > watermark).collect();
            let present = posted_revera_ids(&newer, me);
            ids.iter().all(|id| present.contains(id))
        }
        Err(e) => {
            tracing::warn!(
                "could not reconcile inline review: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_the_trailing_marker_identifies_a_comment() {
        let body = "text\n````suggestion\n<!-- revera-id:000000000000 -->\n````\n\n<!-- revera-id:0123456789ab -->";
        assert_eq!(super::revera_id(body).as_deref(), Some("0123456789ab"));
        assert_eq!(
            super::revera_id("<!-- revera-id:000000000000 -->\nlater text"),
            None
        );
        assert_eq!(super::revera_id("<!-- revera-id:not-an-id -->"), None);
    }
}
