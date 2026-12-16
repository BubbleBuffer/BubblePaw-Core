use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    CancellationToken, Harness, HarnessConfig, ModelRequest, ModelResponse, Provider,
    ProviderError, ProviderErrorKind, RequestKind, RequestUsage, Role, RunOptions, Store,
    StreamCallback, ToolRegistry, Usage, record_request_usage,
};
use std::sync::Arc;

fn usage() -> Usage {
    Usage {
        input_tokens: 100,
        cache_read_tokens: 60,
        cache_creation_tokens: 10,
        output_tokens: 12,
        reasoning_tokens: Some(5),
    }
}

struct Model {
    failed: bool,
    report_usage: bool,
}
#[async_trait]
impl Provider for Model {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        if self.failed {
            let error = ProviderError::new(ProviderErrorKind::Fatal, "scripted failure");
            return Err(if self.report_usage {
                error.with_usage(usage())
            } else {
                error
            }
            .into());
        }
        Ok(ModelResponse {
            text: "answer".into(),
            usage: self.report_usage.then(usage),
            ..Default::default()
        })
    }
}

fn harness(store: Store, failed: bool, report_usage: bool) -> Harness {
    Harness::new(
        store,
        Arc::new(Model {
            failed,
            report_usage,
        }),
        ToolRegistry::new(),
        HarnessConfig {
            model: "scripted/model".into(),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn final_reply_usage_is_durable_without_an_extra_transaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("usage")?;
    let engine = harness(store.clone(), false, true);
    let before = store.storage_stats()?;
    let run = engine
        .prompt(&session.id, "hello", RunOptions::default())
        .await?;
    let after = store.storage_stats()?;
    assert_eq!(run.status, "completed");
    assert_eq!(run.usage, Some(usage()));
    assert_eq!(
        after.chat_transaction_count - before.chat_transaction_count,
        2
    );
    assert_eq!(
        after.serving_transaction_count - before.serving_transaction_count,
        1
    );
    assert_eq!(
        after.catalog_transaction_count - before.catalog_transaction_count,
        0
    );
    let records = store.request_usage()?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, RequestKind::Main);
    assert_eq!(records[0].usage, usage());
    let contributions = store.reported_message_tokens(&session.id, 0..=i64::MAX)?;
    assert_eq!(contributions.len(), 2);
    assert_eq!(contributions[1].tokens, Some(usage().output_tokens));
    store.serving_wipe()?;
    assert_eq!(store.request_usage()?, records);
    drop(engine);
    drop(store);
    assert_eq!(Store::read_request_usage_data_dir(dir.path())?, records);
    Ok(())
}

#[tokio::test]
async fn failed_and_cancelled_requests_record_partial_usage_without_assistant_messages()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    for report_usage in [true, false] {
        let session = store.create_session("failure")?;
        let engine = harness(store.clone(), true, report_usage);
        let run = engine
            .prompt(&session.id, "hello", RunOptions::default())
            .await?;
        assert_eq!(run.status, "failed");
        assert!(
            store
                .messages(&session.id)?
                .iter()
                .all(|m| m.role != Role::Assistant)
        );
        let records: Vec<_> = store
            .request_usage()?
            .into_iter()
            .filter(|r| r.session_id == session.id)
            .collect();
        assert_eq!(records.len(), 1);
        assert!(records[0].failed);
        assert_eq!(
            records[0].usage,
            if report_usage {
                usage()
            } else {
                Usage::default()
            }
        );
    }

    struct Hangs(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl Provider for Hangs {
        async fn generate(
            &self,
            _: ModelRequest,
            _: StreamCallback,
            _: CancellationToken,
        ) -> Result<ModelResponse> {
            let mut record = RequestUsage::new("scripted", "model");
            record.usage = usage();
            record.failed = true;
            assert!(record_request_usage(record));
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let session = store.create_session("cancelled")?;
    let started = Arc::new(tokio::sync::Notify::new());
    let engine = Harness::new(
        store.clone(),
        Arc::new(Hangs(started.clone())),
        ToolRegistry::new(),
        HarnessConfig {
            model: "scripted/model".into(),
            ..Default::default()
        },
    );
    let task = tokio::spawn({
        let engine = engine.clone();
        let sid = session.id.clone();
        async move { engine.prompt(&sid, "hello", RunOptions::default()).await }
    });
    started.notified().await;
    assert!(engine.cancel(&session.id));
    let cancelled = task.await??;
    assert_eq!(cancelled.status, "cancelled");
    assert!(
        store
            .request_usage()?
            .iter()
            .any(|r| r.session_id == session.id && r.failed)
    );
    Ok(())
}

#[tokio::test]
async fn child_cleanup_and_forks_preserve_original_billed_rows_and_archive_reads() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let root = store.create_session("root")?;
    let child = store.create_session_with_parent("child", Default::default(), Some(&root.id))?;
    let engine = harness(store.clone(), false, true);
    engine
        .prompt(&child.id, "hello", RunOptions::default())
        .await?;
    let original = store.request_usage()?;
    assert_eq!(original.len(), 1);
    let fork = store.fork(&child.id, "fork")?;
    assert_eq!(store.request_usage()?, original);
    store.delete_session(&fork.id)?;
    store.delete_session_preserving_effects(&child.id)?;
    assert_eq!(store.request_usage()?, original);
    drop(engine);
    let chat = store.chat_path(&root.id)?.unwrap();
    assert!(store.archive_chat(&root.id)?);
    assert!(!chat.exists());
    let archive = std::path::PathBuf::from(format!("{}.zst", chat.display()));
    let bytes = std::fs::read(&archive)?;
    assert_eq!(Store::read_request_usage_data_dir(dir.path())?, original);
    assert_eq!(std::fs::read(&archive)?, bytes);
    assert!(!chat.exists());
    Ok(())
}
