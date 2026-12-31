use super::{
    Server, dashboard,
    events::{Job, Kind},
    reconcile,
};
use anyhow::{Context, Result, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::Command,
    sync::{Mutex, watch},
};

/// The executable and optional prefix are injectable without changing production argv.
pub struct Runner {
    pub executable: PathBuf,
    pub prefix: Vec<String>,
}

impl Runner {
    pub fn current() -> Result<Self> {
        Ok(Self {
            executable: std::env::current_exe()?,
            prefix: vec![],
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.executable);
        command.args(&self.prefix);
        command
    }
}

pub fn child_env(token_env: &str, token: &str, data: &Path, repo: &str) -> Vec<(String, String)> {
    // The server only hands children installation tokens, which expire.
    let lifetime = super::app::INSTALLATION_TOKEN_LIFETIME;
    let encoded = BASE64_STANDARD.encode(format!("x-access-token:{token}"));
    crate::redact::register_expiring(&encoded, lifetime);
    let header = format!("AUTHORIZATION: basic {encoded}");
    crate::redact::register_expiring(&header, lifetime);
    vec![
        (token_env.into(), token.into()),
        ("GIT_CONFIG_COUNT".into(), "3".into()),
        (
            "GIT_CONFIG_KEY_0".into(),
            "http.https://github.com/.extraheader".into(),
        ),
        ("GIT_CONFIG_VALUE_0".into(), header),
        // auto-maintenance after fetch daemonizes by default; the detached
        // process outlives the job and is left unreaped by the server
        ("GIT_CONFIG_KEY_1".into(), "gc.autoDetach".into()),
        ("GIT_CONFIG_VALUE_1".into(), "false".into()),
        ("GIT_CONFIG_KEY_2".into(), "maintenance.autoDetach".into()),
        ("GIT_CONFIG_VALUE_2".into(), "false".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        (
            "XDG_CACHE_HOME".into(),
            data.join("cache").join(repo).display().to_string(),
        ),
        (
            "REVERA_VERA_HOME".into(),
            data.join("cache")
                .join(repo)
                .join("revera/vera-home")
                .display()
                .to_string(),
        ),
        ("REVERA_SERVER_JOB".into(), "1".into()),
    ]
}

pub fn child_env_with_secrets(
    token_env: &str,
    token: &str,
    data: &Path,
    repo: &str,
    secrets: &std::collections::BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut env: Vec<_> = secrets
        .iter()
        .filter(|(k, _)| dashboard::secret_name(k, token_env).is_ok())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.extend(child_env(token_env, token, data, repo));
    env
}

struct ProcessGroup(Option<u32>);
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0 {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

fn isolated(command: &mut Command) {
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
}

struct LogState {
    file: tokio::fs::File,
    bytes: usize,
    truncated: bool,
    last_error: Option<String>,
}

type Log = Arc<Mutex<LogState>>;

const MAX_LOG_LINE_BYTES: usize = 64 * 1024;
const MAX_LOG_FILE_BYTES: usize = 4 * 1024 * 1024;
const LINE_TRUNCATED_MARKER: &str = " [line truncated]\n";
const LOG_TRUNCATED_MARKER: &[u8] = b"\n[log truncated after 4 MiB]\n";
const PEM_SCAN_OVERLAP: usize = 128;

impl LogState {
    fn from_std(file: std::fs::File) -> Self {
        Self {
            file: tokio::fs::File::from_std(file),
            bytes: 0,
            truncated: false,
            last_error: None,
        }
    }

    fn record_error_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.starts_with("Error:") || trimmed.starts_with("error:") {
            self.last_error = Some(
                crate::redact::diagnostic(trimmed)
                    .chars()
                    .take(300)
                    .collect(),
            );
        }
    }

    async fn flush(&mut self) -> Result<()> {
        self.file.flush().await?;
        Ok(())
    }

    async fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if self.truncated {
            return Ok(());
        }
        let body_limit = MAX_LOG_FILE_BYTES - LOG_TRUNCATED_MARKER.len();
        if self.bytes.saturating_add(bytes.len()) > body_limit {
            let remaining = body_limit.saturating_sub(self.bytes);
            if remaining > 0 {
                self.file.write_all(&bytes[..remaining]).await?;
                self.bytes += remaining;
            }
            self.file.write_all(LOG_TRUNCATED_MARKER).await?;
            self.bytes += LOG_TRUNCATED_MARKER.len();
            self.truncated = true;
            return Ok(());
        }
        self.file.write_all(bytes).await?;
        self.bytes += bytes.len();
        Ok(())
    }
}

pub const UNCONFIGURED: &str = "models are not configured yet";

struct PemTracker {
    in_pem: bool,
    line_touched_pem: bool,
    tail: Vec<u8>,
}

impl PemTracker {
    fn new() -> Self {
        Self {
            in_pem: false,
            line_touched_pem: false,
            tail: Vec::new(),
        }
    }

    fn start_line(&mut self) {
        self.line_touched_pem = self.in_pem;
        self.tail.clear();
    }

    fn feed(&mut self, chunk: &[u8]) {
        static PEM_RE: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
        let re = PEM_RE.get_or_init(|| {
            regex::bytes::Regex::new(r"-----(BEGIN|END) [A-Z0-9 ]*PRIVATE KEY-----")
                .expect("valid PEM delimiter regex")
        });
        let old_len = self.tail.len();
        self.tail.extend_from_slice(chunk);
        for cap in re.captures_iter(&self.tail) {
            if let Some(m) = cap.get(0)
                && m.end() > old_len
            {
                if cap.get(1).is_some_and(|k| k.as_bytes() == b"BEGIN") {
                    self.in_pem = true;
                    self.line_touched_pem = true;
                } else {
                    self.in_pem = false;
                }
            }
        }
        if self.tail.len() > PEM_SCAN_OVERLAP {
            let drain = self.tail.len() - PEM_SCAN_OVERLAP;
            self.tail.drain(..drain);
        }
    }
}

async fn read_bounded_line(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    buf: &mut Vec<u8>,
    keep_cap: usize,
    pem: &mut PemTracker,
) -> std::io::Result<usize> {
    buf.clear();
    pem.start_line();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consume, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        let slice = &available[..consume];
        pem.feed(slice);
        if buf.len() < keep_cap {
            let take = consume.min(keep_cap - buf.len());
            buf.extend_from_slice(&slice[..take]);
        }
        reader.consume(consume);
        total += consume;
        if done {
            return Ok(total);
        }
    }
}

async fn pump(input: impl AsyncRead + Unpin, log: Log) -> Result<()> {
    let mut reader = BufReader::new(input);
    let mut raw = Vec::new();
    let mut pem = PemTracker::new();
    loop {
        let total = read_bounded_line(&mut reader, &mut raw, MAX_LOG_LINE_BYTES, &mut pem).await?;
        if total == 0 {
            break;
        }
        // A credential can cross any fixed cut point. Never redact a partial
        // line or write its prefix; keep draining through the newline instead.
        let text = if pem.line_touched_pem {
            "[REDACTED]\n".to_owned()
        } else if total > MAX_LOG_LINE_BYTES {
            LINE_TRUNCATED_MARKER.to_owned()
        } else {
            let line = crate::redact::text(&String::from_utf8_lossy(&raw)).into_owned();
            if line.len() > MAX_LOG_LINE_BYTES {
                LINE_TRUNCATED_MARKER.to_owned()
            } else {
                line
            }
        };
        let mut state = log.lock().await;
        state.record_error_line(&text);
        state.write_bytes(text.as_bytes()).await?;
    }
    Ok(())
}

