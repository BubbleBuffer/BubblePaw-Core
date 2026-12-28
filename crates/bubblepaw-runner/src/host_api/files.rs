use super::*;
use crate::tools::{SaveFileOutcome, save_file};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

methods! {
    "files.list" => (Read, None, blocking list),
    "files.read" => (Read, None, blocking read),
    "files.save" => (Read, None, blocking save),
}

/// JSON-RPC code for a file or folder that does not exist (HTTP 404).
pub const MISSING_CODE: i32 = -32020;
/// JSON-RPC code for a folder where a file is required (HTTP 400).
pub const FOLDER_CODE: i32 = -32021;
/// JSON-RPC code for a file over the 8 MiB read limit (HTTP 413).
pub const TOO_LARGE_CODE: i32 = -32022;
/// JSON-RPC code for binary or non-UTF-8 file contents (HTTP 400).
pub const NOT_TEXT_CODE: i32 = -32023;
/// JSON-RPC code for a save based on an outdated file version (HTTP 409).
pub const CHANGED_CODE: i32 = -32024;
/// JSON-RPC code for a file the host may not read or save (HTTP 403).
pub const NO_PERMISSION_CODE: i32 = -32025;

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const LIST_LIMIT: usize = 5000;

#[derive(Serialize, Deserialize)]
pub struct ListParams {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
}
#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
}
#[derive(Serialize)]
pub struct ListResult {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub entries: Vec<Entry>,
    pub truncated: bool,
}
#[derive(Serialize, Deserialize)]
pub struct ReadParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub path: String,
}
#[derive(Serialize)]
pub struct ReadResult {
    pub path: String,
    pub text: String,
    pub size: u64,
    pub version: String,
}
#[derive(Serialize, Deserialize)]
pub struct SaveParams {
    #[serde(default)]
    pub session_id: Option<String>,
    pub path: String,
    pub text: String,
    #[serde(default)]
    pub version: Option<String>,
}
#[derive(Serialize)]
pub struct SaveResult {
    pub version: String,
}

fn project_folder(ctx: &HostCtx, session_id: &str) -> Result<PathBuf, HostError> {
    ctx.store.session(session_id)?;
    crate::worktrees::workspace(&ctx.store, session_id, &ctx.workspace).map_err(Into::into)
}

fn absolute(path: &Path) -> Result<PathBuf, HostError> {
    std::path::absolute(path).map_err(|error| {
        HostError::invalid(format!("cannot resolve path {}: {error}", path.display()))
    })
}

fn resolve_path(
    ctx: &HostCtx,
    session_id: Option<&str>,
    path: Option<&str>,
) -> Result<PathBuf, HostError> {
    let Some(path) = path else {
        if let Some(session_id) = session_id {
            return absolute(&project_folder(ctx, session_id)?);
        }
        return std::env::home_dir()
            .ok_or_else(|| HostError::internal("cannot resolve the user's home directory"));
    };
    if path.is_empty() {
        return Err(HostError::invalid("path must not be empty"));
    }
    let given = Path::new(path);
    if given.is_absolute() {
        return Ok(given.to_path_buf());
    }
    let Some(session_id) = session_id else {
        return Err(HostError::invalid(
            "a relative path requires a session_id; absolute paths need none",
        ));
    };
    Ok(absolute(&project_folder(ctx, session_id)?)?.join(given))
}

fn missing_error(path: &str) -> HostError {
    HostError::coded(MISSING_CODE, 404, format!("path does not exist: {path}"))
}
fn folder_error(path: &str) -> HostError {
    HostError::coded(FOLDER_CODE, 400, format!("path is a directory: {path}"))
}
fn too_large_error(path: &str, limit: &str) -> HostError {
    HostError::coded(
        TOO_LARGE_CODE,
        413,
        format!("file exceeds {limit} limit: {path}"),
    )
}
fn not_text_error(path: &str) -> HostError {
    HostError::coded(
        NOT_TEXT_CODE,
        400,
        format!("file is not UTF-8 text: {path}"),
    )
}
fn changed_error(path: &str) -> HostError {
    HostError::coded(
        CHANGED_CODE,
        409,
        format!("file changed since it was read; reload before saving: {path}"),
    )
}
fn no_permission_error(path: &str) -> HostError {
    HostError::coded(
        NO_PERMISSION_CODE,
        403,
        format!("permission denied: {path}"),
    )
}

fn io_error(path: &str, error: std::io::Error) -> HostError {
    match error.kind() {
        std::io::ErrorKind::NotFound => missing_error(path),
        std::io::ErrorKind::PermissionDenied => no_permission_error(path),
        _ => HostError::internal(format!("cannot access {path}: {error}")),
    }
}

fn save_error(path: &str, error: anyhow::Error) -> HostError {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::PermissionDenied {
                return no_permission_error(path);
            }
            if io.kind() == std::io::ErrorKind::NotFound {
                return missing_error(path);
            }
        }
    }
    HostError::invalid(format!("cannot save {path}: {error:#}"))
}

