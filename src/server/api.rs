use super::{
    Server, app, auth,
    dashboard::{self, Dashboard, JobSummary, Mode, Preferences, Trigger},
    events::{Job, Kind, Repo},
    runner,
};
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{any, get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};

pub struct Error(pub(super) StatusCode, pub(super) String);
impl<E: Into<anyhow::Error>> From<E> for Error {
    fn from(error: E) -> Self {
        let error = error.into();
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            crate::redact::diagnostic(&format!("{error:#}")),
        )
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(json!({"error": crate::redact::diagnostic(&self.1)})),
        )
            .into_response()
    }
}
type ApiResult = std::result::Result<Json<Value>, Error>;
fn output(mut value: Value) -> Json<Value> {
    crate::redact::json(&mut value);
    Json(value)
}
fn invalid(error: anyhow::Error) -> Error {
    Error(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
}
fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, "not found".into())
}

pub fn router(server: Arc<Server>) -> Router<Arc<Server>> {
    Router::new()
        .route("/api/session", get(session))
        .route("/api/setup/manifest", get(manifest))
        .route("/api/logout", post(auth::logout))
        .route("/api/overview", get(overview))
        .route("/api/jobs", get(jobs))
        .route("/api/pulls", get(super::pulls::inbox))
        .route("/api/jobs/{id}", get(job))
        .route("/api/jobs/{id}/instructions.md", get(instructions))
        .route("/api/jobs/{id}/log", get(log))
        .route("/api/jobs/{id}/rerun", post(rerun))
        .route("/api/jobs/{id}/cancel", post(cancel))
        .route("/api/repos", get(repos).patch(bulk_repo_settings))
        // Connected accounts (separate from repository preferences).
        .route("/api/installations", get(installations))
        .route(
            "/api/installations/reconcile",
            post(reconcile_installations),
        )
        .route(
            "/api/owners/{login}",
            put(approve_owner).delete(revoke_owner),
        )
        .route(
            "/api/repos/{owner}/{repo}",
            axum::routing::patch(repo_settings),
        )
        .route("/api/repos/{owner}/{repo}/index", post(index))
        .route("/api/repos/{owner}/{repo}/pulls", get(pulls))
        .route(
            "/api/repos/{owner}/{repo}/pulls/{number}",
            get(super::pulls::detail),
        )
        .route(
            "/api/repos/{owner}/{repo}/pulls/{number}/review",
            post(review),
        )
        .route("/api/settings", get(settings))
        .route("/api/settings/config", put(config))
        .route(
            "/api/settings/server",
            get(get_server_settings).put(server_settings),
        )
        .route("/api/secrets/{name}", put(secret).delete(delete_secret))
        .route("/api/settings/test", post(test))
        .route("/api/settings/models", post(models))
        .route("/api/model-presets", get(model_presets))
        .merge(super::external::router())
        .merge(super::fixes::router())
        .merge(super::guidance::router())
        .merge(super::playbook::router())
        .route("/api/events", get(events))
        .route("/api", any(|| async { StatusCode::NOT_FOUND }))
        .route("/api/{*path}", any(|| async { StatusCode::NOT_FOUND }))
        .route_layer(middleware::from_fn_with_state(server, auth::guard))
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct StageKey {
    app_present: bool,
    admins_empty: bool,
    installations: usize,
    health_generation: u64,
    health_ok_mask: u8,
    reviewed: bool,
    secrets_len: usize,
    config_hash: Option<[u8; 32]>,
}

async fn stage(server: &Server) -> &'static str {
    let app_present = server.setup.lock().await.app.is_some();
    if !app_present {
        return "create_app";
    }
    // Read once, off the dashboard lock: the hash keys the cache and the same
    // bytes feed `compute_stage` on a miss.
    let yaml = tokio::fs::read(&server.config)
        .await
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let config_hash = yaml
        .as_deref()
        .map(|yaml| Sha256::digest(yaml.as_bytes()).into());
    let key = {
        let dashboard = server.dashboard.lock().await;
        if dashboard.preferences.admins.is_empty() {
            return "sign_in";
        }
        if dashboard.installations == 0 {
            return "install";
        }
        let mut mask = 0u8;
        for (bit, role) in ["investigator", "validator", "embedding"]
            .into_iter()
            .enumerate()
        {
            if dashboard
                .health
                .get(role)
                .is_some_and(|h| h["ok"].as_bool() == Some(true))
            {
                mask |= 1 << bit;
            }
        }
        StageKey {
            app_present,
            admins_empty: false,
            installations: dashboard.installations,
            health_generation: dashboard.health_generation,
            health_ok_mask: mask,
            reviewed: record_reviewed(&dashboard, &server.settings.data_dir),
            secrets_len: dashboard.secrets.len(),
            config_hash,
        }
    };
    if let Some((cached_key, cached_stage)) = server.stage_cache.lock().await.as_ref()
        && *cached_key == key
    {
        return cached_stage;
    }
    let computed = compute_stage(server, yaml.as_deref()).await;
    *server.stage_cache.lock().await = Some((key, computed));
    computed
}

/// Present in the data directory once this server has completed a review.
const REVIEWED_MARKER: &str = "setup-complete";

/// A server that has finished a review is past setup. Connection tests go stale
/// on every config or key edit and fail while a provider is down or out of
/// quota; neither may lock an administrator out of the dashboard.
fn has_reviewed(dashboard: &super::dashboard::Dashboard) -> bool {
    dashboard
        .jobs
        .values()
        .any(|job| job.kind == "review" && job.status == "complete")
}

/// Whether this server ever completed a review. Job history is pruned, so the
/// answer is kept in the data directory. A failed write is retried while the
/// history still has a completed review.
pub(super) fn record_reviewed(
    dashboard: &super::dashboard::Dashboard,
    data_dir: &std::path::Path,
) -> bool {
    if data_dir.join(REVIEWED_MARKER).exists() {
        return true;
    }
    if !has_reviewed(dashboard) {
        return false;
    }
    if let Err(error) = crate::fsutil::write_atomic_in(data_dir, REVIEWED_MARKER, b"") {
        tracing::warn!("could not record completed setup: {error:#}");
    }
    true
}

async fn compute_stage(server: &Server, yaml: Option<&str>) -> &'static str {
    let Some(yaml) = yaml else {
        return "configure";
    };
    let mut dashboard = server.dashboard.lock().await;
    if dashboard
        .sync_health(&server.settings.data_dir, Some(yaml), &server.session_key)
        .is_err()
    {
        return "configure";
    }
    let Ok(config) = dashboard.validate(yaml) else {
        return "configure";
    };
    let roles = required_roles(&config);
    if config.vera.enabled {
        let embedding = (config.vera.backend == crate::config::VeraBackend::Api)
            .then_some(config.vera.embedding.as_ref())
            .flatten();
        if embedding
            .into_iter()
            .chain(config.vera.reranker.as_ref())
            .any(|endpoint| {
                dashboard
                    .env(&endpoint.api_key_env)
                    .is_none_or(|key| key.trim().is_empty())
            })
        {
            return "configure";
        }
    }
    if record_reviewed(&dashboard, &server.settings.data_dir) {
        return "done";
    }
    if roles.iter().any(|role| {
        dashboard
            .health
            .get(*role)
            .is_none_or(|health| health["ok"].as_bool() != Some(true))
    }) {
        return "configure";
    }
    "done"
}

async fn session(State(server): State<Arc<Server>>, headers: HeaderMap) -> Json<Value> {
    let session = auth::session(&server, &headers).await;
    let mut value = json!({"authenticated": session.is_some(), "setup": {
        "stage": stage(&server).await, "public_url": server.settings.public_url,
        "authorized": auth::bootstrap(&server, &headers)
    }});
    if let Some(session) = session {
        value["user"] = json!(session.user);
        value["csrf"] = json!(session.csrf);
        value["version"] = json!(env!("CARGO_PKG_VERSION"));
        if let Some(app) = server.setup.lock().await.app.as_ref() {
            value["app_name"] = json!(if app.name.is_empty() {
                &app.slug
            } else {
                &app.name
            });
            value["app_slug"] = json!(app.slug);
        }
    }
    output(value)
}

#[derive(Default, Deserialize)]
struct ManifestQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    org: String,
    #[serde(default)]
    public: bool,
    #[serde(default)]
    publish_fixes: bool,
}
async fn manifest(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(query): Query<ManifestQuery>,
) -> ApiResult {
    let setup = server.setup.lock().await;
    if setup.app.is_some() {
        return Err(missing());
    }
    let token = setup.token.as_deref().ok_or_else(missing)?;
    if !app::token_matches(token, &query.token) && !auth::bootstrap(&server, &headers) {
        return Err(Error(
            StatusCode::UNAUTHORIZED,
            "setup token required".into(),
        ));
    }
    let name = if query.name.is_empty() {
        let url = url::Url::parse(&server.settings.public_url).unwrap();
        let label = url
            .host_str()
            .unwrap()
            .split('.')
            .find(|s| !matches!(*s, "revera" | "www"))
            .unwrap_or("app");
        format!("revera-{label}")
            .chars()
            .take(34)
            .collect::<String>()
    } else {
        query.name
    };
    if name.trim().is_empty() || name.chars().count() > 34 {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "app name must be 1–34 characters".into(),
        ));
    }
    let mut url = url::Url::parse("https://github.com").unwrap();
    {
        let mut path = url.path_segments_mut().unwrap();
        if !query.org.is_empty() {
            path.push("organizations").push(&query.org);
        }
        path.push("settings").push("apps").push("new");
    }
    let state_param = auth::setup_nonce(&server, &headers).unwrap_or_else(|| token.to_owned());
    url.query_pairs_mut().append_pair("state", &state_param);
    Ok(output(json!({"post_url": url.as_str(),
        "manifest": app::manifest(&server.settings.public_url, &name, query.public, query.publish_fixes)})))
}

