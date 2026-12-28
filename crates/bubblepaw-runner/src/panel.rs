//! Small interactive panels are host state, never extra prompt content.
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bubblepaw_core::{Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const HOST_STATE_PREFIX: &str = "panel:";
pub const MAX_OPEN_PANELS: usize = 8;
const MAX_ID_BYTES: usize = 40;
const MAX_TITLE_CHARS: usize = 80;
const MAX_SURFACE_BYTES: usize = 48 * 1024;
const MAX_SURFACE_DEPTH: usize = 8;
const MAX_SURFACE_NODES: usize = 500;
/// Columns and rows a table can have in the app.
const TABLE_COLUMNS: std::ops::RangeInclusive<usize> = 1..=8;
const MAX_TABLE_ROWS: usize = 200;

/// What a field must hold. Only fields the app cannot draw a part without are
/// listed; it ignores a wrong optional field or an unknown styling word.
enum Need {
    Text,
    TextOrNumber,
    Number,
    Bool,
    Any,
    Node,
    Button,
    List(&'static Need),
    Object(&'static [Field]),
    Optional(&'static Need),
}
type Field = (&'static str, Need);

use Need::{Any, Bool, Button, List, Node, Number, Object, Optional, Text, TextOrNumber};

static PARTS: [(&str, &[Field]); 22] = [
    ("section", &[("title", Text), ("children", List(&Node))]),
    ("row", &[("label", Text)]),
    ("card", &[("children", List(&Node))]),
    ("grid", &[("children", List(&Node))]),
    ("split", &[("main", List(&Node)), ("side", List(&Node))]),
    ("stat", &[("label", Text), ("value", TextOrNumber)]),
    ("tile", &[("id", Text), ("title", Text)]),
    (
        "list",
        &[(
            "items",
            List(&Object(&[
                ("id", Text),
                ("title", Text),
                ("actions", Optional(&List(&Button))),
            ])),
        )],
    ),
    (
        "facts",
        &[(
            "items",
            List(&Object(&[("label", Text), ("value", TextOrNumber)])),
        )],
    ),
    ("text", &[("text", Text)]),
    ("notice", &[("title", Text)]),
    ("empty", &[("title", Text)]),
    ("progress", &[]),
    ("chart", &[("values", List(&Number))]),
    (
        "table",
        &[
            ("columns", List(&Object(&[("label", Text)]))),
            ("rows", List(&List(&TextOrNumber))),
        ],
    ),
    (
        "checklist",
        &[("items", List(&Object(&[("id", Text), ("label", Text)])))],
    ),
    ("actions", &[("children", List(&Button))]),
    ("toggle", &[("id", Text), ("value", Bool)]),
    (
        "choice",
        &[
            ("id", Text),
            ("options", List(&Object(&[("label", Text), ("value", Any)]))),
        ],
    ),
    ("field", &[("id", Text), ("value", TextOrNumber)]),
    (
        "button",
        &[
            ("id", Text),
            ("label", Text),
            (
                "confirm",
                Optional(&Object(&[("title", Text), ("confirmLabel", Text)])),
            ),
        ],
    ),
    ("status", &[("text", Text)]),
];

impl Need {
    fn expected(&self) -> &'static str {
        match self {
            Text => "text",
            TextOrNumber => "text or a number",
            Number => "a number",
            Bool => "true or false",
            Any => "a value",
            Node => "a node",
            Button => "a button node",
            List(Node) => "a list of nodes",
            List(Button) => "a list of button nodes",
            List(_) => "a list",
            Object(_) => "an object",
            Optional(need) => need.expected(),
        }
    }

    /// Refuses a missing or wrong value, naming its path in the surface.
    fn check(&self, value: Option<&Value>, path: &str) -> Result<()> {
        let value = value.filter(|value| !value.is_null());
        if let Optional(need) = self {
            return value.map_or(Ok(()), |value| need.check(Some(value), path));
        }
        let Some(value) = value else {
            bail!("{path}: {} is missing", self.expected());
        };
        match (self, value) {
            (Any, _)
            | (Text | TextOrNumber, Value::String(_))
            | (Number | TextOrNumber, Value::Number(_))
            | (Bool, Value::Bool(_)) => {}
            (List(need), Value::Array(items)) => {
                for (index, item) in items.iter().enumerate() {
                    need.check(Some(item), &format!("{path}[{index}]"))?;
                }
            }
            (Object(fields), Value::Object(object)) => check_fields(fields, object, path)?,
            (Node, Value::Object(object)) => {
                part(object, path)?;
            }
            (Button, Value::Object(object)) => {
                let (kind, _) = part(object, path)?;
                ensure!(
                    *kind == "button",
                    "{path}: expected {}, got a {kind} node",
                    self.expected()
                );
            }
            _ => {
                let got = match value {
                    Value::String(_) => "text",
                    Value::Number(_) => "a number",
                    Value::Bool(_) => "true or false",
                    Value::Array(_) => "a list",
                    _ => "an object",
                };
                bail!("{path}: expected {}, got {got}", self.expected());
            }
        }
        Ok(())
    }
}

fn check_fields(fields: &[Field], object: &Map<String, Value>, path: &str) -> Result<()> {
    for (name, need) in fields {
        need.check(object.get(*name), &format!("{path}.{name}"))?;
    }
    Ok(())
}

/// The known part a node's `type` names.
fn part(
    object: &Map<String, Value>,
    path: &str,
) -> Result<&'static (&'static str, &'static [Field])> {
    let kind = object.get("type").and_then(Value::as_str);
    if let Some(part) = PARTS.iter().find(|(name, _)| Some(*name) == kind) {
        return Ok(part);
    }
    let problem = match kind {
        Some(kind) => format!("unknown node type \"{kind}\""),
        None => "a node type is missing".to_owned(),
    };
    let known = PARTS.map(|(name, _)| name).join(", ");
    bail!("{path}.type: {problem}; known types: {known}")
}

/// A table whose rows don't fit its columns is not drawn at all.
fn check_table(object: &Map<String, Value>, path: &str) -> Result<()> {
    let list = |name| object.get(name).and_then(Value::as_array);
    let (Some(columns), Some(rows)) = (list("columns"), list("rows")) else {
        return Ok(());
    };
    ensure!(
        TABLE_COLUMNS.contains(&columns.len()),
        "{path}.columns: expected {} to {} columns, got {}",
        TABLE_COLUMNS.start(),
        TABLE_COLUMNS.end(),
        columns.len()
    );
    ensure!(
        rows.len() <= MAX_TABLE_ROWS,
        "{path}.rows: expected at most {MAX_TABLE_ROWS} rows, got {}",
        rows.len()
    );
    for (index, row) in rows.iter().enumerate() {
        let cells = row.as_array().map_or(0, Vec::len);
        ensure!(
            cells == columns.len(),
            "{path}.rows[{index}]: expected {} cells, one per column, got {cells}",
            columns.len()
        );
    }
    Ok(())
}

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

/// Whether a list item or tile reports a tap, which makes its id a control id.
pub(crate) fn tappable(value: &Value) -> bool {
    value.get("tappable") == Some(&Value::Bool(true))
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
    /// Each control id with the path of the part that has it.
    controls: BTreeMap<String, String>,
}

impl SurfaceCheck {
    fn control(&mut self, control: &Value, path: &str) -> Result<()> {
        let id = control
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        ensure!(
            !id.trim().is_empty(),
            "{path}.id: a control id must be nonempty text"
        );
        if let Some(first) = self.controls.insert(id.to_owned(), path.to_owned()) {
            bail!(
                "{path}.id: control id \"{id}\" is already used by {first}; it must be unique in the panel"
            );
        }
        Ok(())
    }

    fn node(
        &mut self,
        node: &Value,
        object: &Map<String, Value>,
        path: &str,
        depth: usize,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_SURFACE_DEPTH,
            "{path}: exceeds the maximum node depth of {MAX_SURFACE_DEPTH}; flatten nested children"
        );
        self.nodes += 1;
        ensure!(
            self.nodes <= MAX_SURFACE_NODES,
            "{path}: the panel has more than {MAX_SURFACE_NODES} nodes; split or shorten the panel"
        );
        let (kind, fields) = part(object, path)?;
        check_fields(fields, object, path)?;
        match *kind {
            "toggle" | "choice" | "field" | "button" => self.control(node, path)?,
            "tile" if tappable(node) => self.control(node, path)?,
            "table" => check_table(object, path)?,
            "checklist" | "list" => {
                let items = object.get("items").and_then(Value::as_array);
                for (index, item) in items.into_iter().flatten().enumerate() {
                    if *kind == "checklist" || tappable(item) {
                        self.control(item, &format!("{path}.items[{index}]"))?;
                    }
                }
            }
            _ => {}
        }
        self.fields(object, path, depth)
    }

    fn fields(&mut self, object: &Map<String, Value>, path: &str, depth: usize) -> Result<()> {
        for (name, value) in object {
            self.value(value, &format!("{path}.{name}"), depth)?;
        }
        Ok(())
    }

    fn value(&mut self, value: &Value, path: &str, depth: usize) -> Result<()> {
        match value {
            Value::Object(object) if object.contains_key("type") => {
                self.node(value, object, path, depth + 1)
            }
            Value::Object(object) => self.fields(object, path, depth),
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    self.value(item, &format!("{path}[{index}]"), depth)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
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
    let encoded = serde_json::to_string(surface)?;
    ensure!(
        encoded.len() <= MAX_SURFACE_BYTES,
        "panel surface is {} bytes serialized; keep it at most 48 KiB",
        encoded.len()
    );
    let children = object.get("children").unwrap_or(&Value::Null);
    List(&Node).check(Some(children), "children")?;
    SurfaceCheck::default().value(children, "children", 0)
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
            description: "Show a small interactive panel in this chat from JSON, or close it with surface null. Put things that go side by side in a grid instead of a long column; the app picks the columns. Node types and fields: grid{children}; split{main, side} two node lists, side goes with main, like a form and its summary; stat{label,value,detail?,status?,tone?} one number; tile{id,title,detail?,status?,tappable?,tone?,wide?} one thing, tappable to open or pick it; card{title?,detail?,children,tone?,wide?}; section{title, action?, children}; row{label, description?, trailing?}; list{items:[{id,title,detail?,tappable?,actions}], empty?}; facts{items:[{label,value,copy?}]}; text{text,tone? normal|muted|danger}; notice{tone info|warning|danger,title,message?,action?}; empty{title,message?,action?}; progress{value? 0..1,label?}; chart{values,label?,value?,style? line|bars}; table{columns:[{label,align? start|end}],rows of text cells}; checklist{items:[{id,label,detail?,checked?}]}; actions{children}; toggle{id,value,label?,enabled?}; choice{id,value?,options:[{value,label}],style? segmented|menu,enabled?}; field{id,value,label?,placeholder?,enabled?}; button{id,label,kind? primary|secondary|quiet|danger,enabled?,confirm? {title,message?,confirmLabel}}; status{text,tone neutral|good|warning|danger}. wide gives a card or tile its own row in a grid. tone? on stat, tile and card is neutral|apricot|sun|moss|sky|lilac|paw, only decoration: say a state in words, e.g. status? with a status node. fallback? on any node is the text an older app shows instead. Control ids must be nonempty and unique; at most 8 open panels, 48 KiB, depth 8 and 500 nodes. Example: {\"v\":1,\"children\":[{\"type\":\"grid\",\"fallback\":\"48 builds, 45 passed.\",\"children\":[{\"type\":\"stat\",\"label\":\"Builds\",\"value\":48},{\"type\":\"stat\",\"label\":\"Passed\",\"value\":45,\"tone\":\"moss\"},{\"type\":\"card\",\"title\":\"Per hour\",\"wide\":true,\"children\":[{\"type\":\"chart\",\"values\":[4,7,5]}]},{\"type\":\"tile\",\"id\":\"slow\",\"title\":\"Slow tests\",\"tappable\":true}]}]}. A press of a button, a tappable tile or a tappable list item returns to you as a message with the current values.".into(),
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
mod tests;
