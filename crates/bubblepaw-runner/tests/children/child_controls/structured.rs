//! Structured child results use the ordinary tool dispatcher, including JS.
use super::*;

fn schema() -> Value {
    json!({"name":"answer","schema":{"type":"object","properties":{"answer":{"type":"integer"}},"required":["answer"],"additionalProperties":false}})
}
fn submit(value: Value) -> Step {
    Step::Js(
        String::new(),
        format!("return await tools.submit_result({value});"),
    )
}
fn declares_result(req: &ModelRequest) -> bool {
    assert!(req.output_schema.is_none());
    req.tools.iter().any(|t| {
        t.name == "submit_result"
            || (t.name == "js" && t.description.contains("tools.submit_result("))
    })
}

#[tokio::test]
async fn structured_result_validates_retries_replaces_and_clears() -> Result<()> {
    let steps = vec![
        Step::Text("not JSON".into()),
        submit(json!({"answer": "wrong"})),
        Step::Text("missing".into()),
        submit(json!({"answer": 8})),
        submit(json!({"answer": 9})),
        Step::Text("plain".into()),
    ];
    let f = Fixture::new(steps, Default::default())?;
    let child = f.start(json!({"task": "structured", "output_schema": schema()}))?;
    let failed = f.wait(&child).await?;
    let err = failed["error"].as_str().unwrap_or("");
    assert!(
        failed["status"] == "failed"
            && (err.contains("structured result") || err.contains("submit_result"))
    );
    let cid = sid(&child);
    f.send(json!({"sessionId": cid, "text": "try again"}))?;
    assert_eq!(f.wait(&child).await?["json"], json!({"answer": 8}));
    let mut rep = schema();
    rep["name"] = json!("replacement");
    rep["schema"]["properties"]["answer"]["minimum"] = json!(9);
    f.send(json!({"sessionId": cid, "text": "replace", "output_schema": rep}))?;
    assert_eq!(f.wait(&child).await?["json"], json!({"answer": 9}));
    f.send(json!({"sessionId": cid, "text": "plain", "output_schema": null}))?;
    let plain = f.wait(&child).await?;
    assert!(
        plain["status"] == "completed" && plain["text"] == "plain" && plain.get("json").is_none()
    );
    {
        let reqs = f.probe.requests.lock().unwrap();
        assert!(reqs.len() == 6 && reqs.iter().all(declares_result));
        assert!(
            reqs[2]
                .messages
                .iter()
                .any(|m| m.role == Role::Tool && m.is_error)
        );
        assert!(reqs[4].messages.iter().any(|m| {
            let t = m.text();
            t.contains("current definition") && t.contains("\"minimum\":9")
        }));
        assert!(
            reqs[5]
                .messages
                .iter()
                .any(|m| m.text().contains("This run has no output schema"))
        );
    }
    f.shutdown().await
}

#[tokio::test]
async fn oversized_json_and_reattach() -> Result<()> {
    let steps = vec![
        submit(json!({"answer": "x".repeat(70_000)})),
        submit(json!({"answer": 1})),
        submit(json!({"answer": 2})),
    ];
    let f = Fixture::new(steps, Default::default())?;
    let str_schema = json!({"name":"large","schema":{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}});
    let child =
        f.start(json!({"task": "large JSON", "output_schema": str_schema, "max_tool_calls": 0}))?;
    let res = f.wait(&child).await?;
    assert!(res["status"] == "failed" && res.get("json").is_none());
    assert!(
        res["error"].as_str().unwrap().contains("reply size limit")
            && res.to_string().len() <= 60 * 1024
    );
    let cid = sid(&child);
    f.send(json!({"sessionId": cid, "text": "continue", "output_schema": schema()}))?;
    assert_eq!(f.wait(&child).await?["json"], json!({"answer": 1}));

    let mgr = AgentTools::from_profiles(
        f.store.clone(),
        vec![f.manager.profile("read-only").unwrap().clone()],
    )?;
    assert_eq!(
        mgr.status(&f.owner.session_id, &json!({"sessionId": cid}))?["json"],
        json!({"answer": 1})
    );
    mgr.send(&f.owner, json!({"sessionId": cid, "text": "next"}))?;
    assert_eq!(
        mgr.wait(&f.owner.session_id, cid, Some(crate::eventually::wait_ms()))
            .await?["json"],
        json!({"answer": 2})
    );
    assert!(declares_result(&f.probe.requests.lock().unwrap()[2]));
    mgr.shutdown().await?;
    f.shutdown().await
}
