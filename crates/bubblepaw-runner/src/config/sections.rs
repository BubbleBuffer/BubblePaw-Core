//! Settings sections: one struct per config section, with its key schema, defaults and validation.
use super::*;

config_section! {
    /// Maximum automatic wait for a provider account's quota reset.
    #[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
    #[serde(default)]
    pub struct QuotaSettings {
        /// Zero declines automatic waiting. It does not disable quota checks.
        pub max_wait_seconds: u64 => RESTART,
    }
}
impl Default for QuotaSettings {
    fn default() -> Self {
        Self {
            max_wait_seconds: 21600,
        }
    }
}

config_section! {
    /// Host limits for child sessions. `max_depth` defaults to 3 and zero disables
    /// new children; the other caps are unlimited when unset and reject zero.
    #[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
    #[serde(default)]
    pub struct Agents {
        pub max_depth: Option<usize> => LIVE,
        pub max_active_per_parent: Option<usize> => LIVE,
        pub max_active_total: Option<usize> => LIVE,
        pub max_retained: Option<usize> => LIVE,
        /// Running-child inactivity interval. Zero disables host reminders.
        pub stale_reminder_secs: u64 => LIVE,
        /// Idle completion delivery; busy request notices remain available when off.
        pub auto_wake: bool => LIVE,
        pub wake_debounce_ms: u64 => LIVE,
        /// Failed/cancelled/timed-out internal-worker chat retention.
        pub worker_retention_days: u32 => LIVE,
        /// Preserve every worker transcript, including acknowledged successes.
        pub worker_keep_all: bool => LIVE,
    }
}
impl Default for Agents {
    fn default() -> Self {
        Self {
            max_depth: Some(3),
            max_active_per_parent: None,
            max_active_total: None,
            max_retained: None,
            stale_reminder_secs: 7200,
            auto_wake: true,
            wake_debounce_ms: 1500,
            worker_retention_days: 7,
            worker_keep_all: false,
        }
    }
}
impl Agents {
    pub(super) fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("max_active_per_parent", self.max_active_per_parent),
            ("max_active_total", self.max_active_total),
            ("max_retained", self.max_retained),
        ] {
            if let Some(value) = value {
                ensure!(value > 0, "agents.{name} must be positive");
            }
        }
        Ok(())
    }
}
config_section! {
    /// An empty path selects the workspace-scoped default; file paths resolve at their layer.
    #[derive(Clone, Debug, Deserialize)]
    pub struct StorageSettings {
        pub data_dir: PathBuf => RESTART,
        pub finished_event_retention_hours: u32 => RESTART,
        pub telemetry_retention_days: u32 => RESTART,
        pub archive_after_days: u32 => RESTART,
        /// None keeps archived chats forever. Applied only when the host starts.
        pub archived_retention_days: Option<u32> => RESTART,
        pub cold_tail_messages: u32 => RESTART,
        pub cold_min_messages: u32 => RESTART,
        pub cold_min_bytes: u64 => RESTART,
        pub cold_row_min_bytes: u32 => RESTART,
    }
}
config_section! {
    /// Command execution limits; see docs/exec.md. An unset cap means no limit.
    #[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
    #[serde(default)]
    pub struct ExecConfig {
        /// Sync `exec` calls move to background after this many seconds; 0 backgrounds at once.
        pub sync_timeout_secs: u64 => LIVE,
        pub max_jobs_per_session: Option<usize> => LIVE,
        pub max_jobs: Option<usize> => LIVE,
        /// Per-job output spool cap in bytes.
        pub max_output_bytes: usize => LIVE,
        /// `auto` (Git Bash on Windows when installed, else cmd.exe; sh elsewhere), `bash`, `cmd` or a path to the shell. User config, env and CLI only.
        pub shell: String => RESTART,
    }
}
impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            sync_timeout_secs: 300,
            max_jobs_per_session: None,
            max_jobs: None,
            max_output_bytes: 8 * 1024 * 1024,
            shell: "auto".into(),
        }
    }
}
impl ExecConfig {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.max_output_bytes > 0,
            "exec.max_output_bytes must be positive"
        );
        ensure!(
            self.max_jobs_per_session != Some(0),
            "exec.max_jobs_per_session must be positive; leave it unset for no limit"
        );
        ensure!(
            self.max_jobs != Some(0),
            "exec.max_jobs must be positive; leave it unset for no limit"
        );
        Ok(())
    }
}
config_section! {
    /// `bubblepaw delegate` model classes. Categories, the explore share and other
    /// delegation policy are constants in the delegate module, not configuration.
    #[derive(Clone, Debug, Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct DelegateSettings {
        #[serde(default)]
        pub classes: BTreeMap<String, ModelClass> => Node::Map(&Node::Table(ModelClass::FIELDS)),
    }
}
config_section! {
    /// One model class: its default and the other candidates, each `provider/model`.
    #[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    pub struct ModelClass {
        pub default: String => RESTART,
        #[serde(default)]
        pub candidates: Vec<String> => RESTART,
    }
}
impl DelegateSettings {
    pub(super) fn validate(&self) -> Result<()> {
        for (name, class) in &self.classes {
            for model in std::iter::once(&class.default).chain(&class.candidates) {
                ensure!(
                    model
                        .split_once('/')
                        .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty()),
                    "delegate.classes.{name} models must be provider/model"
                );
            }
        }
        Ok(())
    }
}
config_section! {
    #[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
    pub struct ApprovalSettings {
        pub confirm: String => LIVE,
        #[serde(default)]
        pub tools: BTreeMap<String, String> => Node::Map(&LIVE),
        #[serde(default)]
        pub deny: Vec<String> => LIVE,
        #[serde(default)]
        pub read_only: bool => LIVE,
        /// The fixed exec blocklist (docs/approvals.md). On unless a config turns it off.
        #[serde(default = "default_hardline")]
        pub hardline: bool => LIVE,
        /// Approver prompt template; None uses `bubblepaw_core::DEFAULT_AUTO_PROMPT`.
        pub auto_prompt: Option<String> => LIVE,
    }
}
fn default_hardline() -> bool {
    true
}
config_section! {
    #[derive(Clone, Debug, Deserialize)]
    pub struct ProviderSettings {
        pub kind: Option<String> => LIVE,
        /// Stable quota identity; omission uses this provider entry's name.
        pub account: Option<String> => LIVE,
        pub base_url: Option<String> => LIVE,
        pub key_env: Option<String> => LIVE,
        pub auth_file: Option<PathBuf> => LIVE,
        /// Device ID of a saved host (a paired device) that carries this provider's
        /// traffic; unset connects directly. See `docs/remote.md`.
        pub via: Option<String> => LIVE,
        #[serde(default)]
        pub reasoning: BTreeMap<String, Value> => REASONING,
        /// Per-model settings. Model IDs may contain dots, so they are values here,
        /// not table keys.
        #[serde(default)]
        pub models: Vec<ProviderModelSettings> => LIVE,
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderModelSettings {
    pub id: String,
    /// Explicit selected-model override; HTTP transports otherwise accept images.
    #[serde(default)]
    pub image_input: Option<bool>,
    /// Chat-completions only: which stored `reasoning_content` goes back on wire.
    #[serde(default)]
    pub reasoning_replay: Option<ReasoningReplay>,
}
impl ProviderSettings {
    /// Exact model ID to an explicit chat replay policy; omissions use `tool_loop`.
    pub fn reasoning_replay(&self) -> BTreeMap<String, ReasoningReplay> {
        self.models
            .iter()
            .filter_map(|model| {
                model
                    .reasoning_replay
                    .map(|policy| (model.id.clone(), policy))
            })
            .collect()
    }
    pub fn validate(&self, name: &str) -> Result<()> {
        ensure!(valid_id(name), "Invalid provider id: providers.{name}");
        validate_account(self.account.as_deref(), &format!("providers.{name}"))?;
        let kind = self.kind.as_deref().unwrap_or("chat-completions");
        ensure!(
            !matches!(
                kind,
                "decisions" | "openai-decisions" | "openrouter-decisions" | "opencode-decisions"
            ) || name != "llm",
            "Invalid decision provider id: providers.{name}"
        );
        ensure!(
            matches!(
                kind,
                "codex"
                    | "scripted"
                    | "responses"
                    | "chat-completions"
                    | "anthropic-messages"
                    | "decisions"
                    | "openai-decisions"
                    | "openrouter-decisions"
                    | "opencode-decisions"
            ),
            "Invalid config value: providers.{name}.kind"
        );
        if let Some(base) = self
            .base_url
            .as_ref()
            .filter(|base| !base.trim().is_empty())
        {
            let parsed = reqwest::Url::parse(base)
                .map_err(|_| anyhow::anyhow!("Invalid config value: providers.{name}.base_url"))?;
            ensure!(
                matches!(parsed.scheme(), "http" | "https")
                    && parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.query().is_none()
                    && parsed.fragment().is_none(),
                "Invalid config value: providers.{name}.base_url"
            );
        }
        if let Some(key) = &self.key_env {
            ensure!(
                !key.is_empty() && !key.contains(['=', '\0']),
                "Invalid config value: providers.{name}.key_env"
            );
        }
        if let Some(effort) = self.reasoning.get("reasoning_effort") {
            ensure!(
                effort.as_str().is_some_and(|effort| {
                    serde_json::from_value::<ReasoningEffort>(serde_json::json!(effort)).is_ok()
                }),
                "Invalid config value: providers.{name}.reasoning.reasoning_effort"
            );
        }
        if let Some(thinking) = self.reasoning.get("thinking") {
            let kind = thinking
                .as_str()
                .or_else(|| thinking.get("type").and_then(Value::as_str));
            ensure!(
                matches!(kind, Some("enabled" | "adaptive")),
                "Invalid config value: providers.{name}.reasoning.thinking; thinking must remain enabled"
            );
        }
        self.validate_via(name, kind)?;
        let mut ids = BTreeSet::new();
        for model in &self.models {
            ensure!(
                !model.id.is_empty()
                    && !model
                        .id
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control())
                    && ids.insert(model.id.as_str()),
                "Invalid config value: providers.{name}.models.id must be a unique exact model ID"
            );
        }
        ensure!(
            kind == "chat-completions"
                || self.models.iter().all(|model| model
                    .reasoning_replay
                    .is_none_or(|policy| policy == ReasoningReplay::None)),
            "providers.{name}.models.reasoning_replay applies only to chat-completions; Responses and Messages replay only to their origin provider and model"
        );
        ensure!(
            kind != "anthropic-messages" || self.reasoning.is_empty(),
            "providers.{name}.reasoning is not configurable for anthropic-messages; set roles.<role>.reasoning_effort"
        );
        if !matches!(kind, "codex" | "scripted") {
            ensure!(self.base_url.is_some(), "providers.{name} needs base_url");
        }
        Ok(())
    }
}
fn all_toolset() -> String {
    "all".into()
}
fn todo_remind_missing() -> usize {
    5
}
fn todo_remind_stale() -> usize {
    10
}
config_section! {
    /// Root harness settings, resolved at host startup. None retains the runner's instructions.
    #[derive(Clone, Debug, Deserialize)]
    pub struct RootAgentSettings {
        pub system_prompt: Option<String> => RESTART,
        pub max_rounds: Option<usize> => RESTART,
        #[serde(default)]
        pub execution_mode: ExecutionMode => RESTART,
        /// The toolset of the main chat: `all`, `read-only` or a name under `[toolsets]`.
        #[serde(default = "all_toolset")]
        pub toolset: String => LIVE,
        /// The built-in tools the main chat declares up front, as toolset entries. The other
        /// ones are found with `tool_search` and run with `call_tool`. None declares them all.
        pub declared_tools: Option<Vec<String>> => LIVE,
        /// Tool calls without an open task before the main chat is reminded to use `todo`. 0 is off.
        #[serde(default = "todo_remind_missing")]
        pub todo_remind_missing: usize => RESTART,
        /// Tool calls without a `todo` call before the open tasks are shown again. 0 is off.
        #[serde(default = "todo_remind_stale")]
        pub todo_remind_stale: usize => RESTART,
    }
}
config_section! {
    #[derive(Deserialize)]
    pub struct ExtensionSettings {
        pub command: String => RESTART,
        pub account: Option<String> => RESTART,
        #[serde(default)]
        pub args: Vec<String> => RESTART,
        pub cwd: Option<PathBuf> => RESTART,
        #[serde(default)]
        pub env: BTreeMap<String, String> => Node::Map(&RESTART),
    }
}
