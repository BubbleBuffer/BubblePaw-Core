use super::*;
use crate::tools::{SaveFileOutcome, WorkspacePathError, WorkspaceTools};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

methods! {
    "workspace.list" => (Edit, None, blocking list),
    "workspace.read" => (Edit, None, blocking read),
    "workspace.save" => (Edit, None, blocking save),
}

/// JSON-RPC code for a workspace path that does not exist (HTTP 404).
pub const MISSING_CODE: i32 = -32020;
/// JSON-RPC code for a folder where a file is required (HTTP 400).
pub const FOLDER_CODE: i32 = -32021;
/// JSON-RPC code for a file over the 2 MiB workspace limit (HTTP 413).
pub const TOO_LARGE_CODE: i32 = -32022;
/// JSON-RPC code for binary or non-UTF-8 file contents (HTTP 400).
pub const NOT_TEXT_CODE: i32 = -32023;
/// JSON-RPC code for a save based on an outdated file version (HTTP 409).
pub const CHANGED_CODE: i32 = -32024;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const LIST_LIMIT: usize = 2000;
const SKIPPED: [&str; 3] = [".git", "node_modules", "target"];

#[derive(Serialize, Deserialize)]
pub struct ListParams {
    pub session_id: String,
    #[serde(default)]
    pub path: Option<String>,
}
#[derive(Serialize)]
pub struct Entry {
    pub name: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}
#[derive(Serialize)]
pub struct ListResult {
    pub path: String,
    pub entries: Vec<Entry>,
    pub truncated: bool,
}
#[derive(Serialize, Deserialize)]
pub struct ReadParams {
    pub session_id: String,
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
    pub session_id: String,
    pub path: String,
    pub text: String,
    pub version: String,
}
#[derive(Serialize)]
pub struct SaveResult {
    pub version: String,
}

fn workspace_root(ctx: &HostCtx, session_id: &str) -> Result<PathBuf, HostError> {
    ctx.ensure_session(session_id)?;
    let Some(host) = ctx.store.session_workspace(session_id)? else {
        return Err(HostError::invalid("session has no workspace"));
    };
    Ok(crate::worktrees::workspace(&ctx.store, session_id, &host)?)
}

fn path_error(error: WorkspacePathError) -> HostError {
    match error {
        WorkspacePathError::Invalid(message) => HostError::invalid(message),
        WorkspacePathError::Missing(message) => HostError::coded(MISSING_CODE, 404, message),
    }
}
fn missing_error(path: &str) -> HostError {
    HostError::coded(
        MISSING_CODE,
        404,
        format!("workspace path does not exist: {path}"),
    )
}
fn folder_error(path: &str) -> HostError {
    HostError::coded(FOLDER_CODE, 400, format!("path is a directory: {path}"))
}
fn too_large_error(path: &str) -> HostError {
    HostError::coded(
        TOO_LARGE_CODE,
        413,
        format!("file exceeds 2 MiB limit: {path}"),
    )
}
fn not_text_error(path: &str) -> HostError {
    HostError::coded(
        NOT_TEXT_CODE,
        400,
        format!("file is not UTF-8 text: {path}"),
    )
}
fn io_error(error: std::io::Error) -> HostError {
    HostError::internal(error.to_string())
}
fn display_relative(root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(root)
        .unwrap_or(path)
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if relative.is_empty() {
        ".".into()
    } else {
        relative
    }
}

pub fn list(ctx: &HostCtx, input: ListParams) -> Result<ListResult, HostError> {
    let root = workspace_root(ctx, &input.session_id)?;
    let workspace = WorkspaceTools::new(&root)?;
    let requested = input.path.as_deref().unwrap_or(".");
    let folder = workspace.relative_existing(requested).map_err(path_error)?;
    if !fs::metadata(&folder).map_err(io_error)?.is_dir() {
        return Err(HostError::invalid(format!(
            "path is not a directory: {requested}"
        )));
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&folder).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if SKIPPED.contains(&name.as_str()) {
            continue;
        }
        if file_type.is_dir() {
            entries.push(Entry {
                name,
                kind: "dir",
                size: None,
            });
        } else if file_type.is_file() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            entries.push(Entry {
                name,
                kind: "file",
                size: Some(metadata.len()),
            });
        }
    }
    entries.sort_by(|a, b| {
        (a.kind != "dir")
            .cmp(&(b.kind != "dir"))
            .then_with(|| a.name.cmp(&b.name))
    });
    let truncated = entries.len() > LIST_LIMIT;
    entries.truncate(LIST_LIMIT);
    Ok(ListResult {
        path: display_relative(&workspace.root(), &folder),
        entries,
        truncated,
    })
}

pub fn read(ctx: &HostCtx, input: ReadParams) -> Result<ReadResult, HostError> {
    let root = workspace_root(ctx, &input.session_id)?;
    let workspace = WorkspaceTools::new(&root)?;
    let path = workspace
        .relative_existing(&input.path)
        .map_err(path_error)?;
    let metadata = fs::metadata(&path).map_err(io_error)?;
    if metadata.is_dir() {
        return Err(folder_error(&input.path));
    }
    if !metadata.is_file() {
        return Err(HostError::invalid(format!(
            "path is not a regular file: {}",
            input.path
        )));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(too_large_error(&input.path));
    }
    let file = fs::File::open(&path).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large_error(&input.path));
    }
    let text = String::from_utf8(bytes).map_err(|_| not_text_error(&input.path))?;
    let version = bubblepaw_core::fingerprint(text.as_bytes());
    Ok(ReadResult {
        path: display_relative(&workspace.root(), &path),
        size: text.len() as u64,
        text,
        version,
    })
}

pub fn save(ctx: &HostCtx, input: SaveParams) -> Result<SaveResult, HostError> {
    let root = workspace_root(ctx, &input.session_id)?;
    let workspace = WorkspaceTools::new(&root)?;
    if input.text.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large_error(&input.path));
    }
    let _guard = workspace.mutation_guard()?;
    let path = workspace
        .relative_existing(&input.path)
        .map_err(path_error)?;
    let metadata = fs::metadata(&path).map_err(io_error)?;
    if metadata.is_dir() {
        return Err(folder_error(&input.path));
    }
    if !metadata.is_file() {
        return Err(HostError::invalid(format!(
            "path is not a regular file: {}",
            input.path
        )));
    }
    match workspace.save_existing_file(&input.path, input.text.as_bytes(), &input.version)? {
        SaveFileOutcome::Saved(version) => Ok(SaveResult { version }),
        SaveFileOutcome::Changed => Err(HostError::coded(
            CHANGED_CODE,
            409,
            format!(
                "file changed since it was read; reload before saving: {}",
                input.path
            ),
        )),
        SaveFileOutcome::Missing => Err(missing_error(&input.path)),
        SaveFileOutcome::Folder => Err(folder_error(&input.path)),
    }
}
