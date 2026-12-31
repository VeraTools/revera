use crate::config::{
    DEFAULT_RERANK_CANDIDATES, DEFAULT_RERANK_MAX_DOC_CHARS, VeraBackend, VeraConfig,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Per-invocation cap for query subcommands (search/grep/references).
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// Cap for `vera --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
/// Cap on captured Vera stdout (JSON results).
const MAX_OUTPUT: usize = 64 * 1024 * 1024;
/// Stderr bytes retained for error diagnostics; the rest is drained.
const STDERR_TAIL: usize = 64 * 1024;
const RERANK_FALLBACK_MARKER: &[u8] = b"reranker unavailable";
const SEMANTIC_FALLBACK_MARKER: &[u8] = b"BM25-only";

/// What Revera keeps from a drained Vera stderr stream.
#[derive(Debug, Default)]
struct StderrSummary {
    /// The last `STDERR_TAIL` bytes.
    tail: Vec<u8>,
    truncated: bool,
    rerank_fallback: bool,
    semantic_fallback: bool,
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Read stderr to EOF, keeping a bounded tail and noting fallback markers
/// anywhere in the stream (including across read boundaries).
async fn drain_stderr(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<StderrSummary> {
    let overlap = RERANK_FALLBACK_MARKER
        .len()
        .max(SEMANTIC_FALLBACK_MARKER.len())
        - 1;
    let mut s = StderrSummary::default();
    let mut buf = [0u8; 8192];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(s);
        }
        let start = s.tail.len().saturating_sub(overlap);
        s.tail.extend_from_slice(&buf[..n]);
        let window = &s.tail[start..];
        s.rerank_fallback |= contains(window, RERANK_FALLBACK_MARKER);
        s.semantic_fallback |= contains(window, SEMANTIC_FALLBACK_MARKER);
        if s.tail.len() > STDERR_TAIL * 2 {
            s.truncated = true;
            let excess = s.tail.len() - STDERR_TAIL;
            s.tail.drain(..excess);
        }
    }
}

/// Safe parent environment variables forwarded to `vera` subprocesses.
/// Credentials such as `GITHUB_TOKEN`, `GIT_CONFIG_VALUE_0`, LLM API keys,
/// and dashboard secrets are never inherited by `vera`.
fn is_safe_passthrough_env(key: &str) -> bool {
    matches!(
        key,
        "PATH"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "TMPDIR"
            | "TMP"
            | "TEMP"
            | "LANG"
            | "TZ"
            | "SSL_CERT_FILE"
            | "SSL_CERT_DIR"
            | "REQUESTS_CA_BUNDLE"
            | "CURL_CA_BUNDLE"
            | "RUST_LOG"
            | "RAYON_NUM_THREADS"
            | "OMP_NUM_THREADS"
            | "SYSTEMROOT"
            | "WINDIR"
    ) || key.starts_with("LC_")
        || key.starts_with("XDG_")
        || matches!(
            key.to_ascii_uppercase().as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "NO_PROXY" | "ALL_PROXY"
        )
}

/// Kill the entire process group of an isolated `vera` child on timeout,
/// stdout overflow, or future cancellation so no descendants linger.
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

/// Inside a server-managed job (`REVERA_SERVER_JOB=1`), the server kills the
/// CLI's entire process group on job cancellation. Keep `vera` in that group
/// so cancellation never orphans an index writer; isolate `vera` in its own
/// process group for standalone CLI runs and server-side probes.
fn isolate_process_group() -> bool {
    std::env::var_os("REVERA_SERVER_JOB").as_deref() != Some(std::ffi::OsStr::new("1"))
}

const MAX_META_BYTES: u64 = 64 * 1024;

/// Read a small regular (non-symlink) file with a hard byte bound on the open
/// descriptor so concurrent growth or replacement cannot bypass the limit.
fn read_bounded_regular(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::Read;
    let lstat = std::fs::symlink_metadata(path)?;
    if !lstat.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    if lstat.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} byte limit"),
        ));
    }
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let fstat = file.metadata()?;
    if !fstat.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (lstat.dev(), lstat.ino()) != (fstat.dev(), fstat.ino()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "file replaced during open",
            ));
        }
    }
    let mut buf = Vec::with_capacity(fstat.len().min(max_bytes) as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} byte limit"),
        ));
    }
    String::from_utf8(buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct AppliedStamp {
    exe: String,
    exe_mtime_ns: u128,
    exe_len: u64,
    config_sha256: String,
    pairs: Vec<(String, String)>,
    rerank_state: RerankState,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_exe(exe: &Path) -> Option<PathBuf> {
    if exe.components().count() > 1 {
        return is_executable_file(exe).then(|| exe.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(exe))
        .find(|candidate| is_executable_file(candidate))
}

fn exe_fingerprint(exe: &Path) -> Option<(String, u128, u64)> {
    let resolved = resolve_exe(exe)?;
    let meta = std::fs::metadata(&resolved).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((resolved.display().to_string(), mtime, meta.len()))
}

fn sha256_file_if_regular(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let text = read_bounded_regular(path, 512 * 1024).ok()?;
    Some(hex::encode(Sha256::digest(text.as_bytes())))
}

/// Reranker state as observed by Revera.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum RerankState {
    /// No reranker configured; reranking explicitly disabled in Vera.
    #[default]
    Off,
    /// Configured and activated in the isolated Vera home.
    Enabled,
    /// Configured but activation failed; retrieval runs unreranked.
    Degraded,
}

/// `vera config set` values applied to the Revera-owned Vera home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankSettings {
    pub protocol: Option<&'static str>,
    pub endpoint_path: Option<String>,
    pub return_documents: Option<crate::config::ReturnDocuments>,
    pub candidates: u32,
    pub max_doc_chars: u32,
}

impl RerankSettings {
    /// `(key, value)` pairs for `vera config set`; `null` clears a key.
    pub fn config_pairs(this: Option<&Self>) -> Vec<(&'static str, String)> {
        let mut v = vec![("retrieval.reranking_enabled", this.is_some().to_string())];
        let (protocol, path, docs) = match this {
            Some(r) => (
                r.protocol.map(str::to_string),
                r.endpoint_path.clone(),
                r.return_documents,
            ),
            None => (None, None, None),
        };
        v.push((
            "retrieval.reranker_protocol",
            protocol.unwrap_or_else(|| "null".into()),
        ));
        v.push((
            "retrieval.reranker_endpoint_path",
            path.unwrap_or_else(|| "null".into()),
        ));
        v.push((
            "retrieval.reranker_return_documents",
            crate::config::ReturnDocuments::config_value(docs).to_string(),
        ));
        if let Some(r) = this {
            v.push(("retrieval.rerank_candidates", r.candidates.to_string()));
            v.push((
                "retrieval.reranker_max_doc_chars",
                r.max_doc_chars.to_string(),
            ));
        }
        v
    }
}

#[derive(Debug, Clone)]
pub struct VeraClient {
    pub exe: PathBuf,
    pub repo_root: PathBuf,
    pub env: Vec<(String, String)>,
    pub backend: String,
    pub exclude: Vec<String>,
    /// Revera-owned `VERA_HOME` (never the user's global Vera home).
    pub home: PathBuf,
    /// `Some` when a reranker is configured.
    pub rerank: Option<RerankSettings>,
    /// Embedding throughput pairs for `vera config set` (api backend only).
    pub embedding_pairs: Vec<(&'static str, String)>,
    /// Hash of the index-shaping config; stored with the index.
    pub index_key: String,
    /// Searches where Vera fell back to unreranked results.
    pub rerank_fallbacks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Searches where Vera fell back to keyword-only (BM25) results.
    pub semantic_fallbacks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// Every subprocess is bounded by the remaining time to this deadline;
    /// a timed-out child is killed and reaped.
    pub deadline: Option<Instant>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VeraCacheInfo {
    pub vera_version: String,
    pub backend: String,
    pub embedding_model: String,
    pub dim: Option<u32>,
    pub updated_at: String,
    /// [`VeraConfig::index_key`] the index was built with (absent in
    /// indexes written by older Revera).
    #[serde(default)]
    pub index_key: Option<String>,
}

/// Short diagnostic label for a Vera invocation without `--exclude` flag
/// lists or query strings that would crowd out the error tail.
fn command_label(args: &[&str]) -> String {
    match args {
        ["config", "set", key, ..] => format!("vera config set {key}"),
        ["config", ..] => "vera config".into(),
        [sub, ..] => format!("vera {sub}"),
        [] => "vera".into(),
    }
}

fn requires_reindex(err: &str) -> bool {
    err.contains("Index format version mismatch")
        || err.contains("Please re-index")
        || err.contains("to rebuild the full index")
}

fn index_args(verb: &str, exclude: &[String]) -> Vec<String> {
    let mut args = vec![verb.to_string(), ".".into(), "--json".into()];
    for e in exclude {
        args.push(format!("--exclude={e}"));
    }
    args
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn remove_any(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
        Ok(m) if m.file_type().is_dir() => {
            std::fs::remove_dir_all(path).with_context(|| format!("remove {}", path.display()))
        }
        Ok(_) => std::fs::remove_file(path).with_context(|| format!("remove {}", path.display())),
    }
}

impl VeraClient {
    /// A client for `vera.enabled = false`: no credentials are resolved and
    /// no executable is required; every call fails fast.
    pub fn disabled(repo_root: &Path) -> Self {
        Self {
            exe: PathBuf::from("vera"),
            repo_root: repo_root.to_path_buf(),
            env: vec![],
            backend: "disabled".into(),
            exclude: vec![],
            home: PathBuf::new(),
            rerank: None,
            embedding_pairs: vec![],
            index_key: String::new(),
            rerank_fallbacks: Default::default(),
            semantic_fallbacks: Default::default(),
            deadline: None,
        }
    }

    /// Probe `vera --version` without requiring a configured backend or keys.
    pub async fn probe_version(exe: impl Into<PathBuf>, cwd: &Path) -> Result<String> {
        let mut client = Self::disabled(cwd);
        client.exe = exe.into();
        client.backend = "probe".into();
        client.version().await
    }

    /// True when `repo_root` holds real `.vera` and `.revera` directories and
    /// a regular `.revera/vera-cache.json` metadata file (never following symlinks).
    pub fn is_index_ready(repo_root: &Path) -> bool {
        is_real_dir(&repo_root.join(".vera"))
            && is_real_dir(&repo_root.join(".revera"))
            && std::fs::symlink_metadata(Self::cache_info_path(repo_root))
                .is_ok_and(|m| m.file_type().is_file())
    }

    /// Snapshot of `.revera/vera-cache.json` used to prove an index run
    /// actually wrote fresh cache metadata rather than inheriting a stale one.
    pub fn cache_stamp(repo_root: &Path) -> Option<(Option<u128>, String)> {
        if !is_real_dir(&repo_root.join(".revera")) {
            return None;
        }
        let path = Self::cache_info_path(repo_root);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        let text = read_bounded_regular(&path, MAX_META_BYTES).ok()?;
        Some((mtime, text))
    }

    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn from_config(cfg: &VeraConfig, repo_root: &Path) -> Result<Self> {
        if !cfg.enabled {
            let mut c = Self::disabled(repo_root);
            c.exclude = cfg.effective_excludes();
            return Ok(c);
        }
        let home = cfg.vera_home();
        let backend = cfg.backend.name().to_string();
        let mut env: Vec<(String, String)> = vec![
            ("VERA_NO_UPDATE_CHECK".into(), "1".into()),
            ("VERA_HOME".into(), home.display().to_string()),
            ("VERA_BACKEND".into(), cfg.backend.vera_backend().into()),
        ];
        let key = |what: &str, name: &str| {
            crate::redact::secret_env(name)
                .with_context(|| format!("vera.{what}.api_key_env {name} is not set"))
        };
        let mut embedding_pairs = vec![];
        if cfg.backend == VeraBackend::Api {
            let e = cfg
                .embedding
                .as_ref()
                .context("vera.backend = api needs a vera.embedding endpoint")?;
            env.push(("EMBEDDING_MODEL_BASE_URL".into(), e.base_url.clone()));
            env.push(("EMBEDDING_MODEL_ID".into(), e.model.clone()));
            env.push((
                "EMBEDDING_MODEL_API_KEY".into(),
                key("embedding", &e.api_key_env)?,
            ));
            embedding_pairs = e.embedding_config_pairs();
        }
        // the reranker is independent of the embedding backend: local
        // embeddings with a remote reranker are supported by Vera
        let rerank = match &cfg.reranker {
            Some(r) => {
                env.push(("RERANKER_MODEL_BASE_URL".into(), r.base_url.clone()));
                env.push(("RERANKER_MODEL_ID".into(), r.model.clone()));
                env.push((
                    "RERANKER_MODEL_API_KEY".into(),
                    key("reranker", &r.api_key_env)?,
                ));
                Some(RerankSettings {
                    protocol: r.protocol.map(|p| p.as_str()),
                    endpoint_path: r.endpoint_path.clone(),
                    return_documents: r.return_documents,
                    candidates: r.candidates.unwrap_or(DEFAULT_RERANK_CANDIDATES),
                    max_doc_chars: r.max_doc_chars.unwrap_or(DEFAULT_RERANK_MAX_DOC_CHARS),
                })
            }
            None => None,
        };
        Ok(Self {
            exe: PathBuf::from(&cfg.executable),
            repo_root: repo_root.to_path_buf(),
            env,
            backend,
            exclude: cfg.effective_excludes(),
            home,
            rerank,
            embedding_pairs,
            index_key: cfg.index_key(),
            rerank_fallbacks: Default::default(),
            semantic_fallbacks: Default::default(),
            deadline: None,
        })
    }

    /// A Vera command with a scrubbed allowlisted environment: unrelated
    /// credentials (`GITHUB_TOKEN`, `GIT_CONFIG_VALUE_0`, LLM/dashboard keys)
    /// never reach `vera`, and embedding/reranker API keys are attached only
    /// to subcommands that make outbound model requests.
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.env_clear();
        for (k, v) in std::env::vars_os() {
            if k.to_str().is_some_and(is_safe_passthrough_env) {
                cmd.env(k, v);
            }
        }
        let needs_embedding_key =
            matches!(args.first().copied(), Some("index" | "update" | "search"));
        let needs_reranker_key = matches!(args.first().copied(), Some("search"));
        for (k, v) in &self.env {
            if k == "EMBEDDING_MODEL_API_KEY" && !needs_embedding_key {
                continue;
            }
            if k == "RERANKER_MODEL_API_KEY" && !needs_reranker_key {
                continue;
            }
            cmd.env(k, v);
        }
        cmd.current_dir(&self.repo_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        if isolate_process_group() {
            cmd.process_group(0);
        }
        cmd
    }

    /// Apply embedding throughput (api backend) and reranker settings to
    /// the Revera-owned Vera home through the public `vera config set`
    /// interface. With no reranker configured, reranking is explicitly
    /// disabled (Vera would otherwise fall back to a local reranker model).
    /// Skips redundant `vera config set` spawns when `$VERA_HOME/.revera-applied.json`
    /// proves the exact settings and Vera binary are already applied.
    pub async fn configure(&self) -> Result<RerankState> {
        if self.backend == "disabled" {
            return Ok(RerankState::Off);
        }
        std::fs::create_dir_all(&self.home)
            .with_context(|| format!("create vera home {}", self.home.display()))?;
        let rerank_pairs = RerankSettings::config_pairs(self.rerank.as_ref());
        let desired_pairs: Vec<(String, String)> = self
            .embedding_pairs
            .iter()
            .chain(rerank_pairs.iter())
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        let exe_fp = exe_fingerprint(&self.exe);
        let config_json = self.home.join("config.json");
        let stamp_path = self.home.join(".revera-applied.json");
        if let Some((ref exe_str, exe_mtime_ns, exe_len)) = exe_fp
            && let Some(config_sha256) = sha256_file_if_regular(&config_json)
            && let Ok(text) = read_bounded_regular(&stamp_path, MAX_META_BYTES)
            && let Ok(saved) = serde_json::from_str::<AppliedStamp>(&text)
            && saved.rerank_state != RerankState::Degraded
            && saved.exe == *exe_str
            && saved.exe_mtime_ns == exe_mtime_ns
            && saved.exe_len == exe_len
            && saved.config_sha256 == config_sha256
            && saved.pairs == desired_pairs
        {
            return Ok(saved.rerank_state);
        }
        for (k, v) in &self.embedding_pairs {
            self.run_bounded(&["config", "set", k, v], Some(QUERY_TIMEOUT))
                .await
                .context("vera config set (embedding)")?;
        }
        let state = if self.rerank.is_some() {
            RerankState::Enabled
        } else {
            RerankState::Off
        };
        for (k, v) in &rerank_pairs {
            let r = self
                .run_bounded(&["config", "set", k, v], Some(QUERY_TIMEOUT))
                .await;
            if let Err(e) = r {
                if self.rerank.is_some() {
                    tracing::warn!("vera reranker activation failed: {e:#}");
                    // never leave a half-applied reranker config behind; if
                    // it cannot be switched off the home's state is unknown
                    self.run_bounded(
                        &["config", "set", "retrieval.reranking_enabled", "false"],
                        Some(QUERY_TIMEOUT),
                    )
                    .await
                    .context("disable vera reranker after failed activation")?;
                    // Do not stamp a degraded state so the next run retries activation.
                    let _ = remove_any(&stamp_path);
                    return Ok(RerankState::Degraded);
                }
                return Err(e.context("vera config set"));
            }
        }
        if let Some((exe_str, exe_mtime_ns, exe_len)) = exe_fp
            && let Some(config_sha256) = sha256_file_if_regular(&config_json)
        {
            let stamp = AppliedStamp {
                exe: exe_str,
                exe_mtime_ns,
                exe_len,
                config_sha256,
                pairs: desired_pairs,
                rerank_state: state,
            };
            if let Ok(bytes) = serde_json::to_vec(&stamp) {
                let _ = crate::fsutil::write_atomic_in(&self.home, ".revera-applied.json", &bytes);
            }
        }
        Ok(state)
    }

    /// Time left before the run deadline, capped by `cap`. `None` when the
    /// deadline has already passed.
    fn time_left(&self, cap: Option<Duration>) -> Option<Duration> {
        let left = match self.deadline {
            Some(d) => d.checked_duration_since(Instant::now())?,
            None => Duration::from_secs(24 * 3600),
        };
        Some(match cap {
            Some(c) => left.min(c),
            None => left,
        })
    }

    async fn run_bounded(&self, args: &[&str], cap: Option<Duration>) -> Result<String> {
        if self.backend == "disabled" {
            bail!("vera is disabled by config");
        }
        let label = command_label(args);
        let Some(limit) = self.time_left(cap) else {
            bail!("{label}: run time budget exhausted");
        };
        let mut cmd = self.command(args);
        // Older binaries silently ignore unknown VERA_BACKEND values. Require
        // the CLI flag too so they cannot build a Potion index labeled Blink.
        match args {
            [verb @ ("index" | "update" | "search"), rest @ ..] if self.backend == "blink-code" => {
                cmd.arg(verb).arg("--blink-code").args(rest);
            }
            _ => {
                cmd.args(args);
            }
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to run {} ({label})", self.exe.display()))?;
        let mut pg = ProcessGroup(isolate_process_group().then(|| child.id()).flatten());
        let stdout = child.stdout.take().context("vera stdout not piped")?;
        let stderr = child.stderr.take().context("vera stderr not piped")?;
        // read both pipes while waiting so neither can fill up and stall the
        // child; a stdout overflow ends the join early and the process group is
        // killed below without waiting for descendants to exit on their own
        let task = async {
            tokio::try_join!(
                async {
                    child
                        .wait()
                        .await
                        .with_context(|| format!("{label} failed"))
                },
                async {
                    let mut buf = Vec::new();
                    stdout
                        .take(MAX_OUTPUT as u64 + 1)
                        .read_to_end(&mut buf)
                        .await
                        .with_context(|| format!("{label}: read stdout"))?;
                    if buf.len() > MAX_OUTPUT {
                        bail!("{label} output exceeds {MAX_OUTPUT} bytes");
                    }
                    Ok(buf)
                },
                async {
                    drain_stderr(stderr)
                        .await
                        .with_context(|| format!("{label}: read stderr"))
                },
            )
        };
        let (status, stdout, mut stderr) = match tokio::time::timeout(limit, task).await {
            Ok(Ok(out)) => {
                pg.0 = None;
                out
            }
            Ok(Err(e)) => {
                drop(pg);
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(e);
            }
            Err(_) => {
                drop(pg);
                let _ = child.kill().await;
                let _ = child.wait().await;
                bail!("{label} timed out after {}s", limit.as_secs());
            }
        };
        if stderr.tail.len() > STDERR_TAIL {
            stderr.truncated = true;
            let excess = stderr.tail.len() - STDERR_TAIL;
            stderr.tail.drain(..excess);
        }
        if !status.success() {
            // Never expose a partial line: the discarded prefix may contain
            // the URL scheme or field name needed to recognize a secret.
            let mut bytes = stderr.tail.as_slice();
            if stderr.truncated {
                bytes = bytes.splitn(2, |&b| b == b'\n').nth(1).unwrap_or_default();
                if bytes.is_empty() {
                    bail!("{label} failed ({status}): oversized diagnostic omitted");
                }
            }
            let stderr = crate::redact::diagnostic(&String::from_utf8_lossy(bytes));
            let tail: String = stderr
                .chars()
                .rev()
                .take(500)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let trimmed = tail.trim();
            if trimmed.is_empty() {
                bail!("{label} failed ({status})");
            }
            bail!("{label} failed: {trimmed}");
        }
        if stderr.rerank_fallback {
            self.rerank_fallbacks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if stderr.semantic_fallback {
            self.semantic_fallbacks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(String::from_utf8(stdout)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    /// Query subcommand: bounded by the deadline and `QUERY_TIMEOUT`.
    async fn run(&self, args: &[&str]) -> Result<String> {
        self.run_bounded(args, Some(QUERY_TIMEOUT)).await
    }

    async fn run_json(&self, args: &[&str]) -> Result<Value> {
        let out = self.run(args).await?;
        serde_json::from_str(&out)
            .with_context(|| format!("{}: invalid JSON output", command_label(args)))
    }

    async fn run_json_with_cap(&self, args: &[&str], cap: Option<Duration>) -> Result<Value> {
        let out = self.run_bounded(args, cap).await?;
        serde_json::from_str(&out)
            .with_context(|| format!("{}: invalid JSON output", command_label(args)))
    }

    pub async fn version(&self) -> Result<String> {
        let out = self
            .run_bounded(&["--version"], Some(VERSION_TIMEOUT))
            .await?;
        let line = out
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let mut tokens = line.split_whitespace();
        let ver = match (tokens.next(), tokens.next()) {
            (Some(first), Some(second)) if first.eq_ignore_ascii_case("vera") => second,
            (Some(first), _) => first,
            (None, _) => line,
        };
        Ok(ver.trim_start_matches('v').to_string())
    }

    fn embedding_model(&self) -> String {
        self.env
            .iter()
            .find(|(k, _)| k == "EMBEDDING_MODEL_ID")
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| "local".into())
    }

    /// Why an existing `.vera` index cannot be reused with this
    /// configuration, if it cannot. An index without `vera-cache.json`
    /// metadata, non-directory/symlink paths, or a mismatching `index_key`
    /// cannot be trusted to match the current backend, model, and exclusions.
    pub fn cache_incompatibility(&self) -> Option<String> {
        let vera_meta = std::fs::symlink_metadata(self.repo_root.join(".vera"));
        if let Ok(m) = &vera_meta
            && !m.file_type().is_dir()
        {
            return Some("existing .vera is not a real directory".into());
        }
        if std::fs::symlink_metadata(self.repo_root.join(".revera"))
            .is_ok_and(|m| !m.file_type().is_dir())
        {
            return Some(".revera is not a real directory".into());
        }
        let p = Self::cache_info_path(&self.repo_root);
        match std::fs::symlink_metadata(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if vera_meta.is_ok() {
                    // Cold build whose health check timed out records a pending
                    // identity marker so the next run can update + health-check
                    // instead of discarding the freshly built index.
                    let pending = self.repo_root.join(".revera/vera-pending-key");
                    if read_bounded_regular(&pending, MAX_META_BYTES)
                        .ok()
                        .as_deref()
                        .map(str::trim)
                        == Some(self.index_key.as_str())
                    {
                        return None;
                    }
                    return Some("index has no vera-cache.json metadata".into());
                }
                return None;
            }
            Err(e) => return Some(format!("unreadable vera-cache.json: {e}")),
            Ok(m) if !m.file_type().is_file() => {
                return Some("vera-cache.json is not a regular file".into());
            }
            Ok(_) => {}
        }
        let text = match read_bounded_regular(&p, MAX_META_BYTES) {
            Ok(t) => t,
            Err(e) => return Some(format!("unreadable vera-cache.json: {e}")),
        };
        let info: VeraCacheInfo = match serde_json::from_str(&text) {
            Ok(i) => i,
            Err(e) => return Some(format!("unreadable vera-cache.json: {e}")),
        };
        match &info.index_key {
            Some(k) if k == &self.index_key => None,
            Some(k) => Some(format!("index identity changed {k} -> {}", self.index_key)),
            // legacy metadata predates the recorded exclusion policy, so the
            // index may hold content that is excluded now
            None => Some("index has no recorded identity (legacy cache)".into()),
        }
    }

    fn clean_stale_build_state(&self) -> Result<()> {
        let _ = remove_any(&self.repo_root.join(".vera.old"));
        let _ = remove_any(&self.repo_root.join(".vera.build"));
        let revera_dir = self.repo_root.join(".revera");
        if std::fs::symlink_metadata(&revera_dir).is_ok_and(|m| !m.file_type().is_dir()) {
            remove_any(&revera_dir)?;
        } else {
            let _ = remove_any(&Self::cache_info_path(&self.repo_root));
            let _ = remove_any(&self.repo_root.join(".revera/vera-pending-key"));
        }
        Ok(())
    }

    fn discard_index(&self, index_dir: &Path) -> Result<()> {
        remove_any(index_dir)?;
        self.clean_stale_build_state()?;
        // saved embeddings are keyed by model name only, not endpoint
        let _ = remove_any(&self.repo_root.join(".vera.resume"));
        Ok(())
    }

    fn annotate_index_error(&self, err: anyhow::Error) -> anyhow::Error {
        let msg = format!("{err:#}");
        if msg.contains("timed out after ")
            && std::fs::symlink_metadata(self.repo_root.join(".vera.resume/embeddings.db"))
                .is_ok_and(|m| m.file_type().is_file())
        {
            anyhow::anyhow!("{msg}; partial embeddings saved to resume on next run")
        } else {
            err
        }
    }

    /// Index (or incrementally update) the repository. An existing index
    /// built with a different backend/embedding model is discarded first;
    /// cache info is written only after a successful index.
    pub async fn ensure_index(&self) -> Result<Value> {
        self.ensure_index_within(None).await
    }

    /// [`Self::ensure_index`], including its health check, stopped after
    /// `cap`. Vera keeps finished embeddings in `.vera.resume`, so a later
    /// run continues the build.
    pub async fn ensure_index_within(&self, cap: Option<Duration>) -> Result<Value> {
        let Some(cap) = cap else {
            return self.index_or_update().await;
        };
        let end = Instant::now() + cap;
        let deadline = self.deadline.map_or(end, |d| d.min(end));
        self.clone().with_deadline(deadline).index_or_update().await
    }

    async fn index_or_update(&self) -> Result<Value> {
        let index_dir = self.repo_root.join(".vera");
        // Asked of the file system, so that a failing git is an error here.
        let versioned = self
            .repo_root
            .ancestors()
            .any(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok());
        if versioned && crate::git::tracked_index_files(&self.repo_root).await? {
            if std::fs::symlink_metadata(index_dir.join(".git")).is_ok() {
                bail!(
                    "{} is a Git repository of its own, not a Vera index; move it to use retrieval here",
                    index_dir.display()
                );
            }
            // its text could differ from the code it claims to describe
            tracing::warn!("discarding a vera index that is committed to the repository");
            self.discard_index(&index_dir)?;
        }
        let mut indexed = std::fs::symlink_metadata(&index_dir).is_ok();
        if indexed && let Some(why) = self.cache_incompatibility() {
            if self.backend == "blink-code" {
                // Check the actual executable before dropping a usable index.
                // Source builds need not report a release version.
                let help = self
                    .run_bounded(&["index", "--help"], Some(VERSION_TIMEOUT))
                    .await?;
                if !help.contains("--blink-code") {
                    bail!("Blink Code requires Vera 2.6 or newer; existing index preserved");
                }
            }
            tracing::warn!("discarding incompatible vera index: {why}");
            self.discard_index(&index_dir)?;
            indexed = false;
        }
        if !indexed {
            self.clean_stale_build_state()?;
        }
        self.claim_saved_embeddings()?;
        let mut verb = if indexed { "update" } else { "index" };
        // Reserve a small health-check slice when the remaining budget is large
        // enough so a finishing build doesn't starve `vera stats --json`.
        let build_cap = || {
            self.time_left(None).and_then(|left| {
                if left >= Duration::from_secs(10) {
                    let reserve = (left / 10).min(Duration::from_secs(30));
                    Some(left.saturating_sub(reserve))
                } else {
                    None
                }
            })
        };
        let args = index_args(verb, &self.exclude);
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let summary = match self.run_json_with_cap(&arg_refs, build_cap()).await {
            Ok(summary) => summary,
            Err(e) if indexed && requires_reindex(&format!("{e:#}")) => {
                tracing::warn!("discarding incompatible vera index after update failure: {e:#}");
                self.discard_index(&index_dir)?;
                self.claim_saved_embeddings()?;
                verb = "index";
                let rebuild_args = index_args(verb, &self.exclude);
                let rebuild_refs: Vec<&str> = rebuild_args.iter().map(String::as_str).collect();
                self.run_json_with_cap(&rebuild_refs, build_cap())
                    .await
                    .map_err(|err| self.annotate_index_error(err))?
            }
            Err(e) => return Err(self.annotate_index_error(e)),
        };
        if !is_real_dir(&index_dir) {
            bail!(
                "vera {verb} reported success but {} is missing",
                index_dir.display()
            );
        }
        if let Err(e) = self.check_health().await {
            let msg = format!("{e:#}");
            if msg.contains("timed out after ") || msg.contains("run time budget exhausted") {
                if verb == "index" {
                    // Record pending identity so the next run updates and verifies
                    // this freshly built cold index instead of discarding it.
                    let _ = crate::fsutil::write_repo_file(
                        &self.repo_root,
                        Path::new(".revera/vera-pending-key"),
                        self.index_key.as_bytes(),
                    );
                }
                return Err(e.context(format!("vera {verb} health check timed out")));
            }
            let _ = remove_any(&index_dir);
            let _ = remove_any(&Self::cache_info_path(&self.repo_root));
            let _ = remove_any(&self.repo_root.join(".revera/vera-pending-key"));
            return Err(e.context(format!("vera {verb} left an unhealthy index")));
        }
        if let Err(e) = self.write_cache_info().await {
            tracing::warn!("failed to write vera cache metadata: {e:#}");
        } else {
            let _ = remove_any(&self.repo_root.join(".revera/vera-pending-key"));
        }
        tracing::info!("vera {verb}: {}", index_summary_line(&summary));
        Ok(summary)
    }

    /// Keep `.vera.resume` only if it was saved under the current index
    /// identity, then record that identity in it, so an interrupted build
    /// is never resumed with another embedding endpoint or exclusion list.
    fn claim_saved_embeddings(&self) -> Result<()> {
        let rel = Path::new(".vera.resume/revera-index-key");
        let resume = self.repo_root.join(".vera.resume");
        match std::fs::symlink_metadata(&resume) {
            Ok(m) if !m.file_type().is_dir() => {
                tracing::info!("removing non-directory .vera.resume");
                remove_any(&resume)?;
            }
            Ok(_) => {
                let key_path = self.repo_root.join(rel);
                let valid_key = read_bounded_regular(&key_path, MAX_META_BYTES)
                    .ok()
                    .as_deref()
                    == Some(self.index_key.as_str());
                if !valid_key {
                    tracing::info!("discarding saved embeddings from another index identity");
                    remove_any(&resume)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", resume.display())),
        }
        crate::fsutil::write_repo_file(&self.repo_root, rel, self.index_key.as_bytes())
    }

    /// Health probe: the index must open via `vera stats --json` and hold
    /// at least one chunk. Runs after every index/update so the cache info
    /// (and the Action cache save keyed on it) only ever describe an index
    /// that answered a query.
    pub async fn check_health(&self) -> Result<Value> {
        let stats = self.run_json(&["stats", "--json"]).await?;
        let chunks = stats["chunk_count"].as_u64().unwrap_or(0);
        if chunks == 0 {
            bail!("vera stats reports an empty index (0 chunks)");
        }
        Ok(stats)
    }

    pub async fn write_cache_info(&self) -> Result<()> {
        let version = self.version().await.unwrap_or_default();
        let manifest = self.repo_root.join(".vera/vectors.manifest");
        let dim = read_bounded_regular(&manifest, MAX_META_BYTES)
            .ok()
            .and_then(|t| {
                serde_json::from_str::<Value>(&t)
                    .ok()
                    .and_then(|v| v["dim"].as_u64().map(|d| d as u32))
                    .or_else(|| {
                        // manifest may be text "dim=768" or similar
                        t.split(|c: char| !c.is_ascii_alphanumeric() && c != '=' && c != '_')
                            .find_map(|tok| tok.strip_prefix("dim=").and_then(|n| n.parse().ok()))
                    })
            });
        let embedding_model = self.embedding_model();
        let info = VeraCacheInfo {
            vera_version: version,
            backend: self.backend.clone(),
            embedding_model,
            dim,
            updated_at: crate::timeutil::now_rfc3339(),
            index_key: Some(self.index_key.clone()),
        };
        crate::fsutil::write_repo_file(
            &self.repo_root,
            Path::new(".revera/vera-cache.json"),
            serde_json::to_string_pretty(&info)?.as_bytes(),
        )
    }

    pub fn cache_info_path(repo_root: &Path) -> PathBuf {
        repo_root.join(".revera/vera-cache.json")
    }

    pub async fn search(
        &self,
        query: &str,
        intent: Option<&str>,
        path_glob: Option<&str>,
        lang: Option<&str>,
        limit: u32,
    ) -> Result<Value> {
        let mut args: Vec<String> = vec!["search".into()];
        if let Some(i) = intent {
            args.push(format!("--intent={i}"));
        }
        if let Some(p) = path_glob {
            args.push(format!("--path={p}"));
        }
        if let Some(l) = lang {
            args.push(format!("--lang={l}"));
        }
        args.extend(["-n".into(), limit.to_string(), "--json".into()]);
        // positional last, after `--`: a model-chosen query is never a flag
        args.extend(["--".into(), query.into()]);
        self.run_json(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .await
    }

    pub async fn references(&self, symbol: &str, callees: bool, limit: u32) -> Result<Value> {
        let mut args = vec!["references".to_string()];
        if callees {
            args.push("--callees".into());
        }
        args.extend(["-n".into(), limit.to_string(), "--json".into()]);
        args.extend(["--".into(), symbol.to_string()]);
        self.run_json(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .await
    }

    pub async fn grep(&self, pattern: &str, path_glob: Option<&str>, limit: u32) -> Result<Value> {
        let mut args = vec!["grep".to_string()];
        if let Some(p) = path_glob {
            args.push(format!("--path={p}"));
        }
        args.extend(["-n".into(), limit.to_string(), "--json".into()]);
        args.extend(["--".into(), pattern.to_string()]);
        self.run_json(&args.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .await
    }

    pub async fn overview(&self) -> Result<Value> {
        self.run_json(&["overview", "--json"]).await
    }
}

/// Counters from a `vera index|update --json` summary, in a fixed order;
/// fields the installed Vera does not report are left out.
fn index_summary_line(summary: &Value) -> String {
    const KEYS: &[&str] = &[
        "files_parsed",
        "chunks_created",
        "embeddings_generated",
        "embeddings_reused",
        "embedding_requests",
        "embedding_retries",
        "embedding_timeouts",
        "embedding_failed_batches",
    ];
    let mut parts: Vec<String> = KEYS
        .iter()
        .filter_map(|k| summary[*k].as_u64().map(|n| format!("{k}={n}")))
        .collect();
    if let Some(s) = summary["elapsed_secs"].as_f64() {
        parts.push(format!("elapsed={s:.1}s"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn incompatible_index_also_drops_saved_embeddings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [".vera", ".vera.resume", ".revera"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join(".vera.resume/embeddings.db"), "old").unwrap();
        std::fs::write(
            root.join(".revera/vera-cache.json"),
            r#"{"vera_version":"2.4.1","backend":"api","embedding_model":"m","dim":null,"updated_at":"","index_key":"old"}"#,
        )
        .unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) [ -e .vera.resume/embeddings.db ] && exit 1; mkdir .vera; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\nesac\n",
        );
        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "new".into();
        client.ensure_index().await.unwrap();
        assert!(!root.join(".vera.resume/embeddings.db").exists());
    }

    #[tokio::test]
    async fn an_index_committed_to_the_repository_is_not_used() {
        // also when the reviewed directory is only a part of the repository
        for (planted, top) in [
            (".vera/metadata.db", "repo"),
            (".vera.resume/embeddings.db", "repo"),
            (".vera/metadata.db", "."),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("repo");
            for path in [".vera", ".vera.resume", ".revera"] {
                std::fs::create_dir_all(root.join(path)).unwrap();
            }
            std::fs::write(root.join(planted), "planted").unwrap();
            std::fs::write(root.join(".vera.resume/revera-index-key"), "same").unwrap();
            // the key is no secret: it follows from the configuration
            std::fs::write(
                root.join(".revera/vera-cache.json"),
                r#"{"vera_version":"3.2.0","backend":"api","embedding_model":"m","dim":null,"updated_at":"","index_key":"same"}"#,
            )
            .unwrap();
            let top = dir.path().join(top);
            for (at, args) in [
                (&top, &["init", "-q"][..]),
                (&root, &["add", "-f", planted]),
            ] {
                let git = std::process::Command::new("git")
                    .current_dir(at)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env_remove("GIT_INDEX_FILE")
                    .args(args)
                    .status()
                    .unwrap();
                assert!(git.success());
            }
            let exe = dir.path().join("vera");
            crate::fsutil::write_script(
                &exe,
                "#!/bin/sh\ncase $1 in\n  index) mkdir .vera; echo '{}';;\n  update) echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\nesac\n",
            );
            let mut client = super::VeraClient::disabled(&root);
            client.exe = exe;
            client.backend = "api".into();
            client.index_key = "same".into();
            client.ensure_index().await.unwrap();
            assert!(root.join(".vera").is_dir());
            assert!(!root.join(planted).exists(), "{planted}");
        }
    }

    #[tokio::test]
    async fn interrupted_build_from_another_identity_is_not_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".vera.resume")).unwrap();
        std::fs::write(root.join(".vera.resume/embeddings.db"), "old").unwrap();
        std::fs::write(root.join(".vera.resume/revera-index-key"), "old").unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) [ -e .vera.resume/embeddings.db ] && exit 1; [ \"$(cat .vera.resume/revera-index-key)\" = new ] || exit 1; mkdir .vera; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\nesac\n",
        );
        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "new".into();
        client.ensure_index().await.unwrap();
    }

    #[tokio::test]
    async fn interrupted_build_with_the_same_identity_is_resumed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".vera.resume")).unwrap();
        std::fs::write(root.join(".vera.resume/embeddings.db"), "saved").unwrap();
        std::fs::write(root.join(".vera.resume/revera-index-key"), "same").unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) [ -e .vera.resume/embeddings.db ] || exit 1; mkdir .vera; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\nesac\n",
        );
        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "same".into();
        client.ensure_index().await.unwrap();
    }

    #[tokio::test]
    async fn index_cap_also_bounds_the_health_check() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) mkdir .vera; echo '{}';;\n  stats) sleep 5;;\nesac\n",
        );
        let mut client = super::VeraClient::disabled(dir.path());
        client.exe = exe;
        client.backend = "api".into();
        let start = std::time::Instant::now();
        let result = client
            .ensure_index_within(Some(std::time::Duration::from_secs(1)))
            .await;
        assert!(result.is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(4));
    }

    #[test]
    fn index_summary_line_keeps_known_counters_only() {
        let v = serde_json::json!({
            "files_parsed": 168, "chunks_created": 1773, "embedding_retries": 0,
            "elapsed_secs": 26.26, "parse_errors": [], "unknown": 5
        });
        assert_eq!(
            super::index_summary_line(&v),
            "files_parsed=168 chunks_created=1773 embedding_retries=0 elapsed=26.3s"
        );
    }

    #[test]
    fn url_queries_are_removed_from_vera_errors() {
        let err = "error sending request for url (https://h.example/v1/embeddings?key=abc%2Fdef&x=1): timeout";
        let out = crate::redact::diagnostic(err);
        assert!(!out.contains("abc"), "{out}");
        assert!(
            out.contains("https://h.example/v1/embeddings?[query removed]"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn index_errors_omit_exclude_flags_and_note_saved_resume_embeddings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [".vera", ".vera.resume", ".revera"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join(".vera.resume/embeddings.db"), "saved").unwrap();
        std::fs::write(root.join(".vera.resume/revera-index-key"), "same").unwrap();
        std::fs::write(
            root.join(".revera/vera-cache.json"),
            r#"{"vera_version":"2.4.1","backend":"api","embedding_model":"m","dim":8,"updated_at":"","index_key":"same"}"#,
        )
        .unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) echo 'HTTP 429 rate limit' >&2; exit 1;;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe.clone();
        client.backend = "api".into();
        client.index_key = "same".into();
        client.exclude = vec![".env".into(), "**/*.pem".into()];

        let err = format!("{:#}", client.ensure_index().await.unwrap_err());
        assert!(err.starts_with("vera update failed:"), "{err}");
        assert!(err.contains("HTTP 429 rate limit"), "{err}");
        assert!(!err.contains("--exclude"), "{err}");

        crate::fsutil::write_script(&exe, "#!/bin/sh\ncase $1 in\n  update) sleep 5;;\nesac\n");
        let err = format!(
            "{:#}",
            client
                .ensure_index_within(Some(std::time::Duration::from_secs(1)))
                .await
                .unwrap_err()
        );
        assert!(err.starts_with("vera update timed out after"), "{err}");
        assert!(
            err.contains("partial embeddings saved to resume on next run"),
            "{err}"
        );
        assert!(!err.contains("--exclude"), "{err}");
    }

    #[tokio::test]
    async fn existing_index_without_cache_metadata_is_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) exit 1;;\n  index) mkdir -p .vera; touch .vera/fresh; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\n  --version) echo 'vera 2.4.1';;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "k1".into();
        assert!(client.cache_incompatibility().is_none());

        std::fs::create_dir_all(root.join(".vera")).unwrap();
        std::fs::write(root.join(".vera/stale"), "old").unwrap();
        assert!(client.cache_incompatibility().is_some());

        client.ensure_index().await.unwrap();
        assert!(!root.join(".vera/stale").exists());
        assert!(root.join(".vera/fresh").exists());
        assert!(super::VeraClient::cache_info_path(&root).exists());
    }

    #[tokio::test]
    async fn update_reindex_error_rebuilds_index_while_transient_error_keeps_warm_index() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [".vera", ".revera"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join(".vera/old"), "v1").unwrap();
        std::fs::write(
            root.join(".revera/vera-cache.json"),
            r#"{"vera_version":"1.4.1","backend":"api","embedding_model":"m","dim":8,"updated_at":"","index_key":"same"}"#,
        )
        .unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) echo 'Error: update failed: Index format version mismatch (expected 2, found Some(\"1\")).' >&2; exit 1;;\n  index) mkdir -p .vera; touch .vera/rebuilt; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\n  --version) echo 'vera 2.4.1';;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe.clone();
        client.backend = "api".into();
        client.index_key = "same".into();
        client.ensure_index().await.unwrap();
        assert!(!root.join(".vera/old").exists());
        assert!(root.join(".vera/rebuilt").exists());

        std::fs::write(root.join(".vera/warm"), "keep").unwrap();
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) echo 'HTTP 429' >&2; exit 1;;\nesac\n",
        );
        assert!(client.ensure_index().await.is_err());
        assert!(root.join(".vera/warm").exists());
        assert!(super::VeraClient::cache_info_path(&root).exists());
    }

    #[tokio::test]
    async fn unhealthy_index_is_removed_with_cache_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) mkdir -p .vera; touch .vera/bad; echo '{}';;\n  stats) echo '{\"chunk_count\":0}';;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        let err = format!("{:#}", client.ensure_index().await.unwrap_err());
        assert!(err.contains("empty index"), "{err}");
        assert!(!root.join(".vera").exists());
        assert!(!super::VeraClient::cache_info_path(&root).exists());
    }

    #[tokio::test]
    async fn non_directory_or_symlink_vera_paths_are_replaced() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) exit 1;;\n  index) mkdir -p .vera; touch .vera/built; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\n  --version) echo 'vera 2.4.1';;\nesac\n",
        );

        // 1. Regular file at .vera and .vera.resume
        let root1 = dir.path().join("repo-file");
        std::fs::create_dir_all(&root1).unwrap();
        std::fs::write(root1.join(".vera"), "not a dir").unwrap();
        std::fs::write(root1.join(".vera.resume"), "not a dir").unwrap();
        let mut client1 = super::VeraClient::disabled(&root1);
        client1.exe = exe.clone();
        client1.backend = "api".into();
        client1.index_key = "k1".into();
        client1.ensure_index().await.unwrap();
        assert!(super::is_real_dir(&root1.join(".vera")));
        assert!(root1.join(".vera/built").exists());

        // 2. Broken symlink at .vera
        let root2 = dir.path().join("repo-broken-link");
        std::fs::create_dir_all(&root2).unwrap();
        symlink(dir.path().join("missing-target"), root2.join(".vera")).unwrap();
        let mut client2 = super::VeraClient::disabled(&root2);
        client2.exe = exe.clone();
        client2.backend = "api".into();
        client2.index_key = "k1".into();
        client2.ensure_index().await.unwrap();
        assert!(super::is_real_dir(&root2.join(".vera")));
        assert!(root2.join(".vera/built").exists());

        // 3. Directory symlink at .vera even with matching vera-cache.json
        let root3 = dir.path().join("repo-dir-link");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(root3.join(".revera")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "untouched").unwrap();
        symlink(&outside, root3.join(".vera")).unwrap();
        std::fs::write(
            root3.join(".revera/vera-cache.json"),
            r#"{"vera_version":"2.4.1","backend":"api","embedding_model":"m","dim":8,"updated_at":"","index_key":"k1"}"#,
        )
        .unwrap();
        let mut client3 = super::VeraClient::disabled(&root3);
        client3.exe = exe;
        client3.backend = "api".into();
        client3.index_key = "k1".into();
        client3.ensure_index().await.unwrap();
        assert!(super::is_real_dir(&root3.join(".vera")));
        assert!(root3.join(".vera/built").exists());
        assert!(outside.join("keep").exists());
    }

    #[tokio::test]
    async fn health_check_timeout_preserves_warm_index_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [".vera", ".revera"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join(".vera/warm"), "keep").unwrap();
        std::fs::write(
            root.join(".revera/vera-cache.json"),
            r#"{"vera_version":"2.4.1","backend":"api","embedding_model":"m","dim":8,"updated_at":"","index_key":"same"}"#,
        )
        .unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  update) echo '{}';;\n  stats) sleep 5;;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "same".into();
        let err = format!(
            "{:#}",
            client
                .ensure_index_within(Some(std::time::Duration::from_secs(1)))
                .await
                .unwrap_err()
        );
        assert!(err.contains("health check timed out"), "{err}");
        assert!(root.join(".vera/warm").exists());
        assert!(super::VeraClient::cache_info_path(&root).exists());
    }

    #[tokio::test]
    async fn cold_build_and_discard_clear_vera_old_and_build_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        for path in [".vera.old", ".vera.build"] {
            std::fs::create_dir_all(root.join(path)).unwrap();
        }
        std::fs::write(root.join(".vera.old/stale"), "old").unwrap();
        std::fs::write(root.join(".vera.build/tmp"), "partial").unwrap();
        let exe = dir.path().join("vera");
        crate::fsutil::write_script(
            &exe,
            "#!/bin/sh\ncase $1 in\n  index) [ -e .vera.old ] && exit 1; [ -e .vera.build ] && exit 1; mkdir -p .vera; touch .vera/fresh; echo '{}';;\n  stats) echo '{\"chunk_count\":1}';;\n  --version) echo 'vera 2.5.0';;\nesac\n",
        );

        let mut client = super::VeraClient::disabled(&root);
        client.exe = exe;
        client.backend = "api".into();
        client.index_key = "k1".into();
        client.ensure_index().await.unwrap();
        assert!(!root.join(".vera.old").exists());
        assert!(!root.join(".vera.build").exists());
        assert!(root.join(".vera/fresh").exists());
    }

    fn script_client(dir: &std::path::Path, body: &str) -> super::VeraClient {
        let exe = dir.join("vera");
        crate::fsutil::write_script(&exe, format!("#!/bin/sh\n{body}\n"));
        let mut client = super::VeraClient::disabled(dir);
        client.exe = exe;
        client.backend = "api".into();
        client
    }

    #[tokio::test]
    async fn stdout_overflow_kills_a_child_that_never_exits() {
        let dir = tempfile::tempdir().unwrap();
        let client = script_client(dir.path(), "exec yes");
        let start = std::time::Instant::now();
        let err = client.run(&["search", "x"]).await.unwrap_err();
        assert!(format!("{err:#}").contains("output exceeds"), "{err:#}");
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
    }

    #[tokio::test]
    async fn large_stderr_is_drained_and_early_fallback_markers_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let client = script_client(
            dir.path(),
            "echo 'reranker unavailable' >&2; head -c 1000000 /dev/zero >&2; echo 'BM25-only' >&2; echo ok",
        );
        assert_eq!(client.run(&["search", "x"]).await.unwrap(), "ok\n");
        let n = |c: &std::sync::atomic::AtomicUsize| c.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(n(&client.rerank_fallbacks), 1);
        assert_eq!(n(&client.semantic_fallbacks), 1);
    }

    #[tokio::test]
    async fn stderr_tail_never_exposes_a_partial_url() {
        let dir = tempfile::tempdir().unwrap();
        let client = script_client(
            dir.path(),
            "{ printf 'https://example.org/?pad='; head -c 80000 /dev/zero | tr '\\000' x; echo '&key=private'; echo 'failed to update'; } >&2; exit 1",
        );
        let err = client.version().await.unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "vera --version failed: failed to update"
        );
    }

    #[tokio::test]
    async fn failed_version_reports_the_stderr_tail() {
        let dir = tempfile::tempdir().unwrap();
        let client = script_client(dir.path(), "echo 'vera 9.9.9'; echo boom >&2; exit 3");
        let err = client.version().await.unwrap_err();
        assert_eq!(format!("{err:#}"), "vera --version failed: boom");
    }

    #[tokio::test]
    async fn probe_version_parses_suffix_and_empty_stderr_reports_status() {
        let dir = tempfile::tempdir().unwrap();
        let client = script_client(dir.path(), "echo 'vera 3.0.0 (abc1234)'");
        let ver = super::VeraClient::probe_version(&client.exe, dir.path())
            .await
            .unwrap();
        assert_eq!(ver, "3.0.0");

        let fail = script_client(dir.path(), "exit 7");
        let err = fail.version().await.unwrap_err();
        assert!(format!("{err:#}").contains("exit status"), "{err:#}");
    }

    #[tokio::test]
    async fn text_dim_manifest_and_warm_configure_stamp_and_cold_health_timeout_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let home = dir.path().join("vera-home");
        std::fs::create_dir_all(root.join(".vera")).unwrap();
        std::fs::write(root.join(".vera/vectors.manifest"), "format=3 dim=768\n").unwrap();
        let log = dir.path().join("calls.log");
        let client = {
            let mut c = script_client(
                &root,
                &format!(
                    r#"echo "$1 $2 $3" >> '{}'
case $1 in
  --version) echo 'vera 3.0.0';;
  config) mkdir -p "$VERA_HOME"; echo '{{"ok":true}}' > "$VERA_HOME/config.json";;
  index) mkdir -p .vera; touch .vera/cold; echo '{{}}';;
  update) [ -e .vera/cold ] || exit 1; echo '{{}}';;
  stats) [ -e .vera/allow-stats ] && echo '{{"chunk_count":1}}' || sleep 5;;
