use super::*;
use crate::panel;
use std::collections::BTreeMap;

const MAX_FIELD_BYTES: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ActParams {
    pub session_id: String,
    pub panel_id: String,
    pub control: String,
    pub value: Value,
}
pub type ActResult = Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlKind {
    Toggle,
    Choice,
    Field,
    Button,
    ChecklistItem,
}

fn node_kind(kind: &str) -> Option<ControlKind> {
    match kind {
        "toggle" => Some(ControlKind::Toggle),
        "choice" => Some(ControlKind::Choice),
        "field" => Some(ControlKind::Field),
        "button" => Some(ControlKind::Button),
        _ => None,
    }
}

/// The control among a checklist's or list's own items: its index and kind.
fn item_control(node: &Value, id: &str) -> Option<(usize, ControlKind)> {
    let kind = match node.get("type").and_then(Value::as_str)? {
        "checklist" => ControlKind::ChecklistItem,
        "list" => ControlKind::Button,
        _ => return None,
    };
    let index = node.get("items")?.as_array()?.iter().position(|item| {
        item.get("id").and_then(Value::as_str) == Some(id)
            && (kind == ControlKind::ChecklistItem || panel::tappable(item))
    })?;
    Some((index, kind))
}

fn find_control_mut<'a>(value: &'a mut Value, id: &str) -> Option<(&'a mut Value, ControlKind)> {
    if value.get("id").and_then(Value::as_str) == Some(id)
        && let Some(kind) = value
            .get("type")
            .and_then(Value::as_str)
            .and_then(node_kind)
    {
        return Some((value, kind));
    }
    if let Some((index, kind)) = item_control(value, id) {
        let item = value.get_mut("items")?.get_mut(index)?;
        return Some((item, kind));
    }
    match value {
        Value::Object(object) => object
            .values_mut()
            .find_map(|child| find_control_mut(child, id)),
        Value::Array(items) => items.iter_mut().find_map(|item| find_control_mut(item, id)),
        _ => None,
    }
}

fn ensure_enabled(node: &Value, control: &str) -> Result<(), HostError> {
    if matches!(node.get("enabled"), Some(Value::Bool(false))) {
        return Err(HostError::invalid(format!(
            "panel control \"{control}\" is disabled"
        )));
    }
    Ok(())
}

fn apply_control(
    node: &mut Value,
    kind: ControlKind,
    control: &str,
    value: &Value,
) -> Result<(), HostError> {
    ensure_enabled(node, control)?;
    match kind {
        ControlKind::Toggle => {
            if !matches!(value, Value::Bool(_)) {
                return Err(HostError::invalid(format!(
                    "panel toggle \"{control}\" requires a boolean value"
                )));
            }
            node.as_object_mut()
                .ok_or_else(|| {
                    HostError::invalid(format!("panel control \"{control}\" is malformed"))
                })?
                .insert("value".into(), value.clone());
        }
        ControlKind::ChecklistItem => {
            if !matches!(value, Value::Bool(_)) {
                return Err(HostError::invalid(format!(
                    "panel checklist item \"{control}\" requires a boolean value"
                )));
            }
            node.as_object_mut()
                .ok_or_else(|| {
                    HostError::invalid(format!("panel control \"{control}\" is malformed"))
                })?
                .insert("checked".into(), value.clone());
        }
        ControlKind::Choice => {
            let Value::String(selected) = value else {
                return Err(HostError::invalid(format!(
                    "panel choice \"{control}\" requires a string value"
                )));
            };
            let options: Vec<String> = node
                .get("options")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.get("value").and_then(Value::as_str).map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !options.iter().any(|option| option == selected) {
                let expected = if options.is_empty() {
                    "one of its option values".to_owned()
                } else {
                    format!("one of: {}", options.join(", "))
                };
                return Err(HostError::invalid(format!(
                    "panel choice \"{control}\" value \"{selected}\" must be {expected}"
                )));
            }
            node.as_object_mut()
                .ok_or_else(|| {
                    HostError::invalid(format!("panel control \"{control}\" is malformed"))
                })?
                .insert("value".into(), Value::String(selected.clone()));
        }
        ControlKind::Field => {
            let Value::String(text) = value else {
                return Err(HostError::invalid(format!(
                    "panel field \"{control}\" requires a string value"
                )));
            };
            if text.len() > MAX_FIELD_BYTES {
                return Err(HostError::invalid(format!(
                    "panel field \"{control}\" value must be at most {MAX_FIELD_BYTES} bytes"
                )));
            }
            node.as_object_mut()
                .ok_or_else(|| {
                    HostError::invalid(format!("panel control \"{control}\" is malformed"))
                })?
                .insert("value".into(), Value::String(text.clone()));
        }
        ControlKind::Button => {
            return Err(HostError::invalid(format!(
                "panel button \"{control}\" does not accept a saved value"
            )));
        }
    }
    Ok(())
}

