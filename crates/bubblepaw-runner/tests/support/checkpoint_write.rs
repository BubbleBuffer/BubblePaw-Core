//! Exercise workspace registration for host process and file tools.
use anyhow::Result;
use bubblepaw_core::{Store, ToolRegistry};
use bubblepaw_runner::tools::{ProcessTools, WorkspaceTools};
use std::sync::Arc;

/// The native pack over `store`, with processes that run for sessions
/// the store does not know; the fixtures here call `exec` with made-up owners.
pub fn native_pack(
    registry: &mut ToolRegistry,
    root: &std::path::Path,
    read_only: bool,
    store: &Store,
) -> Result<Arc<ProcessTools>> {
    registry.show_always(bubblepaw_runner::tools::ALWAYS_SHOWN_TOOLS.iter().copied());
    let workspace = WorkspaceTools::new(root)?;
    workspace.register(registry, read_only, store)?;
    let processes = Arc::new(ProcessTools::new(workspace));
    processes.register_wait(registry)?;
    if !read_only {
        processes.register_without_store(registry)?;
    }
    Ok(processes)
}
