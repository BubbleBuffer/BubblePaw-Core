use super::*;

methods! {
    "storage.stats" => (Read, None, blocking storage_stats),
    "shutdown" => (Full, None, blocking shutdown),
}

fn storage_stats(ctx: &HostCtx, _input: Value) -> Result<Value, HostError> {
    encode(ctx.store.storage_stats()?)
}
fn shutdown(_ctx: &HostCtx, _input: Value) -> Result<Value, HostError> {
    Ok(json!({"stopped": true}))
}
