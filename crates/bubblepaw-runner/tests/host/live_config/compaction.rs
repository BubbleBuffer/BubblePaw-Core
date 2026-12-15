//! Real host prefix lifecycle across LCM applies and host reconstruction.
use super::*;
use bubblepaw_core::Usage;
use bubblepaw_runner::{
    episode_models::{EpisodeModels, SummaryInput, SummaryResult},
    episode_worker::EpisodeWorker,
    summarization::{SummarizingContext, SummaryConfig},
};

#[allow(unused_imports)]
use crate::episode_fixture;

struct SummaryModels;
#[async_trait]
impl EpisodeModels for SummaryModels {
    async fn summarize(&self, _: SummaryInput) -> Result<SummaryResult> {
        Ok(SummaryResult {
            title: "Host lifecycle".into(),
            summary: "Earlier turns completed.".into(),
            model: "scripted".into(),
            usage: Usage::default(),
            reasoning: None,
        })
    }
}

fn install_compaction(f: &mut Fixture) -> Arc<EpisodeWorker> {
    let ctx = Arc::new(
        SummarizingContext::new(
            f.store.clone(),
            f.script.clone(),
            SummaryConfig::default(),
            None,
        )
        .unwrap()
        .with_auto_summarize(false)
        .with_surface_refresh(f.live.surface_refresh()),
    );
    let worker =
        episode_fixture::new_episode_worker(f.store.clone(), Arc::new(SummaryModels), ctx.clone());
    ctx.set_episode_worker(&worker);
    let (p, s) = (f.providers.clone(), f.script.clone());
    let mut hc = HarnessConfig {
        execution_mode: ExecutionMode::Js,
        model: "demo/first".into(),
        system_prompt: "BASE-COMPACTION-INSTRUCTIONS".into(),
        context: ctx,
        provider_resolver: Some(Arc::new(move || (p.main_model(), s.clone()))),
        ..Default::default()
    };
    f.live.configure_harness(&mut hc);
    f.harness = Arc::new(Harness::new(
        f.store.clone(),
        f.script.clone(),
        f.live.registry(),
        hc,
    ));
    worker
}

#[tokio::test]
async fn lcm_apply_rebinds_prefix_preserves_custom_base_and_reopen_snapshot() {
    let mut f = Fixture::new(&config("")).await;
    let mut worker = install_compaction(&mut f);
    let (memory, sk) = (
        f._root.path().join("AGENTS.md"),
        f._root.path().join(".agents/skills/kept/SKILL.md"),
    );
    std::fs::write(&memory, "MEMORY-ORIGINAL-V1").unwrap();
    crate::common::write_file(
        &sk,
        "---\nname: kept\ndescription: CATALOG-ORIGINAL-V1\n---\nBODY-IS-NOT-PREFIX\n",
    );
    let opts = RunOptions {
        system_prompt: Some("USER-CUSTOM-BASE".into()),
        ..Default::default()
    };
    assert_eq!(
        f.harness
            .prompt(&f.session, "initial", opts)
            .await
            .unwrap()
            .status,
        "completed"
    );
    f.turn("retain").await;

    std::fs::write(&memory, "MEMORY-APPLIED-V2").unwrap();
    crate::common::write_file(
        &sk,
        "---\nname: kept\ndescription: CATALOG-APPLIED-V2\n---\nBODY-IS-NOT-PREFIX\n",
    );
    f.turn("announce").await;
    f.turn("retain after").await;
    assert!(
        !f.harness
            .compact_session(&f.session, None)
            .await
            .unwrap()
            .unwrap()
            .contains("Nothing to compact")
    );
    let sp = f
        .harness
        .request_template(&f.session)
        .unwrap()
        .system_prompt;
    assert!(
        sp.contains("USER-CUSTOM-BASE")
            && sp.contains("MEMORY-APPLIED-V2")
            && sp.contains("CATALOG-APPLIED-V2")
    );
    assert!(
        !sp.contains("BASE-COMPACTION-INSTRUCTIONS")
            && !sp.contains("MEMORY-ORIGINAL-V1")
            && !sp.contains("BODY-IS-NOT-PREFIX")
    );

    drop(worker);
    f.shutdown().await;
    let Fixture { _root, session, .. } = f;
    f = Fixture::boot(_root, &config(""), Some(session), ExecutionMode::Js, None).await;
    worker = install_compaction(&mut f);
    f.turn("reopened").await;
    assert_eq!(
        f.script
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .system_prompt,
        sp
    );
    f.shutdown().await;
    drop(worker);
}
