use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fmt;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct GitHubHttpError {
    pub status: u16,
    pub body: String,
}

impl GitHubHttpError {
    /// A 422 caused by inline comment placement (line/path/hunk not in the
    /// diff), as opposed to any other validation failure.
    pub fn is_placement_rejection(&self) -> bool {
        if self.status != 422 {
            return false;
        }
        let b = self.body.to_lowercase();
        [
            "part of the diff",
            "could not be resolved",
            "pull_request_review_thread",
            "start_line",
            "same hunk",
            "position",
        ]
        .iter()
        .any(|k| b.contains(k))
    }

    fn is_transient(&self) -> bool {
        if self.status == 429 || self.status >= 500 {
            return true;
        }
        if self.status == 403 {
            let lower = self.body.to_ascii_lowercase();
            return lower.contains("rate limit") || lower.contains("abuse detection");
        }
        false
    }
}

impl fmt::Display for GitHubHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GitHub HTTP {}: {}",
            self.status,
            crate::redact::text(&excerpt(&self.body))
        )
    }
}

impl std::error::Error for GitHubHttpError {}

#[derive(Debug, Clone, Default)]
pub struct GhComment {
    pub id: u64,
    pub body: String,
    /// Author login when the API reported one.
    pub author: Option<String>,
    pub author_is_bot: bool,
    /// Commit SHA for inline review comments when reported by GitHub.
    pub commit_id: Option<String>,
    /// Original commit SHA where an inline review comment was first created.
    pub original_commit_id: Option<String>,
}

/// Comment payload for `create_review`: a RIGHT-side inline comment.
#[derive(Debug, Clone)]
pub struct ReviewComment {
    pub path: String,
    pub line: u32,
    /// Set when the comment spans a range (end_line > line).
    pub end_line: Option<u32>,
    pub body: String,
}

/// Retry policy for idempotent requests (GET/PATCH). POSTs are never
/// replayed: an ambiguous create is reconciled by the caller instead.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub attempts: u32,
    pub deadline: Duration,
    pub max_wait: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            deadline: Duration::from_secs(60),
            max_wait: Duration::from_secs(20),
        }
    }
}

pub struct GitHubApi {
    pub base: String,
    token: String,
    http: reqwest::Client,
    pub retry: RetryPolicy,
    /// Answer of `/user`, kept so that publication after a review cannot fail
    /// on a question already answered before it.
    viewer: tokio::sync::OnceCell<Option<String>>,
}

fn excerpt(s: &str) -> String {
    s.chars().take(300).collect()
}

/// Upper bound on pages walked by list endpoints (100 items per page).
const MAX_PAGES: u32 = 50;

fn parse_comment(c: &Value, what: &str) -> Result<GhComment> {
    let id = c["id"]
        .as_u64()
        .filter(|&id| id > 0)
        .with_context(|| format!("malformed GitHub {what}: missing id"))?;
    Ok(GhComment {
        id,
        body: c["body"].as_str().unwrap_or("").to_string(),
        author: c["user"]["login"].as_str().map(str::to_string),
        author_is_bot: c["user"]["type"].as_str() == Some("Bot"),
        commit_id: c["commit_id"].as_str().map(str::to_string),
        original_commit_id: c["original_commit_id"].as_str().map(str::to_string),
    })
}

/// Upper bound on a single GitHub API response body (16 MiB).
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    if let Some(raw) = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
    {
        let raw = raw.trim();
        if let Ok(secs) = raw.parse::<u64>() {
            return Some(Duration::from_secs(secs));
        }
        if let Some(dt) = crate::timeutil::parse_rfc2822(raw) {
            let now = crate::timeutil::now_unix();
            let diff = dt.unix_timestamp().saturating_sub(now).max(0) as u64;
            return Some(Duration::from_secs(diff));
        }
    }
    if resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        == Some("0")
        && let Some(reset) = resp
            .headers()
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<i64>().ok())
    {
        let now = crate::timeutil::now_unix();
        return Some(Duration::from_secs(reset.saturating_sub(now).max(1) as u64));
    }
    None
}

fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let raw = headers.get("link")?.to_str().ok()?;
    for part in raw.split(',') {
        let mut pieces = part.split(';');
        let Some(url_part) = pieces.next().map(str::trim) else {
            continue;
        };
        let is_next = pieces.any(|p| p.trim() == r#"rel="next""# || p.trim() == "rel=next");
        if is_next && let Some(inner) = url_part.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
        {
            return Some(inner.to_string());
        }
    }
    None
}

async fn read_body_bounded(mut resp: reqwest::Response) -> Result<String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .context("github response body read failed")?
    {
        if bytes.len() + chunk.len() > MAX_BODY_BYTES {
            bail!("GitHub response exceeds {MAX_BODY_BYTES} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

impl GitHubApi {
    /// `base` defaults to https://api.github.com; `GITHUB_API_URL` overrides.
    pub fn new(token: &str) -> Self {
        let base = std::env::var("GITHUB_API_URL")
            .unwrap_or_else(|_| "https://api.github.com".into())
            .trim_end_matches('/')
            .to_string();
        let http = crate::tls::with_bundled_roots(reqwest::Client::builder())
            .user_agent("revera")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .expect("build GitHub HTTP client");
        crate::redact::register(token);
        Self {
            base,
            token: token.to_string(),
            http,
            retry: RetryPolicy::default(),
            viewer: Default::default(),
        }
    }

    /// Constructor for tests/custom endpoints.
    pub fn with_base(base: &str, token: &str) -> Self {
        let mut a = Self::new(token);
        a.base = base.trim_end_matches('/').to_string();
        a
    }

    /// Constructor for short-lived installation tokens so they are registered as
    /// expiring secrets rather than accumulating in the permanent redaction set.
    pub fn with_base_expiring(base: &str, token: &str, lifetime: Duration) -> Self {
        let http = crate::tls::with_bundled_roots(reqwest::Client::builder())
            .user_agent("revera")
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        crate::redact::register_expiring(token, lifetime);
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http,
            retry: RetryPolicy::default(),
            viewer: Default::default(),
        }
    }

    /// Send once and parse a JSON body. Non-JSON success bodies are errors:
    /// a malformed acknowledgement must never read as success.
    async fn send_once(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<(Value, Option<Duration>, Option<String>)> {
        let resp = req
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
            .context("github request failed")?;
        let status = resp.status().as_u16();
        let wait = retry_after(&resp);
        let next = next_link(resp.headers());
        if !(200..300).contains(&status) {
            let text = match read_body_bounded(resp).await {
                Ok(t) => t,
                Err(err) => format!("<error body unreadable: {err}>"),
            };
            let transient_403 = status == 403 && wait.is_some();
            let err = GitHubHttpError { status, body: text };
            // GitHub requires at least a minute for a secondary limit without
            // a retry hint. A shorter retry budget must return the error.
            let wait = wait.or_else(|| {
                (matches!(status, 403 | 429) && err.is_transient())
                    .then_some(Duration::from_secs(60))
            });
            return Err(err.into_anyhow_with_wait(wait, transient_403));
        }
        let text = read_body_bounded(resp).await?;
        let v = serde_json::from_str(&text)
            .with_context(|| format!("malformed GitHub response (HTTP {status}): not JSON"))?;
        Ok((v, wait, next))
    }

    /// Idempotent request with bounded retries on 429/403-rate-limit/5xx/transport
    /// errors, honouring `Retry-After` without retrying prematurely when the
    /// requested delay exceeds `max_wait` or the remaining deadline.
    async fn send_idempotent_with_link(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<(Value, Option<String>)> {
        let start = Instant::now();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let this = req
                .try_clone()
                .context("github request cannot be retried")?;
            let err = match self.send_once(this).await {
                Ok((v, _, next)) => return Ok((v, next)),
                Err(e) => e,
            };
            let (transient, hint) = match err.downcast_ref::<RetryableHttp>() {
                Some(r) => (r.inner.is_transient() || r.rate_limited, r.wait),
                None => (
                    err.downcast_ref::<reqwest::Error>().is_some() || is_transport(&err),
                    None,
                ),
            };
            let backoff = match hint {
                Some(h) if h > self.retry.max_wait => {
                    return Err(unwrap_retryable(err));
                }
                Some(h) => h,
                None => Duration::from_millis(500 * 2u64.pow(attempt - 1)).min(self.retry.max_wait),
            };
            if !transient
                || attempt >= self.retry.attempts
                || start.elapsed() + backoff > self.retry.deadline
            {
                return Err(unwrap_retryable(err));
            }
            tracing::warn!(
                "github request failed ({}); retrying in {backoff:?}",
                crate::redact::diagnostic(&format!("{err:#}"))
            );
            tokio::time::sleep(backoff).await;
        }
    }

    async fn send_idempotent(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        self.send_idempotent_with_link(req).await.map(|(v, _)| v)
    }

    async fn send_post(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        self.send_once(req)
            .await
            .map(|(v, _, _)| v)
            .map_err(unwrap_retryable)
    }

    /// Current head sha of a pull request.
    pub async fn get_pull(&self, owner: &str, repo: &str, n: u64) -> Result<String> {
        let v = self.pull(owner, repo, n).await?;
        v["head"]["sha"]
            .as_str()
            .filter(|s| crate::git::is_oid(s))
            .map(|s| s.to_string())
            .context("malformed GitHub pull payload: missing head.sha")
    }

    async fn pull(&self, owner: &str, repo: &str, n: u64) -> Result<Value> {
        self.send_idempotent(
            self.http
                .get(format!("{}/repos/{owner}/{repo}/pulls/{n}", self.base)),
        )
        .await
    }

    /// Publication identity includes the base branch name, not its drifting SHA.
    pub async fn get_pull_target(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
    ) -> Result<(String, String)> {
        let v = self.pull(owner, repo, n).await?;
        if v["state"].as_str() == Some("closed") || v["merged"].as_bool() == Some(true) {
            bail!("pull request #{n} is already closed or merged");
        }
        let head = v["head"]["sha"]
            .as_str()
            .filter(|s| crate::git::is_oid(s))
            .context("malformed GitHub pull payload: missing head.sha")?;
        let base = v["base"]["ref"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("malformed GitHub pull payload: missing base.ref")?;
        Ok((head.into(), base.into()))
    }

    /// Git Data API helpers for the approved fix controller. Creates are never
    /// automatically replayed. Ref updates are deliberately single-attempt:
    /// the caller must recheck freshness before retrying a publication.
    pub async fn git_get_commit(&self, owner: &str, repo: &str, sha: &str) -> Result<Value> {
        self.send_idempotent(self.http.get(format!(
            "{}/repos/{owner}/{repo}/git/commits/{sha}",
            self.base
        )))
        .await
    }

    pub async fn git_create_blob(&self, owner: &str, repo: &str, content: &str) -> Result<Value> {
        self.send_post(
            self.http
                .post(format!("{}/repos/{owner}/{repo}/git/blobs", self.base))
                .json(&json!({"content":content,"encoding":"utf-8"})),
        )
        .await
    }

    pub async fn git_create_tree(
        &self,
        owner: &str,
        repo: &str,
        base_tree: &str,
        entries: &[Value],
    ) -> Result<Value> {
        self.send_post(
            self.http
                .post(format!("{}/repos/{owner}/{repo}/git/trees", self.base))
                .json(&json!({"base_tree":base_tree,"tree":entries})),
        )
        .await
    }

    pub async fn git_create_commit(
        &self,
        owner: &str,
        repo: &str,
        parent: &str,
        tree: &str,
        message: &str,
    ) -> Result<Value> {
        self.send_post(
            self.http
                .post(format!("{}/repos/{owner}/{repo}/git/commits", self.base))
                .json(
                    &json!({"message":crate::redact::text(message),"tree":tree,"parents":[parent]}),
                ),
        )
        .await
    }

    pub async fn git_get_ref(&self, owner: &str, repo: &str, branch: &str) -> Result<Value> {
        self.send_idempotent(self.http.get(format!(
            "{}/repos/{owner}/{repo}/git/ref/heads/{branch}",
            self.base
        )))
        .await
    }

    pub async fn git_create_ref(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        sha: &str,
    ) -> Result<Value> {
        self.send_post(
            self.http
                .post(format!("{}/repos/{owner}/{repo}/git/refs", self.base))
                .json(&json!({"ref":format!("refs/heads/{branch}"),"sha":sha})),
        )
        .await
    }

    pub async fn git_fast_forward_ref(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        sha: &str,
    ) -> Result<Value> {
        self.send_post(
            self.http
                .patch(format!(
                    "{}/repos/{owner}/{repo}/git/refs/heads/{branch}",
                    self.base
                ))
                .json(&json!({"sha":sha,"force":false})),
        )
        .await
    }

    pub async fn create_draft_pull(
        &self,
        owner: &str,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<Value> {
        self.send_post(self.http.post(format!("{}/repos/{owner}/{repo}/pulls", self.base)).json(&json!({"head":head,"base":base,"title":crate::redact::text(title),"body":crate::redact::text(body),"draft":true}))).await
    }

    async fn list_comments(&self, url: String, what: &str) -> Result<Vec<GhComment>> {
        let mut out = Vec::new();
        let mut next_url = format!("{url}?per_page=100&page=1");
        let base_origin = url::Url::parse(&self.base).ok().map(|u| {
            (
                u.scheme().to_string(),
                u.host_str().map(str::to_string),
                u.port_or_known_default(),
            )
        });
        for page in 1..=MAX_PAGES {
            let (v, link_next) = self
                .send_idempotent_with_link(self.http.get(&next_url))
                .await?;
            let arr = v
                .as_array()
                .with_context(|| format!("malformed GitHub {what} list: not an array"))?;
            for c in arr {
                out.push(parse_comment(c, what)?);
            }
            if let Some(next) = link_next {
                // Resolve relative Link references against the current request URL,
                // then enforce that pagination stays within the configured API origin.
                let resolved = url::Url::parse(&next_url)
                    .ok()
                    .and_then(|cur| cur.join(&next).ok());
                let same_origin = resolved.as_ref().is_some_and(|u| {
                    base_origin.as_ref().is_some_and(|(s, h, p)| {
                        u.scheme() == s
                            && u.host_str().map(str::to_string) == *h
                            && u.port_or_known_default() == *p
                    })
                });
                let Some(resolved) = resolved.filter(|_| same_origin) else {
                    bail!("GitHub {what} pagination link points outside configured API origin");
                };
                next_url = resolved.into();
                continue;
            }
            if arr.len() < 100 {
                return Ok(out);
            }
            if page < MAX_PAGES {
                next_url = format!("{url}?per_page=100&page={}", page + 1);
            } else {
                bail!("GitHub {what} list exceeds {MAX_PAGES} pages");
            }
        }
        bail!("GitHub {what} list exceeds {MAX_PAGES} pages");
    }

    /// All issue comments on the PR (paginated, per_page=100).
    pub async fn list_issue_comments(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
    ) -> Result<Vec<GhComment>> {
        self.list_comments(
            format!(
                "{}/repos/{}/{}/issues/{}/comments",
                self.base, owner, repo, n
            ),
            "issue comment",
        )
        .await
    }

    /// All inline review comments on the PR (paginated), with authors.
    pub async fn list_review_comments(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
    ) -> Result<Vec<GhComment>> {
        self.list_comments(
            format!(
                "{}/repos/{}/{}/pulls/{}/comments",
                self.base, owner, repo, n
            ),
            "review comment",
        )
        .await
    }

    /// Login of the authenticated identity; `None` when the token cannot
    /// answer `/user`, as for an installation token (GitHub Actions or an App).
    /// Any other failure is an error: not knowing who we are is not the same
    /// as being the bot, and our own earlier comments would look like someone
    /// else's.
    pub async fn viewer_login(&self) -> Result<Option<String>> {
        // installation tokens never name a user, so an outage of `/user`
        // must not stop them
        if self.token.starts_with("ghs_") {
            return Ok(None);
        }
        let login = self
            .viewer
            .get_or_try_init(|| async {
                match self
                    .send_idempotent(self.http.get(format!("{}/user", self.base)))
                    .await
                {
                    Ok(v) => v["login"]
                        .as_str()
                        .map(|login| Some(login.to_string()))
                        .context("GET /user returned no login"),
                    Err(err)
                        if err.downcast_ref::<GitHubHttpError>().is_some_and(|e| {
                            matches!(e.status, 401 | 403 | 404) && !e.is_transient()
                        }) =>
                    {
                        Ok(None)
                    }
                    Err(err) => Err(err.context("GET /user failed")),
                }
            })
            .await?;
        Ok(login.clone())
    }

    pub async fn create_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
        body: &str,
    ) -> Result<GhComment> {
        let body = crate::redact::text(body);
        let v = self
            .send_post(
                self.http
                    .post(format!(
                        "{}/repos/{}/{}/issues/{}/comments",
                        self.base, owner, repo, n
                    ))
                    .json(&json!({"body": body})),
            )
            .await?;
        let c = parse_comment(&v, "created comment")?;
        Ok(GhComment {
            body: body.into_owned(),
            ..c
        })
    }

    pub async fn update_issue_comment(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
        body: &str,
    ) -> Result<GhComment> {
        self.update_comment(owner, repo, "issues", comment_id, body)
            .await
    }

    /// Edit an inline review comment. Needs only pull request write access.
    pub async fn update_review_comment(
        &self,
        owner: &str,
        repo: &str,
        comment_id: u64,
        body: &str,
    ) -> Result<GhComment> {
        self.update_comment(owner, repo, "pulls", comment_id, body)
            .await
    }

    async fn update_comment(
        &self,
        owner: &str,
        repo: &str,
        kind: &str,
        comment_id: u64,
        body: &str,
    ) -> Result<GhComment> {
        let body = crate::redact::text(body);
        let v = self
            .send_idempotent(
                self.http
                    .patch(format!(
                        "{}/repos/{}/{}/{}/comments/{}",
                        self.base, owner, repo, kind, comment_id
                    ))
                    .json(&json!({"body": body})),
            )
            .await?;
        let c = parse_comment(&v, "updated comment")?;
        if c.id != comment_id {
            bail!(
                "malformed GitHub response: updated comment {} but asked for {comment_id}",
                c.id
            );
        }
        Ok(GhComment {
            body: body.into_owned(),
            ..c
        })
    }

    /// Create a "COMMENT" pull request review with inline comments.
    /// Returns the review id.
    pub async fn create_review(
        &self,
        owner: &str,
        repo: &str,
        n: u64,
        commit_id: &str,
        body: &str,
        comments: &[ReviewComment],
    ) -> Result<u64> {
        let comments: Vec<Value> = comments
            .iter()
            .map(|c| {
                let mut v = json!({
                    "path": c.path,
                    "line": c.line.max(1),
                    "side": "RIGHT",
                    "body": crate::redact::text(&c.body),
                });
                if let Some(end) = c.end_line
                    && end > c.line.max(1)
                {
                    v["line"] = json!(end);
                    v["start_line"] = json!(c.line.max(1));
                    v["start_side"] = json!("RIGHT");
                }
                v
            })
            .collect();
        let v = self
            .send_post(
                self.http
                    .post(format!(
                        "{}/repos/{}/{}/pulls/{}/reviews",
                        self.base, owner, repo, n
                    ))
                    .json(&json!({
                        "commit_id": commit_id,
                        "event": "COMMENT",
                        "body": crate::redact::text(body),
                        "comments": comments,
                    })),
            )
            .await?;
        v["id"]
            .as_u64()
            .filter(|&id| id > 0)
            .context("malformed GitHub review response: missing id")
    }
}

/// Internal carrier for an HTTP error plus its `Retry-After` hint.
#[derive(Debug)]
struct RetryableHttp {
    inner: GitHubHttpError,
    wait: Option<Duration>,
    rate_limited: bool,
}

impl fmt::Display for RetryableHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl std::error::Error for RetryableHttp {}

impl GitHubHttpError {
    fn into_anyhow_with_wait(self, wait: Option<Duration>, rate_limited: bool) -> anyhow::Error {
        RetryableHttp {
            inner: self,
            wait,
            rate_limited,
        }
        .into()
    }
}

/// Callers downcast to [`GitHubHttpError`]; strip the retry carrier.
fn unwrap_retryable(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<RetryableHttp>() {
        Ok(r) => r.inner.into(),
        Err(e) => e,
    }
}

fn is_transport(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<reqwest::Error>().is_some())
}

/// Whether a failed POST may have been applied server-side (transport
/// failure or 5xx): the caller must reconcile before retrying.
pub fn is_ambiguous(e: &anyhow::Error) -> bool {
    match e.downcast_ref::<GitHubHttpError>() {
        Some(h) => h.status >= 500,
        None => is_transport(e),
    }
}
