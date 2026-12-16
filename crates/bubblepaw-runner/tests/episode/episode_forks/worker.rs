use super::*;

#[derive(Default)]
pub(super) struct ForkModels {
    pub(super) forks: Mutex<Vec<EpisodeFork>>,
    pub(super) bounded: Mutex<usize>,
    pub(super) impossible: bool,
}

#[async_trait]
impl EpisodeModels for ForkModels {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        *self.bounded.lock().unwrap() += 1;
        Ok(SummaryResult {
            title: "episode".into(),
            summary: "memory".into(),
            model: "bounded".into(),
            usage: Default::default(),
            reasoning: None,
        })
    }

    async fn summarize_fork(&self, _: SummaryInput, fork: EpisodeFork) -> Result<SummaryResult> {
        if self.impossible {
            let mut e = bubblepaw_core::ProviderError::new(
                bubblepaw_core::ProviderErrorKind::Fatal,
                "no fork cut possible",
            );
            e.fork_impossible = true;
            return Err(e.into());
        }
        let model = fork.request.model.clone();
        self.forks.lock().unwrap().push(fork);
        Ok(SummaryResult {
            title: "episode".into(),
            summary: "memory".into(),
            model,
            usage: Default::default(),
            reasoning: None,
        })
    }
}

struct NoFork;
#[async_trait]
impl Provider for NoFork {
    async fn generate(
        &self,
        _: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        Ok(ModelResponse::default())
    }
}

async fn compact_with_policy(
    provider: Arc<dyn Provider>,
    summary_input: EpisodeSummaryInput,
    models: Arc<ForkModels>,
) -> Result<(Arc<ForkModels>, Result<()>)> {
    let config = SummaryConfig {
        threshold_cap: 300,
        lcm: LcmConfig {
            summary_input,
            raw_tail_tokens: 10,
            output_reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("fork.sqlite"))?;
    let session = store.create_session("fork")?.id;
    let context = Arc::new(LcmContext::new(
        store.clone(),
        provider.clone(),
        models.clone(),
        config,
        None,
    )?);
    let source = vec![
        Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.clone(),
            role: Role::User,
            origin: Some(MessageOrigin::Typed),
            content: bubblepaw_core::text_blocks("task"),
            created_at: "2026-10-18T00:00:00Z".into(),
            ..Default::default()
        },
        Message {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session.clone(),
            role: Role::Assistant,
            origin: Some(MessageOrigin::Generated),
            content: bubblepaw_core::text_blocks(
                "complete exact source with enough tokens to compact cleanly ".repeat(40),
            ),
            created_at: "2026-10-18T00:00:00Z".into(),
            ..Default::default()
        },
    ];
    store.append_batch(&source)?;
    let req = ModelRequest {
        model: "route/exact-model".into(),
        session_id: session.clone(),
        messages: source,
        ..Default::default()
    };
    context.observe_request(&session, &req, provider.clone());
    context.observe_response(&session, &ModelResponse::default());
    let res = prepare_fresh(&*context, provider, &session, req)
        .await
        .map(|_| ());
    Ok((models, res))
}