// Connected-account endpoints. All routes use the existing admin + CSRF guard.
async fn installations(State(server): State<Arc<Server>>) -> ApiResult {
    let _guard = server.reconcile_lock.lock().await;
    let app = server.setup.lock().await.app.clone().ok_or_else(missing)?;
    Ok(output(json!(
        super::reconcile::discover(&server, &app).await?
    )))
}

async fn reconcile_installations(State(server): State<Arc<Server>>) -> ApiResult {
    super::reconcile::once(&server).await?;
    Ok(output(json!(*server.installations.lock().await)))
}

async fn change_owner(server: &Server, login: String, approve: bool) -> ApiResult {
    if login.is_empty()
        || !login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(invalid(anyhow::anyhow!("invalid GitHub account login")));
    }
    let _guard = server.reconcile_lock.lock().await;
    let app = server.setup.lock().await.app.clone().ok_or_else(missing)?;
    // Approval must refer to a real installation, not caller-supplied identity.
    // Revocation remains available during a GitHub outage using pinned identity.
    let discovered = super::reconcile::discover(server, &app).await;
    let accounts = match discovered {
        Ok(accounts) => accounts,
        Err(error) if approve => return Err(error.into()),
        Err(_) => server.installations.lock().await.clone(),
    };
    let account = accounts
        .installations
        .iter()
        .find(|i| i.account.login.eq_ignore_ascii_case(&login));
    if approve && account.is_none_or(|i| i.id.is_none()) {
        return Err(missing());
    }
    let id = account.and_then(|i| i.account.id);
    {
        let mut dashboard = server.dashboard.lock().await;
        let mut preferences = dashboard.preferences.clone();
        let id = id.or_else(|| {
            preferences
                .owner_accounts
                .get(&login.to_ascii_lowercase())
                .copied()
        });
        if approve {
            preferences.approve_owner(&login, id);
        } else {
            preferences.revoke_owner(&login, id);
        }
        dashboard::write_preferences(&server.settings.data_dir, &preferences)?;
        dashboard.preferences = preferences;
    }
    if !approve {
        super::reconcile::evict_unapproved(server, &app).await?;
    }
    // Policy is already durable and revocation already applied even if GitHub
    // fails. Report that separately so a retry never silently re-authorizes it.
    let warning = super::reconcile::once_locked(server)
        .await
        .err()
        .map(|error| {
            crate::redact::diagnostic(&format!("Owner policy saved; refresh failed: {error:#}"))
        });
    Ok(output(json!({"ok": true, "warning": warning})))
}

async fn approve_owner(State(server): State<Arc<Server>>, Path(login): Path<String>) -> ApiResult {
    change_owner(&server, login, true).await
}
async fn revoke_owner(State(server): State<Arc<Server>>, Path(login): Path<String>) -> ApiResult {
    change_owner(&server, login, false).await
}

fn ordered(dashboard: &Dashboard) -> Vec<JobSummary> {
    let mut jobs: Vec<_> = dashboard.jobs.values().cloned().collect();
    jobs.sort_by(|a, b| b.queued_at.cmp(&a.queued_at).then(b.id.cmp(&a.id)));
    jobs
}

fn history_window(jobs: &[JobSummary], cutoff: crate::timeutil::OffsetDateTime) -> Value {
    let window: Vec<_> = jobs
        .iter()
        .filter(|job| {
            crate::timeutil::parse_rfc3339(&job.queued_at).is_some_and(|queued| queued >= cutoff)
        })
        .collect();
    let reviews: Vec<_> = window.iter().filter(|job| job.kind == "review").collect();
    let mut durations: Vec<_> = reviews
        .iter()
        .filter(|job| matches!(job.status.as_str(), "complete" | "partial" | "failed"))
        .filter_map(|job| job.duration_ms)
        .collect();
    durations.sort_unstable();
    let median = if durations.is_empty() {
        None
    } else {
        let middle = durations.len() / 2;
        Some(if durations.len() % 2 == 0 {
            (durations[middle - 1] as f64 + durations[middle] as f64) / 2.0
        } else {
            durations[middle] as f64
        })
    };
    let tokens = |key: &str| {
        window
            .iter()
            .filter_map(|job| job.tokens.as_ref())
            .map(|tokens| tokens[key].as_u64().unwrap_or(0))
            .sum::<u64>()
    };
    let prompt = tokens("prompt");
    json!({
        "reviews": reviews.len(),
        "failed": reviews.iter().filter(|job| job.status == "failed").count(),
        "findings": reviews.iter().map(|job| job.findings.total).sum::<u64>(),
        "severity": {
            "high": reviews.iter().map(|job| job.findings.high).sum::<u64>(),
            "medium": reviews.iter().map(|job| job.findings.medium).sum::<u64>(),
            "low": reviews.iter().map(|job| job.findings.low).sum::<u64>()
        },
        "tokens": prompt + tokens("completion"),
        "prompt_tokens": prompt,
        "cached_tokens": tokens("cached"),
        "median_duration_ms": median
    })
}

async fn overview(State(server): State<Arc<Server>>) -> ApiResult {
    let app = server.setup.lock().await.app.clone().ok_or_else(missing)?;
    let registration = server
        .api
        .request(
            reqwest::Method::GET,
            "/app",
            &server.api.jwt_for(&app)?,
            None,
        )
        .await
        .ok();
    let issue_comment = registration
        .as_ref()
        .and_then(|value| value["events"].as_array())
        .map(|events| events.iter().any(|event| event == "issue_comment"));
    let settings_url = if registration
        .as_ref()
        .is_some_and(|v| v["owner"]["type"] == "Organization")
    {
        format!(
            "https://github.com/organizations/{}/settings/apps/{}/permissions",
            app.owner, app.slug
        )
    } else {
        format!("https://github.com/settings/apps/{}/permissions", app.slug)
    };
    let mut dashboard = server.dashboard.lock().await;
    let jobs = ordered(&dashboard);
    let yaml = server.config_yaml()?;
    dashboard.sync_health(
        &server.settings.data_dir,
        yaml.as_deref(),
        &server.session_key,
    )?;
    let config = yaml.and_then(|yaml| dashboard.parse_active(&yaml).ok());
    let models: Vec<_> = config
        .as_ref()
        .into_iter()
        .flat_map(|cfg| {
            [
                ("investigator", &cfg.models.investigator),
                ("validator", cfg.effective_validator()),
            ]
        })
        .map(|(role, route)| {
            dashboard
                .health
                .get(role)
                .cloned()
                .unwrap_or_else(|| json!({"role": role, "model": route.model}))
        })
        .collect();
    let github = dashboard.github.clone();
    let now = crate::timeutil::now_utc();
    let recent: Vec<_> = jobs.iter().take(10).cloned().collect();
    let last_24h = history_window(&jobs, now - crate::timeutil::Duration::hours(24));
    let last_7d = history_window(&jobs, now - crate::timeutil::Duration::days(7));
    let history_since = jobs.last().map(|job| &job.queued_at);
    let running: Vec<_> = jobs
        .iter()
        .filter(|j| j.status == "running")
        .cloned()
        .collect();
    let queued: Vec<_> = jobs
        .iter()
        .filter(|j| j.status == "queued")
        .cloned()
        .collect();
    drop(dashboard);
    let mut version = None;
    let enabled = config.as_ref().is_some_and(|c| c.vera.enabled);
    if let Some(cfg) = &config
        && enabled
    {
        version = cached_vera_version(&cfg.vera.executable, &server.settings.data_dir).await;
    }
    Ok(output(json!({
        "app": {"name": if app.name.is_empty() { &app.slug } else { &app.name },
            "slug": app.slug, "html_url": app.html_url, "owner": app.owner,
            "install_url": format!("https://github.com/apps/{}/installations/new", app.slug),
            "issue_comment_subscribed": issue_comment, "settings_url": settings_url},
        "health": {"github": github, "models": models,
            "vera": {"enabled": enabled, "version": version}},
        "queue": {"running": running, "queued": queued}, "last_24h": last_24h,
        "last_7d": last_7d, "history_since": history_since, "recent": recent
    })))
}