esac"#,
                    log.display()
                ),
            );
            c.home = home.clone();
            c.index_key = "idx-1".into();
            c.env.push(("VERA_HOME".into(), home.display().to_string()));
            c
        };

        // 1. dim=768 text manifest parsed cleanly
        client.write_cache_info().await.unwrap();
        let info: super::VeraCacheInfo = serde_json::from_str(
            &std::fs::read_to_string(super::VeraClient::cache_info_path(&root)).unwrap(),
        )
        .unwrap();
        assert_eq!(info.dim, Some(768));

        // 2. Warm configure() skips redundant `vera config set` spawns
        client.configure().await.unwrap();
        let first_count = std::fs::read_to_string(&log).unwrap().lines().count();
        assert!(first_count >= 4, "{first_count}");
        client.configure().await.unwrap();
        let second_count = std::fs::read_to_string(&log).unwrap().lines().count();
        assert_eq!(
            first_count, second_count,
            "second configure should reuse applied stamp"
        );

        // 3. Cold health-check timeout writes pending key so next run updates instead of discarding
        std::fs::remove_dir_all(root.join(".vera")).unwrap();
        std::fs::remove_file(super::VeraClient::cache_info_path(&root)).unwrap();
        let err = client
            .ensure_index_within(Some(std::time::Duration::from_secs(1)))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("health check timed out"));
        assert!(root.join(".revera/vera-pending-key").exists());
        assert!(client.cache_incompatibility().is_none());
        std::fs::write(root.join(".vera/allow-stats"), "1").unwrap();
        client.ensure_index().await.unwrap();
        assert!(root.join(".vera/cold").exists());
        assert!(!root.join(".revera/vera-pending-key").exists());
        assert!(super::VeraClient::is_index_ready(&root));

        // 4. Symlinked .revera parent is rejected by is_index_ready and cache_stamp
        let sym_repo = dir.path().join("sym-repo");
        std::fs::create_dir_all(sym_repo.join(".vera")).unwrap();
        std::os::unix::fs::symlink(root.join(".revera"), sym_repo.join(".revera")).unwrap();
        assert!(!super::VeraClient::is_index_ready(&sym_repo));
        assert!(super::VeraClient::cache_stamp(&sym_repo).is_none());

        // 5. Failed reranker activation is not cached as permanent degradation
        let mut rclient = script_client(
            &root,
            r#"case $1 in
  config)
    mkdir -p "$VERA_HOME"
    if [ "$3" = "retrieval.reranking_enabled" ] && [ "$4" = "true" ] && [ ! -e "$VERA_HOME/allow-rerank" ]; then
      echo "transient failure" >&2
      exit 1
    fi
    echo '{"ok":true}' > "$VERA_HOME/config.json"
    ;;
esac"#,
        );
        let rhome = dir.path().join("rerank-home");
        rclient.home = rhome.clone();
        rclient
            .env
            .push(("VERA_HOME".into(), rhome.display().to_string()));
        rclient.rerank = Some(super::RerankSettings {
            protocol: None,
            endpoint_path: None,
            return_documents: None,
            candidates: 20,
            max_doc_chars: 1000,
        });
        assert_eq!(
            rclient.configure().await.unwrap(),
            super::RerankState::Degraded
        );
        std::fs::write(rhome.join("allow-rerank"), "1").unwrap();
        assert_eq!(
            rclient.configure().await.unwrap(),
            super::RerankState::Enabled
        );
    }
}