async fn logged(command: &mut Command, log: Log) -> Result<i32> {
    isolated(command);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let _group = ProcessGroup(child.id());
    let stdout = pump(
        child.stdout.take().context("missing child stdout")?,
        log.clone(),
    );
    let stderr = pump(child.stderr.take().context("missing child stderr")?, log);
    let (status, (), ()) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(child.wait().await?) },
        stdout,
        stderr
    )?;
    Ok(status.code().unwrap_or(1))
}

async fn git(ws: &Path, env: &[(String, String)], args: &[&str], log: Log) -> Result<()> {
    git_command(ws, env, args, log, false).await
}

async fn retry_git<F, Fut>(
    ws: &Path,
    operation: &str,
    anonymous: bool,
    log: Log,
    mut run: F,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<i32>>,
{
    // `--filter=blob:none` checkouts fetch missing blobs lazily from the remote.
    let network = matches!(operation, "clone" | "fetch" | "checkout");
    let label = if anonymous { "anonymous git" } else { "git" };
    for attempt in 1..=3 {
        if run().await? == 0 {
            return Ok(());
        }
        if !network {
            bail!("{label} command failed (see job log)");
        }
        // A failed clone can leave a partial repository. Never reuse or remove it.
        let clone_left_git = operation == "clone"
            && !matches!(std::fs::symlink_metadata(ws.join(".git")),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound);
        if attempt == 3 || clone_left_git {
            let suffix = if attempt == 1 { "attempt" } else { "attempts" };
            bail!("{label} {operation} failed after {attempt} {suffix} (see job log)");
        }
        if operation == "checkout"
            && ws.join(".git").is_dir()
            && let Err(error) = clear_checkout_locks(ws)
        {
            let msg = format!(
                "could not clear stale Git locks: {}\n",
                crate::redact::diagnostic(&format!("{error:#}"))
            );
            log.lock().await.write_bytes(msg.as_bytes()).await?;
        }
        let seconds = if attempt == 1 { 3 } else { 10 };
        let msg = format!(
            "{label} {operation} failed; retrying in {seconds}s (attempt {} of 3)\n",
            attempt + 1
        );
        log.lock().await.write_bytes(msg.as_bytes()).await?;
        tokio::time::sleep(if cfg!(test) {
            Duration::ZERO
        } else {
            Duration::from_secs(seconds)
        })
        .await;
    }
    unreachable!()
}

async fn git_command(
    ws: &Path,
    env: &[(String, String)],
    args: &[&str],
    log: Log,
    anonymous: bool,
) -> Result<()> {
    retry_git(
        ws,
        args.first().copied().unwrap_or(""),
        anonymous,
        log.clone(),
        || {
            let log = log.clone();
            async move {
                let mut command = Command::new("git");
                if anonymous {
                    command.env_clear().stdin(Stdio::null());
                }
                command.current_dir(ws).envs(env.iter().cloned()).args(args);
                logged(&mut command, log).await
            }
        },
    )
    .await
}

const INDEX_CONFIG: &str = "config.yaml";

/// What a repository's own `revera.yaml` may not decide on this server. Anyone
/// who can push to one connected repository can write that file, while the
/// programs, files, provider keys and environment belong to the server. So it
/// may only use a key where the server's own configuration uses it.
fn check_repository_config(
    text: &str,
    config: &crate::config::Config,
    server: Option<(&str, &crate::config::Config)>,
) -> Result<()> {
    let refuse = |field: &str| -> Result<()> {
        bail!(
            "{field} in the repository's revera.yaml is not allowed on this server; remove it, or set it in the server's configuration"
        )
    };
    let own = server.map(|(_, config)| config);
    let (urls, other) = crate::config::interpolations(text)?;
    if let Some(field) = other {
        bail!(
            "{field} in the repository's revera.yaml uses ${{...}}; on this server only base_url and extra_headers may"
        );
    }
    let own_urls = match server {
        Some((text, _)) => crate::config::interpolations(text)?.0,
        None => vec![],
    };
    if urls.iter().any(|url| !own_urls.contains(url)) {
        bail!(
            "base_url in the repository's revera.yaml uses ${{...}} in a way the server's configuration does not; write the address out"
        );
    }
    let vera = &config.vera;
    if vera.executable != crate::config::VeraConfig::default().executable
        && own.map(|c| &c.vera.executable) != Some(&vera.executable)
    {
        refuse("vera.executable")?;
    }
    if vera.home.is_some() && own.map(|c| &c.vera.home) != Some(&vera.home) {
        refuse("vera.home")?;
    }
    // The review gets its token in this variable, which must not replace one
    // that it, git or Vera reads.
    let token_env = &config.github.token_env;
    if token_env != "GITHUB_TOKEN"
        && own.map(|c| &c.github.token_env) != Some(token_env)
        && (dashboard::is_reserved_env_name(token_env)
            || token_env.to_ascii_uppercase().contains("VERA_")
            || crate::config::env_is_set(token_env))
    {
        refuse("github.token_env")?;
    }
    let search = &config.web_search;
    if search.enabled
        && !search.api_key_env.is_empty()
        && search.api_key_env != crate::config::WebSearchConfig::default().api_key_env
        && own.map(|c| &c.web_search.api_key_env) != Some(&search.api_key_env)
    {
        refuse("web_search.api_key_env")?;
    }
    let origin = |url: &str| Some(url::Url::parse(url).ok()?.origin());
    let allowed = own.map(|c| c.destinations()).unwrap_or_default();
    for wanted in config.destinations() {
        let Some(url) = wanted.url else {
            // a scripted route reads a file of the server
            refuse(&wanted.field)?;
            continue;
        };
        let host = origin(url);
        let known = allowed.iter().any(|own| {
            host.is_some()
                && own.url.and_then(origin) == host
                && own.key == wanted.key
                && wanted.headers.iter().all(|h| own.headers.contains(h))
        });
        if !known {
            // The address may hold an expanded value, so it is not echoed.
            bail!(
                "{} in the repository's revera.yaml sends a key where this server's configuration does not; an administrator can allow it by using the same host, api_key_env and extra_headers there, for example in a model preset",
                wanted.field
            );
        }
    }
    Ok(())
}

pub(super) async fn config(
    server: &Server,
    ws: &Path,
    base: &str,
    env: &[(String, String)],
) -> Result<(PathBuf, crate::config::Config)> {
    let blob = crate::git::read_blob_with_env(ws, base, "revera.yaml", 1024 * 1024, env).await?;
    let dashboard = server.dashboard.lock().await;
    let server_text = std::fs::read_to_string(&server.config);
    match blob {
        Some(bytes) => {
            let text = std::str::from_utf8(&bytes)?;
            let config = dashboard.parse(text)?;
            let own = match &server_text {
                Ok(text) => Some((
                    text.as_str(),
                    dashboard
                        .parse(text)
                        .context("the server's own configuration is invalid")?,
                )),
                Err(_) => None,
            };
            let own = own.as_ref().map(|(text, config)| (*text, config));
            check_repository_config(text, &config, own)?;
            Ok((PathBuf::from("revera.yaml"), config))
        }
        None => Ok((server.config.clone(), dashboard.parse(&server_text?)?)),
    }
}

/// The model preset a review runs with, recorded on the job. The repository's
/// preset and the server default only fit the server's own configuration, so a repository's `revera.yaml`
/// keeps its `models` unless the request names a preset.
pub(super) async fn review_preset(
    server: &Server,
    job: &Job,
    config: &crate::config::Config,
    server_config: bool,
) -> Result<Option<String>> {
    let preset = match job.preset.as_deref() {
        Some(name) => {
            config.clone().apply_model_preset(name)?;
            Some(name.to_owned())
        }
        // Named even when it is `primary`, so a re-run repeats these models after
        // the default changes.
        None if server_config && !config.model_presets.is_empty() => {
            let dashboard = server.dashboard.lock().await;
            let active = if job.repo.source() == super::events::Source::Installed {
                dashboard.repo_preset(config, &job.repo.full_name)
            } else {
                dashboard.active_preset(config)
            };
            Some(active.unwrap_or_else(|| crate::config::PRIMARY_MODELS.to_owned()))
        }
        None => None,
    };
    server
        .patch_job(&job.id, |summary| summary.preset.clone_from(&preset))
        .await?;
    Ok(preset)
}

pub fn strip_state(summary: &str) -> String {
    let mut output = String::new();
    let mut rest = summary;
    while let Some(start) = rest.find("<!-- revera-state:") {
        output.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("-->") else {
            rest = "";
            break;
        };
        rest = &rest[start + end + 3..];
    }
    output.push_str(rest);
    crate::text::excerpt_bytes(&crate::redact::text(&output), 65535)
}

pub fn conclusion(
    exit: i32,
    report: Option<&Value>,
    cancelled: bool,
) -> (&'static str, String, String) {
    if cancelled {
        return (
            "cancelled",
            "Review cancelled".into(),
            "Superseded or closed.".into(),
        );
    }
    let status = report.and_then(|r| r["status"].as_str());
    let findings = report
        .map(|report| accepted_findings(report).count())
        .unwrap_or(0);
    let result = if exit == 2 {
        "neutral"
    } else if exit != 0 || status != Some("complete") {
        "failure"
    } else if findings == 0 {
        "success"
    } else {
        "neutral"
    };
    let title = if exit == 2 {
        "Review partial".into()
    } else if result == "failure" {
        "Review failed".into()
    } else if findings > 0 {
        format!("{findings} findings")
    } else {
        "No findings".into()
    };
    let summary = report
        .and_then(|r| r["plan"]["summary_markdown"].as_str())
        .map(strip_state)
        .unwrap_or_else(|| "Review ended without a report. See the server job log.".into());
    (result, title, summary)
}

struct Execution {
    token: String,
    check: Option<u64>,
    report: PathBuf,
    indexed_sha: Option<String>,
}

pub fn accepted_findings(report: &Value) -> impl Iterator<Item = &Value> {
    crate::findings::accepted_values(report)
}

pub const CLEAN_ARGS: &[&str] = &[
    "clean",
    "-ffdx",
    "-e",
    "/.vera",
    "-e",
    "/.revera/vera-cache.json",
    "-e",
    "/.revera/vera-pending-key",
    // finished embeddings of an interrupted build, resumed by the next run
    "-e",
    "/.vera.resume",
];

/// Clear ambient credentials and git configuration for public targets. Only
/// operator-configured model/search credentials are deliberately added below.
fn anonymous_env(data: &Path, repo_id: u64) -> Vec<(String, String)> {
    let root = data.join("external").join(repo_id.to_string());
    let mut env = vec![
        (
            "PATH".into(),
            std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into()),
        ),
        ("HOME".into(), root.join("home").display().to_string()),
        (
            "XDG_CONFIG_HOME".into(),
            root.join("home/config").display().to_string(),
        ),
        (
            "XDG_CACHE_HOME".into(),
            root.join("cache").display().to_string(),
        ),
        (
            "REVERA_VERA_HOME".into(),
            root.join("cache/vera-home").display().to_string(),
        ),
        ("REVERA_SERVER_JOB".into(), "1".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
    ];
    let settings = [
        ("core.hooksPath", "/dev/null"),
        ("core.fsmonitor", "false"),
        ("credential.helper", ""),
        ("http.extraHeader", ""),
        ("http.followRedirects", "false"),
        ("protocol.allow", "never"),
        ("protocol.https.allow", "always"),
        ("gc.autoDetach", "false"),
        ("maintenance.autoDetach", "false"),
    ];
    env.push(("GIT_CONFIG_COUNT".into(), settings.len().to_string()));
    for (i, (key, value)) in settings.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), key.into()));
        env.push((format!("GIT_CONFIG_VALUE_{i}"), value.into()));
    }
    env
}