async fn cached_vera_version(exe: &str, cwd: &std::path::Path) -> Option<String> {
    use std::sync::OnceLock;
    use std::time::Instant;
    type CacheEntry = (String, Instant, Option<String>);
    static CACHE: OnceLock<tokio::sync::Mutex<Option<CacheEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut guard = cache.lock().await;
    if let Some((cached_exe, at, ver)) = guard.as_ref()
        && cached_exe == exe
    {
        let ttl = if ver.is_some() {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        };
        if at.elapsed() < ttl {
            return ver.clone();
        }
    }
    let version = tokio::time::timeout(
        Duration::from_secs(5),
        crate::vera::VeraClient::probe_version(exe, cwd),
    )
    .await
    .ok()
    .and_then(Result::ok);
    *guard = Some((exe.to_string(), Instant::now(), version.clone()));
    version
}

#[derive(Default, Deserialize)]
struct JobsQuery {
    repo: Option<String>,
    status: Option<String>,
    kind: Option<String>,
    limit: Option<usize>,
    before: Option<String>,
    q: Option<String>,
}
async fn jobs(State(server): State<Arc<Server>>, Query(query): Query<JobsQuery>) -> Json<Value> {
    let dashboard = server.dashboard.lock().await;
    let all = ordered(&dashboard);
    let search = query.q.as_deref().unwrap_or("").to_lowercase();
    let number = search.strip_prefix('#').unwrap_or(&search);
    let pr = (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| number.parse::<u64>().ok())
        .flatten();
    let offset = query
        .before
        .as_ref()
        .and_then(|id| all.iter().position(|j| &j.id == id))
        .map_or(0, |n| n + 1);
    // Browsers send unset filters as empty values; they mean "any".
    let exact = |filter: &Option<String>, value: &str| {
        filter.as_deref().is_none_or(|v| v.is_empty() || v == value)
    };
    let mut filtered = all.into_iter().skip(offset).filter(|job| {
        exact(&query.repo, &job.repo)
            && exact(&query.status, &job.status)
            && exact(&query.kind, &job.kind)
            && (search.is_empty()
                || job.repo.to_lowercase().contains(&search)
                || job
                    .title
                    .as_ref()
                    .is_some_and(|v| v.to_lowercase().contains(&search))
                || job
                    .author
                    .as_ref()
                    .is_some_and(|v| v.to_lowercase().contains(&search))
                || pr.is_some_and(|number| job.pr == Some(number)))
    });
    let result: Vec<_> = filtered
        .by_ref()
        .take(query.limit.unwrap_or(50).clamp(1, 500))
        .collect();
    let next = filtered
        .next()
        .and_then(|_| result.last().map(|j| j.id.clone()));
    let mut value = json!({"jobs": result});
    if let Some(next) = next {
        value["next"] = json!(next);
    }
    output(value)
}

async fn summary(server: &Server, id: &str) -> std::result::Result<JobSummary, Error> {
    server
        .dashboard
        .lock()
        .await
        .jobs
        .get(id)
        .cloned()
        .ok_or_else(missing)
}
#[derive(Default, Deserialize)]
struct DetailQuery {
    diagnostics: Option<String>,
    finding: Option<String>,
}

async fn job(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
    Query(query): Query<DetailQuery>,
) -> ApiResult {
    Ok(output(
        review_detail(&server, &id, query.diagnostics.as_deref() == Some("1")).await?,
    ))
}

// Lane B extends this hook for external/private jobs; no installation lookup
// belongs in callers or in the cache.
pub(super) async fn current_review_head(
    server: &Server,
    summary: &JobSummary,
) -> Result<Option<String>> {
    if summary.source == super::events::Source::External {
        return Ok(None); // External freshness is owned by external::stale.
    }
    let Some(number) = summary.pr else {
        return Ok(None);
    };
    let repo = match repo(server, &summary.repo).await {
        Ok(repo) => repo,
        Err(_) => return Ok(None),
    };
    let pull = fetch_pr(server, &repo, number).await?;
    Ok(pull["head"]["sha"].as_str().map(str::to_owned))
}

pub(super) type HeadCache = std::collections::HashMap<(String, u64), (Instant, Option<String>)>;
async fn review_stale(server: &Server, summary: &JobSummary, head: &str) -> Option<bool> {
    if head.is_empty() {
        return None;
    }
    if summary.source == super::events::Source::External {
        let mut reviewed = summary.clone();
        reviewed.head_sha = Some(head.to_owned());
        return tokio::time::timeout(
            Duration::from_secs(5),
            super::external::stale(server, &reviewed),
        )
        .await
        .ok()
        .flatten();
    }
    let key = (summary.repo.clone(), summary.pr?);
    {
        let cache = server.head_cache.lock().await;
        if let Some((at, live)) = cache.get(&key)
            && at.elapsed() < Duration::from_secs(30)
        {
            return live.as_ref().map(|live| live != head);
        }
    }
    let live = tokio::time::timeout(Duration::from_secs(5), current_review_head(server, summary))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    let stale = live.as_ref().map(|live| live != head);
    let mut cache = server.head_cache.lock().await;
    if cache.len() >= 256 {
        cache.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(30));
    }
    if cache.len() < 256 {
        cache.insert(key, (Instant::now(), live));
    }
    stale
}

pub(super) fn report_findings(report: &Value) -> Vec<crate::findings::Finding> {
    crate::findings::accepted_values(report)
        .filter_map(|raw| {
            let mut value = json!({
                "defect_key": "",
                "severity": "low",
                "file": "",
                "start_line": 0,
                "title": "",
                "claim": "",
            });
            value.as_object_mut()?.extend(raw.as_object()?.clone());
            // Investigator proposals are never part of the handoff.
            value.as_object_mut()?.remove("suggested_fix");
            serde_json::from_value(value).ok()
        })
        .collect()
}

pub(super) fn report_carried(report: &Value) -> Vec<crate::findings::Finding> {
    // Exclude every current-run ID, including diagnostics; never turn a
    // rejected/uncertain current verdict into carried repair context.
    let mut seen: std::collections::HashSet<_> = report["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            crate::findings::finding_id(
                f["file"].as_str().unwrap_or(""),
                f["defect_key"].as_str().unwrap_or(""),
            )
        })
        .collect();
    report["carried"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| serde_json::from_value::<crate::report::CarriedFinding>(v.clone()).ok())
        .filter_map(|c| {
            let f = c.to_finding();
            (c.id == f.id() && seen.insert(c.id)).then_some(f)
        })
        .collect()
}

fn line_link(repo: &str, head: &str, file: &str, start: u32, end: u32) -> Option<String> {
    if file.len() > 1000
        || repo.len() > 300
        || repo.split('/').count() != 2
        || repo.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || !part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        })
        || !crate::git::is_oid(head)
    {
        return None;
    }
    let mut url = url::Url::parse("https://github.com").ok()?;
    {
        let mut path = url.path_segments_mut().ok()?;
        for segment in repo.split('/') {
            path.push(segment);
        }
        path.push("blob").push(head);
        for segment in file.split('/') {
            if matches!(segment, "." | "..") {
                return None;
            }
            path.push(segment);
        }
    }
    if start > 0 {
        url.set_fragment(Some(&if end > start {
            format!("L{start}-L{end}")
        } else {
            format!("L{start}")
        }));
    }
    Some(url.to_string())
}

fn evidence_detail(evidence: &crate::findings::Evidence) -> Value {
    json!({
        "path": crate::handoff::text(&evidence.path, 1000),
        "start_line": evidence.start_line,
        "end_line": evidence.end_line,
        "note": crate::handoff::text(&evidence.note, 2000),
    })
}

pub(super) fn finding_detail(
    finding: &crate::findings::Finding,
    context: &crate::handoff::Context<'_>,
) -> Value {
    let id = finding.id();
    let end = finding.end_line.unwrap_or(finding.start_line);
    let evidence: Vec<_> = finding
        .supporting_evidence
        .iter()
        .take(10)
        .map(evidence_detail)
        .collect();
    let suggestion = finding
        .suggestion
        .as_ref()
        .filter(|s| s.replacement.len() <= 2000 && s.original.len() <= 40000);
    let prompt = crate::handoff::build(context, std::slice::from_ref(finding), Some(&id));
    let mut detail = json!({
        "id": id,
        "defect_key": crate::handoff::text(&finding.defect_key, 500),
        "severity": finding.severity,
        "category": crate::handoff::text(&finding.category, 100),
        "title": crate::handoff::text(&finding.title, 500),
        "claim": crate::handoff::text(&finding.claim, 4000),
        "file": crate::handoff::text(&finding.file, 1000),
        "start_line": finding.start_line,
        "end_line": end,
        "trigger": crate::handoff::text(&finding.trigger, 2000),
        "impact": crate::handoff::text(&finding.impact, 2000),
        "supporting_evidence": evidence,
        "validation_status": finding.validation_status,
        "carried": finding.is_carried(),
        "validated_fix": finding.validated_fix.as_ref().map(|fix| crate::handoff::text(fix, 4000)),
        "validated_fix_label": "Validator's suggested remedy — not a tested patch",
        "suggestion": suggestion,
        "reviewed_head_sha": crate::handoff::text(context.head, 80),
        "reviewed_base_sha": crate::handoff::text(context.base, 80),
        "html_url": line_link(context.repo, context.head, &finding.file, finding.start_line, end),
        "prompt": prompt,
    });
    if !finding.category.trim().is_empty() {
        detail["category"] = json!(crate::handoff::text(&finding.category, 64));
    }
    detail
}