#[tokio::test]
async fn summary_input_auto_and_fork_policy_selection() -> Result<()> {
    assert_eq!(
        LcmConfig::default().summary_input,
        EpisodeSummaryInput::Auto
    );
    let models = Arc::new(ForkModels::default());
    let config = SummaryConfig {
        threshold_cap: 300,
        lcm: LcmConfig {
            raw_tail_tokens: 10,
            output_reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let f = Fixture::with_config(config, models.clone())?;
    let source = vec![
        f.message(Role::User, "task"),
        f.message(
            Role::Assistant,
            "complete exact source with enough tokens to compact cleanly ".repeat(40),
        ),
    ];
    f.store.append_batch(&source)?;
    // The tiny test threshold leaves no room for the request's output reserve.
    let mut req = f.request(source.clone());
    req.max_output_tokens = None;
    f.capture(&req);
    prepare_fresh(&*f.context, f.provider.clone(), &f.session, req).await?;
    {
        let forks = models.forks.lock().unwrap();
        assert!(
            *models.bounded.lock().unwrap() == 0
                && forks.len() == 1
                && forks[0].request.messages == source
        );
        assert!(
            forks[0].first_message_id == source[0].id && forks[0].last_message_id == source[1].id
        );
        assert_eq!(
            f.store.context_episodes(&f.session)?[0].model,
            "route/exact-model"
        );
    }
    f.context.release_session(&f.session);
    assert!(
        f.context
            .episode_fork(&f.session, &source[0].id, &source[1].id)?
            .is_none()
    );

    for (prov, input, exp_forks, exp_bounded) in [
        (
            Arc::new(Recorded::default()) as Arc<dyn Provider>,
            EpisodeSummaryInput::Auto,
            1,
            0,
        ),
        (
            Arc::new(NoFork) as Arc<dyn Provider>,
            EpisodeSummaryInput::Auto,
            0,
            1,
        ),
        (
            Arc::new(NoFork) as Arc<dyn Provider>,
            EpisodeSummaryInput::Fork,
            1,
            0,
        ),
    ] {
        let (m, res) = compact_with_policy(prov, input, Arc::new(ForkModels::default())).await?;
        res?;
        assert_eq!(
            (m.forks.lock().unwrap().len(), *m.bounded.lock().unwrap()),
            (exp_forks, exp_bounded)
        );
    }

    let impossible = || {
        Arc::new(ForkModels {
            impossible: true,
            ..Default::default()
        })
    };
    let (m_auto, r_auto) = compact_with_policy(
        Arc::new(Recorded::default()),
        EpisodeSummaryInput::Auto,
        impossible(),
    )
    .await?;
    r_auto?;
    assert_eq!(*m_auto.bounded.lock().unwrap(), 1);
    let (m_fork, r_fork) = compact_with_policy(
        Arc::new(Recorded::default()),
        EpisodeSummaryInput::Fork,
        impossible(),
    )
    .await?;
    assert!(r_fork.is_err() && *m_fork.bounded.lock().unwrap() == 0);
    Ok(())
}

#[tokio::test]
async fn pressure_catch_up_preserves_captures_and_release_discards_them() -> Result<()> {
    let models = Arc::new(ForkModels::default());
    let config = SummaryConfig {
        threshold_cap: 16_000,
        lcm: LcmConfig {
            raw_tail_tokens: 32,
            output_reserve_tokens: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let f = Fixture::with_config(config.clone(), models.clone())?;
    let source: Vec<_> = (0..10)
        .flat_map(|i| {
            [
                f.message(Role::User, format!("task {i}")),
                f.message(Role::Assistant, " exact evidence".repeat(2_000)),
            ]
        })
        .collect();
    f.store.append_batch(&source)?;
    let request = f.request(source);
    assert!(f.context.estimated_tokens(&request) > config.threshold_cap);
    let prepared = prepare_fresh(&*f.context, f.provider.clone(), &f.session, request).await?;
    assert!(
        prepared.notice.is_some()
            && f.store
                .context_view(&f.session)?
                .unwrap()
                .frontier
                .is_some()
    );
    assert!(f.context.estimated_tokens(&prepared.request) < config.threshold_cap);
    {
        let forks = models.forks.lock().unwrap();
        assert!(!forks.is_empty() && forks.iter().all(|fork| !fork.dispatched));
        assert!(*models.bounded.lock().unwrap() == 0 && f.provider.0.lock().unwrap().is_empty());
    }

    let f2 = Fixture::new()?;
    let s2 = vec![
        f2.message(Role::User, "task"),
        f2.message(Role::Assistant, "final exact source"),
    ];
    f2.store.append_batch(&s2)?;
    let req2 = f2.request(s2.clone());
    f2.capture(&req2);
    f2.context.release_session(&f2.session);
    assert!(
        f2.context
            .episode_fork(&f2.session, &s2[0].id, &s2[1].id)?
            .is_none()
    );
    Ok(())
}
