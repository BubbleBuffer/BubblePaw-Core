use super::*;

fn park(at: DateTime<Utc>, w: &str) -> LimitAction {
    LimitAction::Park {
        resume_at: at,
        window: w.into(),
    }
}

#[test]
fn classifies_short_park_fail_precedence_and_fallback_scopes() {
    use QuotaSource::*;
    let now = Utc::now();
    let min10 = now + chrono::Duration::minutes(10);
    let m = |w, mins: i64, s| q(w, Some(now + chrono::Duration::minutes(mins)), s);
    let chk = |model, eq: &[QuotaReading], ch: &[QuotaReading]| {
        classify_limit(
            "shared",
            model,
            &rej(None, eq.to_vec()),
            ch,
            now,
            Duration::from_secs(3600),
        )
    };
    let s0 = LimitAction::Short(Duration::ZERO);
    let week = [m("seven_day", 4320, UsageApi)];

    assert_eq!(chk("sonnet", &[], &[]), s0);
    let soon = rej(Some(now + chrono::Duration::seconds(2)), vec![]);
    assert_eq!(
        classify_limit(
            "shared",
            "sonnet",
            &soon,
            &week,
            now,
            Duration::from_secs(3600)
        ),
        LimitAction::Short(Duration::from_secs(2))
    );
    assert_eq!(chk("sonnet", &[], &[m("five_hour", -1, Rejection)]), s0);

    let mut sdk95 = m("five_hour", 10, Rejection);
    sdk95.used_percent = 95.0;
    assert_eq!(
        chk("sonnet", &[m("seven_day", 4320, SdkEvent), sdk95], &week),
        park(min10, "five_hour")
    );
    assert_eq!(
        chk("sonnet", &[m("primary", 10, ResponseHeaders)], &week),
        park(min10, "primary")
    );

    let far = now + chrono::Duration::hours(2);
    let LimitAction::Fail(msg) = chk("sonnet", &[q("five_hour", Some(far), Rejection)], &[]) else {
        panic!()
    };
    assert!(msg.contains(&far.to_rfc3339()) && msg.contains("shared") && msg.contains("five_hour"));
    let term: anyhow::Error =
        ProviderError::new(ProviderErrorKind::Fatal, "enforced_spend_limit_reached").into();
    assert!(matches!(
        classify_limit(
            "shared",
            "sonnet",
            &term,
            &[],
            now,
            Duration::from_secs(3600)
        ),
        LimitAction::Fail(_)
    ));
    assert!(
        matches!(chk("sonnet", &[], &[q("five_hour", None, Rejection)]), LimitAction::Fail(s) if s.contains("reset time unknown"))
    );

    let fb = [
        m("weekly_all", 4320, UsageApi),
        q("seven_day", None, UsageApi),
        m("five_hour", 10, UsageApi),
    ];
    assert_eq!(chk("sonnet", &[], &fb), park(min10, "five_hour"));
    let scoped = [m("weekly_scoped:sonnet", 10, UsageApi)];
    assert_eq!(
        chk("claude-sonnet-5-5", &[], &scoped),
        park(min10, "weekly_scoped:sonnet")
    );
    assert_eq!(chk("claude-haiku-5-5", &[], &scoped), s0);

    let mut other = m("five_hour", 10, Rejection);
    other.account = "other".into();
    assert_eq!(
        chk(
            "sonnet",
            &[],
            &[
                other,
                q("unknown_limit", None, UsageApi),
                m("credits", 10, UsageApi)
            ]
        ),
        s0
    );
    assert_eq!(chk("sonnet", &[m("credits", 10, Rejection)], &[]), s0);
    let sub = [q("subscription", None, Rejection)];
    assert_eq!(chk("sonnet", &sub, &[]), s0);
    assert_eq!(
        chk("sonnet", &sub, &[m("five_hour", 10, UsageApi)]),
        park(min10, "five_hour")
    );
}
