use crate::config::{Config, PublishMode, Strategy};
use crate::pipeline::common::ReviewRequest;
use crate::pipeline::run as pipeline_run;
use crate::report::{RunStatus, surfaced_ids};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "revera",
    about = "Provider-independent PR reviewer with Vera retrieval",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(hide = true)]
    Fix {
        #[command(subcommand)]
        command: crate::fix::FixCommand,
    },
    /// Run a self-hosted GitHub App backend.
    Serve(crate::server::Settings),
    Review(Box<ReviewArgs>),
    /// Build or refresh the Vera index without reviewing.
    Index {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        profile: Option<String>,
    },
    Doctor {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        model_preset: Option<String>,
        #[arg(long)]
        strategy: Option<StrategyArg>,
        #[arg(long)]
        publish: Option<PublishArg>,
    },
    CacheInfo {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Print the Vera index cache identity (backend, embedding model,
    /// exclusions, ...) as a short hash. Investigator/validator settings
    /// do not affect it.
    CacheKey {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        profile: Option<String>,
        /// PR event JSON: an in-checkout config is read from the event's
        /// base commit, exactly as `review --event` does.
        #[arg(long)]
        event: Option<PathBuf>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum StrategyArg {
    Baseline,
    Delegated,
    Panel,
}

#[derive(Clone, Copy, ValueEnum)]
enum PublishArg {
    DryRun,
    Comment,
}

pub async fn run() -> i32 {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Fix { command } => crate::fix::cli(command).await,
        Cmd::Serve(settings) => match crate::server::serve(settings).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {}", crate::redact::diagnostic(&format!("{e:#}")));
                1
            }
        },
        Cmd::Index {
            repo,
            config,
            profile,
        } => index(repo, config, profile).await,
        Cmd::Doctor {
            repo,
            config,
            profile,
            model_preset,
            strategy,
            publish,
        } => doctor(repo, config, profile, model_preset, strategy, publish).await,
        Cmd::CacheInfo { repo } => cache_info(&repo),
        Cmd::CacheKey {
            config,
            profile,
            event,
            repo,
        } => cache_key(config, profile, event, repo).await,
        Cmd::Review(args) => review(*args).await,
    }
}

#[derive(clap::Args)]
struct ReviewArgs {
    #[arg(long, default_value = ".")]
    repo: PathBuf,
    #[arg(long)]
    base: Option<String>,
    #[arg(long)]
    head: Option<String>,
    /// GitHub event payload path (pull_request / pull_request_target).
    #[arg(long)]
    event: Option<PathBuf>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    profile: Option<String>,
    /// Use a `model_presets` entry instead of `models`.
    #[arg(long)]
    model_preset: Option<String>,
    /// Override the repository guidance level (base commit only).
    #[arg(long, value_enum)]
    guidance: Option<crate::config::GuidanceMode>,
    /// Append operator review notes from a UTF-8 file (8000 characters total).
    #[arg(long)]
    notes_file: Option<PathBuf>,
    /// Load trusted reviewer method and defect classes from an operator directory.
    #[arg(long)]
    playbook_dir: Option<PathBuf>,
    #[arg(long)]
    strategy: Option<StrategyArg>,
    #[arg(long)]
    publish: Option<PublishArg>,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    body_file: Option<PathBuf>,
    /// Re-review even when the patch is identical to stored state.
    #[arg(long)]
    force: bool,
    /// Override the GitHub bot identity (for installation tokens).
    #[arg(long)]
    bot_login: Option<String>,
    /// Private external review: operator config only, no GitHub API, no repo guidance.
    #[arg(long)]
    private: bool,
    /// Dashboard deep link for this review.
    #[arg(long)]
    review_url: Option<String>,
    /// Offer link only; does not authorize fix execution.
    #[arg(long)]
    fix_url: Option<String>,
}

/// Report an unusable `--out` before any state is saved or model is called.
async fn output_usable(repo: &std::path::Path, out: &std::path::Path) -> bool {
    if crate::git::is_repo(repo).await
        && let Err(e) = crate::fsutil::check_output(repo, out)
    {
        eprintln!(
            "error: cannot write {}: {}",
            out.display(),
            crate::redact::diagnostic(&format!("{e:#}"))
        );
        return false;
    }
    true
}

fn load_cfg_unvalidated(
    path: Option<&std::path::Path>,
    profile: Option<&str>,
) -> Result<(PathBuf, Config), String> {
    let p = Config::find(path).map_err(|e| format!("{e:#}"))?;
    let mut c = Config::load(&p).map_err(|e| format!("{e:#}"))?;
    if let Some(pr) = profile {
        c.apply_profile(pr).map_err(|e| format!("{e:#}"))?;
    }
    Ok((p, c))
}

fn select_models(cfg: &mut Config, preset: Option<&str>) -> Result<(), String> {
    preset.map_or(Ok(()), |name| {
        cfg.apply_model_preset(name).map_err(|e| format!("{e:#}"))
    })
}

/// True when the server runner is enforcing a per-repo isolated Vera home.
fn server_isolated_vera_home() -> bool {
    std::env::var_os("REVERA_SERVER_JOB").as_deref() == Some(std::ffi::OsStr::new("1"))
        && std::env::var_os("REVERA_VERA_HOME").is_some_and(|v| !v.is_empty())
}

async fn index(repo: PathBuf, config: Option<PathBuf>, profile: Option<String>) -> i32 {
    let result: anyhow::Result<()> = async {
        let (_, mut cfg) = load_cfg_unvalidated(config.as_deref(), profile.as_deref())
            .map_err(anyhow::Error::msg)?;
        if server_isolated_vera_home() {
            cfg.vera.home = None;
        }
        if !cfg.vera.enabled {
            println!("vera is disabled by config; nothing to index");
            return Ok(());
        }
        // trust before credentials, as in review: no key is resolved for a
        // reserved variable name or a malformed endpoint
        let managed = std::env::var_os("REVERA_SERVER_JOB").is_some()
            || std::env::var_os("GITHUB_ACTIONS").is_some()
            || std::env::var_os("CI").is_some();
        cfg.check_trust(managed)?;
        let repo = crate::git::repo_root(&repo);
        let vera = crate::vera::VeraClient::from_config(&cfg.vera, &repo)?;
        vera.configure().await?;
        // ensure_index logs the vera summary; stdout says where the result is
        vera.ensure_index().await?;
        println!(
            "index ready: {} (identity {})",
            repo.join(".vera").display(),
            vera.index_key
        );
        Ok(())
    }
    .await;
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {}", crate::redact::diagnostic(&format!("{e:#}")));
            1
        }
    }
}