fn diagnostic_detail(finding: &Value) -> Value {
    let file = finding["file"].as_str().unwrap_or("");
    let defect_key = finding["defect_key"].as_str().unwrap_or("");
    let status = match finding["validation_status"].as_str() {
        Some("rejected") => "rejected",
        Some("uncertain") => "uncertain",
        _ => "unvalidated",
    };
    json!({
        "id": crate::findings::finding_id(file, defect_key),
        "status": status,
        "severity": crate::handoff::text(finding["severity"].as_str().unwrap_or(""), 32),
        "title": crate::handoff::text(finding["title"].as_str().unwrap_or(""), 500),
        "file": crate::handoff::text(file, 1000),
        "start_line": finding["start_line"],
        "rationale": crate::handoff::text(finding["rationale"].as_str().unwrap_or(""), 2000),
    })
}

async fn review_detail(
    server: &Server,
    id: &str,
    diagnostics: bool,
) -> std::result::Result<Value, Error> {
    let summary = summary(server, id).await?;
    let dir = dashboard::job_dir(&server.settings.data_dir, id)?;
    let path = dir.join("report.json");
    crate::fsutil::check_regular_target(&path)?;
    let (report, report_corrupt): (Option<Value>, bool) =
        tokio::task::spawn_blocking(move || match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(v) => (Some(v), false),
                Err(_) => (None, true),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, false),
            Err(_) => (None, true),
        })
        .await
        .map_err(anyhow::Error::from)?;
    let mut value = json!({
        "job": summary,
        "findings": [],
        "carried": [],
        "counts": crate::findings::AcceptedCounts::default(),
        "stale": null,
        "instructions": "",
    });
    if report_corrupt {
        value["report_error"] = json!("corrupt");
    }
    if let Some(report) = report {
        let head = report["head"].as_str().unwrap_or("");
        let base = report["base"].as_str().unwrap_or("");
        let stale = review_stale(server, &summary, head).await;
        let review_url = format!(
            "{}/reviews/{}",
            server.settings.public_url.trim_end_matches('/'),
            summary.id
        );
        let pr_url = summary
            .pr
            .map(|number| format!("https://github.com/{}/pull/{number}", summary.repo))
            .unwrap_or_default();
        let context = crate::handoff::Context {
            repo: &summary.repo,
            pr_url: &pr_url,
            base,
            head,
            review_url: Some(&review_url),
            stale,
        };
        let accepted = report_findings(&report);
        let carried = report_carried(&report);
        value["counts"] = json!(crate::findings::accepted_counts_json(&report));
        value["job"]["findings"] = value["counts"].clone();
        value["stale"] = json!(stale);
        value["reviewed_head_sha"] = json!(crate::handoff::text(head, 80));
        value["reviewed_base_sha"] = json!(crate::handoff::text(base, 80));
        let actionable = [accepted.clone(), carried.clone()].concat();
        value["instructions"] = json!(crate::handoff::build(&context, &actionable, None));
        if let Some(markdown) = report["plan"]["summary_markdown"].as_str() {
            value["summary_markdown"] = json!(crate::handoff::text(
                &runner::strip_state(markdown),
                64 * 1024
            ));
        }
        value["findings"] = json!(
            accepted
                .iter()
                .map(|f| finding_detail(f, &context))
                .collect::<Vec<_>>()
        );
        value["carried"] = json!(
            carried
                .iter()
                .map(|f| finding_detail(f, &context))
                .collect::<Vec<_>>()
        );
        if diagnostics {
            value["diagnostics"] = json!(
                report["findings"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| f["validation_status"].as_str() != Some("accepted"))
                    .map(diagnostic_detail)
                    .collect::<Vec<_>>()
            );
        }
        for field in ["timing", "ledger", "stats", "strategy"] {
            if !report[field].is_null() {
                value[field] = report[field].clone();
            }
        }
    }
    Ok(value)
}

async fn instructions(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
    Query(query): Query<DetailQuery>,
) -> std::result::Result<Response, Error> {
    let detail = review_detail(&server, &id, false).await?;
    let markdown = if let Some(id) = query.finding {
        if id.len() < 6 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "finding must be a unique hexadecimal ID prefix of at least 6 characters".into(),
            ));
        }
        let matches: Vec<_> = ["findings", "carried"]
            .into_iter()
            .filter_map(|field| detail[field].as_array())
            .flatten()
            .filter(|f| {
                f["id"]
                    .as_str()
                    .is_some_and(|full| full.starts_with(&id.to_ascii_lowercase()))
            })
            .collect();
        if matches.len() != 1 {
            return Err(missing());
        }
        matches[0]["prompt"].as_str().unwrap_or("").to_owned()
    } else {
        detail["instructions"].as_str().unwrap_or("").to_owned()
    };
    Ok((
        [
            ("content-type", "text/markdown; charset=utf-8"),
            (
                "content-disposition",
                "attachment; filename=\"revera-instructions.md\"",
            ),
        ],
        crate::redact::text(&markdown).into_owned(),
    )
        .into_response())
}
async fn log(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
) -> std::result::Result<Response, Error> {
    const MAX_LOG_BYTES: usize = 4 * 1024 * 1024;
    summary(&server, &id).await?;
    let path = dashboard::job_dir(&server.settings.data_dir, &id)?.join("log.txt");
    crate::fsutil::check_regular_target(&path)?;
    let text = tokio::task::spawn_blocking(move || -> Result<String> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(error.into()),
        };
        let len = file.metadata()?.len();
        let truncated = len > MAX_LOG_BYTES as u64;
        if truncated {
            file.seek(SeekFrom::Start(len - MAX_LOG_BYTES as u64))?;
        }
        let mut buf = Vec::new();
        file.take(MAX_LOG_BYTES as u64).read_to_end(&mut buf)?;
        let mut start = 0;
        if truncated {
            // Skip any leading UTF-8 continuation bytes from seeking mid-character.
            while start < buf.len() && start < 3 && (buf[start] & 0xC0) == 0x80 {
                start += 1;
            }
        }
        let tail = String::from_utf8_lossy(&buf[start..]);
        let text = if truncated {
            format!("[log truncated; showing last 4 MiB]\n{tail}")
        } else {
            tail.into_owned()
        };
        Ok(text)
    })
    .await
    .map_err(anyhow::Error::from)??;
    Ok(crate::redact::text(&text).into_owned().into_response())
}

