use super::*;
pub(super) async fn command(
    ctx: &HostCtx,
    method: MethodId,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        MethodId::Initialize
        | MethodId::ConfigGet
        | MethodId::ConfigSet
        | MethodId::ConfigReload => super::config::command(ctx, method, params).await,
        MethodId::ProvidersList
        | MethodId::ProvidersKeyGet
        | MethodId::ProvidersKeySet
        | MethodId::ProvidersKeyRemove
        | MethodId::RolesSetMain => super::providers::command(ctx, method, params).await,
        _ => {
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || match method {
                MethodId::ApprovalList | MethodId::ApprovalDecide => {
                    super::approvals::command(&ctx, method, params)
                }
                MethodId::ToolsList | MethodId::SkillsList => {
                    super::catalog::command(&ctx, method, params)
                }
                MethodId::StorageStats => encode(ctx.store.storage_stats()?),
                MethodId::Shutdown => Ok(json!({"stopped":true})),
                _ => unreachable!("service method table"),
            })
            .await
            .map_err(|e| HostError::internal(e.to_string()))?
        }
    }
}
