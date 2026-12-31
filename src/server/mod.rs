//! GitHub App orchestration; review policy remains in the CLI child.
mod api;
mod app;
mod assets;
mod auth;
mod dashboard;
mod events;
mod external;
mod fixes;
mod guidance;
mod mentions;
mod playbook;
mod pulls;
mod queue;
mod reconcile;
mod runner;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use clap::Args;
use serde::Deserialize;
use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, Notify, Semaphore, broadcast, watch};

#[derive(Args, Clone, Debug)]
pub struct Settings {
    /// Public HTTPS URL reached by GitHub (TLS terminates at your proxy).
    #[arg(long, env = "REVERA_PUBLIC_URL")]
    pub public_url: String,
    #[arg(long, env = "REVERA_LISTEN", default_value = "0.0.0.0:8080")]
    pub listen: SocketAddr,
    #[arg(long, env = "REVERA_DATA_DIR", default_value = "/data")]
    pub data_dir: PathBuf,
    /// Operator-trusted default config; defaults to <data-dir>/revera.yaml.
    #[arg(long, env = "REVERA_CONFIG")]
    pub config: Option<PathBuf>,
    #[arg(long, env = "REVERA_CONCURRENCY", default_value = "2")]
    pub concurrency: usize,
    #[arg(long, env = "REVERA_RECONCILE_MINUTES", default_value = "10")]
    pub reconcile_minutes: u64,
}

pub(super) struct Setup {
    app: Option<app::App>,
    token: Option<String>,
}