pub(super) async fn repo(server: &Server, name: &str) -> std::result::Result<Repo, Error> {
    server
        .dashboard
        .lock()
        .await
        .repos
        .get(name)
        .map(|r| r.repo.clone())
        .ok_or_else(missing)
}
async fn fetch_pr(server: &Server, repo: &Repo, number: u64) -> Result<Value> {
    let app = server
        .setup
        .lock()
        .await
        .app
        .clone()
        .context("app not configured")?;
    let token = server
        .api
        .installation_token(
            &app,
            repo.installation_id()?,
            Some(repo.id),
            app::Permissions::ReadPulls,
        )
        .await?;
    server
        .api
        .request(
            reqwest::Method::GET,
            &format!("/repos/{}/pulls/{number}", repo.full_name),
            &token,
            None,
        )
        .await
}
async fn active(server: &Server, repo: &Repo) -> Result<(), Error> {
    if server
        .dashboard
        .lock()
        .await
        .preferences
        .trigger(&repo.full_name)
        == Trigger::Off
    {
        return Err(Error(
            StatusCode::CONFLICT,
            "repository trigger is off".into(),
        ));
    }
    Ok(())
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewRequest {
    mode: Option<Mode>,
    preset: Option<String>,
}
async fn submit_review(
    server: &Server,
    repo: Repo,
    number: u64,
    trigger: &str,
    request: ReviewRequest,
) -> ApiResult {
    active(server, &repo).await?;
    server
        .check_preset(request.preset.as_deref())
        .await
        .map_err(invalid)?;
    let mode = request.mode.unwrap_or(
        server
            .dashboard
            .lock()
            .await
            .preferences
            .mode(&repo.full_name),
    );
    let admission = server.queue.lock().await.review_admission((
        repo.id,
        number,
        super::events::Source::Installed,
    ));
    let pr = fetch_pr(server, &repo, number).await?;
    if pr["state"].as_str() == Some("closed") {
        return Err(Error(StatusCode::CONFLICT, "PR is closed".into()));
    }
    let mut job = Job::new(
        repo,
        Kind::Review {
            number,
            pr,
            force: true,
        },
        trigger,
    );
    job.mode = mode;
    job.preset = request.preset;
    let id = super::pulls::enqueue_review(server, job, &admission).await?;
    Ok(output(json!({"id": id})))
}
async fn rerun(
    State(server): State<Arc<Server>>,
    Path(id): Path<String>,
    input: Option<Json<ReviewRequest>>,
) -> ApiResult {
    let job = summary(&server, &id).await?;
    let request = input.map(|v| v.0).unwrap_or_default();
    let number = job
        .pr
        .ok_or_else(|| Error(StatusCode::CONFLICT, "not a review job".into()))?;
    // External reruns re-resolve current public metadata, including force-pushed heads.
    if job.source == super::events::Source::External {
        let url = job.pr_url.as_deref().ok_or_else(missing)?;
        let mode = request.mode.unwrap_or(job.mode);
        return super::external::submit(&server, url, mode, request.preset, "rerun")
            .await
            .map(output)
            .map_err(|error| Error(error.status, error.message));
    }
    let (owner, name) = job.repo.split_once('/').ok_or_else(missing)?;
    let (_app, repo) = server.installed_repo(owner, name).await?;
    submit_review(&server, repo, number, "rerun", request).await
}
async fn cancel(State(server): State<Arc<Server>>, Path(id): Path<String>) -> ApiResult {
    let job = summary(&server, &id).await?;
    if job.terminal() {
        return Err(Error(StatusCode::CONFLICT, "job already finished".into()));
    }
    server.cancel_job_id(&id).await?;
    Ok(output(json!({"ok": true})))
}

async fn repos(State(server): State<Arc<Server>>) -> Json<Value> {
    struct RepoStats {
        running_index: bool,
        last_job: Option<JobSummary>,
        last_review: Option<JobSummary>,
        review_count: usize,
        finding_count: u64,
        last_complete_index: Option<String>,
        index_complete_seen: bool,
        index_failures: u32,
        latest_index_failure: Option<String>,
    }
    let (repo_list, preferences, stats) = {
        let dashboard = server.dashboard.lock().await;
        let jobs = ordered(&dashboard);
        let mut stats = std::collections::HashMap::<String, RepoStats>::new();
        for job in jobs {
            if job.source != super::events::Source::Installed {
                continue;
            }
            let entry = stats.entry(job.repo.clone()).or_insert_with(|| RepoStats {
                running_index: false,
                last_job: None,
                last_review: None,
                review_count: 0,
                finding_count: 0,
                last_complete_index: None,
                index_complete_seen: false,
                index_failures: 0,
                latest_index_failure: None,
            });
            if entry.last_job.is_none() {
                entry.last_job = Some(job.clone());
            }
            if job.kind == "review" {
                entry.review_count += 1;
                entry.finding_count += job.findings.total;
                if entry.last_review.is_none() {
                    entry.last_review = Some(job);
                }
            } else if job.kind == "index" {
                if job.status == "running" {
                    entry.running_index = true;
                }
                if !entry.index_complete_seen {
                    match job.status.as_str() {
                        "complete" => {
                            entry.index_complete_seen = true;
                            if entry.last_complete_index.is_none() {
                                entry.last_complete_index = job.finished_at.clone();
                            }
                        }
                        "failed" | "partial" => {
                            entry.index_failures += 1;
                            if entry.latest_index_failure.is_none() {
                                entry.latest_index_failure = job.finished_at.clone();
                            }
                        }
                        _ => {}
                    }
                } else if job.status == "complete" && entry.last_complete_index.is_none() {
                    entry.last_complete_index = job.finished_at.clone();
                }
            }
        }
        (
            dashboard.repos.values().cloned().collect::<Vec<_>>(),
            dashboard.preferences.clone(),
            stats,
        )
    };
    let data_dir = server.settings.data_dir.clone();
    let names: Vec<String> = repo_list.iter().map(|r| r.repo.full_name.clone()).collect();
    let ready_flags: Vec<bool> = tokio::task::spawn_blocking(move || {
        names
            .into_iter()
            .map(|name| crate::vera::VeraClient::is_index_ready(&data_dir.join("repos").join(name)))
            .collect()
    })
    .await
    .unwrap_or_else(|_| vec![false; repo_list.len()]);
    let now = crate::timeutil::now_utc();
    output(json!(
        repo_list
            .into_iter()
            .zip(ready_flags)
            .map(|(info, ready)| {
                let st = stats.get(&info.repo.full_name);
                let running = st.is_some_and(|s| s.running_index);
                let state = if running {
                    "building"
                } else if ready {
                    "ready"
                } else {
                    "none"
                };
                let mut index = json!({"state": state});
                if let Some(updated) = st.and_then(|s| s.last_complete_index.as_ref()) {
                    index["updated_at"] = json!(updated);
                }
                if preferences.index_on_push
                    && let Some(s) = st
                    && s.index_failures > 0
                    && let Some(finished) = s
                        .latest_index_failure
                        .as_deref()
                        .and_then(crate::timeutil::parse_rfc3339)
                {
                    let minutes =
                        (1..s.index_failures).fold(10i64, |delay, _| (delay * 2).min(24 * 60));
                    let retry_at = finished + crate::timeutil::Duration::minutes(minutes);
                    if retry_at > now {
                        index["retry_at"] = json!(crate::timeutil::format_rfc3339(retry_at));
                    }
                }
                let mut value = json!({"full_name": info.repo.full_name, "private": info.private,
            "default_branch": info.repo.default_branch,
            "trigger": preferences.trigger(&info.repo.full_name),
            "mode": preferences.mode(&info.repo.full_name),
            "trigger_override": preferences.repos.get(&info.repo.full_name)
                .and_then(|r| r.trigger),
            "mode_override": preferences.repos.get(&info.repo.full_name)
                .and_then(|r| r.mode),
            "preset_override": preferences.repos.get(&info.repo.full_name)
                .and_then(|r| r.preset.as_ref()),
            "guidance": preferences.repos.get(&info.repo.full_name)
                .and_then(|r| r.guidance),
            "has_notes": preferences.repos.get(&info.repo.full_name)
                .is_some_and(|r| r.notes.is_some()),
            "has_override": info.has_override, "index": index, "html_url": info.html_url,
            "review_count": st.map_or(0, |s| s.review_count),
            "finding_count": st.map_or(0, |s| s.finding_count)});
                if let Some(pushed_at) = info
                    .repo
                    .pushed_at
                    .parse::<i64>()
                    .ok()
                    .and_then(crate::timeutil::from_unix_secs)
                {
                    value["pushed_at"] = json!(crate::timeutil::format_rfc3339_secs_z(pushed_at));
                }
                if let Some(open_prs) = info.open_prs {
                    value["open_prs"] = json!(open_prs);
                }
                if let Some(last) = st.and_then(|s| s.last_job.as_ref()) {
                    value["last_job"] = json!(last);
                }
                if let Some(review) = st.and_then(|s| s.last_review.as_ref()) {
                    value["last_review"] = json!(review);
                }
                value
            })
            .collect::<Vec<_>>()
    ))
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RepoSettings {
    #[serde(deserialize_with = "nullable")]
    trigger: Option<Option<Trigger>>,
    #[serde(deserialize_with = "nullable")]
    mode: Option<Option<Mode>>,
    #[serde(deserialize_with = "nullable")]
    preset: Option<Option<String>>,
    #[serde(deserialize_with = "nullable")]
    guidance: Option<Option<crate::config::GuidanceMode>>,
    #[serde(deserialize_with = "nullable")]
    notes: Option<Option<String>>,
    enabled: Option<bool>,
}
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BulkRepoSettings {
    repos: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    trigger: Option<Option<Trigger>>,
    #[serde(deserialize_with = "nullable")]
    mode: Option<Option<Mode>>,
    #[serde(deserialize_with = "nullable")]
    preset: Option<Option<String>>,
}

async fn bulk_repo_settings(
    State(server): State<Arc<Server>>,
    Json(input): Json<BulkRepoSettings>,
) -> ApiResult {
    if input.repos.is_empty() || input.repos.len() > 1000 {
        return Err(invalid(anyhow::anyhow!("repos must contain 1–1000 names")));
    }
    if input.trigger.is_none() && input.mode.is_none() && input.preset.is_none() {
        return Err(invalid(anyhow::anyhow!(
            "trigger, mode or preset is required"
        )));
    }
    server
        .check_preset(input.preset.as_ref().and_then(Option::as_deref))
        .await
        .map_err(invalid)?;
    let mut dashboard = server.dashboard.lock().await;
    if input
        .repos
        .iter()
        .any(|name| !dashboard.repos.contains_key(name))
    {
        return Err(missing());
    }
    let names: std::collections::BTreeSet<_> = input.repos.into_iter().collect();
    let mut preferences = dashboard.preferences.clone();
    for name in &names {
        let settings = preferences.repos.entry(name.clone()).or_default();
        if let Some(trigger) = input.trigger {
            settings.trigger = trigger;
        }
        if let Some(mode) = input.mode {
            settings.mode = mode;
        }
        if let Some(preset) = &input.preset {
            settings.preset.clone_from(preset);
        }
    }
    dashboard::write_preferences(&server.settings.data_dir, &preferences)?;
    dashboard.preferences = preferences;
    let _ = server.events.send(("repos", json!({})));
    Ok(output(json!({"ok": true, "updated": names.len()})))
}

/// Trimmed, length-checked and redacted repository notes (`None` when blank).
fn normalize_notes(notes: Option<String>) -> Result<Option<String>, Error> {
    let notes = notes.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    if notes
        .as_ref()
        .is_some_and(|s| s.chars().count() > crate::guidance::MAX_NOTES_CHARS)
    {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "notes must be at most 8000 characters".into(),
        ));
    }
    Ok(notes.map(|s| crate::redact::text(&s).into_owned()))
}