/// Lexically normalize `p` against `cwd` (no symlink resolution: a
/// symlink inside the checkout must not make PR content look external).
fn lexical_abs(cwd: &std::path::Path, p: &std::path::Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in cwd.join(p).components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Where the review configuration came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigOrigin {
    /// Local run: the working-tree file.
    WorkingTree(PathBuf),
    /// Event mode, config inside the checkout: read from the immutable
    /// base revision, never the PR head.
    Base { path: String, sha: String },
    /// Event mode, config outside the checkout (operator-provided).
    External(PathBuf),
}

impl std::fmt::Display for ConfigOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WorkingTree(p) => write!(f, "{}", p.display()),
            Self::Base { path, sha } => write!(f, "{path} at base {sha}"),
            Self::External(p) => write!(f, "{} (external)", p.display()),
        }
    }
}

/// Maximum size of a config file read from git.
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

/// Event-mode config: a path inside the checkout is read from the base
/// commit (the PR cannot change the config that holds its credentials);
/// a path outside it is an operator-supplied trusted file.
pub async fn load_event_config(
    repo: &std::path::Path,
    config: Option<&std::path::Path>,
    profile: Option<&str>,
    base_sha: &str,
) -> Result<(ConfigOrigin, Config), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let wanted = config.unwrap_or(std::path::Path::new("revera.yaml"));
    let abs = lexical_abs(&cwd, wanted);
    let root = crate::git::repo_root(repo);
    // a path that only resolves into the checkout through a symlink is
    // still PR content; canonicalize before lexical `..` collapse so a
    // symlink followed by `..` resolves the same way the OS opens it
    let canon = cwd.join(wanted).canonicalize().ok();
    let inside = abs
        .strip_prefix(&root)
        .ok()
        .or_else(|| canon.as_deref().and_then(|c| c.strip_prefix(&root).ok()));
    let (origin, mut cfg) = match inside {
        Some(rel) => {
            // the base commit holds the trusted config (shallow checkouts
            // may not have it yet)
            if !crate::git::has_commit(&root, base_sha).await {
                crate::git::fetch_sha(&root, base_sha)
                    .await
                    .map_err(|e| format!("cannot fetch base sha {base_sha}: {e:#}"))?;
            }
            let rel = rel
                .to_str()
                .ok_or("config path is not valid UTF-8")?
                .replace('\\', "/");
            let bytes = crate::git::read_blob(&root, base_sha, &rel, MAX_CONFIG_BYTES)
                .await
                .map_err(|e| format!("{e:#}"))?
                .ok_or_else(|| {
                    format!(
                        "config {rel} is not a regular file at base {base_sha}; in event mode the config is read from the base revision (merge it first, or pass an absolute --config outside the checkout)"
                    )
                })?;
            let text =
                String::from_utf8(bytes).map_err(|_| format!("config {rel} is not UTF-8"))?;
            let origin = ConfigOrigin::Base {
                path: rel,
                sha: base_sha.to_string(),
            };
            let cfg = Config::parse(&text, &origin.to_string()).map_err(|e| format!("{e:#}"))?;
            (origin, cfg)
        }
        None => (
            ConfigOrigin::External(abs.clone()),
            Config::load(&abs).map_err(|e| format!("{e:#}"))?,
        ),
    };
    if let Some(pr) = profile {
        cfg.apply_profile(pr).map_err(|e| format!("{e:#}"))?;
    }
    Ok((origin, cfg))
}

fn strategy_arg(s: StrategyArg) -> Strategy {
    match s {
        StrategyArg::Baseline => Strategy::Baseline,
        StrategyArg::Delegated => Strategy::Delegated,
        StrategyArg::Panel => Strategy::Panel,
    }
}

fn publish_arg(p: PublishArg) -> PublishMode {
    match p {
        PublishArg::DryRun => PublishMode::DryRun,
        PublishArg::Comment => PublishMode::Comment,
    }
}

/// Fork PR skipped before any model, Vera or credential access: write the
/// partial report and return exit 2.
fn fork_skip(
    a: &ReviewArgs,
    e: &crate::github::event::PrEvent,
    strategy: Strategy,
    reason: &str,
) -> i32 {
    let repo = crate::git::repo_root(&a.repo);
    let rep = crate::report::RunReport {
        status: crate::report::RunStatus::Partial,
        reason: Some(reason.into()),
        base: e.base_sha.clone(),
        head: e.head_sha.clone(),
        strategy: format!("{:?}", strategy).to_lowercase(),
        findings: vec![],
        carried: vec![],
        rechecks: vec![],
        plan: crate::report::PublicationPlan {
            inline: vec![],
            summary_markdown: crate::report::summary_markdown(&crate::report::Summary {
                coverage: "nothing; the pull request was not reviewed",
                status: Some(RunStatus::Partial),
                reason: Some(reason),
                strategy: "none",
                ..Default::default()
            }),
            state: crate::state::ReviewState::default(),
            publish_uncertain: false,
        },
        ledger: crate::report::LedgerReport {
            requests: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_prompt_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            by_route: vec![],
            fallback_events: vec![],
            unavailable_routes: vec![],
            wall_ms: 0,
        },
        publication: crate::report::Publication {
            mode: "dry-run".into(),
            skipped_reason: Some(reason.into()),
            ..Default::default()
        },
        coverage_gaps: vec![],
        timing: Default::default(),
        stats: Default::default(),
    };
    print!("{}", rep.plan.summary_markdown);
    let out = a
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(".revera/last-report.json"));
    if let Err(e) = write_report(&repo, &out, &rep) {
        eprintln!("error: cannot write {}: {e:#}", out.display());
    }
    eprintln!("report: {}", out.display());
    2
}

