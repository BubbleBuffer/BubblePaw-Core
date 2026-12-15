//! Scripted end-to-end acceptance of the control tools and client protocol.
use crate::common::{StdioHost, isolated_cmd, ok_stdout, stdio_bin};
use serde_json::{Value, json};

async fn wait_state(host: &mut StdioHost, session: &str, status: &str) -> Value {
    host.state_until(session, |s| {
        if status == "pending" {
            s["question"]["status"] == "pending"
        } else {
            s["runs"]
                .as_array()
                .is_some_and(|rs| rs.iter().any(|r| r["status"] == status))
        }
    })
    .await
}

#[tokio::test]
async fn stdio_child_and_root_questions_todo_cancel_and_unattended_script() {
    let root = tempfile::tempdir().unwrap();
    let base = [
        "--set",
        "agent.execution_mode='js'",
        "--provider",
        "demo",
        "--no-auto-summarize",
    ];
    let mut host = stdio_bin(root.path(), &root.path().join("data"), &base, &[]);
    let init = host.ok("initialize", json!({})).await;
    let features = init["features"].as_array().unwrap();
    assert!(
        features.iter().any(|f| f == "question.answer_child")
            && features.iter().any(|f| f == "child_events")
    );

    let parent = host.open(json!({"title": "question parent"})).await;
    let child = host
        .open(json!({"title": "question child", "parent_session_id": parent}))
        .await;
    host.ok("run.start", json!({"session_id": child, "text": "ask", "script": "await tools.todo({items:[{text:'check',status:'in_progress'}]}); return await tools.question({text:'Child colour?',options:['Blue','Green']});"})).await;
    let pending = wait_state(&mut host, &child, "pending").await;
    let qid = pending["question"]["id"].clone();
    assert_eq!(pending["todo"][0]["text"], "check");
    assert!(
        host.call(
            "question.answer",
            json!({"session_id": child, "question_id": qid, "text": "Green"})
        )
        .await["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Child questions must be answered")
    );
    assert_eq!(host.ok("question.answer_child", json!({"parent": parent, "child": child, "question_id": qid, "text": "Green with stripes"})).await, json!({"answered": true}));
    let completed = wait_state(&mut host, &child, "completed").await;
    assert!(
        completed["question"].is_null()
            && completed["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"][0]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Green with stripes")))
    );

    host.ok("run.start", json!({"session_id": child, "text": "cancel", "script": "return await tools.question({text:'Cancel?'});"})).await;
    let cqid = wait_state(&mut host, &child, "pending").await["question"]["id"].clone();
    host.ok("run.cancel", json!({"session_id": child})).await;
    wait_state(&mut host, &child, "cancelled").await;

    let replay = host
        .ok("events.after", json!({"session_id": parent, "after": 0}))
        .await;
    let projected: Vec<Value> = replay["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            (e["type"] == "child_run_state_changed" && e["child_session_id"] == child)
                || (e["type"] == "host_state_changed"
                    && e["value"]["child_session_id"] == child
                    && matches!(
                        e["key"].as_str(),
                        Some("child_question" | "child_question_answer")
                    ))
        })
        .cloned()
        .collect();
    assert_eq!(
        projected
            .iter()
            .filter(|e| e["type"] == "child_run_state_changed")
            .map(|e| e["state"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["running", "completed", "running", "cancelled"]
    );
    let qs: Vec<_> = projected
        .iter()
        .filter(|e| e["type"] == "host_state_changed")
        .collect();
    assert_eq!(
        qs.iter()
            .map(|e| e["value"]["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["pending", "answered", "pending", "cancelled"]
    );
    assert!(qs[1]["value"]["answer"] == "Green with stripes" && qs[3]["value"]["id"] == cqid);
    for ev in &projected {
        assert_eq!(
            host.wait_notification(
                |n| n["method"] == "event" && n["params"]["sequence"] == ev["sequence"]
            )
            .await,
            *ev
        );
    }

    let session = host.open(json!({"title": "root"})).await;
    host.ok("run.start", json!({"session_id": session, "text": "ask", "script": "return await tools.question({text:'Which?',options:['Blue']});"})).await;
    let rqid = wait_state(&mut host, &session, "pending").await["question"]["id"].clone();
    host.ok(
        "question.answer",
        json!({"session_id": session, "question_id": rqid, "text": "Blue"}),
    )
    .await;
    assert!(wait_state(&mut host, &session, "completed").await["question"].is_null());
    host.stop().await;

    let script = root.path().join("question.js");
    std::fs::write(
        &script,
        "return await tools.question({text:'Anyone available?'});",
    )
    .unwrap();
    let out = isolated_cmd(
        env!("CARGO_BIN_EXE_bubblepaw"),
        &root.path().join("home"),
        root.path(),
    )
    .args(base)
    .args([
        "--json",
        "--workspace",
        root.path().to_str().unwrap(),
        "--data-dir",
        root.path().join("data").to_str().unwrap(),
        "script",
        script.to_str().unwrap(),
    ])
    .output()
    .unwrap();
    assert!(String::from_utf8_lossy(&ok_stdout(out)).contains("no_user_available"));
}
