use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Wall-clock bound for any single git subprocess.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// Output bound for any single git subprocess (stdout).
const GIT_MAX_OUTPUT: usize = 256 * 1024 * 1024;

/// A git command that never prompts, never runs repository-configured
/// external diff/textconv drivers or fsmonitor hooks, and ignores the
/// user's global/system config for those knobs.
fn git_cmd(repo: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(repo)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.external=",
            "-c",
            "core.pager=cat",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    c
}

/// Run a git command with bounded time and output; returns (status, stdout, stderr).
/// Drains stderr to EOF (retaining up to 64 KiB) and kills the child immediately
/// on stdout overflow so pipes never deadlock.
async fn run_bounded(mut cmd: Command, what: &str) -> Result<(Option<i32>, Vec<u8>, String)> {
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to run {what}"))?;
    let mut stdout = child.stdout.take().context("git stdout")?;
    let mut stderr = child.stderr.take().context("git stderr")?;
    let work = async {
        let read_out = async move {
            let mut out = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = stdout.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<(bool, Vec<u8>), std::io::Error>((false, out));
                }
                if out.len() + n > GIT_MAX_OUTPUT {
                    return Ok((true, out));
                }
                out.extend_from_slice(&buf[..n]);
            }
        };
        let read_err = async move {
            let mut err = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = stderr.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<Vec<u8>, std::io::Error>(err);
                }
                if err.len() < 64 * 1024 {
                    let keep = (64 * 1024 - err.len()).min(n);
                    err.extend_from_slice(&buf[..keep]);
                }
            }
        };
        tokio::pin!(read_out);
        tokio::pin!(read_err);
        let mut err_done: Option<Vec<u8>> = None;
        let (over, out, err) = loop {
            tokio::select! {
                res = &mut read_out => {
                    let (over, out) = res?;
                    if over {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Ok::<(bool, Option<i32>, Vec<u8>, Vec<u8>), std::io::Error>((true, None, out, err_done.unwrap_or_default()));
                    }
                    let err = match err_done {
                        Some(e) => e,
                        None => read_err.await?,
                    };
                    break (false, out, err);
                }
                res = &mut read_err, if err_done.is_none() => {
                    err_done = Some(res?);
                }
            }
        };
        let status = child.wait().await?;
        Ok((over, status.code(), out, err))
    };
    let (over, code, out, err) = match tokio::time::timeout(GIT_TIMEOUT, work).await {
        Ok(r) => r.with_context(|| format!("{what}: reading output"))?,
        Err(_) => {
            bail!("{what} timed out after {}s", GIT_TIMEOUT.as_secs());
        }
    };
    if over {
        bail!("{what} output exceeds {} bytes", GIT_MAX_OUTPUT);
    }
    Ok((code, out, String::from_utf8_lossy(&err).trim().to_string()))
}

async fn git(repo: &Path, args: &[&str]) -> Result<String> {
    git_with_env(repo, args, &[]).await
}

