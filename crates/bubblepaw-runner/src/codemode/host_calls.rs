use super::MAX_PENDING;
use super::view::{HostCall, Owner};
use crate::artifacts::ArtifactStore;
use anyhow::{Context as _, Result, bail};
use bubblepaw_core::{search_tool_definitions_with_servers, tool_definition_summary};
use serde_json::{Value, json};
use std::sync::Arc;

/// `tools.$search` and `tools.$list`, over the dispatcher's visible capabilities.
fn discovery(owner: &Owner, call: &HostCall) -> Result<Value> {
    let capabilities = owner.dispatcher.definitions();
    if call.name == "#list" {
        return Ok(Value::Array(
            capabilities
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name,
                        "summary": tool_definition_summary(&d.description),
                        "shownAlways": owner.dispatcher.is_shown_always(&d.name)
                    })
                })
                .collect(),
        ));
    }
    let query = call.input["query"]
        .as_str()
        .context("tools.$search requires a query string")?;
    let limit = match call.input.get("limit") {
        None | Some(Value::Null) => None,
        Some(value) => value
            .as_u64()
            .filter(|n| *n >= 1)
            .context("tools.$search limit must be a positive integer")?
            .min(50)
            .try_into()
            .ok(),
    };
    Ok(search_tool_definitions_with_servers(
        &capabilities,
        query,
        limit,
        |name| owner.dispatcher.tool_server(name),
    ))
}

pub(super) async fn host_call(
    owner: &Owner,
    call: HostCall,
    artifacts: Arc<ArtifactStore>,
) -> Result<Value> {
    if call.name == "environments"
        && call.input["environment"].as_str().unwrap_or("main") == owner.environment
        && matches!(
            call.input["action"].as_str(),
            Some("cancel" | "reset" | "close")
        )
    {
        bail!(
            "Cannot cancel/reset/close the executing environment; control it from another environment"
        );
    }
    if call.name == "#search" || call.name == "#list" {
        return discovery(owner, &call);
    }
    if call.name == "#file" || call.name == "#image" {
        let path = call.input["path"]
            .as_str()
            .context("file/image requires path")?
            .to_owned();
        let name = call.input["name"].as_str().map(str::to_owned);
        let image = call.name == "#image";
        let session = owner.context.session_id.clone();
        let artifact = tokio::task::spawn_blocking(move || {
            artifacts.capture(&session, &path, name.as_deref(), image)
        })
        .await??;
        let artifact = serde_json::to_value(artifact)?;
        let mut record =
            json!({"type": if image { "image" } else { "file" }, "artifact": artifact});
        if image && let Some(alt) = call.input["alt"].as_str() {
            record["alt"] = json!(alt);
        }
        owner.output(record)?;
        return Ok(artifact);
    }
    let process_call = matches!(call.name.as_str(), "exec" | "poll" | "cancel")
        || (call.name == "wait"
            && call.input["handle"]
                .as_str()
                .is_some_and(|handle| handle.starts_with("process:")));
    let result = owner
        .dispatcher
        .invoke(owner.context.clone(), &call.name, call.input)
        .await;
    let result = match result {
        Ok(result) if !result.is_error => result,
        result => {
            let cause = match result {
                Ok(result) => result.owned_text(),
                Err(error) => format!("{error:#}"),
            };
            if process_call {
                owner.process_diagnostic(Some(cause.clone()));
            }
            bail!("{cause}");
        }
    };
    let (text, images) = (result.owned_text(), result.images().cloned().collect());
    owner.images.lock().unwrap().collect(images);
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    if process_call
        && (value["handle"]
            .as_str()
            .is_some_and(|handle| handle.starts_with("process:")))
    {
        owner.process_diagnostic(value["diagnostic"].as_str().map(str::to_owned));
    }
    if let Some(h) = value["handle"].as_str().filter(|h| h.len() <= 256) {
        let mut view = owner.view.lock().unwrap();
        if !view.handles.iter().any(|v| v == h) && view.handles.len() < MAX_PENDING {
            view.handles.push(h.to_owned());
        }
    }
    Ok(value)
}
