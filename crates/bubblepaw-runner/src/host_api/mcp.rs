//! MCP server list with live and sign-in state, and the OAuth sign-in
//! controls. Server settings themselves go through `config.set` on
//! `mcp.servers.<name>.*`; the host opens no browser.
use super::*;
use bubblepaw_mcp::{McpHost, McpServerStatus};

methods! {
    "mcp.servers.list" => (Read, None, raw servers_list),
    "mcp.auth.start" => (Full, None, future auth_start),
    "mcp.auth.complete" => (Full, None, future auth_complete),
    "mcp.auth.sign_out" => (Full, None, future auth_sign_out),
    "mcp.headers.set" => (Full, None, future headers_set),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ServerParams {
    pub server: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AuthCompleteParams {
    pub server: String,
    pub redirect_url: String,
}
/// `value` is required: a string stores the header, `null` removes it. Never
/// `Debug`-printed with its value.
#[derive(Clone, Deserialize)]
pub struct HeadersSetParams {
    pub server: String,
    pub header: String,
    pub value: Value,
}
#[derive(Clone, Debug, Serialize)]
pub struct ServersListResult {
    pub servers: Vec<McpServerStatus>,
}
#[derive(Clone, Debug, Serialize)]
pub struct AuthStartResult {
    pub url: String,
}

fn host(ctx: &HostCtx) -> Result<&McpHost, HostError> {
    Ok(required(&ctx.live_config, "MCP servers")?.mcp())
}

fn status(host: &McpHost, server: &str) -> Result<Value, HostError> {
    let status = host.servers().into_iter().find(|s| s.name == server);
    encode(
        status
            .ok_or_else(|| HostError::invalid(format!("MCP server {server} is not configured")))?,
    )
}

/// Publish the tools a sign-in change added or removed.
async fn publish(ctx: &HostCtx) {
    if let Some(live) = &ctx.live_config {
        live.check().await;
    }
}

fn fail(error: anyhow::Error) -> HostError {
    HostError::invalid(error.to_string())
}

async fn servers_list(ctx: &HostCtx, _: Profile, _: Value) -> Result<Value, HostError> {
    encode(ServersListResult {
        servers: host(ctx)?.servers(),
    })
}
async fn auth_start(ctx: &HostCtx, input: ServerParams) -> Result<AuthStartResult, HostError> {
    let url = host(ctx)?.auth_start(&input.server).await.map_err(fail)?;
    Ok(AuthStartResult { url })
}
async fn auth_complete(ctx: &HostCtx, input: AuthCompleteParams) -> Result<Value, HostError> {
    let mcp = host(ctx)?;
    mcp.auth_complete(&input.server, &input.redirect_url)
        .await
        .map_err(fail)?;
    publish(ctx).await;
    status(mcp, &input.server)
}
async fn auth_sign_out(ctx: &HostCtx, input: ServerParams) -> Result<Value, HostError> {
    let mcp = host(ctx)?;
    mcp.auth_sign_out(&input.server).await.map_err(fail)?;
    publish(ctx).await;
    status(mcp, &input.server)
}
async fn headers_set(ctx: &HostCtx, input: HeadersSetParams) -> Result<Value, HostError> {
    let value = match &input.value {
        Value::Null => None,
        Value::String(value) => Some(value.as_str()),
        _ => return Err(HostError::invalid("value must be a string or null")),
    };
    let mcp = host(ctx)?;
    mcp.set_header(&input.server, &input.header, value)
        .await
        .map_err(fail)?;
    publish(ctx).await;
    status(mcp, &input.server)
}
