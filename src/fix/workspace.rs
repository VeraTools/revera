//! Controller-owned Git state, never a repository created by the agent.
//! Export and hashing use raw blobs, not checkout, attributes, filters or hooks.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

/// Pure-safe-Rust RFC 3174 SHA-1 for in-process Git blob hashing (zero subprocesses).
fn sha1_git_blob(bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    let total_bits = ((header.len() + bytes.len()) as u64).wrapping_mul(8);
    let mut h = [
        0x67452301u32,
        0xEFCDAB89u32,
        0x98BADCFEu32,
        0x10325476u32,
        0xC3D2E1F0u32,
    ];
    let mut block = [0u8; 64];
    let mut block_len = 0usize;
    let mut compress = |b: &[u8; 64]| {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b0, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b0 & c) | ((!b0) & d), 0x5A827999u32),
                20..=39 => (b0 ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b0 & c) | (b0 & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b0 ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b0.rotate_left(30);
            b0 = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b0);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    };
    for chunk in [header.as_bytes(), bytes] {
        let mut offset = 0;
        while offset < chunk.len() {
            let take = (64 - block_len).min(chunk.len() - offset);
            block[block_len..block_len + take].copy_from_slice(&chunk[offset..offset + take]);
            block_len += take;
            offset += take;
            if block_len == 64 {
                compress(&block);
                block_len = 0;
            }
        }
    }
    block[block_len] = 0x80;
    block_len += 1;
    if block_len > 56 {
        block[block_len..64].fill(0);
        compress(&block);
        block_len = 0;
    }
    block[block_len..56].fill(0);
    block[56..64].copy_from_slice(&total_bits.to_be_bytes());
    compress(&block);
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    hex::encode(out)
}

fn git_blob_oid(bytes: &[u8], sha256: bool) -> String {
    if sha256 {
        let mut hasher = sha2::Sha256::new();
        hasher.update(format!("blob {}\0", bytes.len()).as_bytes());
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    } else {
        sha1_git_blob(bytes)
    }
}

