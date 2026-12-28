use super::*;

#[tokio::test]
async fn paired_provider_keys_return_only_status() -> Result<()> {
    use bubblepaw_sdk::provider_keys::ProviderKeySource;
    let fixture = direct_fixture().await?;
    fixture
        .host
        .call(
            "config.set",
            json!({
                "key":"providers.key-fixture", "value": {
                    "kind":"chat-completions", "base_url":"https://example.invalid/v1",
                    "models":[{"id":"fixture"}]
                }
            }),
        )
        .await?;
    const KEY: &str = "synthetic-paired-provider-key-marker";
    let (connect, _) = fixture.pair("paired-key").await?;
    let client = Client::connect_remote(connect).await?;
    let status = client.provider_key_status("key-fixture").await?;
    assert_eq!(status.source, ProviderKeySource::None);
    assert!(!status.is_set);
    let saved = client.set_provider_key("key-fixture", KEY).await?;
    assert!(saved.applied);
    assert!(!saved.restart_needed);
    assert_eq!(saved.status.source, ProviderKeySource::Stored);
    assert!(saved.status.is_set);
    assert!(!format!("{saved:?}").contains(KEY));
    let local = fixture.host.provider_key_status("key-fixture").await?;
    assert_eq!(local, saved.status);
    let raw = client
        .call("providers.key.get", json!({"name":"key-fixture"}))
        .await?;
    assert_eq!(raw, json!({"source":"stored","is_set":true}));
    assert!(!raw.to_string().contains(KEY));
    let removed = client.remove_provider_key("key-fixture").await?;
    assert_eq!(removed.status.source, ProviderKeySource::None);
    assert!(!removed.status.is_set);
    client.close().await?;
    fixture.server.shutdown().await;
    fixture.host.close().await?;
    Ok(())
}
