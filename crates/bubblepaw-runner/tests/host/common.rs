use anyhow::Result;
use async_trait::async_trait;
use axum::Router;
use bubblepaw_core::*;
use bubblepaw_mcp::McpHost;
use bubblepaw_runner::{
    agent_handles::register_agent_handles,
    agents::{AgentRegistry, AgentTools},
    artifacts::ArtifactStore,
    codemode::CodeMode,
    config::{Agents, EffectiveConfig, LoadOptions},
    live_config::LiveConfig,
    profiles::child_agent_host_live,
    provider::LiveProviderConfig,
    register_native_tools_with_exec,
    tools::ProcessTools,
};
use serde_json::{Value, json};
use std::process::Command;
use std::{
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::{net::TcpListener, task::JoinHandle};

pub(crate) fn clean_std_command(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    for (k, _) in std::env::vars_os() {
        let s = k.to_string_lossy();
        if s.starts_with("BUBBLEPAW_") || s.ends_with("_API_KEY") {
            cmd.env_remove(k);
        }
    }
    cmd
}

pub(crate) fn write_file(path: impl AsRef<Path>, text: &str) {
    let p = path.as_ref();
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(p, text).unwrap();
}

pub(crate) fn load_cfg(ws: &Path, file: &Path) -> EffectiveConfig {
    let opts = LoadOptions {
        workspace: ws.to_owned(),
        home: None,
        custom_file: Some(file.to_owned()),
        env: vec![],
        cli: vec![],
    };
    EffectiveConfig::load(opts).unwrap()
}

pub(crate) fn new_repl(p: &Path) -> Arc<CodeMode> {
    Arc::new(
        CodeMode::new(
            p.to_owned(),
            Arc::new(ArtifactStore::new(p, p.join("artifacts")).unwrap()),
        )
        .unwrap(),
    )
}

pub(crate) async fn live_stack(
    eff: EffectiveConfig,
    root: &Path,
    store: &Store,
    tools: &mut ToolRegistry,
) -> (
    Arc<ProcessTools>,
    Arc<McpHost>,
    Arc<LiveProviderConfig>,
    Arc<LiveConfig>,
) {
    let s = eff.settings().unwrap();
    let procs = register_native_tools_with_exec(
        tools,
        root,
        false,
        s.exec.clone(),
        root.join("state"),
        store,
    )
    .unwrap();
    let mcp = Arc::new(McpHost::start(&s.mcp, root).await);
    let providers = Arc::new(LiveProviderConfig::new(eff.clone()).unwrap());
    let live = LiveConfig::new(
        eff,
        providers.clone(),
        mcp.clone(),
        procs.clone(),
        store.clone(),
    )
    .unwrap();
    (procs, mcp, providers, live)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_child_tools(
    store: &Store,
    p: &Path,
    mut tools: ToolRegistry,
    hc: &HarnessConfig,
    agents_cfg: Agents,
    provider: Arc<dyn Provider>,
    providers: Arc<LiveProviderConfig>,
    procs: Arc<ProcessTools>,
) -> (Arc<CodeMode>, Arc<AgentTools>, ToolRegistry) {
    let repl = new_repl(p);
    let agents = child_agent_host_live(
        store.clone(),
        provider,
        &tools,
        &repl,
        hc,
        p,
        true,
        agents_cfg,
        Arc::new(AgentRegistry::default()),
        procs,
        providers,
    )
    .unwrap();
    agents.register(&mut tools).unwrap();
    register_agent_handles(&mut tools, agents.clone()).unwrap();
    repl.register(&mut tools, store).unwrap();
    (repl, agents, tools)
}

pub(crate) fn test_ctx(session: &str) -> ToolContext {
    ToolContext {
        session_id: session.into(),
        run_id: "r".into(),
        invocation_id: "i".into(),
        cancellation: CancellationToken::new(),
        extensions: Default::default(),
    }
}

pub(crate) async fn wait_until(limit: Duration, mut pred: impl FnMut() -> bool) {
    tokio::time::timeout(limit, async {
        while !pred() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[derive(Default)]
pub(crate) struct Sink(pub(crate) Mutex<Vec<ObservationRecord>>);
impl ObservationSink for Sink {
    fn record(&self, r: ObservationRecord) {
        self.0.lock().unwrap().push(r);
    }
}

pub(crate) struct DoneProvider;
#[async_trait]
impl Provider for DoneProvider {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse {
            text: "done".into(),
            ..Default::default()
        })
    }
}

pub(crate) struct HttpServer {
    pub(crate) base: String,
    task: JoinHandle<()>,
}
impl HttpServer {
    pub(crate) async fn spawn(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        Self {
            base,
            task: tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            }),
        }
    }
}
impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct StdioHost {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: BufReader<tokio::process::ChildStdout>,
    next: u64,
    pub(crate) notifications: Vec<Value>,
}

impl StdioHost {
    pub(crate) fn spawn(mut cmd: tokio::process::Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 1,
            notifications: Vec::new(),
        }
    }
    async fn read_msg(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.output.read_line(&mut line).await.unwrap() > 0,
            "closed"
        );
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("method").is_some() {
            self.notifications.push(msg.clone());
        }
        msg
    }
    pub(crate) async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        let payload = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.input
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .unwrap();
        self.input.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let msg = self.read_msg().await;
                if msg["id"] == id {
                    return msg;
                }
            }
        })
        .await
        .unwrap()
    }
    pub(crate) async fn ok(&mut self, method: &str, params: Value) -> Value {
        let res = self.call(method, params).await;
        assert!(res.get("error").is_none(), "{method}: {res}");
        res["result"].clone()
    }
    pub(crate) async fn open(&mut self, params: Value) -> String {
        self.ok("session.open", params).await["id"]
            .as_str()
            .unwrap()
            .into()
    }
    pub(crate) async fn wait_notification(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(found) = self.notifications.iter().find(|n| pred(n)) {
                    return found["params"].clone();
                }
                self.read_msg().await;
            }
        })
        .await
        .expect("missing notification")
    }
    pub(crate) async fn stop(mut self) {
        self.ok("shutdown", json!({})).await;
        drop(self.input);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), self.child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}

