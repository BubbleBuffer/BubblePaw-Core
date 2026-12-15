use super::*;

#[test]
fn native_demo_persists_and_reopens_a_session() {
    let temp = tempfile::tempdir().unwrap();
    let ws = temp.path().join("workspace");
    std::fs::create_dir(&ws).unwrap();
    let db = temp.path().join("archive.sqlite");
    let out = cli(&ws, &db)
        .args(["run", "Exercise the native tools"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let recs: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let res = recs.iter().find(|v| v["type"] == "result").unwrap();
    let sid = res["session_id"].as_str().unwrap();
    assert_eq!(res["run"]["status"], "completed");
    let fin: Vec<_> = recs
        .iter()
        .filter(|v| v["type"] == "tool_finished")
        .collect();
    assert!(
        fin.iter().all(|v| v["result"]["is_error"] == false)
            && !fin.iter().any(|v| v["name"] == "js")
    );
    for name in ["search", "write", "read", "exec"] {
        assert!(fin.iter().any(|v| v["name"] == name));
    }
    let exec = fin.iter().find(|v| v["name"] == "exec").unwrap();
    let txt = exec["result"]["content"][0]["text"].as_str().unwrap();
    let pv: Value = serde_json::from_str(txt.split("\n[---]\n").next().unwrap()).unwrap();
    assert_eq!(
        (pv["status"].as_str(), pv["exitCode"].as_i64()),
        (Some("exited"), Some(0))
    );

    let run2 = cli(&ws, &db)
        .args(["--read-only", "run", "Continue", "--session", sid])
        .output()
        .unwrap();
    assert!(run2.status.success());
    let hist = cli(&ws, &db).args(["history", sid]).output().unwrap();
    assert!(hist.status.success());
    let msgs: Vec<Value> = serde_json::from_slice(&hist.stdout).unwrap();
    assert_eq!(
        msgs.iter()
            .filter(|m| m["role"] == "user" && m["origin"] == "typed")
            .count(),
        2
    );

    let stats = cli(&ws, &db).arg("stats").output().unwrap();
    assert!(stats.status.success());
    let s: Value = serde_json::from_slice(&stats.stdout).unwrap();
    let n = |k: &str| s[k].as_u64().unwrap();
    assert!(n("database_bytes") < 640 * 1024 && n("chat_bytes") < 448 * 1024);
    assert!(n("serving_bytes") < 192 * 1024 && n("wal_bytes") < 64 * 1024);
    assert!(n("message_count") <= 16 && s["pending_input_count"] == 0);
}
