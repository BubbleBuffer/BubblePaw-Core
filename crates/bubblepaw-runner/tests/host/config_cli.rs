//! Layered configuration through the real `bubblepaw` binary.
use crate::common::{isolated_cmd, ok_stdout, result_record, write_file};
use anyhow::Result;
use bubblepaw_core::{MessageOrigin, Role, Store};
use std::{fs, path::PathBuf};
use toml::Value;

const SECRET: &str = "sk-LOCAL-FIXTURE-SECRET-7f3a";

#[test]
fn effective_config_layering_and_prompt_file_preserve_precedence_and_secrets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    fs::create_dir_all(root.join("workspace"))?;
    let empty = root.join("empty.toml");
    fs::write(&empty, "")?;
    let es = empty.to_str().unwrap();
    let run = |argv: &[&str], env: &[(&str, &str)]| {
        isolated_cmd(
            env!("CARGO_BIN_EXE_bubblepaw"),
            &root.join("home"),
            &root.join("workspace"),
        )
        .args(argv)
        .envs(env.iter().copied())
        .output()
    };
    let ok_s = |argv: &[&str], env: &[(&str, &str)]| -> Result<String> {
        Ok(String::from_utf8(ok_stdout(run(argv, env)?))?)
    };
    let show = |argv: &[&str]| -> Result<Value> { Ok(toml::from_str(&ok_s(argv, &[])?)?) };

    let env = [
        ("BUBBLEPAW_TEST_ROLE_KEY", SECRET),
        ("OPENAI_API_KEY", SECRET),
        ("BUBBLEPAW_CONTEXT__COMPACT_THRESHOLD_TOKENS", "64000"),
    ];
    let stdout = ok_s(
        &[
            "--set",
            "providers.opencode.key_env=\"BUBBLEPAW_TEST_ROLE_KEY\"",
            "config",
        ],
        &env,
    )?;
    let val: Value = toml::from_str(&stdout)?;
    assert!(
        !stdout.contains(SECRET)
            && val["providers"]["opencode"]["key_env"].as_str() == Some("BUBBLEPAW_TEST_ROLE_KEY")
            && val["context"]["compact_threshold_tokens"].as_integer() == Some(64000)
    );
    let comments = stdout
        .lines()
        .filter(|l| l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    assert!(
        (comments.contains("default") || comments.contains("built-in"))
            && (comments.contains("cli") || comments.contains("--set"))
            && comments.contains("env")
    );
    assert_eq!(
        show(&[
            "--config",
            es,
            "--model",
            "a",
            "--set",
            "model.main=\"s\"",
            "config"
        ])?["model"]["main"]
            .as_str(),
        Some("s")
    );

    let (json, toml_file) = (root.join("cfg/ext.json"), root.join("cfg/config.toml"));
    write_file(
        &json,
        r#"[{"id":"demo","command":"demo-host","args":["--serve"],"cwd":"tools"}]"#,
    );
    write_file(
        &toml_file,
        "[extensions.demo]\ncommand = \"demo-host\"\nargs = [\"--serve\"]\ncwd = \"tools\"\n",
    );
    let jt = &show(&["--extensions", json.to_str().unwrap(), "config"])?["extensions"]["demo"];
    assert_eq!(
        jt,
        &show(&["--config", toml_file.to_str().unwrap(), "config"])?["extensions"]["demo"]
    );
    assert!(
        PathBuf::from(jt["cwd"].as_str().unwrap()).ends_with(PathBuf::from("cfg").join("tools"))
    );

    let bad = root.join("bad.toml");
    write_file(&bad, "[model]\nnope = \"FILE-SENTINEL-VALUE\"\n");
    let bout = run(&["--config", bad.to_str().unwrap(), "config"], &[])?;
    let btext = format!(
        "{}{}",
        String::from_utf8_lossy(&bout.stdout),
        String::from_utf8_lossy(&bout.stderr)
    );
    assert!(
        !bout.status.success()
            && btext.to_lowercase().contains("nope")
            && !btext.contains("FILE-SENTINEL-VALUE")
    );

    let path = root.join("settings/storage.toml");
    write_file(
        &path,
        "[storage]\ndata_dir = 'state'\ntelemetry_retention_days = 14\n",
    );
    let cfg: Value = toml::from_str(&ok_s(
        &[
            "--config",
            path.to_str().unwrap(),
            "--data-dir",
            "cli-state",
            "--set",
            "storage.data_dir=last-state",
            "config",
        ],
        &[("BUBBLEPAW_STORAGE__TELEMETRY_RETENTION_DAYS", "3")],
    )?)?;
    assert_eq!(
        PathBuf::from(cfg["storage"]["data_dir"].as_str().unwrap()),
        root.join("workspace/last-state")
    );
    assert!(
        cfg["storage"]["telemetry_retention_days"].as_integer() == Some(3)
            && !root.join("settings/state").exists()
    );

    let (data, pf) = (root.join("worker-data"), root.join("worker task.txt"));
    let task = "Inspect \"quoted paths\".\nKeep $literal and `code` intact. 猫\n";
    write_file(&pf, task);
    let jout = ok_s(
        &[
            "--config",
            es,
            "--provider",
            "demo",
            "--read-only",
            "--no-auto-summarize",
            "--data-dir",
            data.to_str().unwrap(),
            "--json",
            "--set",
            "agent.max_rounds=2",
            "run",
            "--prompt-file",
            pf.to_str().unwrap(),
        ],
        &[],
    )?;
    let res = result_record(&jout);
    assert_eq!(res["run"]["status"], "completed");
    let sid = res["session_id"].as_str().unwrap().to_owned();
    assert!(
        Store::open_data_dir(&data)?
            .messages(&sid)?
            .iter()
            .any(|m| m.role == Role::User
                && m.origin == Some(MessageOrigin::Typed)
                && m.text() == task)
    );

    let unused = root.join("unused-data");
    let missing = run(
        &[
            "--provider",
            "demo",
            "--data-dir",
            unused.to_str().unwrap(),
            "run",
            "--prompt-file",
            root.join("missing.txt").to_str().unwrap(),
        ],
        &[],
    )?;
    assert!(
        !missing.status.success()
            && !unused.exists()
            && String::from_utf8_lossy(&missing.stderr).contains("read UTF-8 prompt file")
    );

    let noprov = run(
        &[
            "--config",
            es,
            "--data-dir",
            unused.to_str().unwrap(),
            "run",
            "hello",
        ],
        &[],
    )?;
    let stderr = String::from_utf8_lossy(&noprov.stderr);
    assert!(
        !noprov.status.success()
            && stderr.contains("no model provider is configured")
            && stderr.contains("--provider")
            && stderr.contains("providers.save"),
        "{stderr}"
    );
    Ok(())
}
