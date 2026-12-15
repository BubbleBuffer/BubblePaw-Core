//! A failed summary does not cost the turn while the request still fits the real window.
use super::*;
use bubblepaw_core::{ContextEventKind, ContextState, PrepareMode};
use bubblepaw_runner::summarization::LcmConfig;

const CAP: usize = 200_000;

fn setup(
    f: &Fixture,
    window: usize,
) -> Result<(Arc<SummarizingContext>, Arc<EpisodeWorker>, Arc<Models>)> {
    let policy = Arc::new(SummarizingContext::new(
        f.store.clone(),
        Script::normal(),
        SummaryConfig {
            threshold_cap: CAP,
            context_window: Some(window),
            lcm: LcmConfig {
                output_reserve_tokens: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        None,
    )?);
    let models = Arc::new(Models::default());
    let worker = new_episode_worker(f.store.clone(), models.clone(), policy.clone());
    policy.set_episode_worker(&worker);
    Ok((policy, worker, models))
}

fn applied(f: &Fixture) -> Result<usize> {
    Ok(f.store
        .context_events(&f.session)?
        .iter()
        .filter(|event| event.kind == ContextEventKind::Applied)
        .count())
}

/// Above the 200k threshold, so compaction runs; below the larger windows used here.
fn long_history(f: &Fixture) -> Result<Vec<Message>> {
    let history = f.turns(10, 25_000);
    f.seed(&history)?;
    Ok(history)
}

#[tokio::test]
async fn failed_summary_continues_when_the_request_fits_and_fails_when_it_does_not() -> Result<()> {
    // (window, one summary succeeds before the failure, expected views applied)
    for (window, partial, fits) in [
        (400_000, false, true),
        (400_000, true, true),
        (220_000, false, false),
    ] {
        let f = Fixture::new()?;
        let history = long_history(&f)?;
        let (policy, _worker, models) = setup(&f, window)?;
        if partial {
            models.fail_after_one.store(true, Ordering::SeqCst);
        } else {
            models.fail.store(true, Ordering::SeqCst);
        }
        let result = f.prepare(&policy).await;
        if !fits {
            let error = format!("{:#}", result.err().expect("must fail"));
            assert!(error.contains("gathering failed"), "{error}");
            assert_eq!(applied(&f)?, 0);
            continue;
        }
        let prepared = result?;
        let notice = prepared.notice.clone().unwrap_or_default();
        assert!(notice.contains("Context summarization failed"), "{notice}");
        if partial {
            // The one complete episode that was committed is applied, once.
            assert_eq!(applied(&f)?, 1);
            assert!(prepared.request.messages.len() < history.len());
        } else {
            assert_eq!(applied(&f)?, 0);
            assert_eq!(prepared.request.messages, history);
        }
        // The final admission that follows preparation accepts the request too.
        policy.validate_final_request(&f.session, &prepared.request, Script::normal())?;
        assert_eq!(f.store.messages(&f.session)?, history);
    }
    Ok(())
}

#[tokio::test]
async fn failed_summary_is_not_retried_until_the_next_user_turn() -> Result<()> {
    let f = Fixture::new()?;
    let history = long_history(&f)?;
    let (policy, _worker, models) = setup(&f, 400_000)?;
    models.fail.store(true, Ordering::SeqCst);
    f.prepare(&policy).await?;
    let calls = models.calls.load(Ordering::SeqCst);
    assert_eq!(calls, 1);
    // Later requests of the same turn skip the summary and say nothing more.
    for _ in 0..3 {
        let again = f.prepare(&policy).await?;
        assert!(again.notice.is_none());
        assert_eq!(again.request.messages, history);
    }
    assert_eq!(models.calls.load(Ordering::SeqCst), calls);
    // A new user turn tries again.
    f.seed(&[f.message(Role::User, "next request")])?;
    f.prepare(&policy).await?;
    assert!(models.calls.load(Ordering::SeqCst) > calls);
    Ok(())
}

#[tokio::test]
async fn cancelling_a_failing_summary_cancels_the_turn() -> Result<()> {
    let f = Fixture::new()?;
    long_history(&f)?;
    let (policy, _worker, models) = setup(&f, 400_000)?;
    models.fail.store(true, Ordering::SeqCst);
    models.pause.store(true, Ordering::SeqCst);
    let token = bubblepaw_core::CancellationToken::new();
    let run = {
        let request = f.request(f.store.messages(&f.session)?);
        let (policy, session, token) = (policy.clone(), f.session.clone(), token.clone());
        tokio::spawn(async move {
            hook::prepare_call(
                &*policy,
                Script::normal(),
                &ContextState::default(),
                &session,
                request,
                PrepareMode::Request,
                token,
            )
            .await
        })
    };
    models.entered.notified().await;
    token.cancel();
    models.release.notify_one();
    let error = format!("{:#}", run.await?.err().expect("cancel must fail the turn"));
    assert!(error.contains("cancelled"), "{error}");
    Ok(())
}
