//! MCP servers over the host API: live list, OAuth sign-in, header secrets, whole-entry `config.set`.
use super::*;

#[allow(dead_code)]
#[path = "../../../../bubblepaw-mcp/tests/oauth/fake.rs"]
pub(super) mod fake;

fn secrets_text(root: &Path) -> String {
    std::fs::read_to_string(root.join("data/auth/mcp-notes.json")).unwrap_or_default()
}
fn entry(url: &str, enabled: bool, oauth: bool) -> Value {
    json!({"url": url, "enabled": enabled, "oauth": oauth, "startup_timeout_secs": 5, "call_timeout_secs": 5})
}
async fn complete_auth(host: &mut StdioHost, fake: &fake::Fake) -> Value {
    let started = host.ok("mcp.auth.start", json!({"server": "notes"})).await;
    let (redirect, state) = fake.approve(started["url"].as_str().unwrap(), "code-1");
    host.ok(
        "mcp.auth.complete",
        json!({"server": "notes", "redirect_url": format!("{redirect}?code=code-1&state={state}")}),
    )
    .await
}

#[tokio::test]
async fn mcp_sign_in_header_secrets_and_entry_updates_keep_tokens_secret() {
    const VALUE: &str = "synthetic-header-secret-for-this-fixture";
    let (one, two) = (fake::Fake::spawn().await, fake::Fake::spawn().await);
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("config.toml");
    std::fs::write(&file, format!("{CONFIG}[mcp.servers.notes]\nurl='{}'\noauth=true\nstartup_timeout_secs=5\ncall_timeout_secs=5\n", one.url())).unwrap();
    let secrets = root.path().join("data/auth/mcp-notes.json");
    let mut host = start_host(root.path(), &[]);

    let notes = &host.ok("mcp.servers.list", json!({})).await["servers"][0];
    assert!(
        notes["name"] == "notes"
            && notes["transport"] == "http"
            && notes["auth"]["state"] == "needs_sign_in"
    );
    let status = complete_auth(&mut host, &one).await;
    assert!(
        status["auth"]["state"] == "signed_in"
            && status["state"] == "running"
            && status["tool_count"] == 2
    );
    host.wait_notification(|n| {
        n["method"] == "mcp.server"
            && n["params"]["auth"]["state"] == "signed_in"
            && n["params"]["state"] == "running"
    })
    .await;
    assert!(secrets.exists());

    let visible = format!(
        "{}{}{}{}",
        host.ok("config.get", json!({})).await,
        std::fs::read_to_string(&file).unwrap(),
        host.ok("mcp.servers.list", json!({})).await,
        serde_json::to_string(&host.notifications).unwrap()
    );
    assert!(
        one.issued()
            .iter()
            .all(|tok| !visible.contains(tok.as_str()))
    );
    assert_eq!(
        host.ok("mcp.auth.sign_out", json!({"server": "notes"}))
            .await["auth"]["state"],
        "needs_sign_in"
    );
    assert!(!secrets.exists());

    let h = host
        .ok(
            "mcp.headers.set",
            json!({"server": "notes", "header": "X-Api-Key", "value": VALUE}),
        )
        .await;
    assert!(h["headers"] == json!(["X-Api-Key"]) && secrets_text(root.path()).contains(VALUE));
    assert!(
        host.call(
            "mcp.headers.set",
            json!({"server": "notes", "header": "Host", "value": VALUE})
        )
        .await["error"]
            .is_object()
    );
    assert!(
        !host
            .ok("mcp.servers.list", json!({}))
            .await
            .to_string()
            .contains(VALUE)
    );

    host.ok(
        "config.set",
        json!({"key": "mcp.servers.notes", "value": {"command": "unused", "enabled": false}}),
    )
    .await;
    let st = &host.ok("mcp.servers.list", json!({})).await["servers"][0];
    assert!(
        st["transport"] == "stdio"
            && st["enabled"] == false
            && st["state"] == "stopped"
            && secrets_text(root.path()).contains(VALUE)
    );

    host.ok(
        "config.set",
        json!({"key": "mcp.servers.notes", "value": entry(&one.url(), true, true)}),
    )
    .await;
    complete_auth(&mut host, &one).await;
    assert!(
        secrets_text(root.path()).contains("access_token")
            && secrets_text(root.path()).contains(VALUE)
    );

    host.ok(
        "config.set",
        json!({"key": "mcp.servers.notes", "value": entry(&two.url(), true, true)}),
    )
    .await;
    let after = secrets_text(root.path());
    assert!(!after.contains("access_token") && after.contains(VALUE));

    let before = std::fs::read(&file).unwrap();
    let bad = json!({"key": "mcp.servers.notes", "value": {"command": "x", "url": "http://127.0.0.1:1/mcp"}});
    assert!(
        host.call("config.set", bad).await["error"].is_object()
            && std::fs::read(&file).unwrap() == before
    );

    host.ok(
        "config.set",
        json!({"key": "mcp.servers.notes", "value": null}),
    )
    .await;
    assert!(
        !secrets.exists()
            && host.ok("mcp.servers.list", json!({})).await["servers"] == json!([])
            && !std::fs::read_to_string(&file).unwrap().contains("notes")
    );
    host.stop().await;
}
