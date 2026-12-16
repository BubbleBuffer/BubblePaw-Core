use super::*;

struct Projection(usize);
#[async_trait]
impl Provider for Projection {
    fn estimate_input_tokens(
        &self,
        _: &ModelRequest,
        _: &dyn Fn(&Value) -> usize,
    ) -> Result<Option<usize>> {
        Ok(Some(self.0))
    }
    async fn generate(
        &self,
        _: ModelRequest,
        _: bubblepaw_core::StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        anyhow::bail!("local projection fixture must not make a model call")
    }
}

#[tokio::test]
async fn bound_preparation_shares_pending_meter_calibration_and_token_cache() -> Result<()> {
    let store = Store::in_memory()?;
    let session = store.create_session("bound estimator")?.id;
    let message = Message::new(&session, Role::User, "task".into());
    store.append_batch(std::slice::from_ref(&message))?;
    let context = Arc::new(LcmContext::new(
        store.clone(),
        Arc::new(Projection(1)),
        Arc::new(HttpEpisodeModels::from_registry(
            EpisodeModelConfig::default(),
            Arc::new(ProviderRegistry::new("mock", Arc::new(Projection(1)))),
            None,
        )?),
        SummaryConfig::default(),
        None,
    )?);
    let clone = context.as_ref().clone();
    let wrapper = crate::usage::UsageContext::new(store, context.clone());
    let (_, prepared) = prepare_main(
        &wrapper,
        Arc::new(Projection(4096)),
        &session,
        ModelRequest {
            model: "test".into(),
            messages: vec![message.clone()],
            ..Default::default()
        },
    )
    .await?;
    assert!(prepared.notice.is_none());
    assert_eq!(context.meter_pending(&session), 4096);
    wrapper.observe_response(
        &session,
        &ModelResponse {
            last_request_usage: Some(bubblepaw_core::LastRequestUsage {
                input_tokens: Some(8192),
                output_tokens: Some(1),
            }),
            ..Default::default()
        },
    );
    assert_eq!(clone.meter_anchor(&session), Some((4096, 8192)));
    context.message_tokens(&message);
    let after = context.token_cache_computations();
    clone.message_tokens(&message);
    assert_eq!(clone.token_cache_computations(), after);
    Ok(())
}
