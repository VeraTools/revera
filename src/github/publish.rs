use super::api::{GhComment, GitHubApi, GitHubHttpError, ReviewComment, is_ambiguous};
use super::event::PrEvent;
use crate::findings::Finding;
use crate::report::{Publication, RunReport, surfaced_ids};
use crate::state::{FindingState, ReviewState, StateFinding};
use anyhow::Result;
use base64::Engine;
use std::collections::HashSet;
use std::io::{Read, Write};

const STATE_PREFIX: &str = "<!-- revera-state:";
const STATE_SUFFIX: &str = " -->";
/// Decompression bound for a gzip state blob (the release verifier uses the same).
const MAX_STATE_JSON_BYTES: usize = 4 * 1024 * 1024;
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
/// Highest review-comment id that existed when the summary was written.
const WATERMARK_PREFIX: &str = "<!-- revera-review-watermark:";
const DETAIL_PREFIX: &str = "<!-- revera-detail:";
const DETAILS_END: &str = "<!-- /revera-details -->";
const REJECTED_HEADER: &str = "\n### Findings (inline placement rejected — full details)\n\n";

fn state_json(s: &ReviewState) -> String {
    let json = serde_json::to_string(&s.redacted()).unwrap_or_default();
    crate::redact::text(&json).into_owned()
}

fn state_marker(payload: &[u8]) -> String {
    format!(
        "{STATE_PREFIX}{}{STATE_SUFFIX}",
        base64::engine::general_purpose::STANDARD.encode(payload)
    )
}

/// `<!-- revera-state:<base64(json)> -->`
pub fn encode_state(s: &ReviewState) -> String {
    state_marker(state_json(s).as_bytes())
}

/// Same marker carrying gzip-compressed JSON; only used when the plain blob
/// does not fit. `None` when the JSON exceeds what the decoder accepts.
fn encode_state_gzip(s: &ReviewState) -> Option<String> {
    let json = state_json(s);
    if json.len() > MAX_STATE_JSON_BYTES {
        return None;
    }
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(json.as_bytes()).ok()?;
    Some(state_marker(&enc.finish().ok()?))
}

/// Extract the state blob from a managed summary comment body.
/// Uses the trailing state marker so earlier text cannot spoof it. The
/// payload is JSON, or gzip-compressed JSON (bounded) for oversized state.
pub fn decode_state(body: &str) -> Option<ReviewState> {
    let start = body.rfind(STATE_PREFIX)? + STATE_PREFIX.len();
    let end = body[start..].find(STATE_SUFFIX)? + start;
    let b64 = body[start..end].trim();
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if bytes.starts_with(&GZIP_MAGIC) {
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .take(MAX_STATE_JSON_BYTES as u64 + 1)
            .read_to_end(&mut json)
            .ok()?;
        if json.len() > MAX_STATE_JSON_BYTES {
            return None;
        }
        return serde_json::from_slice(&json).ok();
    }
    serde_json::from_slice(&bytes).ok()
}

/// Generated text of a managed summary that precedes the state blob and any
/// server-owned fix-status block.
fn generated_part(body: &str) -> &str {
    let end = body.rfind(STATE_PREFIX).unwrap_or(body.len());
    let body = &body[..end];
    match body.find(FIX_STATUS_START) {
        Some(i) => &body[..i],
        None => body,
    }
}

fn review_watermark(body: &str) -> Option<u64> {
    let head = generated_part(body);
    let start = head.rfind(WATERMARK_PREFIX)? + WATERMARK_PREFIX.len();
    let end = head[start..].find(STATE_SUFFIX)? + start;
    head[start..end].trim().parse().ok()
}

fn valid_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

