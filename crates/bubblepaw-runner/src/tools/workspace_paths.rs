use super::*;
use std::path::Component;

/// Strict workspace path refusal for the host file methods: either the syntax
/// is outside the workspace or the existing path cannot be resolved.
#[derive(Debug)]
pub(crate) enum WorkspacePathError {
    Missing(String),
    Invalid(String),
}
impl std::fmt::Display for WorkspacePathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(message) | Self::Invalid(message) => f.write_str(message),
        }
    }
}
impl std::error::Error for WorkspacePathError {}

/// Reject paths that are not plain workspace-relative: empty, NUL, absolute,
/// prefixed, or containing `..`.
pub(crate) fn validate_relative(relative: &str) -> Result<()> {
    ensure!(!relative.is_empty(), "path must not be empty");
    ensure!(!relative.contains('\0'), "path must not contain NUL");
    let path = Path::new(relative);
    ensure!(
        !path.is_absolute(),
        "path must be relative to the workspace root"
    );
    ensure!(
        !path.components().any(|component| matches!(
            component,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )),
        "path escapes workspace root"
    );
    Ok(())
}

impl WorkspaceTools {
    fn canonical_existing(
        &self,
        relative: &str,
        missing: &str,
    ) -> std::result::Result<PathBuf, WorkspacePathError> {
        fs::canonicalize(self.root.join(relative)).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                WorkspacePathError::Missing(format!("{missing}: {relative}"))
            } else {
                WorkspacePathError::Invalid(error.to_string())
            }
        })
    }
    fn inside_root(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }
    fn confined_existing(
        &self,
        relative: &str,
        missing: &str,
    ) -> std::result::Result<PathBuf, WorkspacePathError> {
        let resolved = self.canonical_existing(relative, missing)?;
        if !self.inside_root(&resolved) {
            return Err(WorkspacePathError::Invalid(format!(
                "path escapes workspace root: {relative}"
            )));
        }
        Ok(resolved)
    }
    pub(crate) fn readable(
        &self,
        relative: &str,
        session: &str,
        data_dir: Option<&Path>,
    ) -> Result<(PathBuf, bool)> {
        let path = self
            .canonical_existing(relative, "read path does not exist")
            .map_err(anyhow::Error::from)?;
        let data_dir = self
            .spill_data_dir
            .as_deref()
            .or(data_dir)
            .unwrap_or(&self.root);
        let spill_root = data_dir.join("spill");
        if path.starts_with(&spill_root) || Path::new(relative).starts_with(&spill_root) {
            let spills = crate::spill::SpillStore::new(data_dir)?;
            return Ok((spills.readable(session, &self.root.join(relative))?, true));
        }
        if self.inside_root(&path) {
            return Ok((path, false));
        }
        let roots = self
            .skill_read_roots
            .read()
            .map_err(|_| anyhow!("skill read roots poisoned"))?;
        ensure!(
            roots
                .get(session)
                .is_some_and(|roots| roots.iter().any(|root| path.starts_with(root))),
            "path escapes workspace and this session's read grants"
        );
        Ok((path, false))
    }
    pub(crate) fn existing(&self, relative: &str) -> Result<PathBuf> {
        self.confined_existing(relative, "workspace path does not exist")
            .map_err(anyhow::Error::from)
    }
    /// Strict relative confinement without spill, skill-root or scratchpad
    /// exceptions.
    pub(crate) fn relative_existing(
        &self,
        relative: &str,
    ) -> std::result::Result<PathBuf, WorkspacePathError> {
        validate_relative(relative)
            .map_err(|error| WorkspacePathError::Invalid(error.to_string()))?;
        self.confined_existing(relative, "workspace path does not exist")
    }
    fn confined_destination(&self, relative: &str) -> Result<PathBuf> {
        let path = self.root.join(relative);
        let mut ancestor = path
            .parent()
            .ok_or_else(|| anyhow!("path needs a parent"))?;
        let mut missing = Vec::new();
        while !ancestor.exists() {
            ensure!(
                fs::symlink_metadata(ancestor).is_err(),
                "destination parent is inaccessible or a dangling symlink"
            );
            missing.push(
                ancestor
                    .file_name()
                    .ok_or_else(|| anyhow!("invalid destination parent"))?
                    .to_owned(),
            );
            ancestor = ancestor
                .parent()
                .ok_or_else(|| anyhow!("path needs an existing ancestor"))?;
        }
        let mut parent = fs::canonicalize(ancestor)?;
        ensure!(
            parent.starts_with(&self.root) && parent.is_dir(),
            "path escapes workspace root {}; use a path relative to it",
            crate::plain_path::plain_path(&self.root)
        );
        for component in missing.into_iter().rev() {
            parent.push(component);
        }
        let destination = parent.join(
            path.file_name()
                .ok_or_else(|| anyhow!("path needs a filename"))?,
        );
        ensure!(
            !fs::symlink_metadata(&destination).is_ok_and(|m| m.file_type().is_symlink()),
            "refusing to replace a symlink"
        );
        if destination.exists() {
            self.existing(relative)
        } else {
            Ok(destination)
        }
    }
    pub(super) fn destination(&self, relative: &str) -> Result<PathBuf> {
        let path = self.root.join(relative);
        if let Some(scratch) = &self.scratch_boundary {
            scratch
                .resolve(&path, true)?
                .ok_or_else(|| anyhow!("path escapes scratchpad"))?;
        }
        self.confined_destination(relative)
    }
    /// Strict relative destination resolution without scratchpad exceptions.
    pub(crate) fn relative_destination(&self, relative: &str) -> Result<PathBuf> {
        validate_relative(relative)?;
        self.confined_destination(relative)
    }
}