/// Returns true if `path` (lexically or after resolving symlinks) sits inside
/// `repo`. Canonicalizes `cwd` first so symlinked roots (e.g. `/tmp` ->
/// `/private/tmp`) cannot hide an in-checkout path.
fn is_inside_checkout(repo: &std::path::Path, path: &std::path::Path) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd_canon = cwd.canonicalize().unwrap_or_else(|_| cwd.clone());
    let root = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let inside = |p: &std::path::Path| p.starts_with(repo) || p.starts_with(&root);
    let abs = lexical_abs(&cwd, path);
    let abs_canon = lexical_abs(&cwd_canon, path);
    // Canonicalize the uncollapsed path first so `symlink/..` matches OS resolution.
    let raw_canon = cwd.join(path).canonicalize().ok();
    inside(&abs)
        || inside(&abs_canon)
        || raw_canon.as_deref().is_some_and(inside)
        || abs.canonicalize().is_ok_and(|p| inside(&p))
}

async fn review(a: ReviewArgs) -> i32 {
    let strategy = a.strategy.map(strategy_arg);
    let repo = crate::git::repo_root(&a.repo);

    // ---- event mode ----
    let ev = match &a.event {
        Some(p) => match crate::github::event::parse(p) {
            Ok(e) => Some(e),
            Err(e) => {
                eprintln!("error: {}", crate::redact::diagnostic(&format!("{e:#}")));
                return 1;
            }
        },
        None => None,
    };
    if let Some(e) = &ev
        && (!crate::git::is_oid(&e.base_sha) || !crate::git::is_oid(&e.head_sha))
    {
        eprintln!("error: event base/head are not full commit ids");
        return 1;
    }
    // credentials are not checked here: the fork guard must run (and emit
    // its partial report) before any credential check can abort the run
    let loaded = if a.private {
        match a.config.as_deref() {
            Some(path) if ev.is_some() => {
                if is_inside_checkout(&repo, path) {
                    Err("--private requires operator --config outside the checkout".into())
                } else {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let abs = lexical_abs(&cwd, path);
                    load_cfg_unvalidated(Some(&abs), a.profile.as_deref())
                        .map(|(_, cfg)| (ConfigOrigin::External(abs), cfg))
                }
            }
            _ => {
                Err("--private requires --event and operator --config outside the checkout".into())
            }
        }
    } else {
        match &ev {
            Some(e) => {
                load_event_config(
                    &repo,
                    a.config.as_deref(),
                    a.profile.as_deref(),
                    &e.base_sha,
                )
                .await
            }
            None => load_cfg_unvalidated(a.config.as_deref(), a.profile.as_deref())
                .map(|(p, c)| (ConfigOrigin::WorkingTree(p), c)),
        }
    };
    let loaded = loaded.and_then(|(origin, mut cfg)| {
        select_models(&mut cfg, a.model_preset.as_deref())?;
        Ok((origin, cfg))
    });
    let (origin, mut cfg) = match loaded {
        Ok(c) => c,
        Err(err) => {
            let safe_err = crate::redact::diagnostic(&err);
            // no trusted base config: a fork cannot be reviewed with
            // credentials anyway, so report the skip instead of failing
            if let Some(e) = ev.as_ref().filter(|e| e.is_fork())
                && !a.private
                && a.publish.is_some_and(|p| matches!(p, PublishArg::Comment))
            {
                eprintln!("config: {safe_err}");
                let reason = "fork PR: review skipped (no trusted base config)";
                eprintln!(
                    "revera: {reason} ({} -> {})",
                    e.head_repo_full_name, e.repo_full_name
                );
                return fork_skip(&a, e, strategy.unwrap_or_default(), reason);
            }
            eprintln!("error: {safe_err}");
            return 1;
        }
    };
    if let Some(login) = &a.bot_login {
        cfg.github.bot_login.clone_from(login);
    }
    // Resolve the operator's root once, then check and load that same path.
    let playbook_dir = match a
        .playbook_dir
        .as_deref()
        .map(std::path::Path::canonicalize)
        .transpose()
    {
        Ok(path) => path,
        Err(error) => {
            eprintln!(
                "error: resolve --playbook-dir: {}",
                crate::redact::diagnostic(&error.to_string())
            );
            return 1;
        }
    };
    let notes_file = match a
        .notes_file
        .as_deref()
        .filter(|_| !a.private)
        .map(std::path::Path::canonicalize)
        .transpose()
    {
        Ok(path) => path,
        Err(error) => {
            eprintln!(
                "error: resolve --notes-file: {}",
                crate::redact::diagnostic(&error.to_string())
            );
            return 1;
        }
    };
    // event mode: a notes file inside the checkout is PR content, and notes
    // are trusted operator instructions
    for (flag, path) in [
        (
            "--notes-file",
            a.notes_file.as_deref().filter(|_| !a.private),
        ),
        ("--notes-file", notes_file.as_deref()),
        ("--playbook-dir", a.playbook_dir.as_deref()),
        ("--playbook-dir", playbook_dir.as_deref()),
    ] {
        let Some(path) = path.filter(|_| ev.is_some()) else {
            continue;
        };
        if is_inside_checkout(&repo, path) {
            eprintln!("error: in event mode {flag} must be outside the checkout");
            return 1;
        }
    }
    cfg.playbook = match crate::playbook::Playbook::load(playbook_dir.as_deref()) {
        Ok(playbook) => playbook,
        Err(error) => {
            eprintln!(
                "error: {}",
                crate::redact::diagnostic(&format!("{error:#}"))
            );
            return 1;
        }
    };
    cfg.prune_disabled_focuses();
    if let Err(error) =
        apply_guidance_overrides(&mut cfg, a.guidance, notes_file.as_deref(), a.private)
    {
        eprintln!("error: {}", crate::redact::diagnostic(&error.to_string()));
        return 1;
    }
    if a.private {
        cfg.review.guidance = crate::config::GuidanceMode::Off;
        cfg.review.publish = PublishMode::DryRun;
    }
    if a.private || matches!(origin, ConfigOrigin::Base { .. }) || server_isolated_vera_home() {
        // Untrusted base-commit configs and server-managed jobs must not override
        // the isolated per-repo VERA_HOME; standalone external operator configs keep vera.home.
        cfg.vera.home = None;
    }
    eprintln!("config: {origin}");
    let effective_strategy = cfg.effective_strategy(strategy);
    let publish = if a.private {
        PublishMode::DryRun
    } else {
        a.publish.map(publish_arg).unwrap_or(cfg.review.publish)
    };
    if publish == PublishMode::Comment && a.event.is_none() {
        eprintln!("error: --publish comment requires --event");
        return 1;
    }
    if let Err(e) = cfg.check_publication(publish) {
        eprintln!("error: {e}");
        return 1;
    }

    // Fork guard: no model or Vera calls at all — return partial immediately.
    if let Some(e) = &ev
        && e.is_fork()
        && publish == PublishMode::Comment
        && !cfg.github.allow_forks
    {
        let reason = "fork PR: review skipped (github.allow_forks=false)";
        eprintln!(
            "revera: {reason} ({} -> {})",
            e.head_repo_full_name, e.repo_full_name
        );
        return fork_skip(&a, e, effective_strategy, reason);
    }
    // trust before credentials: no secret is resolved for an endpoint or
    // env name that fails these checks
    if let Err(e) = cfg
        .check_trust(ev.is_some())
        .and_then(|_| cfg.validate_for(effective_strategy))
    {
        eprintln!("error: {}", crate::redact::diagnostic(&format!("{e:#}")));
        return 1;
    }
    cfg.register_extra_header_secrets();
    // Event mode supplies base/head/title/body and GitHub-backed state.
    let api = ev.as_ref().filter(|_| !a.private).and_then(|e| {
        let token = crate::redact::secret_env(&cfg.github.token_env);
        match token {
            Some(token) => Some((e.clone(), crate::github::api::GitHubApi::new(&token))),
            None if publish == PublishMode::Comment => {
                Some((e.clone(), crate::github::api::GitHubApi::new("")))
            }
            None => None,
        }
    });
    let out = a
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(".revera/last-report.json"));
    let mut replies = crate::followup::Replies::default();
    let (base, head, title, pr_body) = match &ev {
        Some(e) => {
            let current = match crate::git::current_head(&repo).await {
                Ok(current) => current,
                Err(err) => {
                    eprintln!(
                        "error: cannot determine checked-out HEAD: {}",
                        crate::redact::diagnostic(&format!("{err:#}"))
                    );
                    return 1;
                }
            };
            if current != e.head_sha {
                if let Err(err) = crate::git::materialize_head(&repo, &e.head_sha).await {
                    let safe_err = crate::redact::diagnostic(&format!("{err:#}"));
                    if crate::git::tracked_dirty(&repo).await.unwrap_or(false) {
                        eprintln!("error: {safe_err}");
                        return 2;
                    }
                    eprintln!("error: cannot check out PR head {}: {safe_err}", e.head_sha);
                    return 1;
                }
                eprintln!(
                    "event: checked out PR head {} (was {})",
                    e.head_sha, current
                );
            }
            if !output_usable(&repo, &out).await {
                return 1;
            }
            // Seed state from our managed summary comment. In comment mode, fail
            // closed if GitHub comments cannot be read so we never overwrite
            // existing PR history with an empty state. When remote seeding is
            // unavailable in dry-run/private mode, reset local state so stale
            // state from another PR in a reused workspace is never inherited.
            let seeded_state = if let Some((_, api)) = &api {
                let (owner, rname) = e.owner_repo();
                match api.list_issue_comments(owner, rname, e.number).await {
                    Ok(comments) => {
                        let me =
                            crate::github::publish::Identity::resolve(api, &cfg.github.bot_login)
                                .await;
                        if cfg.review.replies {
                            match api.list_review_comments(owner, rname, e.number).await {
                                Ok(inline) => {
                                    replies = crate::followup::Replies::collect(
                                        &inline,
                                        &me,
                                        e.author.as_deref(),
                                    );
                                }
                                // the next review reads the threads again
                                Err(err) => {
                                    tracing::warn!(
                                        "could not read replies to earlier findings: {}",
                                        crate::redact::diagnostic(&format!("{err:#}"))
                                    );
                                    replies = crate::followup::Replies::unread();
                                }
                            }
                        }
                        crate::github::publish::find_managed(
                            &comments,
                            &cfg.github.summary_marker,
                            None,
                            &me,
                        )
                        .and_then(|c| {
                            let mut s = crate::github::publish::decode_state(&c.body)?;
                            s.summary_comment_id = Some(c.id);
                            Some(s)
                        })
                        .unwrap_or_default()
                    }
                    Err(err) => {
                        let msg = crate::redact::diagnostic(&format!("{err:#}"));
                        if publish == PublishMode::Comment {
                            eprintln!(
                                "error: could not read PR comments to load prior review state: {msg}"
                            );
                            return 1;
                        }
                        tracing::warn!("could not list PR comments for state: {msg}");
                        crate::state::ReviewState::default()
                    }
                }
            } else {
                crate::state::ReviewState::default()
            };
            // execute_external clears checkout state and restores only the
            // controller's per-PR snapshot after checking out the exact head.
            // A CLI checkout or a newly materialized tree has no such guarantee.
            let restored = a.private && server_isolated_vera_home() && current == e.head_sha;
            if !restored && let Err(err) = seeded_state.save(&repo) {
                eprintln!(
                    "error: cannot seed PR state: {}",
                    crate::redact::diagnostic(&format!("{err:#}"))
                );
                return 1;
            }
            (
                e.base_sha.clone(),
                Some(e.head_sha.clone()),
                Some(e.title.clone()),
                e.body.clone(),
            )
        }
        None => {
            let Some(b) = a.base.clone() else {
                eprintln!("error: --base is required without --event");
                return 1;
            };
            let body = match a.body_file.as_ref() {
                Some(p) => match std::fs::read_to_string(p) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: cannot read --body-file {}: {e}", p.display());
                        return 1;
                    }
                },
                None => String::new(),
            };
            (b, a.head.clone(), a.title.clone(), body)
        }
    };

    if ev.is_none() && !output_usable(&repo, &out).await {
        return 1;
    }

    let req = ReviewRequest {
        repo: a.repo.clone(),
        base,
        head,
        title,
        body: pr_body,
        strategy_override: strategy,
        force: a.force,
        repository_public: ev.as_ref().is_some_and(|e| e.repository_public),
        replies,
    };
    match pipeline_run(&cfg, &req).await {
        Ok((mut report, mut state)) => {
            if a.private {
                report.publication.mode = "private".into();
            }
            if let Some(e) = &ev {
                let pr_url = format!("https://github.com/{}/pull/{}", e.repo_full_name, e.number);
                let base = report.base.clone();
                let head = report.head.clone();
                crate::report::append_handoff(
                    &mut report,
                    &crate::handoff::Context {
                        repo: &e.repo_full_name,
                        pr_url: &pr_url,
                        base: &base,
                        head: &head,
                        review_url: a.review_url.as_deref(),
                        stale: Some(false),
                    },
                    a.fix_url.as_deref().filter(|_| !a.private),
                    &cfg.github.bot_login,
                );
            }
            let mut publish_failed = false;
            if let (Some((e, api)), PublishMode::Comment) = (&api, publish) {
                let publish_start = std::time::Instant::now();
                let publish_result = crate::github::publish::publish(
                    api,
                    e,
                    &mut report,
                    &mut state,
                    cfg.review.max_findings,
                    &cfg.github.summary_marker,
                    &cfg.github.bot_login,
                )
                .await;
                let publish_ms = publish_start.elapsed().as_millis() as u64;
                match publish_result {
                    // publish() records its own inline-review phase and
                    // refreshes the summary timing line
                    Ok(_) => {
                        let _ = state.save(&repo);
                    }
                    Err(err) => {
                        // keep whatever was marked posted before the failure,
                        // but never leave a reusable "complete" outcome behind
                        state.mark_publication_incomplete();
                        let _ = state.save(&repo);
                        let safe_err = crate::redact::diagnostic(&format!("{err:#}"));
                        // no publish phase recorded yet -> the failure
                        // happened before step 2 (e.g. head-sha re-check)
                        if !report.timing.phases.iter().any(|p| p.phase == "publish") {
                            report.timing.append_publish(
                                report.timing.total_ms,
                                publish_ms,
                                &format!("error:{}", crate::text::excerpt_bytes(&safe_err, 60)),
                            );
                        }
                        report.plan.summary_markdown = crate::report::refresh_timing_line(
                            &report.plan.summary_markdown,
                            &report.timing,
                        );
                        eprintln!("error: publish failed: {safe_err}");
                        // a failed review stays failed: partial would pass
                        if report.status != RunStatus::Failed {
                            report.status = RunStatus::Partial;
                        }
                        crate::report::mark_incomplete_summary(&mut report);
                        report.reason = Some(match report.reason.take() {
                            Some(r) => format!("{r}; publish failed: {safe_err}"),
                            None => format!("publish failed: {safe_err}"),
                        });
                        publish_failed = true;
                    }
                }
            }
            let show = |s: &str| print!("{}", crate::text::printable(&crate::redact::text(s)));
            show(&report.plan.summary_markdown);
            if publish == PublishMode::DryRun {
                if ev.is_none() {
                    show(&crate::report::details_section(&report));
                }
                show(&crate::report::carried_section(&report));
            }
            if let Err(e) = write_report(&repo, &out, &report) {
                eprintln!(
                    "error: cannot write {}: {}",
                    out.display(),
                    crate::redact::diagnostic(&format!("{e:#}"))
                );
                return 1;
            }
            if !(api.is_some() && publish == PublishMode::Comment) {
                state.mark_posted(&surfaced_ids(&report));
                if let Err(e) = state.save(&repo) {
                    eprintln!(
                        "error: cannot save state: {}",
                        crate::redact::diagnostic(&format!("{e:#}"))
                    );
                    return 1;
                }
            }
            eprintln!("report: {}", out.display());
            if let Some(rate) = crate::provider::cache_hit_rate(
                report.ledger.cached_prompt_tokens,
                report.ledger.prompt_tokens,
            ) {
                eprintln!(
                    "usage: {} prompt tokens · cache {:.0}% of prompt tokens · {} cache-write tokens",
                    report.ledger.prompt_tokens,
                    rate * 100.0,
                    report.ledger.cache_write_tokens,
                );
            }
            match report.status {
                RunStatus::Failed => 1,
                _ if publish_failed => 2,
                RunStatus::Complete => 0,
                RunStatus::Partial => 2,
            }
        }
        Err(e) => {
            eprintln!("error: {}", crate::redact::diagnostic(&format!("{e:#}")));
            1
        }
    }
}