async fn anonymous_git(ws: &Path, env: &[(String, String)], args: &[&str], log: Log) -> Result<()> {
    git_command(ws, env, args, log, true).await
}

async fn prepare_external(
    ws: &Path,
    remote: &str,
    number: u64,
    head: &str,
    base: &str,
    env: &[(String, String)],
    log: Log,
) -> Result<()> {
    if !crate::git::is_oid(head) || !crate::git::is_oid(base) {
        bail!("PR has invalid commit ids");
    }
    if std::fs::symlink_metadata(ws.join(".git")).is_ok() {
        crate::fsutil::ensure_dir(ws, Path::new(".git"))?;
        clear_checkout_locks(ws)?;
        anonymous_git(
            ws,
            env,
            &["remote", "set-url", "origin", remote],
            log.clone(),
        )
        .await?;
    } else {
        anonymous_git(ws, env, &["init", "--template=", "."], log.clone()).await?;
        anonymous_git(ws, env, &["remote", "add", "origin", remote], log.clone()).await?;
    }
    anonymous_git(
        ws,
        env,
        &["config", "remote.origin.promisor", "true"],
        log.clone(),
    )
    .await?;
    anonymous_git(
        ws,
        env,
        &["config", "remote.origin.partialclonefilter", "blob:none"],
        log.clone(),
    )
    .await?;
    // Fork heads live in the base repository's read-only pull namespace. Fetch
    // the recorded SHA too: a force-push between resolution and fetch must never
    // make us review FETCH_HEAD instead of the pinned revision.
    anonymous_git(
        ws,
        env,
        &[
            "fetch",
            "--no-tags",
            "--filter=blob:none",
            "origin",
            &format!("refs/pull/{number}/head"),
            head,
            base,
        ],
        log.clone(),
    )
    .await?;
    anonymous_git(
        ws,
        env,
        &["checkout", "--force", "--detach", head],
        log.clone(),
    )
    .await?;
    anonymous_git(ws, env, CLEAN_ARGS, log).await
}

