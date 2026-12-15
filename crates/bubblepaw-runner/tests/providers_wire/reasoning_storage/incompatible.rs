use super::*;

async fn incompatible(kind: Kind, foreign_kind: bool) -> Result<()> {
    let source = fixture(kind).await?;
    let original = history(&source, kind, "synthetic-filter").await?;
    let target_kind = if foreign_kind { kind.other() } else { kind };
    let target = fixture(target_kind).await?;
    let before = digest(&serde_json::to_value(&original)?)?;
    let mut request = request(target_kind, original.clone());
    if !foreign_kind {
        request.model = kind.other_model().into();
    }
    let bytes = send(&target, request).await?;
    ensure!(
        opaque_wire(target_kind, &bytes)?
            .as_array()
            .unwrap()
            .is_empty(),
        "foreign opaque blocks reached wire"
    );
    let body = String::from_utf8(bytes)?;
    for marker in [
        "signature+/==",
        "cipher+/==",
        "redacted+/==",
        "chat-reasoning+/==",
    ] {
        ensure!(!body.contains(marker), "foreign opaque fields reached wire");
    }
    ensure!(
        before == digest(&serde_json::to_value(original)?)?,
        "filter changed canonical data"
    );
    Ok(())
}

#[tokio::test]
async fn incompatible_wrapper_state_is_omitted() -> Result<()> {
    for (label, kind, foreign) in [
        ("responses_to_messages foreign", Kind::Responses, true),
        ("messages_to_responses foreign", Kind::Messages, true),
        ("chat_to_responses foreign", Kind::Chat, true),
        ("responses known model mismatch", Kind::Responses, false),
        ("messages known model mismatch", Kind::Messages, false),
        ("chat known model mismatch", Kind::Chat, false),
    ] {
        incompatible(kind, foreign)
            .await
            .map_err(|error| anyhow::anyhow!("{label}: {error:#}"))?;
    }
    Ok(())
}