fn apply_guidance_overrides(
    cfg: &mut Config,
    guidance: Option<crate::config::GuidanceMode>,
    notes_file: Option<&std::path::Path>,
    private: bool,
) -> anyhow::Result<()> {
    if private {
        cfg.review.guidance = crate::config::GuidanceMode::Off;
        cfg.review.notes.clear();
        return Ok(());
    }
    if let Some(mode) = guidance {
        cfg.review.guidance = mode;
    }
    if let Some(path) = notes_file {
        use std::io::Read;
        let mut bytes = vec![];
        std::fs::File::open(path)?
            .take((crate::guidance::MAX_NOTES_CHARS * 4 + 1) as u64)
            .read_to_end(&mut bytes)?;
        let notes = String::from_utf8(bytes)?;
        if !cfg.review.notes.trim().is_empty() && !notes.trim().is_empty() {
            cfg.review.notes.push_str("\n\n");
        }
        cfg.review.notes.push_str(notes.trim());
    }
    if cfg.review.notes.chars().count() > crate::guidance::MAX_NOTES_CHARS {
        anyhow::bail!("review.notes must be at most 8000 characters");
    }
    Ok(())
}

/// Write the run report (redacted) without following symlinks under the
/// checkout. Relative paths resolve against the repository root.
fn write_report(
    repo: &std::path::Path,
    out: &std::path::Path,
    report: &crate::report::RunReport,
) -> anyhow::Result<()> {
    let mut v = serde_json::to_value(report)?;
    if report.publication.mode == "private" {
        v["source"] = serde_json::json!("external");
    }
    sanitize_report_fixes(&mut v);
    crate::redact::json(&mut v);
    crate::fsutil::write_output(repo, out, serde_json::to_string_pretty(&v)?.as_bytes())
}