fn parent_of(path: &Path) -> Option<String> {
    if cfg!(windows) && is_drive_root(path) {
        return Some("/".into());
    }
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_string_lossy().into_owned())
}

#[cfg(windows)]
fn is_drive_root(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut components = path.components();
    matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    ) && matches!(components.next(), Some(Component::RootDir))
        && components.next().is_none()
}
#[cfg(not(windows))]
fn is_drive_root(_path: &Path) -> bool {
    false
}

fn is_hidden(name: &str, path: &Path, metadata: Option<&fs::Metadata>) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if let Some(metadata) = metadata {
            return metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
        }
        if let Ok(metadata) = fs::metadata(path) {
            return metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
        }
    }
    #[cfg(not(windows))]
    let _ = (path, metadata);
    false
}

#[cfg(windows)]
fn list_drives() -> ListResult {
    let mut entries = Vec::new();
    for letter in b'A'..=b'Z' {
        let name = format!("{}:\\", letter as char);
        if fs::metadata(&name).is_ok_and(|metadata| metadata.is_dir()) {
            entries.push(Entry {
                name,
                kind: "dir",
                size: None,
                hidden: None,
            });
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    ListResult {
        path: "/".into(),
        parent: None,
        entries,
        truncated: false,
    }
}

pub fn list(ctx: &HostCtx, input: ListParams) -> Result<ListResult, HostError> {
    #[cfg(windows)]
    if input.path.as_deref() == Some("/") {
        return Ok(list_drives());
    }
    let label = input.path.as_deref().unwrap_or("<default>");
    let resolved = resolve_path(ctx, input.session_id.as_deref(), input.path.as_deref())?;
    let metadata = fs::metadata(&resolved).map_err(|error| io_error(label, error))?;
    if !metadata.is_dir() {
        return Err(HostError::invalid(format!(
            "path is not a directory: {label}"
        )));
    }
    let folder = fs::canonicalize(&resolved).map_err(|error| io_error(label, error))?;
    let shown = crate::plain_path::plain_path(&folder);
    let parent = parent_of(Path::new(&shown));
    let mut entries = Vec::new();
    for entry in fs::read_dir(&folder).map_err(|error| io_error(label, error))? {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let link_metadata = fs::symlink_metadata(&entry_path).ok();
        let hidden = is_hidden(&name, &entry_path, link_metadata.as_ref());
        let (kind, size) = match fs::metadata(&entry_path) {
            Ok(metadata) if metadata.is_dir() => ("dir", None),
            Ok(metadata) => ("file", Some(metadata.len())),
            Err(_) => ("file", None),
        };
        entries.push(Entry {
            name,
            kind,
            size,
            hidden: hidden.then_some(true),
        });
    }
    entries.sort_by(|left, right| {
        (left.kind != "dir")
            .cmp(&(right.kind != "dir"))
            .then_with(|| left.name.cmp(&right.name))
    });
    let truncated = entries.len() > LIST_LIMIT;
    entries.truncate(LIST_LIMIT);
    Ok(ListResult {
        path: shown,
        parent,
        entries,
        truncated,
    })
}

pub fn read(ctx: &HostCtx, input: ReadParams) -> Result<ReadResult, HostError> {
    let label = input.path.as_str();
    let resolved = resolve_path(ctx, input.session_id.as_deref(), Some(label))?;
    let metadata = fs::metadata(&resolved).map_err(|error| io_error(label, error))?;
    if metadata.is_dir() {
        return Err(folder_error(label));
    }
    if !metadata.is_file() {
        return Err(HostError::invalid(format!(
            "path is not a regular file: {label}"
        )));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(too_large_error(label, "8 MiB"));
    }
    let file = fs::File::open(&resolved).map_err(|error| io_error(label, error))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(label, error))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large_error(label, "8 MiB"));
    }
    let text = String::from_utf8(bytes).map_err(|_| not_text_error(label))?;
    let version = bubblepaw_core::fingerprint(text.as_bytes());
    let canonical = fs::canonicalize(&resolved).map_err(|error| io_error(label, error))?;
    Ok(ReadResult {
        path: crate::plain_path::plain_path(&canonical),
        size: text.len() as u64,
        text,
        version,
    })
}

pub fn save(ctx: &HostCtx, input: SaveParams) -> Result<SaveResult, HostError> {
    let label = input.path.as_str();
    let resolved = resolve_path(ctx, input.session_id.as_deref(), Some(label))?;
    match save_file(&resolved, &input.text, input.version.as_deref())
        .map_err(|error| save_error(label, error))?
    {
        SaveFileOutcome::Saved(version) => Ok(SaveResult { version }),
        SaveFileOutcome::Changed => Err(changed_error(label)),
        SaveFileOutcome::Folder => Err(folder_error(label)),
        SaveFileOutcome::TooLarge => Err(too_large_error(label, "32 MiB")),
    }
}