async fn execute_external(
    server: &Server,
    job: &Job,
    execution: &mut Execution,
    log: Log,
) -> Result<i32> {
    if job.repo.installation.is_some() {
        bail!("external execution cannot use an installation");
    }
    let Kind::Review { number, pr, force } = &job.kind else {
        bail!("external targets support reviews only");
    };
    let yaml = server.config_yaml()?.context(UNCONFIGURED)?;
    let (cfg, git_env, review_env) = {
        let dashboard = server.dashboard.lock().await;
        let cfg = dashboard.parse(&yaml)?;
        cfg.check_trust(true)?;
        // Keep anonymous git subprocesses completely free of model/search credentials.
        let git_env = anonymous_env(&server.settings.data_dir, job.repo.id);
        let mut review_env = git_env.clone();
        let names = dashboard::Dashboard::referenced(&yaml)
            .into_iter()
            .chain(cfg.credential_env_names())
            .chain(std::iter::once(cfg.web_search.api_key_env.clone()));
        for name in names {
            // Never allow reserved names, even if the operator referenced them.
            if crate::config::check_credential_env(
                "external credential",
                &name,
                &cfg.github.token_env,
            )
            .is_ok()
                && let Some(value) = dashboard.env(&name)
            {
                review_env.push((name, value));
            }
        }
        (cfg, git_env, review_env)
    };
    if cfg.vera.executable.contains('/') && !Path::new(&cfg.vera.executable).is_absolute() {
        bail!("external reviews require a trusted absolute Vera executable or PATH name");
    }
    let relative = PathBuf::from("external").join(job.repo.id.to_string());
    for dir in ["home", "home/config", "cache", "cache/vera-home"] {
        crate::fsutil::ensure_dir(&server.settings.data_dir, &relative.join(dir))?;
    }
    // Per-PR workspaces isolate local review history as well as installed jobs.
    let ws = crate::fsutil::ensure_dir(
        &server.settings.data_dir,
        &relative.join(format!("pull-{number}")),
    )?;
    prepare_external(
        &ws,
        &format!("https://github.com/{}.git", job.repo.full_name),
        *number,
        pr["head"]["sha"].as_str().context("missing head")?,
        pr["base"]["sha"].as_str().context("missing base")?,
        &git_env,
        log.clone(),
    )
    .await?;
    // Keep external/private review state outside the git checkout so untrusted
    // PR trees cannot spoof .revera/state.json and git clean never wipes prior
    // private review history across follow-up runs.
    clear_checkout_state(&ws)?;
    let _state_cleanup = CheckoutStateGuard(ws.clone());
    let checkout_dir = ws.join(".revera");
    let checkout_state = checkout_dir.join("state.json");
    let trusted_state_dir = server.settings.data_dir.join(&relative);
    let trusted_state_name = format!("pull-{number}-state.json");
    let trusted_state = trusted_state_dir.join(&trusted_state_name);
    crate::fsutil::check_regular_target(&trusted_state)?;
    if trusted_state.exists() {
        let bytes = std::fs::read(&trusted_state)?;
        crate::fsutil::write_output(&server.settings.data_dir, &checkout_state, &bytes)?;
    }
    let event = execution.report.parent().unwrap().join("event.json");
    let mut value = job.event();
    value["repository"]["private"] = json!(false);
    crate::redact::json(&mut value);
    crate::fsutil::write_output(
        &server.settings.data_dir,
        &event,
        &serde_json::to_vec(&value)?,
    )?;
    let mut command = server.runner.command();
    command
        .env_clear()
        .envs(review_env)
        .current_dir(&ws)
        .stdin(Stdio::null())
        .arg("review")
        .arg("--repo")
        .arg(&ws)
        .arg("--event")
        .arg(event)
        .arg("--publish")
        .arg("dry-run")
        .arg("--private")
        .arg("--review-url")
        .arg(format!(
            "{}/reviews/{}",
            server.settings.public_url.trim_end_matches('/'),
            job.id
        ))
        .arg("--config")
        .arg(&server.config)
        .arg("--out")
        .arg(&execution.report);
    if *force {
        command.arg("--force");
    }
    if let Some(profile) = job.mode.profile() {
        command.arg("--profile").arg(profile);
    }
    if let Some(preset) = review_preset(server, job, &cfg, true).await? {
        command.arg("--model-preset").arg(preset);
    }
    review_playbook_snapshot(server, execution.report.parent().unwrap(), &mut command).await?;
    let exit = logged(&mut command, log).await?;
    if std::fs::symlink_metadata(&checkout_dir).is_ok_and(|meta| meta.file_type().is_dir())
        && std::fs::symlink_metadata(&checkout_state).is_ok_and(|meta| meta.file_type().is_file())
        && let Ok(bytes) = std::fs::read(&checkout_state)
    {
        let redacted = crate::redact::text(&String::from_utf8_lossy(&bytes)).into_owned();
        if let Err(error) = crate::fsutil::write_atomic_in(
            &trusted_state_dir,
            &trusted_state_name,
            redacted.as_bytes(),
        ) {
            tracing::warn!(
                "external review state save: {}",
                crate::redact::diagnostic(&format!("{error:#}"))
            );
        }
    }
    Ok(exit)
}

/// Remove `.revera/state.json` inside a PR checkout without following symlinks
/// in `.revera` (unlinking a symlinked `.revera` itself rather than its target).
fn clear_checkout_state(ws: &Path) -> Result<()> {
    let checkout_dir = ws.join(".revera");
    match std::fs::symlink_metadata(&checkout_dir) {
        Ok(meta) if meta.file_type().is_symlink() || meta.file_type().is_file() => {
            std::fs::remove_file(&checkout_dir)?;
            return Ok(());
        }
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let checkout_state = checkout_dir.join("state.json");
    if std::fs::symlink_metadata(&checkout_state).is_ok() {
        let _ = std::fs::remove_file(&checkout_state);
    }
    Ok(())
}

struct CheckoutStateGuard(PathBuf);

impl Drop for CheckoutStateGuard {
    fn drop(&mut self) {
        let _ = clear_checkout_state(&self.0);
    }
}

/// Snapshot operator playbook files under the server's playbook lock so concurrent
/// edits or deletions cannot produce torn reads or ENOENT in the review child.
async fn review_playbook_snapshot(
    server: &Server,
    job_dir: &Path,
    command: &mut Command,
) -> Result<()> {
    let _guard = server.playbook.lock().await;
    let dir = server.settings.data_dir.join("playbook");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            let overrides = crate::playbook::Overrides::load(&dir, None)
                .context("load server review playbook")?;
            crate::playbook::Playbook::from_overrides(&overrides)
                .context("validate server review playbook")?;
            let snapshot_dir = job_dir.join("playbook");
            crate::fsutil::ensure_dir(job_dir, Path::new("playbook"))?;
            if let Some(reviewer) = &overrides.reviewer {
                crate::fsutil::write_atomic_in(&snapshot_dir, "reviewer.md", reviewer.as_bytes())?;
            }
            if !overrides.skills.is_empty() {
                let skills_dir = crate::fsutil::ensure_dir(&snapshot_dir, Path::new("skills"))?;
                for (name, content) in &overrides.skills {
                    crate::fsutil::write_atomic_in(
                        &skills_dir,
                        &format!("{name}.md"),
                        content.as_bytes(),
                    )?;
                }
            }
            command.arg("--playbook-dir").arg(snapshot_dir);
        }
        Ok(_) => anyhow::bail!("server playbook root must be a real directory, not a symlink"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read server playbook directory"),
    }
    Ok(())
}

/// Both review launch paths use operator files; index commands never do.
#[cfg(test)]
pub(super) fn review_playbook(server: &Server, command: &mut Command) -> Result<()> {
    let dir = server.settings.data_dir.join("playbook");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            crate::playbook::Playbook::load(Some(&dir)).context("load server review playbook")?;
            command.arg("--playbook-dir").arg(dir);
        }
        Ok(_) => anyhow::bail!("server playbook root must be a real directory, not a symlink"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read server playbook directory"),
    }
    Ok(())
}

