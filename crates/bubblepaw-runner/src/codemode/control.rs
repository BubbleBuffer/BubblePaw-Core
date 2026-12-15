use super::CodeMode;
use super::output::DEFAULT_OUTPUT_TOKENS;
use super::view::Command;
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

impl CodeMode {
    pub fn status(&self, session: &str) -> Value {
        let mut envs = self.environments.lock().unwrap();
        envs.retain(|_, env| {
            !(env.closed.load(Ordering::Acquire)
                && env
                    .join
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|j| j.is_finished()))
        });
        json!({
            "environments": envs
                .iter()
                .filter(|((s, _), _)| s == session)
                .map(|((_, name), env)| env.view.lock().unwrap().json(name))
                .collect::<Vec<_>>()
        })
    }

    pub fn control(&self, session: &str, input: Value) -> Result<Value> {
        let action = input["action"].as_str().unwrap_or("inspect");
        let name = input["environment"].as_str().unwrap_or("main");
        if action == "inspect" && input.get("environment").is_none() {
            return Ok(serde_json::from_str(&self.output_budget.limit(
                session,
                &self.status(session).to_string(),
                &[],
                DEFAULT_OUTPUT_TOKENS,
            ))?);
        }
        let env = self.environment(session, name, action == "create")?;
        let mut view = env.view.lock().unwrap();
        match action {
            "create" | "inspect" => {}
            "background" => {
                ensure!(
                    view.execution_id.is_some() && view.waiting > 0,
                    "Only a cell with a pending explicit wait can background"
                );
                view.background = true;
                view.status = "background".into();
                env.notify.notify_one();
            }
            "wake" => {
                ensure!(
                    view.time_waiting > 0,
                    "Wake requires a pending time wait; operation waits cannot be force-completed"
                );
                env.wake_epoch.fetch_add(1, Ordering::AcqRel);
                env.wake.notify_waiters();
                view.background = false;
                view.status = if view.execution_id.is_none() {
                    "idle"
                } else if view.waiting > 0 {
                    "waiting"
                } else {
                    "running"
                }
                .into();
            }
            "cancel" => {
                if let Some(c) = env.cancellation.lock().unwrap().as_ref() {
                    c.cancel();
                }
            }
            "reset" | "close" => {
                ensure!(
                    view.execution_id.is_none() || input["cancel"].as_bool() == Some(true),
                    "Environment is busy; cancel it first or pass cancel:true"
                );
                if let Some(c) = env.cancellation.lock().unwrap().as_ref() {
                    c.cancel();
                }
                if action == "close" {
                    env.closed.store(true, Ordering::Release);
                    view.status = "closing".into();
                } else {
                    view.resetting = true;
                    view.status = "resetting".into();
                }
                env.sender.send(if action == "close" {
                    Command::Close
                } else {
                    Command::Reset
                })?;
            }
            _ => bail!("Unknown environment action: {action}"),
        }
        let result = if action == "inspect" {
            view.inspection(name)
        } else {
            view.json(name)
        };
        drop(view);
        // Nested inspection must itself fit the host dispatcher's byte cap,
        // and cannot re-expose a large eventual background return.
        Ok(serde_json::from_str(&self.output_budget.limit(
            session,
            &result.to_string(),
            &[],
            DEFAULT_OUTPUT_TOKENS,
        ))?)
    }

    pub(crate) fn inspected_images(
        &self,
        session: &str,
        input: &Value,
    ) -> crate::images::ImageBatch {
        let mut images = crate::images::ImageBatch::default();
        if input["action"].as_str().unwrap_or("inspect") != "inspect" {
            return images;
        }
        let selected = input["environment"].as_str();
        for ((owner, name), environment) in self.environments.lock().unwrap().iter() {
            if owner == session && selected.is_none_or(|selected| selected == name) {
                let batch = environment.view.lock().unwrap().images.clone();
                if let Some(batch) = batch {
                    images.merge(&batch.lock().unwrap());
                }
            }
        }
        images
    }

    /// Explicit host wait release. Ordinary accepted steering does not call it.
    /// This does not cancel the continuation or its nested operations.
    pub fn background_waits(&self, session: &str) -> usize {
        let envs = self.environments.lock().unwrap();
        let mut count = 0;
        for ((s, _), env) in envs.iter().filter(|((s, _), _)| s == session) {
            let _ = s;
            let mut view = env.view.lock().unwrap();
            if view.background_on_steer() {
                count += 1;
                env.notify.notify_one();
            }
        }
        count
    }

    pub fn cancel_session(&self, session: &str) -> usize {
        let envs = self.environments.lock().unwrap();
        let mut count = 0;
        for ((s, _), env) in envs.iter() {
            if s == session
                && let Some(c) = env.cancellation.lock().unwrap().as_ref()
            {
                c.cancel();
                count += 1;
            }
        }
        count
    }

    pub async fn shutdown(&self) {
        let envs = std::mem::take(&mut *self.environments.lock().unwrap());
        let mut joins = Vec::new();
        for env in envs.into_values() {
            env.closed.store(true, Ordering::Release);
            if let Some(c) = env.cancellation.lock().unwrap().as_ref() {
                c.cancel();
            }
            let _ = env.sender.send(Command::Close);
            if let Some(j) = env.join.lock().unwrap().take() {
                joins.push(j);
            }
        }
        let _ = tokio::task::spawn_blocking(move || {
            for j in joins {
                let _ = j.join();
            }
        })
        .await;
    }
}
