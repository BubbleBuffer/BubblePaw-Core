use anyhow::{Result, anyhow, bail, ensure};
use std::{
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};

/// Plain view of a path. Windows verbatim prefixes are dropped, since git
/// does not accept them.
pub(super) fn plain(path: &Path) -> PathBuf {
    if !cfg!(windows) {
        return path.to_path_buf();
    }
    let text = path.to_string_lossy();
    match (text.strip_prefix(r"\\?\UNC\"), text.strip_prefix(r"\\?\")) {
        (Some(unc), _) => PathBuf::from(format!(r"\\{unc}")),
        (None, Some(local)) => PathBuf::from(local),
        (None, None) => path.to_path_buf(),
    }
}

pub(super) fn canonical(path: &Path) -> Result<PathBuf> {
    Ok(plain(&path.canonicalize()?))
}

pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    matches!((canonical(left), canonical(right)), (Ok(left), Ok(right)) if left == right)
}

pub(super) struct Listed {
    pub(super) path: PathBuf,
    pub(super) branch: Option<String>,
}

pub(super) fn listed_worktrees(parent: &Path) -> Result<Vec<Listed>> {
    let text = git(parent, &["worktree", "list", "--porcelain"])?;
    let mut listed: Vec<Listed> = Vec::new();
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            listed.push(Listed {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let (Some(branch), Some(last)) = (line.strip_prefix("branch "), listed.last_mut())
        {
            last.branch = Some(branch.to_owned());
        }
    }
    Ok(listed)
}

pub(super) fn utf8(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| anyhow!("path {} is not valid UTF-8", path.display()))
}

/// The longest a single git command may run (a worktree add on a large repo is
/// the slow case) before its process tree is killed.
const GIT_LIMIT: Duration = Duration::from_secs(120);

fn run(dir: &Path, args: &[&str]) -> Result<Output> {
    crate::process_output::git_output("git", dir, args, GIT_LIMIT)
}

/// Runs git and returns stdout; a nonzero exit is an error that carries stderr.
pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = run(dir, args)?;
    ensure!(
        output.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// For probes where exit 0 means yes and exit 1 means no, as with
/// `rev-parse --verify --quiet` and `merge-base --is-ancestor`.
pub(super) fn git_test(dir: &Path, args: &[&str]) -> Result<bool> {
    let output = run(dir, args)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}