async fn execute(
    server: &Server,
    job: &Job,
    app: &super::app::App,
    execution: &mut Execution,
    log: Log,
) -> Result<i32> {
    let relative = PathBuf::from("repos").join(&job.repo.full_name);
    let ws = crate::fsutil::ensure_dir(&server.settings.data_dir, &relative)?;
    execution.token = server
        .api
        .installation_token(
            app,
            job.repo.installation_id()?,
            Some(job.repo.id),
            if matches!(job.kind, Kind::Review { .. }) {
                super::app::Permissions::Review
            } else {
                super::app::Permissions::Index
            },
        )
        .await?;
    if let Kind::Review { number, pr, .. } = &job.kind {
        let head = pr["head"]["sha"].as_str().context("PR missing head sha")?;
        if !crate::git::is_oid(head) {
            bail!("PR has invalid commit ids");
        }
        server
            .patch_job(&job.id, |summary| {
                summary.check_creating = Some(super::dashboard::CheckCreating {
                    repo: job.repo.clone(),
                    head_sha: head.to_owned(),
                    pr: *number,
                });
            })
            .await?;
        let response = server
            .api
            .request(
                reqwest::Method::POST,
                &format!("/repos/{}/check-runs", job.repo.full_name),
                &execution.token,
                Some(json!({
                    "name": "Revera", "head_sha": head,
                    "status": "in_progress", "external_id": format!("{number}:{}", job.id)
                })),
            )
            .await?;
        let check = response["id"]
            .as_u64()
            .context("check response missing id")?;
        execution.check = Some(check);
        server
            .patch_job(&job.id, |summary| {
                summary.check_run_url = response["html_url"].as_str().map(str::to_owned);
                summary.check_creating = None;
                summary.check = Some(super::dashboard::CheckRecovery {
                    id: check,
                    repo: job.repo.clone(),
                    pending: true,
                });
            })
            .await?;
    }
    crate::fsutil::ensure_dir(
        &server.settings.data_dir,
        &Path::new("cache").join(&job.repo.full_name),
    )?;
    let env = child_env(
        "GITHUB_TOKEN",
        &execution.token,
        &server.settings.data_dir,
        &job.repo.full_name,
    );
    if std::fs::symlink_metadata(ws.join(".git")).is_ok() {
        crate::fsutil::ensure_dir(&ws, Path::new(".git"))?;
        clear_checkout_locks(&ws)?;
    } else {
        git(
            &ws,
            &env,
            &[
                "clone",
                "--filter=blob:none",
                "--no-checkout",
                &format!("https://github.com/{}.git", job.repo.full_name),
                ".",
            ],
            log.clone(),
        )
        .await?;
        crate::fsutil::ensure_dir(&ws, Path::new(".git"))?;
    }
    let (head, base) = match &job.kind {
        Kind::Review { number, pr, .. } => {
            let head = pr["head"]["sha"].as_str().context("PR missing head sha")?;
            let base = pr["base"]["sha"].as_str().context("PR missing base sha")?;
            if !crate::git::is_oid(head) || !crate::git::is_oid(base) {
                bail!("PR has invalid commit ids");
            }
            git(
                &ws,
                &env,
                &[
                    "fetch",
                    "--no-tags",
                    "origin",
                    &format!("refs/pull/{number}/head"),
                    head,
                    base,
                ],
                log.clone(),
            )
            .await?;
            (head.to_string(), base.to_string())
        }
        Kind::Index => {
            git(
                &ws,
                &env,
                &[
                    "fetch",
                    "origin",
                    &format!("refs/heads/{}", job.repo.default_branch),
                ],
                log.clone(),
            )
            .await?;
            let head = crate::git::rev_parse_with_env(&ws, "FETCH_HEAD", &env).await?;
            execution.indexed_sha = Some(head.clone());
            (head.clone(), head)
        }
        Kind::Remove => unreachable!(),
    };
    git(
        &ws,
        &env,
        &["checkout", "--force", "--detach", &head],
        log.clone(),
    )
    .await?;
    git(&ws, &env, CLEAN_ARGS, log.clone()).await?;
    let (mut config_path, cfg) = config(server, &ws, &base, &env).await?;
    cfg.check_trust(true)?;
    // Register model credentials for the server-side log redactor, only after trust.
    for name in cfg.credential_env_names() {
        let _ = crate::redact::secret_env(&name);
    }
    cfg.register_extra_header_secrets();
    let mut command = server.runner.command();
    let secrets = server.dashboard.lock().await.secrets.clone();
    command.current_dir(&ws).envs(child_env_with_secrets(
        &cfg.github.token_env,
        &execution.token,
        &server.settings.data_dir,
        &job.repo.full_name,
        &secrets,
    ));
    match &job.kind {
        Kind::Review { force, .. } => {
            let event = execution.report.parent().unwrap().join("event.json");
            let mut value = job.event();
            crate::redact::json(&mut value);
            crate::fsutil::write_output(
                &server.settings.data_dir,
                &event,
                &serde_json::to_vec(&value)?,
            )?;
            command
                .arg("review")
                .arg("--repo")
                .arg(&ws)
                .arg("--event")
                .arg(event)
                .arg("--publish")
                .arg("comment")
                .arg("--out")
                .arg(&execution.report)
                .arg("--bot-login")
                .arg(format!("{}[bot]", app.slug))
                .arg("--review-url")
                .arg(format!(
                    "{}/reviews/{}",
                    server.settings.public_url.trim_end_matches('/'),
                    job.id
                ));
            if server.dashboard.lock().await.preferences.fixes.offer {
                command.arg("--fix-url").arg(format!(
                    "{}/fixes/new?job={}",
                    server.settings.public_url, job.id
                ));
            }
            if *force {
                command.arg("--force");
            }
            let mut effective_cfg = cfg.clone();
            let preset = review_preset(server, job, &cfg, config_path == server.config).await?;
            if let Some(preset) = preset {
                command.arg("--model-preset").arg(preset);
            }
            if let Some(profile) = job.mode.profile() {
                command.arg("--profile").arg(profile);
                if effective_cfg.apply_profile(profile).is_ok() {
                    for name in effective_cfg.credential_env_names() {
                        let _ = crate::redact::secret_env(&name);
                    }
                    effective_cfg.register_extra_header_secrets();
                }
            }
            review_playbook_snapshot(server, execution.report.parent().unwrap(), &mut command)
                .await?;
            let preference = server
                .dashboard
                .lock()
                .await
                .preferences
                .repos
                .get(&job.repo.full_name)
                .cloned()
                .unwrap_or_default();
            if let Some(guidance) = preference.guidance {
                command.arg("--guidance").arg(guidance.as_str());
            }
            if let Some(notes) = preference.notes {
                // the review's configuration (base-commit or server) and
                // repository notes share one limit; trim the repository part
                // instead of failing the review, after redaction so a cut
                // cannot split a secret
                let notes = crate::redact::text(notes.trim()).into_owned();
                let fitted = crate::guidance::fit_notes(&effective_cfg.review.notes, &notes);
                if fitted.len() < notes.len() {
                    tracing::warn!(
                        "{}: repository notes trimmed to fit the 8000-character notes limit",
                        job.repo.full_name
                    );
                }
                let path = execution.report.parent().unwrap().join("notes.md");
                crate::fsutil::write_output(&server.settings.data_dir, &path, fitted.as_bytes())?;
                command.arg("--notes-file").arg(path);
            }
        }
        Kind::Index => {
            command.arg("index").arg("--repo").arg(&ws);
            if config_path != server.config {
                // The checked-out file can differ from the text checked above,
                // since .gitattributes may convert it.
                let text =
                    crate::git::read_blob_with_env(&ws, &base, "revera.yaml", 1024 * 1024, &env)
                        .await?
                        .context("revera.yaml is gone")?;
                config_path = execution.report.parent().unwrap().join(INDEX_CONFIG);
                crate::fsutil::write_output(&server.settings.data_dir, &config_path, &text)?;
            }
        }
        Kind::Remove => unreachable!(),
    }
    command.arg("--config").arg(config_path);
    let prev_cache_stamp =
        matches!(job.kind, Kind::Index).then(|| crate::vera::VeraClient::cache_stamp(&ws));
    let exit = logged(&mut command, log).await?;
    if let Some(prev) = prev_cache_stamp {
        let updated = exit == 0
            && crate::vera::VeraClient::is_index_ready(&ws)
            && crate::vera::VeraClient::cache_stamp(&ws) != prev;
        if !updated {
            execution.indexed_sha = None;
        }
    }
    Ok(exit)
}

