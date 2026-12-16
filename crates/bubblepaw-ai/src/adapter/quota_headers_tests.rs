use super::*;

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-10-20T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}
fn headers(values: &[(&str, &str)]) -> HeaderMap {
    values
        .iter()
        .map(|(name, value)| {
            (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                value.parse().unwrap(),
            )
        })
        .collect()
}
fn codex_primary(extra: &[(&str, &str)]) -> QuotaReading {
    let mut fields = vec![("x-codex-primary-used-percent", "40")];
    fields.extend_from_slice(extra);
    let mut readings = parse_codex_headers("codex", "a", &headers(&fields), now());
    assert_eq!(readings.len(), 1);
    let reading = readings.remove(0);
    assert_eq!(reading.observed_at, now().to_rfc3339());
    reading
}
fn codex_credits(extra: &[(&str, &str)]) -> Vec<QuotaReading> {
    parse_codex_headers("codex", "a", &headers(extra), now())
}

#[test]
fn codex_headers_parse_windows_resets_and_credits() {
    // Official CLI fixture and older relative reset.
    let fields = headers(&[
        ("x-codex-primary-used-percent", "12.5"),
        ("x-codex-primary-window-minutes", "60"),
        ("x-codex-primary-reset-at", "1704069000"),
        ("x-codex-primary-reset-after-seconds", "999"),
        ("x-codex-secondary-used-percent", "100"),
        ("x-codex-secondary-window-minutes", "10080"),
        ("x-codex-secondary-reset-after-seconds", "120"),
    ]);
    let readings = parse_codex_headers("codex", "personal", &fields, now());
    assert_eq!(readings.len(), 2);
    assert_eq!(
        (readings[0].window.as_str(), readings[0].used_percent),
        ("primary", 12.5)
    );
    assert_eq!(
        readings[0].resets_at.as_deref(),
        Some("2024-01-01T00:30:00+00:00")
    );
    assert_eq!(
        readings[1].resets_at.as_deref(),
        Some("2026-10-20T12:02:00+00:00")
    );
    assert_eq!(readings[1].source, QuotaSource::ResponseHeaders);

    // Malformed used-percent is unknown; "0" is a real reading; empty headers produce nothing.
    for value in ["NaN", "inf", "-1", "101", "bad"] {
        assert!(
            parse_codex_headers(
                "codex",
                "a",
                &headers(&[("x-codex-primary-used-percent", value)]),
                now()
            )
            .is_empty()
        );
    }
    assert_eq!(
        parse_codex_headers(
            "codex",
            "a",
            &headers(&[("x-codex-primary-used-percent", "0")]),
            now()
        )[0]
        .used_percent,
        0.0
    );
    assert!(parse_codex_headers("codex", "a", &HeaderMap::new(), now()).is_empty());

    // Missing or unusable relative reset is None and never borrows secondary or observation time.
    let missing_cases: &[&[(&str, &str)]] = &[
        &[],
        &[("x-codex-primary-reset-after-seconds", "")],
        &[("x-codex-primary-reset-after-seconds", "0")],
        &[("x-codex-primary-reset-after-seconds", "-5")],
        &[("x-codex-primary-reset-after-seconds", "soon")],
        &[
            ("x-codex-primary-reset-at", ""),
            ("x-codex-primary-reset-after-seconds", ""),
        ],
        &[("x-codex-primary-reset-at", "soon")],
    ];
    for case in missing_cases {
        assert_eq!(codex_primary(case).resets_at, None, "{case:?}");
    }
    let two = parse_codex_headers(
        "codex",
        "a",
        &headers(&[
            ("x-codex-primary-used-percent", "10"),
            ("x-codex-primary-reset-after-seconds", "0"),
            ("x-codex-secondary-used-percent", "20"),
            ("x-codex-secondary-reset-after-seconds", "120"),
        ]),
        now(),
    );
    assert_eq!(
        (two[0].window.as_str(), &two[0].resets_at),
        ("primary", &None)
    );
    assert_eq!(
        (two[1].window.as_str(), two[1].resets_at.as_deref()),
        ("secondary", Some("2026-10-20T12:02:00+00:00"))
    );

    // Positive relative fallback when reset-at is unusable; valid reset-at (incl. 0) takes precedence.
    for absolute in ["", "soon"] {
        assert_eq!(
            codex_primary(&[
                ("x-codex-primary-reset-at", absolute),
                ("x-codex-primary-reset-after-seconds", "120"),
            ])
            .resets_at
            .as_deref(),
            Some("2026-10-20T12:02:00+00:00")
        );
    }
    for relative in ["120", "0", "", "soon"] {
        assert_eq!(
            codex_primary(&[
                ("x-codex-primary-reset-at", "1704069000"),
                ("x-codex-primary-reset-after-seconds", relative),
            ])
            .resets_at
            .as_deref(),
            Some("2024-01-01T00:30:00+00:00")
        );
    }
    assert_eq!(
        codex_primary(&[("x-codex-primary-reset-at", "1704069000")])
            .resets_at
            .as_deref(),
        Some("2024-01-01T00:30:00+00:00")
    );
    assert_eq!(
        codex_primary(&[("x-codex-primary-reset-at", "0")])
            .resets_at
            .as_deref(),
        Some("1970-01-01T00:00:00+00:00")
    );

    // Credits: available, unavailable, verbatim balance, unlimited, absent/empty balance, partial/malformed, and ordering.
    let available = codex_credits(&[
        ("x-codex-credits-has-credits", "true"),
        ("x-codex-credits-unlimited", "false"),
        ("x-codex-credits-balance", "12.50"),
    ]);
    assert_eq!(available[0].window, "credits");
    assert_eq!(available[0].used_percent, 0.0);
    assert_eq!(available[0].resets_at, None);
    assert_eq!(available[0].balance.as_deref(), Some("12.50"));
    assert_eq!(available[0].source, QuotaSource::ResponseHeaders);
    assert_eq!(available[0].observed_at, now().to_rfc3339());
    let unavailable = codex_credits(&[
        ("x-codex-credits-has-credits", "false"),
        ("x-codex-credits-unlimited", "0"),
        ("x-codex-credits-balance", "0.00"),
    ]);
    assert_eq!(unavailable[0].used_percent, 100.0);
    assert_eq!(unavailable[0].balance.as_deref(), Some("0.00"));
    let verbatim = codex_credits(&[
        ("x-codex-credits-has-credits", "true"),
        ("x-codex-credits-unlimited", "false"),
        ("x-codex-credits-balance", " 0012.500 "),
    ]);
    assert_eq!(verbatim[0].balance.as_deref(), Some(" 0012.500 "));
    for unlimited_fields in [
        &[
            ("x-codex-credits-has-credits", "FALSE"),
            ("x-codex-credits-unlimited", "True"),
            ("x-codex-credits-balance", "7"),
        ][..],
        &[
            ("x-codex-credits-has-credits", "1"),
            ("x-codex-credits-unlimited", "1"),
            ("x-codex-credits-balance", "5"),
        ][..],
        &[
            ("x-codex-credits-has-credits", "0"),
            ("x-codex-credits-unlimited", "1"),
        ][..],
    ] {
        let r = codex_credits(unlimited_fields);
        assert_eq!(r[0].used_percent, 0.0);
        assert_eq!(r[0].balance.as_deref(), Some("unlimited"));
    }
    for balance in [None, Some("")] {
        let mut fields = vec![
            ("x-codex-credits-has-credits", "true"),
            ("x-codex-credits-unlimited", "false"),
        ];
        if let Some(value) = balance {
            fields.push(("x-codex-credits-balance", value));
        }
        let r = codex_credits(&fields);
        assert_eq!((r.len(), &r[0].balance, r[0].used_percent), (1, &None, 0.0));
    }
    for bad in [
        &[("x-codex-credits-has-credits", "false")][..],
        &[
            ("x-codex-credits-unlimited", "false"),
            ("x-codex-credits-balance", "0"),
        ][..],
        &[
            ("x-codex-credits-has-credits", "yes"),
            ("x-codex-credits-unlimited", "false"),
        ][..],
        &[
            ("x-codex-credits-has-credits", "true"),
            ("x-codex-credits-unlimited", "maybe"),
        ][..],
        &[
            ("x-codex-credits-has-credits", ""),
            ("x-codex-credits-unlimited", "false"),
        ][..],
        &[
            ("x-codex-credits-has-credits", "2"),
            ("x-codex-credits-unlimited", "0"),
        ][..],
    ] {
        assert!(codex_credits(bad).is_empty(), "{bad:?}");
    }
    let appended = codex_credits(&[
        ("x-codex-primary-used-percent", "40"),
        ("x-codex-credits-has-credits", "true"),
        ("x-codex-credits-unlimited", "false"),
        ("x-codex-credits-balance", "3"),
    ]);
    assert_eq!(
        (appended[0].window.as_str(), appended[1].window.as_str()),
        ("primary", "credits")
    );
    assert_eq!(
        (&appended[0].balance, appended[1].balance.as_deref()),
        (&None, Some("3"))
    );
    let partial = codex_credits(&[
        ("x-codex-primary-used-percent", "40"),
        ("x-codex-credits-has-credits", "maybe"),
        ("x-codex-credits-unlimited", "false"),
    ]);
    assert_eq!((partial.len(), partial[0].window.as_str()), (1, "primary"));
}