fn collect_values(value: &Value, out: &mut BTreeMap<String, Value>) {
    let Some(object) = value.as_object() else {
        if let Some(items) = value.as_array() {
            for item in items {
                collect_values(item, out);
            }
        }
        return;
    };
    if let Some(kind) = object.get("type").and_then(Value::as_str) {
        if let Some(id) = object.get("id").and_then(Value::as_str)
            && matches!(kind, "toggle" | "choice" | "field")
        {
            out.insert(
                id.to_owned(),
                object.get("value").cloned().unwrap_or(Value::Null),
            );
        }
        if kind == "checklist"
            && let Some(items) = object.get("items").and_then(Value::as_array)
        {
            for item in items {
                if let Some(item) = item.as_object()
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                {
                    out.insert(
                        id.to_owned(),
                        item.get("checked").cloned().unwrap_or(Value::Bool(false)),
                    );
                }
            }
        }
    }
    for child in object.values() {
        collect_values(child, out);
    }
}

fn single_line(text: &str) -> String {
    text.replace("\r\n", " ")
        .replace('\r', " ")
        .replace('\n', " ")
}

fn button_message(panel: &mut Value, control: &str) -> Result<String, HostError> {
    let label = {
        let (node, _) = find_control_mut(panel, control)
            .ok_or_else(|| HostError::invalid(format!("unknown control \"{control}\" in panel")))?;
        ensure_enabled(node, control)?;
        // A tappable list item is a button named by its title.
        let label = node
            .get("label")
            .or_else(|| node.get("title"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                HostError::invalid(format!("panel button \"{control}\" needs a string label"))
            })?;
        single_line(label)
    };
    let title = single_line(
        panel
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let id = panel.get("id").and_then(Value::as_str).unwrap_or_default();
    let mut message = format!("Panel \"{title}\" ({id}): pressed \"{label}\" ({control}).");
    let surface = panel.get("surface").cloned().unwrap_or(Value::Null);
    let mut values = BTreeMap::new();
    collect_values(&surface, &mut values);
    if !values.is_empty() {
        let encoded = serde_json::to_string(&values)
            .map_err(|error| HostError::internal(error.to_string()))?;
        message.push_str("\nValues: ");
        message.push_str(&encoded);
    }
    Ok(message)
}

pub async fn act(ctx: &HostCtx, input: ActParams) -> Result<ActResult, HostError> {
    ctx.ensure_session(&input.session_id)?;
    if !panel::valid_id(&input.panel_id) {
        return Err(HostError::invalid(format!(
            "unknown panel \"{}\"",
            input.panel_id
        )));
    }
    let key = panel::state_key(&input.panel_id);
    let Some(mut current) = ctx
        .store
        .host_state(&input.session_id, &key)?
        .filter(|value| !value.is_null())
    else {
        return Err(HostError::invalid(format!(
            "unknown panel \"{}\"",
            input.panel_id
        )));
    };
    let (kind, declared) = find_control_mut(&mut current, &input.control)
        .map(|(node, kind)| (kind, node.get("value").cloned().unwrap_or(Value::Null)))
        .ok_or_else(|| {
            HostError::invalid(format!(
                "unknown control \"{}\" in panel \"{}\"",
                input.control, input.panel_id
            ))
        })?;
    if kind == ControlKind::Button {
        if !input.value.is_null() && input.value != declared {
            return Err(HostError::invalid(format!(
                "panel button \"{}\" takes null or its own value",
                input.control
            )));
        }
        let message = button_message(&mut current, &input.control)?;
        deliver(ctx, &input.session_id, message).await?;
        return Ok(Value::Null);
    }
    let (panel_id, control, value) = (
        input.panel_id.clone(),
        input.control.clone(),
        input.value.clone(),
    );
    let run_id = current
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let updated =
        ctx.store
            .update_host_state_snapshot(&input.session_id, &run_id, &key, |previous| {
                let mut panel = previous.filter(|value| !value.is_null()).ok_or_else(|| {
                    anyhow::Error::new(HostError::invalid(format!("unknown panel \"{panel_id}\"")))
                })?;
                let (node, kind) = find_control_mut(&mut panel, &control).ok_or_else(|| {
                    anyhow::Error::new(HostError::invalid(format!(
                        "unknown control \"{control}\" in panel \"{panel_id}\""
                    )))
                })?;
                apply_control(node, kind, &control, &value).map_err(anyhow::Error::new)?;
                Ok(panel)
            })?;
    Ok(updated)
}

async fn deliver(ctx: &HostCtx, session_id: &str, text: String) -> Result<(), HostError> {
    if ctx.store.has_running_run(session_id)? {
        super::runs::steer(
            ctx,
            TextParams {
                session_id: session_id.to_owned(),
                text,
                attachments: Vec::new(),
                client: None,
            },
        )
        .await?;
    } else {
        super::runs::start(
            ctx,
            RunParams {
                session_id: session_id.to_owned(),
                text: Some(text),
                attachments: Vec::new(),
                options: Default::default(),
                script: None,
                client: None,
            },
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn command(
    ctx: &HostCtx,
    method: MethodId,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        MethodId::PanelAct => encode(act(ctx, decode(params)?).await?),
        _ => unreachable!("panel method table"),
    }
}
