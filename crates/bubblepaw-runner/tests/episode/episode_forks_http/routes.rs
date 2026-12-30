use super::*;

fn registry_insert(
    reg: &mut ProviderRegistry,
    name: &str,
    prov: Arc<dyn Provider>,
    fb: Vec<String>,
) -> Result<()> {
    reg.insert(name, prov)?;
    reg.set_model_fallbacks("opencode-free/flash-free".into(), fb)?;
    Ok(())
}

#[tokio::test]
async fn successful_go_main_route_is_used_for_fork_without_changing_main_route_selection()
-> Result<()> {
    let f = fixture(vec![
        reply("warm Go"),
        reply("# Go episode\nObserved failure.\nOpen: fix"),
        reply("continue Go"),
    ])
    .await?;
    let free = Arc::new(UnavailableFree(Mutex::new(0)));
    let mut reg = ProviderRegistry::new("opencode-free", free.clone());
    registry_insert(
        &mut reg,
        "opencode",
        f.registry.route("opencode/flash").1,
        vec!["opencode/flash".into()],
    )?;
    let reg = Arc::new(reg);
    let mut primary = request();
    primary.model = "opencode-free/flash-free".into();
    let warmed = reg
        .generate(primary.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    assert_eq!(
        ProviderRegistry::selected_model(&warmed),
        Some("opencode/flash")
    );
    let mut captured = primary.clone();
    captured.model = ProviderRegistry::selected_model(&warmed).unwrap().into();
    models(reg.clone(), None)?
        .summarize_fork(input(), fork(reg.clone(), captured))
        .await?;
    let continued = reg
        .generate(primary, Arc::new(|_| {}), CancellationToken::new())
        .await?;
    assert_eq!(
        (
            ProviderRegistry::selected_model(&continued),
            *free.0.lock().unwrap()
        ),
        (Some("opencode/flash"), 1)
    );
    let rows = f.wire.requests.lock().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|(_, b)| b["model"] == "flash"));
    assert_eq!(
        rows[0].1["messages"],
        Value::Array(rows[1].1["messages"].as_array().unwrap()[..5].to_vec())
    );
    assert_eq!(rows[0].1, rows[2].1);
    Ok(())
}

#[tokio::test]
async fn invalid_free_reply_retries_paid_with_full_fork_shape_and_preserves_main_route()
-> Result<()> {
    let f = fixture(vec![
        reply("main warm"),
        reply("\n<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"poll\">{\"handle\":\"process:pending\"}</｜DSML｜ invoke>\n</｜DSML｜ calls>"),
        reply("# Repair\nFailure remains [source-t]. Open: repair."),
        reply("main continues"),
    ])
    .await?;
    let prov = f.registry.route("opencode/flash").1;
    let mut reg = ProviderRegistry::new("opencode-free", prov.clone());
    reg.insert("opencode", prov)?;
    reg.set_model_fallbacks("opencode-free/flash".into(), vec!["opencode/flash".into()])?;
    let reg = Arc::new(reg);
    let mut original = request();
    original.model = "opencode-free/flash".into();
    let canonical_before = serde_json::to_value(&original)?;
    reg.generate(original.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    let res = models(reg.clone(), None)?
        .summarize_fork(input(), fork(reg.clone(), original.clone()))
        .await?;
    assert_eq!(
        res.summary,
        "# Repair\nFailure remains [source-t]. Open: repair."
    );
    assert_eq!(
        (
            res.usage.input_tokens,
            res.usage.output_tokens,
            res.usage.cache_read_tokens
        ),
        (1002, 46, 800)
    );
    reg.generate(original.clone(), Arc::new(|_| {}), CancellationToken::new())
        .await?;
    assert_eq!(serde_json::to_value(original)?, canonical_before);
    let rows = f.wire.requests.lock().unwrap();
    assert_eq!(rows.len(), 4);
    let prefix = rows[0].1["messages"].as_array().unwrap();
    for idx in [1, 2] {
        assert_eq!(
            &rows[idx].1["messages"].as_array().unwrap()[..prefix.len()],
            prefix
        );
        assert_eq!(
            (&rows[idx].1["tools"], &rows[idx].1["reasoning_effort"]),
            (&rows[0].1["tools"], &rows[0].1["reasoning_effort"])
        );
        assert!(!rows[idx].1.to_string().contains("BOUNDED_INPUT_SENTINEL"));
    }
    assert_eq!((&rows[1].1, &rows[0].1), (&rows[2].1, &rows[3].1));
    Ok(())
}

#[tokio::test]
async fn paid_route_recomputes_its_own_native_source_mapping() -> Result<()> {
    let f = fixture(vec![
        reply("<tool_call>invalid</tool_call>"),
        reply("# Paid\nRecorded [source-a]. Open: none."),
    ])
    .await?;
    let prov = f.registry.route("opencode/flash").1;
    let mut reg = ProviderRegistry::new("opencode-free", prov.clone());
    reg.insert("opencode", prov)?;
    reg.set_model_fallbacks(
        "opencode-free/flash".into(),
        vec!["opencode/paid-flash".into()],
    )?;
    let reg = Arc::new(reg);
    let mut original = request();
    original.model = "opencode-free/flash".into();
    models(reg.clone(), None)?
        .summarize_fork(input(), fork(reg, original))
        .await?;
    let rows = f.wire.requests.lock().unwrap();
    assert_eq!(rows.len(), 2);
    for idx in 0..2 {
        let msgs = rows[idx].1["messages"].as_array().unwrap();
        let ctrl = msgs.last().unwrap()["content"].as_str().unwrap();
        assert!(
            ctrl.contains("Numbers of these messages:\n0 user\n1 assistant: js\n2 result")
                && rows[idx].1.to_string().contains("MIDDLE_EXACT_FAILURE")
        );
        assert!(!rows[idx].1.to_string().contains("BOUNDED_INPUT_SENTINEL"));
    }
    Ok(())
}
