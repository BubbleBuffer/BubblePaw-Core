use super::*;

#[test]
fn checker_cases() {
    struct Case {
        name: &'static str,
        edges: &'static [(&'static str, &'static str)],
        allow: &'static str,
        count: usize,
        expected: &'static [&'static str],
    }
    #[rustfmt::skip]
    let cases = [
        Case { name: "legal edges and shrinking words", edges: &[("bubblepaw-core", "bubblepaw-agent"), ("bubblepaw-agent", "bubblepaw-ai"), ("bubblepaw-sdk", "bubblepaw-runner")], allow: "word bubblepaw-core child 3", count: 2, expected: &[] },
        Case { name: "upward edges", edges: &[("bubblepaw-ai", "bubblepaw-core"), ("bubblepaw-agent", "bubblepaw-core"), ("bubblepaw-core", "bubblepaw-process"), ("bubblepaw-process", "bubblepaw-ai")], allow: "", count: 0, expected: &["bubblepaw-ai: forbidden", "bubblepaw-agent: forbidden", "bubblepaw-core: forbidden", "bubblepaw-process: forbidden"] },
        Case { name: "external and global restrictions", edges: &[("bubblepaw-agent", "rusqlite"), ("bubblepaw-agent", "reqwest"), ("bubblepaw-core", "reqwest"), ("bubblepaw-mcp", "bubblepaw-sdk"), ("bubblepaw-mcp", "bubblepaw-runner")], allow: "", count: 0, expected: &["dependency rusqlite", "dependency reqwest", "dependency bubblepaw-sdk", "dependency bubblepaw-runner"] },
        Case { name: "allowance and stale entry", edges: &[("bubblepaw-core", "bubblepaw-process")], allow: "dep bubblepaw-core bubblepaw-process\ndep bubblepaw-core reqwest", count: 0, expected: &["stale dependency allowance"] },
        Case { name: "missing ceiling is zero", edges: &[], allow: "", count: 1, expected: &["word \"child\" occurs 1", "crates/bubblepaw-core/src/example.rs: 1"] },
        Case { name: "word count equal to ceiling", edges: &[], allow: "word bubblepaw-core child 2", count: 2, expected: &[] },
        Case { name: "allowlisted edge", edges: &[("bubblepaw-core", "bubblepaw-process")], allow: "dep bubblepaw-core bubblepaw-process", count: 0, expected: &[] },
    ];
    for case in cases {
        let mut deps: Dependencies = [
            "bubblepaw-ai",
            "bubblepaw-agent",
            "bubblepaw-core",
            "bubblepaw-process",
            "bubblepaw-runner",
            "bubblepaw-sdk",
            "bubblepaw-mcp",
        ]
        .into_iter()
        .map(|name| (name.to_string(), BTreeSet::new()))
        .collect();
        for &(krate, dependency) in case.edges {
            deps.get_mut(krate).unwrap().insert(dependency.to_string());
        }
        let files = [FileWords {
            krate: "bubblepaw-core".into(),
            path: "crates/bubblepaw-core/src/example.rs".into(),
            counts: [("child".into(), case.count)].into(),
        }];
        let result = check(RULES, &deps, &files, &read_allowlist(case.allow)).join("\n");
        assert_eq!(
            result.is_empty(),
            case.expected.is_empty(),
            "{}: {result}",
            case.name
        );
        for expected in case.expected {
            assert!(
                result.contains(expected),
                "{}: missing {expected:?}: {result}",
                case.name
            );
        }
    }
}

#[test]
fn dependency_parser_covers_cargo_forms() {
    let workspace = manifest(
        "[workspace.dependencies]\nshared = { package = 'bubblepaw-sdk', path = 'sdk' }\n",
    )
    .workspace;
    let parsed = manifest(
        r#"
[package]
name = "fixture"
[dependencies]
shared.workspace = true
renamed = { package = "bubblepaw-runner", path = "runner" }
multiline = {
    package = "bubblepaw-ai", # comment
    path = "ai"
}
[build-dependencies.build_alias]
package = "bubblepaw-agent"
path = "agent"
[target.'cfg(windows)'.dependencies]
platform = { package = "bubblepaw-process", path = "process" }
[target.'cfg(unix)'.build-dependencies.platform_build]
package = "bubblepaw-core"
[target.'cfg(unix)'.dev-dependencies]
ignored = { package = "ignored-target-dev" }
[dev-dependencies]
ignored = { package = "ignored-dev" }
"#,
    );
    assert_eq!(
        dependency_names(&parsed, &workspace),
        [
            "bubblepaw-sdk",
            "bubblepaw-runner",
            "bubblepaw-ai",
            "bubblepaw-agent",
            "bubblepaw-process",
            "bubblepaw-core"
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    );
}
