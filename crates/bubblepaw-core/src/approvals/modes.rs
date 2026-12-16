use crate::{ToolCall, ToolContext};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

#[path = "prompt.rs"]
mod prompt;
pub use prompt::DEFAULT_AUTO_PROMPT;

pub use bubblepaw_ai::Approval;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Ask,
    Auto,
    Allow,
    Deny,
}

/// A host-resolved approver model or role. Registry routing stays outside the
/// core. The gate sends the rendered `prompt` once; a yes answer approves.
#[derive(Clone)]
pub struct AutoApprovalConfig {
    pub provider: Arc<dyn crate::DecisionProvider>,
    pub model: String,
    /// Template with `{user_request}`, `{tool}`, `{description}`, `{arguments}`
    /// and `{working_directory}`; see [`crate::DEFAULT_AUTO_PROMPT`].
    pub prompt: String,
    pub working_directory: String,
    /// Resolve host model settings once at each automatic approval request.
    pub resolve: Option<Arc<dyn Fn() -> AutoApprovalConfig + Send + Sync>>,
}

#[derive(Clone)]
pub(crate) struct AutoApprovalContext {
    pub config: AutoApprovalConfig,
    pub user_request: String,
}

pub(super) const AUTO_ARGUMENT_BYTES: usize = 4096;
const AUTO_QUESTION: &str = "approve";

pub(super) fn bounded_arguments(arguments: &Value) -> String {
    let mut text = arguments.to_string();
    if text.len() > AUTO_ARGUMENT_BYTES {
        let mut end = AUTO_ARGUMENT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[arguments truncated]");
    }
    text
}

/// Runs `auto_reason` for the gate. An error is logged and falls through to a
/// person's `ask`, so a missing or failing approver stays visible.
pub(super) async fn auto_reason_logged(
    store: &crate::Store,
    auto: &AutoApprovalContext,
    context: &ToolContext,
    call: &ToolCall,
    definition: &crate::ToolDefinition,
) -> Option<String> {
    match auto_reason(store, auto, context, call, definition).await {
        Ok(reason) => reason,
        Err(error) => {
            tracing::warn!("automatic approval failed; asking the person instead: {error:#}");
            None
        }
    }
}

pub(super) async fn auto_reason(
    store: &crate::Store,
    auto: &AutoApprovalContext,
    context: &ToolContext,
    call: &ToolCall,
    definition: &crate::ToolDefinition,
) -> Result<Option<String>> {
    let resolved = auto.config.resolve.as_ref().map(|resolve| resolve());
    let config = resolved.as_ref().unwrap_or(&auto.config);
    let arguments = bounded_arguments(&call.arguments);
    let description = prompt::short_description(&definition.description);
    let input = prompt::render(
        &config.prompt,
        &prompt::PromptFields {
            user_request: &auto.user_request,
            tool: &call.name,
            description: &description,
            arguments: &arguments,
            working_directory: &config.working_directory,
        },
    );
    let request = crate::DecisionRequest {
        model: config.model.clone(),
        input,
        questions: vec![crate::Question {
            name: AUTO_QUESTION.into(),
            instructions: "Yes if the answer to the question in the input is yes.".into(),
            kind: crate::QuestionKind::Predicate,
        }],
        session_id: Some(context.session_id.clone()),
        ..Default::default()
    };
    let (provider, model) = config
        .model
        .split_once('/')
        .unwrap_or(("unknown", &config.model));
    let mut fallback = crate::RequestUsage::new(provider, model);
    fallback.session_id.clone_from(&context.session_id);
    fallback.run_id = Some(context.run_id.clone());
    fallback.kind = crate::RequestKind::Decider;
    let (response, mut records) = crate::capture_request_usage_with_store(
        store, &context.session_id, Some(&context.run_id), crate::RequestKind::Decider,
        async { tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => Err(anyhow::anyhow!("Cancelled during automatic approval")),
            response = config.provider.decide(request, context.cancellation.clone()) => response,
        } },
    ).await;
    if records.is_empty() {
        match &response {
            Ok(response) => {
                fallback.usage = response.usage.clone().into();
                if !response.model.is_empty() {
                    if let Some((provider, model)) = response.model.split_once('/') {
                        fallback.provider = provider.to_owned();
                        fallback.model = model.to_owned();
                    } else {
                        fallback.model.clone_from(&response.model);
                    }
                }
            }
            Err(error) => {
                fallback.failed = true;
                fallback.usage = crate::ProviderError::of(error)
                    .and_then(|error| error.usage.clone())
                    .unwrap_or_default();
            }
        }
        records.push(fallback);
    }
    // Both the approved and pending paths immediately insert the gate record.
    // Stage usage for that existing canonical transaction, including failures.
    for record in records {
        store.queue_request_usage(record)?;
    }
    let response = response?;
    if context.cancellation.is_cancelled() {
        return Ok(None);
    }
    let probability = response.answers.iter().find_map(|answer| {
        if answer.name == AUTO_QUESTION
            && let crate::AnswerKind::Predicate { probability } = answer.kind
        {
            Some(probability)
        } else {
            None
        }
    });
    // One answer decides: yes (p > 0.5) approves, anything else asks a person.
    Ok(probability
        .filter(|p| p.is_finite() && *p > 0.5 && *p <= 1.0)
        .map(|p| format!("auto {} p={p}", response.model)))
}

