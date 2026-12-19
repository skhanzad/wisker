//! Git working-tree checkpoints: `git stash create` snapshots tracked changes without
//! touching the working tree or the stash list; a ref under `refs/wisker/` keeps the
//! snapshot alive. Restoring takes a safety checkpoint first, so restores are undoable.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::{Command, Stdio};

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Snapshot the working tree. Returns the commit sha (HEAD when the tree is clean), or
/// `None` for a repository without commits.
pub fn create(root: &Path, label: &str) -> Result<Option<String>> {
    let sha = match git(root, &["stash", "create", &format!("wisker checkpoint: {label}")]) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => match git(root, &["rev-parse", "--verify", "-q", "HEAD"]) {
            Ok(h) if !h.is_empty() => h,
            _ => return Ok(None),
        },
        Err(_) => return Ok(None),
    };
    git(root, &["update-ref", &format!("refs/wisker/checkpoints/{sha}"), &sha])?;
    Ok(Some(sha))
}

/// Restore tracked files (index and working tree) to a checkpoint. Returns the sha of
/// the safety checkpoint taken just before, if any.
pub fn restore(root: &Path, sha: &str) -> Result<Option<String>> {
    git(root, &["cat-file", "-e", &format!("{sha}^{{commit}}")]).with_context(|| format!("checkpoint {sha} no longer exists"))?;
    let safety = create(root, &format!("before restoring {}", &sha[..sha.len().min(12)]))?;
    git(root, &["restore", &format!("--source={sha}"), "--staged", "--worktree", "--", ":/"])?;
    Ok(safety)
}