fn sanitize_report_fixes(report: &mut serde_json::Value) {
    if report["stats"]["validation"].as_str() == Some("disabled") {
        return;
    }
    let Some(findings) = report["findings"].as_array_mut() else {
        return;
    };
    for finding in findings {
        if let Some(object) = finding.as_object_mut() {
            object.remove("suggested_fix");
            if object.get("validation_status").and_then(|v| v.as_str()) != Some("accepted") {
                object.remove("validated_fix");
            }
        }
    }
}

/// Checks exactly what a review with this config would need: the routes
/// the configured strategy uses, Vera only when enabled, and the git repo.
/// Never prints credential values.
async fn doctor(
    repo: PathBuf,
    config: Option<PathBuf>,
    profile: Option<String>,
    model_preset: Option<String>,
    strategy: Option<StrategyArg>,
    publish: Option<PublishArg>,
) -> i32 {
    let mut ok = true;
    let strategy_override = strategy.map(strategy_arg);
    let overridden = strategy_override.is_some();
    // credentials are reported per-route below with `next:` hints; only
    // parse/shape/profile failures are config: FAIL
    let loaded =
        load_cfg_unvalidated(config.as_deref(), profile.as_deref()).and_then(|(path, mut cfg)| {
            select_models(&mut cfg, model_preset.as_deref())?;
            Ok((path, cfg))
        });
    let (path, cfg) = match loaded {
        Ok(c) => c,
        Err(e) => {
            println!("config: FAIL — {}", crate::redact::diagnostic(&e));
            println!(
                "  next: fix the config (see revera.example.yaml and docs/configuration.md) or pass --config <path>"
            );
            return 1;
        }
    };
    println!("config: ok ({})", path.display());
    let mut trust_ok = true;
    if let Err(e) = cfg.check_trust(false) {
        let msg = crate::redact::diagnostic(&format!("{e:#}"));
        if msg.contains("web_search") {
            println!("web_search: FAIL — {msg}");
            println!("  next: use a dedicated optional Exa api_key_env, not a GitHub credential");
        } else {
            println!("trust: FAIL — {msg}");
        }
        ok = false;
        trust_ok = false;
    }

    let strategy = cfg.effective_strategy(strategy_override);
    let mut notes = String::new();
    if overridden {
        notes.push_str(" (--strategy override)");
    }
    if let Some(p) = &profile {
        notes.push_str(&format!(" (profile {p})"));
    }
    if let Some(p) = &model_preset {
        notes.push_str(&format!(" (model preset {p})"));
    }
    println!(
        "strategy: {}{}",
        format!("{:?}", strategy).to_lowercase(),
        notes
    );

    let mut routes: Vec<(String, &crate::config::ModelRoute)> =
        vec![("investigator".into(), &cfg.models.investigator)];
    if !cfg.review.validate {
        println!("validator: DISABLED (review.validate=false; eval-only)");
    } else if cfg.validator_inherited() {
        println!("validator: inherited from investigator (same route, fresh context)");
    } else {
        routes.push(("validator".into(), cfg.effective_validator()));
    }
    match strategy {
        Strategy::Baseline => {}
        Strategy::Delegated => {
            if let Some(l) = &cfg.models.lead {
                routes.push(("models.lead".into(), l));
            }
            for (i, w) in cfg.models.workers.iter().flatten().enumerate() {
                routes.push((format!("models.workers[{i}]"), w));
            }
        }
        Strategy::Panel => {
            if let Err(e) = cfg.check_panel_lanes() {
                println!("panel: FAIL — {e}");
                println!("  next: configure one scout per panel.focuses entry (or a single scout)");
                ok = false;
            }
            for s in cfg.models.scouts.iter().flatten() {
                routes.push((format!("models.scouts.{}", s.name), &s.route));
            }
        }
    }
    for (name, primary) in routes {
        let usable = primary
            .routes()
            .any(|r| r.credentials_available(&crate::config::env_is_set));
        for (index, r) in primary.routes().enumerate() {
            let name = if index == 0 {
                name.clone()
            } else {
                format!("{name}.fallback[{}]", index - 1)
            };
            if r.protocol.is_http() {
                let env = r.api_key_env.clone().unwrap_or_default();
                if env.is_empty() {
                    println!("{name}: FAIL — api_key_env not set for an HTTP route");
                    println!("  next: set api_key_env = \"YOUR_PROVIDER_KEY\" on the route");
                    ok = false;
                } else if !crate::config::is_env_name(&env) {
                    // The value may be a pasted key, so don't echo it.
                    println!("{name}: FAIL — api_key_env is not an environment variable name");
                    println!(
                        "  next: set api_key_env to a name such as YOUR_PROVIDER_KEY and export the key under that name"
                    );
                    ok = false;
                } else if crate::config::env_is_set(&env) {
                    println!(
                        "{name}: {} via {} (key env {env} set)",
                        r.model,
                        crate::config::identity_url(
                            r.base_url.as_deref().unwrap_or("(default base url)")
                        )
                    );
                } else {
                    let status = if usable {
                        "UNAVAILABLE (skipped; another route has a key)"
                    } else {
                        "FAIL"
                    };
                    println!("{name}: {status} — key env {env} missing or empty");
                    println!(
                        "  next: export {env}=<your key> (or add it as a repository secret in CI)"
                    );
                    ok &= usable;
                }
                if r.reasoning.enabled() {
                    if r.protocol == crate::config::Protocol::Anthropic
                        && r.reasoning.budget_tokens().is_none()
                    {
                        println!(
                            "{name}: reasoning effort={} (adaptive; budget {} on models without adaptive thinking)",
                            r.reasoning.effort().as_str(),
                            r.reasoning.effective_budget()
                        );
                    } else {
                        println!(
                            "{name}: reasoning effort={} (budget {})",
                            r.reasoning.effort().as_str(),
                            r.reasoning.effective_budget()
                        );
                    }
                }
            } else {
                match &r.script {
                    Some(p) if p.exists() => println!("{name}: scripted route {}", p.display()),
                    Some(p) => {
                        println!("{name}: FAIL — script {} not found", p.display());
                        ok = false;
                    }
                    None => {
                        println!("{name}: FAIL — scripted route without `script` path");
                        ok = false;
                    }
                }
            }
        }
    }

    if !cfg.web_search.enabled {
        println!("web_search: disabled (no external queries)");
    } else if !cfg.web_search.api_key_env.is_empty()
        && crate::config::check_credential_env(
            "web_search.api_key_env",
            &cfg.web_search.api_key_env,
            &cfg.github.token_env,
        )
        .is_err()
    {
        // Already reported above by check_trust(false).
    } else {
        let key_set = !cfg.web_search.api_key_env.is_empty()
            && crate::config::env_is_set(&cfg.web_search.api_key_env);
        println!(
            "web_search: {} (queries go to Exa; private/unknown repos {})",
            if key_set && cfg.web_search.free_first {
                "free Exa first, keyed REST on transient/format failure"
            } else if key_set {
                "keyed Exa REST (key env set)"
            } else {
                "free hosted Exa (no key needed)"
            },
            if cfg.web_search.allow_private {
                "explicitly opted in"
            } else {
                "disabled"
            }
        );
        println!(
            "  next: optional EXA_API_KEY enables keyed REST; local CLI needs trusted web_search.allow_private=true because visibility is unknown"
        );
    }

    if !cfg.vera.enabled {
        println!(
            "vera: disabled (repository search is lexical-only; add a vera: block to enable semantic search)"
        );
    } else if !trust_ok {
        println!("vera: SKIPPED — trust checks failed");
    } else {
        let repo_root = crate::git::repo_root(&repo);
        match crate::vera::VeraClient::from_config(&cfg.vera, &repo_root) {
            Ok(v) => match v.version().await {
                Ok(ver) => match &cfg.vera.version {
                    Some(want) if want != &ver => {
                        println!("vera: version {ver} (config expects {want})")
                    }
                    _ => println!("vera: {ver}"),
                },
                Err(e) => {
                    println!(
                        "vera: FAIL — {}",
                        crate::redact::diagnostic(&format!("{e:#}"))
                    );
                    println!(
                        "  next: install vera (scripts/install-vera.sh) or set vera.enabled = false"
                    );
                    ok = false;
                }
            },
            Err(e) => {
                println!(
                    "vera: FAIL — {}",
                    crate::redact::diagnostic(&format!("{e:#}"))
                );
                println!("  next: export the vera API key env var, or set vera.enabled = false");
                ok = false;
            }
        }
        if repo_root.join(".vera").exists() {
            println!(".vera index: present");
        } else {
            println!(".vera index: absent (built on first review)");
        }
    }
    let publish = publish.map(publish_arg).unwrap_or(cfg.review.publish);
    let publish_name = match publish {
        PublishMode::DryRun => "dry-run",
        PublishMode::Comment => "comment",
    };
    println!("publish: {publish_name}");
    if let Err(e) = cfg.check_publication(publish) {
        println!(
            "publish: FAIL — {}",
            crate::redact::diagnostic(&format!("{e:#}"))
        );
        ok = false;
    }
    if crate::config::env_is_set(&cfg.github.token_env) {
        println!("github: token env {} set", cfg.github.token_env);
    } else if publish == PublishMode::Comment {
        println!(
            "github: FAIL — token env {} missing or empty (needed for publish = comment)",
            cfg.github.token_env
        );
        println!(
            "  next: export {}=<token> or set review.publish = dry-run",
            cfg.github.token_env
        );
        ok = false;
    } else {
        println!(
            "github: token env {} not needed for dry-run",
            cfg.github.token_env
        );
    }
    if crate::git::is_repo(&repo).await {
        println!("git repo: yes");
    } else {
        println!(
            "git repo: FAIL — {} is not a git repository",
            repo.display()
        );
        ok = false;
    }
    println!("{}", if ok { "doctor: ok" } else { "doctor: FAIL" });
    if ok { 0 } else { 1 }
}