/// Approval modes and exact-name deny rules. Denies precede every allowance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ApprovalPolicy {
    pub confirm: ApprovalMode,
    pub tools: BTreeMap<String, ApprovalMode>,
    /// Exact tool names denied before any mode or session allowance.
    pub deny: Vec<String>,
    pub timeout_secs: Option<u64>,
    /// The fixed exec blocklist (blocklist.rs), checked before everything else.
    pub hardline: bool,
}
impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            confirm: ApprovalMode::Ask,
            tools: BTreeMap::new(),
            deny: Vec::new(),
            timeout_secs: None,
            hardline: true,
        }
    }
}
impl ApprovalPolicy {
    /// Deny rules first, then the mode before session allowances are consulted.
    pub fn mode(&self, tool: &str, declared: Approval) -> ApprovalMode {
        if self.tools.get(tool).is_none() && self.denied_rule(tool).is_some() {
            return ApprovalMode::Deny;
        }
        match (self.tools.get(tool), declared) {
            (Some(mode), _) => *mode,
            (None, Approval::Confirm) => self.confirm,
            (None, Approval::None) => ApprovalMode::Allow,
        }
    }
}

/// The policy a call context carries, and the resolver its dispatcher was given.
/// Both ride in the context's extensions; the dispatcher knows only an opaque hook.
struct InheritedResolver(Option<crate::ApprovalResolver>);

impl ApprovalPolicy {
    /// The effective policy of a call context. An unset slot reads as the default
    /// policy, the strictest one the run could have, never a more permissive one.
    pub fn of(context: &ToolContext) -> &ApprovalPolicy {
        static DEFAULT: std::sync::LazyLock<ApprovalPolicy> =
            std::sync::LazyLock::new(ApprovalPolicy::default);
        context
            .extensions
            .get::<ApprovalPolicy>()
            .unwrap_or(&DEFAULT)
    }
    /// Typed extensions that carry this policy, for building a `ToolContext`.
    pub fn into_extensions(self) -> crate::Extensions {
        let mut extensions = crate::Extensions::default();
        extensions.insert(self);
        extensions
    }
    /// Change the effective policy of `context` in place.
    pub fn edit(context: &mut ToolContext, change: impl FnOnce(&mut ApprovalPolicy)) {
        let mut policy = Self::of(context).clone();
        change(&mut policy);
        policy.set_in(context);
    }
    /// Make this the effective policy of `context`.
    pub fn set_in(self, context: &mut ToolContext) {
        context.extensions.insert(self);
    }
    /// Record the resolver the context's run was configured with, or none.
    pub(crate) fn set_resolver_in(
        context: &mut ToolContext,
        resolver: Option<crate::ApprovalResolver>,
    ) {
        context.extensions.insert(InheritedResolver(resolver));
    }
    /// The hook a dispatcher runs over each call context: it sets the run's
    /// policy (the resolver's answer for the context's session, else `baseline`)
    /// and records the resolver for nested sessions to inherit.
    pub(crate) fn context_setup(
        baseline: ApprovalPolicy,
        resolver: Option<crate::ApprovalResolver>,
    ) -> crate::dispatch::ContextSetup {
        Arc::new(move |context: &mut ToolContext| {
            resolver
                .as_ref()
                .map(|resolve| resolve(&context.session_id))
                .unwrap_or_else(|| baseline.clone())
                .set_in(context);
            Self::set_resolver_in(context, resolver.clone());
        })
    }
    /// Inherit this call's scope for a nested session: the run's resolver, asked
    /// for the context's session, else the context's policy pinned now.
    pub fn resolver_of(context: &ToolContext) -> crate::ApprovalResolver {
        let resolve = context
            .extensions
            .get::<InheritedResolver>()
            .and_then(|slot| slot.0.clone());
        let policy = Self::of(context).clone();
        let session_id = context.session_id.clone();
        Arc::new(move |_| {
            resolve
                .as_ref()
                .map(|resolve| resolve(&session_id))
                .unwrap_or_else(|| policy.clone())
        })
    }
}
