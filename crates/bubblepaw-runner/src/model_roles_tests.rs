use super::*;
use crate::provider::ScriptedProvider;

#[test]
fn decision_roles_have_no_built_in_models() {
    let roles = ModelRoles::for_models("summary/fixture".into());
    assert!(roles.approver.models.is_empty());
    assert_eq!(roles.summary.models, ["summary/fixture"]);
    let defaults = ModelRoles::default();
    assert!(defaults.summary.models.is_empty());
    assert!(defaults.approver.models.is_empty());
    defaults.validate().unwrap();
}

#[test]
fn configured_chain_falls_back_in_order() {
    let mut roles = ModelRoles::for_models("summary/fixture".into());
    roles.approver.models = vec!["openai/gpt-6-luna".into(), "llm/main/fixture".into()];
    let registry = ProviderRegistry::new("main", Arc::new(ScriptedProvider::new("unused")));
    let selected = roles.approver.available_model(&registry).unwrap();
    assert_eq!(selected, "llm/main/fixture");
    assert_eq!(
        (roles.approver.repeats, roles.approver.threshold),
        (None, None)
    );
}

#[tokio::test]
async fn unconfigured_approver_fails_at_use_naming_its_config_key() {
    let registry = Arc::new(ProviderRegistry::new(
        "main",
        Arc::new(ScriptedProvider::new("unused")),
    ));
    let provider = RoleDecisionProvider {
        registry,
        role: ModelRoles::default().approver,
    };
    let error = provider
        .decide(DecisionRequest::default(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("roles.approver"), "{error}");
}
