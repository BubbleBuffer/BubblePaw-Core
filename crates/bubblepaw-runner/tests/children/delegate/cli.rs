use super::*;
use crate::fixture_binary;

#[tokio::test]
async fn cli_delegate_writes_the_ledger_and_reports() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let workspace = root.path().join("ws");
    std::fs::create_dir(&workspace)?;
    let file = root.path().join("task.md");
    std::fs::write(
        &file,
        "+++\ncategory = \"research\"\nchecks = [\"exit 0\"]\nroute = { model = \"demo/scripted\" }\n+++\nList the files.\n",
    )?;
    let data = root.path().join("data");
    let run = |args: &[&str]| {
        std::process::Command::new(fixture_binary::resolve(
            env!("CARGO_BIN_EXE_bubblepaw"),
            "bubblepaw",
        ))
        .args([
            "--provider",
            "demo",
            "--read-only",
            "--no-auto-summarize",
            "--workspace",
        ])
        .arg(&workspace)
        .arg("--data-dir")
        .arg(&data)
        .args(args)
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .output()
    };
    let out = run(&["--json", "delegate", file.to_str().unwrap(), "--seed", "1"])?;
    let stdout = String::from_utf8(out.stdout)?;
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap_or("{}"))?;
    assert!(
        !out.status.success()
            && stdout.lines().count() > 1
            && last["type"] == "delegation"
            && last["model"] == "demo/scripted"
            && last["route_reason"] == "named"
            && last["status"] == "failed"
    );

    let rep = run(&["delegations", "report"])?;
    assert!(rep.status.success());
    let g: Value = serde_json::from_slice::<Value>(&rep.stdout)?["groups"][0].clone();
    assert!(g["category"] == "research" && g["class"] == "named" && g["accepted"] == 0);

    std::fs::write(
        &file,
        "+++\ncategory = \"dance\"\nroute = { class = \"small\" }\n+++\nx\n",
    )?;
    let rej = run(&["delegate", file.to_str().unwrap()])?;
    assert!(
        !rej.status.success()
            && String::from_utf8_lossy(&rej.stderr).contains("unknown assignment category")
    );
    Ok(())
}
