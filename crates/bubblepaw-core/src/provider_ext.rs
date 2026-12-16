//! Tool-surface helpers over the provider extension types (docs/providers.md).
use crate::{ModelRequest, ToolRegistry, ToolRegistryResolver, ToolSurface};
use std::sync::Arc;

/// The code-mode entry point, the only tool a `Code` surface offers.
pub use crate::CODE_TOOL;

/// Apply a provider's tool surface to one prepared request. Registration and
/// direct-call validation are unaffected; only the advertised list changes.
pub fn apply_tool_surface(request: &mut ModelRequest, surface: &ToolSurface) {
    // Without `js` among the request's tools, Code falls back to Direct.
    if *surface == ToolSurface::Code && request.tools.iter().any(|tool| tool.name == CODE_TOOL) {
        request.tools.retain(|tool| tool.name == CODE_TOOL);
    }
}

/// Wrap a source resolver so each snapshot passes through `derive`. The
/// closure runs after `source()`, once per resolution.
pub fn derived_registry_resolver(
    source: ToolRegistryResolver,
    derive: impl Fn(ToolRegistry) -> ToolRegistry + Send + Sync + 'static,
) -> ToolRegistryResolver {
    Arc::new(move || derive(source()))
}
