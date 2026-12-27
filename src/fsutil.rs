//! Filesystem writes for Revera-owned files under the repository
//! (`.revera/`). The checked-out tree is PR content, so every directory on
//! the way and the target itself must not be a symlink; replacement is
//! atomic (temp file in the same directory, fsync, rename).

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Error unless `p` is absent or a real (non-symlink) directory.
fn check_dir(p: &Path) -> Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing to write through it", p.display())
        }
        Ok(m) if !m.is_dir() => bail!("{} exists and is not a directory", p.display()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
    }
}

/// Ensure `root/rel_dir` exists as a real directory tree under `root`,
/// creating missing components without following symlinks.
pub fn ensure_dir(root: &Path, rel_dir: &Path) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in rel_dir.components() {
        match comp {
            std::path::Component::Normal(c) => cur.push(c),
            std::path::Component::CurDir => continue,
            _ => bail!("{} is not a plain relative path", rel_dir.display()),
        }
        check_dir(&cur)?;
        if let Err(e) = std::fs::create_dir(&cur) {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                check_dir(&cur)?;
            } else {
                return Err(e).with_context(|| format!("create {}", cur.display()));
            }
        }
    }
    Ok(cur)
}

/// Error when `p` exists as a symlink (or a non-file).
pub fn check_regular_target(p: &Path) -> Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing to replace it", p.display())
        }
        Ok(m) if !m.is_file() => bail!("{} exists and is not a regular file", p.display()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("stat {}", p.display())),
    }
}

/// Atomically replace `dir/name` with `bytes`. `dir` must already be a
/// checked real directory (see [`ensure_dir`]).
pub fn write_atomic_in(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    write_atomic_mode(dir, name, bytes, false)
}

/// Atomic secret storage, private from the instant the file is created.
pub fn write_secret_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    write_atomic_mode(dir, name, bytes, true)
}

/// Create a new private log without following or replacing an existing file.
pub fn create_private(dir: &Path, name: &str) -> Result<std::fs::File> {
    check_dir(dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(dir.join(name))?)
}

fn write_atomic_mode(dir: &Path, name: &str, bytes: &[u8], private: bool) -> Result<()> {
    check_dir(dir)?;
    let target = dir.join(name);
    check_regular_target(&target)?;
    let tmp = dir.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    let res = (|| -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut f = options
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &target).with_context(|| format!("replace {}", target.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Atomically write `root/rel` (e.g. `.revera/state.json`), refusing any
/// symlinked component.
pub fn write_repo_file(root: &Path, rel: &Path, bytes: &[u8]) -> Result<()> {
    let (dir, name) = repo_target(root, rel)?;
    write_atomic_in(&dir, &name, bytes)
}

/// Checked directory (created if missing) and file name for `root/rel`.
fn repo_target(root: &Path, rel: &Path) -> Result<(PathBuf, String)> {
    let name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} has no file name", rel.display()))?;
    let dir = ensure_dir(root, rel.parent().unwrap_or(Path::new("")))?;
    Ok((dir, name.into()))
}

enum Physical {
    /// The path enters `root`; the remainder relative to it, with the
    /// unresolved tail re-applied so `write_repo_file` checks it.
    Inside(PathBuf),
    Outside(PathBuf),
}

/// Physically resolve an absolute parent path component-by-component so
/// `symlink/..` resolves to the parent of the symlink target (matching OS path
/// semantics) rather than collapsing `..` lexically. Every existing prefix is
/// canonicalized as soon as it is reached, so a missing tail is re-applied
/// under the real target of any symlinked ancestor; once the resolved prefix
/// is inside `canon_root`, the rest is handed back for in-repo checks.
fn resolve_physical(path: &Path, canon_root: &Path) -> Result<Physical> {
    let comps: Vec<_> = path.components().collect();
    let mut cur = PathBuf::new();
    for (i, comp) in comps.iter().enumerate() {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::ParentDir => {
                cur.pop();
            }
            other => {
                cur.push(other.as_os_str());
                if cur.exists() {
                    cur = cur
                        .canonicalize()
                        .with_context(|| format!("resolve {}", cur.display()))?;
                } else if std::fs::symlink_metadata(&cur).is_ok() {
                    bail!("refusing dangling symlink {}", cur.display());
                }
            }
        }
        if let Ok(rel) = cur.strip_prefix(canon_root) {
            let mut rel = rel.to_path_buf();
            for c in &comps[i + 1..] {
                rel.push(c.as_os_str());
            }
            return Ok(Physical::Inside(rel));
        }
    }
    Ok(Physical::Outside(cur))
}

/// Write a caller-chosen output path (`--out`). Relative paths, and
/// absolute paths inside `root`, get the same symlink checks as state
/// files; other absolute paths are the operator's explicit choice, but the
/// final component must still not be a symlink.
pub fn write_output(root: &Path, out: &Path, bytes: &[u8]) -> Result<()> {
    let (dir, name) = output_target(root, out)?;
    write_atomic_in(&dir, &name, bytes)
}

/// Fail now if `write_output` would refuse `out` or could not create a file
/// beside it, so a paid review never ends without its report.
pub fn check_output(root: &Path, out: &Path) -> Result<()> {
    let (dir, name) = output_target(root, out)?;
    check_regular_target(&dir.join(&name))?;
    let probe = format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple());
    create_private(&dir, &probe).with_context(|| format!("create a file in {}", dir.display()))?;
    std::fs::remove_file(dir.join(probe))?;
    Ok(())
}

fn output_target(root: &Path, out: &Path) -> Result<(PathBuf, String)> {
    if out.is_absolute() {
        let name = out
            .file_name()
            .and_then(|n| n.to_str())
            .context("output path has no file name")?;
        let raw_parent = out.parent().context("output path has no parent")?;
        let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        // Check both raw path (catching in-repo traversal/symlinks) and physically
        // resolved parent (catching external symlinks that enter `root` via `..`).
        for r in [root, canon_root.as_path()] {
            if let Ok(rel) = out.strip_prefix(r) {
                return repo_target(r, rel);
            }
        }
        let resolved_parent = match resolve_physical(raw_parent, &canon_root)? {
            Physical::Inside(rel) => return repo_target(&canon_root, &rel.join(name)),
            Physical::Outside(p) => p,
        };
        std::fs::create_dir_all(&resolved_parent)
            .with_context(|| format!("create {}", resolved_parent.display()))?;
        return Ok((resolved_parent, name.into()));
    }
    repo_target(root, out)
}

#[cfg(all(test, unix))]
/// Writes an executable test script from a child process. If the test process wrote
/// it, a process started by another test at that moment could inherit the open file,
/// and running the script would then fail with "Text file busy".
pub(crate) fn write_script(path: &std::path::Path, body: impl AsRef<[u8]>) {
    use std::io::Write;
    let mut child = std::process::Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_ref())
        .unwrap();
    assert!(child.wait().unwrap().success());
}
