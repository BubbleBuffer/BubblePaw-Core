use super::*;
use bubblepaw_core::{ApprovalMode, ApprovalPolicy, Decision, EventKind};
use std::time::Duration;

#[tokio::test]
async fn cmd_tag_environments_background_wake_cancel_and_resource_recovery() {
    let f = Fixture::build(false);
    f.eval(r#"const r = await tools.exec({command:cmd`rg -e ${"O'B\"$()`\n雪"} ${0} ${false}`}); text(JSON.stringify(r.command)); try { cmd`p ${null}`; } catch(e) { text(e.message); }"#).await;
    let outs = f.store.outputs(&f.session, 10).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(outs[0].output["text"].as_str().unwrap()).unwrap(),
        json!({"parts":["rg -e "," "," ",""],"values":["O'B\"$()`\n雪","0","false"]})
    );
    assert!(
        outs[1].output["text"]
            .as_str()
            .unwrap()
            .contains("cmd substitutions")
    );

    f.eval("await tools.environments({action:'create',environment:'monitor'}); state.secret=5;")
        .await;
    assert_eq!(
        f.cell_input(json!({"environment":"monitor","code":"return typeof state.secret;"}))
            .await,
        "undefined"
    );
    let bg = json!({"maxOutputTokens":256,"code":"const w=await wait({ms:60000}); state.complete='x '.repeat(24000); return {w:w.status,body:state.complete};"});
    f.harness
        .start(&f.session, bg.to_string(), RunOptions::default())
        .unwrap();
    f.until(|s| s["time_waiting"] == 1).await;
    f.harness.steer(&f.session, "background it").unwrap();
    assert!(f.registry.interrupt_waits(&f.session) > 0);
    f.harness.wait_for_idle(&f.session).await.unwrap();
    assert!(f.env()["status"] == "background");
    assert_budget(&f.last_tool(), 256);
    let exec_id = f.env()["execution_id"].clone();
    f.manager
        .control(&f.session, json!({"action":"wake","environment":"main"}))
        .unwrap();
    f.until(|s| s["status"] == "idle").await;
    let insp = f.cell_input(json!({"environment":"monitor","code":"await tools.environments({action:'inspect',environment:'main'})"})).await;
    assert!(insp["result"]["truncated"] == true && insp["result_execution_id"] == exec_id);

    f.harness
        .start(
            &f.session,
            json!({"code":"await wait({ms:60000});"}).to_string(),
            RunOptions::default(),
        )
        .unwrap();
    f.until(|s| s["waiting"] == 1).await;
    assert!(f.harness.cancel(&f.session));
    f.harness.wait_for_idle(&f.session).await.unwrap();
    f.until(|s| s["status"] == "idle").await;
    assert!(
        f.eval("return 'ok';").await == "ok"
            && f.last_tool()
                .contains("state reset (previous failed/cancelled cell)")
    );

    for code in [
        "wait({ms:60000}); await Promise.resolve(); while(true){}",
        "state.huge = new Array(20000000).fill('allocation');",
    ] {
        tokio::time::timeout(Duration::from_secs(8), async {
            assert!(!f.err(code).await.is_empty());
        })
        .await
        .unwrap();
        f.until(|s| s["status"] == "idle").await;
    }
    assert_eq!(f.eval("return 'recovered';").await, "recovered");
    f.close().await;
}

#[tokio::test]
async fn native_tools_edit_approval_and_console_budgets() {
    let f = Fixture::build(true);
    assert!(
        f.err("await tools.read({path:42});")
            .await
            .contains("/path")
    );
    let rt = f
        .eval(
            "return await tools.edit({path:'report.txt',old_string:'capture me',new_string:'keep me'});",
        )
        .await;
    assert!(
        rt["replacements"] == 1
            && std::fs::read_to_string(f._root.path().join("report.txt")).unwrap() == "keep me"
    );

    let mut policy = ApprovalPolicy::default();
    for tool in ["edit", "exec"] {
        policy.tools.insert(tool.into(), ApprovalMode::Ask);
    }
    for (code, is_exec) in [
        (
            "try{return await tools.edit({path:'report.txt',old_string:'keep me',new_string:'approved'});}catch(e){return {error:e.message};}",
            false,
        ),
        (
            "try{return await tools.exec({command:'echo ok > bg.txt',background:true});}catch(e){return {error:e.message};}",
            true,
        ),
    ] {
        for decision in [
            Decision::Deny {
                reason: Some("no".into()),
            },
            Decision::Approve { note: None },
        ] {
            let denied = matches!(decision, Decision::Deny { .. });
            let mut events = f.harness.subscribe();
            f.harness
                .start(
                    &f.session,
                    json!({"code":code}).to_string(),
                    RunOptions {
                        approval: Some(policy.clone()),
                        ..Default::default()
                    },
                )
                .unwrap();
            let ap = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let EventKind::ApprovalRequested { approval } =
                        events.recv().await.unwrap().kind
                    {
                        break approval;
                    }
                }
            })
            .await
            .unwrap();
            f.harness.decide(&ap.id, decision).unwrap();
            f.harness.wait_for_idle(&f.session).await.unwrap();
            if is_exec {
                let msg = crate::test_support::last_tool(&f.store, &f.session);
                if denied {
                    assert!(
                        msg.into_text().contains("Denied")
                            && !f._root.path().join("bg.txt").exists()
                    );
                } else {
                    assert!(msg.into_text().contains("process:"));
                }
            } else {
                assert_eq!(
                    std::fs::read_to_string(f._root.path().join("report.txt")).unwrap(),
                    if denied { "keep me" } else { "approved" }
                );
            }
        }
    }

    let allow = ApprovalPolicy {
        confirm: ApprovalMode::Allow,
        ..Default::default()
    };
    for args in [
        json!({"command": "git reset --hard"}),
        json!({"command": "git push --force", "background": true}),
        json!({"command": "/bin/sh -c \"mkfs.x /dev/null\"", "background": true}),
    ] {
        let code =
            format!("try{{await tools.exec({args}); return 'ran';}}catch(e){{return e.message;}}");
        f.harness
            .prompt(
                &f.session,
                json!({"code": code}).to_string(),
                RunOptions {
                    approval: Some(allow.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(
            crate::test_support::last_tool(&f.store, &f.session)
                .into_text()
                .contains("Blocked by hardline rule")
        );
    }

    let cap = f
        .cell_input(json!({
            "code": "console.log('hi', {paw:1}); for(let i=0;i<400;i++) console.log('line',i); return 'ok';",
            "maxOutputTokens": 256
        }))
        .await;
    assert!(
        cap["logs"][0] == "hi {\"paw\":1}"
            && cap["logs"].as_array().unwrap().len()
                + cap["logs_omitted"].as_u64().unwrap() as usize
                == 401
    );
    assert_budget(&f.last_tool(), 256);
    f.close().await;
}
