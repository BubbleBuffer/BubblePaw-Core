//! Automatic compaction keeps summarizing complete episodes down to the apply target.
use super::*;
use bubblepaw_core::ContextEventKind;
use bubblepaw_runner::summarization::LcmConfig;

const CAP: usize = 200_000;

fn setup(
    f: &Fixture,
    target: Option<usize>,
) -> Result<(Arc<SummarizingContext>, Arc<EpisodeWorker>)> {
    let policy = Arc::new(SummarizingContext::new(
        f.store.clone(),
        Script::normal(),
        SummaryConfig {
            threshold_cap: CAP,
            lcm: LcmConfig {
                output_reserve_tokens: 0,
                apply_target_tokens: target,
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )?);
    let worker = new_episode_worker(f.store.clone(), Arc::new(Models::default()), policy.clone());
    policy.set_episode_worker(&worker);
    Ok((policy, worker))
}

fn applied(f: &Fixture) -> Result<usize> {
    Ok(f.store
        .context_events(&f.session)?
        .iter()
        .filter(|event| event.kind == ContextEventKind::Applied)
        .count())
}

/// Tokens of the raw messages the view leaves after its summary prefix.
fn raw_tokens(
    f: &Fixture,
    policy: &SummarizingContext,
    prepared: &PreparedContext,
) -> Result<usize> {
    let view = f.store.context_view(&f.session)?.unwrap();
    let raw = prepared.request.messages[view.prefix.len()..].to_vec();
    Ok(policy.estimated_tokens(&f.request(raw)))
}

#[tokio::test]
async fn one_automatic_compaction_summarizes_down_to_half_the_threshold_in_one_apply() -> Result<()>
{
    let f = Fixture::new()?;
    let history = f.turns(10, 25_000);
    f.seed(&history)?;
    let (policy, _worker) = setup(&f, None)?;
    assert!(policy.estimated_tokens(&f.request(history.clone())) > CAP);
    let prepared = f.prepare(&policy).await?;
    assert!(policy.estimated_tokens(&prepared.request) <= CAP / 2);
    assert_eq!(applied(&f)?, 1);
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}

#[tokio::test]
async fn gathering_stops_at_the_raw_tail_floor_and_never_summarizes_the_open_episode() -> Result<()>
{
    let f = Fixture::new()?;
    let history = f.turns(10, 25_000);
    f.seed(&history)?;
    // Unreachable target: the loop must end at the floor, not run out of history.
    let (policy, _worker) = setup(&f, Some(1_000))?;
    let prepared = f.prepare(&policy).await?;
    let raw = raw_tokens(&f, &policy, &prepared)?;
    assert!(raw >= 32_000, "raw tail {raw} below raw_tail_tokens");
    // One more episode (one 25k turn) would have cut into the floor.
    assert!(raw - 25_000 < 32_000, "stopped early with {raw} raw tokens");
    assert_eq!(prepared.request.messages.last(), history.last());
    assert_eq!(applied(&f)?, 1);
    Ok(())
}

#[tokio::test]
async fn explicit_apply_target_tokens_replaces_the_half_threshold_default() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.turns(10, 25_000);
    f.seed(&history)?;
    let (policy, _worker) = setup(&f, Some(60_000))?;
    let prepared = f.prepare(&policy).await?;
    assert!(policy.estimated_tokens(&prepared.request) <= 60_000);
    assert_eq!(applied(&f)?, 1);
    Ok(())
}

#[tokio::test]
async fn automatic_compaction_scales_episode_size_with_window_to_cut_summary_calls() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.turns(9, 23_000);
    f.seed(&history)?;
    let models = Arc::new(Models::default());
    let policy = Arc::new(SummarizingContext::new(
        f.store.clone(),
        Script::normal(),
        SummaryConfig {
            threshold_cap: CAP,
            lcm: LcmConfig {
                output_reserve_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )?);
    let worker = new_episode_worker(f.store.clone(), models.clone(), policy.clone());
    policy.set_episode_worker(&worker);
    let prepared = f.prepare(&policy).await?;
    let episodes = f.store.context_episodes(&f.session)?;
    assert_eq!(episodes.len(), 1);
    assert!(episodes[0].source_tokens >= 90_000);
    assert_eq!(models.calls.load(Ordering::SeqCst), 1);
    assert_eq!(applied(&f)?, 1);
    assert!(policy.estimated_tokens(&prepared.request) <= CAP / 2);
    assert_eq!(f.store.messages(&f.session)?, history);
    Ok(())
}

#[tokio::test]
async fn explicit_source_bounds_override_window_scaling_and_default_cap_is_3000() -> Result<()> {
    let f = Fixture::new()?;
    let history = f.turns(9, 23_000);
    f.seed(&history)?;
    let models = Arc::new(Models::default());
    let mut lcm = LcmConfig {
        output_reserve_tokens: 0,
        ..Default::default()
    };
    assert_eq!(lcm.episodes.summary_target_tokens, 3_000);
    lcm.episodes.source_target_tokens = 24_000;
    lcm.episodes.source_max_tokens = 32_000;
    let policy = Arc::new(SummarizingContext::new(
        f.store.clone(),
        Script::normal(),
        SummaryConfig {
            threshold_cap: CAP,
            lcm,
            ..Default::default()
        },
        None,
    )?);
    let worker = new_episode_worker(f.store.clone(), models.clone(), policy.clone());
    policy.set_episode_worker(&worker);
    f.prepare(&policy).await?;
    let episodes = f.store.context_episodes(&f.session)?;
    assert!(episodes.len() >= 3);
    assert_eq!(episodes[0].cap, 3_000);
    assert!(episodes.iter().all(|ep| ep.source_tokens <= 32_000));
    Ok(())
}
