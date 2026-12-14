use super::*;
use bubblepaw_runner::episodes::{EpisodeConfig, EpisodeSummaryInput};

#[derive(Default)]
struct ForkModels {
    forks: Mutex<Vec<EpisodeFork>>,
    bounded: Mutex<usize>,
    impossible: bool,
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

async fn gather_models(
    provider: Arc<dyn Provider>,
    summary_input: EpisodeSummaryInput,
    models: Arc<ForkModels>,
) -> Result<(Arc<ForkModels>, Result<()>)> {
    let f = Fixture::new()?;
    let source = vec![
        f.message(Role::User, "task"),
        f.message(Role::Assistant, "complete exact source"),
    ];
    f.store.append_batch(&source)?;
    f.context
        .observe_request(&f.session, &f.request(source.clone()), provider);
    f.context
        .observe_response(&f.session, &ModelResponse::default());
    let worker = EpisodeWorker::new_with_config(
        f.store.clone(),
        models.clone(),
        f.context.clone(),
        EpisodeConfig {
            summary_input,
            ..Default::default()
        },
    )?;
    let result = worker.compact_until(&f.session, source.len(), None).await;
    Ok((models, result))
}

#[tokio::test]
async fn summary_input_auto_and_fork_policy_selection() -> Result<()> {
    assert_eq!(
        EpisodeConfig::default().summary_input,
        EpisodeSummaryInput::Auto
    );
    let f = Fixture::new()?;
    let source = vec![
        f.message(Role::User, "task"),
        f.message(Role::Assistant, "complete exact source"),
    ];
    f.store.append_batch(&source)?;
    f.capture(&f.request(source.clone()));
    let models = Arc::new(ForkModels::default());
    let worker = EpisodeWorker::new(f.store.clone(), models.clone(), f.context.clone());
    worker.compact_until(&f.session, source.len(), None).await?;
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
    worker.cancel_session(&f.session);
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
        let (m, res) = gather_models(prov, input, Arc::new(ForkModels::default())).await?;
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
    let (m_auto, r_auto) = gather_models(
        Arc::new(Recorded::default()),
        EpisodeSummaryInput::Auto,
        impossible(),
    )
    .await?;
    r_auto?;
    assert_eq!(*m_auto.bounded.lock().unwrap(), 1);
    let (m_fork, r_fork) = gather_models(
        Arc::new(Recorded::default()),
        EpisodeSummaryInput::Fork,
        impossible(),
    )
    .await?;
    assert!(r_fork.is_err() && *m_fork.bounded.lock().unwrap() == 0);
    Ok(())
}

#[tokio::test]
async fn pressure_catch_up_and_idle_child_release_preserve_captures() -> Result<()> {
    let mut f = Fixture::new()?;
    let mut config = SummaryConfig {
        threshold_cap: 16_000,
        ..Default::default()
    };
    config.lcm.raw_tail_tokens = 32;
    config.lcm.output_reserve_tokens = 0;
    config.lcm.episodes.source_target_tokens = 64;
    config.lcm.episodes.source_max_tokens = 512;
    f.context = Arc::new(SummarizingContext::new(
        f.store.clone(),
        f.provider.clone(),
        config.clone(),
        None,
    )?);
    let source: Vec<_> = (0..10)
        .flat_map(|i| {
            [
                f.message(Role::User, format!("task {i}")),
                f.message(Role::Assistant, " exact evidence".repeat(2_000)),
            ]
        })
        .collect();
    f.store.append_batch(&source)?;
    let models = Arc::new(ForkModels::default());
    let worker = EpisodeWorker::new_with_config(
        f.store.clone(),
        models.clone(),
        f.context.clone(),
        config.lcm.episodes,
    )?;
    f.context.set_episode_worker(&worker);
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

    let mut f2 = Fixture::new()?;
    let mut cfg2 = SummaryConfig::default();
    cfg2.lcm.episodes.source_target_tokens = 1;
    f2.context = Arc::new(SummarizingContext::new(
        f2.store.clone(),
        f2.provider.clone(),
        cfg2.clone(),
        None,
    )?);
    let s2 = vec![
        f2.message(Role::User, "task"),
        f2.message(Role::Assistant, "final exact source"),
    ];
    f2.store.append_batch(&s2)?;
    let req2 = f2.request(s2.clone());
    f2.capture(&req2);
    let m2 = Arc::new(ForkModels::default());
    let w2 = EpisodeWorker::new_with_config(
        f2.store.clone(),
        m2.clone(),
        f2.context.clone(),
        cfg2.lcm.episodes,
    )?;
    f2.context.set_episode_worker(&w2);
    f2.context.release_session(&f2.session);
    w2.wait_idle(&f2.session).await;
    assert_eq!(m2.forks.lock().unwrap().len(), 1);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while f2
            .context
            .episode_fork(&f2.session, &s2[0].id, &s2[1].id)
            .unwrap()
            .is_some()
        {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    f2.capture(&req2);
    f2.context.release_session(&f2.session);
    f2.capture(&req2);
    w2.wait_idle(&f2.session).await;
    tokio::task::yield_now().await;
    assert!(
        f2.context
            .episode_fork(&f2.session, &s2[0].id, &s2[1].id)?
            .is_some()
    );
    w2.shutdown_wait().await;
    assert!(
        f2.context
            .episode_fork(&f2.session, &s2[0].id, &s2[1].id)?
            .is_none()
    );
    Ok(())
}
