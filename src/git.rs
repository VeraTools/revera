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

/// `git diff base...head` (merge-base form) with external diff and
/// textconv drivers disabled. Never degrades to a two-dot diff.
pub async fn diff(repo: &Path, base: &str, head: &str) -> Result<String> {
    let mb = merge_base(repo, base, head).await?;
    git(
        repo,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--no-relative",
            "--unified=3",
            "--end-of-options",
            &mb,
            head,
            "--",
        ],
    )
    .await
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
    mut allow_path: F,
) -> Result<(Vec<String>, bool)>
where
    F: FnMut(&str) -> bool,
{
    use tokio::io::AsyncBufReadExt;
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
    let mut cmd = git_cmd(repo);
    cmd.args(&args);
    let mut child = cmd.spawn().context("failed to run git grep")?;
    let stdout = child.stdout.take().context("git grep stdout")?;
    let mut stderr = child.stderr.take().context("git grep stderr")?;
    let mut reader = tokio::io::BufReader::new(stdout);
    let mut kept = Vec::new();
    let mut more = false;
    let mut buf = Vec::new();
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
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).await?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        // With `-z`, git grep emits `<rev>:<path>\0<line>\0<text>` (or `<path>\0<line>\0<text>`).
        let mut parts = line.splitn(3, '\0');
        let Some(raw_path) = parts.next() else {
            continue;
        };
        let Some(lineno) = parts.next() else {
            continue;
        };
        let text = parts.next().unwrap_or("");
        let path = match &rev_prefix {
            Some(pfx) => raw_path.strip_prefix(pfx.as_str()).unwrap_or(raw_path),
            None => raw_path,
        };
        if !allow_path(path) {
            continue;
        }
        if kept.len() >= limit {
            more = true;
            let _ = child.kill().await;
            break;
        }
        kept.push(format!("{path}:{lineno}:{text}"));
    }
    let status = child.wait().await?;
    let err = read_err.await.unwrap_or_default();
    if more {
        return Ok((kept, true));
    }
    match status.code() {
        Some(0) | Some(1) => Ok((kept, false)),
        _ => bail!("git grep failed: {}", String::from_utf8_lossy(&err).trim()),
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
    }
}