/// Write a disposable file inside a fresh scratch tree without per-file fsync.
fn write_scratch_file(root: &Path, relative: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        crate::fsutil::ensure_dir(root, parent)?;
    }
    let dest = root.join(relative);
    std::fs::write(&dest, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    Ok(())
}

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
const MAX_TREE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;
const BATCH_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const BATCH_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Debug, thiserror::Error)]
#[error("fix workspace operation failed: {0}")]
pub struct Error(String);
impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self(crate::redact::diagnostic(&format!("{error:#}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Added,
    Modified,
    Deleted,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub status: Status,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    pub binary: bool,
    pub additions: u64,
    pub deletions: u64,
    pub size: u64,
    pub new_content: Option<String>,
    pub old_content: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Patch {
    pub files: Vec<FileChange>,
    pub unified: String,
}
#[derive(Debug, Clone)]
pub struct Workspace {
    pub tree: PathBuf,
    pub sha: String,
    git: PathBuf,
    objects: PathBuf,
    root: PathBuf,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    mode: u32,
    oid: String,
}

fn git_base() -> Command {
    let mut c = Command::new("git");
    c.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    c.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.safecrlf=false",
        "-c",
        "core.quotePath=true",
    ]);
    c.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}
async fn output(mut c: Command, input: Option<&[u8]>) -> Result<Vec<u8>> {
    if input.is_some() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.spawn()?;
    let stdin = child.stdin.take();
    let operation = async {
        let write = async {
            if let (Some(mut stdin), Some(input)) = (stdin, input) {
                stdin.write_all(input).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let ((), o) = tokio::try_join!(write, child.wait_with_output())?;
        ensure!(
            o.status.success(),
            "git failed: {}",
            crate::redact::diagnostic(&String::from_utf8_lossy(&o.stderr))
        );
        ensure!(
            o.stdout.len() <= 64 * 1024 * 1024,
            "Git output exceeded 64 MB"
        );
        Ok(o.stdout)
    };
    tokio::time::timeout(std::time::Duration::from_secs(60), operation)
        .await
        .context("fix Git operation timed out")?
}
impl Workspace {
    fn empty_tree(&self) -> &'static str {
        if self.sha.len() == 64 {
            EMPTY_TREE_SHA256
        } else {
            EMPTY_TREE_SHA1
        }
    }
    fn cmd(&self) -> Command {
        let mut c = git_base();
        c.arg(format!("--git-dir={}", self.git.display()))
            .arg(format!("--work-tree={}", self.tree.display()));
        c.arg(format!("--attr-source={}", self.empty_tree()));
        c.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.objects);
        c.env("GIT_INDEX_FILE", self.root.join("index"));
        c
    }
    async fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut c = self.cmd();
        c.args(args);
        output(c, input).await
    }
    async fn entries(&self) -> Result<BTreeMap<String, Entry>> {
        let raw = self
            .git(&["ls-tree", "-rz", "--full-tree", &self.sha], None)
            .await?;
        let mut out = BTreeMap::new();
        for line in raw.split(|b| *b == 0).filter(|l| !l.is_empty()) {
            let line = std::str::from_utf8(line).context("non UTF-8 Git path")?;
            let (head, path) = line.split_once('\t').context("invalid Git tree record")?;
            ensure!(super::policy::valid_path(path), "unsafe path at pinned SHA");
            let parts: Vec<_> = head.split(' ').collect();
            ensure!(
                parts.len() == 3 && crate::git::is_oid(parts[2]),
                "invalid Git tree entry"
            );
            out.insert(
                path.into(),
                Entry {
                    mode: u32::from_str_radix(parts[0], 8)?,
                    oid: parts[2].into(),
                },
            );
        }
        ensure!(out.len() <= 100_000, "tree exceeds 100000 files");
        Ok(out)
    }
    async fn blob(&self, oid: &str) -> Result<Vec<u8>> {
        let size = self.git(&["cat-file", "-s", oid], None).await?;
        ensure!(
            std::str::from_utf8(&size)?.trim().parse::<u64>()? <= MAX_BLOB_BYTES,
            "blob exceeds 16 MB export limit"
        );
        self.git(&["cat-file", "blob", oid], None).await
    }
    /// Typed controller boundary, preserving the operation's redacted cause.
    pub async fn diff(&self) -> std::result::Result<Patch, Error> {
        self.diff_inner().await.map_err(Into::into)
    }

    async fn diff_inner(&self) -> Result<Patch> {
        let old = self.entries().await?;
        let is_sha256 = self.sha.len() == 64;
        let mut new = BTreeMap::new();
        let mut changed_contents = BTreeMap::new();
        let mut changed_paths = Vec::new();
        let mut total = 0u64;
        let mut count = 0usize;
        let mut dirs = vec![self.tree.clone()];
        while let Some(dir) = dirs.pop() {
            for e in std::fs::read_dir(dir)? {
                let e = e?;
                count += 1;
                ensure!(count <= 100_000, "tree exceeds 100000 entries");
                if e.file_name().eq_ignore_ascii_case(".git") {
                    continue;
                }
                let full = e.path();
                let path = full
                    .strip_prefix(&self.tree)?
                    .to_str()
                    .context("non UTF-8 path")?
                    .to_owned();
                ensure!(super::policy::valid_path(&path), "unsafe workspace path");
                let m = std::fs::symlink_metadata(&full)?;
                if m.is_dir() {
                    dirs.push(full);
                    continue;
                }
                let (mode, bytes) = if m.is_file() {
                    ensure!(
                        m.len() <= MAX_BLOB_BYTES,
                        "file exceeds 16 MB snapshot limit"
                    );
                    let mut mode = 0o100644;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if m.permissions().mode() & 0o111 != 0 {
                            mode = 0o100755;
                        }
                    }
                    (mode, std::fs::read(&full)?)
                } else if m.file_type().is_symlink() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::ffi::OsStrExt;
                        (
                            0o120000,
                            std::fs::read_link(&full)?.as_os_str().as_bytes().to_vec(),
                        )
                    }
                    #[cfg(not(unix))]
                    {
                        bail!("symlinks unsupported");
                    }
                } else {
                    bail!("special files forbidden in workspace");
                };
                total += bytes.len() as u64;
                ensure!(total <= MAX_TREE_BYTES, "tree exceeds 256 MB");
                let oid = git_blob_oid(&bytes, is_sha256);
                let entry = Entry { mode, oid };
                let unchanged = old.get(&path) == Some(&entry);
                new.insert(path.clone(), entry);
                if !unchanged {
                    changed_paths.push(path.clone());
                    changed_contents.insert(path, bytes);
                }
            }
        }
        for (p, e) in &old {
            if e.mode == 0o160000 {
                let full = self.tree.join(p);
                if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir())
                    && std::fs::read_dir(full)?.next().is_none()
                {
                    new.insert(p.clone(), e.clone());
                }
            }
        }
        let deleted_paths: Vec<String> = old
            .keys()
            .filter(|p| !new.contains_key(*p))
            .cloned()
            .collect();
        if changed_paths.is_empty() && deleted_paths.is_empty() {
            return Ok(Patch::default());
        }
        // Only write changed blobs into the temporary bare git object store.
        for path in &changed_paths {
            let bytes = &changed_contents[path];
            let hash = self
                .git(
                    &["hash-object", "-w", "--no-filters", "--stdin"],
                    Some(bytes),
                )
                .await?;
            let oid = std::str::from_utf8(&hash)?.trim().to_owned();
            if let Some(entry) = new.get_mut(path) {
                entry.oid = oid;
            }
        }
        self.git(&["read-tree", &self.sha], None).await?;
        let zero_oid = if is_sha256 {
            "0".repeat(64)
        } else {
            "0".repeat(40)
        };
        let mut index = Vec::new();
        for p in &deleted_paths {
            index.extend_from_slice(format!("0 {zero_oid}\t{p}\0").as_bytes());
        }
        for p in &changed_paths {
            let e = &new[p];
            index.extend_from_slice(format!("{:o} {}\t{p}\0", e.mode, e.oid).as_bytes());
        }
        self.git(&["update-index", "-z", "--index-info"], Some(&index))
            .await?;
        let raw = self
            .git(
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--binary",
                    "--full-index",
                    &self.sha,
                    "--",
                ],
                None,
            )
            .await?;
        let unified = String::from_utf8(raw).context("non UTF-8 diff")?;
        let stats = self
            .git(
                &[
                    "diff",
                    "--cached",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--numstat",
                    "-z",
                    &self.sha,
                    "--",
                ],
                None,
            )
            .await?;
        let mut counts = BTreeMap::new();
        for s in stats.split(|b| *b == 0).filter(|b| !b.is_empty()) {
            let mut p = std::str::from_utf8(s)?.splitn(3, '\t');
            let a = p.next().context("numstat additions")?;
            let d = p.next().context("numstat deletions")?;
            let path = p.next().context("numstat path")?;
            counts.insert(
                path.to_string(),
                (a.parse().unwrap_or(0), d.parse().unwrap_or(0), a == "-"),
            );
        }
        let mut files = Vec::new();
        for path in changed_paths
            .iter()
            .chain(deleted_paths.iter())
            .collect::<std::collections::BTreeSet<_>>()
        {
            let before = old.get(path);
            let after = new.get(path);
            if before == after {
                continue;
            }
            let old_bytes = match before {
                Some(e) if e.mode != 0o160000 => Some(self.blob(&e.oid).await?),
                _ => None,
            };
            let new_bytes = changed_contents.get(path);
            let (additions, deletions, binary_stat) = counts.get(path).copied().unwrap_or_default();
            let binary = binary_stat
                || old_bytes
                    .as_ref()
                    .is_some_and(|b| b.contains(&0) || std::str::from_utf8(b).is_err())
                || new_bytes.is_some_and(|b| b.contains(&0) || std::str::from_utf8(b).is_err());
            files.push(FileChange {
                path: path.clone(),
                status: if before.is_none() {
                    Status::Added
                } else if after.is_none() {
                    Status::Deleted
                } else {
                    Status::Modified
                },
                old_mode: before.map(|e| e.mode),
                new_mode: after.map(|e| e.mode),
                binary,
                additions,
                deletions,
                size: new_bytes.map_or(0, |b| b.len() as u64),
                new_content: new_bytes.and_then(|b| String::from_utf8(b.clone()).ok()),
                old_content: old_bytes.and_then(|b| String::from_utf8(b).ok()),
            });
        }
        Ok(Patch { files, unified })
    }
    pub async fn apply_check(&self, patch: &Patch) -> std::result::Result<(), Error> {
        self.apply_check_inner(patch).await.map_err(Into::into)
    }

    async fn apply_check_inner(&self, patch: &Patch) -> Result<()> {
        ensure!(
            !patch.files.is_empty() && !patch.unified.is_empty(),
            "empty patch"
        );
        let index = self
            .root
            .join(format!("apply-index-{}", uuid::Uuid::new_v4().simple()));
        let result = async {
            let mut c = self.cmd();
            c.env("GIT_INDEX_FILE", &index)
                .args(["read-tree", &self.sha]);
            output(c, None).await?;
            let mut c = self.cmd();
            c.env("GIT_INDEX_FILE", &index).args([
                "apply",
                "--cached",
                "--check",
                "--whitespace=nowarn",
                "-",
            ]);
            output(c, Some(patch.unified.as_bytes())).await?;
            Ok(())
        }
        .await;
        let _ = std::fs::remove_file(index);
        result
    }
}

