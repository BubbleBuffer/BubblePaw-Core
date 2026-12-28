use super::*;
use crate::session_control::SlashCommand;

methods! {
    "session.rename" => (None, raw rename),
    "session.rewind" => (Some("rewind"), raw rewind),
    "session.compact" => (Some("compact"), raw compact),
    "session.delete" => (None, future session_delete),
    "host.command" => (None, raw host_command),
    "child.cancel" => (Some("child.cancel"), future child_cancel),
}

pub(super) async fn slash(
    ctx: &HostCtx,
    id: Option<&str>,
    command: SlashCommand<'_>,
) -> Result<Value, HostError> {
    if matches!(command, SlashCommand::Compact(_)) {
        ctx.require_model()?;
    }
    ctx.control().execute(id, command).await.map_err(Into::into)
}

async fn host_command(ctx: &HostCtx, params: Value) -> Result<Value, HostError> {
    let input: HostCommandParams = decode(params)?;
    let Some(command) = SlashCommand::parse(&input.text) else {
        return Ok(Value::Null);
    };
    if command.needs_session() && input.session_id.is_none() {
        return Ok(json!({"needs_session":true}));
    }
    slash(ctx, input.session_id.as_deref(), command).await
}

async fn child_cancel(ctx: &HostCtx, input: ChildParams) -> Result<Value, HostError> {
    ctx.ensure_session(&input.parent)?;
    ctx.ensure_session(&input.child)?;
    required(&ctx.agents, "Child controls")?
        .cancel(&input.parent, &input.child)
        .await
        .map_err(Into::into)
}

async fn session_delete(ctx: &HostCtx, input: SessionParams) -> Result<DeleteResult, HostError> {
    ctx.ensure_session(&input.session_id)?;
    if let Some(wake) = ctx.wake_coordinator() {
        wake.suppress(&input.session_id);
    }
    let (store, id) = (ctx.store.clone(), input.session_id.clone());
    let worktrees =
        tokio::task::spawn_blocking(move || crate::worktrees::delete_session(&store, &id))
            .await
            .map_err(|e| HostError::internal(e.to_string()))??;
    if let Some(processes) = &ctx.processes {
        processes.cancel_owner(&input.session_id).await;
    }
    Ok(DeleteResult {
        deleted: input.session_id,
        worktrees,
    })
}

async fn rename(ctx: &HostCtx, params: Value) -> Result<Value, HostError> {
    let input: RenameParams = decode_control(params, "title is required")?;
    slash(
        ctx,
        Some(&input.session_id),
        SlashCommand::Rename(&input.title),
    )
    .await
}

async fn rewind(ctx: &HostCtx, params: Value) -> Result<Value, HostError> {
    let input: RewindParams = decode_control(params, "message_id is required")?;
    slash(
        ctx,
        Some(&input.session_id),
        SlashCommand::Rewind(&input.message_id),
    )
    .await
}

async fn compact(ctx: &HostCtx, params: Value) -> Result<Value, HostError> {
    let input: CompactParams = decode_control(params, "focus must be a string")?;
    slash(
        ctx,
        Some(&input.session_id),
        SlashCommand::Compact(input.focus.as_deref()),
    )
    .await
}

fn decode_control<T: serde::de::DeserializeOwned>(
    params: Value,
    field_error: &str,
) -> Result<T, HostError> {
    let error = match decode(params.clone()) {
        Ok(input) => return Ok(input),
        Err(error) => error,
    };
    // Keep protocol 0.1's operation-specific text once the session field is valid.
    if decode::<SessionParams>(params).is_ok() {
        Err(HostError::invalid(field_error))
    } else {
        Err(error)
    }
}
