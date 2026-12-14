//! Bounded, read-only web capabilities delegated to `bubblepaw-net`.
use crate::provider::LiveProviderConfig;
use anyhow::Result;
use bubblepaw_core::{Store, ToolRegistry};
use std::sync::Arc;

pub use bubblepaw_net::{
    DEEPSEEK_SEARCH_BASE_URL, FetchBackend, FetchResult, LiveNetConfigFn, NetBackendSnapshot,
    NetClient, NetLiveUpdate, Passage, SearchBackend, SearchOutcome, SearchResult, Source,
    WebConfig, WebExpose, one_or_many, register_fetch_search_tools,
    register_fetch_search_tools_with_store, register_research_sources,
    register_research_sources_with_store, register_sources,
};

pub(crate) fn build_snapshot(
    settings: &crate::config::Settings,
    effective: &crate::config::EffectiveConfig,
) -> Result<Arc<NetBackendSnapshot>> {
    let web = settings
        .web
        .net_config_with_env(&|name| effective.environment(name))?;
    Ok(Arc::new(NetBackendSnapshot::from_config_with_env(
        web.as_ref(),
        &|name| effective.environment(name),
    )?))
}

pub fn live_web_fn(live: Arc<LiveProviderConfig>) -> LiveNetConfigFn {
    Arc::new(move || {
        let snapshot = live.snapshot();
        // One section snapshot, so a publish cannot split the four keys.
        let web = live.hub().web();
        NetLiveUpdate {
            net: snapshot.net.clone(),
            allow_private: web.allow_private,
            user_agent: web.user_agent.clone(),
            max_searches: web.max_searches,
            max_fetches: web.max_fetches,
        }
    })
}

/// Keep the existing cache, source IDs and miss budgets across backend updates.
pub fn client_with_store_live(
    config: &WebConfig,
    store: &Store,
    live: Arc<LiveProviderConfig>,
) -> Result<NetClient> {
    NetClient::with_store_live(config, store, live_web_fn(live))
}

/// Store-aware web tools whose next request sees the current backend generation.
pub fn register_fetch_search_tools_with_store_live(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
    live: Arc<LiveProviderConfig>,
) -> Result<()> {
    bubblepaw_net::register_fetch_search_tools_with_store_live(
        registry,
        config,
        store,
        live_web_fn(live),
    )
}

/// Give research both live web tools, including tools hidden from the parent.
pub fn register_research_sources_with_store_live(
    registry: &mut ToolRegistry,
    config: &WebConfig,
    store: &Store,
    live: Arc<LiveProviderConfig>,
) -> Result<()> {
    bubblepaw_net::register_research_sources_with_store_live(
        registry,
        config,
        store,
        live_web_fn(live),
    )
}
