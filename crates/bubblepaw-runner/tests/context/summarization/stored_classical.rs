use super::*;

/// Sessions saved by older releases with the retired Classical strategy still compact,
/// on the same branch-first episode path as every other session.
#[tokio::test]
async fn stored_classical_session_over_threshold_compacts_and_serves_its_next_turn() -> Result<()> {
    let fixture = Fixture::with_strategy(bubblepaw_core::ContextStrategy::Classical)?;
    fixture.seed(&fixture.turns(4, 35000))?;
    let (policy, _worker, _models) = fixture.worker(100000)?;
    let first = fixture.prepare(&policy).await?;
    assert!(first.notice.is_some());
    assert!(fixture.store.context_view(&fixture.session)?.is_some());
    assert!(policy.estimated_tokens(&first.request) < 100000);
    fixture.seed(&fixture.turns(1, 100))?;
    let next = fixture.prepare(&policy).await?;
    assert!(policy.estimated_tokens(&next.request) < 100000);
    Ok(())
}