async fn repo_settings(
    State(server): State<Arc<Server>>,
    Path((owner, name)): Path<(String, String)>,
    Json(input): Json<RepoSettings>,
) -> ApiResult {
    let notes = input.notes.map(normalize_notes).transpose()?;
    let full_name = format!("{owner}/{name}");
    repo(&server, &full_name).await?;
    server
        .check_preset(input.preset.as_ref().and_then(Option::as_deref))
        .await
        .map_err(invalid)?;
    let mut dashboard = server.dashboard.lock().await;
    let mut preferences = dashboard.preferences.clone();
    let settings = preferences.repos.entry(full_name).or_default();
    if let Some(trigger) = input.trigger {
        settings.trigger = trigger;
    } else if let Some(enabled) = input.enabled {
        settings.trigger = (!enabled).then_some(Trigger::Off);
    }
    if let Some(mode) = input.mode {
        settings.mode = mode;
    }
    if let Some(preset) = input.preset {
        settings.preset = preset;
    }
    if let Some(guidance) = input.guidance {
        settings.guidance = guidance;
    }
    if let Some(notes) = notes {
        settings.notes = notes;
    }
    dashboard::write_preferences(&server.settings.data_dir, &preferences)?;
    dashboard.preferences = preferences;
    let _ = server.events.send(("repos", json!({})));
    Ok(output(json!({"ok": true})))
}
async fn index(
    State(server): State<Arc<Server>>,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult {
    let repo = repo(&server, &format!("{owner}/{name}")).await?;
    active(&server, &repo).await?;
    let job = Job::new(repo, Kind::Index, "manual");
    let id = job.id.clone();
    let enqueued = server.enqueue_inner(job, None).await;
    if !enqueued && !server.dashboard.lock().await.jobs.contains_key(&id) {
        return Err(Error(
            StatusCode::CONFLICT,
            "index job could not be queued".into(),
        ));
    }
    Ok(output(json!({"id": id})))
}
async fn pulls(
    State(server): State<Arc<Server>>,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult {
    let (app, repo) = server.installed_repo(&owner, &name).await?;
    let token = server
        .api
        .installation_token(
            &app,
            repo.installation_id()?,
            Some(repo.id),
            app::Permissions::ReadPulls,
        )
        .await?;
    let prs = server
        .api
        .list(
            &format!("/repos/{}/pulls?state=open", repo.full_name),
            &token,
            None,
        )
        .await?;
    let dashboard = server.dashboard.lock().await;
    let jobs = ordered(&dashboard);
    Ok(output(json!(
        prs.iter()
            .map(|pr| {
                let mut value = json!({"number": pr["number"], "title": pr["title"],
            "author": pr["user"]["login"], "draft": pr["draft"],
            "head_sha": pr["head"]["sha"], "updated_at": pr["updated_at"]});
                if let Some(last) = jobs.iter().find(|j| {
                    j.source == super::events::Source::Installed
                        && j.repo == repo.full_name
                        && j.pr == pr["number"].as_u64()
                }) {
                    value["last_job"] = json!(last);
                }
                value
            })
            .collect::<Vec<_>>()
    )))
}
async fn review(
    State(server): State<Arc<Server>>,
    Path((owner, name, number)): Path<(String, String, u64)>,
    input: Option<Json<ReviewRequest>>,
) -> ApiResult {
    let (_app, repo) = server.installed_repo(&owner, &name).await?;
    submit_review(
        &server,
        repo,
        number,
        "manual",
        input.map(|v| v.0).unwrap_or_default(),
    )
    .await
}

async fn settings(State(server): State<Arc<Server>>) -> ApiResult {
    let yaml = server.config_yaml()?.unwrap_or_default();
    let dashboard = server.dashboard.lock().await;
    let preferences = dashboard.preferences.clone();
    let mut effective_allowed_owners = preferences.allowed_owners.clone();
    let mut env_allowed_owners = Vec::new();
    for owner in &server.allowed {
        let id = preferences
            .owner_accounts
            .get(&owner.to_ascii_lowercase())
            .copied();
        if preferences.owner_allowed(owner, id, true)
            && !effective_allowed_owners
                .iter()
                .any(|v| v.eq_ignore_ascii_case(owner))
        {
            effective_allowed_owners.push(owner.clone());
            env_allowed_owners.push(owner.clone());
        }
    }
    Ok(output(json!({"yaml": yaml, "server": preferences,
        "effective_allowed_owners": effective_allowed_owners,
        "env_allowed_owners": env_allowed_owners,
        "secrets": dashboard.secret_status(&yaml),
        "referenced_env": Dashboard::referenced(&yaml)})))
}
#[derive(Deserialize)]
struct Yaml {
    yaml: String,
}
async fn config(State(server): State<Arc<Server>>, Json(input): Json<Yaml>) -> ApiResult {
    let mut dashboard = server.dashboard.lock().await;
    dashboard.validate_all(&input.yaml).map_err(invalid)?;
    let first = server.config_yaml()?.is_none();
    crate::fsutil::write_output(
        &server.settings.data_dir,
        &server.config,
        input.yaml.as_bytes(),
    )?;
    dashboard.sync_health(
        &server.settings.data_dir,
        Some(&input.yaml),
        &server.session_key,
    )?;
    drop(dashboard);
    *server.stage_cache.lock().await = None;
    if first {
        tokio::spawn(async move {
            if let Err(error) = super::reconcile::once(&server).await {
                tracing::warn!(
                    "reconcile after configuration: {}",
                    crate::redact::diagnostic(&format!("{error:#}"))
                );
            }
        });
    }
    Ok(output(json!({"ok": true})))
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ServerSettingsInput {
    admins: Option<Vec<String>>,
    /// The list `admins` was edited from. It is refused when that is outdated,
    /// so an old form cannot bring back a login that was given up in a rename.
    previous_admins: Option<Vec<String>>,
    admin_accounts: std::collections::BTreeMap<String, u64>,
    allowed_owners: Option<Vec<String>>,
    owner_accounts: std::collections::BTreeMap<String, u64>,
    revoked_owners: Vec<String>,
    revoked_owner_ids: std::collections::BTreeSet<u64>,
    default_trigger: Option<dashboard::Trigger>,
    default_mode: Option<dashboard::Mode>,
    #[serde(deserialize_with = "nullable")]
    default_preset: Option<Option<String>>,
    default_enabled: Option<bool>,
    repos: Option<std::collections::BTreeMap<String, dashboard::RepoPreference>>,
    review_drafts: Option<bool>,
    index_on_push: Option<bool>,
    skip_authors: Option<Vec<String>>,
    external: Option<super::external::Policy>,
    fixes: Option<super::fixes::Policy>,
}
async fn server_settings(
    State(server): State<Arc<Server>>,
    Json(mut payload): Json<ServerSettingsInput>,
) -> ApiResult {
    if let Some(external) = &payload.external {
        external.validate().map_err(invalid)?;
    }
    if let Some(fixes) = &payload.fixes {
        fixes.validate().map_err(invalid)?;
    }
    if payload.admins.as_ref().is_some_and(Vec::is_empty) {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "at least one administrator login is required".into(),
        ));
    }
    if payload
        .admins
        .as_ref()
        .is_some_and(|admins| admins.iter().any(|name| name.trim().is_empty()))
    {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "administrator logins must not be blank".into(),
        ));
    }
    if let Some(preset) = &payload.default_preset
        && *preset != server.dashboard.lock().await.preferences.default_preset
    {
        server
            .check_preset(preset.as_deref())
            .await
            .map_err(invalid)?;
    }
    if let Some(repos) = &mut payload.repos {
        for (name, settings) in repos {
            let value = json!({"id": 1, "full_name": name});
            Repo::parse(&value, 1).map_err(invalid)?;
            settings.notes = normalize_notes(settings.notes.take())?;
            let saved = server
                .dashboard
                .lock()
                .await
                .preferences
                .repos
                .get(name)
                .and_then(|repo| repo.preset.clone());
            // A saved name may have left the configuration since.
            if settings.preset != saved {
                server
                    .check_preset(settings.preset.as_deref())
                    .await
                    .map_err(invalid)?;
            }
        }
    }
    let _guard = server.reconcile_lock.lock().await;
    let mut dashboard = server.dashboard.lock().await;
    // Older dashboard clients do not know identity/revocation fields, and newer
    // clients send only Review/Access fields so concurrent external, fix, and
    // per-repository settings cannot be silently clobbered on save.
    let previous = dashboard.preferences.clone();
    if payload
        .admins
        .as_ref()
        .is_some_and(|admins| *admins != previous.admins)
        && payload.previous_admins.as_ref() != Some(&previous.admins)
    {
        return Err(Error(
            StatusCode::CONFLICT,
            "the administrators changed since this page loaded; reload it and try again".into(),
        ));
    }
    let default_trigger = payload.default_trigger.unwrap_or_else(|| {
        if payload.default_enabled == Some(false) {
            dashboard::Trigger::Off
        } else if payload.default_enabled == Some(true) {
            dashboard::Trigger::Mention
        } else {
            previous.default_trigger
        }
    });
    let mut input = Preferences {
        admins: payload.admins.unwrap_or_else(|| previous.admins.clone()),
        admin_accounts: previous.admin_accounts.clone(),
        allowed_owners: payload
            .allowed_owners
            .unwrap_or_else(|| previous.allowed_owners.clone()),
        owner_accounts: previous.owner_accounts.clone(),
        revoked_owners: previous.revoked_owners.clone(),
        revoked_owner_ids: previous.revoked_owner_ids.clone(),
        default_trigger,
        default_mode: payload.default_mode.unwrap_or(previous.default_mode),
        default_preset: payload
            .default_preset
            .unwrap_or_else(|| previous.default_preset.clone())
            .filter(|name| name != crate::config::PRIMARY_MODELS),
        repos: payload.repos.unwrap_or_else(|| previous.repos.clone()),
        review_drafts: payload.review_drafts.unwrap_or(previous.review_drafts),
        index_on_push: payload.index_on_push.unwrap_or(previous.index_on_push),
        skip_authors: payload
            .skip_authors
            .unwrap_or_else(|| previous.skip_authors.clone()),
        external: payload
            .external
            .unwrap_or_else(|| previous.external.clone()),
        fixes: payload.fixes.unwrap_or_else(|| previous.fixes.clone()),
    };
    // an administrator added again later may be another account
    let admins: Vec<_> = input
        .admins
        .iter()
        .map(|a| a.to_ascii_lowercase())
        .collect();
    input
        .admin_accounts
        .retain(|login, _| admins.contains(login));
    let removed: Vec<_> = previous
        .allowed_owners
        .iter()
        .filter(|owner| {
            !input
                .allowed_owners
                .iter()
                .any(|v| v.eq_ignore_ascii_case(owner))
        })
        .cloned()
        .collect();
    let added: Vec<_> = input
        .allowed_owners
        .iter()
        .filter(|owner| {
            !previous
                .allowed_owners
                .iter()
                .any(|v| v.eq_ignore_ascii_case(owner))
        })
        .cloned()
        .collect();
    for owner in &removed {
        input.revoke_owner(
            owner,
            previous
                .owner_accounts
                .get(&owner.to_ascii_lowercase())
                .copied(),
        );
    }
    for owner in &added {
        let id = previous
            .owner_accounts
            .get(&owner.to_ascii_lowercase())
            .copied();
        if !previous.owner_allowed(owner, id, true) {
            // Only the explicit approval endpoint may clear a revocation.
            input
                .allowed_owners
                .retain(|v| !v.eq_ignore_ascii_case(owner));
            continue;
        }
        input.approve_owner(owner, id);
    }
    dashboard::write_preferences(&server.settings.data_dir, &input)?;
    dashboard.preferences = input;
    let default_changed = dashboard.preferences.default_preset != previous.default_preset;
    if default_changed {
        // Connection tests cover the default models, so they start over.
        let yaml = server.config_yaml()?;
        dashboard.sync_health(
            &server.settings.data_dir,
            yaml.as_deref(),
            &server.session_key,
        )?;
    }
    drop(dashboard);
    if default_changed {
        *server.stage_cache.lock().await = None;
    }
    if !removed.is_empty() || !added.is_empty() {
        let app = server.setup.lock().await.app.clone();
        if let Some(app) = app {
            super::reconcile::evict_unapproved(&server, &app).await?;
        }
        server.request_reconcile();
    }
    let _ = server.events.send(("repos", json!({})));
    Ok(output(json!({"ok": true})))
}
async fn get_server_settings(State(server): State<Arc<Server>>) -> Json<Value> {
    output(json!(server.dashboard.lock().await.preferences))
}
#[derive(Deserialize)]
struct Secret {
    value: String,
}
async fn change_secret(server: &Server, name: String, value: Option<String>) -> ApiResult {
    let mut dashboard = server.dashboard.lock().await;
    let yaml = server.config_yaml()?;
    let text = yaml.as_deref().unwrap_or_default();
    let token_env = dashboard
        .parse(text)
        .or_else(|_| {
            crate::config::Config::parse_with_env(text, "server config", &|name| {
                dashboard.env(name).or_else(|| Some("UNSET".into()))
            })
        })
        .map(|c| c.github.token_env)
        .unwrap_or_else(|_| "GITHUB_TOKEN".into());
    if value.is_some() || !dashboard.secrets.contains_key(&name) {
        dashboard::secret_name(&name, &token_env).map_err(invalid)?;
    }
    let mut secrets = dashboard.secrets.clone();
    if let Some(value) = value {
        if value.trim().is_empty() {
            return Err(Error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "secret value must not be empty; use DELETE to remove it".into(),
            ));
        }
        crate::redact::register(&value);
        secrets.insert(name.clone(), value);
    } else {
        secrets.remove(&name);
    }
    crate::fsutil::write_secret_atomic(
        &server.settings.data_dir,
        "secrets.json",
        &serde_json::to_vec_pretty(&secrets)?,
    )?;
    dashboard.secrets = secrets;
    dashboard.sync_health(
        &server.settings.data_dir,
        yaml.as_deref(),
        &server.session_key,
    )?;
    let environment = crate::config::env_is_set(&name);
    let source = if dashboard.secrets.contains_key(&name) {
        "dashboard"
    } else if environment {
        "environment"
    } else {
        "missing"
    };
    drop(dashboard);
    *server.stage_cache.lock().await = None;
    Ok(output(
        json!({"name": name, "source": source, "environment": environment}),
    ))
}
async fn secret(
    State(server): State<Arc<Server>>,
    Path(name): Path<String>,
    Json(input): Json<Secret>,
) -> ApiResult {
    change_secret(&server, name, Some(input.value)).await
}
async fn delete_secret(State(server): State<Arc<Server>>, Path(name): Path<String>) -> ApiResult {
    change_secret(&server, name, None).await
}

