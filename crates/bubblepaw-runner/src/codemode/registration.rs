use super::CodeMode;
use super::js_reference;
use super::output::{DEFAULT_OUTPUT_TOKENS, output_tokens};
use anyhow::{Result, bail};
use async_trait::async_trait;
use bubblepaw_core::{
    CODE_TOOL, Tool, ToolContext, ToolDefinition, ToolDispatcher, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

pub(super) struct JsTool {
    pub(super) mode: Arc<CodeMode>,
}

#[async_trait]
impl Tool for JsTool {
    fn interrupt_wait(&self, session: &str) -> usize {
        self.mode.background_waits(session)
    }

    fn cancel_session(&self, session: &str) -> usize {
        self.mode.cancel_session(session)
    }

    fn definition(&self) -> ToolDefinition {
        self.definition_in(&ToolRegistry::new())
    }

    /// Generated per request from the registry's current capabilities, so
    /// tools registered after `js` appear and restrictions are respected.
    fn definition_in(&self, registry: &ToolRegistry) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: CODE_TOOL.into(),
            description: js_reference(registry),
            read_only: true,
            input_schema: json!({
                "type": "object",
                "properties": {
                    "environment": {"type": "string"},
                    "code": {"type": "string"},
                    "maxOutputTokens": {"type": "integer", "minimum": 256}
                },
                "required": ["code"],
                "additionalProperties": false
            }),
        }
    }

    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        bail!("{CODE_TOOL} requires the host tool dispatcher")
    }

    async fn invoke_with_dispatcher(
        &self,
        context: ToolContext,
        input: Value,
        dispatcher: ToolDispatcher,
    ) -> Result<ToolResult> {
        let tokens = output_tokens(&input).unwrap_or(DEFAULT_OUTPUT_TOKENS);
        let session = context.session_id.clone();
        let images = Arc::new(Mutex::new(crate::images::ImageBatch::default()));
        let mut result = match self
            .mode
            .execute(context, dispatcher, input, images.clone())
            .await
        {
            Ok(content) => ToolResult::text(self.mode.output_budget.limit(
                &session,
                &content,
                &[],
                tokens,
            )),
            Err(error) => {
                let error = error.to_string();
                let (content, notices) =
                    if let Some((content, notices)) = error.rsplit_once("\n[---]\n") {
                        (
                            content,
                            notices.lines().map(str::to_owned).collect::<Vec<_>>(),
                        )
                    } else {
                        (error.as_str(), Vec::new())
                    };
                ToolResult::error(
                    self.mode
                        .output_budget
                        .limit(&session, content, &notices, tokens),
                )
            }
        };
        result.content = images.lock().unwrap().blocks(result.owned_text());
        Ok(result)
    }
}