async fn git_with_env(repo: &Path, args: &[&str], env: &[(String, String)]) -> Result<String> {
    let mut cmd = git_cmd(repo);
    cmd.args(args).envs(env.iter().cloned());
    let what = format!("git {}", args.first().copied().unwrap_or(""));
    let (code, out, err) = run_bounded(cmd, &what).await?;
    if code != Some(0) {
        bail!("git {} failed: {}", args.join(" "), err);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Full hex object id (SHA-1 or SHA-256).
pub fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub async fn rev_parse(repo: &Path, rev: &str) -> Result<String> {
    rev_parse_with_env(repo, rev, &[]).await
}

pub async fn rev_parse_with_env(
    repo: &Path,
    rev: &str,
    env: &[(String, String)],
) -> Result<String> {
    let out = git_with_env(
        repo,
        &["rev-parse", "--verify", "--end-of-options", rev],
        env,
    )
    .await?
    .trim()
    .to_string();
    if !is_oid(&out) {
        bail!("git rev-parse {rev}: unexpected output {out:?}");
    }
    Ok(out)
}

/// Resolve `rev` to a validated commit id (option-terminated, so a
/// revision like `--output=x` is never parsed as a flag).
pub async fn resolve_commit(repo: &Path, rev: &str) -> Result<String> {
    rev_parse(repo, &format!("{rev}^{{commit}}")).await
}

pub async fn is_shallow(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--is-shallow-repository"])
        .await
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

/// Content of a regular tracked file at `rev` (never a symlink, submodule
/// or tree). `Ok(None)` when absent or not a regular file; errors when
/// larger than `max_bytes`.
pub async fn read_blob(
    repo: &Path,
    rev: &str,
    path: &str,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    read_blob_with_env(repo, rev, path, max_bytes, &[]).await
}

pub async fn read_blob_with_env(
    repo: &Path,
    rev: &str,
    path: &str,
    max_bytes: usize,
    env: &[(String, String)],
) -> Result<Option<Vec<u8>>> {
    if !is_oid(rev) {
        bail!("read_blob: {rev:?} is not a resolved object id");
    }
    let listing = git_with_env(
        repo,
        &["ls-tree", "-z", "-l", "--full-tree", rev, "--", path],
        env,
    )
    .await?;
    let entry = listing.split('\0').find(|e| !e.is_empty());
    let Some(entry) = entry else {
        return Ok(None);
    };
    let (meta, name) = entry.split_once('\t').context("malformed ls-tree output")?;
    if name != path {
        return Ok(None);
    }
    let mut parts = meta.split_whitespace();
    let (mode, kind, oid, size_str) = (parts.next(), parts.next(), parts.next(), parts.next());
    if kind != Some("blob") || !matches!(mode, Some("100644") | Some("100755")) {
        return Ok(None);
    }
    let oid = oid.context("malformed ls-tree output")?;
    let size: usize = size_str.context("malformed ls-tree size")?.parse()?;
    if size > max_bytes {
        bail!("{path} at {rev} is {size} bytes (limit {max_bytes})");
    }
    let mut cmd = git_cmd(repo);
    cmd.args(["cat-file", "blob", oid])
        .envs(env.iter().cloned());
    let (code, out, err) = run_bounded(cmd, "git cat-file").await?;
    if code != Some(0) {
        bail!("git cat-file {oid} failed: {err}");
    }
    Ok(Some(out))
}

/// Paths under the given roots in an immutable tree, in one listing.
pub async fn tree_paths(repo: &Path, rev: &str, roots: &[&str]) -> Result<Vec<String>> {
    if !is_oid(rev) {
        bail!("tree_paths requires a resolved object id");
    }
    let mut args = vec![
        "ls-tree",
        "-r",
        "-z",
        "--full-tree",
        "--name-only",
        rev,
        "--",
    ];
    args.extend_from_slice(roots);
    Ok(git(repo, &args)
        .await?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Regular tracked files in the tree at `rev` (matching `read_blob` modes).
pub async fn tracked_files(repo: &Path, rev: &str) -> Result<HashSet<String>> {
    if !is_oid(rev) {
        bail!("tracked_files: {rev:?} is not a resolved object id");
    }
    let listing = git(repo, &["ls-tree", "-r", "-z", "--full-tree", rev]).await?;
    let mut files = HashSet::new();
    for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
        let (meta, path) = entry.split_once('\t').context("malformed ls-tree output")?;
        let mut parts = meta.split_whitespace();
        let (mode, kind) = (parts.next(), parts.next());
        if kind == Some("blob") && matches!(mode, Some("100644") | Some("100755")) {
            files.insert(path.to_string());
        }
    }
    Ok(files)
}

pub async fn current_head(repo: &Path) -> Result<String> {
    rev_parse(repo, "HEAD").await
}

pub async fn tracked_dirty(repo: &Path) -> Result<bool> {
    Ok(
        !git(repo, &["status", "--porcelain", "--untracked-files=no"])
            .await?
            .trim()
            .is_empty(),
    )
}

pub async fn checkout_detached(repo: &Path, sha: &str) -> Result<()> {
    if !is_oid(sha) {
        bail!("refusing to check out {sha:?}: not a full object id");
    }
    git(repo, &["checkout", "--detach", "--quiet", sha, "--"])
        .await
        .map(|_| ())
}

/// Ensure the working tree materializes the requested commit.
pub async fn materialize_head(repo: &Path, sha: &str) -> Result<()> {
    let current = current_head(repo).await?;
    if current != sha && !has_commit(repo, sha).await {
        fetch_sha(repo, sha).await?;
    }
    if tracked_dirty(repo).await? {
        bail!(
            "working tree has uncommitted changes to tracked files; commit or stash them so the reviewed tree matches {sha} (HEAD is {current})"
        );
    }
    if current != sha {
        checkout_detached(repo, sha).await?;
    }
    Ok(())
}

pub async fn is_repo(repo: &Path) -> bool {
    git(repo, &["rev-parse", "--is-inside-work-tree"])
        .await
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

/// `git cat-file -e <sha>` — is the object present locally?
pub async fn has_commit(repo: &Path, sha: &str) -> bool {
    is_oid(sha)
        && git(repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
            .await
            .is_ok()
}

/// Fetch a single sha from origin (shallow repos may lack the base).
pub async fn fetch_sha(repo: &Path, sha: &str) -> Result<()> {
    if !is_oid(sha) {
        bail!("refusing to fetch {sha:?}: not a full object id");
    }
    git(
        repo,
        &["fetch", "--no-tags", "--depth=1", "origin", "--", sha],
    )
    .await
    .map(|_| ())
}

/// Merge base of `base` and `head`. In a shallow clone a missing merge
/// base is fetched (deepening, then unshallowing) instead of silently
/// changing the diff semantics.
pub async fn merge_base(repo: &Path, base: &str, head: &str) -> Result<String> {
    let find = || async {
        git(repo, &["merge-base", "--end-of-options", base, head])
            .await
            .map(|s| s.trim().to_string())
    };
    if let Ok(mb) = find().await
        && is_oid(&mb)
    {
        return Ok(mb);
    }
    if is_shallow(repo).await {
        for deepen in ["--deepen=200", "--unshallow"] {
            tracing::info!("merge base of {base}...{head} missing; fetching history ({deepen})");
            if git(repo, &["fetch", "--no-tags", deepen, "origin"])
                .await
                .is_err()
            {
                continue;
            }
            if let Ok(mb) = find().await
                && is_oid(&mb)
            {
                return Ok(mb);
            }
        }
    }
    bail!(
        "no merge base between {base} and {head}; cannot compute the pull request diff (fetch full history, e.g. actions/checkout fetch-depth: 0)"
    )
}

/// The tree without files, which git knows in every repository.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// A git command for commits that reads `.gitattributes` from `source`. In the
/// checked-out head the pull request controls that file, and `-diff` there
/// makes git treat text as binary. Git before 2.41 cannot do this and reads
/// no attributes at all; there, paths are relative to the repository root.
async fn git_cmd_with_attributes(repo: &Path, source: &str) -> Result<Command> {
    let source = format!("--attr-source={source}");
    let mut cmd = git_cmd(repo);
    if git(repo, &[&source, "rev-parse", "--git-dir"])
        .await
        .is_ok()
    {
        cmd.arg(source);
        return Ok(cmd);
    }
    let dir = git(repo, &["rev-parse", "--absolute-git-dir"]).await?;
    let dir = Path::new(dir.trim_end_matches(['\n', '\r']));
    // attributes come from the work tree, then from the index
    cmd.current_dir(dir)
        .env("GIT_DIR", dir)
        .env("GIT_WORK_TREE", dir)
        .env("GIT_INDEX_FILE", dir.join("revera-no-index"));
    Ok(cmd)
}

/// `git diff base...head` (merge-base form) with external diff and
/// textconv drivers disabled. Never degrades to a two-dot diff.
/// `.gitattributes` and submodule settings of the head do not apply.
pub async fn diff(repo: &Path, base: &str, head: &str) -> Result<String> {
    let mb = merge_base(repo, base, head).await?;
    let mut cmd = git_cmd_with_attributes(repo, &mb).await?;
    cmd.args([
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-relative",
        "--ignore-submodules=none",
        "--unified=3",
        "--end-of-options",
        &mb,
        head,
        "--",
    ]);
    let (code, out, err) = run_bounded(cmd, "git diff").await?;
    if code != Some(0) {
        bail!("git diff {mb} {head} failed: {err}");
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Tracked paths where Revera and Vera keep the index and its identity. An
/// index that comes with the repository was not built here.
pub async fn tracked_index_files(repo: &Path) -> Result<bool> {
    let args = [
        "ls-files",
        "-z",
        "--",
        ":(icase).vera",
        ":(icase).vera.resume",
        ":(icase).revera/vera-cache.json",
        ":(icase).revera/vera-pending-key",
    ];
    let mut cmd = git_cmd(repo);
    // the checkout's own index, not one a caller such as a commit hook set
    cmd.env_remove("GIT_INDEX_FILE").args(args);
    let (code, out, err) = run_bounded(cmd, "git ls-files").await?;
    if code != Some(0) {
        bail!("git ls-files failed: {err}");
    }
    Ok(!out.is_empty())
}

/// `git patch-id --stable` of an already-computed unified diff, piped
/// concurrently inside `GIT_TIMEOUT` so stdin/stdout never deadlock.
pub async fn patch_id_of_diff(repo: &Path, diff_text: &str) -> Result<String> {
    use tokio::io::AsyncWriteExt;
    let mut child = git_cmd(repo)
        .args(["patch-id", "--stable"])
        .stdin(Stdio::piped())
        .spawn()
        .context("git patch-id")?;
    let mut stdin = child.stdin.take().context("git patch-id stdin")?;
    let mut stdout = child.stdout.take().context("git patch-id stdout")?;
    let mut stderr = child.stderr.take().context("git patch-id stderr")?;
    let bytes = diff_text.as_bytes();
    let work = async {
        let write_in = async {
            if let Err(e) = stdin.write_all(bytes).await
                && e.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(e);
            }
            drop(stdin);
            Ok::<(), std::io::Error>(())
        };
        let read_out = async {
            let mut out = Vec::new();
            (&mut stdout).take(64 * 1024).read_to_end(&mut out).await?;
            Ok::<Vec<u8>, std::io::Error>(out)
        };
        let read_err = async {
            let mut err = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stderr.read(&mut buf).await?;
                if n == 0 {
                    return Ok::<Vec<u8>, std::io::Error>(err);
                }
                if err.len() < 64 * 1024 {
                    let keep = (64 * 1024 - err.len()).min(n);
                    err.extend_from_slice(&buf[..keep]);
                }
            }
        };
        let (_, out, err) = tokio::try_join!(write_in, read_out, read_err)?;
        let status = child.wait().await?;
        Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), std::io::Error>((status, out, err))
    };
    let (status, out, err) = match tokio::time::timeout(GIT_TIMEOUT, work).await {
        Ok(r) => r.context("git patch-id I/O")?,
        Err(_) => bail!("git patch-id timed out after {}s", GIT_TIMEOUT.as_secs()),
    };
    if !status.success() {
        bail!(
            "git patch-id failed: {}",
            String::from_utf8_lossy(&err).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string())
}

/// `git patch-id --stable` of the base...head diff.
pub async fn patch_id(repo: &Path, base: &str, head: &str) -> Result<String> {
    let diff_text = diff(repo, base, head).await?;
    patch_id_of_diff(repo, &diff_text).await
}

/// Tree object id of `rev` — identifies exact content regardless of
/// commit metadata.
pub async fn tree_id(repo: &Path, rev: &str) -> Result<String> {
    rev_parse(repo, &format!("{rev}^{{tree}}")).await
}

fn exclude_pathspecs(exclude: &[String]) -> Vec<String> {
    exclude
        .iter()
        .filter(|g| !g.trim().is_empty())
        .map(|g| format!(":(exclude,glob){g}"))
        .collect()
}

/// `git grep -n -I -E` over tracked files at `rev` (or the checked-out tree
/// when `rev` is `None`), streaming output so callers can stop after enough
/// eligible matches without buffering up to 256 MiB.
pub async fn grep_at<F>(
    repo: &Path,
    rev: Option<&str>,
    pattern: &str,
    path_glob: Option<&str>,
    exclude: &[String],
    limit: usize,
    allow_path: F,
) -> Result<(Vec<String>, bool)>
where
    F: FnMut(&str) -> bool,
{
    grep_at_within(
        repo,
        rev,
        pattern,
        path_glob,
        exclude,
        limit,
        allow_path,
        GIT_TIMEOUT,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn grep_at_within<F>(
    repo: &Path,
    rev: Option<&str>,
    pattern: &str,
    path_glob: Option<&str>,
    exclude: &[String],
    limit: usize,
    mut allow_path: F,
    timeout: Duration,
) -> Result<(Vec<String>, bool)>
where
    F: FnMut(&str) -> bool,
{
    let mut args: Vec<String> = vec![
        "grep".into(),
        "-n".into(),
        "-I".into(),
        "-E".into(),
        "--no-color".into(),
        "-z".into(),
        "-e".into(),
        pattern.to_string(),
    ];
    if let Some(r) = rev {
        if !is_oid(r) {
            bail!("git grep requires a resolved object id");
        }
        args.push(r.to_string());
    }
    args.push("--".into());
    match path_glob {
        Some(g) if !g.trim().is_empty() => args.push(format!(":(glob){g}")),
        _ => args.push(".".into()),
    }
    args.extend(exclude_pathspecs(exclude));
    let mut cmd = match rev {
        Some(_) => git_cmd_with_attributes(repo, EMPTY_TREE).await?,
        None => git_cmd(repo),
    };
    cmd.args(&args);
    let mut child = cmd.spawn().context("failed to run git grep")?;
    let stdout = child.stdout.take().context("git grep stdout")?;
    let mut stderr = child.stderr.take().context("git grep stderr")?;
    let mut reader = tokio::io::BufReader::new(stdout);
    let rev_prefix = rev.map(|r| format!("{r}:"));
    let read_err = tokio::spawn(async move {
        let mut err = Vec::new();
        let mut b = [0u8; 4096];
        loop {
            match stderr.read(&mut b).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if err.len() < 64 * 1024 {
                        let keep = (64 * 1024 - err.len()).min(n);
                        err.extend_from_slice(&b[..keep]);
                    }
                }
            }
        }
        err
    });
    let work = async {
        const MAX_GREP_TOTAL_BYTES: usize = 256 * 1024;
        let mut kept = Vec::new();
        let mut kept_bytes = 0usize;
        let mut more = false;
        let mut bufs = GrepBufs::default();
        while let Some(record) = read_grep_record(&mut reader, &mut bufs).await? {
            let path = match &rev_prefix {
                Some(pfx) => record
                    .path
                    .strip_prefix(pfx.as_str())
                    .unwrap_or(&record.path),
                None => &record.path,
            };
            if !allow_path(path) {
                continue;
            }
            let entry = if record.text_truncated {
                format!("{path}:{}:{}…", record.lineno, record.text)
            } else {
                format!("{path}:{}:{}", record.lineno, record.text)
            };
            if kept.len() >= limit
                || (!kept.is_empty()
                    && kept_bytes.saturating_add(entry.len()) > MAX_GREP_TOTAL_BYTES)
            {
                more = true;
                let _ = child.kill().await;
                break;
            }
            kept_bytes = kept_bytes.saturating_add(entry.len() + 1);
            kept.push(entry);
        }
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((kept, more, status))
    };
    let outcome = tokio::time::timeout(timeout, work).await;
    let (kept, more, status) = match outcome {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            read_err.abort();
            return Err(e.context("git grep: reading output"));
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            read_err.abort();
            bail!("git grep timed out after {}s", timeout.as_secs());
        }
    };
    let err = read_err.await.unwrap_or_default();
    if more {
        return Ok((kept, true));
    }
    match status.code() {
        Some(0) | Some(1) => Ok((kept, false)),
        _ => bail!("git grep failed: {}", String::from_utf8_lossy(&err).trim()),
    }
}

#[derive(Default)]
struct GrepBufs {
    path: Vec<u8>,
    lineno: Vec<u8>,
    text: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
struct GrepRecord {
    path: String,
    lineno: u64,
    text: String,
    text_truncated: bool,
}

/// One `git grep -z -n` record: `<path>\0<lineno>\0<text>\n` (the path may
/// carry a `<rev>:` prefix). Only the matched text may be truncated; an
/// oversized or incomplete path or line number is an error so path policy
/// never sees a fabricated identifier. Returns `None` at a clean EOF.
async fn read_grep_record<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    bufs: &mut GrepBufs,
) -> Result<Option<GrepRecord>> {
    const MAX_GREP_FIELD_BYTES: usize = 8 * 1024;
    const MAX_GREP_TEXT_BYTES: usize = 4 * 1024;
    let (path_eof, path_truncated) =
        read_until_bounded(reader, b'\0', &mut bufs.path, MAX_GREP_FIELD_BYTES).await?;
    if path_eof && bufs.path.is_empty() {
        return Ok(None);
    }
    if path_eof {
        bail!("git grep output ended inside a path");
    }
    if path_truncated {
        bail!("git grep path exceeds {MAX_GREP_FIELD_BYTES} bytes");
    }
    let (line_eof, line_truncated) =
        read_until_bounded(reader, b'\0', &mut bufs.lineno, MAX_GREP_FIELD_BYTES).await?;
    if line_eof || line_truncated {
        bail!("git grep output has an incomplete line number");
    }
    let lineno = std::str::from_utf8(&bufs.lineno)
        .ok()
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
        .context("git grep output has a malformed line number")?;
    let (_, text_truncated) =
        read_until_bounded(reader, b'\n', &mut bufs.text, MAX_GREP_TEXT_BYTES).await?;
    let text = String::from_utf8_lossy(&bufs.text);
    Ok(Some(GrepRecord {
        path: String::from_utf8_lossy(&bufs.path).into_owned(),
        lineno,
        text: text.trim_end_matches('\r').to_string(),
        text_truncated,
    }))
}

/// Read bytes up to (and excluding) `delim`, storing at most `cap` bytes in `out`
/// while draining any overflow up to `delim` so memory stays bounded.
/// Returns `(reached_eof_before_delim, was_truncated)`.
async fn read_until_bounded<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    delim: u8,
    out: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<(bool, bool)> {
    use tokio::io::AsyncBufReadExt;
    out.clear();
    let mut truncated = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok((true, truncated));
        }
        let (chunk, found) = match available.iter().position(|&b| b == delim) {
            Some(pos) => (&available[..pos], true),
            None => (available, false),
        };
        let room = cap.saturating_sub(out.len());
        let take = chunk.len().min(room);
        out.extend_from_slice(&chunk[..take]);
        if chunk.len() > take {
            truncated = true;
        }
        let consume = chunk.len() + usize::from(found);
        reader.consume(consume);
        if found {
            return Ok((false, truncated));
        }
    }
}

/// `git grep -n -I -E` over tracked files at the checked-out head, honouring
/// exclusion globs. Output lines are `path:line:text`. A non-matching pattern
/// yields an empty string; an invalid pattern is an error.
pub async fn grep(
    repo: &Path,
    pattern: &str,
    path_glob: Option<&str>,
    exclude: &[String],
) -> Result<String> {
    let mut args: Vec<String> = vec![
        "grep".into(),
        "-n".into(),
        "-I".into(),
        "-E".into(),
        "--no-color".into(),
        "-e".into(),
        pattern.to_string(),
        "--".into(),
    ];
    match path_glob {
        Some(g) if !g.trim().is_empty() => args.push(format!(":(glob){g}")),
        _ => args.push(".".into()),
    }
    args.extend(exclude_pathspecs(exclude));
    let mut cmd = git_cmd(repo);
    cmd.args(&args);
    let (code, out, err) = run_bounded(cmd, "git grep").await?;
    match code {
        Some(0) | Some(1) => Ok(String::from_utf8_lossy(&out).into_owned()),
        _ => bail!("git grep failed: {err}"),
    }
}

/// Tracked files at the checked-out head matching an optional glob, honouring
/// exclusion globs. Uses `-z` so non-ASCII filenames are never C-quoted.
pub async fn ls_files(repo: &Path, glob: Option<&str>, exclude: &[String]) -> Result<Vec<String>> {
    let mut args: Vec<String> = vec!["ls-files".into(), "-z".into(), "--".into()];
    match glob {
        Some(g) if !g.trim().is_empty() => args.push(format!(":(glob){g}")),
        _ => args.push(".".into()),
    }
    args.extend(exclude_pathspecs(exclude));
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = git(repo, &argv).await?;
    Ok(out
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect())
}

pub fn repo_root(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tracked_files_lists_only_regular_files_at_the_requested_revision() {
        use std::os::unix::fs::symlink;

        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("tracked file.rs"), "tracked\n").unwrap();
        symlink("tracked file.rs", repo.path().join("link.rs")).unwrap();
        run_git(repo.path(), &["add", "--", "."]);
        run_git(
            repo.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "base",
            ],
        );
        let head = resolve_commit(repo.path(), "HEAD").await.unwrap();
        std::fs::write(repo.path().join("untracked.rs"), "not in head\n").unwrap();

        let files = tracked_files(repo.path(), &head).await.unwrap();

        assert_eq!(files, HashSet::from(["tracked file.rs".to_string()]));

        // Newline-bearing tracked filenames must be parsed through NUL delimiters intact.
        let nl_name = "dir\nname.rs";
        std::fs::write(repo.path().join(nl_name), "needle_value\n").unwrap();
        run_git(repo.path(), &["add", "--", nl_name]);
        run_git(
            repo.path(),
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-qm",
                "newline file",
            ],
        );
        let head2 = resolve_commit(repo.path(), "HEAD").await.unwrap();
        let (hits, more) = grep_at(
            repo.path(),
            Some(&head2),
            "needle_value",
            None,
            &[],
            10,
            |p| p == nl_name,
        )
        .await
        .unwrap();
        assert!(!more);
        assert_eq!(hits, vec![format!("{nl_name}:1:needle_value")]);
    }

    #[tokio::test]
    async fn grep_records_reject_incomplete_identifiers() {
        async fn parse(bytes: &[u8]) -> Result<Vec<GrepRecord>> {
            let mut reader = bytes;
            let mut bufs = GrepBufs::default();
            let mut out = Vec::new();
            while let Some(r) = read_grep_record(&mut reader, &mut bufs).await? {
                out.push(r);
            }
            Ok(out)
        }
        let long_text = "t".repeat(5000);
        let ok = parse(format!("a\nb.rs\x007\x00{long_text}\r\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(ok.len(), 1);
        assert_eq!((ok[0].path.as_str(), ok[0].lineno), ("a\nb.rs", 7));
        assert!(ok[0].text_truncated);
        assert_eq!(ok[0].text.len(), 4096);

        // A path beyond the field cap must not be shortened into a different
        // (possibly policy-allowed) path.
        let long_path = format!("{}/.env", "d".repeat(9000));
        let err = parse(format!("{long_path}\x001\x00secret\n").as_bytes())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("path exceeds"), "{err}");
        let long_lineno = "1".repeat(9000);
        assert!(
            parse(format!("a.rs\x00{long_lineno}\x00x\n").as_bytes())
                .await
                .is_err()
        );
        for bad in [
            &b"a.rs"[..],
            b"a.rs\x0012",
            b"a.rs\x00\x00x\n",
            b"a.rs\x001a\x00x\n",
        ] {
            assert!(parse(bad).await.is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn grep_at_enforces_timeout() {
        let repo = tempfile::tempdir().unwrap();
        run_git(repo.path(), &["init", "-q"]);
        // Enough output that the search cannot finish before the timer is polled.
        std::fs::write(repo.path().join("a.rs"), "needle\n".repeat(500_000)).unwrap();
        run_git(repo.path(), &["add", "--", "a.rs"]);
        let err = grep_at_within(
            repo.path(),
            None,
            "needle",
            None,
            &[],
            10,
            |_| false,
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
    }
}
