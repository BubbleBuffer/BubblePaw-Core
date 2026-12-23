//! Small interactive panels are host state, never extra prompt content.
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bubblepaw_core::{Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

pub const HOST_STATE_PREFIX: &str = "panel:";
pub const MAX_OPEN_PANELS: usize = 8;
const MAX_ID_BYTES: usize = 40;
const MAX_TITLE_CHARS: usize = 80;
const MAX_SURFACE_BYTES: usize = 48 * 1024;
const MAX_SURFACE_DEPTH: usize = 8;
const MAX_SURFACE_NODES: usize = 500;
const KNOWN_TYPES: [&str; 18] = [
    "section",
    "row",
    "card",
    "list",
    "facts",
    "text",
    "notice",
    "empty",
    "progress",
    "chart",
    "table",
    "checklist",
    "actions",
    "toggle",
    "choice",
    "field",
    "button",
    "status",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PanelInput {
    id: String,
    title: String,
    surface: Value,
}

pub(crate) fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    if !bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return false;
    }
    let mut len = 1;
    for byte in bytes {
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-') {
            return false;
        }
        len += 1;
        if len > MAX_ID_BYTES {
            return false;
        }
    }
    true
}

pub(crate) fn state_key(id: &str) -> String {
    format!("{HOST_STATE_PREFIX}{id}")
}

fn open_panel_count(store: &Store, session: &str) -> Result<usize> {
    let mut count = 0;
    for key in store.host_state_keys(session, HOST_STATE_PREFIX)? {
        if store
            .host_state(session, &key)?
            .is_some_and(|value| !value.is_null())
        {
            count += 1;
        }
    }
    Ok(count)
}

#[derive(Default)]
struct SurfaceCheck {
    nodes: usize,
    controls: BTreeSet<String>,
}

impl SurfaceCheck {
    fn add_control(&mut self, id: &str) -> Result<()> {
        ensure!(
            self.controls.insert(id.to_owned()),
            "panel control id \"{id}\" must be unique in the panel"
        );
        Ok(())
    }

    fn control_id(value: Option<&Value>) -> Result<String> {
        let Some(id) = value.and_then(Value::as_str) else {
            bail!("panel control id must be a nonempty string");
        };
        ensure!(
            !id.trim().is_empty(),
            "panel control id must be a nonempty string"
        );
        Ok(id.to_owned())
    }

    fn node(&mut self, object: &Map<String, Value>, depth: usize) -> Result<()> {
        ensure!(
            depth <= MAX_SURFACE_DEPTH,
            "panel surface exceeds the maximum node depth of {MAX_SURFACE_DEPTH}; flatten nested children"
        );
        self.nodes += 1;
        ensure!(
            self.nodes <= MAX_SURFACE_NODES,
            "panel surface has more than {MAX_SURFACE_NODES} nodes; split or shorten the panel"
        );
        let Some(kind) = object.get("type").and_then(Value::as_str) else {
            bail!(
                "each panel node needs a string \"type\"; known types: {}",
                KNOWN_TYPES.join(", ")
            );
        };
        ensure!(
            KNOWN_TYPES.contains(&kind),
            "unknown panel node type \"{kind}\"; known types: {}",
            KNOWN_TYPES.join(", ")
        );
        match kind {
            "toggle" | "choice" | "field" | "button" => {
                let id = Self::control_id(object.get("id"))?;
                self.add_control(&id)?;
            }
            "checklist" => {
                if let Some(items) = object.get("items").and_then(Value::as_array) {
                    for item in items {
                        if let Some(item) = item.as_object() {
                            let id = Self::control_id(item.get("id"))?;
                            self.add_control(&id)?;
                        }
                    }
                }
            }
            _ => {}
        }
        for value in object.values() {
            self.value(value, depth)?;
        }
        Ok(())
    }