/// Prints the Vera index cache identity, or `disabled` when Vera is off so
/// callers (the Action) skip cache restore/save entirely.
async fn cache_key(
    config: Option<PathBuf>,
    profile: Option<String>,
    event: Option<PathBuf>,
    repo: PathBuf,
) -> i32 {
    let loaded = match event {
        Some(p) => match crate::github::event::parse(&p) {
            Ok(e) if crate::git::is_oid(&e.base_sha) => {
                let repo = crate::git::repo_root(&repo);
                load_event_config(&repo, config.as_deref(), profile.as_deref(), &e.base_sha)
                    .await
                    .map(|(_, c)| c)
            }
            Ok(_) => Err("event base is not a full commit id".into()),
            Err(e) => Err(format!("{e:#}")),
        },
        None => load_cfg_unvalidated(config.as_deref(), profile.as_deref()).map(|(_, c)| c),
    };
    match loaded {
        Ok(cfg) if !cfg.vera.enabled => {
            println!("disabled");
            0
        }
        Ok(cfg) => {
            println!("{}", cfg.vera.index_key());
            0
        }
        Err(e) => {
            eprintln!("error: {}", crate::redact::diagnostic(&e));
            1
        }
    }
}

fn cache_info(repo: &std::path::Path) -> i32 {
    let p = crate::vera::VeraClient::cache_info_path(repo);
    match std::fs::read_to_string(&p) {
        Ok(s) => {
            println!("{s}");
            0
        }
        Err(_) => {
            eprintln!("no cache info at {}", p.display());
            1
        }
    }
}

