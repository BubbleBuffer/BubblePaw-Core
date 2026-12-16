use super::*;

struct ApplyContext {
    prepares: AtomicUsize,
    applied: std::sync::atomic::AtomicBool,
}
#[async_trait]
impl ContextPreparation for ApplyContext {
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<PreparedContext> {
        self.prepares.fetch_add(1, Ordering::SeqCst);
        let mut request = call.request;
        // A disposable host projection cannot replace the run's completion contract.
        request.tools.clear();
        request.output_schema = Some(JsonSchema::new("wrong", json!({"type":"string"})).unwrap());
        Ok(PreparedContext {
            request,
            notice: None,
            usage: None,
        })
    }
    fn take_prefix_change(&self, _: &str) -> Option<String> {
        (self.prepares.load(Ordering::SeqCst) >= 2 && !self.applied.swap(true, Ordering::SeqCst))
            .then(|| "lcm_apply".into())
    }
}

#[tokio::test]
async fn newly_required_result_survives_projection_reload_and_apply_with_the_original_chat_tools()
-> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("apply")?.id;
    let provider = Arc::new(Scripted {
        replies: Mutex::new(
            vec![
                text("initial ordinary run"),
                submit(json!({"answer":"invalid"})),
                submit(json!({"answer":6})),
            ]
            .into(),
        ),
        ..Default::default()
    });
    let generation = Arc::new(AtomicUsize::new(1));
    let resolver = {
        let generation = generation.clone();
        Arc::new(move || {
            ToolRegistry::new().with_generation(generation.fetch_add(1, Ordering::SeqCst) as u64)
        }) as ToolRegistryResolver
    };
    let harness = Harness::new(
        store,
        provider.clone(),
        ToolRegistry::new(),
        HarnessConfig {
            context: Arc::new(ApplyContext {
                prepares: AtomicUsize::new(0),
                applied: std::sync::atomic::AtomicBool::new(false),
            }),
            registry_resolver: Some(resolver),
            ..Default::default()
        },
    );
    let initial = harness
        .prompt(&session, "warm", RunOptions::default())
        .await?;
    assert_eq!(initial.status, "completed", "{:?}", initial.error);
    let run = harness.prompt(&session, "compute", options()).await?;
    assert_eq!(run.status, "completed", "{:?}", run.error);
    assert_eq!(run.text.as_deref(), Some(r#"{"answer":6}"#));
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(
            serde_json::to_vec(&request.tools)?,
            serde_json::to_vec(&requests[0].tools)?
        );
        assert_eq!(request.system_prompt, requests[0].system_prompt);
        assert!(
            !request
                .tools
                .iter()
                .any(|tool| tool.name == "submit_result")
        );
        assert!(request.output_schema.is_none());
    }
    let marker = format!("<harness kind=\"result_schema:{}\">", run.id);
    let current = requests[1]
        .messages
        .iter()
        .find_map(|message| {
            message
                .text()
                .split_once(&marker)?
                .1
                .split_once("</harness>")
                .map(|(body, _)| body.to_owned())
        })
        .expect("the current result contract is supplied in a run-start notice");
    let definition = current
        .lines()
        .find_map(|line| serde_json::from_str::<ToolDefinition>(line).ok())
        .expect("notice contains a complete current tool definition");
    assert_eq!(definition.name, "submit_result");
    assert_eq!(
        definition.input_schema,
        options().output_schema.unwrap().schema
    );
    Ok(())
}