    fn value(&mut self, value: &Value, depth: usize) -> Result<()> {
        match value {
            Value::Object(object) if object.contains_key("type") => {
                self.node(object, depth + 1)?;
            }
            Value::Object(object) => {
                for child in object.values() {
                    self.value(child, depth)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.value(item, depth)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn validate_surface(surface: &Value) -> Result<()> {
    let object = surface
        .as_object()
        .context("panel surface must be an object with v: 1 and children")?;
    ensure!(
        object.get("v") == Some(&json!(1)),
        "panel surface.v must be 1"
    );
    let children = object
        .get("children")
        .and_then(Value::as_array)
        .context("panel surface must have a children array")?;
    let encoded = serde_json::to_string(surface)?;
    ensure!(
        encoded.len() <= MAX_SURFACE_BYTES,
        "panel surface is {} bytes serialized; keep it at most 48 KiB",
        encoded.len()
    );
    let mut check = SurfaceCheck::default();
    for child in children {
        check.value(child, 0)?;
    }
    Ok(())
}

pub fn replace(store: &Store, context: &ToolContext, input: Value) -> Result<Value> {
    let input: PanelInput = serde_json::from_value(input)?;
    ensure!(
        valid_id(&input.id),
        "panel id must match [a-z0-9][a-z0-9_-]{{0,39}} (lowercase letters, digits, _ and -)"
    );
    let title_chars = input.title.chars().count();
    ensure!(
        (1..=MAX_TITLE_CHARS).contains(&title_chars),
        "panel title must be 1 to {MAX_TITLE_CHARS} characters"
    );
    let key = state_key(&input.id);
    let previous = store.host_state(&context.session_id, &key)?;
    if input.surface.is_null() {
        return store.update_host_state_snapshot(
            &context.session_id,
            &context.run_id,
            &key,
            |_| Ok(Value::Null),
        );
    }
    validate_surface(&input.surface)?;
    let previous_open = previous.filter(|value| !value.is_null());
    if previous_open.is_none() && open_panel_count(store, &context.session_id)? >= MAX_OPEN_PANELS {
        bail!(
            "a chat can have at most {MAX_OPEN_PANELS} open panels; close one with surface: null before opening another"
        );
    }
    let shown_at = previous_open
        .as_ref()
        .and_then(|value| value.get("shown_at"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let value = json!({
        "id": input.id,
        "title": input.title,
        "surface": input.surface,
        "run_id": context.run_id.clone(),
        "shown_at": shown_at,
    });
    store.update_host_state_snapshot(&context.session_id, &context.run_id, &key, |_| Ok(value))
}

pub fn register(registry: &mut ToolRegistry, store: Store) -> Result<()> {
    registry.register_host(Arc::new(PanelTool(store)))
}

struct PanelTool(Store);

#[async_trait]
impl Tool for PanelTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "panel".into(),
            description: "Show a small interactive panel in this chat from JSON, or close it with surface null. Node types and fields: section{title, action?, children}; row{label, description?, trailing?}; card{title?, detail?, children}; list{items:[{id,title,detail?,actions}], empty?}; facts{items:[{label,value,copy?}]}; text{text,tone?}; notice{tone,title,message?,action?}; empty{title,message?,action?}; progress{value?,label?}; chart{values,label?,value?,style?}; table{columns:[{label,align?}],rows}; checklist{items:[{id,label,detail?,checked?}]}; actions{children}; toggle{id,value,label?,enabled?}; choice{id,value?,options:[{value,label}],style?,enabled?}; field{id,value,placeholder?,save?,enabled?}; button{id,label,value?,kind?,enabled?,confirm?}; status{text,tone}. Control ids must be nonempty and unique; at most 8 open panels, 48 KiB, depth 8 and 500 nodes. Example: {\"v\":1,\"children\":[{\"type\":\"toggle\",\"id\":\"sync\",\"label\":\"Sync\",\"value\":true},{\"type\":\"actions\",\"children\":[{\"type\":\"button\",\"id\":\"apply\",\"label\":\"Apply\"}]}]}. A button press returns to you as a message with the current values.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "pattern": "^[a-z0-9][a-z0-9_-]{0,39}$"},
                    "title": {"type": "string", "minLength": 1, "maxLength": MAX_TITLE_CHARS},
                    "surface": {"anyOf": [{"type": "object"}, {"type": "null"}]}
                },
                "required": ["id", "title", "surface"],
                "additionalProperties": false
            }),
            // Session-local presentation has no external effect to replay and
            // stays available in read-only workspace profiles.
            read_only: true,
            approval: Default::default(),
        }
    }

    async fn invoke(&self, context: ToolContext, input: Value) -> Result<ToolResult> {
        if context.cancellation.is_cancelled() {
            return Ok(ToolResult::error("Execution cancelled"));
        }
        Ok(match replace(&self.0, &context, input) {
            Ok(value) => ToolResult::text(value.to_string()),
            Err(error) => ToolResult::error(error.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bubblepaw_core::CancellationToken;

    fn ctx(session: &str, run: &str) -> ToolContext {
        ToolContext {
            session_id: session.into(),
            run_id: run.into(),
            invocation_id: "panel-test".into(),
            cancellation: CancellationToken::new(),
            extensions: Default::default(),
        }
    }

    fn surface(children: Value) -> Value {
        json!({"v": 1, "children": children})
    }

    #[test]
    fn panel_refuses_invalid_inputs_with_clear_errors() -> Result<()> {
        let store = Store::in_memory()?;
        let sid = store.create_session("panel")?.id;
        let c = ctx(&sid, "run-1");
        let base = surface(json!([{"type": "text", "text": "Hi"}]));
        let mut deep = json!({"type": "text", "text": "x"});
        for _ in 0..8 {
            deep = json!({"type": "section", "title": "s", "children": [deep]});
        }
        let cases = [
            (
                "bad id",
                json!({"id": "Bad", "title": "T", "surface": base}),
                "id must match",
            ),
            (
                "long id",
                json!({"id": "a".repeat(41), "title": "T", "surface": base}),
                "id must match",
            ),
            (
                "empty title",
                json!({"id": "ok", "title": "", "surface": base}),
                "title must be 1 to 80",
            ),
            (
                "long title",
                json!({"id": "ok", "title": "x".repeat(81), "surface": base}),
                "title must be 1 to 80",
            ),
            (
                "surface not object",
                json!({"id": "ok", "title": "T", "surface": "no"}),
                "surface must be an object",
            ),
            (
                "surface wrong v",
                json!({"id": "ok", "title": "T", "surface": {"v": 2, "children": []}}),
                "surface.v must be 1",
            ),
            (
                "surface missing children",
                json!({"id": "ok", "title": "T", "surface": {"v": 1}}),
                "children array",
            ),
            (
                "unknown type",
                json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "nope"}]))}),
                "unknown panel node type",
            ),
            (
                "blank control id",
                json!({"id": "ok", "title": "T", "surface": surface(json!([{"type": "button", "id": " ", "label": "Go"}]))}),
                "nonempty",
            ),
            (
                "duplicate control id",
                json!({"id": "ok", "title": "T", "surface": surface(json!([
                    {"type": "toggle", "id": "x", "value": true},
                    {"type": "field", "id": "x", "value": ""}
                ]))}),
                "must be unique",
            ),
            (
                "duplicate checklist id",
                json!({"id": "ok", "title": "T", "surface": surface(json!([
                    {"type": "toggle", "id": "x", "value": true},
                    {"type": "checklist", "items": [{"id": "x", "label": "One"}]}
                ]))}),
                "must be unique",
            ),
            (
                "too deep",
                json!({"id": "ok", "title": "T", "surface": surface(json!([deep]))}),
                "maximum node depth",
            ),
            (
                "too many nodes",
                json!({"id": "ok", "title": "T", "surface": surface(json!(
                    vec![json!({"type": "text", "text": "x"}); MAX_SURFACE_NODES + 1]
                ))}),
                "more than 500 nodes",
            ),
            (
                "too large",
                json!({"id": "ok", "title": "T", "surface": surface(json!([
                    {"type": "text", "text": "x".repeat(50 * 1024)}
                ]))}),
                "48 KiB",
            ),
        ];
        for (name, input, expected) in cases {
            let error = replace(&store, &c, input).unwrap_err().to_string();
            assert!(error.contains(expected), "{name}: {error}");
            if name == "unknown type" {
                assert!(
                    error.contains("section") && error.contains("status"),
                    "{error}"
                );
            }
        }
        assert!(store.host_state_keys(&sid, HOST_STATE_PREFIX)?.is_empty());
        for index in 0..MAX_OPEN_PANELS {
            replace(
                &store,
                &c,
                json!({"id": format!("p{index}"), "title": "T", "surface": base}),
            )?;
        }
        let error = replace(
            &store,
            &c,
            json!({"id": "p8", "title": "T", "surface": base}),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("at most 8 open panels"), "{error}");
        Ok(())
    }

    #[test]
    fn panel_shows_updates_keeps_shown_at_and_closes() -> Result<()> {
        let store = Store::in_memory()?;
        let session = store.create_session("panel")?.id;
        let def = PanelTool(store.clone()).definition();
        assert_eq!(def.name, "panel");
        assert!(def.read_only);
        assert_eq!(def.input_schema["type"], "object");
        assert!(def.description.chars().count() <= 1500);
        let first = replace(
            &store,
            &ctx(&session, "run-1"),
            json!({
                "id": "settings",
                "title": "Settings",
                "surface": surface(json!([{"type": "toggle", "id": "sync", "value": true}]))
            }),
        )?;
        assert_eq!(first["id"], "settings");
        assert_eq!(first["run_id"], "run-1");
        let shown_at = first["shown_at"].as_str().expect("shown_at string");
        assert!(chrono::DateTime::parse_from_rfc3339(shown_at).is_ok());
        assert_eq!(
            store.host_state(&session, "panel:settings")?,
            Some(first.clone())
        );
        let updated = replace(
            &store,
            &ctx(&session, "run-2"),
            json!({
                "id": "settings",
                "title": "Updated",
                "surface": surface(json!([{"type": "field", "id": "name", "value": "Ada"}]))
            }),
        )?;
        assert_eq!(updated["shown_at"], shown_at);
        assert_eq!(updated["title"], "Updated");
        assert_eq!(updated["run_id"], "run-2");
        assert_eq!(updated["surface"]["children"][0]["type"], "field");
        let closed = replace(
            &store,
            &ctx(&session, "run-2"),
            json!({"id": "settings", "title": "Settings", "surface": null}),
        )?;
        assert_eq!(closed, Value::Null);
        assert_eq!(
            store.host_state(&session, "panel:settings")?,
            Some(Value::Null)
        );
        Ok(())
    }

    #[test]
    fn open_panel_survives_reopening_the_store() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (session, expected) = {
            let store = Store::open_data_dir(directory.path())?;
            let session = store.create_session("durable panel")?.id;
            replace(
                &store,
                &ctx(&session, "run"),
                json!({
                    "id": "notes",
                    "title": "Notes",
                    "surface": surface(json!([{"type": "text", "text": "Saved"}]))
                }),
            )?;
            store.idle_checkpoint()?;
            let expected = store.host_state(&session, "panel:notes")?.unwrap();
            (session, expected)
        };
        let store = Store::open_data_dir(directory.path())?;
        assert_eq!(store.host_state(&session, "panel:notes")?, Some(expected));
        Ok(())
    }
}