/// 422 fallback detail blocks a previous run published in the managed summary.
fn prior_details(body: &str) -> Vec<(String, String)> {
    let head = generated_part(body);
    let Some(start) = head.find(DETAIL_PREFIX) else {
        return Vec::new();
    };
    let Some(stop) = head[start..].find(DETAILS_END).map(|i| start + i) else {
        return Vec::new();
    };
    head[start..stop]
        .split(DETAIL_PREFIX)
        .filter_map(|chunk| {
            let (id, rest) = chunk.split_once(" -->\n")?;
            let id = id.trim();
            valid_id(id).then(|| {
                (
                    id.to_string(),
                    format!("{DETAIL_PREFIX}{id} -->\n{}\n", rest.trim_end_matches('\n')),
                )
            })
        })
        .collect()
}

/// A self-contained full-detail block for a finding whose inline placement
/// GitHub rejected.
fn rejected_block(id: &str, c: &ReviewComment) -> String {
    let loc = crate::report::public_code_span(&match c.end_line {
        Some(end) if end > c.line => format!("{}:{}-{}", c.path, c.line, end),
        _ => format!("{}:{}", c.path, c.line),
    });
    let detail = c
        .body
        .rsplit_once("\n<!-- revera-id:")
        .map_or(c.body.as_str(), |(head, _)| head)
        .replace("<!--", "<!\u{200b}--");
    format!("{DETAIL_PREFIX}{id} -->\n#### {loc}\n\n{detail}\n")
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
pub(crate) fn revera_id(body: &str) -> Option<String> {
    let line = body.trim_end().lines().next_back()?;
    let id = line
        .strip_prefix("<!-- revera-id:")?
        .strip_suffix("-->")?
        .trim();
    valid_id(id).then(|| id.to_string())
}

/// One open-index line (without its trailing newline).
fn open_line(f: &StateFinding, posted: bool) -> String {
    format!(
        "- {}:{} — {}{}",
        crate::report::public_code_span(&f.file),
        f.start_line,
        crate::report::public_line(&f.title),
        if posted { " (posted)" } else { "" }
    )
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
            s.push_str(&open_line(f, f.posted));
            s.push('\n');
        }
    }
    s
}

const CLOSED_PREFIX: &str = "**Closed by Revera:** ";
/// Comments edited per run; the rest follow on later runs.
const MAX_CLOSED_EDITS: usize = 20;
/// GitHub's limit on a comment body, in characters.
const MAX_COMMENT_CHARS: usize = 65_536;

/// An inline comment body for a finding that is no longer open: what happened,
/// then the original text folded. The trailing marker keeps identifying it.
/// `None` when it already says so or the result would not fit.
fn closed_body(body: &str, f: &StateFinding, head: &str) -> Option<String> {
    let id = revera_id(body)?;
    if body.starts_with(CLOSED_PREFIX) {
        return None;
    }
    let (original, _) = body.trim_end().rsplit_once("<!-- revera-id:")?;
    let what = match &f.withdrawn {
        Some(w) => format!(
            "withdrawn after a reply. {}",
            crate::report::public_line(&w.reason)
        ),
        None => format!("resolved as of `{}`.", head.get(..7).unwrap_or(head)),
    };
    let out = format!(
        "{CLOSED_PREFIX}{what}\n\n<details><summary>Original finding</summary>\n\n{}\n\n</details>\n\n<!-- revera-id:{id} -->",
        original.trim_end()
    );
    (chars(&out) <= MAX_COMMENT_CHARS).then_some(out)
}