pub async fn prepare(
    checkout_git_dir: &Path,
    sha: &str,
    dir: &Path,
) -> std::result::Result<Workspace, Error> {
    prepare_inner(checkout_git_dir, sha, dir)
        .await
        .map_err(Into::into)
}

async fn prepare_inner(checkout_git_dir: &Path, sha: &str, dir: &Path) -> Result<Workspace> {
    ensure!(
        crate::git::is_oid(sha),
        "workspace SHA must be a full object ID"
    );
    ensure!(
        dir.is_absolute() && !dir.exists(),
        "workspace must be a new absolute directory"
    );
    let parent = dir.parent().context("workspace parent")?;
    crate::fsutil::ensure_dir(
        parent,
        Path::new(dir.file_name().context("workspace name")?),
    )?;
    let tree = crate::fsutil::ensure_dir(dir, Path::new("tree"))?;
    let root = crate::fsutil::ensure_dir(dir, Path::new("control"))?;
    let git = root.join("git");
    let source = checkout_git_dir.canonicalize()?;
    let mut c = git_base();
    c.arg(format!("--git-dir={}", source.display())).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ]);
    let objects =
        PathBuf::from(std::str::from_utf8(&output(c, None).await?)?.trim()).canonicalize()?;
    let mut c = git_base();
    c.args(["init", "--bare", "--template="]);
    if sha.len() == 64 {
        c.arg("--object-format=sha256");
    }
    c.arg(&git);
    output(c, None).await?;
    let ws = Workspace {
        tree,
        sha: sha.into(),
        git,
        objects,
        root,
    };
    ws.git(&["cat-file", "-e", &format!("{sha}^{{commit}}")], None)
        .await?;
    // Ensure the empty tree exists even in repositories that never had one.
    ws.git(&["hash-object", "-w", "-t", "tree", "--stdin"], Some(&[]))
        .await?;
    let entries = ws.entries().await?;
    let mut blob_entries = Vec::new();
    for (path, e) in entries {
        if e.mode == 0o160000 {
            crate::fsutil::ensure_dir(&ws.tree, Path::new(&path))?;
            continue;
        }
        blob_entries.push((path, e));
    }
    if !blob_entries.is_empty() {
        // Stream every blob through a single `git cat-file --batch` subprocess.
        let mut c = ws.cmd();
        c.args(["cat-file", "--batch"]).stdin(Stdio::piped());
        let mut child = c.spawn()?;
        let mut stdin = child.stdin.take().context("cat-file stdin")?;
        let stdout = child.stdout.take().context("cat-file stdout")?;
        let oids: Vec<String> = blob_entries.iter().map(|(_, e)| e.oid.clone()).collect();
        let writer = async move {
            for oid in oids {
                stdin.write_all(oid.as_bytes()).await?;
                stdin.write_all(b"\n").await?;
            }
            stdin.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        let tree_root = ws.tree.clone();
        let reader = async move {
            let mut reader = BufReader::new(stdout);
            let mut header = String::new();
            let mut total = 0u64;
            for (path, e) in blob_entries {
                header.clear();
                let n = tokio::time::timeout(BATCH_IDLE_TIMEOUT, reader.read_line(&mut header))
                    .await
                    .context("fix Git batch export stalled waiting for header")??;
                ensure!(n > 0, "unexpected EOF from git cat-file --batch");
                let parts: Vec<&str> = header.trim_end_matches(['\r', '\n']).split(' ').collect();
                ensure!(
                    parts.len() == 3 && parts[1] == "blob",
                    "missing or non-blob object in cat-file --batch"
                );
                let size: u64 = parts[2].parse().context("invalid blob size")?;
                ensure!(size <= MAX_BLOB_BYTES, "blob exceeds 16 MB export limit");
                total += size;
                ensure!(total <= MAX_TREE_BYTES, "tree exceeds 256 MB export limit");
                let mut bytes = vec![0u8; size as usize];
                tokio::time::timeout(BATCH_IDLE_TIMEOUT, reader.read_exact(&mut bytes))
                    .await
                    .context("fix Git batch export stalled reading blob")??;
                let mut lf = [0u8; 1];
                tokio::time::timeout(BATCH_IDLE_TIMEOUT, reader.read_exact(&mut lf))
                    .await
                    .context("fix Git batch export stalled reading delimiter")??;
                match e.mode {
                    0o100644 | 0o100755 => {
                        write_scratch_file(&tree_root, Path::new(&path), &bytes, e.mode)?;
                    }
                    #[cfg(unix)]
                    0o120000 => {
                        use std::os::unix::{ffi::OsStrExt, fs::symlink};
                        let parent = Path::new(&path).parent().unwrap();
                        crate::fsutil::ensure_dir(&tree_root, parent)?;
                        symlink(std::ffi::OsStr::from_bytes(&bytes), tree_root.join(&path))?;
                    }
                    _ => bail!("unsupported tree mode"),
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let operation = async {
            let ((), (), status) = tokio::try_join!(writer, reader, async {
                Ok::<_, anyhow::Error>(child.wait().await?)
            })?;
            ensure!(status.success(), "git cat-file --batch failed");
            Ok::<_, anyhow::Error>(())
        };
        tokio::time::timeout(BATCH_TOTAL_TIMEOUT, operation)
            .await
            .context("fix Git batch export timed out")??;
    }
    Ok(ws)
}

/// A disposable test tree: no Git metadata; symlinks are preserved, never followed.
/// Streams files one at a time without buffering the whole tree in RAM or fsyncing.
pub fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    ensure!(!destination.exists(), "test copy already exists");
    crate::fsutil::ensure_dir(
        destination.parent().context("copy parent")?,
        Path::new(destination.file_name().context("copy name")?),
    )?;
    let mut dirs = vec![source.to_path_buf()];
    let mut count = 0usize;
    let mut total = 0u64;
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            count += 1;
            ensure!(count <= 100_000, "tree exceeds 100000 entries");
            if e.file_name().eq_ignore_ascii_case(".git") {
                continue;
            }
            let full = e.path();
            let rel = full.strip_prefix(source)?;
            let rel_str = rel.to_str().context("non UTF-8 path")?;
            ensure!(super::policy::valid_path(rel_str), "unsafe workspace path");
            let m = std::fs::symlink_metadata(&full)?;
            if m.is_dir() {
                dirs.push(full);
                continue;
            }
            if m.is_file() {
                ensure!(
                    m.len() <= MAX_BLOB_BYTES,
                    "file exceeds 16 MB snapshot limit"
                );
                total += m.len();
                ensure!(total <= MAX_TREE_BYTES, "tree exceeds 256 MB");
                let parent = rel.parent().unwrap_or_else(|| Path::new(""));
                if !parent.as_os_str().is_empty() {
                    crate::fsutil::ensure_dir(destination, parent)?;
                }
                let dest = destination.join(rel);
                std::fs::copy(&full, &dest)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = if m.permissions().mode() & 0o111 != 0 {
                        0o755
                    } else {
                        0o644
                    };
                    std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(mode))?;
                }
            } else if m.file_type().is_symlink() {
                #[cfg(unix)]
                {
                    use std::os::unix::{ffi::OsStrExt, fs::symlink};
                    let target = std::fs::read_link(&full)?;
                    total += target.as_os_str().as_bytes().len() as u64;
                    ensure!(total <= MAX_TREE_BYTES, "tree exceeds 256 MB");
                    let parent = rel.parent().unwrap_or_else(|| Path::new(""));
                    if !parent.as_os_str().is_empty() {
                        crate::fsutil::ensure_dir(destination, parent)?;
                    }
                    symlink(target, destination.join(rel))?;
                }
                #[cfg(not(unix))]
                {
                    bail!("symlinks unsupported");
                }
            } else {
                bail!("special files forbidden in workspace");
            }
        }
    }
    Ok(())
}
