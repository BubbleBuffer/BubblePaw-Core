//! Uploaded files are stored as file blocks and older text envelopes read as the same blocks.
use super::*;
use bubblepaw_core::{ContentBlock, InputFileRef, InputKind, Message, MessageInput};

fn file(id: &str, inline: &str) -> InputFileRef {
    InputFileRef {
        id: id.into(),
        name: format!("{id}.txt"),
        size: inline.len() as u64,
        path: format!(".run/attachments/s/{id}/{id}.txt"),
        url: format!("/api/sessions/s/attachments/{id}"),
        text: true,
        inline: Some(inline.into()),
        omitted: None,
    }
}

fn old_envelope(files: &[InputFileRef]) -> String {
    format!(
        "\n\n<BubblePawAttachments>\n{}\n</BubblePawAttachments>",
        json!({ "files": files })
    )
}

fn blocks(files: &[InputFileRef]) -> Vec<ContentBlock> {
    let mut blocks = vec![ContentBlock::Text {
        text: "look".into(),
    }];
    blocks.extend(files.iter().cloned().map(ContentBlock::file));
    blocks
}

#[tokio::test]
async fn file_blocks_and_legacy_envelopes_round_trip_in_messages_and_queued_inputs() -> Result<()> {
    let big = "猫\n".repeat(3000);
    let files = [file("small", "hi"), file("big", &big)];
    let legacy = format!("look{}", old_envelope(&files));
    let expected = blocks(&files);
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("chat.db");
    let store = Store::open(&path)?;
    let sid = store.create_session("files")?.id;
    store.store_attachment(&sid, "big", "{\"id\":\"big\"}", big.as_bytes())?;

    let mut written = stored_message(&sid, "written", Role::User, "");
    written.content = expected.clone();
    let old = stored_message(&sid, "old", Role::User, &legacy);
    let assistant = stored_message(&sid, "assistant", Role::Assistant, &legacy);
    store.append_batch(&[written, old, assistant])?;
    let chat = store.chat_path(&sid)?.unwrap();
    store.idle_checkpoint()?;

    let conn = Connection::open(&chat)?;
    let raw_written: String = conn.query_row(
        "SELECT data FROM messages WHERE message_id='written'",
        [],
        |r| r.get(0),
    )?;
    assert!(!raw_written.contains("BubblePawAttachments") && !raw_written.contains(&big));
    let read = store.messages(&sid)?;
    assert_eq!(read[0].content, expected);
    assert_eq!(read[1].content, expected);
    assert_eq!(read[1].text(), legacy);
    assert_eq!(read[2].files().count(), 0);

    // Queued file inputs (blocks and legacy envelope) expand into matching user messages.
    let new = store.queue(
        &sid,
        InputKind::Followup,
        MessageInput::from(expected.clone()),
    )?;
    let queued_old = store.queue(&sid, InputKind::Followup, &legacy)?;
    let queued = store.queued_inputs(&sid)?;
    assert_eq!(queued[0].id, new.id);
    assert_eq!(queued[0].content, expected);
    assert_eq!(queued[1].id, queued_old.id);
    assert_eq!(queued[1].content, expected);
    input_harness(&store)
        .resume(&sid, Default::default())
        .await?;
    let users: Vec<_> = store
        .messages(&sid)?
        .into_iter()
        .filter(|m| m.role == Role::User)
        .collect();
    assert_eq!(users[2].content, expected);
    assert_eq!(users[3].content, expected);

    // Request bytes match equivalent plain text.
    let mut with_blocks = stored_message("s", "blocks", Role::User, "");
    with_blocks.content = blocks(&files[..1]);
    let mut as_text = stored_message("s", "blocks", Role::User, "");
    as_text.set_text(with_blocks.text().into_owned());
    let bytes = |m: Message| {
        bubblepaw_core::prepared_request_bytes(&bubblepaw_core::ModelRequest {
            messages: vec![m],
            ..Default::default()
        })
        .unwrap()
    };
    assert_eq!(bytes(with_blocks), bytes(as_text));
    Ok(())
}