pub(super) struct Server {
    settings: Settings,
    config: PathBuf,
    api: app::Api,
    setup: Mutex<Setup>,
    allowed: HashSet<String>,
    queue: Mutex<queue::Queue>,
    notify: Notify,
    seen: Mutex<reconcile::Seen>,
    mentions: Mutex<mentions::Recent>,
    runner: runner::Runner,
    dashboard: Mutex<dashboard::Dashboard>,
    session_key: [u8; 32],
    events: broadcast::Sender<(&'static str, serde_json::Value)>,
    stopping: watch::Sender<bool>,
    workers: Mutex<tokio::task::JoinSet<()>>,
    // External public targets never enter installation inventory or credential paths.
    external: Mutex<external::Store>,
    external_poll: Mutex<()>,
    external_heads: Mutex<std::collections::BTreeMap<String, (i64, String)>>,
    // Connected-account inventory and policy mutations are serialized, never
    // holding a dashboard/queue lock across GitHub requests.
    reconcile_lock: Mutex<()>,
    /// The in-memory seen state has a change whose write to disk failed.
    seen_unsaved: std::sync::atomic::AtomicBool,
    reconcile_request: watch::Sender<u64>,
    /// Monotonically bumped on installation deletion/suspension/revocation so an
    /// in-flight reconcile pass cannot commit a stale snapshot over live removals.
    installation_epoch: std::sync::atomic::AtomicU64,
    /// Per-user minimum session epoch (lowercased login -> min valid epoch +
    /// expiry), persisted under `data_dir` and bumped on logout so previously
    /// issued stateless cookies stay revoked across restarts.
    session_epochs: std::sync::Mutex<std::collections::HashMap<String, auth::SessionEpoch>>,
    /// Serializes logout revocation writes so file I/O never runs under
    /// `session_epochs`, which every authenticated request reads.
    session_epochs_write: Mutex<()>,
    /// Bounded FIFO + set of recent `X-GitHub-Delivery` IDs for deduplicating
    /// redelivered forced-rerun webhooks (`check_run` `rerequested`).
    deliveries: std::sync::Mutex<(std::collections::VecDeque<String>, HashSet<String>)>,
    /// Per-server cache of live PR head SHAs for review staleness checks.
    head_cache: Mutex<api::HeadCache>,
    /// Cached setup stage for unauthenticated `GET /api/session`.
    stage_cache: Mutex<Option<(api::StageKey, &'static str)>>,
    /// One refresh shared by concurrent first sign-ins (see `auth::callback`).
    sign_in_refresh: std::sync::Mutex<Option<auth::Refresh>>,
    installations: Mutex<reconcile::Installations>,
    fixes: Mutex<fixes::Store>,
    fix_notify: Notify,
    guidance_cache: Mutex<guidance::Cache>,
    pulls: std::sync::Mutex<pulls::Cache>,
    playbook: Mutex<()>,
}

impl Server {
    fn config_yaml(&self) -> Result<Option<String>> {
        read_config(&self.settings, &self.config)
    }

    async fn check_preset(&self, preset: Option<&str>) -> Result<()> {
        let Some(preset) = preset else {
            return Ok(());
        };
        let known = self.model_presets().await;
        if preset != crate::config::PRIMARY_MODELS && !known.iter().any(|name| name == preset) {
            bail!("unknown model preset {preset:?}");
        }
        Ok(())
    }

    /// Names a review command or request can use, or none without presets.
    async fn model_presets(&self) -> Vec<String> {
        let Ok(Some(yaml)) = self.config_yaml() else {
            return vec![];
        };
        let Ok(config) = self.dashboard.lock().await.parse(&yaml) else {
            return vec![];
        };
        if config.model_presets.is_empty() {
            return vec![];
        }
        config
            .model_presets
            .into_keys()
            .chain([crate::config::PRIMARY_MODELS.to_string()])
            .collect()
    }

    fn allowed(&self, app: &app::App, owner: &str) -> bool {
        app.owner.eq_ignore_ascii_case(owner) || self.allowed.contains(&owner.to_ascii_lowercase())
    }

    async fn enqueue(&self, job: events::Job) {
        self.enqueue_inner(job, None).await;
    }

    async fn enqueue_inner(
        &self,
        job: events::Job,
        admission: Option<&queue::ReviewAdmission>,
    ) -> bool {
        self.enqueue_checked(job, admission, false).await
    }

    async fn enqueue_reconcile(
        &self,
        job: events::Job,
        admission: &queue::ReviewAdmission,
    ) -> bool {
        self.enqueue_checked(job, Some(admission), true).await
    }

    async fn enqueue_checked(
        &self,
        mut job: events::Job,
        admission: Option<&queue::ReviewAdmission>,
        reconcile: bool,
    ) -> bool {
        let preferences = self.dashboard.lock().await.preferences.clone();
        if job.repo.source() == events::Source::Installed
            && !matches!(job.kind, events::Kind::Remove)
            && preferences.trigger(&job.repo.full_name) == dashboard::Trigger::Off
        {
            return false;
        }
        if matches!(job.trigger.as_str(), "webhook" | "reconcile" | "auto")
            && let events::Kind::Review { pr, .. } = &job.kind
        {
            if preferences.trigger(&job.repo.full_name) != dashboard::Trigger::Auto
                || !preferences.reviewable(pr)
            {
                return false;
            }
            job.trigger = "auto".into();
            job.mode = preferences.mode(&job.repo.full_name);
        }
        let app = self.setup.lock().await.app.clone();
        let mut queue = self.queue.lock().await;
        if job.repo.source() == events::Source::Installed
            && !matches!(job.kind, events::Kind::Remove)
        {
            let installations = self.installations.lock().await;
            if !installations.install_url.is_empty()
                && !installations.installations.iter().any(|i| {
                    i.id == job.repo.installation && i.allowed && !i.suspended && !i.denied
                })
            {
                return false;
            }
            drop(installations);
            let owner = job.repo.full_name.split('/').next().unwrap_or("");
            if let Some(app) = app.as_ref()
                && !self.allowed_owner(app, owner).await
            {
                return false;
            }
        }
        if *self.stopping.borrow() || admission.is_some_and(|token| !queue.admits(job.key(), token))
        {
            return false;
        }
        if reconcile {
            if queue.contains(job.key()) {
                return false;
            }
            if matches!(job.kind, events::Kind::Review { .. }) {
                if !self.pulls.lock().unwrap().current(&job) {
                    return false;
                }
                // Runner completion commits its checkpoint under this same queue
                // lock, so a job built before a later await cannot run twice.
                let current = self.seen.lock().await.review_current(&job);
                if current
                    && !self
                        .dashboard
                        .lock()
                        .await
                        .unconfigured_reviews(&job.repo.full_name)
                        .contains(&job.key().1)
                {
                    return false;
                }
            }
        }
        let previous = queue.pending.get(&job.key()).cloned();
        queue.enqueue(job.clone());
        let mut accepted = queue
            .pending
            .get(&job.key())
            .is_some_and(|j| j.id == job.id);
        let mut skipped = false;
        if accepted && !matches!(job.kind, events::Kind::Remove) {
            let reason = if matches!(job.kind, events::Kind::Review { .. }) {
                format!(
                    "superseded by {}",
                    job.head().chars().take(7).collect::<String>()
                )
            } else {
                "superseded".into()
            };
            let running = queue
                .running
                .get(&job.key())
                .filter(|running| {
                    matches!(job.kind, events::Kind::Review { .. }) && *running.cancel.borrow()
                })
                .map(|running| running.job.clone());
            for previous in previous.into_iter().chain(running) {
                if let Err(e) = self
                    .transition(&previous, "cancelled", Some(reason.clone()))
                    .await
                {
                    tracing::warn!(
                        "job metadata: {}",
                        crate::redact::diagnostic(&e.to_string())
                    );
                }
            }
            let mut summary = dashboard::JobSummary::queued(&job);
            if self.config_yaml().is_ok_and(|yaml| yaml.is_none()) {
                summary.set_state("skipped", Some(runner::UNCONFIGURED.into()));
                skipped = true;
                queue.pending.remove(&job.key());
            }
            if let Err(e) = self.update_job(summary).await {
                queue.pending.remove(&job.key());
                accepted = false;
                tracing::warn!(
                    "job metadata: {}",
                    crate::redact::diagnostic(&e.to_string())
                );
            }
        }
        drop(queue);
        if skipped && let Err(error) = self.prune_jobs().await {
            tracing::warn!(
                "job pruning: {}",
                crate::redact::diagnostic(&error.to_string())
            );
        }
        self.notify.notify_one();
        accepted && !skipped
    }

    async fn allowed_owner(&self, app: &app::App, owner: &str) -> bool {
        self.allowed_account(app, owner, None).await
    }

    /// Unified installed-repository lookup and authorization gate across API,
    /// pulls, and guidance endpoints.
    async fn installed_repo(
        &self,
        owner: &str,
        name: &str,
    ) -> std::result::Result<(app::App, events::Repo), api::Error> {
        let missing = || api::Error(StatusCode::NOT_FOUND, "not found".into());
        let repo = self
            .dashboard
            .lock()
            .await
            .repos
            .get(&format!("{owner}/{name}"))
            .map(|r| r.repo.clone())
            .ok_or_else(missing)?;
        let app = self.setup.lock().await.app.clone().ok_or_else(missing)?;
        if repo.source() != events::Source::Installed
            || !self
                .allowed_owner(&app, repo.full_name.split('/').next().unwrap_or(""))
                .await
        {
            return Err(missing());
        }
        let installations = self.installations.lock().await;
        // Before initial discovery, the persisted inventory is the known installation set.
        let allowed = installations.install_url.is_empty()
            || installations
                .installations
                .iter()
                .any(|i| i.id == repo.installation && i.allowed && !i.suspended);
        drop(installations);
        if !allowed {
            return Err(missing());
        }
        Ok((app, repo))
    }

    async fn allowed_account(&self, app: &app::App, owner: &str, id: Option<u64>) -> bool {
        let dashboard = self.dashboard.lock().await;
        let preferences = &dashboard.preferences;
        preferences.owner_allowed(owner, id, self.implicit_owner(preferences, app, owner, id))
    }

    fn implicit_owner(
        &self,
        preferences: &dashboard::Preferences,
        app: &app::App,
        owner: &str,
        id: Option<u64>,
    ) -> bool {
        self.allowed(app, owner)
            || id
                .or_else(|| {
                    preferences
                        .owner_accounts
                        .get(&owner.to_ascii_lowercase())
                        .copied()
                })
                .is_some_and(|id| {
                    std::iter::once(&app.owner)
                        .chain(self.allowed.iter())
                        .any(|login| {
                            preferences.owner_accounts.get(&login.to_ascii_lowercase()) == Some(&id)
                        })
                })
    }

    fn request_reconcile(&self) {
        self.reconcile_request
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    async fn cancel_job_id(&self, id: &str) -> Result<bool> {
        let mut queue = self.queue.lock().await;
        if let Some(key) = queue
            .pending
            .iter()
            .find(|(_, j)| j.id == id)
            .map(|(k, _)| *k)
        {
            let job = queue.pending.remove(&key).expect("pending job exists");
            let has_other_active = queue.running.contains_key(&key);
            drop(queue);
            self.transition(&job, "cancelled", Some("cancelled".into()))
                .await?;
            if !has_other_active {
                fixes::invalidate(self, key.0, key.2, Some(key.1), "review cancelled").await?;
            }
            return Ok(true);
        }
        if let Some(key) = queue
            .running
            .iter()
            .find(|(_, r)| r.job.id == id)
            .map(|(k, _)| *k)
        {
            let running = queue.running.get(&key).expect("running job exists");
            let _ = running.cancel.send(true);
            let job = running.job.clone();
            let has_pending = queue.pending.contains_key(&key);
            drop(queue);
            self.transition(&job, "cancelled", Some("cancelled".into()))
                .await?;
            if !has_pending {
                fixes::invalidate(self, key.0, key.2, Some(key.1), "review cancelled").await?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    async fn close(&self, key: events::Key) -> Result<()> {
        fixes::invalidate(
            self,
            key.0,
            key.2,
            Some(key.1),
            "PR closed or review cancelled",
        )
        .await?;
        let mut queue = self.queue.lock().await;
        let jobs: Vec<_> = queue
            .pending
            .get(&key)
            .into_iter()
            .chain(queue.running.get(&key).map(|running| &running.job))
            .cloned()
            .collect();
        queue.close(key);
        for job in jobs {
            self.transition(&job, "cancelled", Some("cancelled".into()))
                .await?;
        }
        Ok(())
    }

    async fn remove_repo(&self, repo: events::Repo) -> Result<()> {
        fixes::invalidate(
            self,
            repo.id,
            events::Source::Installed,
            None,
            "repository removed or approval revoked",
        )
        .await?;
        {
            let mut dashboard = self.dashboard.lock().await;
            dashboard.repos.retain(|_, info| info.repo.id != repo.id);
            dashboard::write_inventory(
                &self.settings.data_dir,
                dashboard.installations,
                &dashboard.repos,
            )?;
        }
        self.pulls.lock().unwrap().remove_repo(repo.id);
        let mut queue = self.queue.lock().await;
        for job in queue.remove_repo(repo) {
            self.transition(&job, "cancelled", Some("repository removed".into()))
                .await?;
        }
        self.notify.notify_one();
        Ok(())
    }

    async fn cancel_jobs(&self) -> Result<()> {
        let mut queue = self.queue.lock().await;
        let mut jobs: Vec<_> = std::mem::take(&mut queue.pending).into_values().collect();
        for running in queue.running.values() {
            let _ = running.cancel.send(true);
            jobs.push(running.job.clone());
        }
        for job in jobs {
            self.transition(&job, "cancelled", Some("server shutting down".into()))
                .await?;
        }
        Ok(())
    }

    async fn handle(&self, app: &app::App, event: events::Event) -> Result<()> {
        match event {
            events::Event::Job(job) => self.enqueue(job).await,
            events::Event::Retarget(job) => self.retarget(job).await?,
            events::Event::Close(repo, number) => {
                self.close((repo, number, events::Source::Installed))
                    .await?
            }
            events::Event::Rerequest(repo, number, job) => {
                let admission = self.queue.lock().await.review_admission((
                    repo.id,
                    number,
                    events::Source::Installed,
                ));
                if self
                    .dashboard
                    .lock()
                    .await
                    .preferences
                    .trigger(&repo.full_name)
                    == dashboard::Trigger::Off
                {
                    return Ok(());
                }
                let token = self
                    .api
                    .installation_token(
                        app,
                        repo.installation_id()?,
                        Some(repo.id),
                        app::Permissions::ReadPulls,
                    )
                    .await?;
                let pr = self
                    .api
                    .request(
                        reqwest::Method::GET,
                        &format!("/repos/{}/pulls/{number}", repo.full_name),
                        &token,
                        None,
                    )
                    .await?;
                if pr["state"].as_str() != Some("closed") {
                    let mode = self
                        .dashboard
                        .lock()
                        .await
                        .preferences
                        .mode(&repo.full_name);
                    // GitHub's re-run offers no choices, so repeat the review's models
                    // unless that preset is gone.
                    let mut preset = match &job {
                        Some(id) => self
                            .dashboard
                            .lock()
                            .await
                            .jobs
                            .get(id)
                            .filter(|job| job.repo == repo.full_name && job.pr == Some(number))
                            .and_then(|job| job.preset.clone()),
                        None => None,
                    };
                    if self.check_preset(preset.as_deref()).await.is_err() {
                        preset = None;
                    }
                    self.enqueue_inner(
                        events::Job {
                            id: uuid::Uuid::new_v4().simple().to_string(),
                            trigger: "rerun".into(),
                            comment: None,
                            mode,
                            preset,
                            repo,
                            kind: events::Kind::Review {
                                number,
                                pr,
                                force: true,
                            },
                        },
                        Some(&admission),
                    )
                    .await;
                }
            }
            events::Event::Mention(request) => mentions::handle(self, app, request).await?,
            events::Event::RemoveRepos(repos) => {
                for repo in repos {
                    self.remove_repo(repo).await?;
                }
            }
            events::Event::RemoveInstallation(id) => {
                let mut repos: Vec<_> = self
                    .seen
                    .lock()
                    .await
                    .0
                    .values()
                    .filter(|r| r.repo.installation == Some(id))
                    .map(|r| r.repo.clone())
                    .collect();
                {
                    let queue = self.queue.lock().await;
                    repos.extend(
                        queue
                            .pending
                            .values()
                            .chain(queue.running.values().map(|r| &r.job))
                            .filter(|j| j.repo.installation == Some(id))
                            .map(|j| j.repo.clone()),
                    );
                }
                repos.extend(
                    self.dashboard
                        .lock()
                        .await
                        .repos
                        .values()
                        .filter(|info| info.repo.installation == Some(id))
                        .map(|info| info.repo.clone()),
                );
                repos.sort_by_key(|repo| repo.id);
                repos.dedup_by_key(|repo| repo.id);
                for repo in repos {
                    self.remove_repo(repo).await?;
                }
            }
            events::Event::Ignore => {}
        }
        Ok(())
    }
}

fn read_config(settings: &Settings, path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(yaml) => Ok(Some(yaml)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && settings.config.is_none() => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
async fn initialize(
    settings: Settings,
    runner: runner::Runner,
    api: app::Api,
) -> Result<Arc<Server>> {
    initialize_inner(settings, runner, api, true).await
}

async fn initialize_inner(
    mut settings: Settings,
    runner: runner::Runner,
    api: app::Api,
    recover_sync: bool,
) -> Result<Arc<Server>> {
    let url = url::Url::parse(&settings.public_url).context("invalid --public-url")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("--public-url must be an HTTPS URL without credentials, query or fragment");
    }
    if settings.concurrency == 0 || settings.reconcile_minutes == 0 {
        bail!("concurrency and reconcile-minutes must be positive");
    }
    settings.public_url = settings.public_url.trim_end_matches('/').into();
    let cwd = std::env::current_dir()?;
    let mut data_dir = PathBuf::new();
    for component in cwd.join(&settings.data_dir).components() {
        match component {
            std::path::Component::ParentDir => {
                data_dir.pop();
            }
            std::path::Component::CurDir => {}
            other => data_dir.push(other),
        }
    }
    settings.data_dir = data_dir;
    // Check every component, not only the final data directory.
    let relative = settings
        .data_dir
        .strip_prefix("/")
        .context("data directory must be absolute")?;
    crate::fsutil::ensure_dir(std::path::Path::new("/"), relative)?;
    settings.data_dir = settings.data_dir.canonicalize()?;
    for dir in ["repos", "jobs", "cache", "external", "fixes"] {
        crate::fsutil::ensure_dir(&settings.data_dir, std::path::Path::new(dir))?;
    }
    let config = settings
        .config
        .as_ref()
        .map(|p| cwd.join(p))
        .unwrap_or_else(|| settings.data_dir.join("revera.yaml"));
    let seen = dashboard::read_json::<reconcile::Seen>(&settings.data_dir, "seen.json")?;
    let mentions = mentions::Recent::load(&settings.data_dir)?;
    let mut dashboard = dashboard::Dashboard::load(&settings.data_dir, &seen)?;
    let session_key = auth::key(&settings.data_dir)?;
    let yaml = read_config(&settings, &config).with_context(|| {
        format!(
            "server default config {} must exist and be valid",
            config.display()
        )
    })?;
    let config = if let Some(yaml) = yaml.as_deref() {
        dashboard.parse(yaml)?.check_trust(true)?;
        config.canonicalize()?
    } else {
        config
    };
    if config.starts_with(settings.data_dir.join("repos"))
        || config.starts_with(settings.data_dir.join("external"))
    {
        bail!("server default config must be outside the repository workspaces");
    }
    dashboard.sync_health(&settings.data_dir, yaml.as_deref(), &session_key)?;
    let app_path = settings.data_dir.join("app.json");
    crate::fsutil::check_regular_target(&app_path)?;
    let app = if app_path.exists() {
        let app: app::App = serde_json::from_slice(&std::fs::read(app_path)?)?;
        app.register_secrets();
        app.jwt()?;
        Some(app)
    } else {
        None
    };
    let token = if app.is_none() {
        let path = settings.data_dir.join("setup-token");
        crate::fsutil::check_regular_target(&path)?;
        let token = if path.exists() {
            std::fs::read_to_string(path)?
        } else {
            let token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            crate::fsutil::write_secret_atomic(
                &settings.data_dir,
                "setup-token",
                token.as_bytes(),
            )?;
            token
        };
        // The contract's one bootstrap link is the sole intentional token disclosure.
        eprintln!(
            "open {}/setup?token={} to create the GitHub App",
            settings.public_url, token
        );
        Some(token)
    } else {
        None
    };
    let allowed = std::env::var("REVERA_ALLOWED_OWNERS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let external = external::Store::load(&settings.data_dir)?;
    dashboard.preferences.external.validate()?;
    dashboard.preferences.fixes.validate()?;
    let fixes = fixes::Store::load(&settings.data_dir)?;
    let session_epochs = auth::load_session_epochs(&settings.data_dir)?;
    let server = Arc::new(Server {
        settings,
        config,
        api,
        setup: Mutex::new(Setup { app, token }),
        allowed,
        queue: Mutex::new(queue::Queue::default()),
        notify: Notify::new(),
        seen: Mutex::new(seen),
        mentions: Mutex::new(mentions),
        runner,
        dashboard: Mutex::new(dashboard),
        session_key,
        events: broadcast::channel(1024).0,
        stopping: watch::channel(false).0,
        workers: Mutex::new(tokio::task::JoinSet::new()),
        external: Mutex::new(external),
        external_poll: Mutex::new(()),
        external_heads: Mutex::new(std::collections::BTreeMap::new()),
        reconcile_lock: Mutex::new(()),
        seen_unsaved: std::sync::atomic::AtomicBool::new(false),
        reconcile_request: watch::channel(0).0,
        installation_epoch: std::sync::atomic::AtomicU64::new(0),
        session_epochs: std::sync::Mutex::new(session_epochs),
        session_epochs_write: Mutex::new(()),
        deliveries: std::sync::Mutex::new((std::collections::VecDeque::new(), HashSet::new())),
        head_cache: Mutex::new(api::HeadCache::new()),
        stage_cache: Mutex::new(None),
        sign_in_refresh: std::sync::Mutex::new(None),
        installations: Mutex::new(reconcile::Installations::default()),
        fixes: Mutex::new(fixes),
        fix_notify: Notify::new(),
        guidance_cache: Mutex::new(guidance::Cache::default()),
        pulls: std::sync::Mutex::new(pulls::Cache::default()),
        playbook: Mutex::new(()),
    });
    if recover_sync && let Err(error) = server.recover_checks().await {
        tracing::warn!(
            "orphan check recovery: {}",
            crate::redact::diagnostic(&error.to_string())
        );
    }
    Ok(server)
}

pub async fn serve(settings: Settings) -> Result<()> {
    let api = app::Api::new(
        std::env::var("GITHUB_API_URL").unwrap_or_else(|_| "https://api.github.com".into()),
    )?;
    let server = initialize_inner(settings, runner::Runner::current()?, api, false).await?;
    let listener = tokio::net::TcpListener::bind(server.settings.listen).await?;
    let recovery = server.clone();
    tokio::spawn(async move {
        let _guard = recovery.reconcile_lock.lock().await;
        if let Err(error) = recovery.recover_checks().await {
            tracing::warn!(
                "orphan check recovery: {}",
                crate::redact::diagnostic(&error.to_string())
            );
        }
    });
    serve_until(
        server,
        listener,
        shutdown(),
        std::time::Duration::from_secs(10),
    )
    .await
}

async fn serve_until(
    server: Arc<Server>,
    listener: tokio::net::TcpListener,
    signal: impl std::future::Future<Output = ()>,
    deadline: std::time::Duration,
) -> Result<()> {
    let scheduler = tokio::spawn(dispatch(server.clone()));
    let fix_scheduler = tokio::spawn(fixes::dispatch(server.clone()));
    let reconcile = tokio::spawn(reconcile::loop_forever(server.clone()));
    let (drain, mut draining) = watch::channel(false);
    let http = axum::serve(listener, router(server.clone())).with_graceful_shutdown(async move {
        let _ = draining.wait_for(|draining| *draining).await;
    });
    let http = std::future::IntoFuture::into_future(http);
    tokio::pin!(http);
    let result = tokio::select! {
        result = &mut http => Some(result),
        _ = signal => None,
    };
    server.stopping.send_replace(true);
    scheduler.abort();
    fix_scheduler.abort();
    reconcile.abort();
    let _ = tokio::join!(scheduler, fix_scheduler, reconcile);
    let fixes_stopped = fixes::shutdown(&server).await;
    let cancelled = server.cancel_jobs().await;
    drain.send_replace(true);
    let finished = tokio::time::timeout(deadline, async {
        let result = match result {
            Some(result) => result,
            None => http.await,
        };
        while server.workers.lock().await.join_next().await.is_some() {}
        result
    })
    .await;
    match finished {
        Ok(result) => result?,
        Err(_) => {
            tracing::warn!("shutdown drain deadline reached");
            let mut workers = server.workers.lock().await;
            workers.abort_all();
            while workers.join_next().await.is_some() {}
        }
    }
    cancelled?;
    fixes_stopped?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn dispatch(server: Arc<Server>) {
    let semaphore = Arc::new(Semaphore::new(server.settings.concurrency));
    loop {
        server.notify.notified().await;
        loop {
            let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                break;
            };
            let external_limit = server
                .dashboard
                .lock()
                .await
                .preferences
                .external
                .concurrency;
            let mut queue = server.queue.lock().await;
            if *server.stopping.borrow() {
                return;
            }
            let Some((job, cancel)) = queue.take_with_external_limit(external_limit) else {
                break;
            };
            drop(queue);
            let worker = server.clone();
            let mut workers = server.workers.lock().await;
            while workers.try_join_next().is_some() {}
            workers.spawn(async move {
                runner::run(worker.clone(), &job, cancel).await;
                let mut queue = worker.queue.lock().await;
                if queue
                    .running
                    .get(&job.key())
                    .is_some_and(|r| r.job.id == job.id)
                {
                    queue.running.remove(&job.key());
                }
                drop(queue);
                fixes::refresh_review_status(&worker, &job).await;
                drop(permit);
                worker.notify.notify_one();
            });
        }
    }
}

fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/", get(status))
        .route("/setup", get(auth::setup))
        .route("/setup/callback", get(callback))
        .route("/auth/login", get(auth::login))
        .route("/auth/callback", get(auth::callback))
        .route("/webhook", post(webhook))
        .merge(api::router(server.clone()))
        .fallback(assets::serve)
        .layer(DefaultBodyLimit::max(25 * 1024 * 1024))
        .with_state(server)
}

async fn status() -> Response {
    assets::page("/")
}

#[derive(Deserialize, Default)]
struct SetupQuery {
    #[serde(default)]
    token: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

async fn callback(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(query): Query<SetupQuery>,
) -> Response {
    {
        let setup = server.setup.lock().await;
        if setup.app.is_some() {
            return StatusCode::NOT_FOUND.into_response();
        }
        let valid_state = auth::setup_nonce(&server, &headers)
            .is_some_and(|nonce| app::token_matches(&nonce, &query.state))
            || setup
                .token
                .as_ref()
                .is_some_and(|t| app::token_matches(t, &query.state));
        if !valid_state
            || query.code.is_empty()
            || !query
                .code
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    let result: Result<app::App> = async {
        let value = server
            .api
            .request(
                reqwest::Method::POST,
                &format!("/app-manifests/{}/conversions", query.code),
                "",
                None,
            )
            .await?;
        let app = app::App::from_conversion(&value)?;
        Ok(app)
    }
    .await;
    match result {
        Ok(app) => {
            let mut setup = server.setup.lock().await;
            if setup.app.is_some() {
                return StatusCode::NOT_FOUND.into_response();
            }
            if let Err(e) = (|| -> Result<()> {
                crate::fsutil::write_secret_atomic(
                    &server.settings.data_dir,
                    "app.json",
                    &serde_json::to_vec_pretty(&app)?,
                )
            })() {
                tracing::warn!(
                    "app setup failed: {}",
                    crate::redact::diagnostic(&format!("{e:#}"))
                );
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            let redirect = format!("{}/auth/login", server.settings.public_url);
            setup.app = Some(app);
            setup.token = None;
            drop(setup);
            *server.stage_cache.lock().await = None;
            if let Err(e) = std::fs::remove_file(server.settings.data_dir.join("setup-token")) {
                tracing::warn!(
                    "cannot delete setup token: {}",
                    crate::redact::diagnostic(&e.to_string())
                );
            }
            server.notify.notify_one();
            Redirect::to(&redirect).into_response()
        }
        Err(e) => {
            tracing::warn!(
                "app setup failed: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            );
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

async fn webhook(State(server): State<Arc<Server>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let Some(app) = server.setup.lock().await.app.clone() else {
        return StatusCode::UNAUTHORIZED;
    };
    let signature = headers
        .get("X-Hub-Signature-256")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !app::signature_valid(&app.webhook_secret, &body, signature) {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    let event = headers
        .get("X-GitHub-Event")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if event == "ping" {
        return StatusCode::OK;
    }
    // Lifecycle events from unapproved installers can refresh account status,
    // but must never reach the job mapper (or expose their repositories).
    if reconcile::installation_event(event, &payload) {
        let account = &payload["installation"]["account"];
        // Only an approved account has repositories that a running reconcile
        // pass could bring back. Anyone can install a public App, and their
        // events must not make every pass start over.
        let approved_removal = matches!(
            payload["action"].as_str(),
            Some("deleted" | "removed" | "suspend")
        ) && server
            .allowed_account(
                &app,
                account["login"].as_str().unwrap_or(""),
                account["id"].as_u64(),
            )
            .await;
        if approved_removal {
            server
                .installation_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        if event == "installation"
            && matches!(payload["action"].as_str(), Some("deleted" | "suspend"))
        {
            let mut inventory = server.installations.lock().await;
            for installation in inventory
                .installations
                .iter_mut()
                .filter(|i| i.id == payload["installation"]["id"].as_u64())
            {
                installation.suspended = true;
                installation.status = "suspended".into();
                installation.repo_count = None;
            }
        }
        if approved_removal {
            let mapped = if payload["action"] == "suspend" {
                payload["installation"]["id"]
                    .as_u64()
                    .map(events::Event::RemoveInstallation)
                    .ok_or_else(|| anyhow::anyhow!("missing installation"))
            } else {
                events::map_with_preferences(
                    event,
                    &payload,
                    app.id,
                    &server.dashboard.lock().await.preferences,
                )
            };
            match mapped {
                Ok(removal) => {
                    if let Err(error) = server.handle(&app, removal).await {
                        tracing::warn!(
                            "installation removal: {}",
                            crate::redact::diagnostic(&format!("{error:#}"))
                        );
                    }
                }
                Err(_) => return StatusCode::BAD_REQUEST,
            }
        }
        server.request_reconcile();
        return StatusCode::ACCEPTED;
    }
    let owner = &payload["repository"]["owner"];
    if !server
        .allowed_account(
            &app,
            owner["login"].as_str().unwrap_or(""),
            owner["id"].as_u64(),
        )
        .await
    {
        tracing::warn!("ignored webhook from an owner outside the allowed owners");
        return StatusCode::ACCEPTED;
    }
    let preferences = server.dashboard.lock().await.preferences.clone();
    if event == "pull_request" {
        if let (Some(repo), Some(number)) = (
            payload["repository"]["id"].as_u64(),
            payload["number"].as_u64(),
        ) {
            server
                .queue
                .lock()
                .await
                .observe_pull((repo, number, events::Source::Installed));
        }
        server.pulls.lock().unwrap().webhook(&payload);
    }
    if event == "check_run" && payload["action"] == "requested_action" {
        tokio::spawn(async move {
            if let Err(error) = fixes::check_action(&server, &app, &payload).await {
                tracing::warn!(
                    "fix check action: {}",
                    crate::redact::diagnostic(&error.to_string())
                );
            }
        });
        return StatusCode::ACCEPTED;
    }
    let mapped = if event == "issue_comment" {
        let presets = server.model_presets().await;
        mentions::event(&payload, &app.slug, &preferences, &presets)
            .map(|request| request.map_or(events::Event::Ignore, events::Event::Mention))
    } else {
        events::map_with_preferences(event, &payload, app.id, &preferences)
    };
    let Ok(mapped_event) = mapped else {
        return StatusCode::BAD_REQUEST;
    };
    let delivery_id = if matches!(mapped_event, events::Event::Rerequest(..))
        && let Some(delivery) = headers
            .get("X-GitHub-Delivery")
            .and_then(|h| h.to_str().ok())
            .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        let mut deliveries = server
            .deliveries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !deliveries.1.insert(delivery.to_owned()) {
            return StatusCode::ACCEPTED;
        }
        deliveries.0.push_back(delivery.to_owned());
        while deliveries.0.len() > 4096 {
            if let Some(old) = deliveries.0.pop_front() {
                deliveries.1.remove(&old);
            }
        }
        Some(delivery.to_owned())
    } else {
        None
    };
    if let events::Event::Job(job) = &mapped_event
        && matches!(job.kind, events::Kind::Index)
    {
        let sha = if job.trigger == "pull_request" {
            payload["pull_request"]["base"]["sha"].as_str()
        } else {
            payload["after"].as_str()
        };
        if let Some(sha) = sha
            && server.seen.lock().await.index_current(job.repo.id, sha)
        {
            return StatusCode::ACCEPTED;
        }
    }
    // Apply ordinary queue mutations in delivery order; only API work is detached.
    if matches!(
        mapped_event,
        events::Event::Rerequest(..) | events::Event::Mention(_)
    ) {
        let server = server.clone();
        tokio::spawn(async move {
            if let Err(e) = server.handle(&app, mapped_event).await {
                if let Some(id) = delivery_id {
                    let mut deliveries = server
                        .deliveries
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if deliveries.1.remove(&id) {
                        deliveries.0.retain(|existing| existing != &id);
                    }
                }
                tracing::warn!(
                    "webhook work failed: {}",
                    crate::redact::diagnostic(&format!("{e:#}"))
                );
            }
        });
    } else if let Err(e) = server.handle(&app, mapped_event).await {
        tracing::warn!(
            "webhook work failed: {}",
            crate::redact::diagnostic(&format!("{e:#}"))
        );
    }
    StatusCode::ACCEPTED
}
