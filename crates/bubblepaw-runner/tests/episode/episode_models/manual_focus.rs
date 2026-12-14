use super::{EpisodeModels, Result, chat, models, serve, summary};

#[tokio::test]
async fn manual_focus_is_an_extra_summary_instruction_for_one_request() -> Result<()> {
    let provider = serve(vec![
        chat("# Episode\nExact decisions."),
        chat("# Episode\nExact decisions."),
    ])
    .await;
    let adapter = models(&provider, false);
    let mut focused = summary();
    focused.focus = Some("Preserve exact file paths and failed attempts".into());
    adapter.summarize(focused).await?;
    adapter.summarize(summary()).await?;
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .system_prompt
            .contains("Preserve exact file paths and failed attempts")
    );
    assert!(
        !requests[1]
            .system_prompt
            .contains("For this manual compaction")
    );
    assert!(requests.iter().all(|request| request.tools.is_empty()));
    Ok(())
}