pub async fn run(server: Arc<Server>, job: &Job, cancel: watch::Receiver<bool>) {
    let result = run_inner(&server, job, cancel).await;
    if let Err(e) = result {
        let reason = crate::redact::diagnostic(&format!("{e:#}"));
        let _ = server.transition(job, "failed", Some(reason.clone())).await;
        tracing::warn!(
            "job failed: {}",
            crate::redact::diagnostic(&format!("{e:#}"))
        );
    }
    if matches!(job.kind, Kind::Review { .. })
        && let Err(error) = super::fixes::review_finished(&server, job).await
    {
        tracing::warn!(
            "fix review completion: {}",
            crate::redact::diagnostic(&error.to_string())
        );
    }
}

fn prepare_job(server: &Server, job: &Job) -> Result<(PathBuf, Log, Execution)> {
    let dir = super::dashboard::job_dir(&server.settings.data_dir, &job.id)?;
    let file = crate::fsutil::create_private(&dir, "log.txt")?;
    let execution = Execution {
        token: String::new(),
        check: None,
        report: dir.join("report.json"),
        indexed_sha: None,
    };
    Ok((
        dir,
        Arc::new(Mutex::new(LogState::from_std(file))),
        execution,
    ))
}

async fn cancellation(mut cancel: watch::Receiver<bool>) {
    if !*cancel.borrow() {
        let _ = cancel.changed().await;
    }
}

async fn bounded_execute(
    server: &Server,
    job: &Job,
    app: &super::app::App,
    execution: &mut Execution,
    log: Log,
) -> Result<i32> {
    let work = async {
        if job.repo.source() == super::events::Source::External {
            execute_external(server, job, execution, log.clone()).await
        } else {
            execute(server, job, app, execution, log.clone()).await
        }
    };
    match tokio::time::timeout(Duration::from_secs(55 * 60), work).await {
        Ok(Ok(code)) => Ok(code),
        failure => {
            let message = match failure {
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "job exceeded 55 minute limit".into(),
                _ => unreachable!(),
            };
            let msg = format!("error: {}\n", crate::redact::diagnostic(&message));
            let mut state = log.lock().await;
            state.record_error_line(&msg);
            state.write_bytes(msg.as_bytes()).await?;
            state.flush().await?;
            Ok(1)
        }
    }
}

async fn complete_check(
    server: &Server,
    job: &Job,
    execution: &Execution,
    report: Option<&Value>,
    log_reason: Option<&str>,
    exit: i32,
    cancelled: bool,
) -> Result<()> {
    let Some(check) = execution.check else {
        return Ok(());
    };
    let (conclusion, title, mut summary) = conclusion(exit, report, cancelled);
    if conclusion == "failure" && report.is_none() {
        let reason = log_reason
            .map(str::to_owned)
            .unwrap_or_else(|| format!("process exited with status {exit}"));
        summary = format!(
            "Review failed: {reason}. Details: {}",
            review_url(server, job)
        );
    }
    let mut body = json!({
        "status": "completed",
        "conclusion": conclusion,
        "completed_at": crate::timeutil::now_rfc3339(),
        "output": {"title": title, "summary": summary}
    });
    if !cancelled
        && exit == 0
        && report.is_some_and(|r| {
            r["status"] == "complete"
                && (accepted_findings(r).next().is_some()
                    || !super::api::report_carried(r).is_empty())
        })
        && server.dashboard.lock().await.preferences.fixes.offer
    {
        body["actions"] = json!([{"label":"Fix with Revera","description":"Open a fix request","identifier":"revera_fix"}]);
    }
    crate::redact::json(&mut body);
    server
        .patch_job(&job.id, |summary| {
            if let Some(check) = &mut summary.check {
                check.pending = true;
            }
        })
        .await?;
    server
        .api
        .request(
            reqwest::Method::PATCH,
            &format!("/repos/{}/check-runs/{check}", job.repo.full_name),
            &execution.token,
            Some(body),
        )
        .await?;
    server
        .patch_job(&job.id, |summary| {
            if let Some(check) = &mut summary.check {
                check.pending = false;
            }
        })
        .await?;
    Ok(())
}

async fn record_finish(
    server: &Server,
    job: &Job,
    cancelled: bool,
    indexed_sha: Option<&str>,
) -> Result<()> {
    if !cancelled {
        let mut seen = server.seen.lock().await;
        seen.finished(job, indexed_sha);
        reconcile::save(server, &seen).await?;
    }
    Ok(())
}

fn remove_if_present(root: &Path, relative: &Path) -> Result<()> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                current.push(part);
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        bail!("refusing to follow symlink at {}", current.display());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
            _ => bail!("invalid relative path {}", relative.display()),
        }
    }
    match std::fs::remove_dir_all(&current) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn run_inner(server: &Server, job: &Job, cancel: watch::Receiver<bool>) -> Result<()> {
    if matches!(job.kind, Kind::Remove) {
        let data_dir = server.settings.data_dir.clone();
        let full_name = job.repo.full_name.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            remove_if_present(&data_dir, &Path::new("repos").join(&full_name))?;
            remove_if_present(&data_dir, &Path::new("cache").join(&full_name))?;
            Ok(())
        })
        .await??;
        {
            let mut dashboard = server.dashboard.lock().await;
            if dashboard
                .repos
                .get(&job.repo.full_name)
                .is_some_and(|info| info.repo.id == job.repo.id)
            {
                dashboard.repos.remove(&job.repo.full_name);
            }
        }
        let _ = server.events.send(("repos", json!({})));
        return record_finish(server, job, false, None).await;
    }
    if server.config_yaml()?.is_none() {
        server
            .transition(job, "skipped", Some(UNCONFIGURED.into()))
            .await?;
        return server.prune_jobs().await;
    }
    let app = server
        .setup
        .lock()
        .await
        .app
        .clone()
        .context("app not configured")?;
    let (dir, log, mut execution) = prepare_job(server, job)?;
    let _playbook_cleanup = PlaybookSnapshotGuard(dir.join("playbook"));
    server.transition(job, "running", None).await?;
    let work = bounded_execute(server, job, &app, &mut execution, log.clone());
    let (exit, cancelled) = tokio::select! {
        biased;
        _ = cancellation(cancel.clone()) => (1, true),
        result = work => (result?, false),
    };
    let mut cancelled = cancelled || *cancel.borrow();
    // Flush async log writes and capture any tracked error line before reading
    // report/log.txt off the async runtime.
    let tracked_error = {
        let mut state = log.lock().await;
        let _ = state.flush().await;
        state.last_error.clone()
    };
    let report_path = execution.report.clone();
    let (report, log_reason) = tokio::task::spawn_blocking(move || {
        let report = std::fs::read(&report_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let log_reason =
            if exit != 0 && exit != 2 {
                Some(tracked_error.unwrap_or_else(|| {
                    failure_reason(&report_path.with_file_name("log.txt"), exit)
                }))
            } else {
                None
            };
        (report, log_reason)
    })
    .await
    .unwrap_or((None, None));
    loop {
        if let Err(e) = complete_check(
            server,
            job,
            &execution,
            report.as_ref(),
            log_reason.as_deref(),
            exit,
            cancelled,
        )
        .await
        {
            tracing::warn!(
                "check completion failed: {}",
                crate::redact::diagnostic(&format!("{e:#}"))
            );
        }
        // All queue cancellation sends use this lock: the final commit cannot race them.
        let mut queue = server.queue.lock().await;
        if !cancelled && *cancel.borrow() {
            cancelled = true;
            drop(queue);
            continue;
        }
        if exit == 0 || !matches!(job.kind, Kind::Index) {
            // With retrieval disabled `revera index` succeeds without building
            // an index; only a ready index updated by this run counts.
            let ready = crate::vera::VeraClient::is_index_ready(
                &server
                    .settings
                    .data_dir
                    .join("repos")
                    .join(&job.repo.full_name),
            );
            let indexed = execution.indexed_sha.as_deref().filter(|_| ready);
            record_finish(server, job, cancelled, indexed).await?;
        } else if !cancelled {
            // A failed run may have discarded the previous index (for example
            // after an identity change), so no commit is known to be indexed.
            let mut seen = server.seen.lock().await;
            seen.index_failed(job);
            reconcile::save(server, &seen).await?;
        }
        finish_summary(
            server,
            job,
            report.as_ref(),
            log_reason.as_deref(),
            exit,
            cancelled,
        )
        .await?;
        if queue
            .running
            .get(&job.key())
            .is_some_and(|running| running.job.id == job.id)
        {
            queue.running.remove(&job.key());
        }
        break;
    }
    if let Err(error) = notify_failure(server, job, &app, report.as_ref()).await {
        tracing::warn!(
            "failure notification: {}",
            crate::redact::diagnostic(&format!("{error:#}"))
        );
    }
    tracing::info!("job finished: exit={exit}, cancelled={cancelled}");
    for name in ["event.json", INDEX_CONFIG] {
        let file = dir.join(name);
        crate::fsutil::check_regular_target(&file)?;
        if file.exists() {
            std::fs::remove_file(file)?;
        }
    }
    drop(_playbook_cleanup);
    server.prune_jobs().await?;
    Ok(())
}

