use super::*;
methods! {
    // Protocol 0.1 ignored params entirely for this no-argument method.
    "providers.list" => (Read, Some("providers.list"), raw list_wire),
    "providers.key.get" => (Read, None, raw key_get_wire),
    "providers.key.set" => (Full, None, raw key_set_wire),
    "providers.key.remove" => (Full, None, raw key_remove_wire),
    "roles.set_main" => (Full, Some("roles.set_main"), future set_main),
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetMainParams {
    pub model: String,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyParams {
    pub name: String,
}
/// Debug deliberately omits the submitted secret.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SetKeyParams {
    pub name: String,
    pub value: String,
}
impl std::fmt::Debug for SetKeyParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetKeyParams")
            .field("value", &"[redacted]")
            .finish_non_exhaustive()
    }
}
/// Provider payloads retain provider-specific registry fields and redacted setup metadata.
pub type ProviderResult = Value;
fn service(ctx: &HostCtx) -> Result<&crate::provider_setup::ProviderSetup, HostError> {
    ctx.providers
        .as_ref()
        .ok_or_else(|| HostError::unavailable("Providers not available in this host"))
}
pub fn list(ctx: &HostCtx, _input: EmptyParams) -> Result<ProviderResult, HostError> {
    service(ctx)?.list().map_err(Into::into)
}
pub async fn set_main(ctx: &HostCtx, input: SetMainParams) -> Result<ProviderResult, HostError> {
    service(ctx)?
        .set_main(&input.model)
        .await
        .map_err(Into::into)
}
pub fn key_get(ctx: &HostCtx, input: KeyParams) -> Result<Value, HostError> {
    service(ctx)?.key_status(&input.name).map_err(Into::into)
}
pub async fn key_set(ctx: &HostCtx, input: SetKeyParams) -> Result<Value, HostError> {
    let value = zeroize::Zeroizing::new(input.value);
    service(ctx)?
        .set_key(&input.name, Some(&value))
        .await
        .map_err(Into::into)
}
pub async fn key_remove(ctx: &HostCtx, input: KeyParams) -> Result<Value, HostError> {
    service(ctx)?
        .set_key(&input.name, None)
        .await
        .map_err(Into::into)
}
fn decode_key<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, HostError> {
    // Serde diagnostics may quote an invalid string or unknown field (a secret).
    serde_json::from_value(params)
        .map_err(|_| HostError::invalid("Invalid provider key parameters"))
}
async fn list_wire(ctx: &HostCtx, _profile: Profile, _params: Value) -> Result<Value, HostError> {
    list(ctx, EmptyParams {})
}
async fn key_get_wire(ctx: &HostCtx, _profile: Profile, params: Value) -> Result<Value, HostError> {
    key_get(ctx, decode_key(params)?)
}
async fn key_set_wire(ctx: &HostCtx, _profile: Profile, params: Value) -> Result<Value, HostError> {
    key_set(ctx, decode_key(params)?).await
}
async fn key_remove_wire(ctx: &HostCtx, _: Profile, params: Value) -> Result<Value, HostError> {
    key_remove(ctx, decode_key(params)?).await
}
