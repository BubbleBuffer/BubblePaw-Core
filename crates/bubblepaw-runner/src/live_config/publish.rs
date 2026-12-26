//! Rebuilds and publishes the live tool registries when config or MCP changes.
use super::*;

impl LiveConfig {
    pub(super) fn publish_tools(&self) -> Result<()> {
        let mut tools = self.base.read().unwrap().clone();
        if let Some(agents) = self.agents.lock().unwrap().upgrade() {
            // Profile availability changes the input schema as well as its
            // description. Compile validators from the new definition.
            for name in ["agent", "agent_send", "agent_status"] {
                tools.remove(name, "refreshing agent settings");
            }
            agents.register(&mut tools)?;
            tools.show_always(["agent"]);
        }
        self.mcp.register_tools(&mut tools)?;
        if self.providers.hub().approvals().read_only {
            let mut filtered = tools.read_only();
            // Read-only workspace access still permits child orchestration and
            // cancellation, as at startup. Child tool views inherit the filter.
            for name in ["agent", "agent_send", "cancel"] {
                if let Some(tool) = tools.get_host(name) {
                    filtered.register_host(tool)?;
                    if tools.is_shown_always(name) {
                        filtered.show_always([name]);
                    }
                }
            }
            tools = filtered;
        }
        let previous = self.tools.read().unwrap().clone();
        let mut removed = self.removed.lock().unwrap();
        for definition in previous.capabilities() {
            if tools.get(&definition.name).is_none() {
                removed.insert(
                    definition.name,
                    "removed by live configuration or the server's current tool list".into(),
                );
            }
        }
        removed.retain(|name, _| tools.get(name).is_none());
        for (name, reason) in removed.iter() {
            tools.remove(name, reason);
        }
        let tools = tools.with_generation(previous.generation() + 1);
        *self.main_tools.write().unwrap() =
            crate::toolsets::apply(&tools, &self.providers.hub().toolsets());
        *self.tools.write().unwrap() = tools;
        Ok(())
    }
}
