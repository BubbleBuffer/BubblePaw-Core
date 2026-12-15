use crate::test_support::assert_budget;
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Harness, RunOptions, Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use bubblepaw_runner::{codemode::CodeMode, tools::register_native_tools};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[cfg(windows)]
#[allow(unused_imports)]
use crate::windows_command;

struct Native(&'static str, Arc<AtomicUsize>);
#[async_trait]
impl Tool for Native {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: self.0.into(),
            description: "T".into(),
            read_only: true,
            input_schema: json!({"type":"object"}),
        }
    }
    async fn invoke(&self, ctx: ToolContext, input: Value) -> Result<ToolResult> {
        self.1.fetch_add(1, Ordering::Relaxed);
        match self.0 {
            "echo" => Ok(ToolResult::text(
                json!({"value":input["value"],"id":ctx.invocation_id}).to_string(),
            )),
            "exec" => Ok(ToolResult::text(input.to_string())),
            "reject" => Ok(ToolResult::error("deliberate rejection")),
            "wait" => {
                tokio::time::sleep(Duration::from_millis(input["ms"].as_u64().unwrap_or(0))).await;
                Ok(ToolResult::text(json!({"status":"timed_out"}).to_string()))
            }
            _ => unreachable!(),
        }
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    harness: Harness,
    registry: ToolRegistry,
    manager: Arc<CodeMode>,
    session: String,
    _procs: Option<Arc<bubblepaw_runner::tools::ProcessTools>>,
    calls: Arc<AtomicUsize>,
}
impl Fixture {
    fn build(native: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("report.txt"), "capture me").unwrap();
        let (store, mut tools, calls) = (
            Store::in_memory().unwrap(),
            ToolRegistry::new(),
            Arc::new(AtomicUsize::new(0)),
        );
        let procs =
            native.then(|| register_native_tools(&mut tools, root.path(), false, &store).unwrap());
        let names = if native {
            &["echo", "reject"][..]
        } else {
            &["echo", "reject", "exec", "wait"][..]
        };
        for &n in names {
            tools
                .register_host(Arc::new(Native(n, calls.clone())))
                .unwrap();
        }
        let manager = crate::test_support::codemode(root.path(), &mut tools, &store);
        let session = store.create_session("cells").unwrap().id;
        let harness = crate::test_support::js_harness(
            store.clone(),
            crate::test_support::JsCells::new(false),
            tools.clone(),
        );
        Self {
            _root: root,
            store,
            harness,
            registry: tools,
            manager,
            session,
            _procs: procs,
            calls,
        }
    }
    async fn cell_input(&self, input: Value) -> Value {
        self.harness
            .prompt(&self.session, input.to_string(), RunOptions::default())
            .await
            .unwrap();
        let last = crate::test_support::last_tool(&self.store, &self.session);
        assert!(!last.is_error, "{}", last.text());
        serde_json::from_str(last.text().split("\n[---]\n").next().unwrap()).unwrap()
    }
    async fn eval(&self, code: &str) -> Value {
        self.cell_input(json!({"environment":"main","code":code}))
            .await
    }
    async fn err(&self, code: &str) -> String {
        self.harness
            .prompt(
                &self.session,
                json!({"code":code}).to_string(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        let last = crate::test_support::last_tool(&self.store, &self.session);
        assert!(last.is_error, "{}", last.text());
        last.into_text()
    }
    fn last_tool(&self) -> String {
        crate::test_support::last_tool(&self.store, &self.session).into_text()
    }
    fn env(&self) -> Value {
        self.manager.status(&self.session)["environments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "main")
            .unwrap()
            .clone()
    }
    async fn until(&self, mut cond: impl FnMut(&Value) -> bool) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while !cond(&self.env()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    async fn close(self) {
        self.manager.shutdown().await;
        if let Some(p) = self._procs {
            p.shutdown().await;
        }
    }
}

#[tokio::test]
async fn state_results_spill_sandbox_globals_and_error_limits() {
    let f = Fixture::build(true);
    let globals = concat!(
        "return typeof fetch === 'undefined' && typeof process === 'undefined' ",
        "&& typeof require === 'undefined' && typeof Deno === 'undefined' ",
        "&& typeof Bun === 'undefined' && typeof os === 'undefined' ",
        "&& typeof std === 'undefined';"
    );
    assert_eq!(f.eval(globals).await, json!(true));
    assert_eq!(
        f.eval("state.docs={items:[1]}; state.temp='secret'; return {ok:true};")
            .await,
        json!({"ok":true})
    );
    assert_eq!(
        f.last_tool(),
        "{\"ok\":true}\n[---]\nstate.docs added\nstate.temp added"
    );
    assert_eq!(f.eval("state.reset(); return state;").await, json!({}));
    assert_eq!(
        f.last_tool(),
        "{}\n[---]\nstate reset\nstate.docs deleted\nstate.temp deleted"
    );
    f.eval("Object.defineProperty(state,'locked',{value:2,enumerable:true}); return 2;")
        .await;
    assert!(f.err("state.reset();").await.contains("non-configurable"));
    assert!(
        f.eval("return Object.keys(state);").await == json!([])
            && f.last_tool().contains("previous failed/cancelled cell")
    );
    f.eval("state['\\n[---]\\nkey']='secret-val'; return 0;")
        .await;
    let esc = f.last_tool();
    assert!(
        esc.matches("\n[---]\n").count() == 1
            && esc.contains("state[\"\\n[---]\\nkey\"] added")
            && !esc.contains("secret-val")
    );
    f.eval("for(let i=0;i<64;i++) state['🐾'.repeat(70)+i]=i; return 1;")
        .await;
    assert!(f.last_tool().len() < 2200 && f.last_tool().contains("notices omitted"));

    assert_eq!(
        f.eval("const a=await file({path:'report.txt',name:'dl.txt'}); text(a.name); return 42;")
            .await,
        42
    );
    assert!(
        f.store
            .outputs(&f.session, 10)
            .unwrap()
            .iter()
            .any(|o| o.output["text"] == "dl.txt")
    );

    let dense = f
        .eval("state.full={body:'x '.repeat(24000),tail:'complete'}; return state.full;")
        .await;
    assert_eq!(dense["truncated"], true);
    assert_budget(&f.last_tool(), 10000);
    let path = dense["fullOutput"]["path"].as_str().unwrap();
    let code = format!(
        concat!(
            "const r=await tools.read({{path:{}}}); ",
            "return JSON.parse(r.content.split('\\n[---]\\n')[0]).tail;",
        ),
        json!(path)
    );
    assert_eq!(f.eval(&code).await, "complete");

    std::fs::remove_dir_all(f._root.path().join("spill")).unwrap();
    std::fs::write(f._root.path().join("spill"), "not-a-dir").unwrap();
    let spill = f
        .cell_input(json!({"maxOutputTokens":256,"code":"return 'x '.repeat(20000);"}))
        .await;
    assert!(
        spill["fullOutputError"]
            .as_str()
            .unwrap()
            .contains("Could not save full output")
    );
    assert_budget(&f.last_tool(), 256);

    let generation = f.env()["generation"].as_u64().unwrap();
    let depth = f
        .err("let v={opt:undefined}; for(let i=0;i<128;i++) v={v}; return v;")
        .await;
    assert!(
        (depth.contains("structure limit exceeded") || depth.contains("Maximum call stack"))
            && f.env()["generation"] == generation + 1
    );

    f.eval(concat!(
        "const r=await tools.echo({value:21}); state.oldText=text; ",
        "state.oldTool=()=>tools.echo({value:'x'}); text(String(r.value));"
    ))
    .await;
    let stale = concat!(
        "const e=[]; try{state.oldText('x');}catch(x){e.push(x.message);} ",
        "try{await state.oldTool();}catch(x){e.push(x.message);} return e;"
    );
    assert_eq!(
        f.eval(stale).await,
        json!([
            "Cell no longer owns output",
            "Cell no longer owns this capability"
        ])
    );
    assert!(
        f.err("const a=1;\nthrow Error('third line');")
            .await
            .contains("third line (line 2, column ")
    );
    assert!(
        f.err("1); await tools.echo({value:'no'}); (2")
            .await
            .contains("expect")
            && f.calls.load(Ordering::Relaxed) == 1
    );
    assert_eq!(
        f.eval("try{await tools.reject({});}catch(e){return e.message;}")
            .await,
        "deliberate rejection"
    );

    #[cfg(windows)]
    let big = windows_command::powershell_file(
        f._root.path(),
        "inc.ps1",
        "[Console]::Out.Write(('x' * 5461488))",
    );
    #[cfg(not(windows))]
    let big = "head -c 5461488 /dev/zero | tr '\\000' x";
    let inc = format!(
        concat!(
            "const p=await tools.exec({{command:{},yieldMs:0}}); await wait({{handle:p.handle}}); ",
            "const o=await tools.poll({{handle:p.handle}}); ",
            "if(o.capture.stdout.gaps.length) throw Error('incomplete tree');",
        ),
        json!(big)
    );
    let err = f.err(&inc).await;
    assert!(
        err.contains("incomplete tree")
            && err.contains("exit code 0")
            && err.contains("5461488 total bytes")
            && !err.contains(&"x".repeat(100))
    );

    let bad = if cfg!(windows) {
        "<nul set /p=wrong option: --bogus>&2& exit 7"
    } else {
        "printf 'wrong option: --bogus' >&2; exit 7"
    };
    let fail = format!(
        concat!(
            "const p=await tools.exec({{command:{},yieldMs:0}}); ",
            "const d=await wait({{handle:p.handle}}); ",
            "if(d.exitCode!==0) throw Error('failed');",
        ),
        json!(bad)
    );
    let cmd_err = f.err(&fail).await;
    assert!(cmd_err.contains("code 7") && cmd_err.contains("wrong option: --bogus"));
    f.close().await;
}

#[path = "codemode_runtime/controls.rs"]
mod controls;
