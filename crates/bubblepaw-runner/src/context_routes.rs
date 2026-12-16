//! Runner-owned auxiliary request assembly. Transport wrappers only forward built requests.
use bubblepaw_core::{
    BuiltContext, CacheAccounting, ContextState, ModelRequest, ModelResponse, Observation,
    ObservationRecord, ObservationScope, Reminder, Store, Usage,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

type ForkAnnotations = HashMap<String, Vec<(String, Vec<usize>)>>;

#[derive(Clone)]
pub(crate) struct ContextRoute {
    anonymous_session: Arc<str>,
    /// The host store's ledger once attached; a private one until then. Shared by clones.
    ledger: Arc<Mutex<Arc<CacheAccounting>>>,
    /// Trace events only; the ledger never comes from here.
    observation: Arc<Mutex<Option<Observation>>>,
    forks: Arc<Mutex<ForkAnnotations>>,
    /// (session, kind) pairs already reported by `warn_once`.
    warned: Arc<Mutex<HashSet<(String, String)>>>,
}

impl Default for ContextRoute {
    fn default() -> Self {
        Self {
            anonymous_session: format!("auxiliary:{}", uuid::Uuid::new_v4()).into(),
            ledger: Default::default(),
            observation: Default::default(),
            forks: Default::default(),
            warned: Default::default(),
        }
    }
}

impl ContextRoute {
    pub(crate) fn set_observation(&self, observation: Option<Observation>) {
        *self.observation.lock().unwrap() = observation;
    }
    pub(crate) fn observation(&self) -> Option<Observation> {
        self.observation.lock().unwrap().clone()
    }
    /// The prompt-cache ledger this route's requests are classified against.
    pub(crate) fn cache(&self) -> Arc<CacheAccounting> {
        self.ledger.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub(crate) fn build(
        &self,
        request: ModelRequest,
        session: &str,
        kind: &str,
        cold: &[usize],
    ) -> ModelRequest {
        // Legacy session-less adapter calls share only their owned adapter instance.
        // This diagnostic identity never enters the request or provider transport.
        let session = if session.is_empty() {
            &self.anonymous_session
        } else {
            session
        };
        self.built(session, |context| {
            context.build(request, session, kind, cold)
        })
        .request
    }

    /// A same-route side call that continues `session`'s root prefix. Its first
    /// `fork_point` messages are the parent's last request (cut or extended);
    /// the tiers it returns let the provider read the parent's cache.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fork(
        &self,
        request: ModelRequest,
        session: &str,
        fork_point: usize,
        kind: &str,
        cold: &[usize],
        task: Option<Reminder>,
    ) -> ModelRequest {
        let built = self.built(session, |context| {
            context.fork(request, session, "root", fork_point, kind, cold, task)
        });
        let mut request = built.request;
        request.cache_tiers = Some(built.tiers);
        request
    }

    /// A fresh side call, declared as not a fork of the session's root prefix.
    pub(crate) fn build_side(
        &self,
        request: ModelRequest,
        session: &str,
        kind: &str,
        reason: Option<&str>,
    ) -> ModelRequest {
        let session = if session.is_empty() {
            &self.anonymous_session
        } else {
            session
        };
        self.built(session, |context| {
            context.build_side(request, session, kind, &[], "root", reason)
        })
        .request
    }

    fn built(
        &self,
        session: &str,
        build: impl FnOnce(&ContextState) -> BuiltContext,
    ) -> BuiltContext {
        let observation = self.observation();
        let built = build(&self.cache().context);
        if let Some(observation) = &observation {
            observation.context_built(
                ObservationScope {
                    session_id: session.into(),
                    model_request_id: Some(uuid::Uuid::new_v4().to_string()),
                    ..Default::default()
                },
                &built.record,
            );
        }
        built
    }

    /// Side calls use `store`'s ledger and log to its request log, traced or not.
    pub(crate) fn attach_store(&self, store: &Store) {
        let ledger = store.cache_accounting();
        ledger.context.attach_request_log(store);
        *self.ledger.lock().unwrap() = ledger;
    }

    pub(crate) fn inherited(&self) -> Self {
        self.clone()
    }

    /// Close a side call's row with the response's usage and selected provider.
    pub(crate) fn finish_response(
        &self,
        session: &str,
        lineage: &str,
        model: &str,
        response: &ModelResponse,
    ) {
        let provider = crate::provider::ProviderRegistry::selected_model(response)
            .and_then(|selected| selected.split_once('/'))
            .map_or("", |(provider, _)| provider);
        let breakpoints = bubblepaw_core::RequestLogRow::reported_breakpoints(response);
        let usage = response.usage.as_ref();
        self.finish(session, lineage, provider, model, usage, breakpoints);
    }

    /// Close a side lineage's request-log row with its usage. An unexplained
    /// cache miss goes to the trace as `cache_miss_unexplained`.
    pub(crate) fn finish(
        &self,
        session: &str,
        lineage: &str,
        provider: &str,
        model: &str,
        usage: Option<&Usage>,
        breakpoints: Option<Vec<String>>,
    ) {
        let session = if session.is_empty() {
            &self.anonymous_session
        } else {
            session
        };
        let observation = self.observation();
        let warning = self.cache().context.finish_request(
            session,
            lineage,
            provider,
            model,
            usage,
            breakpoints,
        );
        if let (Some(metrics), Some(observation)) = (warning, &observation) {
            observation.sink.record(ObservationRecord {
                created_at: chrono::Utc::now().to_rfc3339(),
                kind: "cache_miss_unexplained".into(),
                scope: ObservationScope {
                    session_id: session.into(),
                    ..Default::default()
                },
                metrics,
                payload: None,
                payload_truncated: false,
            });
        }
    }

    /// Report a non-fatal warning once per session and kind, through the same
    /// observation sink as `cache_miss_unexplained`. Returns whether it was new.
    pub(crate) fn warn_once(&self, session: &str, kind: &str, metrics: serde_json::Value) -> bool {
        if !self
            .warned
            .lock()
            .unwrap()
            .insert((session.to_owned(), kind.to_owned()))
        {
            return false;
        }
        if let Some(observation) = self.observation() {
            observation.sink.record(ObservationRecord {
                created_at: chrono::Utc::now().to_rfc3339(),
                kind: kind.into(),
                scope: ObservationScope {
                    session_id: session.into(),
                    ..Default::default()
                },
                metrics,
                payload: None,
                payload_truncated: false,
            });
        }
        true
    }

    /// Captures carry annotations in a disposable sidecar, preserving EpisodeFork's API.
    pub(crate) fn record_fork(&self, session: &str, request: &ModelRequest, cold: &[usize]) {
        let key = request_key(request);
        let mut forks = self.forks.lock().unwrap();
        let rows = forks.entry(session.into()).or_default();
        rows.retain(|(existing, _)| existing != &key);
        rows.push((key, cold.to_vec()));
        if rows.len() > 16 {
            rows.remove(0);
        }
    }

    pub(crate) fn fork_cold(&self, session: &str, request: &ModelRequest) -> Vec<usize> {
        let key = request_key(request);
        self.forks
            .lock()
            .unwrap()
            .get(session)
            .and_then(|rows| rows.iter().rev().find(|(existing, _)| existing == &key))
            .map(|(_, cold)| cold.clone())
            .unwrap_or_default()
    }
}

fn request_key(request: &ModelRequest) -> String {
    bubblepaw_core::fingerprint(
        &serde_json::to_vec(request).expect("model request is JSON serializable"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bubblepaw_core::{Message, ObservationMode, ObservationRecord, ObservationSink, Role};

    #[derive(Default)]
    struct Sink(Mutex<Vec<ObservationRecord>>);
    impl ObservationSink for Sink {
        fn record(&self, record: ObservationRecord) {
            self.0.lock().unwrap().push(record);
        }
    }
    fn observed() -> (ContextRoute, Arc<Sink>) {
        let sink = Arc::new(Sink::default());
        let obs = Observation {
            sink: sink.clone(),
            mode: ObservationMode::Contents,
            max_payload_bytes: usize::MAX,
        };
        (
            ContextRoute {
                observation: Arc::new(Mutex::new(Some(obs))),
                ..Default::default()
            },
            sink,
        )
    }
    fn request() -> ModelRequest {
        ModelRequest {
            system_prompt: "frozen-secret".into(),
            messages: vec![Message {
                role: Role::User,
                content: bubblepaw_core::text_blocks("history-secret"),
                provider_state: Some(serde_json::json!({"signature":"native-secret"})),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn route_lineages_redaction_forks_and_untraced_usage() {
        let (parent, sink) = observed();
        let req = request();
        let before = serde_json::to_vec(&req).unwrap();
        assert_eq!(
            serde_json::to_vec(&parent.build_side(req.clone(), "root", "approver", None)).unwrap(),
            before
        );
        parent.build_side(req.clone(), "root", "approver", None);
        parent.build_side(req.clone(), "child", "approver", None);
        parent.build_side(req.clone(), "root", "summary", None);
        let second = ContextRoute {
            ledger: parent.ledger.clone(),
            observation: parent.observation.clone(),
            ..Default::default()
        };
        assert!(
            parent
                .build(req.clone(), "", "decider:approve", &[])
                .session_id
                .is_empty()
        );
        second.build(req.clone(), "", "decider:approve", &[]);
        {
            let records = sink.0.lock().unwrap();
            let kinds: Vec<_> = records
                .iter()
                .map(|r| r.metrics["classification"]["kind"].as_str().unwrap())
                .collect();
            assert_eq!(
                kinds,
                ["first", "append", "first", "first", "first", "first"]
            );
            assert!(
                records
                    .iter()
                    .all(|r| r.kind == "context_built" && r.payload.is_none())
            );
            assert_ne!(records[4].scope.session_id, records[5].scope.session_id);
            assert!(!serde_json::to_string(&*records).unwrap().contains("secret"));
        }
        parent.record_fork("root", &req, &[0]);
        let mut changed = req.clone();
        changed.messages[0].set_text("changed");
        assert!(
            parent.fork_cold("root", &req) == [0]
                && parent.fork_cold("child", &req).is_empty()
                && parent.fork_cold("root", &changed).is_empty()
        );

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_data_dir(dir.path()).unwrap();
        let route = ContextRoute::default();
        route.attach_store(&store);
        route.build_side(req, "s", "decider:choice", None);
        let response = ModelResponse {
            usage: Some(Usage {
                input_tokens: 40,
                cache_read_tokens: 30,
                ..Default::default()
            }),
            provider_state: Some(serde_json::json!({"_bubblepaw_selected_model": "go/m"})),
            ..Default::default()
        };
        route.finish_response("s", "decider:choice", "m", &response);
        let rows = store.model_requests("s").unwrap();
        assert!(
            rows.len() == 1
                && rows[0].lineage == "decider:choice"
                && rows[0].provider == "go"
                && rows[0].cached_tokens == Some(30)
                && rows[0].uncached_tokens == Some(10)
        );
    }
}
