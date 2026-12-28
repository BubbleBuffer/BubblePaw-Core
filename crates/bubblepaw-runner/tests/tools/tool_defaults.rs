//! Scripted host-dispatch checks; no shell or live model is invoked.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    ApprovalMode, ApprovalPolicy, HarnessConfig, Store, Tool, ToolContext, ToolDefinition,
    ToolDispatcher, ToolRegistry, ToolResult,
};
use bubblepaw_runner::tools::register_native_tools;
use serde_json::{Value, json};
use std::{fs, sync::Arc};

struct Bridge(&'static str);
#[async_trait]
impl Tool for Bridge {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bridge".into(),
            description: "B".into(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            approval: Default::default(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        unreachable!()
    }
    async fn invoke_with_dispatcher(
        &self,
        c: ToolContext,
        i: Value,
        d: ToolDispatcher,
    ) -> Result<ToolResult> {
        d.invoke(c, self.0, i).await
    }
}

async fn run(
    store: &Store,
    reg: &ToolRegistry,
    t: &'static str,
    inp: Value,
    cfg: &HarnessConfig,
) -> Result<ToolResult> {
    let mut tools = reg.clone();
    tools.register(Arc::new(Bridge(t)))?;
    let sid = store.create_session("td")?.id;
    crate::test_support::dispatch_one(store, tools, &sid, "bridge", inp, cfg.clone()).await
}

#[tokio::test]
async fn read_ranges_multi_paths_size_caps_search_and_hardline() -> Result<()> {
    let root = tempfile::tempdir()?;
    fs::create_dir_all(root.path().join("src"))?;
    fs::create_dir_all(root.path().join("ignored"))?;
    let lines: String = (1..=2200).map(|l| format!("{l}\n")).collect();
    let wide: String = (1..=200)
        .map(|l| format!("{l:04} {}\n", "x".repeat(595)))
        .collect();
    let lib_body = "fn needle() {}\n// two\n";
    for (n, b) in [
        ("lines.txt", lines.as_str()),
        ("small.txt", "one\ntwo\n"),
        ("other.txt", "a\nb\nc\n"),
        ("wide.txt", wide.as_str()),
        (".gitignore", "ignored/\n*.log\n"),
        ("src/lib.rs", lib_body),
        ("ignored/h.rs", "needle\n"),
        ("build.log", "needle\n"),
    ] {
        fs::write(root.path().join(n), b)?;
    }
    let (store, mut reg) = (Store::in_memory()?, ToolRegistry::new());
    let procs = register_native_tools(&mut reg, root.path(), false, &store)?;
    let def = HarnessConfig::default();

    let first_1000: String = (1..=1000).map(|l| format!("{l}\n")).collect();
    let r2 = run(&store, &reg, "read", json!({"path":"lines.txt"}), &def).await?;
    assert_eq!(
        r2.body(),
        format!("{first_1000}[lines 1-1000 of 2200; continue with startLine=1001]")
    );
    let multi = run(
        &store,
        &reg,
        "read",
        json!({"paths":["small.txt",{"path":"other.txt","startLine":2}]}),
        &def,
    )
    .await?;
    assert_eq!(
        multi.body(),
        "=== small.txt ===\none\ntwo\n=== other.txt ===\nb\nc\n[lines 2-3 of 3]\n"
    );
    // The names other tools use for a line range work too.
    for (input, body) in [
        (
            json!({"path":"lines.txt","offset":2,"limit":1}),
            "2\n[lines 2-2 of 2200; continue with startLine=3]",
        ),
        (
            json!({"path":"lines.txt","startLine":3,"endLine":4}),
            "3\n4\n[lines 3-4 of 2200; continue with startLine=5]",
        ),
        (
            json!({"startLine":2,"paths":[{"path":"other.txt","endLine":2}]}),
            "=== other.txt ===\nb\n[lines 2-2 of 3; continue with startLine=3]\n",
        ),
    ] {
        let result = run(&store, &reg, "read", input, &def).await?;
        assert_eq!(result.body(), body);
    }
    let cut = run(
        &store,
        &reg,
        "read",
        json!({"paths":["wide.txt","small.txt","other.txt"]}),
        &def,
    )
    .await?;
    assert!(
        cut.body().len() < 60 * 1024
            && cut.body().contains("Cut: wide.txt.")
            && cut.body().contains("Not read: small.txt, other.txt.")
    );

    let miss = run(&store, &reg, "read", json!({"path":"missing/f.txt"}), &def).await?;
    assert!(miss.text_has("missing/f.txt"));
    let unk = run(
        &store,
        &reg,
        "read",
        json!({"path":"m.txt","unknownArgument":"secret"}),
        &def,
    )
    .await?;
    assert!(
        unk.is_error
            && unk.text_has("unexpected arguments: unknownArgument")
            && !unk.text_has("secret")
    );
    let s1 = run(&store, &reg, "search", json!({"glob":"*.rs"}), &def).await?;
    assert_eq!(s1.body(), format!("src/lib.rs ({} B)\n", lib_body.len()));
    let s2 = run(
        &store,
        &reg,
        "search",
        json!({"pattern":"needle","context":1}),
        &def,
    )
    .await?;
    assert_eq!(
        s2.body(),
        "src/lib.rs:1: fn needle() {}\nsrc/lib.rs-2- // two\n"
    );
    let alternatives = json!({"pattern":"needle|absent"});
    let literal = run(&store, &reg, "search", alternatives, &def).await?;
    assert!(literal.text_has("[no matches]") && literal.text_has("set regex"));

    let cfg = HarnessConfig {
        approval: ApprovalPolicy {
            confirm: ApprovalMode::Allow,
            ..Default::default()
        },
        ..Default::default()
    };
    let ok = run(&store, &reg, "exec", json!({"command":"exit 0"}), &cfg).await?;
    assert!(!ok.is_error, "{}", ok.body());
    for (args, expected) in [
        (
            json!({"command": "git reset --hard"}),
            "Blocked by hardline rule git reset --hard",
        ),
        (
            json!({"command": "git push --force", "background": true}),
            "Blocked by hardline rule git push --force",
        ),
        (
            json!({"command": r#"/bin/sh -c "mkfs.bubblepaw-fixture /fictional/device""#}),
            "Blocked by hardline rule mkfs",
        ),
        (
            json!({"command": r#"powershell -Command "Remove-Item -Recurse -Force .""#}),
            "Blocked by hardline rule Remove-Item -Recurse -Force",
        ),
    ] {
        let hl = run(&store, &reg, "exec", args, &cfg).await?;
        assert!(hl.is_error && hl.text_has(expected), "{}", hl.body());
    }
    procs.shutdown().await;
    Ok(())
}
