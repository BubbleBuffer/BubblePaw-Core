use super::*;

#[tokio::test]
async fn concise_summary_output_is_preserved_without_a_cosmetic_format_retry() {
    for (text, title) in [
        (
            "Observed exit 2 [source-m2/call-c2].\nOpen: verify persistence.",
            "Observed exit 2 [source-m2/call-c2].",
        ),
        (
            "  # Valid heading\nBody with exact IDs.\n  ",
            "Valid heading",
        ),
    ] {
        let s = serve(vec![chat(text)]);
        let res = models(&s).summarize(summary()).await.unwrap();
        assert_eq!(
            (
                res.title.as_str(),
                res.summary.as_str(),
                res.usage.input_tokens
            ),
            (title, text, 17)
        );
        assert_eq!(
            (res.reasoning.as_deref(), s.requests.lock().unwrap().len()),
            (Some("trace"), 1)
        );
    }
    let long = "測".repeat(500);
    let res = models(&serve(vec![chat(&long)]))
        .summarize(summary())
        .await
        .unwrap();
    assert_eq!((res.title.chars().count(), res.summary), (120, long));
}

#[tokio::test]
async fn recorded_protocol_replies_and_attempted_actions_are_not_episode_memory() {
    for text in [
        "\n\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"js\">",
        "```javascript\nconst r = await tools.poll({handle:'process:pending'});\nreturn r;\n```",
        "{\"name\":\"read\",\"arguments\":{\"path\":\"source.rs\"}}",
        "# \nThe title is empty.",
        "# Heading only",
    ] {
        let s = serve(vec![chat(text)]);
        let err = models(&s).summarize(summary()).await.unwrap_err();
        assert!(err.to_string().contains("invalid episode memory"));
        let u = ProviderError::of(&err).unwrap().usage.as_ref().unwrap();
        assert_eq!(
            (
                u.input_tokens,
                u.output_tokens,
                s.requests.lock().unwrap().len()
            ),
            (17, 4, 1)
        );
    }
    let ok =
        "The provider emitted `<｜DSML｜ calls>` as text; no tool ran. Open: inspect the response.";
    assert_eq!(
        models(&serve(vec![chat(ok)]))
            .summarize(summary())
            .await
            .unwrap()
            .summary,
        ok
    );
}

#[tokio::test]
async fn embedded_markup_after_prose_is_rejected_and_traced_with_its_reason() {
    let lead = "Step 2 verified (11 tests OK). Now step 3.\n\n";
    for (shape, reason) in [
        (
            "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"js\">",
            "tool_protocol_output",
        ),
        (
            "<tool_call>{\"name\":\"read\"}</tool_call>",
            "tool_protocol_output",
        ),
        (
            "*** Begin Patch\n*** Update File: a.py\n*** End Patch",
            "tool_protocol_output",
        ),
        (
            "Tool call call_00_Zq3n (js) arguments:\n{\"code\":\"1\"}",
            "transcript_output",
        ),
        (
            "[tool output call-id, 40 chars, ok]\nresult",
            "transcript_output",
        ),
        (
            "[9553d768-b8f4-45cb-998d-d837aeebd392 Assistant]\nNext.",
            "transcript_output",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (path, trace) = open_trace(dir.path());
        let s = serve(vec![chat(&format!("{lead}{shape}"))]);
        let err = models_with(&s, Some(trace.clone()))
            .summarize(summary())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid episode memory"),
            "{shape}: {err}"
        );
        trace.flush(Duration::from_secs(2)).unwrap();
        let failed: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["record"].clone())
            .filter(|r| r["metrics"]["event"] == "episode_model_output_failed")
            .collect();
        assert_eq!(
            (failed.len(), failed[0]["metrics"]["reason"].as_str()),
            (1, Some(reason)),
            "{shape}"
        );
    }
}

#[tokio::test]
async fn markup_quoted_in_a_fence_or_code_span_remains_valid_evidence() {
    let fenced = "# Provider fault\n```\n<｜｜DSML｜｜ calls>\n```\nOpen: retry.";
    assert_eq!(
        models(&serve(vec![chat(fenced)]))
            .summarize(summary())
            .await
            .unwrap()
            .summary,
        fenced
    );
    let inline = "Patched `count.py` with `*** Begin Patch` and `Tool call ID: x`.\n~~~text\n[tool output call-id, 40 chars, error]\n~~~\nOpen: none.";
    assert_eq!(
        models(&serve(vec![chat(inline)]))
            .summarize(summary())
            .await
            .unwrap()
            .summary,
        inline
    );
    assert!(
        models(&serve(vec![chat("Next:\n```\n<｜｜DSML｜｜ calls>")]))
            .summarize(summary())
            .await
            .is_err()
    );
}
