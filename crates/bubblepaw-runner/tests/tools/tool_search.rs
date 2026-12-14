//! The `js` description (always-shown signatures, deferred names) and `tools.$search` / `tools.$list`.
use anyhow::Result;
use async_trait::async_trait;
use bubblepaw_core::{
    Harness, RunOptions, Store, Tool, ToolContext, ToolDefinition, ToolRegistry, ToolResult,
};
use serde_json::{Value, json};
use std::sync::Arc;

struct Schemed(&'static str, &'static str, Value);
#[async_trait]
impl Tool for Schemed {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            approval: Default::default(),
            name: self.0.into(),
            description: self.1.into(),
            read_only: true,
            input_schema: self.2.clone(),
        }
    }
    async fn invoke(&self, _: ToolContext, _: Value) -> Result<ToolResult> {
        Ok(ToolResult::text(json!({"ran":self.0}).to_string()))
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    store: Store,
    harness: Harness,
    provider: Arc<crate::test_support::JsCells>,
    session: String,
}
impl Fixture {
    fn new(restrict: impl FnOnce(ToolRegistry) -> ToolRegistry) -> Self {
        let (root, store, mut tools) = (
            tempfile::tempdir().unwrap(),
            Store::in_memory().unwrap(),
            ToolRegistry::new(),
        );
        tools.show_always(["alpha", "not_registered"]);
        for (n, d, s) in [
            (
                "alpha",
                "Alpha tool.",
                json!({"type":"object","properties":{"a":{"type":"string"},"b":{"type":"integer"}},"required":["a"]}),
            ),
            (
                "beta_search",
                "Search notes by keyword.",
                json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}),
            ),
            (
                "gamma",
                "Report gamma rays. Also measures alpha particles.",
                json!({"type":"object"}),
            ),
        ] {
            tools.register_host(Arc::new(Schemed(n, d, s))).unwrap();
        }
        let _mode = crate::test_support::codemode(root.path(), &mut tools, &store);
        tools
            .register_host(Arc::new(Schemed(
                "late",
                "Registered late.",
                json!({"type":"object"}),
            )))
            .unwrap();
        let tools = restrict(tools);
        let session = store.create_session("search").unwrap().id;
        let provider = crate::test_support::JsCells::new(false);
        let harness = crate::test_support::js_harness(store.clone(), provider.clone(), tools);
        Self {
            _root: root,
            store,
            harness,
            provider,
            session,
        }
    }
    async fn cell(&self, code: &str) -> Value {
        self.harness
            .prompt(
                &self.session,
                json!({"code":code}).to_string(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        let last = crate::test_support::last_tool(&self.store, &self.session);
        assert!(!last.is_error, "{}", last.text());
        serde_json::from_str(last.text().split("\n[---]\n").next().unwrap()).unwrap()
    }
    fn desc(&self, i: usize) -> String {
        self.provider.requests.lock().unwrap()[i].tools[0]
            .description
            .clone()
    }
}

fn names(v: &Value, key: Option<&str>) -> Vec<String> {
    key.map_or(v, |k| &v[k])
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn description_search_list_and_restrictions() {
    let f = Fixture::new(|t| t);
    f.cell("return 1").await;
    let d = f.desc(0);
    assert!(d == f.desc(1) && d.contains("tools.alpha({a, b?}) -> JSON: Alpha tool.\n"));
    assert!(d.contains("Other tools (load the schema with tools.$search(\"select:name\")): beta_search, environments, gamma, late\n"));
    for hidden in ["tools.gamma(", "tools.beta_search(", "not_registered"] {
        assert!(!d.contains(hidden));
    }

    let (sel, srch, lim, zzz) = (
        f.cell("return await tools.$search('select:gamma, nope,alpha')")
            .await,
        f.cell("return await tools.$search('SEARCH notes')").await,
        f.cell("return await tools.$search('alpha', {limit: 1})")
            .await,
        f.cell("return await tools.$search('zzz')").await,
    );
    assert!(
        names(&sel, Some("tools")) == ["gamma", "alpha"]
            && sel["unknown"] == json!(["nope"])
            && sel["tools"][1]["inputSchema"]["required"] == json!(["a"])
    );
    assert!(
        srch["tools"][0]["name"] == "beta_search"
            && names(&lim, Some("tools")).len() == 1
            && zzz["tools"] == json!([])
    );

    let listed = f.cell("return await tools.$list()").await;
    assert_eq!(
        names(&listed, None),
        ["alpha", "beta_search", "environments", "gamma", "late"]
    );
    let entries = listed.as_array().unwrap();
    assert!(
        entries.iter().find(|e| e["name"] == "gamma").unwrap()["shownAlways"] == false
            && entries.iter().find(|e| e["name"] == "alpha").unwrap()["shownAlways"] == true
    );
    assert_eq!(f.cell("return await tools.late({})").await["ran"], "late");

    let r = Fixture::new(|t| t.restricted_capabilities(&["alpha".into(), "environments".into()]));
    assert_eq!(
        names(&r.cell("return await tools.$list()").await, None),
        ["alpha", "environments"]
    );
    assert_eq!(
        r.cell("return await tools.$search('select:gamma,alpha')")
            .await["unknown"],
        json!(["gamma"])
    );
    assert!(
        r.cell("return await tools.$search('gamma rays')").await["tools"] == json!([])
            && !r.desc(0).contains("gamma")
    );
}