/// Preset names for review menus; empty when the configuration has none.
async fn model_presets(State(server): State<Arc<Server>>) -> Json<Value> {
    let presets = server.model_presets().await;
    let preferences = server.dashboard.lock().await.preferences.clone();
    let default = preferences
        .default_preset
        .filter(|name| presets.contains(name))
        .unwrap_or_else(|| crate::config::PRIMARY_MODELS.into());
    let repos: std::collections::BTreeMap<_, _> = preferences
        .repos
        .into_iter()
        .filter_map(|(repo, settings)| Some((repo, settings.preset?)))
        .filter(|(_, name)| presets.contains(name))
        .collect();
    output(json!({"presets": presets, "default": default, "repos": repos}))
}

#[derive(Deserialize)]
struct Role {
    role: String,
    fallback: Option<usize>,
    /// Model preset to use; `None` follows the server's default.
    preset: Option<String>,
}
enum Probe {
    Model(crate::config::ModelRoute, String),
    Embedding(crate::config::VeraEndpoint, String),
}

fn probe(config: &crate::config::Config, dashboard: &Dashboard, role: &str) -> Result<Probe> {
    config.check_trust(true)?;
    if role == "embedding" {
        let endpoint = config
            .vera
            .embedding
            .clone()
            .context("embedding endpoint is not configured")?;
        let key = dashboard
            .env(&endpoint.api_key_env)
            .filter(|key| !key.trim().is_empty())
            .context("embedding key is missing")?;
        return Ok(Probe::Embedding(endpoint, key));
    }
    let route = match role {
        "investigator" => config.models.investigator.clone(),
        "validator" => config.effective_validator().clone(),
        "fixer" => config.effective_fixer().clone(),
        "fix_verifier" => config.effective_fix_verifier().clone(),
        _ => bail!("role must be investigator, validator or embedding"),
    };
    let key = if route.protocol == crate::config::Protocol::Scripted {
        String::new()
    } else {
        route
            .api_key_env
            .as_deref()
            .and_then(|name| dashboard.env(name))
            .filter(|key| !key.trim().is_empty())
            .context("model API key is missing")?
    };
    Ok(Probe::Model(route, key))
}

