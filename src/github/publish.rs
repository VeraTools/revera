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
pub fn decode_state(body: &str) -> Option<ReviewState> {
    let start = body.find(STATE_PREFIX)? + STATE_PREFIX.len();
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

    /// A comment is ours only when its author is exactly our identity.
    /// Missing author information is never evidence of ownership.
    pub fn owns(&self, c: &GhComment) -> bool {
        match (&c.author, &self.viewer) {
            (None, _) => false,
            (Some(a), Some(v)) => a == v,
            (Some(a), None) => a == &self.bot_login,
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
    // summary upsert failed before it could record them.
    let me = Identity::resolve(api, bot_login).await;
    // fail closed: without the durable record we cannot tell what is
    // already posted, and guessing "nothing" duplicates comments
    let already = posted_revera_ids(
        &api.list_review_comments(owner, repo, ev.number).await?,
        &me,
    );
    if !already.is_empty() {
        state.mark_posted(&already);
    }
    let mut posted_ids: Vec<String> = Vec::new();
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
                review_outcome = "ok:inline-rejected";
            }
            Err(err) if is_ambiguous(&err) && reconcile_review(api, ev, &me, &posted_ids).await => {
                tracing::warn!(
                    "inline review POST failed ambiguously ({err:#}) but its comments are on the PR"
                );
                review_outcome = "ok:reconciled";
                state.mark_posted(&posted_ids);
            }
            Err(err) => {
                report.timing.append_publish(
                    report.timing.total_ms,
                    review_start.elapsed().as_millis() as u64,
                    &format!("error:{}", crate::text::excerpt_bytes(&err.to_string(), 60)),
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

    // (3) upsert the managed summary comment
    let mut staged = state.clone();
    staged.mark_posted(&surfaced_ids(report));
    let mut body = format!("{summary_marker}\n{}", report.plan.summary_markdown);
    body.push_str(&open_section(&staged));
    let comments = api.list_issue_comments(owner, repo, ev.number).await?;
    let managed_comment = find_managed(&comments, summary_marker, state.summary_comment_id, &me);
    if let Some(block) = managed_comment.and_then(|c| fix_status_block(&c.body)) {
        body.push('\n');
        body.push_str(block);
        body.push('\n');
    }
    let managed = managed_comment.map(|c| c.id);
    // the state blob records which comment is ours so the next run can
    // find it even if someone copies the marker
    let comment = match managed {
        Some(id) => {
            staged.summary_comment_id = Some(id);
            body.push('\n');
            body.push_str(&encode_state(&staged.public_projection(publish_uncertain)));
            api.update_issue_comment(owner, repo, id, &body).await?
        }
        None => {
            body.push('\n');
            body.push_str(&encode_state(&staged.public_projection(publish_uncertain)));
            let created = match api
                .create_issue_comment(owner, repo, ev.number, &body)
                .await
            {
                Ok(c) => c,
                Err(err) if is_ambiguous(&err) => {
                    // the create may have landed: adopt our comment if it
                    // is there now, never post a second one blindly
                    let now = api.list_issue_comments(owner, repo, ev.number).await?;
                    match find_managed(&now, summary_marker, None, &me) {
                        Some(c) => c.clone(),
                        None => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            };
            {
                staged.summary_comment_id = Some(created.id);
                let mut b2 = format!("{summary_marker}\n{}", report.plan.summary_markdown);
                b2.push_str(&open_section(&staged));
                if let Some(block) = fix_status_block(&created.body) {
                    b2.push('\n');
                    b2.push_str(block);
                }
                b2.push('\n');
                b2.push_str(&encode_state(&staged.public_projection(publish_uncertain)));
                // best effort: the id is a convenience, ownership is also
                // checked by author
                if let Err(e) = api.update_issue_comment(owner, repo, created.id, &b2).await {
                    tracing::warn!("could not record summary comment id: {e:#}");
                }
            }
            created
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

/// After an ambiguous review POST: true when every comment we tried to post
/// is now present as one of our own review comments.
async fn reconcile_review(api: &GitHubApi, ev: &PrEvent, me: &Identity, ids: &[String]) -> bool {
    if ids.is_empty() {
        return false;
    }
    let (owner, repo) = ev.owner_repo();
    match api.list_review_comments(owner, repo, ev.number).await {
        Ok(c) => {
            let present = posted_revera_ids(&c, me);
            ids.iter().all(|id| present.contains(id))
        }
        Err(e) => {
            tracing::warn!("could not reconcile inline review: {e:#}");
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
