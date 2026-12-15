use super::output::{OutputBudget, with_state_notices};
use super::runtime::Engine;
use super::view::{CellCommand, Command, Environment, Owner};
use crate::artifacts::ArtifactStore;
use anyhow::anyhow;
use bubblepaw_core::CancellationToken;
use serde_json::json;
use std::{
    sync::{Arc, atomic::Ordering, mpsc},
    time::Duration,
};

pub(super) fn worker(
    receiver: mpsc::Receiver<Command>,
    env: Arc<Environment>,
    artifacts: Arc<ArtifactStore>,
    output_budget: Arc<OutputBudget>,
    idle_limit: Duration,
) {
    let view = &env.view;
    let cancellation = &env.cancellation;
    let notify = &env.notify;
    let closed = &env.closed;
    let mut engine = Engine::new();
    while let Ok(command) = receiver.recv() {
        match command {
            Command::Close => break,
            Command::Reset => {
                engine = Engine::new();
                let mut v = view.lock().unwrap();
                v.generation += 1;
                v.state = json!([]);
                v.status = "idle".into();
                v.last_error = None;
                v.last_result = None;
                v.images = None;
                v.result_execution_id = None;
                v.state_changes = vec!["state reset (environment reset)".to_owned()];
                v.pending_reset_notice = Some("state reset (environment reset)".to_owned());
                v.resetting = false;
            }
            Command::Execute(command) => {
                let CellCommand {
                    context,
                    dispatcher,
                    code,
                    name,
                    handle,
                    max_output_tokens,
                    images,
                    done,
                } = *command;
                let id = view.lock().unwrap().execution_id.clone().unwrap();
                let generation = view.lock().unwrap().generation;
                let dispatcher = dispatcher.with_execution(&id, &name, generation);
                let owner = Owner {
                    context,
                    dispatcher,
                    id,
                    generation,
                    environment: name.clone(),
                    view: view.clone(),
                    wake: env.wake.clone(),
                    wake_epoch: env.wake_epoch.clone(),
                    idle_limit,
                    images,
                };
                let result = match &mut engine {
                    Ok(e) => e.execute(owner.clone(), code, artifacts.clone(), handle),
                    Err(e) => Err(anyhow!(e.to_string())),
                };
                let mut v = view.lock().unwrap();
                let result = result.map_err(|error| {
                    if let Some(diagnostic) = &v.last_process_diagnostic {
                        let error = error.to_string();
                        if error.contains(diagnostic.as_str()) {
                            anyhow!(error)
                        } else {
                            anyhow!("{error}\nLast native command outcome: {diagnostic}")
                        }
                    } else {
                        error
                    }
                });
                let result = result.map_err(|error| {
                    let notices = ["state reset (failed/cancelled cell)".to_owned()];
                    anyhow!(with_state_notices(error.to_string(), &notices))
                });
                v.execution_id = None;
                v.waiting = 0;
                v.sync_exec_waiting = 0;
                v.queued_other_waiting = 0;
                v.time_waiting = 0;
                v.background = false;
                v.status = if v.resetting { "resetting" } else { "idle" }.into();
                if let Err(e) = &result {
                    v.last_error = Some(e.to_string());
                    v.generation += 1;
                    v.state = json!([]);
                    engine = Engine::new();
                    v.state_changes = vec!["state reset (failed/cancelled cell)".to_owned()];
                    v.pending_reset_notice =
                        Some("state reset (previous failed/cancelled cell)".to_owned());
                } else if let Ok(cell) = &result {
                    v.state_changes = cell.state_changes.clone();
                    v.pending_reset_notice = None;
                    if cell.value.is_some() {
                        v.result_execution_id = Some(owner.id.clone());
                    }
                }
                *cancellation.lock().unwrap() = None;
                let mut summary = v.result(&name);
                summary["execution_id"] = json!(owner.id);
                summary.as_object_mut().unwrap().remove("state_changes");
                let response = result
                    .map(|cell| {
                        let has_return = cell.value.is_some();
                        let content = output_budget.cell_reply(
                            &owner.context.session_id,
                            cell.value.unwrap_or(summary),
                            &cell.state_changes,
                            max_output_tokens,
                            &v,
                        );
                        if has_return {
                            v.last_result =
                                serde_json::from_str(content.split("\n[---]\n").next().unwrap())
                                    .ok();
                        }
                        content
                    })
                    .map_err(|error| {
                        if v.logs.is_empty() && v.logs_omitted == 0 {
                            error
                        } else {
                            let error = error.to_string();
                            let message = error.split("\n[---]\n").next().unwrap();
                            anyhow!(output_budget.cell_reply(
                                &owner.context.session_id,
                                json!({"error": message}),
                                &v.state_changes,
                                max_output_tokens,
                                &v,
                            ))
                        }
                    });
                let generation = v.generation;
                let error = v.last_error.clone();
                drop(v);
                let mut completion_context = owner.context.clone();
                completion_context.cancellation = CancellationToken::new();
                let completion = owner.dispatcher.emit_output(
                    &completion_context,
                    &owner.id,
                    json!({
                        "type": "execution",
                        "environment": name,
                        "generation": owner.generation,
                        "next_generation": generation,
                        "status": if response.is_ok() { "completed" } else { "failed" },
                        "error": error,
                    }),
                );
                if let Err(error) = completion {
                    view.lock().unwrap().last_error =
                        Some(format!("Could not persist execution completion: {error}"));
                }
                let _ = done.send(response);
                notify.notify_one();
                if closed.load(Ordering::Acquire) {
                    break;
                }
            }
        }
    }
}
