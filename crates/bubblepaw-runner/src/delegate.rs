//! Runner adapter delegated to `bubblepaw-delegate`.
use crate::config::DelegateSettings;
use anyhow::{Context, Result};
use std::path::Path;

pub use bubblepaw_delegate::{
    DelegateControl, DelegateRun, DelegationResult, EventSink, SUMMARY_BYTES, SessionHook,
    assignment, checks, diff, ledger, metrics, pricing, read_first, report, run, run_controlled,
    run_with_control,
};

pub mod routing {
    pub use bubblepaw_delegate::routing::{
        DelegateSettings as CrateDelegateSettings, EXPLORE_SHARE, ModelClass, Rng, RouteChoice,
    };

    pub fn choose(
        assignment: &super::assignment::Assignment,
        settings: &crate::config::DelegateSettings,
        rng: &mut Rng,
    ) -> anyhow::Result<RouteChoice> {
        let converted = CrateDelegateSettings {
            classes: settings
                .classes
                .iter()
                .map(|(name, class)| {
                    (
                        name.clone(),
                        ModelClass {
                            default: class.default.clone(),
                            candidates: class.candidates.clone(),
                        },
                    )
                })
                .collect(),
        };
        bubblepaw_delegate::routing::choose(assignment, &converted, rng)
    }
}

pub fn prepare_assignment(
    assignment_path: &Path,
    seed: Option<u64>,
    settings: &DelegateSettings,
) -> Result<(assignment::Assignment, routing::RouteChoice)> {
    let text = std::fs::read_to_string(assignment_path)
        .with_context(|| format!("read assignment {}", assignment_path.display()))?;
    let assignment = assignment::Assignment::parse(&text)?;
    let mut rng = seed.map_or_else(routing::Rng::from_entropy, routing::Rng::seeded);
    let route = routing::choose(&assignment, settings, &mut rng)?;
    Ok((assignment, route))
}

pub fn report_json(data_dir: &Path) -> Result<serde_json::Value> {
    ledger::Ledger::open(&data_dir.join("delegations.db"))?.report()
}
