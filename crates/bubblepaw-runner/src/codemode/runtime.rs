use super::bootstrap::BOOTSTRAP;
use super::view::{HostCall, Owner, WaitKind};
use super::{MAX_CODE, MAX_OUTPUT_BYTES, MAX_PENDING, MEMORY_LIMIT};
use anyhow::{Result, anyhow};
use rquickjs::{Context, Ctx, Function, Object, Persistent, Runtime};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

pub(super) struct Engine {
    // Persistent values must drop before their context/runtime.
    pub(super) api: Persistent<Object<'static>>,
    pub(super) context: Context,
    pub(super) runtime: Runtime,
    pub(super) calls: mpsc::Receiver<HostCall>,
    pub(super) current: Arc<Mutex<Option<Owner>>>,
    pub(super) deadline: Arc<Mutex<Option<Instant>>>,
    pub(super) inflight: Arc<AtomicUsize>,
}

impl Engine {
    pub(super) fn new() -> Result<Self> {
        let runtime = Runtime::new().map_err(|e| anyhow!(e.to_string()))?;
        runtime.set_memory_limit(MEMORY_LIMIT);
        runtime.set_max_stack_size(256 * 1024);
        let deadline: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let current: Arc<Mutex<Option<Owner>>> = Arc::new(Mutex::new(None));
        let d = deadline.clone();
        let owner = current.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            owner
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|o| o.context.cancellation.is_cancelled())
                || d.lock().unwrap().is_some_and(|d| Instant::now() >= d)
        })));
        let context = Context::full(&runtime).map_err(|e| anyhow!(e.to_string()))?;
        let (sender, calls) = mpsc::channel();
        let owner = current.clone();
        let emit_owner = current.clone();
        let inflight = Arc::new(AtomicUsize::new(0));
        let queue_count = inflight.clone();
        let api = context
            .with(|ctx| -> rquickjs::Result<_> {
                let enqueue = Function::new(
                    ctx.clone(),
                    move |ctx: Ctx<'_>,
                          execution: String,
                          id: String,
                          name: String,
                          encoded: String|
                          -> rquickjs::Result<()> {
                        let current = owner.lock().unwrap();
                        if !current.as_ref().is_some_and(|o| {
                            o.id == execution && !o.context.cancellation.is_cancelled()
                        }) {
                            return Err(rquickjs::Exception::throw_message(
                                &ctx,
                                "Cell no longer owns this capability",
                            ));
                        }
                        if encoded.len() > MAX_CODE {
                            return Err(rquickjs::Exception::throw_message(
                                &ctx,
                                "Tool input too large",
                            ));
                        }
                        let input = serde_json::from_str(&encoded).map_err(|_| {
                            rquickjs::Exception::throw_message(&ctx, "Invalid tool input")
                        })?;
                        #[allow(deprecated)]
                        // fetch_update supports the workspace's Rust 1.88 MSRV.
                        let reserved =
                            queue_count.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                                (v < MAX_PENDING).then_some(v + 1)
                            });
                        if reserved.is_err() {
                            return Err(rquickjs::Exception::throw_message(
                                &ctx,
                                "Pending host-call limit reached",
                            ));
                        }
                        let wait = WaitKind::for_call(&name, &input);
                        wait.enqueue(&mut current.as_ref().unwrap().view.lock().unwrap());
                        sender
                            .send(HostCall {
                                id,
                                name,
                                input,
                                wait,
                            })
                            .map_err(|_| rquickjs::Exception::throw_message(&ctx, "Worker stopped"))
                    },
                )?;
                let emit = Function::new(
                    ctx.clone(),
                    move |ctx: Ctx<'_>,
                          execution: String,
                          encoded: String|
                          -> rquickjs::Result<()> {
                        if encoded.len() > MAX_OUTPUT_BYTES {
                            return Err(rquickjs::Exception::throw_message(
                                &ctx,
                                "Output too large",
                            ));
                        }
                        let owner = emit_owner.lock().unwrap();
                        let owner =
                            owner
                                .as_ref()
                                .filter(|o| o.id == execution)
                                .ok_or_else(|| {
                                    rquickjs::Exception::throw_message(
                                        &ctx,
                                        "Cell no longer owns output",
                                    )
                                })?;
                        let value = serde_json::from_str(&encoded).map_err(|_| {
                            rquickjs::Exception::throw_message(&ctx, "Invalid output")
                        })?;
                        owner
                            .output(value)
                            .map_err(|e| rquickjs::Exception::throw_message(&ctx, &e.to_string()))
                    },
                )?;
                let factory: Function = ctx.eval(BOOTSTRAP)?;
                let api: Object = factory.call((enqueue, emit))?;
                Ok(Persistent::save(&ctx, api))
            })
            .map_err(|e| anyhow!(e.to_string()))?;
        Ok(Self {
            api,
            context,
            runtime,
            calls,
            current,
            deadline,
            inflight,
        })
    }

    pub(super) fn inspection(&self) -> Result<Value> {
        self.context
            .with(|ctx| {
                let api = self.api.clone().restore(&ctx)?;
                let inspect: Function = api.get("inspect")?;
                inspect.call::<_, String>(())
            })
            .map_err(|e| anyhow!(e.to_string()))
            .and_then(|s| Ok(serde_json::from_str(&s)?))
    }
}

pub(super) fn js_error(ctx: &Ctx<'_>, error: rquickjs::Error) -> anyhow::Error {
    js_cell_error(ctx, error, 3)
}

pub(super) fn js_cell_error(
    ctx: &Ctx<'_>,
    error: rquickjs::Error,
    line_offset: u64,
) -> anyhow::Error {
    if error.is_exception() {
        let thrown = ctx.catch();
        let text = thrown
            .as_object()
            .and_then(|o| o.get::<_, String>("message").ok())
            .or_else(|| thrown.as_string().and_then(|s| s.to_string().ok()))
            .unwrap_or_else(|| "JavaScript exception".into());
        let mut text = text.chars().take(1024).collect::<String>();
        if let Some(stack) = thrown
            .as_object()
            .and_then(|o| o.get::<_, String>("stack").ok())
            && let Some((_, position)) = stack.split_once("<input>:")
        {
            let mut numbers = position.split(|c: char| !c.is_ascii_digit());
            if let Some(line) = numbers.next().and_then(|n| n.parse::<u64>().ok()) {
                let line = line.saturating_sub(line_offset).max(1);
                text.push_str(&format!(" (line {line}"));
                if let Some(column) = numbers.next().and_then(|n| n.parse::<u64>().ok()) {
                    text.push_str(&format!(", column {column}"));
                }
                text.push(')');
            }
        }
        anyhow!(text)
    } else {
        anyhow!(error.to_string())
    }
}