impl Probe {
    async fn test(self) -> Result<()> {
        match self {
            Self::Model(route, key) => crate::provider::probe::model(route, key).await?,
            Self::Embedding(endpoint, key) => {
                crate::provider::probe::embedding(endpoint, key).await?
            }
        }
        Ok(())
    }
    async fn models(self) -> Result<Vec<String>> {
        let (route, key) = match self {
            Self::Model(route, key) => (route, key),
            Self::Embedding(endpoint, key) => {
                let route = serde_json::from_value(json!({
                    "protocol": "openai-chat", "base_url": endpoint.base_url,
                    "model": endpoint.model, "api_key_env": endpoint.api_key_env
                }))?;
                (route, key)
            }
        };
        Ok(crate::provider::probe::models(&route, &key).await?)
    }
}
async fn test(State(server): State<Arc<Server>>, Json(input): Json<Role>) -> ApiResult {
    Ok(output(run_test(&server, input).await?))
}

/// Tests each role the saved config needs that has no current result, so a
/// configured server reports its health without anyone opening Settings.
pub(super) async fn test_untested(server: &Server) {
    let roles = {
        let mut dashboard = server.dashboard.lock().await;
        let Ok(Some(yaml)) = server.config_yaml() else {
            return;
        };
        if dashboard
            .sync_health(&server.settings.data_dir, Some(&yaml), &server.session_key)
            .is_err()
        {
            return;
        }
        let Ok(config) = dashboard.validate(&yaml) else {
            return;
        };
        required_roles(&config)
            .into_iter()
            .filter(|role| !dashboard.health.contains_key(*role))
            .collect::<Vec<_>>()
    };
    for role in roles {
        // An investigator test also covers a validator that inherits its route.
        if server.dashboard.lock().await.health.contains_key(role) {
            continue;
        }
        let role = Role {
            role: role.into(),
            fallback: None,
            preset: None,
        };
        if let Err(Error(_, error)) = run_test(server, role).await {
            tracing::warn!("automatic model test: {error}");
        }
    }
}

fn required_roles(config: &crate::config::Config) -> Vec<&'static str> {
    let mut roles = vec!["investigator"];
    if config.review.validate {
        roles.push("validator");
    }
    if config.vera.enabled && config.vera.backend == crate::config::VeraBackend::Api {
        roles.push("embedding");
    }
    roles
}

fn selected_models(
    dashboard: &Dashboard,
    yaml: &str,
    preset: Option<&str>,
) -> Result<crate::config::Config> {
    let Some(preset) = preset else {
        return dashboard.parse_active(yaml);
    };
    let mut config = dashboard.parse(yaml)?;
    config.apply_model_preset(preset)?;
    Ok(config)
}

async fn run_test(server: &Server, input: Role) -> Result<Value, Error> {
    if !matches!(
        input.role.as_str(),
        "investigator" | "validator" | "embedding" | "fixer" | "fix_verifier"
    ) {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid role".into(),
        ));
    }
    if input.fallback.is_some() && input.role == "embedding" {
        return Err(Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "embedding does not support fallback model tests".into(),
        ));
    }
    let start = Instant::now();
    let (generation, model, started, prepared, in_use) = {
        let mut dashboard = server.dashboard.lock().await;
        let yaml = server.config_yaml()?;
        dashboard.sync_health(
            &server.settings.data_dir,
            yaml.as_deref(),
            &server.session_key,
        )?;
        // Health describes the models reviews use by default, so testing any
        // other preset must not change it. Embeddings are not part of a preset.
        let in_use = input.role == "embedding"
            || input.preset.as_deref().is_none_or(|preset| {
                let default = yaml
                    .as_deref()
                    .and_then(|yaml| dashboard.parse(yaml).ok())
                    .and_then(|config| dashboard.active_preset(&config));
                preset == default.as_deref().unwrap_or(crate::config::PRIMARY_MODELS)
            });
        let config = yaml
            .context("models are not configured yet")
            .and_then(|yaml| selected_models(&dashboard, &yaml, input.preset.as_deref()));
        let config = if let Some(index) = input.fallback {
            let mut config = config.map_err(invalid)?;
            config.check_trust(true).map_err(invalid)?;
            let route = match input.role.as_str() {
                "validator" => config.effective_validator(),
                "fixer" => config.effective_fixer(),
                "fix_verifier" => config.effective_fix_verifier(),
                _ => &config.models.investigator,
            };
            config.models.investigator = route.fallback.get(index).cloned().ok_or_else(|| {
                Error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "fallback model index is out of range".into(),
                )
            })?;
            Ok(config)
        } else {
            config
        };
        let model = config
            .as_ref()
            .ok()
            .and_then(|config| match input.role.as_str() {
                "investigator" => Some(config.models.investigator.model.clone()),
                "validator" => Some(config.effective_validator().model.clone()),
                "fixer" => Some(config.effective_fixer().model.clone()),
                "fix_verifier" => Some(config.effective_fix_verifier().model.clone()),
                _ => config
                    .vera
                    .embedding
                    .as_ref()
                    .map(|endpoint| endpoint.model.clone()),
            });
        let inherited = config
            .as_ref()
            .is_ok_and(|config| config.validator_inherited());
        let probe_role = if input.fallback.is_some() {
            "investigator"
        } else {
            &input.role
        };
        let prepared = config.and_then(|config| probe(&config, &dashboard, probe_role));
        let mut roles = Vec::new();
        if input.fallback.is_none() && in_use {
            roles.push(input.role.clone());
            if input.role == "investigator" && inherited {
                roles.push("validator".into());
            }
        }
        let started: Vec<(String, u64)> = roles
            .into_iter()
            .map(|role| {
                let seq = dashboard.probe_seq.entry(role.clone()).or_default();
                *seq += 1;
                (role, *seq)
            })
            .collect();
        (
            dashboard.health_generation,
            model,
            started,
            prepared,
            in_use,
        )
    };
    let result = match prepared {
        Ok(probe) => tokio::time::timeout(Duration::from_secs(60), probe.test()).await,
        Err(error) => Ok(Err(error)),
    };
    let latency = start.elapsed().as_millis() as u64;
    let mut value = json!({"ok": false, "latency_ms": latency});
    match result {
        Ok(Ok(())) => {
            value["ok"] = json!(true);
        }
        failure => {
            let error = match failure {
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "test timed out".into(),
                _ => unreachable!(),
            };
            value["error"] = json!(crate::redact::diagnostic(&error));
        }
    };
    // Optional fallback probes never replace primary health or complete setup.
    if input.fallback.is_some() || !in_use {
        return Ok(value);
    }
    let mut health = value.clone();
    health["role"] = json!(input.role);
    health["model"] = json!(model.unwrap_or_default());
    health["checked_at"] = json!(crate::timeutil::now_rfc3339());
    let mut dashboard = server.dashboard.lock().await;
    let yaml = server.config_yaml()?;
    dashboard.sync_health(
        &server.settings.data_dir,
        yaml.as_deref(),
        &server.session_key,
    )?;
    if generation == dashboard.health_generation {
        let mut changed = false;
        for (role, seq) in started {
            if dashboard.probe_seq.get(&role) != Some(&seq) {
                continue;
            }
            let mut result = health.clone();
            result["role"] = json!(role);
            dashboard.health.insert(role, result);
            changed = true;
        }
        if changed {
            dashboard.persist_health(&server.settings.data_dir)?;
            drop(dashboard);
            *server.stage_cache.lock().await = None;
        }
    }
    Ok(value)
}
async fn models(State(server): State<Arc<Server>>, Json(input): Json<Role>) -> ApiResult {
    let prepared = {
        let dashboard = server.dashboard.lock().await;
        let yaml = std::fs::read_to_string(&server.config)?;
        let config =
            selected_models(&dashboard, &yaml, input.preset.as_deref()).map_err(invalid)?;
        probe(&config, &dashboard, &input.role).map_err(invalid)?
    };
    let models = prepared.models().await.map_err(invalid)?;
    Ok(output(json!({"models": models})))
}

async fn events(
    State(server): State<Arc<Server>>,
    axum::Extension(session): axum::Extension<auth::Session>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let state = (
        server.events.subscribe(),
        server.stopping.subscribe(),
        server,
        session,
    );
    let stream = futures_util::stream::unfold(
        state,
        |(mut rx, mut stopping, server, session)| async move {
            if *stopping.borrow() {
                return None;
            }
            let received = tokio::select! {
                biased;
                _ = stopping.changed() => return None,
                received = rx.recv() => received,
            };
            let dashboard = server.dashboard.lock().await;
            if session.exp <= crate::timeutil::now_unix()
                || session.epoch < auth::min_session_epoch(&server, &session.user)
                || !dashboard
                    .preferences
                    .admin(&session.user.login, session.user.id)
            {
                return None;
            }
            drop(dashboard);
            match received {
                Ok((name, mut value)) => {
                    crate::redact::json(&mut value);
                    let event = Event::default().event(name).json_data(value).unwrap();
                    Some((Ok(event), (rx, stopping, server, session)))
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(lagged)) => {
                    let event = Event::default()
                        .event("resync")
                        .json_data(json!({"lagged": lagged}))
                        .unwrap();
                    Some((Ok(event), (rx, stopping, server, session)))
                }
                Err(_) => None,
            }
        },
    );
    Sse::new(stream).keep_alive(KeepAlive::default())
}