pub(crate) mod proc {
    use serde_json::Value;
    use std::{
        fs::File,
        path::{Path, PathBuf},
        process::ExitStatus,
        time::{Duration, Instant},
    };
    use tokio::process::{Child, Command};

    pub(crate) fn result_record(stdout: &str) -> Value {
        stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .rfind(|r| r["type"] == "result")
            .unwrap()
    }

    pub(crate) const WAIT: Duration = Duration::from_secs(30);
    pub(crate) fn host_json(data: &Path) -> Option<Value> {
        serde_json::from_slice(&std::fs::read(data.join("host.json")).ok()?).ok()
    }

    pub(crate) struct Proc {
        pub(crate) name: &'static str,
        pub(crate) child: Child,
        pub(crate) pid: u32,
        pub(crate) out: PathBuf,
        pub(crate) err: PathBuf,
    }
    impl Proc {
        pub(crate) fn spawn(dir: &Path, name: &'static str, mut cmd: Command) -> Self {
            let (out, err) = (
                dir.join(format!("{name}.out")),
                dir.join(format!("{name}.err")),
            );
            cmd.stdout(File::create(&out).unwrap())
                .stderr(File::create(&err).unwrap());
            let child = cmd.spawn().unwrap();
            Self {
                name,
                pid: child.id().unwrap(),
                child,
                out,
                err,
            }
        }
        pub(crate) fn stdout(&self) -> String {
            std::fs::read_to_string(&self.out).unwrap_or_default()
        }
        pub(crate) fn stderr(&self) -> String {
            std::fs::read_to_string(&self.err).unwrap_or_default()
        }
        pub(crate) fn running(&mut self) -> bool {
            self.child.try_wait().unwrap().is_none()
        }
        pub(crate) fn kill(&mut self) {
            assert!(self.running(), "{} exited: {}", self.name, self.stderr());
            #[cfg(unix)]
            assert_eq!(
                unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGKILL) },
                0
            );
            #[cfg(windows)]
            self.child.start_kill().unwrap();
        }
        pub(crate) async fn finish(&mut self) -> ExitStatus {
            tokio::time::timeout(WAIT, self.child.wait())
                .await
                .unwrap()
                .unwrap()
        }
        pub(crate) async fn until(&mut self, what: &str, mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + WAIT;
            while !ready() {
                if let Some(st) = self.child.try_wait().unwrap() {
                    panic!(
                        "{} exited ({st}) before {what}: {}",
                        self.name,
                        self.stderr()
                    );
                }
                assert!(Instant::now() < deadline, "timeout: {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    pub(crate) fn pid_alive(pid: u32) -> bool {
        #[cfg(unix)]
        {
            // SAFETY: signal 0 only probes whether the pid exists.
            unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
            };
            // SAFETY: OpenProcess has no pointer arguments; a null handle is checked.
            let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if handle.is_null() {
                return false;
            }
            // SAFETY: the handle stays valid until CloseHandle below.
            let alive = unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT };
            // SAFETY: the handle came from OpenProcess and is closed only here.
            unsafe { CloseHandle(handle) };
            alive
        }
    }
}
