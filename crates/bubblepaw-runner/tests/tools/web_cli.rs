use serde_json::Value;
use std::{path::Path, process::Output};

fn cli(root: &Path, flags: &[&str], tail: &[&str]) -> Output {
    let mut cmd = crate::test_support::cli_js(env!("CARGO_BIN_EXE_bubblepaw"), root);
    cmd.arg("--db")
        .arg(root.join("archive.sqlite"))
        .args(flags)
        .args(tail)
        .output()
        .unwrap()
}

fn run(root: &Path, flags: &[&str]) -> Value {
    let file = root.join("surface.js");
    let js =
        "return {names:Object.keys(tools),agent:(await tools.$search('select:agent')).tools[0]};";
    std::fs::write(&file, js).unwrap();
    let out = cli(root, flags, &["script", file.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn has(v: &Value, name: &str) -> bool {
    v["names"]
        .as_array()
        .unwrap()
        .contains(&Value::String(name.into()))
}

#[test]
fn cli_web_surface_read_only_overrides_and_removed_research() {
    for (flags, expected) in [
        (vec![], vec![]),
        (vec!["--web"], vec!["web_fetch", "web_search"]),
        (vec!["--web", "--web-expose", "fetch"], vec!["web_fetch"]),
    ] {
        let root = tempfile::tempdir().unwrap();
        let s = run(root.path(), &flags);
        for name in ["research", "web_fetch", "web_search"] {
            assert_eq!(has(&s, name), expected.contains(&name));
        }
        let profiles = s["agent"]["inputSchema"]["properties"]["profile"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(
            profiles.contains(&Value::String("research".into())),
            flags.contains(&"--web")
        );
    }
    let r_ro = tempfile::tempdir().unwrap();
    let ro = run(r_ro.path(), &["--web", "--read-only"]);
    assert_eq!(
        ro["agent"]["inputSchema"]["properties"]["profile"]["enum"],
        serde_json::json!(["read-only", "research"])
    );
    assert!(!has(
        &run(r_ro.path(), &["--web", "--set", "web.enabled=false"]),
        "web_fetch"
    ));
    for (flags, diag) in [
        (vec!["--research-model", "demo/r"], "--research-model"),
        (
            vec!["--web-expose", "research"],
            "web-expose accepts fetch and search",
        ),
    ] {
        let r = tempfile::tempdir().unwrap();
        let out = cli(r.path(), &flags, &["run", "unused"]);
        assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains(diag));
    }
}
