use super::super::workspace::unsigned;
use super::output::drain;
use super::spool::{prepare_notice, publish_notice, remove_spool, spool_directory};
use super::{
    DEFAULT_WAIT_MS, ProcessSession, ProcessState, ProcessStatus, ProcessTools, cwd_note, shell,
    shell_command,
};
use crate::command_template::{CommandExecution, prepare};
use crate::config::ExecConfig;
use anyhow::{Result, anyhow, ensure};
use bubblepaw_core::{CancellationToken, ToolContext, exec_working_directory};
use serde_json::Value;
use std::{
    fs,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{process::Command, sync::Notify};

pub(super) fn exec_yield_ms(input: &Value, sync_ms: u64) -> Result<u64> {
    Ok(unsigned(input, "yieldMs", None)?
        .unwrap_or(sync_ms.max(unsigned(input, "timeoutMs", Some(0))?.unwrap())))
}

pub(super) fn process_wait_ms(input: &Value) -> Result<u64> {
    Ok(unsigned(input, "timeoutMs", Some(DEFAULT_WAIT_MS))?.unwrap())
}

impl ProcessTools {
    pub(super) fn start(
        &self,
        context: &ToolContext,
        input: &Value,
        config: &ExecConfig,
    ) -> Result<(String, Arc<ProcessSession>)> {
        ensure!(!context.cancellation.is_cancelled(), "cancelled");
        let (directory, alias) = exec_working_directory(input);
        let alias = alias?;
        let cwd = self.workdir(context, directory)?;
        if let Some(workdir) = alias {
            ensure!(
                cwd == self.workdir(context, workdir)?,
                "cwd and workdir must refer to the same directory"
            );
        }
        ensure!(cwd.is_dir(), "cwd is not a directory");
        let prepared = prepare(&input["command"])?;
        let is_shell = matches!(&prepared.execution, CommandExecution::Shell { .. });
        let shell = is_shell
            .then(|| crate::exec_shell::resolve(&config.shell))
            .transpose()?;
        let display_command = prepared.rendered.chars().take(512).collect::<String>();
        let id = uuid::Uuid::new_v4().to_string();
        // The shell reports its final directory through a private marker,
        // sharing the job's existing spool lifetime.
        let marker = match (&self.spool_root, cfg!(any(unix, windows))) {
            (Some(root), true) => {
                Some(spool_directory(root, &context.session_id).join(format!("{id}.cwd")))
            }
            _ => None,
        };
        let mut command = {
            let mut command = match prepared.execution {
                CommandExecution::NativeArgv { executable, args } => {
                    let path = std::path::Path::new(&executable);
                    // Windows resolves a relative executable before applying
                    // the child's current_dir. Resolve explicit paths here;
                    // bare program names still use the native PATH lookup.
                    let executable = if path.is_relative() && path.components().count() > 1 {
                        cwd.join(path)
                    } else {
                        path.to_path_buf()
                    };
                    let mut c = Command::new(executable);
                    c.args(args);
                    c
                }
                CommandExecution::Shell { script } => {
                    shell_command(&script, &cwd, marker.as_deref(), shell.as_ref().unwrap())
                }
            };
            command.stdin(Stdio::null());
            if let Some(env) = self
                .inherited_env
                .read()
                .expect("inherited env lock")
                .as_ref()
            {
                // The snapshot replaces the host environment: host-only values stay out.
                command.env_clear().envs(env.iter().cloned());
            }
            if let Some(shell) = &shell {
                shell::configure_environment(&mut command, marker.as_deref(), shell);
            }
            command
        };
        let timeout = unsigned(input, "timeoutMs", None)?;
        ensure!(timeout != Some(0), "timeoutMs must be positive");
        let sync_ms = config.sync_timeout_secs.saturating_mul(1000);
        let sync_waiting = input.get("background").and_then(Value::as_bool) != Some(true)
            && exec_yield_ms(input, sync_ms)? > 0;
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow!("process registry poisoned"))?;
        // The registry lock covers both capacity checking and insertion. The
        // dispatcher still needs a reservation boundary before its effect row.
        let active = sessions
            .values()
            .filter(|session| {
                session
                    .state
                    .lock()
                    .is_ok_and(|state| state.status.is_none())
            })
            .collect::<Vec<_>>();
        if let Some(max) = config.max_jobs {
            ensure!(
                active.len() < max,
                "exec.max_jobs limit ({max}) reached; cancel a running job and retry"
            );
        }
        if let Some(max) = config.max_jobs_per_session {
            ensure!(
                active
                    .iter()
                    .filter(|session| session.owner == context.session_id)
                    .count()
                    < max,
                "exec.max_jobs_per_session limit ({max}) reached; cancel a session job and retry"
            );
        }
        let (stdout_output, stderr_output, mut spool_paths) =
            self.outputs(&context.session_id, &id, config.max_output_bytes)?;
        if let Some(marker) = &marker {
            spool_paths.push(marker.clone());
        }
        command
            .current_dir(shell::start_directory(&cwd, shell.as_ref()))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let spawned = bubblepaw_process::spawn(&mut command);
        let (mut child, tree) = match spawned {
            Ok(child) => child,
            Err(error) => {
                drop(stdout_output);
                drop(stderr_output);
                for path in &spool_paths {
                    let _ = fs::remove_file(path);
                }
                if let Some(directory) = spool_paths.first().and_then(|path| path.parent()) {
                    let _ = fs::remove_dir(directory);
                }
                return Err(if input["command"].is_object() {
                    anyhow!(
                        "could not launch experimental cmd native executable; shell builtins and aliases require a raw string: {error}"
                    )
                } else {
                    anyhow!("could not launch command: {error}")
                });
            }
        };
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("stderr pipe unavailable"))?;
        let session = Arc::new(ProcessSession {
            store: self.store.get().cloned(),
            diagnostics: self.diagnostics.get().cloned().unwrap_or_default(),
            retired: AtomicBool::new(false),
            finalized: AtomicBool::new(false),
            owner: context.session_id.clone(),
            handle: format!("process:{id}"),
            invocation_id: context.invocation_id.clone(),
            command: display_command,
            created: Instant::now(),
            stop: CancellationToken::new(),
            stdout: Arc::new(Mutex::new(stdout_output)),
            stderr: Arc::new(Mutex::new(stderr_output)),
            read_cursor: Mutex::new((0, 0)),
            state: Mutex::new(ProcessState {
                sync_waiting,
                ..ProcessState::default()
            }),
            changed: Notify::new(),
            foreground_changed: Notify::new(),
            spool_paths,
            full_output: Mutex::new(None),
            tree,
        });
        sessions.insert(id.clone(), session.clone());
        drop(sessions);
        let owned = session.clone();
        let cancellation = context.cancellation.clone();
        let notices = self.wake_coordinator();
        let handle = format!("process:{id}");
        let completed_handle = handle.clone();
        let start = cwd.clone();
        tokio::spawn(async move {
            let stdout_task = tokio::spawn(drain(stdout, owned.stdout.clone()));
            let stderr_task = tokio::spawn(drain(stderr, owned.stderr.clone()));
            let deadline = async {
                match timeout {
                    Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                    None => std::future::pending().await,
                }
            };
            let (exit, cancelled, timed_out) = tokio::select! {
                exit = child.wait() => (exit.ok().and_then(|s| s.code()), false, false),
                _ = owned.stop.cancelled() => (None, true, false),
                _ = cancellation.cancelled() => (None, true, false),
                _ = deadline => (None, false, true),
            };
            // Kill the whole tree once the command ends, so a backgrounded
            // descendant of a normally exiting shell does not outlive its owner.
            // Doing this before draining also releases inherited output pipes.
            owned.tree.kill();
            if cancelled || timed_out {
                let _ = child.kill().await;
            }
            for (mut task, output) in [(stdout_task, &owned.stdout), (stderr_task, &owned.stderr)] {
                if tokio::time::timeout(Duration::from_secs(2), &mut task)
                    .await
                    .is_err()
                {
                    task.abort();
                    if let Ok(mut output) = output.lock() {
                        output.error = true;
                    }
                }
            }
            // A killed shell never ran its exit handler, so only a clean exit can
            // report a directory change.
            let note = marker
                .as_ref()
                .zip(shell.as_ref())
                .filter(|_| !cancelled && !timed_out)
                .and_then(|(marker, shell)| cwd_note(marker, &start, shell));
            if let Some(marker) = &marker {
                let _ = fs::remove_file(marker);
            }
            let notice = if let Ok(mut state) = owned.state.lock() {
                state.status = Some(ProcessStatus {
                    exit_code: exit,
                    cancelled,
                    timed_out,
                    note,
                });
                prepare_notice(&mut state)
            } else {
                None
            };
            if let Some(status) = notice {
                publish_notice(&owned, &completed_handle, &status, &notices);
            }
            if cancelled {
                remove_spool(&owned);
            }
            owned.finalized.store(true, Ordering::Release);
            owned.changed.notify_waiters();
            owned.foreground_changed.notify_waiters();
        });
        Ok((handle, session))
    }
}