struct PlaybookSnapshotGuard(PathBuf);

impl Drop for PlaybookSnapshotGuard {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|meta| meta.file_type().is_dir()) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn review_url(server: &Server, job: &Job) -> String {
    format!(
        "{}/reviews/{}",
        server.settings.public_url.trim_end_matches('/'),
        job.id
    )
}

async fn notify_failure(
    server: &Server,
    job: &Job,
    app: &super::app::App,
    report: Option<&Value>,
) -> Result<()> {
    let Kind::Review { number, .. } = &job.kind else {
        return Ok(());
    };
    if job.publication() != super::events::Publication::Github {
        return Ok(());
    }
    let reason = {
        let dashboard = server.dashboard.lock().await;
        let Some(summary) = dashboard.jobs.get(&job.id).filter(|s| s.status == "failed") else {
            return Ok(());
        };
        summary
            .reason
            .clone()
            .unwrap_or_else(|| "review failed".into())
    };
    let published =
        report.is_some_and(|report| !report["publication"]["summary_comment_id"].is_null());
    if published && job.comment.is_none() {
        return Ok(());
    }
    let token = server
        .api
        .installation_token(
            app,
            job.repo.installation_id()?,
            Some(job.repo.id),
            super::app::Permissions::Comments,
        )
        .await?;
    if !published {
        let head: String = job.head().chars().take(7).collect();
        let mut body = json!({"body": format!(
            "Revera couldn't finish reviewing `{head}`: {reason}. Details: {}. Comment `@{} review` to try again.",
            review_url(server, job), app.slug
        )});
        crate::redact::json(&mut body);
        if let Err(error) = server
            .api
            .request(
                reqwest::Method::POST,
                &format!("/repos/{}/issues/{number}/comments", job.repo.full_name),
                &token,
                Some(body),
            )
            .await
        {
            tracing::warn!(
                "failure comment: {}",
                crate::redact::diagnostic(&format!("{error:#}"))
            );
        }
    }
    if let Some(comment) = job.comment {
        super::mentions::confused(server, &job.repo, comment, &token).await;
    }
    Ok(())
}