/// Mark our inline comments whose finding is resolved or withdrawn. The
/// summary already says so, so a failed edit only stops further edits.
async fn mark_closed(
    api: &GitHubApi,
    ev: &PrEvent,
    me: &Identity,
    comments: &[GhComment],
    state: &ReviewState,
    head: &str,
) {
    let (owner, repo) = ev.owner_repo();
    let edits = comments.iter().filter(|c| me.owns(c)).filter_map(|c| {
        let f = state.find(&revera_id(&c.body)?)?;
        (f.status == FindingState::Resolved)
            .then(|| closed_body(&c.body, f, head))
            .flatten()
            .map(|body| (c.id, body))
    });
    for (id, body) in edits.take(MAX_CLOSED_EDITS) {
        if let Err(e) = api.update_review_comment(owner, repo, id, &body).await {
            tracing::warn!(
                "could not mark an inline comment as closed: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            );
            return;
        }
    }
}

/// Lines that make a summary-only finding visible to reviewers: its summary
/// entry or its open-index entry, matched as whole lines.
fn visibility_lines(id: &str, findings: &[Finding], state: &ReviewState) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(f) = findings.iter().find(|f| f.id() == id) {
        let entry = crate::report::summary_entry(f);
        lines.push(format!("- {entry}"));
        lines.push(format!("- _(unconfirmed)_ {entry}"));
    }
    if let Some(sf) = state.find(id).filter(|f| f.status == FindingState::Open) {
        lines.push(open_line(sf, false));
        lines.push(open_line(sf, true));
    }
    lines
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
        // a failed review stays failed: partial would pass the Action
        if report.status != crate::report::RunStatus::Failed {
            report.status = crate::report::RunStatus::Partial;
        }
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
    let mut listed_review_comments = if report.plan.inline.is_empty() {
        None
    } else {
        // fail closed: without the durable record we cannot tell what is
        // already posted, and guessing "nothing" duplicates comments
        Some(api.list_review_comments(owner, repo, ev.number).await?)
    };
    let issue_comments = api.list_issue_comments(owner, repo, ev.number).await?;
    let managed_comment = find_managed(
        &issue_comments,
        summary_marker,
        state.summary_comment_id,
        &me,
    );
    let prior_state = managed_comment.and_then(|c| decode_state(&c.body));
    let prior_watermark = managed_comment.and_then(|c| review_watermark(&c.body));
    // A posted finding resolved since the managed summary was written (or a
    // summary without a watermark) needs a fresh watermark, so a later
    // reopening can tell that finding's old comments from a new occurrence.
    let watermark_stale = state.findings.iter().any(|f| {
        f.status == FindingState::Resolved
            && f.posted
            && (prior_watermark.is_none()
                || !prior_state
                    .as_ref()
                    .and_then(|p| p.find(&f.id))
                    .is_some_and(|p| p.status == FindingState::Resolved))
    });
    if listed_review_comments.is_none() && watermark_stale {
        match api.list_review_comments(owner, repo, ev.number).await {
            Ok(c) => listed_review_comments = Some(c),
            // without a fresh watermark, a later reopening falls back to
            // the head-commit check instead of blocking this publication
            Err(e) => tracing::warn!(
                "could not list review comments for the reopen watermark: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            ),
        }
    }
    let listed = listed_review_comments.is_some();
    let existing_review_comments = listed_review_comments.unwrap_or_default();
    let review_watermark = existing_review_comments
        .iter()
        .map(|c| c.id)
        .max()
        .unwrap_or(0);
    let next_watermark = if !listed && watermark_stale {
        None
    } else {
        Some(review_watermark.max(prior_watermark.unwrap_or(0)))
    };
    let already: Vec<String> = existing_review_comments
        .iter()
        .filter(|c| me.owns(c))
        .filter_map(|c| {
            let id = revera_id(&c.body)?;
            let is_reopened = state
                .findings
                .iter()
                .any(|f| f.id == id && f.reopened && !f.posted);
            if is_reopened {
                // A head SHA names a commit, not an occurrence: only comments
                // newer than the summary that recorded the resolution belong
                // to this reopening (e.g. a retry after a failed summary).
                let current = match prior_watermark {
                    Some(w) => c.id > w,
                    None => {
                        let posted_commit =
                            c.original_commit_id.as_deref().or(c.commit_id.as_deref());
                        posted_commit == Some(report.head.as_str())
                    }
                };
                if !current {
                    return None;
                }
            }
            Some(id)
        })
        .collect();
    if !already.is_empty() {
        state.mark_posted(&already);
    }
    let mut posted_ids: Vec<String> = Vec::new();
    let mut inline_rejected: Vec<(String, String)> = Vec::new();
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
                    if let Some(id) = revera_id(&c.body) {
                        let block = rejected_block(&id, c);
                        inline_rejected.push((id, block));
                    }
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

    // (3) upsert the managed summary comment within GitHub's 65,536-char limit.
    // A summary-only or 422-rejected finding counts as posted only when the
    // fitted comment actually shows it.
    let rejected_ids: HashSet<&str> = inline_rejected.iter().map(|(id, _)| id.as_str()).collect();
    let summary_candidates: Vec<(String, Vec<String>)> = surfaced_ids(report)
        .into_iter()
        .filter(|id| !rejected_ids.contains(id.as_str()) && !state.has_posted(id))
        .map(|id| {
            let lines = visibility_lines(&id, &report.findings, state);
            (id, lines)
        })
        .collect();
    // fresh bodies for carried-forward 422 details of still-open findings
    let fresh_blocks: Vec<(String, String)> = report
        .plan
        .inline
        .iter()
        .filter_map(|c| {
            let id = revera_id(&c.body)?;
            let rc = ReviewComment {
                path: c.file.clone(),
                line: c.line,
                end_line: c.end_line,
                body: c.body.clone(),
            };
            Some((id.clone(), rejected_block(&id, &rc)))
        })
        .collect();
    let meta = next_watermark
        .map(|w| format!("{WATERMARK_PREFIX}{w}{STATE_SUFFIX}\n"))
        .unwrap_or_default();
    let summary_part = report.plan.summary_markdown.clone();
    let base_state = state.clone();
    let build_summary = |summary_id: Option<u64>,
                         fix_block: Option<&str>,
                         prior_body: Option<&str>|
     -> Result<(ReviewState, String)> {
        // details published earlier stay while their finding is still open
        let carried: Vec<String> = prior_body
            .map(prior_details)
            .unwrap_or_default()
            .into_iter()
            .filter(|(id, _)| !rejected_ids.contains(id.as_str()) && base_state.has_posted(id))
            .map(|(id, block)| {
                fresh_blocks
                    .iter()
                    .find(|(fid, _)| *fid == id)
                    .map_or(block, |(_, b)| b.clone())
            })
            .collect();
        let mut pending: Vec<&(String, Vec<String>)> = summary_candidates.iter().collect();
        let mut tried: Vec<bool> = vec![true; inline_rejected.len()];
        loop {
            let mut staged = base_state.clone();
            staged.summary_comment_id = summary_id;
            let mut ids: Vec<String> = pending.iter().map(|(id, _)| id.clone()).collect();
            ids.extend(
                inline_rejected
                    .iter()
                    .zip(&tried)
                    .filter(|(_, t)| **t)
                    .map(|((id, _), _)| id.clone()),
            );
            staged.mark_posted(&ids);
            let blocks: Vec<&str> = inline_rejected
                .iter()
                .zip(&tried)
                .filter(|(_, t)| **t)
                .map(|((_, b), _)| b.as_str())
                .chain(carried.iter().map(String::as_str))
                .collect();
            let open_part = open_section(&staged);
            let fit = fit_summary_parts(
                summary_marker,
                &summary_part,
                &blocks,
                &open_part,
                fix_block,
                &meta,
                &staged.public_projection(publish_uncertain),
            )?;
            let visible: HashSet<&str> = fit.visible.lines().collect();
            let still: Vec<&(String, Vec<String>)> = pending
                .iter()
                .copied()
                .filter(|(_, lines)| lines.iter().any(|l| visible.contains(l.as_str())))
                .collect();
            let mut included = fit.included.iter();
            let next_tried: Vec<bool> = tried
                .iter()
                .map(|t| *t && included.next().copied().unwrap_or(false))
                .collect();
            if still.len() == pending.len() && next_tried == tried {
                return Ok((staged, fit.body));
            }
            pending = still;
            tried = next_tried;
        }
    };
    let fix_block = managed_comment.and_then(|c| fix_status_block(&c.body));
    let managed = managed_comment.map(|c| c.id);
    // the state blob records which comment is ours so the next run can
    // find it even if someone copies the marker; an unfittable state fails
    // here, before anything is overwritten
    let (staged, comment) = match managed {
        Some(id) => {
            let (staged, body) = build_summary(
                Some(id),
                fix_block,
                managed_comment.map(|c| c.body.as_str()),
            )?;
            let updated = api.update_issue_comment(owner, repo, id, &body).await?;
            (staged, updated)
        }
        None => {
            let (_, body) = build_summary(None, fix_block, None)?;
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
            let (staged, b2) = build_summary(
                Some(created.id),
                fix_status_block(&created.body),
                adopted.then_some(created.body.as_str()),
            )?;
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
    let closed = |f: &StateFinding| f.posted && f.status == FindingState::Resolved;
    let mut to_mark = existing_review_comments;
    if !listed && state.findings.iter().any(closed) {
        // an earlier run may have left edits unfinished
        match api.list_review_comments(owner, repo, ev.number).await {
            Ok(c) => to_mark = c,
            Err(e) => tracing::warn!(
                "could not list inline comments to mark as closed: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            ),
        }
    }
    mark_closed(api, ev, &me, &to_mark, state, &report.head).await;

    report.publication = pubn.clone();
    Ok(pubn)
}

const FIX_STATUS_START: &str = "<!-- revera:fix-status -->";

/// Server-owned block: preserve verbatim immediately before the state blob.
pub fn fix_status_block(body: &str) -> Option<&str> {
    const END: &str = "<!-- /revera:fix-status -->";
    let start = body.find(FIX_STATUS_START)?;
    let end = start
        + FIX_STATUS_START.len()
        + body[start + FIX_STATUS_START.len()..].find(END)?
        + END.len();
    Some(&body[start..end])
}

/// GitHub issue comments are capped at 65,536 characters; keep a safety margin.
const MAX_SUMMARY_COMMENT_CHARS: usize = 65_000;

/// Assemble the managed summary comment within GitHub's 65,536-character cap.
/// Compacts secondary state prose/evidence and visible sections, falling back
/// to a gzip state payload, while preserving every open/uncertain finding's
/// identity (id and defect key) and an intact state blob. Fails when that is
/// impossible, so the caller never overwrites the summary with lossy state.
pub fn fit_summary_comment(
    marker: &str,
    summary: &str,
    open: &str,
    fix_block: Option<&str>,
    state: &ReviewState,
) -> Result<String> {
    fit_summary_parts(marker, summary, &[], open, fix_block, "", state).map(|f| f.body)
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn suffix_with(fix_block: Option<&str>, meta: &str, blob: &str) -> String {
    // generated_part stops at the server-owned block, so keep the review
    // watermark ahead of it even when the server has appended a fix status.
    let mut suffix = format!("\n{meta}");
    if let Some(block) = fix_block {
        suffix.push('\n');
        suffix.push_str(block);
        suffix.push('\n');
    }
    suffix.push_str(blob);
    suffix
}

/// The plain JSON blob when it fits `budget`, else the gzip one when that fits.
fn encode_within(
    fix_block: Option<&str>,
    meta: &str,
    state: &ReviewState,
    budget: usize,
) -> Option<String> {
    let plain = suffix_with(fix_block, meta, &encode_state(state));
    if chars(&plain) <= budget {
        return Some(plain);
    }
    let gz = suffix_with(fix_block, meta, &encode_state_gzip(state)?);
    (chars(&gz) <= budget).then_some(gz)
}

fn is_active(f: &StateFinding) -> bool {
    matches!(f.status, FindingState::Open | FindingState::Uncertain)
}

/// Later reviews check it again, so it needs its full identity.
fn is_rechecked(f: &StateFinding) -> bool {
    is_active(f) || f.withdrawn.is_some()
}

/// Compact `state` (and, if necessary, drop `fix_block` or resolved
/// tombstones) until the suffix fits after `prefix_chars`. Active findings and
/// their identities are never removed: an unfittable state is an error.
fn fit_suffix(
    prefix_chars: usize,
    fix_block: Option<&str>,
    meta: &str,
    compact: &mut ReviewState,
) -> Result<String> {
    let budget = MAX_SUMMARY_COMMENT_CHARS.saturating_sub(prefix_chars);
    if let Some(s) = encode_within(fix_block, meta, compact, budget) {
        return Ok(s);
    }
    // Strip non-identity metadata on closed tombstones first so reopen tracking stays intact.
    for f in compact.findings.iter_mut().filter(|f| !is_rechecked(f)) {
        f.title.clear();
        f.category.clear();
        f.defect_key.clear();
    }
    if let Some(s) = encode_within(fix_block, meta, compact, budget) {
        return Ok(s);
    }
    // Strip display fields on the other findings; id, defect key (recheck
    // identity), status, location and posted flags stay.
    for f in &mut compact.findings {
        f.title.clear();
        f.category.clear();
    }
    if let Some(s) = encode_within(fix_block, meta, compact, budget) {
        return Ok(s);
    }
    // Drop fix_block if it alone pushes the suffix over GitHub's cap.
    if fix_block.is_some()
        && let Some(s) = encode_within(None, meta, compact, budget)
    {
        return Ok(s);
    }
    // Drop oldest resolved tombstones one by one, withdrawn findings last.
    let next = |s: &ReviewState| {
        let oldest = |keep: fn(&StateFinding) -> bool| s.findings.iter().position(|f| !keep(f));
        oldest(is_rechecked).or_else(|| oldest(is_active))
    };
    while let Some(idx) = next(compact) {
        compact.findings.remove(idx);
        if let Some(s) = encode_within(None, meta, compact, budget) {
            return Ok(s);
        }
    }
    anyhow::bail!(
        "review state for {} open findings does not fit GitHub's comment size limit; \
         the managed summary was not updated",
        compact.findings.len()
    )
}

/// Longest prefix of whole lines within `budget` characters that does not end
/// inside a fenced code block or an open `<details>` element.
fn safe_prefix(text: &str, budget: usize) -> &str {
    if chars(text) <= budget {
        return text;
    }
    let (mut best, mut end, mut used) = (0usize, 0usize, 0usize);
    let mut fence: Option<(u8, usize)> = None;
    let mut details = 0usize;
    for line in text.split_inclusive('\n') {
        used += chars(line);
        if used > budget || !line.ends_with('\n') {
            break;
        }
        end += line.len();
        let t = line.trim_end();
        let indent = t.len() - t.trim_start_matches(' ').len();
        let body = &t[indent..];
        let lead = body.bytes().next();
        let run = |ch: u8| body.bytes().take_while(|&b| b == ch).count();
        match fence {
            Some((ch, len)) => {
                if indent <= 3 && run(ch) >= len && body[run(ch)..].trim().is_empty() {
                    fence = None;
                }
            }
            None if indent <= 3 && matches!(lead, Some(b'`' | b'~')) && run(lead.unwrap()) >= 3 => {
                let ch = lead.unwrap();
                fence = Some((ch, run(ch)));
            }
            None => {
                details += body.matches("<details").count();
                details = details.saturating_sub(body.matches("</details>").count());
            }
        }
        if fence.is_none() && details == 0 {
            best = end;
        }
    }
    &text[..best]
}

fn render_details(blocks: &[&str]) -> String {
    if blocks.is_empty() {
        return String::new();
    }
    let mut s = String::from(REJECTED_HEADER);
    for block in blocks {
        s.push_str(block);
        s.push('\n');
    }
    s.push_str(DETAILS_END);
    s.push('\n');
    s
}

struct Fitted {
    body: String,
    /// The generated, reviewer-visible text (between marker and suffix).
    visible: String,
    /// Which `rejected` blocks made it into the comment.
    included: Vec<bool>,
}

fn fit_summary_parts(
    marker: &str,
    summary: &str,
    rejected: &[&str],
    open: &str,
    fix_block: Option<&str>,
    meta: &str,
    state: &ReviewState,
) -> Result<Fitted> {
    let prefix = format!("{marker}\n");
    let prefix_chars = chars(&prefix);
    let full_visible = format!("{summary}{}{open}", render_details(rejected));
    let room = MAX_SUMMARY_COMMENT_CHARS.saturating_sub(prefix_chars + chars(&full_visible));
    let mut compact = state.clone();
    // Lossless first, then progressively drop secondary prose; at each level
    // gzip is tried only when the plain blob does not fit.
    for level in 0..4 {
        for f in &mut compact.findings {
            match level {
                1 => f.evidence.clear(),
                2 => {
                    f.claim = crate::text::excerpt_bytes(&f.claim, 120);
                    f.trigger.clear();
                    f.impact.clear();
                    f.title = crate::text::excerpt_bytes(&f.title, 120);
                }
                3 => f.claim.clear(),
                _ => {}
            }
        }
        if let Some(suffix) = encode_within(fix_block, meta, &compact, room) {
            return Ok(Fitted {
                body: format!("{prefix}{full_visible}{suffix}"),
                visible: full_visible,
                included: vec![true; rejected.len()],
            });
        }
    }

    let suffix = fit_suffix(prefix_chars, fix_block, meta, &mut compact)?;
    let visible_budget = MAX_SUMMARY_COMMENT_CHARS.saturating_sub(prefix_chars + chars(&suffix));
    let note = "\n\n_[summary truncated to fit GitHub's comment size limit]_\n";
    let note_chars = chars(note);
    let append_note = visible_budget >= note_chars;
    let usable = if append_note {
        visible_budget - note_chars
    } else {
        visible_budget
    };

    // Reserve space for rejected-inline detail blocks before ordinary summary
    // prose and the open-findings index so 422 fallback details are not
    // silently clipped; a block that cannot fit is skipped, not a stop.
    let header_chars = chars(REJECTED_HEADER) + chars(DETAILS_END) + 1;
    let lead_reserve = if rejected.is_empty() {
        0
    } else {
        chars(summary).min(200).min(usable / 4)
    };
    let rej_cap = usable.saturating_sub(lead_reserve);
    let mut kept: Vec<&str> = Vec::new();
    let mut included = vec![false; rejected.len()];
    let mut rejected_chars = 0usize;
    for (i, block) in rejected.iter().enumerate() {
        let add = (if kept.is_empty() { header_chars } else { 0 }) + chars(block) + 1;
        if rejected_chars + add <= rej_cap {
            kept.push(block);
            included[i] = true;
            rejected_chars += add;
        }
    }
    let kept_rejected = render_details(&kept);
    let mut left = usable.saturating_sub(chars(&kept_rejected));
    let summary_kept = safe_prefix(summary, left);
    left = left.saturating_sub(chars(summary_kept));
    let open_kept = safe_prefix(open, left);
    let mut visible = format!("{summary_kept}{kept_rejected}{open_kept}");
    if append_note && visible != full_visible {
        visible.push_str(note);
    }
    Ok(Fitted {
        body: format!("{prefix}{visible}{suffix}"),
        visible,
        included,
    })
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
    fn fix_status_preserves_reopening_watermark() {
        let block = "<!-- revera:fix-status -->\nFix: ready\n<!-- /revera:fix-status -->";
        let meta = "<!-- revera-review-watermark:100 -->\n";
        let blob = super::encode_state(&Default::default());
        let body = super::suffix_with(Some(block), meta, &blob);
        assert_eq!(super::fix_status_block(&body), Some(block));
        assert_eq!(super::review_watermark(&body), Some(100));
        assert!(super::decode_state(&body).is_some());
    }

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
