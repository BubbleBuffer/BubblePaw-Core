use super::*;

#[tokio::test]
async fn concurrent_delegations_attach_to_one_host_and_checks_stay_in_it() {
    let lab = Lab::new();
    let (data, first_ws, second_ws) = (
        lab.0.path().join("data"),
        lab.dir("first"),
        lab.dir("second"),
    );
    std::fs::write(second_ws.join("done.txt"), "done").unwrap();
    let (first_file, second_file) = (
        lab.0.path().join("first.md"),
        lab.0.path().join("second.md"),
    );
    let task = |check: &str, rework: u32| {
        format!(
            "+++\ncategory = \"implement\"\ntags = [\"test\"]\nchecks = [{}]\nrework = {rework}\nroute = {{ model = \"fake/code-model\" }}\n+++\nCreate done.txt.\n",
            toml::Value::String(check.into())
        )
    };
    std::fs::write(
        &first_file,
        task(
            r#"echo x >> checks.log; test "$(wc -l < checks.log)" -ge 2"#,
            1,
        ),
    )
    .unwrap();
    std::fs::write(&second_file, task("test -f done.txt || exit 1", 0)).unwrap();
    let report = json!({"status":"done","summary":"done","checks_claimed":[],"open_questions":[]})
        .to_string();

    let spawn_del = |name, ws: &Path, file: &Path, delay: Option<&str>| {
        let mut cmd = lab.cmd(
            &data,
            ws,
            "fake/code-model",
            &["delegate", file.to_str().unwrap()],
        );
        ext_env(&mut cmd, "BP_FAKE_REPLY", &report);
        ext_env(&mut cmd, "BP_FAKE_REPLY_AS_RESULT", "1");
        if let Some(d) = delay {
            ext_env(&mut cmd, "BP_FAKE_REPLY_DELAY_MS", d);
        }
        Proc::spawn(lab.0.path(), name, cmd)
    };
    let mut first = spawn_del("first", &first_ws, &first_file, Some("1500"));
    first
        .until("first worker step", || !lab.records().is_empty())
        .await;
    assert!(host_json(&data).is_some());

    let mut second = spawn_del("second", &second_ws, &second_file, None);
    assert!(second.finish().await.success() && first.finish().await.success());
    for p in [&first, &second] {
        let last: Value = serde_json::from_str(p.stdout().lines().last().unwrap()).unwrap();
        assert!(last["type"] == "delegation" && last["status"] == "accepted");
    }
    assert_eq!(
        std::fs::read_to_string(first_ws.join("checks.log"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    let ledger = rusqlite::Connection::open(data.join("delegations.db")).unwrap();
    let mut counts: Vec<i64> = ledger
        .prepare("SELECT COUNT(*) FROM delegation_attempts GROUP BY session_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    counts.sort_unstable();
    assert_eq!(counts, [1, 2]);

    let mut rep = lab.spawn(
        &data,
        &first_ws,
        "report",
        "fake/code-model",
        &["delegations", "report"],
    );
    assert!(rep.finish().await.success());
    let summary: Value = serde_json::from_str(&rep.stdout()).unwrap();
    assert_eq!(
        summary["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["accepted"].as_u64().unwrap())
            .sum::<u64>(),
        2
    );
}
