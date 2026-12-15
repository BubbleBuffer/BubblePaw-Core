use serde_json::{Value, json};
use std::process::{Command, Stdio};

#[test]
fn cli_prompt_character_limit_rejects_before_creating_an_archive() {
    let root = tempfile::tempdir().unwrap();
    let db = root.path().join("archive.sqlite");
    let output = Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
        .args(["--provider", "demo", "--workspace"])
        .arg(root.path())
        .arg("--db")
        .arg(&db)
        .args(["--max-prompt-chars", "4", "run", "🐾🐾🐾🐾🐾"])
        .output()
        .unwrap();
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("4 Unicode character limit")
    );
    assert!(!db.exists() && !bubblepaw_core::Store::legacy_data_dir(&db).exists());
}

#[test]
fn stdio_reports_input_limits_and_rejects_oversized_text_without_admission() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_bubblepaw"))
        .args(["--provider", "demo", "--read-only", "--workspace"])
        .arg(root.path())
        .arg("--db")
        .arg(root.path().join("archive.sqlite"))
        .args(["--max-prompt-chars", "4", "stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for rec in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
        json!({"jsonrpc":"2.0","id":2,"method":"run.start","params":{"session_id":"missing","text":"🐾🐾🐾🐾🐾"}}),
        json!({"jsonrpc":"2.0","id":3,"method":"shutdown"}),
    ] {
        writeln!(input, "{rec}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recs: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(recs[0]["result"]["input_limits"]["prompt_chars"], 4);
    assert!(
        recs.iter().find(|r| r["id"] == 2).unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("4 Unicode character limit")
    );
    assert!(
        bubblepaw_core::Store::open(root.path().join("archive.sqlite"))
            .unwrap()
            .list_sessions()
            .unwrap()
            .is_empty()
    );
}
