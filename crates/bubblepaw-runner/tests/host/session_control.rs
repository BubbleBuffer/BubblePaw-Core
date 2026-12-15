//! Shared session control: one slash command, one behaviour, on stdio and web.
use crate::common::stdio_bin;
use anyhow::Result;
use bubblepaw_runner::session_control::SlashCommand;
use serde_json::json;

#[test]
fn slash_commands_parse_only_whole_commands() {
    for (raw, expected) in [
        ("/rename Ship it", Some(SlashCommand::Rename("Ship it"))),
        ("/rewind msg-7", Some(SlashCommand::Rewind("msg-7"))),
        ("/compact", Some(SlashCommand::Compact(None))),
        (
            "/compact keep the plan",
            Some(SlashCommand::Compact(Some("keep the plan"))),
        ),
        ("/reload work", Some(SlashCommand::Reload(Some("work")))),
        ("/renamed title", None),
        ("/reload a b", None),
        ("please /compact", None),
    ] {
        assert_eq!(SlashCommand::parse(raw), expected, "{raw}");
    }
    assert!(
        !SlashCommand::Reload(None).needs_session() && SlashCommand::Compact(None).needs_session()
    );
}

#[tokio::test]
async fn session_bound_to_another_workspace_is_refused_over_stdio() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (served, bound, data) = (
        root.path().join("served"),
        root.path().join("bound"),
        root.path().join("data"),
    );
    std::fs::create_dir(&served)?;
    std::fs::create_dir(&bound)?;
    let args = ["--provider", "demo", "--no-auto-summarize"];

    let mut owner = stdio_bin(&bound, &data, &args, &[]);
    let session = owner.open(json!({"title":"bound"})).await;
    owner.stop().await;

    let mut host = stdio_bin(&served, &data, &args, &[]);
    for (method, params) in [
        (
            "run.start",
            json!({"session_id": session, "text": "/rename Stolen"}),
        ),
        ("run.cancel", json!({"session_id": session})),
    ] {
        let res = host.call(method, params).await;
        assert!(
            res.get("error").is_some() && res.to_string().contains("another workspace"),
            "{method}: {res}"
        );
    }
    host.stop().await;
    Ok(())
}