#[cfg(test)]
mod report_fix_tests {
    use super::sanitize_report_fixes;
    use serde_json::json;

    #[test]
    fn guidance_and_notes_flags_change_review_key_and_private_ignores_them() {
        use super::{Cli, Cmd, ReviewArgs, apply_guidance_overrides};
        use clap::Parser;
        let d = tempfile::tempdir().unwrap();
        crate::fsutil::write_atomic_in(d.path(), "notes.md", b"focus on migrations").unwrap();
        let notes = d.path().join("notes.md");
        let cli = Cli::try_parse_from([
            "revera",
            "review",
            "--guidance",
            "skills",
            "--notes-file",
            notes.to_str().unwrap(),
        ])
        .unwrap();
        let Cmd::Review(args) = cli.cmd else {
            panic!("review flags")
        };
        let ReviewArgs {
            guidance,
            notes_file,
            ..
        } = *args;
        let mut cfg = crate::config::Config::parse(
            "models:\n  investigator: {protocol: scripted, script: /dev/null, model: m}\n",
            "test",
        )
        .unwrap();
        let key = |cfg: &crate::config::Config| {
            crate::state::review_key("base", "tree", "patch", &cfg.review_fingerprint("baseline"))
        };
        let before = key(&cfg);
        let index = cfg.vera.index_key();
        apply_guidance_overrides(&mut cfg, guidance, None, false).unwrap();
        let guided = key(&cfg);
        assert_ne!(before, guided);
        apply_guidance_overrides(&mut cfg, None, notes_file.as_deref(), false).unwrap();
        assert_ne!(guided, key(&cfg));
        assert_eq!(index, cfg.vera.index_key());
        assert!(cfg.review.notes.contains("focus on migrations"));
        apply_guidance_overrides(&mut cfg, guidance, Some(&d.path().join("missing")), true)
            .unwrap();
        assert_eq!(before, key(&cfg));
        assert!(cfg.review.notes.is_empty());
    }

