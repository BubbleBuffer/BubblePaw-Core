//! Synthetic extension RPC -> authoritative SQLite artifact lifecycle audit.
use anyhow::{Result, ensure};
use bubblepaw_core::*;
use bubblepaw_runner::provider::{ExtensionConfig, extension_provider};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

const DATE: &str = "2026-10-13T00:00:00Z";
fn opts(cold: bool) -> StoreOptions {
    let (tail, max) = if cold { (0, 0) } else { (10, u32::MAX) };
    StoreOptions {
        archive_after_days: 0,
        cold_tail_messages: tail,
        cold_min_messages: max,
        cold_min_bytes: if cold { 0 } else { u64::MAX },
        ..Default::default()
    }
}
fn msg_row(path: &Path, id: &str) -> Result<Value> {
    Ok(serde_json::from_str(&Connection::open(path)?.query_row(
        "SELECT data FROM messages WHERE message_id=?1",
        [id],
        |r| r.get::<_, String>(0),
    )?)?)
}
fn assert_exact(messages: &[Message], baseline: &[u8], sig: &str, red: &str) -> Result<()> {
    ensure!(messages.len() == 41);
    let st = messages[1].provider_state.as_ref().unwrap();
    ensure!(
        serde_json::to_vec(st)? == baseline
            && st["content"][0]["signature"].as_str().unwrap().as_bytes() == sig.as_bytes()
            && st["content"][1]["data"].as_str().unwrap().as_bytes() == red.as_bytes()
    );
    Ok(())
}

#[tokio::test]
async fn extension_opaque_bytes_survive_sqlite_reopen_cold_archive_export_and_reimport()
-> Result<()> {
    let dir = tempfile::tempdir()?;
    let (sig, red) = (
        "signature+/==雪\nπ🐾".repeat(900),
        "opaque+/==猫\n\r\tπ".repeat(900),
    );
    let native = json!({"adapter":"anthropic-messages","_bubblepaw_origin":{"provider_kind":"anthropic-messages","model":"direct-model","source":"native"}, "content":[{"type":"thinking","thinking":"Plan 猫\nπ 🐾","signature":sig,"unknown":{"future":[true,null,7],"signed_zero":-0.0}},{"type":"redacted_thinking","data":red,"opaque":{"keep":"雪"}}]});
    let baseline = serde_json::to_vec(&native)?;
    let fixture_state = dir.path().join("provider-state.json");
    std::fs::write(&fixture_state, &baseline)?;
    let provider = extension_provider(ExtensionConfig {
        id: "fake".into(),
        command: env!("CARGO_BIN_EXE_bubblepaw-fake-extension").into(),
        args: vec![format!("--provider-state-file={}", fixture_state.display())],
        cwd: Some(dir.path().into()),
        ..Default::default()
    });
    let mut store = Store::open_with_options(dir.path().join("data"), opts(false))?;
    let session = store.create_session("opaque audit")?;
    let mut messages: Vec<_> = (0..41)
        .map(|i| Message {
            id: format!("extension-artifact-{i}"),
            session_id: session.id.clone(),
            role: if i % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            },
            content: text_blocks("Synthetic history 猫 π 🐾\n".repeat(240)),
            created_at: DATE.into(),
            ..Default::default()
        })
        .collect();
    let mut prompt = messages[0].clone();
    prompt.content = text_blocks(format!("text {}", messages[1].text()));
    let req = ModelRequest {
        model: "direct-model".into(),
        session_id: session.id.clone(),
        messages: vec![prompt],
        ..Default::default()
    };
    let resp = provider
        .generate(req, Arc::new(|_| {}), CancellationToken::new())
        .await?;
    (
        messages[1].content,
        messages[1].tool_calls,
        messages[1].provider_state,
    ) = (text_blocks(resp.text), resp.tool_calls, resp.provider_state);
    store.append_batch(&messages)?;

    let path = store.chat_path(&session.id)?.unwrap();
    let row = msg_row(&path, &messages[1].id)?;
    ensure!(row["_provider_state_blob"].is_string() && row["provider_state"].is_null());
    store.idle_checkpoint()?;
    drop(store);
    store = Store::open_with_options(dir.path().join("data"), opts(false))?;
    assert_exact(&store.messages(&session.id)?, &baseline, &sig, &red)?;

    store.save_context_checkpoint(&ContextCheckpoint {
        id: "cp".into(),
        session_id: session.id.clone(),
        through_message_id: messages[37].id.clone(),
        model: "m".into(),
        summary: "s".into(),
        files_touched: vec![],
        created_at: DATE.into(),
        usage: None,
    })?;
    ensure!(store.compress_cold_messages_with_options(&session.id, opts(true))? > 0);
    ensure!(msg_row(&path, &messages[1].id)?["_row_codec"] == "zstd-dict-v1");
    assert_exact(&store.messages(&session.id)?, &baseline, &sig, &red)?;

    ensure!(store.archive_chat(&session.id)?);
    let archive = path.with_extension("db.zst");
    ensure!(!path.exists() && archive.exists());
    let mut arch_export = Vec::new();
    Store::export_data_dir_jsonl(dir.path().join("data"), &session.id, &mut arch_export)?;
    ensure!(!path.exists() && archive.exists());
    let mut imported_msgs: Vec<Message> = std::str::from_utf8(&arch_export)?
        .lines()
        .map(|l| {
            serde_json::from_value(serde_json::from_str::<Value>(l)?["message"].clone())
                .map_err(Into::into)
        })
        .collect::<Result<_>>()?;
    assert_exact(&imported_msgs, &baseline, &sig, &red)?;

    let target = tempfile::tempdir()?;
    let imported = Store::open_with_options(target.path(), opts(false))?;
    let is = imported.create_session("reimport")?;
    for m in &mut imported_msgs {
        m.session_id.clone_from(&is.id);
    }
    imported.append_batch(&imported_msgs)?;
    assert_exact(&imported.messages(&is.id)?, &baseline, &sig, &red)?;
    provider.close_session(&session.id).await?;
    Ok(())
}
