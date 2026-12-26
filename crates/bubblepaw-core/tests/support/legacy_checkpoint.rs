#![allow(dead_code)]
//! SQL seeding of legacy context checkpoint rows for the tests that still read,
//! upgrade or retain them after the checkpoint writer was removed.
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub fn insert_context_checkpoint<T: Serialize>(conn: &Connection, checkpoint: &T) -> Result<()> {
    let mut value = serde_json::to_value(checkpoint)?;
    let session = value["session_id"]
        .as_str()
        .context("checkpoint session")?
        .to_owned();
    let id = value["id"].as_str().context("checkpoint id")?.to_owned();
    let through = value["through_message_id"]
        .as_str()
        .context("checkpoint cutoff")?
        .to_owned();
    // Preserve the previous summary before replacing the latest pointer.
    let previous: Option<String> = conn
        .query_row(
            "SELECT data FROM context_checkpoints WHERE session_id=?1",
            [&session],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        let previous: serde_json::Value = serde_json::from_str(&previous)?;
        let old_id = previous["id"].as_str().context("previous checkpoint id")?;
        if let Some(hash) = previous.get("_summary_blob").and_then(|hash| hash.as_str()) {
            conn.execute(
                "INSERT OR IGNORE INTO context_checkpoint_versions(id,session_id,summary_hash) VALUES(?1,?2,?3)",
                params![old_id, session, hash],
            )?;
        } else {
            let summary = previous["summary"].as_str().unwrap_or_default();
            archive_summary(conn, old_id, &session, summary)?;
        }
    }
    let summary = value["summary"].as_str().context("checkpoint summary")?;
    let hash = archive_summary(conn, &id, &session, summary)?;
    value["summary"] = serde_json::Value::String(String::new());
    value["_summary_blob"] = serde_json::Value::String(hash);
    let seq: i64 = conn.query_row(
        "SELECT seq FROM messages WHERE session_id=?1 AND message_id=?2",
        params![session, through],
        |row| row.get(0),
    )?;
    conn.execute(
        "INSERT INTO context_checkpoints(session_id,id,through_message_seq,data) VALUES(?1,?2,?3,?4) ON CONFLICT(session_id) DO UPDATE SET id=excluded.id,through_message_seq=excluded.through_message_seq,data=excluded.data",
        params![
            session,
            id,
            seq,
            serde_json::to_string(&value)?
        ],
    )?;
    Ok(())
}

fn archive_summary(conn: &Connection, id: &str, session: &str, summary: &str) -> Result<String> {
    let hash = hex_lower(Sha256::digest(summary.as_bytes()));
    conn.execute(
        "INSERT OR IGNORE INTO blobs(hash,raw_bytes,data) VALUES(?1,?2,?3)",
        params![
            hash,
            summary.len() as i64,
            zstd_raw_frame(summary.as_bytes())
        ],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO context_checkpoint_versions(id,session_id,summary_hash) VALUES(?1,?2,?3)",
        params![id, session, hash],
    )?;
    Ok(hash)
}

fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for byte in bytes.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A valid zstd frame whose payload is one or more raw (uncompressed) blocks.
fn zstd_raw_frame(bytes: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0x50];
    let mut chunks = bytes.chunks(128 * 1024).peekable();
    if chunks.peek().is_none() {
        frame.extend_from_slice(&[1, 0, 0]);
        return frame;
    }
    while let Some(chunk) = chunks.next() {
        let header = ((chunk.len() as u32) << 3) | u32::from(chunks.peek().is_none());
        frame.extend_from_slice(&header.to_le_bytes()[..3]);
        frame.extend_from_slice(chunk);
    }
    frame
}
