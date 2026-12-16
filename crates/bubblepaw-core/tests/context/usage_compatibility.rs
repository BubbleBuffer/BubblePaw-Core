use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider, RunOptions,
    Store, StreamCallback, ToolRegistry, Usage,
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::sync::Arc;

struct CachedUsageProvider;
#[async_trait]
impl Provider for CachedUsageProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "persisted answer".into(),
            usage: Some(Usage {
                input_tokens: 21,
                output_tokens: 4,
                cache_read_tokens: 8,
                cache_creation_tokens: 3,
                reasoning_tokens: None,
            }),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn sqlite_completed_run_usage_reads_legacy_and_new_rows_after_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("usage.sqlite");
    let store = Store::open(&path)?;
    let session = store.create_session("cached usage")?;
    let harness = Harness::new(
        store.clone(),
        Arc::new(CachedUsageProvider),
        ToolRegistry::new(),
        HarnessConfig::default(),
    );
    for _ in 0..3 {
        harness
            .prompt(&session.id, "input", RunOptions::default())
            .await?;
    }
    let runs = store.runs(&session.id)?;
    assert_eq!(runs.len(), 3);
    drop(harness);
    drop(store);

    let connection = Connection::open(Store::legacy_data_dir(&path).join("serving.db"))?;
    for (run, legacy_cache) in runs.iter().take(2).zip([None, Some(json!(null))]) {
        let raw: String =
            connection.query_row("SELECT data FROM runs WHERE id=?1", [&run.id], |row| {
                row.get(0)
            })?;
        let mut data: serde_json::Value = serde_json::from_str(&raw)?;
        let legacy = data["usage"].as_object_mut().unwrap();
        legacy.remove("cache_creation_tokens");
        legacy.remove("cache_read_tokens");
        if let Some(value) = legacy_cache {
            legacy.insert("cache_read_tokens".into(), value);
        }
        connection.execute(
            "UPDATE runs SET data=?2 WHERE id=?1",
            params![run.id, serde_json::to_string(&data)?],
        )?;
    }
    drop(connection);
    let reopened = Store::open(&path)?;
    for run in &runs[..2] {
        let u = reopened.run(&run.id)?.usage.unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens
            ),
            (21, 4, 0, 0)
        );
    }
    let new = reopened.run(&runs[2].id)?.usage.unwrap();
    assert_eq!(
        (
            new.input_tokens,
            new.output_tokens,
            new.cache_read_tokens,
            new.cache_creation_tokens
        ),
        (21, 4, 8, 3)
    );
    assert_eq!(reopened.storage_stats()?.chat_transaction_count, 0);
    Ok(())
}
