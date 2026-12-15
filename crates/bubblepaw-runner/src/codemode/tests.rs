use super::*;
use crate::{config::ExecConfig, register_native_tools_with_exec};
use async_trait::async_trait;
use bubblepaw_core::{Tool, ToolResult};

struct ReadDescription(&'static str);

#[async_trait]
impl Tool for ReadDescription {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read".into(),
            description: self.0.into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            read_only: true,
            approval: Default::default(),
        }
    }

    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        unreachable!("description fixture is never invoked")
    }
}

#[test]
fn js_help_uses_current_native_description_without_changing_it() {
    for text in [
        "Read the authoritative native fixture. Extra native details remain intact.",
        "Load the updated native fixture. Extra native details remain intact.",
    ] {
        let mut registry = ToolRegistry::new();
        registry
            .register_host(Arc::new(ReadDescription(text)))
            .unwrap();
        registry.show_always(["read"]);
        let help = js_reference(&registry);
        assert!(
            help.contains(&format!(
                "tools.read({{path}}) -> JSON: {}",
                tool_definition_summary(text)
            )),
            "{help}"
        );
        assert!(!help.contains("Extra native details"));
        let native = registry
            .with_execution_mode(bubblepaw_core::ExecutionMode::Native)
            .definitions();
        assert_eq!(
            native
                .iter()
                .find(|tool| tool.name == "read")
                .unwrap()
                .description,
            text
        );
    }
}

#[test]
fn js_reference_stays_under_3500_bytes_with_default_registry() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    register_native_tools_with_exec(
        &mut registry,
        root.path(),
        false,
        ExecConfig::default(),
        root.path().join("data"),
        &bubblepaw_core::Store::in_memory().unwrap(),
    )
    .unwrap();
    let description = js_reference(&registry);
    assert!(
        description.len() < 3500,
        "js description is {} bytes",
        description.len()
    );
    assert!(description.contains("Examples:"));
    assert!(description.contains("Limits per cell: 3 s of active JS"));
    assert!(!description.contains("apply_patch"));
}