fn clear_checkout_locks(ws: &Path) -> Result<()> {
    let git = crate::fsutil::ensure_dir(ws, Path::new(".git"))?;
    // The queue serializes checkouts. The fix controller shares this Git dir,
    // but its rev-parse/cat-file/fetch never take index.lock or HEAD.lock.
    // Other locks may belong to that controller and must be left alone.
    for name in ["index.lock", "HEAD.lock"] {
        let path = git.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                crate::fsutil::check_regular_target(&path)?;
                std::fs::remove_file(&path)?;
                tracing::info!(
                    "removed stale Git lock: {}",
                    crate::redact::text(&path.display().to_string())
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

async fn finish_summary(
    server: &Server,
    job: &Job,
    report: Option<&Value>,
    log_reason: Option<&str>,
    exit: i32,
    cancelled: bool,
) -> Result<()> {
    let status = if cancelled {
        "cancelled"
    } else if exit == 2 {
        "partial"
    } else if exit == 0 {
        "complete"
    } else {
        "failed"
    };
    let reason = report.and_then(|r| r["reason"].as_str()).map(str::to_owned);
    // a review that failed on its model calls wrote a report that says why;
    // any other failure left only the job log
    let reported = report.is_some_and(|r| r["status"] == "failed") && reason.is_some();
    let reason = if status == "failed" && !reported {
        Some(
            log_reason
                .map(str::to_owned)
                .unwrap_or_else(|| format!("process exited with status {exit}")),
        )
    } else {
        reason
    };
    let skipped = !cancelled && reason.as_ref().is_some_and(|s| s.starts_with("fork PR:"));
    server
        .patch_job(&job.id, |summary| {
            summary.set_state(if skipped { "skipped" } else { status }, reason);
            if let Some(report) = report {
                let counts = crate::findings::accepted_counts_json(report);
                summary.findings = super::dashboard::FindingCounts {
                    total: counts.total,
                    high: counts.high,
                    medium: counts.medium,
                    low: counts.low,
                    carried: report["carried"]
                        .as_array()
                        .map_or(0, |items| items.len() as u64),
                };
                if !report["ledger"].is_null() {
                    summary.tokens = Some(json!({
                        "prompt": report["ledger"]["prompt_tokens"].as_u64().unwrap_or(0),
                        "completion": report["ledger"]["completion_tokens"].as_u64().unwrap_or(0),
                        "cached": report["ledger"]["cached_prompt_tokens"].as_u64().unwrap_or(0)
                    }));
                }
            }
        })
        .await
}

fn failure_reason(path: &Path, exit: i32) -> String {
    use std::io::BufRead;
    let mut last = None;
    if let Ok(file) = std::fs::File::open(path) {
        for line in std::io::BufReader::new(file).lines() {
            let Ok(line) = line else {
                break;
            };
            let line = line.trim();
            if line.starts_with("Error:") || line.starts_with("error:") {
                last = Some(crate::redact::diagnostic(line).chars().take(300).collect());
            }
        }
    }
    last.unwrap_or_else(|| format!("process exited with status {exit}"))
}

#[cfg(test)]
mod git_retry_tests {
    use super::*;

    #[tokio::test]
    async fn oversized_log_line_never_exposes_a_partial_credential() {
        let dir = tempfile::tempdir().unwrap();
        let log = Arc::new(Mutex::new(LogState::from_std(
            crate::fsutil::create_private(dir.path(), "log.txt").unwrap(),
        )));
        let input = format!(
            "error: credential-prefix{}\nnext line\n",
            "z".repeat(3 * MAX_LOG_LINE_BYTES)
        );
        pump(input.as_bytes(), log.clone()).await.unwrap();
        log.lock().await.flush().await.unwrap();
        let text = std::fs::read_to_string(dir.path().join("log.txt")).unwrap();
        assert_eq!(text, format!("{LINE_TRUNCATED_MARKER}next line\n"));
    }

    #[tokio::test]
    async fn fetch_retries_transient_and_permanent_failures() {
        for (succeed_at, anonymous) in [(2, false), (4, false), (4, true)] {
            let dir = tempfile::tempdir().unwrap();
            let log = Arc::new(Mutex::new(LogState::from_std(
                crate::fsutil::create_private(dir.path(), "log.txt").unwrap(),
            )));
            let mut attempts = 0;
            let result = retry_git(dir.path(), "fetch", anonymous, log.clone(), || {
                attempts += 1;
                std::future::ready(Ok(i32::from(attempts < succeed_at)))
            })
            .await;
            assert_eq!(attempts, succeed_at.min(3));
            if succeed_at <= 3 {
                result.unwrap();
            } else {
                let prefix = if anonymous { "anonymous git" } else { "git" };
                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!("{prefix} fetch failed after 3 attempts (see job log)")
                );
            }
            log.lock().await.flush().await.unwrap();
            let text = std::fs::read_to_string(dir.path().join("log.txt")).unwrap();
            assert!(text.contains("retrying in 3s (attempt 2 of 3)"));
            assert_eq!(
                text.contains("retrying in 10s (attempt 3 of 3)"),
                succeed_at > 2
            );
        }
    }

    #[tokio::test]
    async fn clone_retries_only_without_leftover_git_and_local_commands_never_retry() {
        for (operation, leftover, expected) in [
            ("clone", false, 3),
            ("clone", true, 1),
            ("checkout", false, 3),
            ("clean", false, 1),
            ("config", false, 1),
            ("init", false, 1),
            ("remote", false, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let log = Arc::new(Mutex::new(LogState::from_std(
                crate::fsutil::create_private(dir.path(), "log.txt").unwrap(),
            )));
            let mut attempts = 0;
            let result = retry_git(dir.path(), operation, false, log, || {
                attempts += 1;
                if leftover {
                    crate::fsutil::ensure_dir(dir.path(), Path::new(".git")).unwrap();
                }
                std::future::ready(Ok(1))
            })
            .await;
            assert!(result.is_err());
            assert_eq!(attempts, expected, "{operation}, leftover={leftover}");
        }
    }

    #[tokio::test]
    async fn checkout_retry_clears_checkout_locks() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        let log = Arc::new(Mutex::new(LogState::from_std(
            crate::fsutil::create_private(dir.path(), "log.txt").unwrap(),
        )));
        let mut attempts = 0;
        retry_git(dir.path(), "checkout", false, log, || {
            attempts += 1;
            if attempts == 1 {
                std::fs::write(git_dir.join("index.lock"), "stale").unwrap();
                std::fs::write(git_dir.join("HEAD.lock"), "stale").unwrap();
                return std::future::ready(Ok(1));
            }
            assert!(!git_dir.join("index.lock").exists());
            assert!(!git_dir.join("HEAD.lock").exists());
            std::future::ready(Ok(0))
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
    }
}

#[cfg(test)]
mod external_tests {
    use super::*;

    fn local_git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    #[tokio::test]
    async fn anonymous_fetch_pins_exact_shas_even_after_fork_ref_force_push() {
        let scratch = tempfile::tempdir().unwrap();
        let source = scratch.path().join("source");
        std::fs::create_dir(&source).unwrap();
        local_git(&source, &["init", "-q"]);
        std::fs::write(source.join("file.txt"), "base\n").unwrap();
        local_git(&source, &["add", "."]);
        local_git(&source, &["commit", "-qm", "base"]);
        let base = local_git(&source, &["rev-parse", "HEAD"]);
        std::fs::write(source.join("file.txt"), "fork head\n").unwrap();
        local_git(&source, &["commit", "-qam", "fork head"]);
        let head = local_git(&source, &["rev-parse", "HEAD"]);
        local_git(&source, &["update-ref", "refs/pull/7/head", &head]);
        std::fs::write(source.join("file.txt"), "force-pushed head\n").unwrap();
        local_git(&source, &["commit", "-qam", "force push"]);
        let newer = local_git(&source, &["rev-parse", "HEAD"]);
        local_git(&source, &["update-ref", "refs/pull/7/head", &newer]);
        let bare = scratch.path().join("remote.git");
        local_git(
            scratch.path(),
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        local_git(&bare, &["update-ref", "refs/pull/7/head", &newer]);
        let ws = crate::fsutil::ensure_dir(scratch.path(), Path::new("checkout")).unwrap();
        let mut env = anonymous_env(scratch.path(), 701);
        // Test transport only; production environment permits HTTPS and nothing else.
        let count: usize = env
            .iter()
            .find(|(k, _)| k == "GIT_CONFIG_COUNT")
            .map(|(_, v)| v.parse().unwrap())
            .unwrap();
        env.retain(|(k, _)| k != "GIT_CONFIG_COUNT");
        env.push(("GIT_CONFIG_COUNT".into(), (count + 1).to_string()));
        env.push((
            format!("GIT_CONFIG_KEY_{count}"),
            "protocol.file.allow".into(),
        ));
        env.push((format!("GIT_CONFIG_VALUE_{count}"), "always".into()));
        let log = Arc::new(Mutex::new(LogState::from_std(
            crate::fsutil::create_private(scratch.path(), "git.log").unwrap(),
        )));
        prepare_external(
            &ws,
            &format!("file://{}", bare.display()),
            7,
            &head,
            &base,
            &env,
            log.clone(),
        )
        .await
        .unwrap();
        assert_eq!(local_git(&ws, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            std::fs::read_to_string(ws.join("file.txt")).unwrap(),
            "fork head\n"
        );
        assert_eq!(local_git(&ws, &["rev-parse", &base]), base);
        for name in ["index.lock", "HEAD.lock"] {
            std::fs::write(ws.join(".git").join(name), "").unwrap();
        }
        prepare_external(
            &ws,
            &format!("file://{}", bare.display()),
            7,
            &newer,
            &base,
            &env,
            log,
        )
        .await
        .unwrap();
        assert_eq!(local_git(&ws, &["rev-parse", "HEAD"]), newer);
        for name in ["index.lock", "HEAD.lock"] {
            assert!(!ws.join(".git").join(name).exists());
        }
        assert_eq!(
            std::fs::read_to_string(ws.join("file.txt")).unwrap(),
            "force-pushed head\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn checkout_lock_cleanup_refuses_symlinks_and_non_files() {
        let scratch = tempfile::tempdir().unwrap();
        let git = crate::fsutil::ensure_dir(scratch.path(), Path::new(".git")).unwrap();
        let victim = scratch.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let lock = git.join("index.lock");
        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        assert!(clear_checkout_locks(scratch.path()).is_err());
        assert!(
            std::fs::symlink_metadata(&lock)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(clear_checkout_locks(scratch.path()).is_err());
        assert!(lock.is_dir());
        std::fs::remove_dir(&lock).unwrap();
        std::fs::remove_dir(&git).unwrap();
        let other = scratch.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &git).unwrap();
        assert!(clear_checkout_locks(scratch.path()).is_err());
    }

    #[tokio::test]
    async fn external_child_clear_environment_has_no_github_or_ambient_credentials() {
        let scratch = tempfile::tempdir().unwrap();
        let runner = Runner {
            executable: "/bin/sh".into(),
            prefix: vec![],
        };
        let mut child = runner.command();
        child
            .env_clear()
            .envs(anonymous_env(scratch.path(), 701))
            .env("MODEL_KEY", "only-intended-model-credential")
            .args(["-c", "env"]);
        let result = child.output().await.unwrap();
        assert!(result.status.success());
        let environment = String::from_utf8(result.stdout).unwrap();
        assert!(environment.contains("MODEL_KEY=only-intended-model-credential"));
        for forbidden in [
            "GITHUB_TOKEN=",
            "GH_TOKEN=",
            "AUTHORIZATION",
            "REVERA_SETUP",
            "SSH_AUTH_SOCK=",
            "PRIVATE KEY",
            "GIT_ASKPASS=",
        ] {
            assert!(!environment.contains(forbidden), "{forbidden}");
        }
        assert!(environment.contains(&format!(
            "HOME={}/external/701/home",
            scratch.path().display()
        )));
    }
}