    #[test]
    fn sanitized_validated_reports_hide_investigator_and_rejected_fixes() {
        let mut report = json!({
            "stats": {"validation": "fresh"},
            "findings": [
                {"validation_status":"rejected","suggested_fix":"candidate","validated_fix":"rejected fix"},
                {"validation_status":"uncertain","suggested_fix":"candidate","validated_fix":"uncertain fix"},
                {"validation_status":"accepted","suggested_fix":"candidate","validated_fix":"accepted fix"}
            ]
        });
        sanitize_report_fixes(&mut report);
        assert!(report["findings"][0].get("suggested_fix").is_none());
        assert!(report["findings"][0].get("validated_fix").is_none());
        assert!(report["findings"][1].get("suggested_fix").is_none());
        assert!(report["findings"][1].get("validated_fix").is_none());
        assert!(report["findings"][2].get("suggested_fix").is_none());
        assert_eq!(report["findings"][2]["validated_fix"], "accepted fix");
    }

    #[test]
    fn evaluation_reports_keep_candidate_fixes() {
        let mut report = json!({
            "stats": {"validation": "disabled"},
            "findings": [
                {"validation_status":null,"suggested_fix":"candidate","validated_fix":null}
            ]
        });
        sanitize_report_fixes(&mut report);
        assert_eq!(report["findings"][0]["suggested_fix"], "candidate");
    }
}
