use super::*;

#[tokio::test]
async fn stdio_events_after_round_trip_and_gap_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("archive.sqlite");
    std::fs::write(temp.path().join("burst.txt"), "x".repeat(1024)).unwrap();
    let mut cmd = cli(temp.path(), &db);
    cmd.args(["--set", "agent.execution_mode='js'", "--read-only", "stdio"]);
    let (_child, mut i, mut o, sid) = open_stdio(cmd).await;
    send(&mut i, 1000, "session.state", json!({"session_id":sid})).await;
    let start = response(&mut o, 1000).await["seq"].as_u64().unwrap();
    let script = "for(let i=0;i<300;i++) await tools.read({path:'burst.txt'}); return true;";
    let p = json!({"session_id":sid,"text":"Flood","client":{"id":"phone","name":"Phone"},"script":script});
    send(&mut i, 2000, "run.start", p).await;

    let rec = bubblepaw_core::Store::legacy_data_dir(&db).join("serving.db");
    let dbh =
        rusqlite::Connection::open_with_flags(&rec, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    dbh.busy_timeout(Duration::from_secs(2)).unwrap();
    wait_until(30, || {
        dbh.query_row("SELECT status FROM runs WHERE session_id=?1", [&sid], |r| {
            r.get::<_, String>(0)
        })
        .is_ok_and(|s| s == "completed")
    })
    .await;

    let (mut got, mut gaps, mut origins) = (std::collections::BTreeSet::new(), Vec::new(), 0);
    for pass in 0..2 {
        if pass == 1 {
            let p = json!({"session_id":sid,"text":"Flush","client":{"id":"phone","name":"Phone"},"script":"return true;"});
            send(&mut i, 2001, "run.start", p).await;
        }
        while let Some(r) = try_next(&mut o, Duration::from_secs(1)).await {
            if r["method"] == "event" && r["params"]["durable"] == true {
                got.insert(r["params"]["sequence"].as_u64().unwrap());
                if r["params"]["type"] == "run_started" && r["params"]["origin"]["id"] == "phone" {
                    origins += 1;
                }
            } else if r["method"] == "events.gap" {
                assert_eq!(r["params"]["recover_with"], "events.after");
                gaps.push(r["params"]["after"].as_u64().unwrap());
            }
        }
    }
    assert!(!gaps.is_empty());
    let mut req = 3000;
    for mut after in gaps {
        loop {
            send(
                &mut i,
                req,
                "events.after",
                json!({"after":after,"limit":100}),
            )
            .await;
            let page = response(&mut o, req).await;
            req += 1;
            let evs = page["events"].as_array().unwrap();
            let valid = |e: &Value| {
                e["sequence"].as_u64().unwrap() > after
                    && e["durable"] == true
                    && e["type"] != "paragraph"
            };
            assert!(page["resync"] == false && evs.iter().all(valid));
            let Some(last) = evs.last() else { break };
            after = last["sequence"].as_u64().unwrap();
            got.extend(evs.iter().map(|e| e["sequence"].as_u64().unwrap()));
        }
    }
    send(&mut i, req, "events.after", json!({"after":start})).await;
    let page = response(&mut o, req).await;
    let last = page["last_seq"].as_u64().unwrap();
    let tail: std::collections::BTreeSet<_> = got.range(start + 1..).copied().collect();
    assert_eq!(tail, (start + 1..=last).collect());
    let has_origin = |e: &Value| e["type"] == "run_started" && e["origin"]["id"] == "phone";
    assert!(page["events"].as_array().unwrap().iter().any(has_origin) && origins <= 2);
    send(&mut i, req + 1, "shutdown", json!({})).await;
    response(&mut o, req + 1).await;
}
