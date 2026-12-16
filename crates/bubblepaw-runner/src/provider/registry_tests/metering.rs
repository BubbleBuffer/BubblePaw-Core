use super::*;

struct MeteredRounds {
    outputs: Vec<Option<u64>>,
    reject_after_metering: bool,
}
#[async_trait]
impl Provider for MeteredRounds {
    async fn generate(
        &self,
        req: ModelRequest,
        _: StreamCallback,
        _: CancellationToken,
    ) -> Result<ModelResponse> {
        let mut total = Usage::default();
        for output in &self.outputs {
            let response = ModelResponse {
                text: "partial".into(),
                usage: Some(Usage {
                    output_tokens: output.unwrap_or(0),
                    ..Default::default()
                }),
                last_request_usage: Some(LastRequestUsage {
                    input_tokens: None,
                    output_tokens: *output,
                }),
                ..Default::default()
            };
            let mut meter = crate::provider::PhysicalRequest::new("adapter", &req.model);
            meter.finish_response(&response);
            total.add(response.usage.as_ref().unwrap());
        }
        if self.reject_after_metering {
            return Err(ProviderError::new(ProviderErrorKind::Auth, "rejected").into());
        }
        Ok(ModelResponse {
            text: "joined".into(),
            usage: Some(total),
            last_request_usage: Some(LastRequestUsage {
                input_tokens: None,
                output_tokens: self.outputs.last().copied().flatten(),
            }),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn physical_metering_discards_rejected_reply_and_distinguishes_omitted_vs_zero() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let store = Store::open_data_dir(dir.path())?;
    let session = store.create_session("metered fallback")?;
    let mut reg = ProviderRegistry::new(
        "primary",
        Arc::new(MeteredRounds {
            outputs: vec![Some(11)],
            reject_after_metering: true,
        }),
    )
    .with_retry_policy(RetryPolicy::once());
    reg.insert(
        "fallback",
        Arc::new(MeteredRounds {
            outputs: vec![Some(7)],
            reject_after_metering: false,
        }),
    )?;
    reg.set_model_fallbacks("primary/model".into(), vec!["fallback/model".into()])?;
    let harness = Harness::new(
        store.clone(),
        Arc::new(reg),
        ToolRegistry::new(),
        HarnessConfig {
            model: "primary/model".into(),
            ..Default::default()
        },
    );
    let run = harness
        .prompt(&session.id, "hello", RunOptions::default())
        .await?;
    assert_eq!(run.status, "completed");
    assert_eq!(
        store.reported_message_tokens(&session.id, 0..=i64::MAX)?[1].tokens,
        Some(7)
    );
    let billing = store.request_usage()?;
    assert_eq!(billing.len(), 2);
    assert!(billing.iter().all(|r| !r.failed));
    assert!(
        billing
            .iter()
            .any(|r| r.provider == "primary" && r.usage.output_tokens == 11)
    );
    assert!(
        billing
            .iter()
            .any(|r| r.provider == "fallback" && r.usage.output_tokens == 7)
    );

    for (outputs, expected) in [
        (vec![None, Some(7)], None),
        (vec![Some(0), Some(7)], Some(7)),
        (vec![Some(0), Some(0)], Some(0)),
    ] {
        let s = store.create_session("omitted vs zero")?;
        let r = ProviderRegistry::new(
            "native",
            Arc::new(MeteredRounds {
                outputs,
                reject_after_metering: false,
            }),
        )
        .with_retry_policy(RetryPolicy::once());
        let h = Harness::new(
            store.clone(),
            Arc::new(r),
            ToolRegistry::new(),
            HarnessConfig {
                model: "native/model".into(),
                ..Default::default()
            },
        );
        assert_eq!(
            h.prompt(&s.id, "hello", RunOptions::default())
                .await?
                .status,
            "completed"
        );
        assert_eq!(
            store.reported_message_tokens(&s.id, 0..=i64::MAX)?[1].tokens,
            expected
        );
    }
    Ok(())
}
