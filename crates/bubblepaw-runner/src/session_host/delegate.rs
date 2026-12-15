use super::*;
use bubblepaw_runner::{
    cli_output::Output,
    config::EffectiveConfig,
    delegate::{
        DelegateControl, DelegateRun, EventSink, assignment::Assignment, ledger::Ledger,
        metrics::Collector, routing::RouteChoice, run_controlled,
    },
    session_scope::SessionScope,
    sessions::title as session_title,
};

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute(
    harness: Arc<Harness>,
    store: &Store,
    data_dir: &std::path::Path,
    workspace: &std::path::Path,
    name: Option<&str>,
    json_output: bool,
    output: &Output,
    cancellation: &CancellationToken,
    scope: &SessionScope,
    effective: &EffectiveConfig,
    delegation: Option<(Assignment, RouteChoice)>,
    collector: Option<Arc<Collector>>,
) -> Result<()> {
    let (assignment, route) = delegation.expect("delegation resolved before startup");
    let mut ledger = Ledger::open(&data_dir.join("delegations.db"))?;
    let events: Option<EventSink> = json_output.then(|| -> EventSink {
        let output = output.clone();
        Arc::new(move |event| {
            let _ = output.event(event, true);
        })
    });
    let title = session_title(name, "Delegation")?;
    let result = run_controlled(
        harness,
        store,
        &mut ledger,
        DelegateRun {
            assignment,
            route,
            workspace: workspace.to_owned(),
            title,
            strategy: bubblepaw_core::ContextStrategy::Lcm,
            events,
            collector,
        },
        DelegateControl {
            cancellation: cancellation.clone(),
            on_session: Some({
                let scope = scope.clone();
                Arc::new(move |session| scope.set_root(session))
            }),
            storage_policy: Some(effective.settings()?.root_storage_policy()),
            environment: Some(effective.runtime_environment()),
        },
    )
    .await?;
    output.json(&result)?;
    if result.status == "failed" {
        bail!("delegation failed; ledger id {}", result.ledger_id);
    }
    Ok(())
}