#[test]
fn anthropic_independent_buckets_validate_pairs() {
    let mut fields = HeaderMap::new();
    for bucket in ["requests", "tokens", "input-tokens", "output-tokens"] {
        fields.extend(headers(&[
            (&format!("anthropic-ratelimit-{bucket}-limit"), "200"),
            (&format!("anthropic-ratelimit-{bucket}-remaining"), "50"),
            (
                &format!("anthropic-ratelimit-{bucket}-reset"),
                "2026-10-20T12:01:00Z",
            ),
        ]));
    }
    let readings = parse_anthropic_headers("anthropic", "a", &fields, now());
    assert_eq!(readings.len(), 4);
    assert_eq!(
        readings
            .iter()
            .map(|reading| reading.window.as_str())
            .collect::<Vec<_>>(),
        ["requests", "tokens", "input_tokens", "output_tokens"]
    );
    assert!(
        readings
            .iter()
            .all(|reading| reading.used_percent == 75.0 && reading.validate().is_ok())
    );
    for (limit, remaining) in [("0", "0"), ("NaN", "1"), ("10", "11"), ("10", "-1")] {
        assert!(
            parse_anthropic_headers(
                "anthropic",
                "a",
                &headers(&[
                    ("anthropic-ratelimit-tokens-limit", limit),
                    ("anthropic-ratelimit-tokens-remaining", remaining)
                ]),
                now()
            )
            .is_empty()
        );
    }
}
