use super::host_calls::host_call;
use super::output::{MAX_SERIALIZED_RETURN_BYTES, bounded_notices};
use super::runtime::{Engine, js_cell_error, js_error};
use super::view::{CellResult, Completion, Owner, WaitKind};
use super::{JS_BUDGET, MAX_PENDING};
use crate::artifacts::ArtifactStore;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use bubblepaw_core::track_approval_waits;
use rquickjs::{Function, Persistent, Promise, Value as JsValue};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

impl Engine {
    pub(super) fn execute(
        &mut self,
        owner: Owner,
        code: String,
        artifacts: Arc<ArtifactStore>,
        handle: tokio::runtime::Handle,
    ) -> Result<CellResult> {
        *self.current.lock().unwrap() = Some(owner.clone());
        let definitions = owner
            .dispatcher
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect::<Vec<_>>();
        let names = definitions
            .into_iter()
            .filter(|n| n != "wait")
            .collect::<Vec<_>>();
        let names = serde_json::to_string(&names)?;
        let mut budget = JS_BUDGET;
        *self.deadline.lock().unwrap() = Some(Instant::now() + budget);
        let start = Instant::now();
        let promise = self.context.with(|ctx| -> Result<_> {
            let api = self.api.clone().restore(&ctx)?;
            let execute: Function = api.get("execute")?;
            let promise: Promise = execute
                .call((owner.id.clone(), code, names))
                .map_err(|e| js_cell_error(&ctx, e, 2))?;
            Ok(Persistent::save(&ctx, promise))
        })?;
        budget = budget.saturating_sub(start.elapsed());
        *self.deadline.lock().unwrap() = None;
        let (sender, receiver) = mpsc::channel::<Completion>();
        let mut completions = VecDeque::new();
        let mut pending = BTreeMap::<String, (bool, tokio::task::JoinHandle<()>)>::new();
        let mut queued = VecDeque::new();
        let mut idle_since = Instant::now();
        // Time waiting for a person's approval is neither idle nor call time.
        let approval_waits = Arc::new(AtomicUsize::new(0));
        let result = (|| -> Result<CellResult> {
            loop {
                ensure!(!owner.context.cancellation.is_cancelled(), "Cell cancelled");
                ensure!(!budget.is_zero(), "Active JavaScript time limit exceeded");
                queued.extend(self.calls.try_iter());
                while let Some(call) = queued.pop_front() {
                    ensure!(
                        pending.len() < MAX_PENDING,
                        "Pending host-call limit reached"
                    );
                    let kind = call.wait;
                    let is_wait = kind.is_wait();
                    let is_time = kind == WaitKind::Time;
                    let initial_wake_epoch = owner.wake_epoch.load(Ordering::Acquire);
                    {
                        let mut view = owner.view.lock().unwrap();
                        if is_wait {
                            view.waiting += 1;
                            if kind == WaitKind::SyncExec {
                                view.sync_exec_waiting += 1;
                            } else {
                                view.queued_other_waiting =
                                    view.queued_other_waiting.saturating_sub(1);
                            }
                        }
                        if is_time {
                            view.time_waiting += 1;
                        }
                        if let Some(h) = call.input["handle"].as_str()
                            && h.len() <= 256
                            && view.handles.len() < MAX_PENDING
                            && !view.handles.iter().any(|v| v == h)
                        {
                            view.handles.push(h.to_owned());
                        }
                        if !view.background {
                            view.status = if view.waiting > 0 {
                                "waiting"
                            } else {
                                "running"
                            }
                            .into();
                        }
                    }
                    let id = call.id.clone();
                    let job_id = id.clone();
                    let tx = sender.clone();
                    let o = owner.clone();
                    let store = artifacts.clone();
                    let waits = approval_waits.clone();
                    let job = handle.spawn(track_approval_waits(approval_waits.clone(), async move {
                        let result = if is_wait {
                            if is_time {
                                let notified = o.wake.notified();
                                tokio::pin!(notified);
                                notified.as_mut().enable();
                                if o.wake_epoch.load(Ordering::Acquire) != initial_wake_epoch {
                                    Ok(json!({"status": "woken", "reason": "user"}))
                                } else {
                                    tokio::select! {
                                        _ = notified => Ok(json!({"status": "woken", "reason": "user"})),
                                        result = host_call(&o, call, store) => result,
                                    }
                                }
                            } else {
                                host_call(&o, call, store).await
                            }
                        } else {
                            idle_limited(host_call(&o, call, store), &waits, o.idle_limit).await
                        };
                        let _ = tx.send(Completion {
                            id: job_id,
                            wait: kind,
                            result,
                        });
                    }));
                    pending.insert(id.clone(), (is_wait, job));
                }
                completions.extend(receiver.try_iter());
                while let Some(done) = completions.pop_front() {
                    idle_since = Instant::now();
                    self.inflight.fetch_sub(1, Ordering::AcqRel);
                    pending.remove(&done.id);
                    let (ok, encoded) = match done.result {
                        Ok(v) => (true, v.to_string()),
                        Err(e) => (false, e.to_string()),
                    };
                    ensure!(
                        encoded.len() <= 2 * 1024 * 1024,
                        "Tool result exceeds 2 MiB; use file output instead"
                    );
                    if done.wait.is_wait() {
                        let mut view = owner.view.lock().unwrap();
                        view.waiting = view.waiting.saturating_sub(1);
                        if done.wait == WaitKind::SyncExec {
                            view.sync_exec_waiting = view.sync_exec_waiting.saturating_sub(1);
                        }
                        if done.wait == WaitKind::Time {
                            view.time_waiting = view.time_waiting.saturating_sub(1);
                        }
                        if !view.background {
                            view.status = if view.waiting == 0 {
                                "running"
                            } else {
                                "waiting"
                            }
                            .into();
                        }
                        idle_since = Instant::now();
                    }
                    *self.deadline.lock().unwrap() = Some(Instant::now() + budget);
                    let start = Instant::now();
                    self.context.with(|ctx| -> Result<()> {
                        let api = self.api.clone().restore(&ctx)?;
                        let resolve: Function = api.get("resolve")?;
                        resolve
                            .call::<_, ()>((done.id, ok, encoded))
                            .map_err(|e| js_error(&ctx, e))
                    })?;
                    budget = budget.saturating_sub(start.elapsed());
                    *self.deadline.lock().unwrap() = None;
                }
                // Job pumping is bounded even while another explicit wait is pending.
                while self.runtime.is_job_pending() {
                    *self.deadline.lock().unwrap() = Some(Instant::now() + budget);
                    let start = Instant::now();
                    let job = self.runtime.execute_pending_job();
                    budget = budget.saturating_sub(start.elapsed());
                    *self.deadline.lock().unwrap() = None;
                    job.map_err(|_| anyhow!("JavaScript job failed or was interrupted"))?;
                    ensure!(!budget.is_zero(), "Active JavaScript time limit exceeded");
                }
                *self.deadline.lock().unwrap() = Some(Instant::now() + budget);
                let start = Instant::now();
                let settled = self.context.with(|ctx| -> Result<bool> {
                    let p = promise.clone().restore(&ctx)?;
                    match p.result::<JsValue>() {
                        Some(Ok(_)) => Ok(true),
                        Some(Err(e)) => Err(js_error(&ctx, e)),
                        None => Ok(false),
                    }
                });
                budget = budget.saturating_sub(start.elapsed());
                *self.deadline.lock().unwrap() = None;
                let settled = settled?;
                queued.extend(self.calls.try_iter());
                if settled && pending.is_empty() && queued.is_empty() {
                    break;
                }
                let waiting = owner.view.lock().unwrap().waiting;
                if waiting > 0 || approval_waits.load(Ordering::Acquire) > 0 {
                    idle_since = Instant::now();
                } else {
                    ensure!(
                        idle_since.elapsed() < owner.idle_limit,
                        "Non-wait cell idle deadline exceeded"
                    );
                }
                if queued.is_empty()
                    && let Ok(done) = receiver.recv_timeout(Duration::from_millis(50))
                {
                    completions.push_back(done);
                }
            }
            *self.deadline.lock().unwrap() = Some(Instant::now() + budget);
            let returned = self.context.with(|ctx| -> Result<Option<Value>> {
                let p = promise.clone().restore(&ctx)?;
                let value = p
                    .result::<JsValue>()
                    .context("Cell result is not settled")?
                    .map_err(|error| js_error(&ctx, error))?;
                let api = self.api.clone().restore(&ctx)?;
                let encode: Function = api.get("encodeResult")?;
                let encoded: String = encode.call((value,)).map_err(|error| js_error(&ctx, error))?;
                ensure!(
                    encoded.len() <= MAX_SERIALIZED_RETURN_BYTES,
                    "JS return value exceeds the 8 MiB serialized resource ceiling; save data in a workspace file instead"
                );
                if encoded.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(serde_json::from_str(&encoded)?))
                }
            });
            let returned = returned?;
            let mut state_changes = self.context.with(|ctx| -> Result<Vec<String>> {
                let api = self.api.clone().restore(&ctx)?;
                let notices: Function = api.get("stateNotices")?;
                let encoded: String = notices.call(()).map_err(|error| js_error(&ctx, error))?;
                Ok(serde_json::from_str(&encoded)?)
            })?;
            if let Some(notice) = owner.view.lock().unwrap().pending_reset_notice.clone() {
                state_changes.insert(0, notice);
            }
            let inspected = self.inspection();
            *self.deadline.lock().unwrap() = None;
            owner.view.lock().unwrap().state = inspected?;
            Ok(CellResult {
                value: returned,
                state_changes: bounded_notices(state_changes),
            })
        })();
        if result.is_err() {
            owner.context.cancellation.cancel();
        }
        for (_, (_, job)) in pending {
            job.abort();
        }
        *self.current.lock().unwrap() = None;
        *self.deadline.lock().unwrap() = None;
        result
    }
}

/// The non-wait host call deadline, paused while the call (or a sibling in
/// the same cell) waits for a person's approval.
async fn idle_limited(
    call: impl std::future::Future<Output = Result<Value>>,
    approval_waits: &AtomicUsize,
    idle_limit: Duration,
) -> Result<Value> {
    tokio::pin!(call);
    let mut since = Instant::now();
    loop {
        let remaining = idle_limit.saturating_sub(since.elapsed());
        tokio::select! {
            result = &mut call => return result,
            _ = tokio::time::sleep(remaining.min(Duration::from_millis(250))) => {
                if approval_waits.load(Ordering::Acquire) > 0 {
                    since = Instant::now();
                } else if since.elapsed() >= idle_limit {
                    bail!("Non-wait host call deadline exceeded");
                }
            }
        }
    }
}
